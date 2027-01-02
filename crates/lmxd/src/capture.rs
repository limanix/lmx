//! Receivers of process output for builds, health checks and finalization.

use crate::apply::Run;
use solti::runtime::{Output, OutputSink, Record, Stream};
use std::sync::{Arc, Mutex, PoisonError};

/// The owner selects one receiver in addition to the journal.
pub(crate) enum Capture {
    /// Store operations only write to the journal.
    None,
    /// Forward build output and report dropped lines to followers.
    Build(Arc<Run>),
    /// Keep the last diagnostic for the observer.
    Diagnostic(LastLine),
}

impl Capture {
    /// Attach the receiver before starting the process.
    pub(crate) fn output(&self) -> Output {
        match self {
            Self::None => Output::default(),
            Self::Diagnostic(last) => Output::new(last.clone()),
            Self::Build(run) => {
                let run = Arc::clone(run);
                Output::new(move |record: Record<'_>| run.forward(record))
            }
        }
    }
}

/// Retain just the last nonempty process line, regardless of stream.
#[derive(Clone, Default)]
pub(crate) struct LastLine(Arc<Mutex<Option<String>>>);

impl LastLine {
    /// Take the diagnostic after task completion.
    pub(crate) fn take(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl OutputSink for LastLine {
    fn write(&self, record: Record<'_>) {
        if matches!(record.stream, Stream::Stdout | Stream::Stderr) {
            let text = String::from_utf8_lossy(record.bytes);
            if !text.trim().is_empty() {
                *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(text.into_owned());
            }
        }
    }
}
