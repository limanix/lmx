//! Identity and observation of whole guest operations. The runner owns execution.
//! This registry holds metadata and bounded live subscriptions only.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use lmx_model::{ApplyPhase, ErrorCode, OutputStream, RunState, RunSummary, WatchEvent};
use solti::runtime::Stream;
use tokio::sync::broadcast;

use crate::{journal, tasks::Kind};

/// Allow a caller to inspect a run that ended just before the query arrived.
const RECENT: usize = 64;

/// An initial snapshot and changes from the same point in the operation.
pub(crate) struct Subscription {
    /// The first snapshot, possibly already terminal.
    pub(crate) initial: RunSummary,
    /// No receiver is needed for a completed operation.
    pub(crate) changes: Option<broadcast::Receiver<WatchEvent>>,
}

/// One daemon's current operations and most recent completions.
#[derive(Default)]
struct Entries {
    /// Task names are unique within a daemon. A joined job keeps the original task name.
    active: BTreeMap<String, Arc<Tracked>>,
    /// Terminal summaries only. Process lines stay in the journal.
    recent: VecDeque<RunSummary>,
}

/// Identity source and index for all five operation kinds.
pub(crate) struct Registry {
    /// Distinguishes task counters across daemon replacements and boots.
    nonce: u64,
    /// Sequence shared by the store, apply and observer.
    next: AtomicU64,
    /// Admission, completion and subscription are serialized here.
    entries: Mutex<Entries>,
}

impl Registry {
    /// Start an empty index with the nonce of this daemon.
    pub(crate) fn new(nonce: u64) -> Self {
        Self {
            nonce,
            next: AtomicU64::new(1),
            entries: Mutex::default(),
        }
    }

    /// Prepare observers before submission. A rejected or joined request discards this handle.
    pub(crate) fn prepare(&self, task: &str, kind: Kind, generation: Option<&str>) -> Arc<Tracked> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let id = format!("{:016x}{number:08x}", self.nonce);
        Arc::new(Tracked {
            summary: Mutex::new(RunSummary {
                run_id: id.clone(),
                task: task.into(),
                kind: kind.name().into(),
                generation: generation.map(str::to_owned),
                state: RunState::Pending,
                step: None,
                started_at: millis(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default(),
                ),
                duration_ms: 0,
                error_code: None,
                exit_code: None,
            }),
            id,
            since: Instant::now(),
            changes: broadcast::channel(16).0,
            output: broadcast::channel(64).0,
        })
    }

    /// Publish exactly one accepted run, even when several requests share it.
    pub(crate) fn admit(&self, run: &Arc<Tracked>) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .insert(run.snapshot().task, Arc::clone(run));
    }

    /// Publish the terminal result once, before moving it out of the active list.
    pub(crate) fn finish(
        &self,
        task: &str,
        state: RunState,
        code: Option<ErrorCode>,
        exit: Option<i32>,
    ) {
        debug_assert!(state.is_terminal());
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(run) = entries.active.remove(task) else {
            return;
        };
        let mut summary = run.snapshot();
        summary.state = state;
        summary.error_code = code;
        summary.exit_code = exit;
        if entries.recent.len() == RECENT {
            entries.recent.pop_front();
        }
        entries.recent.push_back(summary.clone());
        drop(entries);
        journal::completed(&summary);
        run.publish(summary);
    }

    /// List only active operations. An explicit ID may also select a recent completion.
    pub(crate) fn list(&self, id: &str) -> Option<Vec<RunSummary>> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if id.is_empty() {
            return Some(entries.active.values().map(|run| run.snapshot()).collect());
        }
        entries
            .active
            .values()
            .find(|run| run.id == id)
            .map(|run| run.snapshot())
            .or_else(|| entries.recent.iter().find(|run| run.run_id == id).cloned())
            .map(|run| vec![run])
    }

    /// Subscribe under the same locks that publish progress and retire a run.
    pub(crate) fn watch(&self, id: &str, output: bool) -> Option<Subscription> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(run) = entries.active.values().find(|run| run.id == id) {
            let summary = run.summary.lock().unwrap_or_else(PoisonError::into_inner);
            let changes = if output {
                run.output.subscribe()
            } else {
                run.changes.subscribe()
            };
            return Some(Subscription {
                initial: run.elapsed(&summary),
                changes: Some(changes),
            });
        }
        let initial = entries.recent.iter().find(|run| run.run_id == id)?.clone();
        Some(Subscription {
            initial,
            changes: None,
        })
    }
}

/// Milliseconds for durations and Unix times in the contract.
fn millis(duration: std::time::Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// Live observation of one operation, including work outside the runner.
#[derive(Debug)]
pub(crate) struct Tracked {
    /// Journal correlation key.
    pub(crate) id: String,
    /// Elapsed time is independent of wall clock changes.
    since: Instant,
    /// Last published state and step.
    summary: Mutex<RunSummary>,
    /// State changes for unprivileged observers.
    changes: broadcast::Sender<WatchEvent>,
    /// State changes and live output, accessible only to root.
    output: broadcast::Sender<WatchEvent>,
}

impl Tracked {
    /// Stamp a copy with the elapsed time at the time of the query.
    fn elapsed(&self, summary: &RunSummary) -> RunSummary {
        RunSummary {
            duration_ms: millis(self.since.elapsed()),
            ..summary.clone()
        }
    }

    /// Read the current operation without subscribing.
    fn snapshot(&self) -> RunSummary {
        self.elapsed(&self.summary.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Both audiences observe state changes.
    fn publish(&self, operation: RunSummary) {
        let event = WatchEvent::Snapshot { operation };
        let _ = self.changes.send(event.clone());
        let _ = self.output.send(event);
    }

    /// Set the next apply step, or report that an admitted process started.
    pub(crate) fn progress(&self, state: RunState, step: Option<ApplyPhase>) {
        let mut summary = self.summary.lock().unwrap_or_else(PoisonError::into_inner);
        if summary.state != state || summary.step != step {
            summary.state = state;
            summary.step = step;
            self.publish(self.elapsed(&summary));
        }
    }

    /// Privileged watchers receive the same bounded line prefix as apply followers.
    pub(crate) fn line(&self, stream: Stream, bytes: &[u8]) {
        if self.output.receiver_count() == 0 {
            return;
        }
        let stream = match stream {
            Stream::Stdout => OutputStream::Stdout,
            Stream::Stderr => OutputStream::Stderr,
            _ => return,
        };
        let end = bytes.len().min(crate::apply::OUTPUT_PREFIX);
        let _ = self.output.send(WatchEvent::Output {
            stream,
            line: String::from_utf8_lossy(&bytes[..end]).into_owned(),
            truncated: end < bytes.len(),
        });
    }

    /// Report lines the process reader dropped before any output sink saw them.
    pub(crate) fn skipped(&self, skipped: u64) {
        let _ = self.output.send(WatchEvent::Lagged { skipped });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::OUTPUT_PREFIX;
    use broadcast::error::TryRecvError;

    #[test]
    fn keeps_the_last_64_distinct_completions() {
        let registry = Registry::new(7);
        let mut ids = Vec::new();
        for number in 1..=65 {
            let task = format!("store-collect-{number}");
            let run = registry.prepare(&task, Kind::StoreCollect, None);
            registry.admit(&run);
            registry.finish(&task, RunState::Success, None, None);
            registry.finish(&task, RunState::Failed, None, Some(1));
            ids.push(run.id.clone());
        }
        assert!(registry.list("").unwrap().is_empty());
        assert!(registry.list(&ids[0]).is_none());
        assert!(registry.watch(&ids[0], false).is_none());
        for id in &ids[1..] {
            let completed = registry.watch(id, true).expect("retained completion");
            assert!(completed.changes.is_none());
            assert_eq!(&completed.initial.run_id, id);
            assert_eq!(completed.initial.state, RunState::Success);
            assert_eq!(registry.list(id).unwrap(), [completed.initial]);
        }
    }

    #[test]
    fn only_output_subscribers_receive_new_lines_and_omission_counts() {
        let registry = Registry::new(7);
        let run = registry.prepare("system-apply-1", Kind::SystemApply, Some("g1"));
        registry.admit(&run);
        run.progress(RunState::Running, Some(ApplyPhase::Build));
        let mut plain = registry.watch(&run.id, false).unwrap().changes.unwrap();
        let mut first = registry.watch(&run.id, true).unwrap().changes.unwrap();
        run.line(Stream::Stdout, b"before");
        let late = registry.watch(&run.id, true).unwrap();
        assert_eq!(late.initial.step, Some(ApplyPhase::Build));
        let mut second = late.changes.unwrap();
        assert_eq!(
            first.try_recv().unwrap(),
            WatchEvent::Output {
                stream: OutputStream::Stdout,
                line: "before".into(),
                truncated: false,
            }
        );
        assert_eq!(second.try_recv(), Err(TryRecvError::Empty));
        run.line(Stream::Stderr, &[b'x'; OUTPUT_PREFIX + 1]);
        run.skipped(3);
        for watcher in [&mut first, &mut second] {
            assert_eq!(
                watcher.try_recv().unwrap(),
                WatchEvent::Output {
                    stream: OutputStream::Stderr,
                    line: "x".repeat(OUTPUT_PREFIX),
                    truncated: true,
                }
            );
            assert_eq!(
                watcher.try_recv().unwrap(),
                WatchEvent::Lagged { skipped: 3 }
            );
        }
        assert_eq!(plain.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn a_lagging_output_subscriber_still_gets_the_one_terminal_snapshot() {
        let registry = Registry::new(7);
        let task = "store-roots-1";
        let run = registry.prepare(task, Kind::StoreRoots, None);
        registry.admit(&run);
        let mut slow = registry.watch(&run.id, true).unwrap().changes.unwrap();
        let mut plain = registry.watch(&run.id, false).unwrap().changes.unwrap();
        for _ in 0..128 {
            run.line(Stream::Stdout, b"root");
        }
        registry.finish(task, RunState::Failed, None, Some(17));
        registry.finish(task, RunState::Success, None, None);
        assert!(matches!(slow.try_recv(), Err(TryRecvError::Lagged(_))));
        let terminal = plain.try_recv().unwrap();
        let WatchEvent::Snapshot { operation } = &terminal else {
            panic!("expected a terminal snapshot");
        };
        assert_eq!(operation.run_id, run.id);
        assert_eq!(operation.state, RunState::Failed);
        assert_eq!(operation.exit_code, Some(17));
        loop {
            let event = slow.try_recv().unwrap();
            if !matches!(event, WatchEvent::Output { .. }) {
                assert_eq!(event, terminal);
                break;
            }
        }
        assert_eq!(plain.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(slow.try_recv(), Err(TryRecvError::Empty));
    }
}
