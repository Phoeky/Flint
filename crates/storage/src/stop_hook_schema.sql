CREATE TABLE stop_hook_runs (
    run_id TEXT PRIMARY KEY CHECK (length(run_id) BETWEEN 1 AND 256),
    session_id TEXT NOT NULL CHECK (length(session_id) BETWEEN 1 AND 256),
    task_id TEXT NOT NULL CHECK (length(task_id) BETWEEN 1 AND 256),
    turn_id TEXT NOT NULL CHECK (length(turn_id) BETWEEN 1 AND 256),
    state TEXT NOT NULL CHECK (state IN ('running', 'passed', 'failed', 'cancelled', 'timed_out', 'budget_exceeded', 'interrupted')),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    completed_at_ms INTEGER,
    CHECK ((state = 'running' AND completed_at_ms IS NULL) OR (state != 'running' AND completed_at_ms IS NOT NULL))
) STRICT, WITHOUT ROWID;
CREATE INDEX stop_hook_runs_by_task_time ON stop_hook_runs (task_id, created_at_ms);
CREATE TABLE stop_hook_checks (
    run_id TEXT NOT NULL REFERENCES stop_hook_runs(run_id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    check_id TEXT NOT NULL CHECK (length(check_id) BETWEEN 1 AND 256),
    program TEXT NOT NULL CHECK (length(program) BETWEEN 1 AND 16384),
    args_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'running', 'passed', 'failed', 'cancelled', 'timed_out', 'interrupted')),
    started_at_ms INTEGER,
    completed_at_ms INTEGER,
    exit_code INTEGER,
    summary TEXT,
    PRIMARY KEY (run_id, ordinal),
    UNIQUE (run_id, check_id),
    CHECK (
        (state = 'pending' AND started_at_ms IS NULL AND completed_at_ms IS NULL AND exit_code IS NULL AND summary IS NULL)
        OR (state = 'running' AND started_at_ms IS NOT NULL AND completed_at_ms IS NULL AND exit_code IS NULL AND summary IS NULL)
        OR (state = 'passed' AND started_at_ms IS NOT NULL AND completed_at_ms IS NOT NULL AND exit_code = 0 AND summary IS NOT NULL)
        OR (state IN ('failed', 'cancelled', 'timed_out', 'interrupted') AND started_at_ms IS NOT NULL AND completed_at_ms IS NOT NULL AND summary IS NOT NULL)
    )
) STRICT, WITHOUT ROWID;
CREATE INDEX stop_hook_checks_by_run_state ON stop_hook_checks (run_id, state);
PRAGMA user_version = 6;
