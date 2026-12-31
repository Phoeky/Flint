-- v10 never recorded a wire turn ID. Leave both fields null for those rows.
ALTER TABLE ask_requests ADD COLUMN stream_turn TEXT;
ALTER TABLE ask_requests ADD COLUMN stream_task TEXT
    CHECK ((stream_turn IS NULL) = (stream_task IS NULL));
CREATE UNIQUE INDEX ask_stream_turns ON ask_requests(session_id, stream_turn) WHERE stream_turn IS NOT NULL;
CREATE UNIQUE INDEX ask_stream_tasks ON ask_requests(session_id, stream_task) WHERE stream_task IS NOT NULL;

CREATE TABLE session_events (
    session_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    turn_no INTEGER NOT NULL,
    timestamp_ms INTEGER NOT NULL CHECK (timestamp_ms >= 0),
    payload_json TEXT NOT NULL,
    PRIMARY KEY (session_id, sequence),
    FOREIGN KEY (session_id, turn_no) REFERENCES ask_requests(session_id, turn_no)
) STRICT, WITHOUT ROWID;
PRAGMA user_version = 11;
