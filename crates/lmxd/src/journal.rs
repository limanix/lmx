//! Label process output and terminal summaries for `lmx logs` and `lmx history`.

use crate::{runs::Tracked, tasks::Kind};
use lmx_model::RunSummary;
use solti::runtime::{OutputSink, Record, Stream};
use std::sync::Arc;

/// Inline journal route for a single execution, independent of the slot key.
#[derive(Debug, Clone)]
pub(crate) struct Journal {
    /// Unique within one daemon lifetime.
    task: String,
    /// Stable public operation kind.
    kind: Kind,
    /// Use one ID for both live output and retained records.
    run: Arc<Tracked>,
}

impl Journal {
    /// Bind this sink to an admitted task.
    pub(crate) fn new(task: String, kind: Kind, run: Arc<Tracked>) -> Self {
        Self { task, kind, run }
    }

    /// Publish one terminal record even for tasks with no output.
    pub(crate) fn finished(&self, code: Option<i32>) {
        let task = &self.task;
        let kind = self.kind.name();
        if let Some(code) = code {
            tracing::info!(
                target: "lmxd::task",
                lmx_task = %task, lmx_kind = kind, lmx_run_id = %self.run.id, exit_code = code,
                "task run finished with exit status {code}"
            );
        } else {
            tracing::info!(
                target: "lmxd::task",
                lmx_task = %task, lmx_kind = kind, lmx_run_id = %self.run.id,
                "task run finished"
            );
        }
    }
}

impl OutputSink for Journal {
    fn write(&self, record: Record<'_>) {
        let task = &self.task;
        let kind = self.kind.name();
        self.run.line(record.stream, record.bytes);
        let line = String::from_utf8_lossy(record.bytes);
        match record.stream {
            Stream::Stdout => {
                tracing::info!(
                    target: "lmxd::task",
                    lmx_task = %task, lmx_kind = kind, lmx_run_id = %self.run.id,
                    "{line}"
                )
            }
            Stream::Stderr | Stream::Message => {
                tracing::warn!(
                    target: "lmxd::task",
                    lmx_task = %task, lmx_kind = kind, lmx_run_id = %self.run.id,
                    "{line}"
                )
            }
            _ => {}
        }
    }
}

/// One structured result per operation, including failures before process launch.
/// The summary has no environment values, free-form errors or process output.
pub(crate) fn completed(run: &RunSummary) {
    let summary = match serde_json::to_string(run) {
        Ok(summary) => summary,
        Err(error) => {
            tracing::warn!(%error, "cannot encode the operation result");
            return;
        }
    };
    tracing::info!(
        lmx_task = %run.task,
        lmx_kind = %run.kind,
        lmx_run_id = %run.run_id,
        lmx_generation = run.generation.as_deref(),
        lmx_event = "finished",
        lmx_summary = %summary,
        "operation {} finished ({}) in {} ms", run.run_id, run.state.as_str(), run.duration_ms
    );
}
