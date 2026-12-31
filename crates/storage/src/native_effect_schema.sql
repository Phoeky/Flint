-- Separate commits on either side of a filesystem mutation. A missing completion
-- is evidence of uncertainty, never permission to retry. Do not infer old results
-- from v8 snapshots: they were recorded even for operations that never ran.
CREATE TABLE native_effects (
    snapshot_id TEXT PRIMARY KEY REFERENCES snapshots(snapshot_id),
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    call_id TEXT NOT NULL CHECK (length(call_id) BETWEEN 1 AND 512),
    operation TEXT NOT NULL CHECK (operation IN ('write_file','apply_patch','delete_file')),
    approval_id TEXT UNIQUE REFERENCES permission_requests(request_id),
    started_at_ms INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    completed_at_ms INTEGER CHECK (completed_at_ms >= started_at_ms),
    CHECK (operation <> 'delete_file' OR approval_id IS NOT NULL),
    UNIQUE(session_id, task_id, turn_id, call_id)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX one_unconfirmed_effect_per_task ON native_effects(session_id, task_id)
    WHERE completed_at_ms IS NULL;
PRAGMA user_version = 9;
