//! Wire contract shared by native and CLI engines. No renderer or runtime dependency.

mod acceptance;
mod backend;
mod desktop;
mod history;
mod wire;

pub use acceptance::*;
pub use backend::*;
pub use desktop::*;
pub use history::*;
pub use wire::*;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Persisted session envelope. `sequence` is per session; `timestamp` is Unix milliseconds.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct EventDelta {
    pub event_id: String,
    pub session_id: String,
    pub task_id: String,
    pub turn_id: String,
    pub sequence: WireU64,
    pub timestamp: WireU64,
    pub payload: Payload,
}

/// An offloaded result sends `BlobRef` for its call before `ToolCompleted` with no inline output.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type")]
pub enum Payload {
    ThinkingDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolStarted {
        call_id: String,
        tool: String,
        #[serde(default)]
        detail: Option<String>,
    },
    ApprovalRequested {
        request_id: String,
        call_id: String,
        operation: String,
        target: String,
        arguments: Vec<String>,
        impact: String,
        risk: String,
    },
    ApprovalResolved {
        request_id: String,
        approved: bool,
    },
    ToolCompleted {
        call_id: String,
        success: bool,
        output: Option<InlineText>,
    },
    BlobRef {
        call_id: String,
        blob: BlobRef,
    },
    UsageUpdated {
        usage: Box<Usage>,
    },
    PlanUpdated {
        step_id: String,
        description: String,
        state: StepState,
    },
    WorktreeUpdated {
        path: String,
        branch: String,
        dirty: bool,
    },
    CheckpointSaved {
        checkpoint_id: String,
    },
    TaskStateChanged {
        state: TaskState,
    },
    Error {
        code: String,
        message: String,
        retryable: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BlobRef {
    pub hash: String,
    pub bytes: WireU64,
    pub media_type: String,
    pub preview: InlineText,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum StepState {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum TaskState {
    Created,
    Planning,
    AwaitingPlanApproval,
    Running,
    AwaitingApproval,
    Paused,
    Recovering,
    Verifying,
    FailedCheck,
    AwaitingReview,
    Completed,
    Cancelled,
    Failed,
    BudgetExceeded,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS, Clone)]
pub enum ModelRole {
    Planner,
    Executor,
    Summarizer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum Confidence {
    Reported,
    Estimated,
    Unknown,
}

/// Cumulative normalized snapshot for one request, not a billable increment.
/// Input tokens include known cache input categories. Null is distinct from zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Usage {
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub role: ModelRole,
    pub confidence: Confidence,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub cache_write_tokens: Option<u32>,
    pub uncached_tokens: Option<u32>,
    pub context_used: Option<u32>,
    pub context_limit: Option<u32>,
    pub cost: Option<CostSnapshot>,
}

/// A second, whole-request tariff starting at this normalized input count
/// (inclusive, including cache reads and writes). Missing rates stay unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct InputPriceTier {
    pub starts_at: u32,
    pub input_price: Option<String>,
    pub output_price: Option<String>,
    pub cache_read_price: Option<String>,
    pub cache_write_price: Option<String>,
}

/// Decimal currency amounts, rates and per-million prices travel as exact strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CostSnapshot {
    pub confidence: Confidence,
    pub source: String,
    pub price_version: String,
    #[serde(default)]
    pub price_effective_from_ms: Option<WireU64>,
    /// Keep both tiers immutable even when cumulative usage crosses the boundary.
    #[serde(default)]
    pub input_tier: Option<Box<InputPriceTier>>,
    pub input_price: Option<String>,
    pub output_price: Option<String>,
    pub cache_read_price: Option<String>,
    pub cache_write_price: Option<String>,
    pub currency: String,
    pub display_currency: String,
    pub exchange_rate: String,
    pub multiplier: String,
    pub original_cost: Option<String>,
    pub display_cost: Option<String>,
}
