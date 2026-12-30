-- Uploaded images and other files of an org. The uid comes from the contents, so the same file is
-- kept once.
CREATE TABLE file (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    name TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    contents BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, uid)
);

CREATE TABLE file_meta (
    org_id BIGINT NOT NULL,
    uid TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (org_id, uid, key),
    FOREIGN KEY (org_id, uid) REFERENCES file (org_id, uid) ON DELETE CASCADE
);

CREATE TRIGGER quota AFTER INSERT ON file FOR EACH ROW EXECUTE FUNCTION enforce_quota('file', 'global');
