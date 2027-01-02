//! Keyed admission and mapping typed completions to guest operation failures.
use crate::{
    capture::Capture,
    tasks::{Error, Input, Operation},
};
use solti::{
    process,
    runner::{self, Admission},
    runtime::{AttemptError, TaskError},
};
use std::time::Duration;

/// The owner shares one bounded runner across all slots.
pub(crate) type Tasks = runner::Runner<Input, (), Error>;
/// Independent execution handle. Labels are never used for cancellation.
pub(crate) type Job = runner::Job<(), Error>;

/// Derive scheduling and deadlines from the approved operation in one place.
/// Collection callers share the first job and its priority. A build waits for
/// an ongoing finalize, but a new finalize cannot jump ahead of a build.
fn placement(operation: &Operation) -> (&'static str, Admission, Option<Duration>) {
    match operation {
        Operation::Collect(_) => (
            "store",
            Admission::Join("collection".into()),
            Some(Duration::from_secs(2 * 60 * 60)),
        ),
        Operation::Roots => (
            "store",
            Admission::Queue,
            Some(Duration::from_secs(10 * 60)),
        ),
        Operation::Apply(_) => ("system", Admission::Queue, None),
        Operation::Finalize => (
            "system",
            Admission::Reject,
            Some(Duration::from_secs(5 * 60)),
        ),
        Operation::Health => (
            "health",
            Admission::Queue,
            Some(Duration::from_secs(2 * 60)),
        ),
    }
}

/// Information needed by the public failure envelopes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ended {
    /// The job was cancelled before or during execution.
    pub(crate) cancelled: bool,
    /// Exit status for an unsuccessful process exit.
    pub(crate) exit_code: Option<i32>,
    /// A safe explanation for the caller.
    pub(crate) message: String,
}

/// Attach outputs before admission so short-lived processes lose no lines.
pub(crate) fn start(
    tasks: &Tasks,
    name: &str,
    operation: Operation,
    capture: Capture,
) -> Result<Job, String> {
    let (slot, admission, timeout) = placement(&operation);
    let input = Input {
        name: name.to_owned(),
        operation,
        timeout,
        capture,
    };
    tasks
        .submit(slot, name, input, admission)
        .map_err(|error| error.to_string())
}

/// Await a typed result while the runner keeps ownership of the job.
pub(crate) async fn finished(job: &Job) -> Result<(), Ended> {
    let done = job.wait().await.map_err(|error| Ended {
        cancelled: matches!(error, runner::Error::Cancelled),
        exit_code: None,
        message: error.to_string(),
    })?;
    let Err(error) = &done.result else {
        return Ok(());
    };
    let task_error = match error {
        TaskError::Failed {
            error: AttemptError::Task { error, .. },
            ..
        } => Some(error),
        _ => None,
    };
    Err(Ended {
        cancelled: done.stop_reason.is_some()
            || matches!(task_error, Some(Error::Process(process::Error::Cancelled))),
        exit_code: match task_error {
            Some(Error::Process(process::Error::Exit(status))) => status.code(),
            _ => None,
        },
        message: task_error.map_or_else(|| error.to_string(), ToString::to_string),
    })
}
