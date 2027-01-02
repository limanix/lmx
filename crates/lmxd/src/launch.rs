//! Keyed admission and mapping typed completions to guest operation failures.
use crate::{
    capture::Capture,
    runs::{Registry, Tracked},
    tasks::{Error, Input, Kind, Operation},
};
use lmx_model::{ErrorCode, RunState};
use solti::{
    process,
    runner::{self, Admission},
    runtime::{AttemptError, TaskError},
};
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::task::JoinSet;

/// The owner shares one bounded runner across all slots.
pub(crate) struct Tasks {
    /// Execution and keyed admission belong to the SDK.
    pub(crate) executor: runner::Runner<Input, (), Error>,
    /// Public observations outlive the initiating RPC.
    pub(crate) runs: Arc<Registry>,
    /// Waiters for admitted jobs, including fire-and-forget roots reports.
    completions: Mutex<JoinSet<()>>,
}

impl Tasks {
    /// Start one runner and one scope for unique run IDs.
    pub(crate) fn new(
        workload: impl solti::Workload<Input, Output = (), Error = Error>,
        config: runner::Config,
    ) -> Result<Self, crate::Error> {
        let nonce = getrandom::u64().map_err(crate::Error::Nonce)?;
        Ok(Self {
            executor: runner::Runner::new(workload, config)?,
            runs: Arc::new(Registry::new(nonce)),
            completions: Mutex::default(),
        })
    }

    /// Drain terminal records too. The runner itself only waits for the jobs.
    pub(crate) async fn shutdown(&self) {
        self.executor.shutdown().await;
        let mut completions = std::mem::take(
            &mut *self
                .completions
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        while completions.join_next().await.is_some() {}
    }
}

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
    run: &Arc<Tracked>,
) -> Result<Job, String> {
    let (slot, admission, timeout) = placement(&operation);
    let kind = operation.kind();
    let input = Input {
        run: Arc::clone(run),
        name: name.to_owned(),
        operation,
        timeout,
        capture,
    };
    // Serialize registration with joins and the shutdown drain. The job may already
    // have completed by the time submit returns. Its handle retains the result.
    let mut completions = tasks
        .completions
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let job = tasks
        .executor
        .submit(slot, name, input, admission)
        .map_err(|error| error.to_string())?;
    // Apply owns its entire lifetime, including reserve and environment installation.
    // A joined collection has the first submitter's task name and observer.
    if kind != Kind::SystemApply && job.name() == name {
        tasks.runs.admit(run);
        let runs = Arc::clone(&tasks.runs);
        let handle = job.clone();
        while completions.try_join_next().is_some() {}
        completions.spawn(async move {
            let _ = observe(&runs, &handle).await;
        });
    }
    Ok(job)
}

/// A caller that waits for a standalone process must see the same result in
/// `op` immediately. Its detached monitor also waits in case the caller leaves.
/// The registry retires the original task once, including when callers joined it.
pub(crate) async fn observe(runs: &Registry, job: &Job) -> Result<(), Ended> {
    let result = finished(job).await;
    match &result {
        Ok(()) => runs.finish(job.name(), RunState::Success, None, None),
        Err(ended) if ended.cancelled => {
            runs.finish(job.name(), RunState::Cancelled, None, ended.exit_code)
        }
        Err(ended) => {
            let code = match Kind::of_task(job.name()) {
                Some(Kind::SystemHealth) => Some(ErrorCode::SystemDegraded),
                Some(Kind::SystemFinalize) => Some(ErrorCode::FinalizeFailed),
                _ => None,
            };
            runs.finish(job.name(), RunState::Failed, code, ended.exit_code);
        }
    }
    result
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn only_admitted_jobs_are_visible_and_detached_jobs_report_their_result() {
        let release = Arc::new(Notify::new());
        let gate = Arc::clone(&release);
        let tasks = Tasks::new(
            move |_: solti::Context, input: Input| {
                let gate = Arc::clone(&gate);
                async move {
                    input.run.progress(RunState::Running, None);
                    match input.operation {
                        Operation::Finalize => gate.notified().await,
                        Operation::Health => return Err(Error::Unavailable),
                        _ => {}
                    }
                    Ok(())
                }
            },
            Default::default(),
        )
        .unwrap();
        let submit = |task, operation: Operation, generation| {
            let run = tasks.runs.prepare(task, operation.kind(), generation);
            let result = start(&tasks, task, operation, Capture::None, &run);
            (run, result)
        };
        let (first, job) = submit("system-finalize-1", Operation::Finalize, Some("g1"));
        let job = job.unwrap();
        let (rejected, next) = submit("system-finalize-2", Operation::Finalize, Some("g1"));
        assert!(next.is_err());
        assert!(tasks.runs.list(&rejected.id).is_none());
        release.notify_one();
        observe(&tasks.runs, &job).await.unwrap();
        assert_eq!(
            tasks.runs.list(&first.id).unwrap()[0].state,
            RunState::Success
        );

        let (health, check) = submit("system-health-3", Operation::Health, Some("g1"));
        assert!(observe(&tasks.runs, &check.unwrap()).await.is_err());
        let reports = tasks.runs.list(&health.id).unwrap();
        assert_eq!(reports[0].error_code, Some(ErrorCode::SystemDegraded));
        assert_eq!(reports[0].generation.as_deref(), Some("g1"));

        let (roots, job) = submit("store-roots-1", Operation::Roots, None);
        drop(job.unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tasks.runs.list(&roots.id).unwrap()[0].state.is_terminal() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached report completed");
        assert_eq!(
            tasks.runs.list(&roots.id).unwrap()[0].state,
            RunState::Success
        );
        tasks.shutdown().await;
        assert!(tasks.runs.list("").unwrap().is_empty());
    }
}
