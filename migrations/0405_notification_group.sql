-- One row per group of alerts someone is or will be told about, with what was last sent.
CREATE TABLE notification_group (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    receiver TEXT NOT NULL,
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
