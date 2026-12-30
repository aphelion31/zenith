-- Queries and errors of each data source on each day.
CREATE TABLE data_source_usage (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    source_uid TEXT NOT NULL,
    day DATE NOT NULL,
    queries BIGINT NOT NULL DEFAULT 0,
    errors BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (org_id, source_uid, day)
);

-- Visits of each public link on each day, and when each invited address last came.
CREATE TABLE public_dashboard_usage (
    org_id BIGINT NOT NULL,
    link_uid TEXT NOT NULL,
    day DATE NOT NULL,
    views BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (org_id, link_uid, day),
    FOREIGN KEY (org_id, link_uid) REFERENCES public_dashboard (org_id, uid) ON DELETE CASCADE
);
ALTER TABLE public_dashboard_email ADD COLUMN last_seen_at TIMESTAMPTZ;
