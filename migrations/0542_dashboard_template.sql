-- Dashboards an org keeps to start new ones from.
CREATE TABLE dashboard_template (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    data JSONB NOT NULL,
    UNIQUE (org_id, name)
);
