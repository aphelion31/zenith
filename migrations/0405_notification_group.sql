-- One row per group of alerts and integration that is or will be told about it, with what was last
-- sent. Each integration has its own row, so a broken one does not hold back the others.
CREATE TABLE notification_group (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    receiver TEXT NOT NULL,
    -- The uid of the contact point, which can be deleted meanwhile.
    integration TEXT NOT NULL,
    labels JSONB NOT NULL,
    interval_seconds BIGINT NOT NULL,
    since TIMESTAMPTZ NOT NULL,
    sent_at TIMESTAMPTZ,
    sent JSONB NOT NULL DEFAULT '[]',
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at TIMESTAMPTZ NOT NULL DEFAULT 'epoch',
    -- Why the last attempt failed.
    error TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (org_id, key)
);
