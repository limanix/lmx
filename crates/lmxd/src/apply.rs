//! The apply operation: building a requested generation for the next boot.
//!
//! The host provides inputs at `/mnt/limanix/<generation>` and asks for them by generation. An apply
//! makes room in the store, runs `nixos-rebuild boot` as a `SystemApply` task, then installs the
//! generation's environment. The apply belongs to `lmxd`: a caller that disconnects only stops
//! following it, and asking again attaches to the running one. Its state lives in memory; after a
//! reboot the generation markers tell what was built.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as SyncMutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use lmx_model::{
    Apply, ApplyEvent, ApplyPhase, ApplyState, BuildFailure, CancelApply, ErrorBody, ErrorCode,
    OutputStream, RunState,
};
use serde_json::{Map, Value};
use solti::runtime::{Record, Stream};
use tokio::sync::{Mutex, broadcast, watch};

use crate::{
    capture::Capture,
    environment,
    launch::{self, Ended, Tasks},
    paths::{self, MOUNT_READ, Paths},
    runs::{Registry, Tracked},
    store::Store,
    tasks::{Kind, Operation},
};

/// Messages kept for a follower that falls behind; older ones are reported as lagged.
const BACKLOG: usize = 1024;

/// Keep the same 4 KiB prefix per output event as earlier LMX releases.
pub(crate) const OUTPUT_PREFIX: usize = 4096;

/// What `nix` prints, in lowercase, when the disk is full.
const DISK_FULL: &[u8] = b"no space left on device";

/// A message to the followers of an apply.
#[derive(Clone, Debug)]
pub(crate) enum Message {
    /// Progress.
    Event(ApplyEvent),
    /// How the apply ended; nothing follows.
    Outcome(Result<Apply, ErrorBody>),
}

/// How a caller joins an apply.
#[derive(Debug)]
pub(crate) enum Joined {
    /// The apply runs; its messages arrive until the outcome.
    Following(broadcast::Receiver<Message>),
    /// The apply has an outcome already.
    Done(Result<Apply, ErrorBody>),
}

/// Followers' channel and outcome of a run, under one lock so a new follower misses neither.
#[derive(Debug)]
struct Progress {
    /// Channel to the followers.
    messages: broadcast::Sender<Message>,
    /// The outcome, once there is one.
    outcome: Option<Result<Apply, ErrorBody>>,
}

/// One apply of a generation.
#[derive(Debug)]
pub(crate) struct Run {
    /// The generation being applied.
    generation: String,
    /// Immutable input directory of the accepted generation.
    inputs: PathBuf,
    /// Name of the run and of its build task.
    name: String,
    /// The same run is visible during reserve, build and environment installation.
    tracked: Arc<Tracked>,
    /// Followers and outcome.
    progress: SyncMutex<Progress>,
    /// Becomes `true` when the apply is cancelled.
    cancelled: watch::Sender<bool>,
    /// Set directly by the output sink, even if every follower lagged.
    full: AtomicBool,
}

impl Run {
    /// A run of `generation` named `name`, without followers.
    fn new(registry: &Registry, generation: &str, name: String, inputs: PathBuf) -> Self {
        let tracked = registry.prepare(&name, Kind::SystemApply, Some(generation));
        registry.admit(&tracked);
        Self {
            tracked,
            generation: generation.to_owned(),
            inputs,
            name,
            progress: SyncMutex::new(Progress {
                messages: broadcast::channel(BACKLOG).0,
                outcome: None,
            }),
            cancelled: watch::Sender::new(false),
            full: AtomicBool::new(false),
        }
    }

    /// The followers and outcome, locked.
    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the followers about `event`.
    fn event(&self, event: ApplyEvent) {
        if let ApplyEvent::Phase { phase } = &event {
            let state = if *phase == ApplyPhase::Build {
                RunState::Pending
            } else {
                RunState::Running
            };
            self.tracked.progress(state, Some(*phase));
        }
        let _ = self.progress().messages.send(Message::Event(event));
    }

    /// Records the outcome and tells the followers.
    fn finish(&self, registry: &Registry, outcome: Result<Apply, ErrorBody>) {
        let mut progress = self.progress();
        progress.outcome = Some(outcome.clone());
        // A zero exit from nixos-rebuild alone does not mean the apply succeeded.
        let (state, code, exit) = match &outcome {
            Ok(_) => (RunState::Success, None, None),
            Err(error) => {
                let state = if error.code == ErrorCode::ApplyCancelled {
                    RunState::Cancelled
                } else {
                    RunState::Failed
                };
                let exit = error
                    .details
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .and_then(|n| n.try_into().ok());
                (state, Some(error.code.clone()), exit)
            }
        };
        registry.finish(&self.name, state, code, exit);
        let _ = progress.messages.send(Message::Outcome(outcome));
    }

    /// Joins the run as a follower, or returns its outcome.
    fn join(&self) -> Joined {
        let progress = self.progress();
        match &progress.outcome {
            Some(outcome) => Joined::Done(outcome.clone()),
            None => Joined::Following(progress.messages.subscribe()),
        }
    }

    /// Whether the run has no outcome yet.
    fn running(&self) -> bool {
        self.progress().outcome.is_none()
    }

    /// Whether the run was cancelled.
    fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// Observe cancellation even when the request preceded subscription.
    async fn cancelled(&self) {
        let mut cancel = self.cancelled.subscribe();
        let _ = cancel.wait_for(|cancelled| *cancelled).await;
    }

    /// Report lines the process reader had to discard whole.
    pub(crate) fn skipped(&self, skipped: u64) {
        self.event(ApplyEvent::Lagged { skipped });
    }

    /// Inspect the complete accepted line before bounding the followers' copy.
    pub(crate) fn forward(&self, record: Record<'_>) {
        let stream = match record.stream {
            Stream::Stderr => OutputStream::Stderr,
            Stream::Stdout => OutputStream::Stdout,
            _ => return,
        };
        if record
            .bytes
            .windows(DISK_FULL.len())
            .any(|part| part.eq_ignore_ascii_case(DISK_FULL))
        {
            self.full.store(true, Ordering::Relaxed);
        }
        let end = record.bytes.len().min(OUTPUT_PREFIX);
        self.event(ApplyEvent::Output {
            stream,
            line: String::from_utf8_lossy(&record.bytes[..end]).into_owned(),
            truncated: end < record.bytes.len(),
        });
    }
}

/// What an apply request does.
#[derive(Debug)]
enum Decision<'a> {
    /// An apply of the requested generation runs: attach to it.
    Join(&'a Arc<Run>),
    /// An apply of another generation runs: stop it, then decide again.
    Replace(&'a Arc<Run>),
    /// Start an apply.
    Start,
}

/// What a request for `requested` does, given the running apply.
fn decide<'a>(requested: &str, running: Option<&'a Arc<Run>>) -> Decision<'a> {
    match running {
        Some(run) if run.generation == requested => Decision::Join(run),
        Some(run) => Decision::Replace(run),
        None => Decision::Start,
    }
}

/// Applies generations, one at a time.
pub(crate) struct Applier {
    /// Runner of the build task.
    runner: Arc<Tasks>,
    /// Store operations, for the reserve before a build.
    store: Arc<Store>,
    /// Guest locations.
    paths: Paths,
    /// Group of the installed environment files.
    gid: u32,
    /// Number of the last run, for unique task names.
    created: AtomicU64,
    /// The latest apply.
    current: Mutex<Option<Arc<Run>>>,
    /// Closes admission and reports interrupted applies as owner unavailable.
    stopping: AtomicBool,
}

impl Applier {
    /// An applier that runs its builds in `runner`.
    pub(crate) fn new(runner: Arc<Tasks>, store: Arc<Store>, paths: Paths, gid: u32) -> Self {
        Self {
            runner,
            store,
            paths,
            gid,
            created: AtomicU64::new(0),
            current: Mutex::new(None),
            stopping: AtomicBool::new(false),
        }
    }

    /// Starts apply of `generation`, or joins the running one.
    ///
    /// The candidate directory must have the requested generation's marker. An apply of another
    /// generation is cancelled first, and the decision made again once it stopped.
    pub(crate) async fn apply(self: &Arc<Self>, generation: &str) -> Result<Joined, ErrorBody> {
        let mut current = self.current.lock().await;
        loop {
            if self.stopping.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let (located, requested) = (self.paths.clone(), generation.to_owned());
            let inputs = paths::blocking(move || located.candidate(&requested)).await;
            if self.stopping.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let inputs = inputs
                .ok_or_else(|| unanswered(generation))?
                .map_err(|found| mismatch(generation, found.as_deref()))?;
            let running = current.clone().filter(|run| run.running());
            match decide(generation, running.as_ref()) {
                Decision::Join(run) => return Ok(run.join()),
                Decision::Replace(run) => self.stop(run).await,
                Decision::Start => {
                    let number = self.created.fetch_add(1, Ordering::Relaxed) + 1;
                    let name = format!("{}-{number}", Kind::SystemApply.task_prefix());
                    let run = Arc::new(Run::new(&self.runner.runs, generation, name, inputs));
                    let joined = run.join();
                    *current = Some(Arc::clone(&run));
                    tokio::spawn(Arc::clone(self).drive(run));
                    return Ok(joined);
                }
            }
        }
    }

    /// Cancels the running apply of `generation` and waits until it stops.
    pub(crate) async fn cancel(&self, generation: &str) -> CancelApply {
        let current = self.current.lock().await.clone();
        let Some(run) = current.filter(|run| run.generation == generation && run.running()) else {
            return CancelApply { cancelled: false };
        };
        self.stop(&run).await;
        CancelApply { cancelled: true }
    }

    /// Closes admission and waits for the last apply, even without followers.
    /// A completed build still installs its environment before publishing the outcome.
    pub(crate) async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let current = self.current.lock().await.clone();
        if let Some(run) = current.filter(|run| run.running()) {
            self.stop(&run).await;
        }
    }

    /// Cancels `run`, and its build task once it exists, and waits until the run has an outcome.
    async fn stop(&self, run: &Run) {
        let joined = run.join();
        run.cancelled.send_replace(true);
        if let Joined::Following(mut messages) = joined {
            loop {
                match messages.recv().await {
                    Ok(Message::Outcome(_)) | Err(broadcast::error::RecvError::Closed) => break,
                    Ok(Message::Event(_)) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        }
    }

    /// Runs the steps of `run` and records its outcome.
    async fn drive(self: Arc<Self>, run: Arc<Run>) {
        run.tracked.progress(RunState::Running, None);
        let (task, kind, generation) = (
            run.name.as_str(),
            Kind::SystemApply.name(),
            run.generation.as_str(),
        );
        tracing::info!(
            lmx_task = task,
            lmx_run_id = %run.tracked.id,
            lmx_kind = kind,
            lmx_generation = generation,
            "applying generation {generation}"
        );
        let steps = tokio::spawn({
            let applier = Arc::clone(&self);
            let run = Arc::clone(&run);
            async move { applier.steps(&run).await }
        });
        let mut outcome = steps.await.unwrap_or_else(|error| {
            Err(failure(
                ErrorCode::ApplyBuildFailed,
                format!("The apply stopped unexpectedly: {error}"),
            ))
        });

        if outcome.is_err() && self.stopping.load(Ordering::Relaxed) {
            outcome = Err(stopped());
        }
        match &outcome {
            Ok(_) => tracing::info!(
                lmx_task = task,
                lmx_run_id = %run.tracked.id,
                lmx_kind = kind,
                lmx_generation = generation,
                "built generation {generation}"
            ),
            Err(error) if error.code == ErrorCode::ApplyCancelled => tracing::info!(
                lmx_task = task,
                lmx_run_id = %run.tracked.id,
                lmx_kind = kind,
                lmx_generation = generation,
                "apply of generation {generation} cancelled"
            ),
            Err(error) => tracing::warn!(
                lmx_task = task,
                lmx_run_id = %run.tracked.id,
                lmx_kind = kind,
                lmx_generation = generation,
                error = error.message,
                "apply of generation {generation} failed: {}",
                error.message
            ),
        }
        run.finish(&self.runner.runs, outcome);
    }

    /// Reserve and build, then finish installing the environment after a successful build.
    async fn steps(&self, run: &Arc<Run>) -> Result<Apply, ErrorBody> {
        stop_if_cancelled(run)?;
        environment::validate(&run.inputs).map_err(environment_failed)?;

        run.event(ApplyEvent::Phase {
            phase: ApplyPhase::Reserve,
        });

        tokio::select! {
            reserved = self.store.reserve() => {
                if let Err(warning) = reserved {
                    run.event(ApplyEvent::Warning {
                        code: warning.code,
                        message: warning.message,
                    });
                }
            }
            () = run.cancelled() => return Err(cancelled()),
        }

        run.event(ApplyEvent::Phase {
            phase: ApplyPhase::Build,
        });
        let built = self.build(run).await?;
        run.event(ApplyEvent::Phase {
            phase: ApplyPhase::Environment,
        });
        self.install_environment(&run.inputs)?;
        Ok(built)
    }

    /// Installs the environment after a successful build, including a retry of a built generation.
    fn install_environment(&self, inputs: &Path) -> Result<(), ErrorBody> {
        environment::install(&self.paths, inputs, self.gid).map_err(environment_failed)
    }

    /// Runs `nixos-rebuild boot` and passes its output to the followers.
    async fn build(&self, run: &Arc<Run>) -> Result<Apply, ErrorBody> {
        stop_if_cancelled(run)?;
        let name = run.name.as_str();
        let task = launch::start(
            &self.runner,
            name,
            Operation::Apply(run.generation.clone()),
            Capture::Build(Arc::clone(run)),
            &run.tracked,
        )
        .map_err(|error| {
            failure(
                ErrorCode::ApplyBuildFailed,
                format!("The build cannot start: {error}"),
            )
        })?;
        tracing::info!(
            lmx_task = name,
            lmx_run_id = %run.tracked.id,
            lmx_kind = Kind::SystemApply.name(),
            lmx_generation = run.generation,
            "building generation {}",
            run.generation
        );
        let result = tokio::select! {
            biased;
            () = run.cancelled() => {
                task.cancel();
                launch::finished(&task).await
            },
            finished = launch::finished(&task) => finished,
        };
        match result {
            Ok(()) => Ok(restart_required(&run.generation)),
            Err(ended) if run.is_cancelled() || ended.cancelled => Err(cancelled()),
            Err(ended) => Err(build_failed(
                &ended,
                self.store.shortage(run.full.load(Ordering::Relaxed)),
            )),
        }
    }
}

/// The answer for a generation that is built and needs a restart.
fn restart_required(generation: &str) -> Apply {
    Apply {
        generation: generation.to_owned(),
        state: ApplyState::RestartRequired,
    }
}

/// A failure with `code` and `message`, without details.
fn failure(code: ErrorCode, message: String) -> ErrorBody {
    ErrorBody {
        code,
        message,
        details: Map::new(),
    }
}

/// An environment file could not be read, staged or installed.
fn environment_failed(error: std::io::Error) -> ErrorBody {
    failure(
        ErrorCode::ApplyEnvironmentFailed,
        format!("The environment files cannot be installed: {error}"),
    )
}

/// The failure of an apply whose candidate marker does not match the requested generation.
fn mismatch(requested: &str, mounted: Option<&str>) -> ErrorBody {
    let mut error = failure(
        ErrorCode::GenerationMismatch,
        format!(
            "Generation {requested} does not match the marker at /mnt/limanix/{requested} ({}).",
            mounted.unwrap_or("none")
        ),
    );
    error.details.insert("requested".into(), requested.into());
    error
        .details
        .insert("mounted".into(), mounted.map_or(Value::Null, Value::from));
    error
}

/// The failure of an apply whose candidate marker was not read in time, as on a host mount that
/// stopped answering.
fn unanswered(requested: &str) -> ErrorBody {
    let mut error = failure(
        ErrorCode::GenerationMismatch,
        format!(
            "The marker at /mnt/limanix/{requested} was not read within {MOUNT_READ:?}; the host \
             mount does not answer."
        ),
    );
    error.details.insert("requested".into(), requested.into());
    error.details.insert("mounted".into(), Value::Null);
    error
}

/// The failure of a cancelled apply.
fn cancelled() -> ErrorBody {
    failure(ErrorCode::ApplyCancelled, "The apply was cancelled.".into())
}

/// The owner stopped before it could accept or complete the apply.
fn stopped() -> ErrorBody {
    failure(
        ErrorCode::OwnerUnavailable,
        "lmxd stopped before the apply ended; apply the generation again.".into(),
    )
}

/// Stops the apply when it was cancelled.
fn stop_if_cancelled(run: &Run) -> Result<(), ErrorBody> {
    if run.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// The failure of a build that ended as `ended`; `disk` is the usage of a full disk.
fn build_failed(ended: &Ended, disk: Option<lmx_model::DiskUsage>) -> ErrorBody {
    let message = ended.exit_code.map_or_else(
        || format!("nixos-rebuild failed: {}", ended.message),
        |code| format!("nixos-rebuild failed with exit status {code}."),
    );
    let details = BuildFailure {
        exit_code: ended.exit_code,
        disk,
    };
    let mut error = failure(ErrorCode::ApplyBuildFailed, message);
    if let Ok(Value::Object(details)) = serde_json::to_value(details) {
        error.details = details;
    }
    error
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn shutdown_waits_for_a_detached_successful_build_to_install_its_environment()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::MetadataExt, time::Duration};

        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path().into());
        let inputs = paths.generation("g1").expect("valid generation");
        fs::create_dir_all(inputs.join("flake"))?;
        fs::write(inputs.join("flake/runtime.json"), r#"{"generation":"g1"}"#)?;
        fs::write(inputs.join("environment"), "A=1")?;
        fs::write(inputs.join("environment.sh"), "export A=1")?;

        // Simulate a build which has committed when the stop request reaches it.
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&started);
        let runner = Arc::new(Tasks::new(
            move |ctx: solti::Context, _: crate::tasks::Input| {
                signal.notify_one();
                async move {
                    ctx.cancelled().await;
                    Ok(())
                }
            },
            Default::default(),
        )?);
        let store = Arc::new(Store::new(
            Arc::clone(&runner),
            lmx_model::DiskPolicy {
                minimum_percent: 0,
                collect_percent: 0,
            },
            Arc::new(|| Err("no usage available".into())),
        ));
        let applier = Arc::new(Applier::new(
            Arc::clone(&runner),
            store,
            paths.clone(),
            root.path().metadata()?.gid(),
        ));
        drop(applier.apply("g1").await.expect("accepted"));
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, started.notified()).await?;
        tokio::time::timeout(limit, applier.shutdown()).await?;
        let run = applier
            .current
            .lock()
            .await
            .clone()
            .expect("accepted apply");
        assert!(matches!(run.join(), Joined::Done(Ok(_))));
        assert_eq!(
            fs::read_to_string(paths.environment().join("environment"))?,
            "A=1"
        );
        assert_eq!(
            applier.apply("g1").await.expect_err("closed").code,
            ErrorCode::OwnerUnavailable
        );
        runner.shutdown().await;
        Ok(())
    }

    #[test]
    fn decides_between_join_replace_and_start() {
        let g1 = Arc::new(Run::new(
            &Registry::new(0),
            "g1",
            "system-apply-1".into(),
            "/mnt/limanix/g1".into(),
        ));
        let g2 = Arc::new(Run::new(
            &Registry::new(0),
            "g2",
            "system-apply-2".into(),
            "/mnt/limanix/g2".into(),
        ));
        assert!(matches!(decide("g2", None), Decision::Start));
        assert!(matches!(decide("g2", Some(&g2)), Decision::Join(_)));
        assert!(matches!(decide("g2", Some(&g1)), Decision::Replace(_)));
    }

    #[test]
    fn a_mismatch_names_both_generations() {
        let error = mismatch("g2", Some("g1"));
        assert_eq!(error.code, ErrorCode::GenerationMismatch);
        assert_eq!(
            Value::Object(error.details),
            json!({"requested": "g2", "mounted": "g1"})
        );
        assert_eq!(
            Value::Object(mismatch("g2", None).details)["mounted"],
            Value::Null
        );
    }

    #[test]
    fn a_failed_build_reports_its_exit_status() {
        let ended = Ended {
            cancelled: false,
            exit_code: Some(1),
            message: "process exited with non-zero code: 1".into(),
        };
        let error = build_failed(&ended, None);
        assert_eq!(error.message, "nixos-rebuild failed with exit status 1.");
        assert_eq!(Value::Object(error.details), json!({"exit_code": 1}));
    }

    #[tokio::test]
    async fn a_follower_that_joins_first_sees_every_message() {
        let registry = Registry::new(0);
        let run = Run::new(
            &registry,
            "g1",
            "system-apply-1".into(),
            "/mnt/limanix/g1".into(),
        );
        let Joined::Following(mut messages) = run.join() else {
            panic!("a new run has no outcome");
        };
        run.event(ApplyEvent::Phase {
            phase: ApplyPhase::Environment,
        });
        run.finish(&registry, Ok(restart_required("g1")));

        assert!(matches!(
            messages.recv().await,
            Ok(Message::Event(ApplyEvent::Phase { .. }))
        ));
        assert!(matches!(messages.recv().await, Ok(Message::Outcome(Ok(_)))));
        assert!(matches!(run.join(), Joined::Done(Ok(_))));
    }
}
