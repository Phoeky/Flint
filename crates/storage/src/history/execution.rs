//! Task transitions share the hook's transactions. There is deliberately no set_state API.
use super::{
    History, HistoryError, Result, StopHookCheckState, StopHookRunRecord, StopHookRunState,
    stop_hook_run_query, validate_stop_hook_id,
};
use flint_protocol::TaskState;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

impl History {
    /// Admit a running task once. Neither a completed task nor a historical run can be reused.
    pub fn start_execution(
        &mut self,
        session: &str,
        task: &str,
        turn: &str,
        run: &str,
        now_ms: u64,
    ) -> Result<()> {
        for id in [session, task, turn, run] {
            validate_stop_hook_id(id, "invalid execution identity")?;
        }
        let now_ms =
            i64::try_from(now_ms).map_err(|_| HistoryError::Invalid("execution time overflow"))?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO task_executions(session_id,task_id,turn_id,run_id,state,started_at_ms)
             SELECT ?1,?2,?3,?4,'running',?5
             WHERE NOT EXISTS (SELECT 1 FROM stop_hook_runs WHERE run_id=?4)
               AND NOT EXISTS (SELECT 1 FROM ask_requests WHERE session_id=?1 AND stream_task=?2)
               AND NOT EXISTS (SELECT 1 FROM native_effects WHERE session_id=?1 AND task_id=?2
                     AND completed_at_ms IS NULL)
             ON CONFLICT DO NOTHING",
            params![session, task, turn, run, now_ms],
        )?;
        if changed != 1 {
            return Err(HistoryError::StopHookRunIdentity);
        }
        tx.commit()?;
        Ok(())
    }

    pub fn execution_state(&self, run_id: &str) -> Result<Option<TaskState>> {
        if self.schema_version < 7 {
            return Ok(None);
        }
        let state: Option<String> = self
            .db
            .query_row(
                "SELECT CASE WHEN state='running' AND EXISTS (
                    SELECT 1 FROM permission_requests p WHERE p.session_id=t.session_id
                    AND p.task_id=t.task_id AND p.turn_id=t.turn_id AND p.state IN ('pending','approved')
                 ) THEN 'awaiting_approval' ELSE state END
                 FROM task_executions t WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match state.as_deref() {
            None => None,
            Some("running") => Some(TaskState::Running),
            Some("awaiting_approval") => Some(TaskState::AwaitingApproval),
            Some("verifying") => Some(TaskState::Verifying),
            Some("completed") if self.schema_version >= 12 => {
                Some(super::plan::after_verification(&self.db, run_id)?)
            }
            Some("completed") => Some(TaskState::Completed),
            Some("cancelled") => Some(TaskState::Cancelled),
            Some("failed") => Some(TaskState::Failed),
            Some("budget_exceeded") => Some(TaskState::BudgetExceeded),
            Some("recovering") => Some(TaskState::Recovering),
            Some(_) => return Err(HistoryError::Invalid("unknown execution state")),
        })
    }
}

// Hash the approved order and complete argv, not the mutable check results. Length framing
// prevents two different argument vectors from sharing the same input byte stream.
fn checklist_hash(run: &StopHookRunRecord) -> blake3::Hash {
    let mut hash = blake3::Hasher::new_derive_key("Flint frozen checklist v1");
    for check in &run.checks {
        hash.update(&check.ordinal.to_le_bytes());
        hash.update(&(check.args.len() as u64).to_le_bytes());
        for part in [&check.check_id, &check.program]
            .into_iter()
            .chain(&check.args)
        {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
    }
    hash.finalize()
}

pub(super) fn verifying(tx: &Transaction<'_>, run: &StopHookRunRecord) -> Result<()> {
    super::effects::require_settled(tx, &run.session_id, &run.task_id)?;
    let tracked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_executions WHERE run_id=?1 OR (session_id=?2 AND task_id=?3))",
        params![run.run_id,run.session_id,run.task_id], |row| row.get(0),
    )?;
    if !tracked {
        return Ok(());
    }
    if super::version(tx)? >= 12 {
        super::plan::verifying(tx, &run.run_id)?;
    }
    let changed = tx.execute(
        "UPDATE task_executions SET state='verifying',verifying_at_ms=?5,checklist_hash=?6
         WHERE run_id=?1 AND session_id=?2 AND task_id=?3 AND turn_id=?4 AND state='running'
           AND NOT EXISTS (SELECT 1 FROM permission_requests WHERE session_id=?2 AND task_id=?3
               AND turn_id=?4 AND state IN ('pending','approved'))",
        params![
            run.run_id,
            run.session_id,
            run.task_id,
            run.turn_id,
            i64::try_from(run.created_at_ms)
                .map_err(|_| HistoryError::Invalid("execution time overflow"))?,
            checklist_hash(run).as_bytes()
        ],
    )?;
    if changed != 1 {
        return Err(HistoryError::Invalid(
            "execution does not own this checklist",
        ));
    }
    Ok(())
}

pub(super) fn finish(
    tx: &Transaction<'_>,
    id: &str,
    state: StopHookRunState,
    now: i64,
) -> Result<()> {
    let tracked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_executions WHERE run_id=?1)",
        [id],
        |row| row.get(0),
    )?;
    if !tracked {
        return Ok(());
    }
    let run =
        stop_hook_run_query(tx, id)?.ok_or(HistoryError::Invalid("missing execution evidence"))?;
    if run.state != state {
        return Err(HistoryError::Invalid("hook terminal state not recorded"));
    }
    let next = match state {
        StopHookRunState::Passed => {
            if run.checks.is_empty()
                || run.checks.iter().any(|item| {
                    item.state != StopHookCheckState::Passed
                        || item.exit_code != Some(0)
                        || item.started_at_ms.is_none()
                        || item.completed_at_ms.is_none()
                        || item.summary.is_none()
                })
            {
                return Err(HistoryError::Invalid("missing passed check evidence"));
            }
            "completed"
        }
        StopHookRunState::Failed | StopHookRunState::TimedOut => "failed",
        StopHookRunState::Cancelled => "cancelled",
        StopHookRunState::BudgetExceeded => "budget_exceeded",
        _ => return Err(HistoryError::Invalid("non-terminal verification")),
    };
    let changed = tx.execute(
        "UPDATE task_executions SET state=?1,resolved_at_ms=?2
         WHERE run_id=?3 AND session_id=?4 AND task_id=?5 AND turn_id=?6
           AND state='verifying' AND checklist_hash=?7",
        params![
            next,
            now,
            id,
            run.session_id,
            run.task_id,
            run.turn_id,
            checklist_hash(&run).as_bytes()
        ],
    )?;
    if changed != 1 {
        return Err(HistoryError::Invalid(
            "execution identity or frozen checklist changed",
        ));
    }
    if super::version(tx)? >= 12 {
        let state = match state {
            StopHookRunState::Passed => super::plan::after_verification(tx, id)?,
            StopHookRunState::Cancelled => TaskState::Cancelled,
            StopHookRunState::BudgetExceeded => TaskState::BudgetExceeded,
            _ => TaskState::Failed,
        };
        super::plan::status(tx, id, state)?;
    }
    Ok(())
}
