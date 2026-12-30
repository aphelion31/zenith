-- What upstream's provisioning page keeps about a repository beside what reading it needs.
ALTER TABLE git_sync ADD COLUMN name TEXT;
ALTER TABLE git_sync ADD COLUMN spec JSONB;
ALTER TABLE git_sync ADD COLUMN generation BIGINT NOT NULL DEFAULT 1;
ALTER TABLE git_sync ADD COLUMN created_at TIMESTAMPTZ NOT NULL DEFAULT now();
CREATE UNIQUE INDEX git_sync_name ON git_sync (org_id, name);
-- Where in the repository each dashboard it made is.
ALTER TABLE git_sync_dashboard ADD COLUMN path TEXT NOT NULL DEFAULT '';
