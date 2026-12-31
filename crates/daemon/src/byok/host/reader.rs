//! Pull from the durable log, not from an in-memory queue per subscriber. Watch
//! coalesces wakeups only. A slow/dropped subscriber never stalls the provider.
use super::{rejected, unavailable};
use flint_protocol::{BackendError, EventDelta, EventStream, Payload, TaskState};
use flint_storage::History;
use futures_util::stream;
use std::{path::PathBuf, vec::IntoIter};
use tokio::sync::{OwnedSemaphorePermit, watch};

pub(super) struct Reader {
    root: PathBuf,
    session: String,
    changes: watch::Receiver<Option<u64>>,
    after: u64,
    page: IntoIter<EventDelta>,
    one_turn: bool,
    done: bool,
    _permit: OwnedSemaphorePermit,
}

impl Reader {
    pub(super) fn new(
        root: PathBuf,
        session: String,
        changes: watch::Receiver<Option<u64>>,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            root,
            session,
            changes,
            after: 0,
            page: Vec::new().into_iter(),
            one_turn: false,
            done: false,
            _permit: permit,
        }
    }

    pub(super) fn for_turn(mut self, first: u64) -> EventStream {
        self.after = first - 1;
        self.one_turn = true;
        self.stream()
    }

    pub(super) async fn for_session(mut self, after: u64) -> Result<EventStream, BackendError> {
        if after > i64::MAX as u64 {
            return Err(rejected());
        }
        self.after = after;
        Ok(self.fetch().await?.stream())
    }

    async fn fetch(mut self) -> Result<Self, BackendError> {
        // Move the permit with the blocking read, including if its future is dropped.
        tokio::task::spawn_blocking(move || {
            // Scope the connection to the blocking job, including SQLite close
            // when a subscription is dropped on the async executor.
            let end = *self.changes.borrow_and_update();
            if end == Some(self.after) {
                if self.one_turn {
                    return Err(unavailable());
                }
                self.done = true;
                return Ok(self);
            }
            let db = History::read_only(&self.root).map_err(|_| unavailable())?;
            let mut page = db
                .events_after(&self.session, self.after, 32)
                .map_err(|_| unavailable())?;
            // An old reader may drain after a new exclusive owner has started.
            // Never let the old subscription follow into the new owner's log.
            if let Some(last) = *self.changes.borrow() {
                page.retain(|event| event.sequence.0 <= last);
            }
            if page.is_empty() {
                if end.is_some() {
                    return Err(unavailable());
                }
                if self.after > db.event_head(&self.session).map_err(|_| unavailable())? {
                    return Err(rejected());
                }
            }
            self.page = page.into_iter();
            Ok(self)
        })
        .await
        .map_err(|_| unavailable())?
    }

    fn stream(self) -> EventStream {
        Box::pin(stream::try_unfold(Some(self), |state| async move {
            let Some(mut reader) = state else {
                return Ok(None);
            };
            while !reader.done {
                if let Some(event) = reader.page.next() {
                    reader.after = event.sequence.0;
                    if reader.one_turn
                        && matches!(
                            event.payload,
                            Payload::TaskStateChanged {
                                state: TaskState::Completed
                                    | TaskState::Failed
                                    | TaskState::BudgetExceeded
                                    | TaskState::Cancelled
                            }
                        )
                    {
                        // The caller may keep the terminal stream without polling EOF.
                        // Drop its permit and any prefetched later turns immediately.
                        return Ok(Some((event, None)));
                    }
                    return Ok(Some((event, Some(reader))));
                }
                reader = reader.fetch().await?;
                if !reader.done && reader.page.len() == 0 {
                    // Changes arriving during the read remain unseen until here.
                    if reader.changes.changed().await.is_err() && reader.changes.borrow().is_none()
                    {
                        return Err(unavailable());
                    }
                }
            }
            Ok(None)
        }))
    }
}
