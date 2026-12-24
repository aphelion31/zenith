-- Deleted dashboards, kept for 30 days. The rows of the dashboard are stored as they were, so
-- nothing else has to know that a dashboard can be deleted.
CREATE TABLE deleted_dashboard (
    id BIGINT PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    title TEXT NOT NULL,
    deleted_by BIGINT NOT NULL,
    deleted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    dashboard JSONB NOT NULL,
    versions JSONB NOT NULL,
    acl JSONB
);
