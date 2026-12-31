-- A single, non-replayable completion attempt for an admitted headless task.
-- Reserve its run ID before starting any checks. Legacy stand-alone hooks have no task.
CREATE TABLE task_executions (
    session_id TEXT NOT NULL CHECK (length(session_id) BETWEEN 1 AND 256),
    task_id TEXT NOT NULL CHECK (length(task_id) BETWEEN 1 AND 256),
    turn_id TEXT NOT NULL CHECK (length(turn_id) BETWEEN 1 AND 256),
    run_id TEXT NOT NULL UNIQUE CHECK (length(run_id) BETWEEN 1 AND 256),
    state TEXT NOT NULL CHECK (state IN ('running','verifying','completed','failed','cancelled','budget_exceeded','recovering')),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    verifying_at_ms INTEGER,
    checklist_hash BLOB CHECK (length(checklist_hash) = 32),
    resolved_at_ms INTEGER,
    PRIMARY KEY (session_id, task_id),
    CHECK ((verifying_at_ms IS NULL) = (checklist_hash IS NULL)),
    CHECK ((state IN ('running','verifying')) = (resolved_at_ms IS NULL)),
    CHECK (state = 'recovering' OR ((state = 'running') = (verifying_at_ms IS NULL)))
) STRICT, WITHOUT ROWID;
CREATE INDEX unfinished_executions ON task_executions(state) WHERE state IN ('running','verifying');
PRAGMA user_version = 7;
