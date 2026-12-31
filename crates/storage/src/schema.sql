PRAGMA user_version = 3;

CREATE TABLE blobs (
    blob_hash TEXT PRIMARY KEY CHECK (
        length(blob_hash) = 64 AND blob_hash NOT GLOB '*[^0-9a-f]*'
    ),
    byte_len INTEGER NOT NULL CHECK (byte_len > 4096)
) STRICT, WITHOUT ROWID;

CREATE TABLE blob_refs (
    blob_hash TEXT NOT NULL,
    owner_kind TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    PRIMARY KEY (blob_hash, owner_kind, owner_key),
    FOREIGN KEY (blob_hash) REFERENCES blobs(blob_hash)
) STRICT, WITHOUT ROWID;

CREATE INDEX blob_refs_by_hash ON blob_refs (blob_hash);

CREATE TABLE turns (
    session_id TEXT NOT NULL,
    turn_no INTEGER NOT NULL CHECK (turn_no > 0),
    user_text TEXT NOT NULL,
    assistant_text TEXT NOT NULL,
    PRIMARY KEY (session_id, turn_no)
) STRICT, WITHOUT ROWID;

CREATE TABLE artifacts (
    session_id TEXT NOT NULL,
    turn_no INTEGER NOT NULL,
    call_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('tool', 'diff')),
    byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
    inline_text TEXT,
    blob_hash TEXT,
    preview TEXT,
    PRIMARY KEY (session_id, turn_no, call_id),
    FOREIGN KEY (session_id, turn_no) REFERENCES turns(session_id, turn_no),
    CHECK (
        (byte_len <= 4096 AND inline_text IS NOT NULL AND length(CAST(inline_text AS BLOB)) = byte_len
            AND blob_hash IS NULL AND preview IS NULL)
        OR
        (byte_len > 4096 AND inline_text IS NULL AND blob_hash IS NOT NULL
            AND length(blob_hash) = 64 AND blob_hash NOT GLOB '*[^0-9a-f]*'
            AND preview IS NOT NULL AND length(CAST(preview AS BLOB)) <= 4096)
    )
) STRICT, WITHOUT ROWID;

CREATE TABLE usage_snapshots (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id TEXT NOT NULL UNIQUE CHECK (length(request_id) > 0),
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL CHECK (length(task_id) > 0),
    turn_no INTEGER NOT NULL CHECK (turn_no > 0),
    snapshot_json TEXT NOT NULL,
    FOREIGN KEY (session_id, turn_no) REFERENCES turns(session_id, turn_no)
) STRICT;

CREATE INDEX usage_by_session_sequence ON usage_snapshots (session_id, sequence);
CREATE INDEX usage_by_task_sequence ON usage_snapshots (task_id, sequence);
CREATE INDEX usage_by_session_turn ON usage_snapshots (session_id, turn_no, sequence);
