-- Installed atomically when a store first hosts code tasks. Existing Ask
-- records keep their original stream identities, timestamps and cursors.
CREATE TABLE code_tasks (
    run_id TEXT PRIMARY KEY REFERENCES task_executions(run_id),
    session_id TEXT NOT NULL,
    turn_no INTEGER NOT NULL,
    repository TEXT NOT NULL,
    checkout TEXT NOT NULL UNIQUE,
    branch TEXT NOT NULL,
    base_commit TEXT NOT NULL,
    UNIQUE(session_id, turn_no),
    FOREIGN KEY(session_id, turn_no) REFERENCES turns(session_id, turn_no)
) STRICT, WITHOUT ROWID;

CREATE TABLE code_steps (
    run_id TEXT NOT NULL REFERENCES code_tasks(run_id),
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 1 AND 100),
    call_id TEXT NOT NULL UNIQUE,
    target TEXT NOT NULL,
    content_hash BLOB NOT NULL CHECK(length(content_hash)=32),
    started_sequence INTEGER,
    completed_sequence INTEGER,
    snapshot_id TEXT UNIQUE REFERENCES native_effects(snapshot_id),
    PRIMARY KEY(run_id, ordinal),
    UNIQUE(run_id, target),
    CHECK ((completed_sequence IS NULL) = (snapshot_id IS NULL)),
    CHECK (completed_sequence IS NULL OR (started_sequence IS NOT NULL AND completed_sequence > started_sequence))
) STRICT, WITHOUT ROWID;

CREATE VIEW turn_owners AS
    SELECT session_id,turn_no,stream_task,stream_turn FROM ask_requests WHERE stream_task IS NOT NULL
    UNION ALL
    SELECT c.session_id,c.turn_no,e.task_id,e.turn_id FROM code_tasks c JOIN task_executions e USING(run_id);

CREATE TRIGGER unique_code_turn BEFORE INSERT ON ask_requests
WHEN NEW.stream_turn IS NOT NULL AND EXISTS (
    SELECT 1 FROM turn_owners WHERE session_id=NEW.session_id AND stream_turn=NEW.stream_turn
)
BEGIN SELECT RAISE(ABORT, 'turn already assigned'); END;

CREATE TABLE task_events (
    session_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    turn_no INTEGER NOT NULL,
    timestamp_ms INTEGER NOT NULL CHECK (timestamp_ms >= 0),
    payload_json TEXT NOT NULL,
    PRIMARY KEY (session_id, sequence),
    FOREIGN KEY (session_id, turn_no) REFERENCES turns(session_id, turn_no)
) STRICT, WITHOUT ROWID;
INSERT INTO task_events SELECT session_id,sequence,turn_no,timestamp_ms,payload_json FROM session_events;
DROP TABLE session_events;
ALTER TABLE task_events RENAME TO session_events;
PRAGMA user_version=12;
