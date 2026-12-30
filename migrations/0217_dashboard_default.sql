-- Defaults for new dashboards and panels. The tier is `org`, `folder/<uid>` or `user/<id>`.
CREATE TABLE dashboard_default (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    tier TEXT NOT NULL,
    spec JSONB NOT NULL,
    PRIMARY KEY (org_id, tier)
);
