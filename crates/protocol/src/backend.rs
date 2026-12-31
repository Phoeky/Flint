use crate::{EventDelta, WireU64};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum AgentMode {
    Ask,
    Plan,
    SandboxAuto,
    FullAuto,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum EngineKind {
    Byok,
    Cli,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BackendCapabilities {
    pub kind: EngineKind,
    pub modes: Vec<AgentMode>,
    pub can_pause: bool,
    pub can_resume: bool,
    pub can_intercept_effects: bool,
}

impl BackendCapabilities {
    /// A declared mode alone cannot authorize autonomous side effects.
    pub fn supports(&self, mode: AgentMode) -> bool {
        self.modes.contains(&mode)
            && (!matches!(mode, AgentMode::SandboxAuto | AgentMode::FullAuto)
                || self.can_intercept_effects)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct StartTask {
    pub session_id: String,
    pub task_id: String,
    pub turn_id: String,
    pub mode: AgentMode,
    pub prompt: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCursor {
    pub session_id: String,
    /// Exclusive last acknowledged sequence, or null for a fresh subscription.
    pub after: Option<WireU64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type")]
pub enum BackendControl {
    Pause {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
    Resume {
        task_id: String,
        checkpoint_id: String,
    },
    /// The server resolves this one-shot ID to an immutable pending operation, not new arguments.
    Reply {
        task_id: String,
        request_id: String,
        approved: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type")]
pub enum BackendError {
    Unsupported { capability: String },
    Rejected { reason: String },
    Unavailable { reason: String },
    CursorExpired { earliest: WireU64 },
}

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + Send + 'a>>;
pub type EventStream = Pin<Box<dyn Stream<Item = Result<EventDelta, BackendError>> + Send>>;

/// Object-safe contract for the native and hosted engines. Stream polling provides backpressure;
/// implementations must bound any producer queue. Dropping a subscription does not cancel a task.
pub trait AgentBackend: Send + Sync {
    fn capabilities(&self) -> BackendCapabilities;
    fn start(&self, request: StartTask) -> BackendFuture<'_, EventStream>;
    fn subscribe(&self, cursor: SessionCursor) -> BackendFuture<'_, EventStream>;
    fn control(&self, command: BackendControl) -> BackendFuture<'_, ()>;
}
