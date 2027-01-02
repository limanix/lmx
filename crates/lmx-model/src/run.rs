//! Read-only views of operations owned by lmxd.

use serde::{Deserialize, Serialize};

use crate::{ApplyPhase, ErrorCode, OutputStream};

/// A daemon nonce followed by a zero-padded sequence number, both in lowercase hex.
#[must_use]
pub fn valid_run_id(id: &str) -> bool {
    (24..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Lifecycle of a single accepted operation, independent of the generation it may build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Admitted but waiting for execution.
    Pending,
    /// An operation is in progress.
    Running,
    /// Completed successfully.
    Success,
    /// Completed with an error.
    Failed,
    /// Stopped by cancellation.
    Cancelled,
}

impl RunState {
    /// Name in the host contract.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether this operation has a final result.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Success | Self::Failed | Self::Cancelled)
    }
}

/// A public operation snapshot. It never includes process output or environment values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    /// Stable identity shared by the operation and its journal entries.
    pub run_id: String,
    /// Human-readable task name, unique only within one daemon lifetime.
    pub task: String,
    /// Public operation kind, such as SystemApply.
    pub kind: String,
    /// Target generation of a system operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Current or terminal lifecycle state.
    pub state: RunState,
    /// Current or last phase of an apply, once it reaches reserve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<ApplyPhase>,
    /// Time of admission in milliseconds since the Unix epoch.
    pub started_at: u64,
    /// Elapsed milliseconds since admission, including queue time.
    pub duration_ms: u64,
    /// Stable failure code, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    /// Exit status of an unsuccessful process, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Result of listing active operations or reading their history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunList {
    /// One snapshot per operation.
    pub operations: Vec<RunSummary>,
}

/// One change during a read-only watch. The CLI wraps the final snapshot in an envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WatchEvent {
    /// Initial state, a change of state or step, or the final result.
    Snapshot {
        /// The state at this point in the operation.
        operation: RunSummary,
    },
    /// A process line requested by a privileged watcher.
    Output {
        /// The originating stream.
        stream: OutputStream,
        /// The line without its newline.
        line: String,
        /// Whether the line was shortened.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    /// The watcher missed updates or oversized output lines.
    Lagged {
        /// How many entries were skipped.
        skipped: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CONTRACT_VERSION, Envelope};

    fn read<T: serde::de::DeserializeOwned + Serialize>(line: &str) -> T {
        let answer: T = serde_json::from_str(line).expect("decode example");
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            serde_json::from_str::<serde_json::Value>(line).unwrap()
        );
        answer
    }

    #[test]
    fn operation_examples_agree_on_the_same_run() {
        let list: Envelope<RunList> = read(include_str!("../../../contract/v1/op.json"));
        let show: Envelope<RunSummary> = read(include_str!("../../../contract/v1/op-show.json"));
        let history: Envelope<RunList> = read(include_str!("../../../contract/v1/history.json"));
        let stream = include_str!("../../../contract/v1/op-watch.jsonl");
        let mut lines = stream.lines();
        let last: Envelope<RunSummary> = read(lines.next_back().unwrap());
        for contract in [
            list.contract,
            show.contract,
            history.contract,
            last.contract,
        ] {
            assert_eq!(contract, CONTRACT_VERSION);
        }
        let active = show.data.unwrap();
        assert!(valid_run_id(&active.run_id));
        assert_eq!(list.data.unwrap().operations, std::slice::from_ref(&active));
        let first: WatchEvent = read(lines.next().unwrap());
        assert_eq!(
            first,
            WatchEvent::Snapshot {
                operation: active.clone()
            }
        );
        for line in lines {
            let _: WatchEvent = read(line);
        }
        let terminal = last.data.unwrap();
        assert_eq!(terminal.run_id, active.run_id);
        assert_eq!(terminal.state, RunState::Failed);
        assert_eq!(terminal.error_code, Some(ErrorCode::ApplyBuildFailed));
        let runs = history.data.unwrap().operations;
        assert!(runs.iter().all(|run| run.state.is_terminal()));
        assert_eq!(runs[0], terminal);
    }
}
