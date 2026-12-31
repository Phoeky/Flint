-- Preserve the first decision time on previously approved tickets. Historical denials have
-- no known revocation reason and are deliberately not backfilled.
ALTER TABLE permission_requests ADD COLUMN revoked_at_ms INTEGER CHECK (revoked_at_ms >= 0);
ALTER TABLE permission_requests ADD COLUMN revocation_reason TEXT CHECK (
    (revocation_reason IS NULL AND revoked_at_ms IS NULL) OR
    (revocation_reason IS NOT NULL AND revoked_at_ms IS NOT NULL AND state='denied'
     AND revocation_reason IN ('expired','cancelled','disconnected','interrupted','invalidated'))
);
PRAGMA user_version = 8;
