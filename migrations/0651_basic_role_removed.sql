-- What an org has taken away from a basic role. No rows means the roles are as they come.
CREATE TABLE basic_role_removed (
    org_id bigint NOT NULL REFERENCES org(id) ON DELETE CASCADE,
    role   text   NOT NULL CHECK (role IN ('Viewer', 'Editor', 'Admin')),
    action text   NOT NULL,
    PRIMARY KEY (org_id, role, action)
);

CREATE FUNCTION role_removed(p_org BIGINT, p_role TEXT, p_account BIGINT, p_actions TEXT[])
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM basic_role_removed
                   WHERE org_id = p_org AND role = p_role AND action = ANY(p_actions))
       AND NOT coalesce((SELECT is_admin FROM account WHERE id = p_account), false)
$$;

-- The level a basic role gives where no permission list says otherwise, less what was taken from it.
-- Taking away any way of changing a thing leaves it read only, which denies more rather than less.
CREATE FUNCTION default_level(p_org BIGINT, p_kind TEXT, p_account BIGINT, p_role TEXT, p_level INT)
    RETURNS INT LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN p_level = 0 THEN 0
        WHEN role_removed(p_org, p_role, p_account, CASE p_kind
                WHEN 'datasources' THEN ARRAY['datasources:query']
                ELSE ARRAY[p_kind || ':read'] END) THEN 0
        WHEN role_removed(p_org, p_role, p_account,
                ARRAY[p_kind || ':write', p_kind || ':create', p_kind || ':delete']
                || CASE WHEN p_kind = 'folders'
                        THEN ARRAY['dashboards:write', 'dashboards:create', 'dashboards:delete']
                        ELSE '{}'::text[] END) THEN least(p_level, 1)
        WHEN role_removed(p_org, p_role, p_account,
                ARRAY[p_kind || '.permissions:write']) THEN least(p_level, 2)
        ELSE p_level
    END
$$;

CREATE OR REPLACE FUNCTION access_level(p_dashboard BIGINT, p_folder BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INTEGER LANGUAGE plpgsql STABLE AS $$
DECLARE
    listed INTEGER;
    base INTEGER := CASE p_role WHEN 'Admin' THEN 4 WHEN 'Editor' THEN 2 ELSE 1 END;
BEGIN
    -- Only looked up when something was taken from any role at all.
    IF EXISTS (SELECT 1 FROM basic_role_removed) THEN
        base := default_level(coalesce(
                (SELECT org_id FROM dashboard WHERE id = p_dashboard),
                (SELECT org_id FROM folder WHERE id = p_folder),
                (SELECT org_id FROM org_member m JOIN account a ON a.id = m.account_id
                 WHERE a.id = p_account AND (a.is_service OR m.org_id = a.current_org_id) LIMIT 1)),
            CASE WHEN p_dashboard IS NULL THEN 'folders' ELSE 'dashboards' END, p_account, p_role, base);
    END IF;
    IF p_role <> 'Admin' AND EXISTS (SELECT 1 FROM acl_of(p_dashboard, p_folder)) THEN
        base := 0;
    ELSIF NOT EXISTS (SELECT 1 FROM acl_of(p_dashboard, p_folder)) THEN
        IF base = 0 AND role_views(p_dashboard, p_folder, p_account) THEN
            RETURN 1;
        END IF;
        RETURN base;
    ELSIF base = 4 THEN
        RETURN 4;
    END IF;
    SELECT greatest(base, coalesce(max((i ->> 'permission')::int), 0)) INTO listed
        FROM acl_of(p_dashboard, p_folder) a, jsonb_array_elements(a.items) i
        WHERE (i ->> 'userId')::bigint = p_account
            OR i ->> 'role' = p_role
            OR (i ->> 'role' = 'Viewer' AND p_role = 'Editor')
            OR EXISTS (SELECT 1 FROM team_member t
                WHERE t.team_id = (i ->> 'teamId')::bigint AND t.account_id = p_account);
    IF listed = 0 AND role_views(p_dashboard, p_folder, p_account) THEN
        RETURN 1;
    END IF;
    RETURN listed;
END
$$;

CREATE OR REPLACE FUNCTION resource_level(p_org BIGINT, p_kind TEXT, p_id BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INT LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN p_role = 'Admin' AND NOT EXISTS (SELECT 1 FROM basic_role_removed WHERE org_id = p_org) THEN 4
        WHEN p_role <> 'Admin'
             AND EXISTS (SELECT 1 FROM resource_acl WHERE org_id = p_org AND kind = p_kind AND resource_id = p_id)
            THEN greatest((
                SELECT max(a.permission) FROM resource_acl a
                WHERE a.org_id = p_org AND a.kind = p_kind AND a.resource_id = p_id
                  AND (a.account_id = p_account OR a.builtin = p_role OR (a.builtin = 'Viewer' AND p_role = 'Editor')
                       OR EXISTS (SELECT 1 FROM team_member t WHERE t.team_id = a.team_id AND t.account_id = p_account))
            ), (
                SELECT 1 FROM data_source d
                WHERE p_kind = 'datasources' AND d.id = p_id
                  AND role_allows(p_org, p_account, 'datasources:query', 'datasources:uid:' || d.uid)
            ), 0)
        ELSE greatest(
            default_level(p_org, p_kind, p_account, p_role, CASE
                WHEN p_role = 'Admin' THEN 4 WHEN p_kind = 'datasources' THEN 1 ELSE 0 END),
            (SELECT max(a.permission) FROM resource_acl a
             WHERE a.org_id = p_org AND a.kind = p_kind AND a.resource_id = p_id
               AND (a.account_id = p_account
                    OR EXISTS (SELECT 1 FROM team_member t WHERE t.team_id = a.team_id AND t.account_id = p_account))))
    END
$$;
