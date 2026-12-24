-- External stores a secure value can live in: HashiCorp Vault, KV version 2.
CREATE TABLE secret_keeper (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    url TEXT NOT NULL,
    mount TEXT NOT NULL,
    token BYTEA NOT NULL,
    PRIMARY KEY (org_id, name)
);
-- Empty keeper: the value is Zenith's own. A keeper with an empty reference: Zenith wrote it there.
-- `value` keeps a sealed copy of what the keeper last answered.
ALTER TABLE secure_value ADD COLUMN keeper TEXT NOT NULL DEFAULT '';
ALTER TABLE secure_value ADD COLUMN reference TEXT NOT NULL DEFAULT '';
