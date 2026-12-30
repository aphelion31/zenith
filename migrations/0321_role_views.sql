-- Custom roles open what a permission list keeps from someone: a role with `folders:read`,
-- `dashboards:read` or `datasources:query` gives level 1. No role gives more than that.

-- Whether a role of the account, or of one of its teams, allows the action on everything or on the scope.
CREATE FUNCTION role_allows(p_org BIGINT, p_account BIGINT, p_action TEXT, p_scope TEXT)
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT EXISTS (
        SELECT 1 FROM role_permission
        WHERE action = p_action AND (scope IN ('', p_scope) OR right(scope, 1) = '*') AND role_id IN (
            SELECT role_id FROM account_role WHERE org_id = p_org AND account_id = p_account
            UNION SELECT role_id FROM global_role_binding WHERE account_id = p_account
            UNION SELECT r.role_id FROM team_role r JOIN team_member t USING (org_id, team_id)
                WHERE r.org_id = p_org AND t.account_id = p_account))
$$;

-- A role on a folder also holds for what is below it.
CREATE FUNCTION role_views(p_dashboard BIGINT, p_folder BIGINT, p_account BIGINT)
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    WITH RECURSIVE chain AS (
        SELECT id, parent_id, org_id, uid FROM folder WHERE id = p_folder
        UNION SELECT f.id, f.parent_id, f.org_id, f.uid FROM folder f JOIN chain c ON f.id = c.parent_id
    ), scopes AS (
        SELECT org_id, 'folders:uid:' || uid AS scope FROM chain
        UNION ALL SELECT org_id, 'dashboards:uid:' || uid FROM dashboard WHERE id = p_dashboard
    )
    SELECT EXISTS (
        SELECT 1 FROM scopes WHERE role_allows(org_id, p_account,
            CASE WHEN p_dashboard IS NULL THEN 'folders:read' ELSE 'dashboards:read' END, scope))
$$;

CREATE OR REPLACE FUNCTION access_level(p_dashboard BIGINT, p_folder BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INTEGER LANGUAGE plpgsql STABLE AS $$
DECLARE
    listed INTEGER;
BEGIN
    IF p_role = 'Admin' THEN
        RETURN 4;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM acl_of(p_dashboard, p_folder)) THEN
        RETURN CASE p_role WHEN 'Editor' THEN 2 ELSE 1 END;
    END IF;
    SELECT coalesce(max((i ->> 'permission')::int), 0) INTO listed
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
        WHEN p_role = 'Admin' THEN 4
        WHEN NOT EXISTS (SELECT 1 FROM resource_acl WHERE org_id = p_org AND kind = p_kind AND resource_id = p_id)
            THEN CASE WHEN p_kind <> 'datasources' THEN 0 WHEN p_role = 'Editor' THEN 2 ELSE 1 END
        ELSE greatest((
            SELECT max(a.permission) FROM resource_acl a
            WHERE a.org_id = p_org AND a.kind = p_kind AND a.resource_id = p_id
              AND (a.account_id = p_account OR a.builtin = p_role OR (a.builtin = 'Viewer' AND p_role = 'Editor')
                   OR EXISTS (SELECT 1 FROM team_member t WHERE t.team_id = a.team_id AND t.account_id = p_account))
        ), (
            SELECT 1 FROM data_source d
            WHERE p_kind = 'datasources' AND d.id = p_id
              AND role_allows(p_org, p_account, 'datasources:query', 'datasources:uid:' || d.uid)
        ), 0)
    END
$$;
