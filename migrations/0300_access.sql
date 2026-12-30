-- Access: service accounts and their tokens, teams, custom roles and quotas.
-- A service account is an account that signs in with a token. Its single membership fixes its org.
ALTER TABLE account
    ADD COLUMN is_service BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN is_disabled BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE service_token (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL,
    account_id BIGINT NOT NULL,
    name TEXT NOT NULL,
    token_hash BYTEA NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    UNIQUE (account_id, name),
    FOREIGN KEY (org_id, account_id) REFERENCES org_member (org_id, account_id) ON DELETE CASCADE
);

CREATE TABLE team (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    email TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, name),
    UNIQUE (org_id, id)
);

-- permission: 0 is a member, 4 is a team admin. Leaving the org leaves the team.
CREATE TABLE team_member (
    org_id BIGINT NOT NULL,
    team_id BIGINT NOT NULL,
    account_id BIGINT NOT NULL,
    permission INT NOT NULL DEFAULT 0 CHECK (permission IN (0, 4)),
    PRIMARY KEY (team_id, account_id),
    FOREIGN KEY (org_id, team_id) REFERENCES team (org_id, id) ON DELETE CASCADE,
    FOREIGN KEY (org_id, account_id) REFERENCES org_member (org_id, account_id) ON DELETE CASCADE
);

-- A role without an org is global: every org sees it and only a superadmin changes it.
CREATE TABLE role (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    display_name TEXT NOT NULL,
    description TEXT NOT NULL,
    group_name TEXT NOT NULL,
    hidden BOOLEAN NOT NULL,
    version INT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (org_id, name)
);

CREATE TABLE role_permission (
    role_id BIGINT NOT NULL REFERENCES role (id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    scope TEXT NOT NULL,
    PRIMARY KEY (role_id, action, scope)
);

CREATE TABLE account_role (
    org_id BIGINT NOT NULL,
    account_id BIGINT NOT NULL,
    role_id BIGINT NOT NULL REFERENCES role (id) ON DELETE CASCADE,
    PRIMARY KEY (org_id, account_id, role_id),
    FOREIGN KEY (org_id, account_id) REFERENCES org_member (org_id, account_id) ON DELETE CASCADE
);

CREATE TABLE team_role (
    org_id BIGINT NOT NULL,
    team_id BIGINT NOT NULL,
    role_id BIGINT NOT NULL REFERENCES role (id) ON DELETE CASCADE,
    PRIMARY KEY (org_id, team_id, role_id),
    FOREIGN KEY (org_id, team_id) REFERENCES team (org_id, id) ON DELETE CASCADE
);

CREATE FUNCTION role_json(r role) RETURNS json LANGUAGE sql STABLE AS $$
    SELECT json_build_object(
        'uid', r.uid, 'name', r.name, 'displayName', r.display_name, 'description', r.description,
        'group', r.group_name, 'hidden', r.hidden, 'global', r.org_id IS NULL, 'version', r.version,
        'created', r.created_at, 'updated', r.updated_at,
        'permissions', (SELECT coalesce(json_agg(json_build_object('action', p.action, 'scope', p.scope)
                                                 ORDER BY p.action, p.scope), '[]')
                        FROM role_permission p WHERE p.role_id = r.id))
$$;

-- A limit of -1, like a missing row, means no limit.
CREATE TABLE quota (
    kind TEXT NOT NULL CHECK (kind IN ('org', 'user')),
    subject_id BIGINT NOT NULL,
    target TEXT NOT NULL,
    max BIGINT NOT NULL CHECK (max >= -1),
    PRIMARY KEY (kind, subject_id, target)
);

CREATE FUNCTION quota_used(kind text, subject bigint, target text) RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN kind = 'user' THEN (SELECT count(*) FROM org_member WHERE account_id = subject)
        WHEN target = 'team' THEN (SELECT count(*) FROM team WHERE org_id = subject)
        WHEN target = 'api_key' THEN (SELECT count(*) FROM service_token WHERE org_id = subject)
        ELSE (SELECT count(*) FROM org_member m JOIN account a ON a.id = m.account_id
              WHERE m.org_id = subject AND a.is_service = (target = 'service_account'))
    END
$$;
