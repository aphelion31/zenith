-- As Grafana has it, an Editor queries a data source and only an Admin changes it. A permission on
-- the data source itself still lets an Editor, a person or a team change that one.
CREATE OR REPLACE FUNCTION resource_level(p_org BIGINT, p_kind TEXT, p_id BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INT LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN p_role = 'Admin' THEN 4
        WHEN NOT EXISTS (SELECT 1 FROM resource_acl WHERE org_id = p_org AND kind = p_kind AND resource_id = p_id)
            THEN CASE WHEN p_kind = 'datasources' THEN 1 ELSE 0 END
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
