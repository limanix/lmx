//! Preserve the task and kind fields consumed by `lmx logs` across boots.
use crate::tasks::Kind;
use solti::runtime::{OutputSink, Record, Stream};

/// Inline journal route for a single execution, independent of the slot key.
#[derive(Debug, Clone)]
pub(crate) struct Journal {
    /// Unique within one daemon lifetime.
    task: String,
    /// Stable public operation kind.
    kind: Kind,
}

impl Journal {
    /// Bind this sink to an admitted task.
    pub(crate) fn new(task: String, kind: Kind) -> Self {
        Self { task, kind }
    }

    /// Publish one terminal record even for tasks with no output.
    pub(crate) fn finished(&self, code: Option<i32>) {
        let task = &self.task;
        let kind = self.kind.name();
        if let Some(code) = code {
            tracing::info!(target:"lmxd::task",lmx_task=%task,lmx_kind=kind,exit_code=code,"task run finished with exit status {code}");
        } else {
            tracing::info!(target:"lmxd::task",lmx_task=%task,lmx_kind=kind,"task run finished");
        }
    }
}

impl OutputSink for Journal {
    fn write(&self, record: Record<'_>) {
        let task = &self.task;
        let kind = self.kind.name();
        let line = String::from_utf8_lossy(record.bytes);
        match record.stream {
            Stream::Stdout => {
                tracing::info!(target:"lmxd::task",lmx_task=%task,lmx_kind=kind,"{line}")
            }
            Stream::Stderr | Stream::Message => {
                tracing::warn!(target:"lmxd::task",lmx_task=%task,lmx_kind=kind,"{line}")
            }
            _ => {}
        }
    }
}
