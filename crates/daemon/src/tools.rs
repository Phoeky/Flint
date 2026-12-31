mod approval;
pub use approval::{ApprovalPort, ApprovalPrompt};

use super::{ExecutionError, Result, RunningTask, now_ms};
use flint_core::{
    NativeToolCancellationToken, NativeToolContext, NativeToolResult, NativeTools, PermissionReason,
};
use flint_protocol::{AgentMode, TaskState};
use flint_storage::{History, PermissionRevocation};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Closed set of native calls. No shell, unclassified effects, caller-supplied grant or mode.
pub enum ToolCall {
    Read {
        path: PathBuf,
        offset: u64,
        max_bytes: u64,
    },
    Write {
        path: PathBuf,
        bytes: Vec<u8>,
    },
    Patch {
        path: PathBuf,
        patch: String,
    },
    Delete {
        path: PathBuf,
    },
    Glob {
        pattern: String,
    },
    Search {
        root: PathBuf,
        needle: String,
    },
}

struct Dispatch {
    call_id: String,
    call: ToolCall,
    cancellation: NativeToolCancellationToken,
    deadline: Instant,
}

pub(super) struct TaskTools {
    native: NativeTools,
    pending: Option<(String, Dispatch)>,
    sequence: u64,
    uncertain: bool,
}

impl TaskTools {
    pub(super) fn open(workspace: &Path, store: &Path) -> Result<Self> {
        Ok(Self {
            native: NativeTools::open(workspace, History::open(store)?)?,
            pending: None,
            sequence: 0,
            uncertain: false,
        })
    }
    pub(super) fn ready(&self) -> bool {
        self.pending.is_none() && !self.uncertain
    }
}

impl RunningTask<'_> {
    /// Low-level step for hosts driving their own control loop. For synchronous
    /// delivery, use `call_with_approval` to handle idle and disconnected clients.
    pub fn call(
        &mut self,
        call: ToolCall,
        cancellation: NativeToolCancellationToken,
    ) -> Result<NativeToolResult> {
        if !self.tools.ready() || self.worker.state(&self.id.run_id)? != Some(TaskState::Running) {
            return Err(ExecutionError::Approval);
        }
        self.tools.sequence = self
            .tools
            .sequence
            .checked_add(1)
            .ok_or(ExecutionError::State)?;
        self.dispatch(
            Dispatch {
                call_id: format!("{}:{}", self.id.run_id, self.tools.sequence),
                call,
                cancellation,
                deadline: Instant::now() + Duration::from_secs(300),
            },
            None,
        )
    }

    /// Call from the synchronous control loop even if no reply arrives. A stale ticket
    /// cannot be resurrected by a wall-clock rollback or a delayed client message.
    pub fn poll_approval(&mut self) -> Result<bool> {
        let Some((request_id, dispatch)) = &self.tools.pending else {
            return Ok(false);
        };
        let ticket = self
            .worker
            .history
            .permission_request(request_id)?
            .ok_or(ExecutionError::Approval)?;
        let now = now_ms()?;
        let reason = if Instant::now() >= dispatch.deadline || now >= ticket.expires_at_ms {
            PermissionRevocation::Expired
        } else if dispatch.cancellation.is_cancelled() {
            PermissionRevocation::Cancelled
        } else {
            return Ok(false);
        };
        self.revoke_pending(reason, now)
    }

    /// Trusted control-plane disconnect, not a reply and never an implicit grant.
    pub fn approval_client_disconnected(&mut self) -> Result<bool> {
        self.revoke_pending(PermissionRevocation::Disconnected, now_ms()?)
    }

    fn revoke_pending(&mut self, reason: PermissionRevocation, now: u64) -> Result<bool> {
        let Some((request_id, _)) = &self.tools.pending else {
            return Ok(false);
        };
        if self.tools.uncertain {
            return Err(ExecutionError::Approval);
        }
        // Leave this task blocked on any failed or ambiguous audit write.
        self.tools.uncertain = true;
        if !self.worker.history.revoke_permission_request(
            request_id,
            &self.id.session_id,
            &self.id.task_id,
            reason,
            now,
        )? {
            return Err(ExecutionError::Approval);
        }
        self.tools.pending = None;
        self.tools.uncertain = false;
        Ok(true)
    }

    /// Only the trusted client control path may reply. Never take fresh tool arguments here.
    pub fn reply(&mut self, request_id: &str, approved: bool) -> Result<NativeToolResult> {
        let Some((expected, _)) = &self.tools.pending else {
            return Err(ExecutionError::Approval);
        };
        if self.tools.uncertain
            || request_id != expected
            || self.worker.state(&self.id.run_id)? != Some(TaskState::AwaitingApproval)
        {
            return Err(ExecutionError::Approval);
        }
        let rejected = NativeToolResult::Denied {
            reason: PermissionReason::ApprovalRejected,
        };
        if self.poll_approval()? {
            return Ok(rejected);
        }
        self.tools.uncertain = true;
        if !self.worker.history.reply_permission_request(
            request_id,
            &self.id.session_id,
            &self.id.task_id,
            approved,
            now_ms()?,
        )? {
            return Err(ExecutionError::Approval);
        }
        let (_, dispatch) = self.tools.pending.take().ok_or(ExecutionError::Approval)?;
        if !approved {
            self.tools.uncertain = false;
            return Ok(rejected);
        }
        let result = self.dispatch(dispatch, Some(request_id));
        if !matches!(result, Ok(NativeToolResult::Completed { .. })) {
            // A changed target may be denied before the native tool consumes its grant.
            // Never leave an orphan approval or reuse an ambiguous dispatch. SQL only
            // revokes live tickets: a failed disposition must stay consumed.
            self.tools.uncertain = true;
            let revoked = self.worker.history.revoke_permission_request(
                request_id,
                &self.id.session_id,
                &self.id.task_id,
                PermissionRevocation::Invalidated,
                now_ms()?,
            )?;
            if result.is_ok() {
                if !revoked || !matches!(result, Ok(NativeToolResult::Denied { .. })) {
                    return Err(ExecutionError::Approval);
                }
                self.tools.uncertain = false;
            }
        }
        result
    }

    fn dispatch(&mut self, dispatch: Dispatch, grant: Option<&str>) -> Result<NativeToolResult> {
        // Any error after dispatch may have an unknown side effect. Block completion and
        // further dispatch until the owner reconciles the durable state, never blind replay.
        self.tools.uncertain = true;
        let ctx = NativeToolContext {
            session_id: &self.id.session_id,
            task_id: &self.id.task_id,
            turn_id: &self.id.turn_id,
            call_id: &dispatch.call_id,
            mode: AgentMode::SandboxAuto,
            plan_approved: false,
            approved_plan_scope: &[],
            can_intercept_effects: true,
            approval_request_id: grant,
            now_ms: now_ms()?,
            deadline: dispatch.deadline,
            cancellation: dispatch.cancellation.clone(),
        };
        let native = &mut self.tools.native;
        let result = match &dispatch.call {
            ToolCall::Read {
                path,
                offset,
                max_bytes,
            } => native.read_file(&ctx, path, *offset, *max_bytes),
            ToolCall::Write { path, bytes } => native.write_file(&ctx, path, bytes),
            ToolCall::Patch { path, patch } => native.apply_patch(&ctx, path, patch),
            ToolCall::Delete { path } => native.delete_file(&ctx, path),
            ToolCall::Glob { pattern } => native.glob(&ctx, pattern),
            ToolCall::Search { root, needle } => native.search(&ctx, root, needle),
        }?;
        if let NativeToolResult::AwaitingApproval { request, .. } = &result {
            self.tools.pending = Some((request.request_id.clone(), dispatch));
        }
        self.tools.uncertain = false;
        Ok(result)
    }
}
