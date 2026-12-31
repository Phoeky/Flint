-- A provider request owns exactly one Ask turn. Existing turns have no inferred state.
CREATE TABLE ask_requests (
    session_id TEXT NOT NULL,
    turn_no INTEGER NOT NULL,
    request_id TEXT NOT NULL UNIQUE REFERENCES usage_snapshots(request_id),
    state TEXT NOT NULL CHECK (state IN ('streaming','answered','cancelled','failed','timed_out','interrupted')),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    resolved_at_ms INTEGER CHECK (resolved_at_ms >= 0),
    PRIMARY KEY (session_id, turn_no),
    FOREIGN KEY (session_id, turn_no) REFERENCES turns(session_id, turn_no),
    CHECK ((state = 'streaming') = (resolved_at_ms IS NULL))
) STRICT, WITHOUT ROWID;
CREATE INDEX unfinished_asks ON ask_requests(state) WHERE state='streaming';
PRAGMA user_version = 10;
