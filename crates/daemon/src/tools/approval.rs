//! Bounded, in-process control for a trusted host. No listener, model-facing
//! command input or serialized storage record. The worker alone owns dispatch.
use super::{
    ExecutionError, NativeToolCancellationToken, NativeToolResult, PermissionReason,
    PermissionRevocation, Result, RunningTask, ToolCall, now_ms,
};
use flint_protocol::BackendControl;
use flint_storage::PermissionRequestRecord;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    time::Duration,
};

const APPROVAL_TICK: Duration = Duration::from_millis(50);

/// Only give the receiving end to a trusted approval controller. Each prompt
/// has a separate one-use return path; an old reply cannot enter the next wait.
pub struct ApprovalPort(SyncSender<ApprovalPrompt>);

impl ApprovalPort {
    pub fn channel() -> (Self, Receiver<ApprovalPrompt>) {
        let (send, receive) = sync_channel(1);
        (Self(send), receive)
    }
}

/// Local capability, not an IPC DTO. Dropping it without replying disconnects
/// this invocation, even if the controller keeps its inbox open.
pub struct ApprovalPrompt {
    request: Box<PermissionRequestRecord>,
    reply: SyncSender<BackendControl>,
}

impl ApprovalPrompt {
    pub fn request(&self) -> &PermissionRequestRecord {
        &self.request
    }

    /// Queue a control message, not an acknowledgement of approval or execution.
    /// The worker validates its kind, task, request, liveness and frozen call.
    pub fn submit(self, command: BackendControl) -> Result<()> {
        self.reply
            .try_send(command)
            .map_err(|_| ExecutionError::Approval)
    }
}

impl RunningTask<'_> {
    /// Run on the dedicated headless worker. The caller must not process the
    /// other end on this same thread. Absence of a client never grants access.
    pub fn call_with_approval(
        &mut self,
        call: ToolCall,
        cancellation: NativeToolCancellationToken,
        client: Option<&ApprovalPort>,
    ) -> Result<NativeToolResult> {
        let result = self.call(call, cancellation)?;
        let NativeToolResult::AwaitingApproval { request, .. } = result else {
            return Ok(result);
        };
        let outcome = self.wait_for_approval(request, client);
        if outcome.is_err() {
            // Do not fall back to a manual reply after a failed audit or poll.
            self.tools.uncertain = true;
        }
        outcome
    }

    fn wait_for_approval(
        &mut self,
        request: Box<PermissionRequestRecord>,
        client: Option<&ApprovalPort>,
    ) -> Result<NativeToolResult> {
        let denied = NativeToolResult::Denied {
            reason: PermissionReason::ApprovalRejected,
        };
        if self.poll_approval()? {
            return Ok(denied);
        }
        let Some(client) = client else {
            self.approval_client_disconnected()?;
            return Ok(denied);
        };
        let (reply, receiver) = sync_channel(1);
        match client.0.try_send(ApprovalPrompt { request, reply }) {
            Ok(()) => (),
            Err(TrySendError::Disconnected(_)) => {
                self.approval_client_disconnected()?;
                return Ok(denied);
            }
            Err(TrySendError::Full(_)) => {
                self.revoke_pending(PermissionRevocation::Invalidated, now_ms()?)?;
                return Ok(denied);
            }
        }
        loop {
            let (expected, dispatch) = self
                .tools
                .pending
                .as_ref()
                .ok_or(ExecutionError::Approval)?;
            // Never restart the original monotonic deadline on a tick or reply.
            let wait = APPROVAL_TICK.min(
                dispatch
                    .deadline
                    .saturating_duration_since(std::time::Instant::now()),
            );
            match receiver.recv_timeout(wait) {
                Ok(BackendControl::Reply {
                    task_id,
                    request_id,
                    approved,
                }) if task_id == self.id.task_id && &request_id == expected => {
                    // reply re-polls after receiving, before persisting a decision.
                    return self.reply(&request_id, approved);
                }
                Ok(_) => {
                    self.revoke_pending(PermissionRevocation::Invalidated, now_ms()?)?;
                    return Ok(denied);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.poll_approval()? {
                        return Ok(denied);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if !self.poll_approval()? {
                        self.approval_client_disconnected()?;
                    }
                    return Ok(denied);
                }
            }
        }
    }
}
