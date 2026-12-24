-- Who may use one data source or service account. Without rows the role defaults apply.
-- Folders and dashboards keep their lists in dashboard_acl, teams in team_member.
CREATE TABLE resource_acl (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('datasources', 'serviceaccounts')),
    resource_id BIGINT NOT NULL,
    account_id BIGINT,
    team_id BIGINT,
    builtin TEXT CHECK (builtin IN ('Viewer', 'Editor', 'Admin')),
    permission INT NOT NULL CHECK (permission IN (0, 1, 2, 4)),
    CHECK (num_nonnulls(account_id, team_id, builtin) = 1),
    UNIQUE NULLS NOT DISTINCT (org_id, kind, resource_id, account_id, team_id, builtin),
    FOREIGN KEY (org_id, account_id) REFERENCES org_member (org_id, account_id) ON DELETE CASCADE,
    FOREIGN KEY (org_id, team_id) REFERENCES team (org_id, id) ON DELETE CASCADE
);

-- 0 none, 1 use, 2 edit, 4 admin. An org Admin always has 4.
CREATE FUNCTION resource_level(p_org BIGINT, p_kind TEXT, p_id BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INT LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN p_role = 'Admin' THEN 4
        WHEN NOT EXISTS (SELECT 1 FROM resource_acl WHERE org_id = p_org AND kind = p_kind AND resource_id = p_id)
            THEN CASE WHEN p_kind <> 'datasources' THEN 0 WHEN p_role = 'Editor' THEN 2 ELSE 1 END
        ELSE coalesce((
            SELECT max(a.permission) FROM resource_acl a
            WHERE a.org_id = p_org AND a.kind = p_kind AND a.resource_id = p_id
              AND (a.account_id = p_account OR a.builtin = p_role OR (a.builtin = 'Viewer' AND p_role = 'Editor')
                   OR EXISTS (SELECT 1 FROM team_member t WHERE t.team_id = a.team_id AND t.account_id = p_account))
        ), 0)
    END
$$;
