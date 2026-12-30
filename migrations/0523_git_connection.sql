-- A saved sign-in to a Git host, shared by repositories below its address.
CREATE TABLE git_connection (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    url TEXT NOT NULL,
    token BYTEA NOT NULL,
    PRIMARY KEY (org_id, name)
);
