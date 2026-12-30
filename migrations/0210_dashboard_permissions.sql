-- Custom permission lists. A row replaces the role defaults for its folder or dashboard and
-- everything below it, and the lists along one path add up.
CREATE TABLE dashboard_acl (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    folder_id BIGINT UNIQUE REFERENCES folder (id) ON DELETE CASCADE,
    dashboard_id BIGINT UNIQUE REFERENCES dashboard (id) ON DELETE CASCADE,
    items JSONB NOT NULL,
    CHECK (num_nonnulls(folder_id, dashboard_id) = 1)
);

-- The lists that apply to a dashboard in a folder, or to a folder alone.
CREATE FUNCTION acl_of(p_dashboard BIGINT, p_folder BIGINT)
    RETURNS TABLE (node_folder BIGINT, node_dashboard BIGINT, items JSONB)
    LANGUAGE sql STABLE AS $$
    WITH RECURSIVE chain AS (
        SELECT id, parent_id FROM folder WHERE id = p_folder
        UNION SELECT f.id, f.parent_id FROM folder f JOIN chain c ON f.id = c.parent_id
    )
    SELECT a.folder_id, a.dashboard_id, a.items FROM dashboard_acl a
    WHERE a.dashboard_id = p_dashboard OR a.folder_id IN (SELECT id FROM chain)
$$;

-- 0 none, 1 view, 2 edit, 4 admin. plpgsql because team_member is created by a later migration.
-- ponytail: evaluated per row, materialise it if listings of large orgs get slow.
CREATE FUNCTION access_level(p_dashboard BIGINT, p_folder BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INTEGER LANGUAGE plpgsql STABLE AS $$
BEGIN
    IF p_role = 'Admin' THEN
        RETURN 4;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM acl_of(p_dashboard, p_folder)) THEN
        RETURN CASE p_role WHEN 'Editor' THEN 2 ELSE 1 END;
    END IF;
    RETURN coalesce((
        SELECT max((i ->> 'permission')::int)
        FROM acl_of(p_dashboard, p_folder) a, jsonb_array_elements(a.items) i
        WHERE (i ->> 'userId')::bigint = p_account
            OR i ->> 'role' = p_role
            OR (i ->> 'role' = 'Viewer' AND p_role = 'Editor')
            OR EXISTS (SELECT 1 FROM team_member t
                WHERE t.team_id = (i ->> 'teamId')::bigint AND t.account_id = p_account)
    ), 0);
END
$$;

-- Shared variables link to a library element just like library panels do.
CREATE OR REPLACE FUNCTION uses_library_element(data JSONB, element_uid TEXT) RETURNS BOOLEAN
    LANGUAGE sql IMMUTABLE
    RETURN jsonb_path_exists(data, '$.**.libraryPanel.uid ? (@ == $uid)', jsonb_build_object('uid', element_uid))
        OR jsonb_path_exists(data, '$.**.libraryVariable.uid ? (@ == $uid)', jsonb_build_object('uid', element_uid));
