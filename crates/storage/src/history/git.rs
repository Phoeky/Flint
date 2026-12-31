//! A consumed decision with no outcome is an inspection boundary, never a job to replay.
use super::{History, HistoryError, Result};
use rusqlite::{OptionalExtension, params};

fn timestamp(ms: u64) -> Result<i64> {
    i64::try_from(ms).map_err(|_| HistoryError::Invalid("Git timestamp overflow"))
}

impl History {
    pub fn git_request_id(&self) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT 'git:'||lower(hex(randomblob(16)))", [], |row| {
                row.get(0)
            })?)
    }

    /// Only the exclusive desktop owner calls this on startup and shutdown.
    pub fn interrupt_git_approvals(&self, now: u64) -> Result<()> {
        self.db.execute("UPDATE permission_requests SET state='denied',
            resolved_at_ms=COALESCE(resolved_at_ms,?1),revoked_at_ms=?1,revocation_reason='interrupted'
            WHERE operation IN ('git_commit','git_merge','git_switch','git_discard','git_push')
              AND state IN ('pending','approved')", [timestamp(now)?])?;
        Ok(())
    }

    pub fn git_turn_completed(&self, session: &str, turn: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS(SELECT 1 FROM ask_requests r
            WHERE r.session_id=?1 AND r.stream_turn=?2 AND r.state='answered'
              AND NOT EXISTS(SELECT 1 FROM desktop_undo u WHERE u.session_id=r.session_id AND u.turn_no=r.turn_no))",
            params![session,turn], |r|r.get(0))?)
    }

    /// Keep the immutable original base for the diff and for the stricter undo path.
    /// Only a successful, daemon-authored commit may advance the inspected HEAD.
    pub fn reviewed_git_head(&self, session: &str, turn: &str) -> Result<Option<String>> {
        let latest = self.db.query_row(
            "SELECT p.operation,a.after_head FROM desktop_git_actions a JOIN permission_requests p USING(request_id)
             WHERE p.session_id=?1 AND p.turn_id=?2 AND p.operation IN ('git_commit','git_discard')
               AND (a.finished_at_ms IS NULL OR a.after_head IS NOT NULL)
             ORDER BY a.seq DESC LIMIT 1",params![session,turn],
            |r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).optional()?;
        match latest {
            None => Ok(None),
            Some((op, Some(head))) if op == "git_commit" => Ok(Some(head)),
            _ => Err(HistoryError::Invalid(
                "worktree discarded or requires manual inspection",
            )),
        }
    }

    pub fn begin_git_action(&self, id: &str, before: &str) -> Result<()> {
        if self.db.execute(
            "INSERT INTO desktop_git_actions(request_id,before_head)
            SELECT request_id,?2 FROM permission_requests WHERE request_id=?1 AND state='consumed'
            AND operation IN ('git_commit','git_merge','git_switch','git_discard','git_push')",
            params![id, before],
        )? != 1
        {
            return Err(HistoryError::Invalid(
                "Git write requires a consumed approval",
            ));
        }
        Ok(())
    }

    pub fn finish_git_action(&self, id: &str, after: Option<&str>, now: u64) -> Result<()> {
        if self.db.execute(
            "UPDATE desktop_git_actions SET after_head=?2,finished_at_ms=?3
            WHERE request_id=?1 AND finished_at_ms IS NULL",
            params![id, after, timestamp(now)?],
        )? != 1
        {
            return Err(HistoryError::Invalid("missing Git intent"));
        }
        Ok(())
    }
}
