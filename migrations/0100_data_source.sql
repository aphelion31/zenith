-- Connections to the systems queries read from. `secrets` is AES-256-GCM ciphertext.
CREATE TABLE data_source (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    access TEXT NOT NULL,
    url TEXT NOT NULL,
    db_user TEXT NOT NULL,
    db_name TEXT NOT NULL,
    basic_auth BOOLEAN NOT NULL,
    basic_auth_user TEXT NOT NULL,
    with_credentials BOOLEAN NOT NULL,
    is_default BOOLEAN NOT NULL,
    json_data JSONB NOT NULL,
    secrets BYTEA NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    UNIQUE (org_id, uid),
    UNIQUE (org_id, name)
);

CREATE UNIQUE INDEX data_source_one_default ON data_source (org_id) WHERE is_default;
