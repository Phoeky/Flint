CREATE TABLE snapshots (
    snapshot_id TEXT PRIMARY KEY CHECK (length(snapshot_id) BETWEEN 1 AND 256),
    session_id TEXT NOT NULL CHECK (length(session_id) > 0),
    task_id TEXT NOT NULL CHECK (length(task_id) > 0),
    turn_id TEXT NOT NULL CHECK (length(turn_id) > 0),
    operation_fingerprint BLOB NOT NULL CHECK (length(operation_fingerprint) = 32),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0)
) STRICT, WITHOUT ROWID;

CREATE INDEX snapshots_by_task_time ON snapshots (task_id, created_at_ms DESC);

CREATE TABLE snapshot_files (
    snapshot_id TEXT NOT NULL,
    target_index INTEGER NOT NULL CHECK (target_index >= 0),
    path TEXT NOT NULL CHECK (length(path) > 0),
    existed INTEGER NOT NULL CHECK (existed IN (0, 1)),
    read_only INTEGER NOT NULL CHECK (read_only IN (0, 1)),
    byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
    inline_bytes BLOB,
    blob_hash TEXT,
    PRIMARY KEY (snapshot_id, target_index),
    UNIQUE (snapshot_id, path),
    FOREIGN KEY (snapshot_id) REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    FOREIGN KEY (blob_hash) REFERENCES blobs(blob_hash),
    CHECK (
        (existed = 0 AND read_only = 0 AND byte_len = 0
            AND inline_bytes = X'' AND blob_hash IS NULL)
        OR
        (existed = 1 AND (
            (byte_len <= 4096 AND inline_bytes IS NOT NULL
                AND length(inline_bytes) = byte_len AND blob_hash IS NULL)
            OR
            (byte_len > 4096 AND inline_bytes IS NULL AND blob_hash IS NOT NULL
                AND length(blob_hash) = 64 AND blob_hash NOT GLOB '*[^0-9a-f]*')
        ))
    )
) STRICT, WITHOUT ROWID;

CREATE INDEX snapshot_files_by_blob ON snapshot_files (blob_hash);

PRAGMA user_version = 4;
