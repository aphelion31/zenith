-- Contact points: where alerts are sent. Rows that share a name are one receiver.
CREATE TABLE contact_point (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    settings JSONB NOT NULL,
    -- Sealed with ZENITH_SECRET_KEY.
    secrets BYTEA NOT NULL,
    disable_resolve BOOLEAN NOT NULL,
    UNIQUE (org_id, uid)
);

CREATE INDEX contact_point_name ON contact_point (org_id, name);

CREATE TABLE notification_template (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (org_id, name)
);
