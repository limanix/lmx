//! List local listeners and follow changes without contacting the guest daemon.

use std::{
    io,
    net::SocketAddr,
    process::ExitCode,
    time::{Duration, Instant},
};

use lmx_facts::sockets;
use lmx_model::{CONTRACT_VERSION, Envelope, ErrorBody, ErrorCode, ListenerEvent, NetListener};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};

use crate::{cli::NetListenersArgs, layout, output, system::System};

/// Runs `lmx net listeners`. Only a successful read can replace the previous snapshot.
pub(crate) fn run(system: &System, args: &NetListenersArgs) -> io::Result<ExitCode> {
    let json = args.output.json;
    let mut previous: Option<Vec<NetListener>> = None;
    loop {
        let next = Instant::now() + Duration::from_secs(1);
        let snapshot = match sockets::snapshot(&system.proc(), &system.passwd()) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return output::failure(
                    json,
                    ErrorBody {
                        code: ErrorCode::ListenersUnavailable,
                        message: format!("Cannot read listening sockets. {error}"),
                        details: Default::default(),
                    },
                    output::FAILURE,
                );
            }
        };
        if !args.watch {
            if json {
                output::write_json(&Envelope::success(snapshot))?;
            } else {
                output::write_text(&table(&snapshot.listeners))?;
            }
            return Ok(ExitCode::SUCCESS);
        }

        let current = snapshot.listeners;
        if let Some(ref old) = previous {
            for event in changes(old, &current) {
                write_event(&event, json)?;
            }
        } else {
            write_event(
                &ListenerEvent::Snapshot {
                    contract: CONTRACT_VERSION,
                    listeners: current.clone(),
                },
                json,
            )?;
        }
        previous = Some(current);
        if !wait_for_next_sample(next)? {
            return Ok(ExitCode::SUCCESS);
        }
    }
}

/// Notice a disconnected pipe even when no sockets change and there is nothing to write.
fn wait_for_next_sample(deadline: Instant) -> io::Result<bool> {
    let stdout = io::stdout();
    let mut fds = [PollFd::new(&stdout, PollFlags::empty())];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = Timespec::try_from(remaining).map_err(io::Error::other)?;
        match poll(&mut fds, Some(&wait)) {
            Ok(count) => return Ok(count == 0),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Compare sorted snapshots. Retire old sockets first, including a previous bind on the same port.
fn changes<'a>(
    old: &'a [NetListener],
    current: &'a [NetListener],
) -> impl Iterator<Item = ListenerEvent> + 'a {
    let closed = old
        .iter()
        .filter(|socket| {
            current
                .binary_search_by_key(&socket.key(), NetListener::key)
                .is_err()
        })
        .map(|socket| ListenerEvent::Closed(socket.clone()));
    let updates = current.iter().filter_map(|socket| {
        match old.binary_search_by_key(&socket.key(), NetListener::key) {
            Err(_) => Some(ListenerEvent::Listening(socket.clone())),
            Ok(i) if old[i] != *socket => Some(ListenerEvent::Changed(socket.clone())),
            Ok(_) => None,
        }
    });
    closed.chain(updates)
}

/// Write a complete event before waiting for another sample.
fn write_event(event: &ListenerEvent, json: bool) -> io::Result<()> {
    if json {
        return output::write_json_line(event);
    }
    let (action, socket) = match event {
        ListenerEvent::Snapshot { listeners, .. } => return output::write_text(&table(listeners)),
        ListenerEvent::Listening(socket) => ("listening", socket),
        ListenerEvent::Closed(socket) => ("closed", socket),
        ListenerEvent::Changed(socket) => ("changed", socket),
    };
    output::write_text(&format!(
        "{action:<9}  {}  {}  {}  {}\n",
        socket.protocol.name().to_ascii_lowercase(),
        SocketAddr::new(socket.address, socket.port),
        processes(socket),
        user(socket)
    ))
}

/// Format a snapshot with a single row per socket.
fn table(sockets: &[NetListener]) -> String {
    if sockets.is_empty() {
        return "No listening sockets.\n".into();
    }
    let rows: Vec<_> = sockets
        .iter()
        .map(|socket| (socket, socket.address.to_string(), processes(socket)))
        .collect();
    let address_width = rows
        .iter()
        .map(|(_, addr, _)| addr.len())
        .max()
        .unwrap_or(0)
        .max(7);
    let process_width = rows
        .iter()
        .map(|(_, _, names)| layout::columns(names))
        .max()
        .unwrap_or(0)
        .max(7);
    let mut text = format!(
        "PROTO  {:<address_width$}  PORT   {:<process_width$}  USER\n",
        "ADDRESS", "PROCESS"
    );
    for (socket, address, names) in rows {
        let padding = process_width - layout::columns(&names);
        text.push_str(&format!(
            "{:<5}  {address:<address_width$}  {:<5}  {names}{:padding$}  {}\n",
            socket.protocol.name().to_ascii_lowercase(),
            socket.port,
            "",
            user(socket),
        ));
    }
    if sockets.iter().any(|socket| !socket.processes_complete) {
        text.push_str("?  Process information is incomplete. Try sudo lmx net listeners.\n");
    }
    text
}

/// Show the socket's creator even if the user database has no matching name.
fn user(socket: &NetListener) -> String {
    socket
        .user
        .as_deref()
        .map_or_else(|| format!("uid {}", socket.uid), printable)
}

/// A process can pass its socket to others or hold it through several descriptors.
fn processes(socket: &NetListener) -> String {
    let mut names: Vec<_> = socket
        .processes
        .iter()
        .map(|process| match &process.command {
            Some(command) => format!("{} ({})", printable(command), process.pid),
            None => format!("pid {}", process.pid),
        })
        .collect();
    if !socket.processes_complete {
        names.push("?".into());
    }
    if names.is_empty() {
        "-".into()
    } else {
        names.join(", ")
    }
}

/// Keep process names on one terminal line, including names set by the process itself.
fn printable(name: &str) -> String {
    let mut text = String::new();
    for ch in name.chars() {
        if ch.is_control() {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmx_model::{ListenerProcess, Protocol};

    fn socket(inode: u64) -> NetListener {
        NetListener {
            protocol: Protocol::Tcp,
            address: [127, 0, 0, 1].into(),
            port: 8080,
            inode,
            uid: 1000,
            user: Some("dev".into()),
            processes: vec![ListenerProcess {
                pid: 7,
                command: Some("app".into()),
            }],
            processes_complete: true,
        }
    }

    #[test]
    fn unchanged_sockets_are_silent_and_a_rebind_closes_the_old_inode_first() {
        let old = [socket(10), socket(20)];
        let new = [socket(5), socket(10)];
        assert_eq!(changes(&old, &old).count(), 0);
        assert_eq!(
            changes(&old, &new).collect::<Vec<_>>(),
            [
                ListenerEvent::Closed(socket(20)),
                ListenerEvent::Listening(socket(5))
            ]
        );
    }

    #[test]
    fn a_new_holder_or_visibility_change_replaces_the_same_socket() {
        let original = socket(10);
        let mut shared = original.clone();
        shared.processes.push(ListenerProcess {
            pid: 8,
            command: Some("worker".into()),
        });
        let mut partial = shared.clone();
        partial.processes_complete = false;
        for (from, to) in [
            (&original, &shared),
            (&shared, &partial),
            (&partial, &original),
        ] {
            assert_eq!(
                changes(std::slice::from_ref(from), std::slice::from_ref(to)).collect::<Vec<_>>(),
                [ListenerEvent::Changed(to.clone())]
            );
        }
    }

    #[test]
    fn text_marks_partial_results_and_escapes_controls_in_process_names() {
        let mut s = socket(1);
        s.processes_complete = false;
        s.processes[0].command = Some("界\n\x1b[2J".into());
        s.user = None;
        let display = table(&[s, socket(2)]);
        let rows: Vec<_> = display.lines().collect();
        assert_eq!(rows.len(), 4);
        assert!(rows[1].contains(r"界\n\u{1b}[2J (7), ?"));
        assert!(rows[1].ends_with("uid 1000"));
        assert_eq!(
            layout::columns(rows[1].strip_suffix("uid 1000").unwrap()),
            layout::columns(rows[2].strip_suffix("dev").unwrap())
        );
        assert!(rows[3].contains("sudo lmx net listeners"));
    }
}
