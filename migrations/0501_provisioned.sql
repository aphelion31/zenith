-- What file provisioning created, so that it only ever changes its own objects.
-- `tag` is a keyed hash of the definition last applied.
CREATE TABLE provisioned (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    uid TEXT NOT NULL,
    tag BYTEA NOT NULL,
    PRIMARY KEY (org_id, kind, uid)
);
