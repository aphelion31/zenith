-- Repositories whose dashboard files are read on a schedule. The token is sealed like a data
-- source secret.
CREATE TABLE git_sync (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    token BYTEA NOT NULL,
    path TEXT NOT NULL,
    folder TEXT NOT NULL,
    interval_minutes INT NOT NULL CHECK (interval_minutes BETWEEN 1 AND 10080),
    next_run TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_run TIMESTAMPTZ,
    last_result TEXT NOT NULL DEFAULT ''
);

-- The dashboards a repository made, so that only those are removed with their file.
CREATE TABLE git_sync_dashboard (
    sync_id BIGINT NOT NULL REFERENCES git_sync (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    PRIMARY KEY (sync_id, uid)
);
