//! The `lmx.v1.Owner` service.

use std::{sync::Arc, time::UNIX_EPOCH};

use lmx_ipc::{
    outcome_event,
    proto::{
        self, ApplyRequest, CancelApplyRequest, CancelApplyResponse, ReserveRequest,
        ReserveResponse, StatusRequest, StatusResponse, cancel_apply_response,
        reserve_response::Outcome,
    },
};
use lmx_model::{
    Apply, ApplyEvent, ApplyState, Condition, ErrorBody, ErrorCode, Operation, Owner, WatchEvent,
};
use serde_json::Map;
use solti::runner::Phase;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::{
    apply::{Applier, Joined, Message},
    auth::{self, Peer},
    launch::Tasks,
    observer::{self, Finalize, Health, Observer},
    paths::{self, Paths},
    runs::Subscription,
    store::Store,
    tasks::Kind,
};

/// Events buffered for a follower whose connection is slow.
const FOLLOW_BUFFER: usize = 64;

/// Handler of `lmx.v1.Owner`.
pub(crate) struct OwnerService {
    /// Store operations.
    pub(crate) store: Arc<Store>,
    /// The apply operation.
    pub(crate) applier: Arc<Applier>,
    /// The generation observer; `None` in a transient daemon.
    pub(crate) observer: Option<Arc<Observer>>,
    /// Guest locations.
    pub(crate) paths: Paths,
    /// Shared execution slots.
    pub(crate) runner: Arc<Tasks>,
    /// User `lmxd` runs as.
    pub(crate) own_uid: u32,
}

impl OwnerService {
    /// Conditions of the generations and the store disk now; without generation conditions when the
    /// markers are not read in time.
    async fn conditions(&self) -> Vec<Condition> {
        let markers = self.paths.clone();
        let (generations, kept) = paths::blocking(move || {
            (
                lmx_facts::generations::read(&markers.generations()).0,
                lmx_facts::generations::system_generations(&markers.profiles()).ok(),
            )
        })
        .await
        .unwrap_or_default();
        let (health, finalize) = self
            .observer
            .as_ref()
            .map_or((Health::Unknown, Finalize::Idle), |observer| {
                (observer.health(), observer.finalize())
            });
        let mut conditions = observer::conditions(&generations, kept, &health, &finalize);
        conditions.extend(self.store.conditions());
        conditions
    }
}

#[tonic::async_trait]
impl proto::owner_server::Owner for OwnerService {
    type WatchStream = ReceiverStream<Result<proto::WatchEvent, Status>>;

    async fn operations(
        &self,
        request: Request<proto::OperationsRequest>,
    ) -> Result<Response<proto::OperationsResponse>, Status> {
        let records = self
            .runner
            .runs
            .list(&request.get_ref().run_id)
            .ok_or_else(not_found)?;
        Ok(Response::new(proto::OperationsResponse {
            operations: records.into_iter().map(Into::into).collect(),
        }))
    }

    async fn watch(
        &self,
        request: Request<proto::WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let subscription = subscribe(&self.runner.runs, &request)?;
        let (events, stream) = mpsc::channel(FOLLOW_BUFFER);
        tokio::spawn(watch(subscription, events));
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type ApplyStream = ReceiverStream<Result<proto::ApplyEvent, Status>>;

    async fn status(
        &self,
        _request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let owner = Owner {
            version: env!("CARGO_PKG_VERSION").into(),
            conditions: self.conditions().await,
            operations: operations(&self.runner),
        };
        Ok(Response::new(owner.into()))
    }

    async fn reserve(
        &self,
        request: Request<ReserveRequest>,
    ) -> Result<Response<ReserveResponse>, Status> {
        let caller = request.extensions().get::<Peer>();
        let outcome = if auth::privileged(caller, self.own_uid) {
            match self.store.reserve().await {
                Ok(reserve) => Outcome::Result(reserve.into()),
                Err(error) => Outcome::Failure(error.into()),
            }
        } else {
            Outcome::Failure(denied("Only root may reserve room in the store.").into())
        };
        Ok(Response::new(ReserveResponse {
            outcome: Some(outcome),
        }))
    }

    async fn apply(
        &self,
        request: Request<ApplyRequest>,
    ) -> Result<Response<Self::ApplyStream>, Status> {
        let privileged = auth::privileged(request.extensions().get(), self.own_uid);
        let ApplyRequest { generation, follow } = request.into_inner();
        let (events, stream) = mpsc::channel(FOLLOW_BUFFER);
        let outcome = if privileged {
            match self.applier.apply(&generation).await {
                Ok(Joined::Following(messages)) if follow => {
                    tokio::spawn(forward(messages, events));
                    return Ok(Response::new(ReceiverStream::new(stream)));
                }
                Ok(Joined::Following(_)) => Ok(Apply {
                    generation,
                    state: ApplyState::Running,
                }),
                Ok(Joined::Done(outcome)) => outcome,
                Err(error) => Err(error),
            }
        } else {
            Err(denied("Only root may apply a generation."))
        };
        let _ = events.try_send(Ok(outcome_event(outcome)));
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn cancel_apply(
        &self,
        request: Request<CancelApplyRequest>,
    ) -> Result<Response<CancelApplyResponse>, Status> {
        let privileged = auth::privileged(request.extensions().get(), self.own_uid);
        let outcome = if privileged {
            let cancelled = self.applier.cancel(&request.into_inner().generation).await;
            cancel_apply_response::Outcome::Cancelled(cancelled.cancelled)
        } else {
            cancel_apply_response::Outcome::Failure(denied("Only root may cancel an apply.").into())
        };
        Ok(Response::new(CancelApplyResponse {
            outcome: Some(outcome),
        }))
    }
}

/// Only a root peer may subscribe to output. Apply and reserve also trust the
/// daemon UID during unprivileged tests, which grants no access here.
fn subscribe(
    runs: &crate::runs::Registry,
    request: &Request<proto::WatchRequest>,
) -> Result<Subscription, Status> {
    let peer = request.extensions().get::<Peer>();
    let args = request.get_ref();
    if args.output && !peer.is_some_and(|peer| peer.uid == 0) {
        return Err(Status::permission_denied(
            "Only root may watch process output.",
        ));
    }
    runs.watch(&args.run_id, args.output).ok_or_else(not_found)
}

/// Missing and expired IDs have the same read-only result.
fn not_found() -> Status {
    Status::not_found("No such active or recent operation. Check sudo lmx history.")
}

/// Send the initial state, then changes through the final snapshot. A disconnected
/// reader releases its subscription immediately, even during a silent build.
async fn watch(
    mut subscription: Subscription,
    events: mpsc::Sender<Result<proto::WatchEvent, Status>>,
) {
    let mut event = WatchEvent::Snapshot {
        operation: subscription.initial,
    };
    loop {
        let terminal =
            matches!(&event, WatchEvent::Snapshot { operation } if operation.state.is_terminal());
        if events.send(Ok(event.into())).await.is_err() || terminal {
            return;
        }
        let Some(changes) = &mut subscription.changes else {
            return;
        };
        event = tokio::select! {
            () = events.closed() => return,
            next = changes.recv() => match next {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(skipped)) => WatchEvent::Lagged { skipped },
                Err(broadcast::error::RecvError::Closed) => return,
            }
        };
    }
}

/// Passes the messages of an apply to a follower until the outcome, or until it disconnects.
async fn forward(
    mut messages: broadcast::Receiver<Message>,
    events: mpsc::Sender<Result<proto::ApplyEvent, Status>>,
) {
    loop {
        let event = match messages.recv().await {
            Ok(Message::Event(event)) => event.into(),
            Ok(Message::Outcome(outcome)) => {
                let _ = events.send(Ok(outcome_event(outcome))).await;
                return;
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                ApplyEvent::Lagged { skipped }.into()
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if events.send(Ok(event)).await.is_err() {
            return;
        }
    }
}

/// Error answered to a caller that is not root.
fn denied(message: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::PermissionDenied,
        message: message.into(),
        details: Map::new(),
    }
}

/// Map active tasks to the established owner API labels.
fn operations(runner: &Tasks) -> Vec<Operation> {
    runner
        .executor
        .active()
        .into_iter()
        .filter_map(|job| {
            let kind = Kind::of_task(&job.name)?;
            let phase = match job.phase {
                Phase::Queued => "pending",
                Phase::Running => "running",
            };
            Some(Operation {
                task: job.name,
                kind: kind.name().into(),
                phase: phase.into(),
                created_at: job
                    .created_at
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| {
                        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                    }),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmx_model::{OutputStream, RunState};
    use solti::runtime::Stream;
    use tonic::Code;

    #[tokio::test]
    async fn output_requires_a_root_peer_and_a_finished_watch_never_replays_it() {
        let runs = crate::runs::Registry::new(1);
        let task = "store-roots-1";
        let run = runs.prepare(task, Kind::StoreRoots, None);
        runs.admit(&run);
        let mut request = Request::new(proto::WatchRequest {
            run_id: run.id.clone(),
            output: true,
        });
        for uid in [None, Some(501)] {
            if let Some(uid) = uid {
                request.extensions_mut().insert(Peer { uid });
            }
            assert!(
                matches!(subscribe(&runs, &request), Err(status) if status.code() == Code::PermissionDenied)
            );
        }
        request.extensions_mut().insert(Peer { uid: 0 });
        let sub = subscribe(&runs, &request).expect("root may follow output");
        let (events, mut stream) = mpsc::channel(4);
        run.line(Stream::Stderr, b"root path");
        runs.finish(task, RunState::Success, None, None);
        watch(sub, events).await;
        let mut next = || WatchEvent::try_from(stream.try_recv().unwrap().unwrap()).unwrap();
        assert!(matches!(next(), WatchEvent::Snapshot { .. }));
        assert_eq!(
            next(),
            WatchEvent::Output {
                stream: OutputStream::Stderr,
                line: "root path".into(),
                truncated: false
            }
        );
        assert!(
            matches!(next(), WatchEvent::Snapshot { operation } if operation.state == RunState::Success)
        );
        assert!(subscribe(&runs, &request).unwrap().changes.is_none());
    }
}
