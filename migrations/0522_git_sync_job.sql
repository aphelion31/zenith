-- What was done with a repository: each read and each push, running or finished.
CREATE TABLE git_sync_job (
    id BIGSERIAL PRIMARY KEY,
    sync_id BIGINT NOT NULL REFERENCES git_sync (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'working',
    message TEXT NOT NULL DEFAULT '',
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ
);
CREATE INDEX git_sync_job_sync ON git_sync_job (sync_id, id);
