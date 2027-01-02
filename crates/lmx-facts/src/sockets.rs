//! Sockets.
//!
//! The kernel lists the sockets of each protocol in `/proc/net/{tcp,tcp6,udp,udp6}`, which every
//! user can read. A socket belongs to the processes with a descriptor of its inode in
//! `/proc/<pid>/fd`; only root can read the descriptors of other users' processes.

use std::{
    collections::HashMap,
    ffi::OsString,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

use lmx_model::{ListenerProcess, NetListener, NetListeners, Protocol};

use crate::FactError;

/// Root of the process file system inside a booted guest.
pub const PROC_PATH: &str = "/proc";

/// TCP state of a socket that accepts connections.
const TCP_LISTEN: u8 = 0x0A;

/// One socket that waits for connections or datagrams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    /// Local address; `0.0.0.0` or `::` for every address.
    pub address: IpAddr,
    /// Local port.
    pub port: u16,
    /// User that created the socket.
    pub uid: u32,
    /// Inode that identifies the socket in `/proc/<pid>/fd`.
    pub inode: u64,
}

/// A process that holds a socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Process ID.
    pub pid: u32,
    /// Command name, from `/proc/<pid>/comm`.
    pub command: String,
    /// Inode of the socket it holds.
    pub inode: u64,
}

/// All TCP listeners and unconnected UDP sockets, with the processes visible to the caller.
///
/// Missing IPv6 tables are normal on guests without IPv6. An unreadable socket table fails
/// the snapshot, while an incomplete process search still leaves the sockets visible.
pub fn snapshot(proc: &Path, passwd: &Path) -> Result<NetListeners, FactError> {
    let mut sockets = Vec::new();
    for protocol in [Protocol::Tcp, Protocol::Udp] {
        for socket in tables(proc, protocol, true)? {
            sockets.push((protocol, socket));
        }
    }
    if sockets.is_empty() {
        return Ok(NetListeners { listeners: vec![] });
    }

    let inodes: Vec<_> = sockets.iter().map(|(_, socket)| socket.inode).collect();
    let (held, searched) = holders(proc, &inodes).unwrap_or_default();
    let mut processes = HashMap::<u64, Vec<ListenerProcess>>::new();
    for holder in held {
        processes
            .entry(holder.inode)
            .or_default()
            .push(ListenerProcess {
                pid: holder.pid,
                command: (!holder.command.is_empty()).then_some(holder.command),
            });
    }

    let users = user_names(passwd);
    let mut listeners = Vec::with_capacity(sockets.len());
    for (protocol, socket) in sockets {
        let processes = processes.get(&socket.inode).cloned().unwrap_or_default();
        listeners.push(NetListener {
            protocol,
            address: socket.address,
            port: socket.port,
            inode: socket.inode,
            uid: socket.uid,
            user: users.get(&socket.uid).cloned(),
            processes_complete: searched && processes.iter().all(|p| p.command.is_some()),
            processes,
        });
    }
    listeners.sort_unstable_by_key(NetListener::key);
    Ok(NetListeners { listeners })
}

/// First name for each UID from the guest's passwd file. The UID remains available without it.
fn user_names(passwd: &Path) -> HashMap<u32, String> {
    let mut users = HashMap::new();
    if let Ok(contents) = fs::read_to_string(passwd) {
        for line in contents.lines() {
            let mut fields = line.split(':');
            let name = fields.next().unwrap_or_default();
            if !name.is_empty()
                && let Some(uid) = fields.nth(1).and_then(|uid| uid.parse().ok())
            {
                users.entry(uid).or_insert_with(|| name.to_owned());
            }
        }
    }
    users
}

/// Listeners of `protocol` on `port`, from the socket tables below `proc`.
///
/// A table that does not exist, such as `tcp6` without IPv6, has no listeners.
pub fn listeners(proc: &Path, protocol: Protocol, port: u16) -> Result<Vec<Listener>, FactError> {
    let mut found = tables(proc, protocol, false)?;
    found.retain(|listener| listener.port == port);
    Ok(found)
}

/// Read both address families. A discovery snapshot needs at least the IPv4 table to
/// distinguish an empty set of listeners from an unavailable source.
fn tables(proc: &Path, protocol: Protocol, discovery: bool) -> Result<Vec<Listener>, FactError> {
    let (v4, v6) = match protocol {
        Protocol::Tcp => ("tcp", "tcp6"),
        Protocol::Udp => ("udp", "udp6"),
    };
    let mut found = Vec::new();
    for name in [v4, v6] {
        let table = match fs::read_to_string(proc.join("net").join(name)) {
            Ok(table) => table,
            Err(error) if error.kind() == io::ErrorKind::NotFound && (!discovery || name == v6) => {
                continue;
            }
            Err(source) => {
                return Err(FactError::Io {
                    what: if discovery { name } else { "the socket table" },
                    source,
                });
            }
        };
        if discovery && !has_header(&table) {
            return Err(FactError::Parse {
                what: "socket table",
                detail: format!("missing or malformed header in {name}"),
            });
        }
        found.extend(parse(&table, protocol)?);
    }
    Ok(found)
}

/// A valid table has a header even when it has no rows. Linux labels the remote address
/// differently in the IPv4 and IPv6 tables.
fn has_header(table: &str) -> bool {
    let mut fields = table.lines().next().unwrap_or_default().split_whitespace();
    fields.next() == Some("sl")
        && fields.next() == Some("local_address")
        && matches!(fields.next(), Some("rem_address" | "remote_address"))
        && fields.next() == Some("st")
        && fields.any(|field| field == "uid")
        && fields.any(|field| field == "inode")
}

/// Parses a socket table, keeping TCP sockets in `LISTEN` and UDP sockets without a peer.
pub fn parse(table: &str, protocol: Protocol) -> Result<Vec<Listener>, FactError> {
    let mut listeners = Vec::new();
    for line in table.lines().skip(1).filter(|line| !line.trim().is_empty()) {
        let malformed = || FactError::Parse {
            what: "socket table",
            detail: line.to_owned(),
        };
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(remote), Some(state), Some(uid), Some(inode)) = (
            fields.get(1),
            fields.get(2),
            fields.get(3),
            fields.get(7),
            fields.get(9),
        ) else {
            return Err(malformed());
        };
        if state.len() != 2 {
            return Err(malformed());
        }
        let state = u8::from_str_radix(state, 16).map_err(|_| malformed())?;
        let (address, port) = endpoint(local).ok_or_else(malformed)?;
        let (peer, remote_port) = endpoint(remote).ok_or_else(malformed)?;
        if address.is_ipv4() != peer.is_ipv4() {
            return Err(malformed());
        }
        let uid = uid.parse().map_err(|_| malformed())?;
        let inode = inode.parse().map_err(|_| malformed())?;
        let waiting = match protocol {
            Protocol::Tcp => state == TCP_LISTEN,
            Protocol::Udp => remote_port == 0,
        };
        if !waiting {
            continue;
        }
        listeners.push(Listener {
            address,
            port,
            uid,
            inode,
        });
    }
    Ok(listeners)
}

/// Decodes `ADDRESS:PORT` of a socket table.
fn endpoint(field: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = field.split_once(':')?;
    if port.len() != 4 {
        return None;
    }
    let port = u16::from_str_radix(port, 16).ok()?;
    if address.len() == 8 {
        let word = u32::from_str_radix(address, 16).ok()?;
        return Some((IpAddr::V4(Ipv4Addr::from(word.to_ne_bytes())), port));
    }
    if address.len() != 32 {
        return None;
    }
    let mut bytes = [0; 16];
    for (word, output) in address.as_bytes().chunks(8).zip(bytes.chunks_mut(4)) {
        let word = u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?;
        output.copy_from_slice(&word.to_ne_bytes());
    }
    Some((IpAddr::V6(Ipv6Addr::from(bytes)), port))
}

/// The processes below `proc` that hold any of the sockets `inodes`, in one search, and whether
/// every process could be searched.
pub fn holders(proc: &Path, inodes: &[u64]) -> Result<(Vec<Holder>, bool), FactError> {
    let targets: HashMap<OsString, u64> = inodes
        .iter()
        .map(|inode| (OsString::from(format!("socket:[{inode}]")), *inode))
        .collect();
    let entries = fs::read_dir(proc).map_err(|source| FactError::Io {
        what: "the process list",
        source,
    })?;
    let mut holders = Vec::new();
    let mut complete = true;
    for entry in entries {
        let Some(entry) = visible(entry, &mut complete) else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(descriptors) = visible(fs::read_dir(entry.path().join("fd")), &mut complete)
        else {
            continue;
        };
        let mut held: Vec<u64> = descriptors
            .filter_map(|descriptor| {
                let descriptor = visible(descriptor, &mut complete)?;
                let link = visible(fs::read_link(descriptor.path()), &mut complete)?;
                targets.get(link.as_os_str()).copied()
            })
            .collect();
        held.sort_unstable();
        held.dedup();
        if held.is_empty() {
            continue;
        }
        let command = fs::read_to_string(entry.path().join("comm"))
            .map(|command| command.trim_end().to_owned())
            .unwrap_or_default();
        holders.extend(held.into_iter().map(|inode| Holder {
            pid,
            command: command.clone(),
            inode,
        }));
    }
    holders.sort_by_key(|holder| (holder.pid, holder.inode));
    Ok((holders, complete))
}

/// A process or descriptor can disappear during the walk. Other errors can hide holders.
fn visible<T>(result: io::Result<T>, complete: &mut bool) -> Option<T> {
    result
        .inspect_err(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                *complete = false;
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    const TCP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0 100 0 0 10 0
   1: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 11870 1 0 100 0 0 10 0
   2: 0A00020F:0016 0100020A:C350 01 00000000:00000000 02:00000AD7 00000000     0        0 12345 4 0 20 4 30 10 -1
";

    const TCP6: &str = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4243 1 0 100 0 0 10 0
   1: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 11872 1 0 100 0 0 10 0
";

    const UDP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
  1: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 9861 2 0 0
  2: 0100007F:0035 0100007F:D431 01 00000000:00000000 00:00000000 00000000     0        0 9862 2 0 0
";

    const UDP6: &str = "\
  sl  local_address remote_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode ref pointer drops
  1: 00000000000000000000000001000000:0035 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 9863 2 0 0
";

    #[test]
    fn keeps_listening_sockets_with_their_addresses() {
        let listeners = parse(TCP, Protocol::Tcp).expect("valid table");
        assert_eq!(
            listeners,
            [
                Listener {
                    address: IpAddr::from([127, 0, 0, 1]),
                    port: 8080,
                    uid: 1000,
                    inode: 4242,
                },
                Listener {
                    address: IpAddr::from([0, 0, 0, 0]),
                    port: 22,
                    uid: 0,
                    inode: 11870,
                },
            ]
        );
        let listeners = parse(TCP6, Protocol::Tcp).expect("valid table");
        assert_eq!(listeners[0].address, IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(listeners[1].address, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    }

    #[test]
    fn a_udp_socket_without_a_peer_waits_for_datagrams() {
        let listeners = parse(UDP, Protocol::Udp).expect("valid table");
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].port, 68);
    }

    #[test]
    fn finds_the_processes_that_hold_a_socket() {
        let proc = tempfile::tempdir().expect("temporary /proc");
        for (pid, command, socket) in [("4242", "python3", 4242), ("7", "sshd", 11870)] {
            let fd = proc.path().join(pid).join("fd");
            fs::create_dir_all(&fd).expect("create fd");
            symlink(format!("socket:[{socket}]"), fd.join("3")).expect("link the socket");
            symlink("/dev/null", fd.join("0")).expect("link stdin");
            fs::write(proc.path().join(pid).join("comm"), format!("{command}\n")).expect("comm");
        }
        fs::create_dir_all(proc.path().join("net")).expect("create net");
        fs::write(proc.path().join("net/tcp"), TCP).expect("write the table");

        let listeners = listeners(proc.path(), Protocol::Tcp, 8080).expect("readable");
        assert_eq!(listeners.len(), 1);
        let (holders, complete) = holders(proc.path(), &[listeners[0].inode]).expect("readable");
        assert!(complete);
        assert_eq!(
            holders,
            [Holder {
                pid: 4242,
                command: "python3".into(),
                inode: 4242,
            }]
        );
    }

    #[test]
    fn snapshot_orders_both_protocols_and_keeps_every_socket_and_visible_process() {
        let dir = tempfile::tempdir().expect("temporary /proc");
        let proc = dir.path();
        fs::create_dir(proc.join("net")).unwrap();
        let same_port = TCP.lines().nth(1).unwrap().replace("4242", "4141");
        fs::write(proc.join("net/tcp"), format!("{TCP}{same_port}\n")).unwrap();
        for (name, table) in [("tcp6", TCP6), ("udp", UDP), ("udp6", UDP6)] {
            fs::write(proc.join("net").join(name), table).unwrap();
        }
        let passwd = proc.join("passwd");
        fs::write(
            &passwd,
            "dev:x:1000:100:Dev:/home/dev:/bin/sh\nalias:x:1000:100::/:\n",
        )
        .unwrap();
        for (pid, command, sockets) in [
            (42, "app", vec![4242, 4242, 9863]),
            (7, "worker", vec![4242]),
        ] {
            let process = proc.join(pid.to_string());
            let fd = process.join("fd");
            fs::create_dir_all(&fd).unwrap();
            fs::write(process.join("comm"), format!("{command}\n")).unwrap();
            for (index, inode) in sockets.iter().enumerate() {
                symlink(format!("socket:[{inode}]"), fd.join(index.to_string())).unwrap();
            }
        }
        let sockets = snapshot(proc, &passwd).unwrap().listeners;
        assert_eq!(
            sockets
                .iter()
                .map(|socket| socket.inode)
                .collect::<Vec<_>>(),
            [11870, 11872, 4141, 4242, 4243, 9863, 9861]
        );
        assert!(sockets.iter().all(|socket| socket.processes_complete));
        assert_eq!(sockets[0].uid, 0);
        assert_eq!(sockets[0].user, None);
        assert!(sockets[2].processes.is_empty());
        assert_eq!(sockets[3].user.as_deref(), Some("dev"));
        assert_eq!(sockets[3].protocol, Protocol::Tcp);
        assert_eq!(
            sockets[3].processes,
            [
                ListenerProcess {
                    pid: 7,
                    command: Some("worker".into())
                },
                ListenerProcess {
                    pid: 42,
                    command: Some("app".into())
                },
            ]
        );
        assert_eq!(sockets[5].protocol, Protocol::Udp);
        assert_eq!(sockets[5].address, IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(sockets[5].processes, sockets[3].processes[1..]);
    }

    #[test]
    fn an_unreadable_command_keeps_the_pid_and_incomplete_scans_keep_visible_processes() {
        let dir = tempfile::tempdir().expect("temporary /proc");
        let proc = dir.path();
        fs::create_dir(proc.join("net")).unwrap();
        fs::write(proc.join("net/tcp"), TCP).unwrap();
        fs::write(proc.join("net/udp"), UDP).unwrap();
        fs::create_dir_all(proc.join("7/fd")).unwrap();
        symlink("socket:[4242]", proc.join("7/fd/1")).unwrap();
        let read = || snapshot(proc, &proc.join("no-passwd")).unwrap().listeners;
        let sockets = read();
        assert!(sockets[0].processes_complete);
        assert!(!sockets[1].processes_complete);
        assert_eq!(
            sockets[1].processes,
            [ListenerProcess {
                pid: 7,
                command: None
            }]
        );
        assert_eq!(sockets[1].user, None);
        fs::write(proc.join("7/comm"), "app\n").unwrap();
        fs::create_dir(proc.join("15")).unwrap();
        fs::write(proc.join("15/fd"), "not a directory").unwrap();
        assert!(read().iter().all(|socket| !socket.processes_complete));
        fs::remove_file(proc.join("15/fd")).unwrap();
        fs::remove_dir(proc.join("15")).unwrap();
        assert!(read().iter().all(|socket| socket.processes_complete));
        fs::write(proc.join("7/fd/2"), "not a symlink").unwrap();
        let sockets = read();
        assert!(sockets.iter().all(|socket| !socket.processes_complete));
        assert_eq!(sockets[1].processes[0].command.as_deref(), Some("app"));
    }

    #[test]
    fn distinguishes_empty_tables_from_missing_or_corrupt_data() {
        let dir = tempfile::tempdir().expect("temporary /proc");
        let proc = dir.path();
        let read = || snapshot(proc, &proc.join("passwd"));
        fs::create_dir(proc.join("net")).unwrap();
        fs::write(proc.join("net/udp"), UDP.lines().next().unwrap()).unwrap();
        assert!(matches!(read(), Err(FactError::Io { .. })));
        fs::write(proc.join("net/tcp"), TCP.lines().next().unwrap()).unwrap();
        assert!(read().unwrap().listeners.is_empty());
        for bad in [
            "",
            "truncated",
            &format!("{}\nbroken row", TCP.lines().next().unwrap()),
            &TCP.replace("0100007F", "7F"),
            &TCP.replace("0A ", "A "),
            &TCP.replace("12345", "bad"),
        ] {
            fs::write(proc.join("net/tcp6"), bad).unwrap();
            assert!(matches!(read(), Err(FactError::Parse { .. })), "{bad}");
        }
    }

    #[test]
    fn disappearing_descriptors_are_normal_but_permission_errors_hide_processes() {
        let mut complete = true;
        let _ = visible::<()>(Err(io::ErrorKind::NotFound.into()), &mut complete);
        assert!(complete);
        let _ = visible::<()>(Err(io::ErrorKind::PermissionDenied.into()), &mut complete);
        assert!(!complete);
    }
}
