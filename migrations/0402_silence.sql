-- A silence mutes notifications for matching alerts between two moments. Ended ones stay as history.
CREATE TABLE silence (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    id TEXT NOT NULL DEFAULT gen_random_uuid()::text,
    matchers JSONB NOT NULL,
    starts_at TIMESTAMPTZ NOT NULL,
    ends_at TIMESTAMPTZ NOT NULL CHECK (ends_at >= starts_at),
    created_by TEXT NOT NULL,
    comment TEXT NOT NULL,
    PRIMARY KEY (org_id, id)
);
