use super::{History, HistoryError, PendingChange, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

// Keep registration and consumption aligned with native_effects.operation.
pub(super) const MUTATIONS: [&str; 3] = ["write_file", "apply_patch", "delete_file"];

/// Read-only evidence, not an execution capability. A missing completion does
/// not tell us whether the filesystem operation ran or what it changed.
#[derive(PartialEq, Eq)]
pub struct UnconfirmedNativeEffect {
    pub snapshot_id: String,
    pub session_id: String,
    pub task_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub operation: String,
    pub approval_id: Option<String>,
    pub started_at_ms: u64,
}

/// A return path for the exact live invocation. There is intentionally no way
/// to recreate this value from a stored ID after a crash. Dropping it leaves
/// the effect unconfirmed. No SQLite transaction is held across file IO.
#[must_use]
pub struct NativeEffect<'a> {
    history: &'a History,
    snapshot_id: &'a str,
}

impl NativeEffect<'_> {
    pub fn complete(self) -> Result<()> {
        self.settle(&self.history.db)
    }

    pub fn complete_change(
        self,
        pending: Option<PendingChange>,
        expected: Option<[u8; 32]>,
    ) -> Result<()> {
        let Some(change) = pending else {
            return self.complete();
        };
        let batch = self.history.write_batch()?;
        change.save(&batch, self.snapshot_id, expected)?;
        self.settle(batch.transaction()?)?;
        batch.commit()
    }

    fn settle(&self, db: &Connection) -> Result<()> {
        let changed = db.execute(
            "UPDATE native_effects SET completed_at_ms=CAST(unixepoch('subsec') * 1000 AS INTEGER)
             WHERE snapshot_id=?1 AND completed_at_ms IS NULL",
            [self.snapshot_id],
        )?;
        if changed != 1 {
            return Err(HistoryError::Invalid(
                "native effect completion not recorded",
            ));
        }
        Ok(())
    }
}

// A native preflight is only an observation. Recheck under the existing writer
// lock before publishing a snapshot, a mutation request, or a verification run.
pub(super) fn require_settled(tx: &Transaction<'_>, session: &str, task: &str) -> Result<()> {
    let unsettled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_effects WHERE session_id=?1 AND task_id=?2
            AND completed_at_ms IS NULL)",
        params![session, task],
        |row| row.get(0),
    )?;
    if unsettled {
        return Err(HistoryError::Invalid(
            "native effect requires reconciliation",
        ));
    }
    Ok(())
}

impl History {
    /// Commit the intent before any file mutation. Derive the owner from the
    /// existing snapshot, checking any one-shot grant against that same owner
    /// and fingerprint. A prior unsettled effect prevents another dispatch.
    pub fn begin_native_effect<'a>(
        &'a self,
        snapshot_id: &'a str,
        call_id: &str,
        operation: &str,
        approval_id: Option<&str>,
    ) -> Result<NativeEffect<'a>> {
        if self.schema_version < 9 {
            return Err(HistoryError::Version(9));
        }
        if !self.db.is_autocommit() || call_id.trim().is_empty() {
            return Err(HistoryError::Invalid("invalid native effect boundary"));
        }
        let changed = self.db.execute(
            "INSERT INTO native_effects(snapshot_id,session_id,task_id,turn_id,call_id,operation,approval_id)
             SELECT s.snapshot_id,s.session_id,s.task_id,s.turn_id,?2,?3,?4
             FROM snapshots s WHERE s.snapshot_id=?1 AND (?4 IS NULL OR EXISTS (
                 SELECT 1 FROM permission_requests p WHERE p.request_id=?4 AND p.state='consumed'
                 AND p.session_id=s.session_id AND p.task_id=s.task_id AND p.turn_id=s.turn_id
                 AND p.operation=?3 AND p.operation_fingerprint=s.operation_fingerprint))
             AND NOT EXISTS (SELECT 1 FROM task_executions t WHERE t.session_id=s.session_id
                 AND t.task_id=s.task_id AND (t.state<>'running' OR t.turn_id<>s.turn_id))",
            params![snapshot_id, call_id, operation, approval_id],
        )?;
        if changed != 1 {
            return Err(HistoryError::Invalid("native effect intent not recorded"));
        }
        Ok(NativeEffect {
            history: self,
            snapshot_id,
        })
    }

    /// Observe the single in-flight or interrupted operation for this owner
    /// in one statement. Do not load snapshots, grants, arguments or Blob data.
    /// None means no outstanding intent, not evidence of a successful edit.
    pub fn unconfirmed_native_effect(
        &self,
        session: &str,
        task: &str,
    ) -> Result<Option<UnconfirmedNativeEffect>> {
        if self.schema_version < 9 {
            return Err(HistoryError::Version(9));
        }
        let mut statement = self.db.prepare_cached(
            "SELECT snapshot_id,session_id,task_id,turn_id,call_id,operation,approval_id,started_at_ms
             FROM native_effects WHERE session_id=?1 AND task_id=?2 AND completed_at_ms IS NULL",
        )?;
        let mut rows = statement.query(params![session, task])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let started_at_ms = u64::try_from(row.get::<_, i64>(7)?)
            .map_err(|_| HistoryError::Invalid("negative native effect start time"))?;
        Ok(Some(UnconfirmedNativeEffect {
            snapshot_id: row.get(0)?,
            session_id: row.get(1)?,
            task_id: row.get(2)?,
            turn_id: row.get(3)?,
            call_id: row.get(4)?,
            operation: row.get(5)?,
            approval_id: row.get(6)?,
            started_at_ms,
        }))
    }

    /// Lightweight preflight for native tools. Fetch only the snapshot reference.
    pub fn unconfirmed_native_snapshot(&self, session: &str, task: &str) -> Result<Option<String>> {
        if self.schema_version < 9 {
            return Err(HistoryError::Version(9));
        }
        Ok(self
            .db
            .query_row(
                "SELECT snapshot_id FROM native_effects WHERE session_id=?1 AND task_id=?2
             AND completed_at_ms IS NULL",
                params![session, task],
                |row| row.get(0),
            )
            .optional()?)
    }
}
