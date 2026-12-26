-- Installed frontend plugins. The ZIP is kept here so that every server has the same files.
CREATE TABLE plugin (
    id TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    kind TEXT NOT NULL,
    meta JSONB NOT NULL,
    signature TEXT NOT NULL,
    sha256 BYTEA NOT NULL,
    archive BYTEA NOT NULL,
    installed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
