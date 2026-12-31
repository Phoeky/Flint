CREATE TABLE permission_requests (
    request_id TEXT PRIMARY KEY CHECK (length(request_id) BETWEEN 1 AND 256),
    session_id TEXT NOT NULL CHECK (length(session_id) > 0),
    task_id TEXT NOT NULL CHECK (length(task_id) > 0),
    turn_id TEXT NOT NULL CHECK (length(turn_id) > 0),
    operation_fingerprint BLOB NOT NULL CHECK (length(operation_fingerprint) = 32),
    operation TEXT NOT NULL CHECK (length(operation) > 0),
    target TEXT NOT NULL CHECK (length(target) > 0),
    arguments_json TEXT NOT NULL,
    impact TEXT NOT NULL CHECK (length(impact) > 0),
    risk TEXT NOT NULL CHECK (length(risk) > 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms > created_at_ms),
    state TEXT NOT NULL CHECK (state IN ('pending', 'approved', 'denied', 'consumed')),
    resolved_at_ms INTEGER,
    consumed_at_ms INTEGER,
    CHECK (
        (state = 'pending' AND resolved_at_ms IS NULL AND consumed_at_ms IS NULL)
        OR
        (state IN ('approved', 'denied') AND resolved_at_ms IS NOT NULL AND consumed_at_ms IS NULL)
        OR
        (state = 'consumed' AND resolved_at_ms IS NOT NULL AND consumed_at_ms IS NOT NULL)
    )
) STRICT, WITHOUT ROWID;

CREATE INDEX permission_requests_by_task_state
    ON permission_requests (task_id, state, expires_at_ms);

PRAGMA user_version = 5;
