//! Listening sockets and the processes visible to the caller of `lmx net listeners`.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::Protocol;

/// A process with at least one descriptor for a socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerProcess {
    /// Process ID in the guest.
    pub pid: u32,
    /// Name from the process's `comm` file, when available.
    pub command: Option<String>,
}

/// A TCP listener or a bound UDP socket without a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetListener {
    /// Transport protocol of the socket.
    pub protocol: Protocol,
    /// Bound address as reported by the guest, including wildcard addresses.
    pub address: IpAddr,
    /// Local port.
    pub port: u16,
    /// Socket inode in the guest.
    pub inode: u64,
    /// UID that created the socket.
    pub uid: u32,
    /// Name for the UID in the guest's user database, when available.
    pub user: Option<String>,
    /// Visible holders in PID order, once per process.
    pub processes: Vec<ListenerProcess>,
    /// Whether the caller could inspect the processes for this snapshot.
    pub processes_complete: bool,
}

impl NetListener {
    /// Stable sort order and identity across consecutive snapshots of the same guest.
    #[must_use]
    pub fn key(&self) -> (Protocol, u16, IpAddr, u64) {
        (self.protocol, self.port, self.address, self.inode)
    }
}

/// A complete socket snapshot, ordered by [`NetListener::key`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetListeners {
    /// One entry per socket, even when several share a port.
    pub listeners: Vec<NetListener>,
}

/// One line of `lmx net listeners --watch --json`. Every subscription starts from scratch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ListenerEvent {
    /// Replace the consumer's entire view on connection or reconnection.
    Snapshot {
        /// Host contract version for the stream.
        contract: u32,
        /// All listeners at the start of the watch.
        listeners: Vec<NetListener>,
    },
    /// A socket first seen in the current snapshot.
    Listening(NetListener),
    /// Last known details of a socket that disappeared.
    Closed(NetListener),
    /// Replace the details of a socket whose identity is unchanged.
    Changed(NetListener),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CONTRACT_VERSION, Envelope};

    fn read<T: serde::de::DeserializeOwned + Serialize>(line: &str) -> T {
        let record: T = serde_json::from_str(line).expect("decode example");
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::from_str::<serde_json::Value>(line).unwrap()
        );
        record
    }

    #[test]
    fn watch_examples_start_with_the_same_snapshot_and_carry_full_socket_details() {
        let answer: Envelope<NetListeners> =
            read(include_str!("../../../contract/v1/net-listeners.json"));
        assert!(answer.ok);
        assert_eq!(answer.contract, CONTRACT_VERSION);
        let initial = answer.data.unwrap().listeners;
        let events: Vec<ListenerEvent> =
            include_str!("../../../contract/v1/net-listeners-watch.jsonl")
                .lines()
                .map(read)
                .collect();
        let [
            ListenerEvent::Snapshot {
                contract,
                listeners,
            },
            ListenerEvent::Listening(new),
            ListenerEvent::Changed(updated),
            ListenerEvent::Closed(gone),
        ] = events.as_slice()
        else {
            panic!("expected a snapshot and three updates");
        };
        assert_eq!(*contract, CONTRACT_VERSION);
        assert_eq!(*listeners, initial);
        assert_eq!(updated.key(), initial[0].key());
        assert_ne!(updated.processes, initial[0].processes);
        assert_eq!(new, gone);
    }
}
