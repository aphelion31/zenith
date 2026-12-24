-- One notification policy tree per org. No row means the default tree.
CREATE TABLE notification_policy (
    org_id BIGINT PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    tree JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
