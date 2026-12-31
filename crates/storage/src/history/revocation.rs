use super::{History, HistoryError, Result};
use rusqlite::{Connection, OptionalExtension, params};

/// Only fixed labels are stored. Never use client messages, arguments or paths as a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRevocation {
    Expired,
    Cancelled,
    Disconnected,
    Interrupted,
    Invalidated,
}

impl PermissionRevocation {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Disconnected => "disconnected",
            Self::Interrupted => "interrupted",
            Self::Invalidated => "invalidated",
        }
    }
}

fn timestamp(now_ms: u64) -> Result<i64> {
    i64::try_from(now_ms).map_err(|_| HistoryError::Invalid("revocation time overflow"))
}

impl History {
    /// Revoke only a live ticket. The decision, timestamp and audit reason change atomically.
    pub fn revoke_permission_request(
        &mut self,
        request_id: &str,
        session: &str,
        task: &str,
        reason: PermissionRevocation,
        now_ms: u64,
    ) -> Result<bool> {
        let changed = self.db.execute(
            "UPDATE permission_requests SET state='denied',resolved_at_ms=COALESCE(resolved_at_ms,?4),
                    revoked_at_ms=?4,revocation_reason=?5
             WHERE request_id=?1 AND session_id=?2 AND task_id=?3 AND state IN ('pending','approved')",
            params![request_id, session, task, timestamp(now_ms)?, reason.label()],
        )?;
        Ok(changed == 1)
    }

    pub fn permission_revocation(
        &self,
        request_id: &str,
    ) -> Result<Option<(PermissionRevocation, u64)>> {
        if self.schema_version < 8 {
            return Ok(None);
        }
        let value: Option<(String, i64)> = self
            .db
            .query_row(
                "SELECT revocation_reason,revoked_at_ms FROM permission_requests
             WHERE request_id=?1 AND revocation_reason IS NOT NULL",
                [request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((label, time)) = value else {
            return Ok(None);
        };
        let reason = match label.as_str() {
            "expired" => PermissionRevocation::Expired,
            "cancelled" => PermissionRevocation::Cancelled,
            "disconnected" => PermissionRevocation::Disconnected,
            "interrupted" => PermissionRevocation::Interrupted,
            "invalidated" => PermissionRevocation::Invalidated,
            _ => return Err(HistoryError::Invalid("unknown revocation reason")),
        };
        let time =
            u64::try_from(time).map_err(|_| HistoryError::Invalid("negative revocation time"))?;
        Ok(Some((reason, time)))
    }

    /// Only the exclusive headless owner may do this, after all borrowed tasks are gone.
    pub fn disconnect_execution_approvals(&mut self, now_ms: u64) -> Result<()> {
        let now = timestamp(now_ms)?;
        let tx = self.db.transaction()?;
        end_owner(&tx, now, PermissionRevocation::Disconnected)?;
        // At owner exit an in-flight file mutation can no longer finish normally.
        tx.execute(
            "UPDATE task_executions AS t SET state='recovering',resolved_at_ms=?1
             WHERE t.state='running' AND EXISTS (SELECT 1 FROM native_effects e
             WHERE e.session_id=t.session_id AND e.task_id=t.task_id AND e.completed_at_ms IS NULL)",
            [now],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn end_owner(db: &Connection, now: i64, reason: PermissionRevocation) -> Result<()> {
    super::events::interrupt(db, now, None, reason)?;
    db.execute(
        "UPDATE permission_requests SET state='denied',resolved_at_ms=COALESCE(resolved_at_ms,?1),
         revoked_at_ms=?1,revocation_reason=CASE WHEN expires_at_ms<=?1 THEN 'expired' ELSE ?2 END
         WHERE state IN ('pending','approved') AND EXISTS (
            SELECT 1 FROM task_executions t WHERE t.session_id=permission_requests.session_id
              AND t.task_id=permission_requests.task_id AND t.turn_id=permission_requests.turn_id
              AND t.state='running')",
        params![now, reason.label()],
    )?;
    Ok(())
}
