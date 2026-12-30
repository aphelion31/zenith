-- Orgs isolate all data. Accounts come from Orbit tickets and are keyed by lowercase email.
CREATE TABLE org (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO org (name) VALUES ('Main');

CREATE TABLE account (
    id BIGSERIAL PRIMARY KEY,
    email TEXT NOT NULL UNIQUE CHECK (email = lower(email)),
    name TEXT NOT NULL,
    is_admin BOOLEAN NOT NULL,
    current_org_id BIGINT NOT NULL REFERENCES org (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE org_member (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('Viewer', 'Editor', 'Admin')),
    PRIMARY KEY (org_id, account_id)
);
