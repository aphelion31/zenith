-- The repository registered at startup from provisioning.bootstrap_path, at most one.
ALTER TABLE git_sync ADD COLUMN bootstrap BOOLEAN NOT NULL DEFAULT false;
CREATE UNIQUE INDEX git_sync_bootstrap ON git_sync (bootstrap) WHERE bootstrap;
