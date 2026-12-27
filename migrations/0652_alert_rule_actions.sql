-- A custom role may give an alert rule action on a folder, which also holds for what is below it.
CREATE FUNCTION role_allows_folder(p_folder BIGINT, p_account BIGINT, p_action TEXT)
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    WITH RECURSIVE chain AS (
        SELECT id, parent_id, org_id, uid FROM folder WHERE id = p_folder
        UNION SELECT f.id, f.parent_id, f.org_id, f.uid FROM folder f JOIN chain c ON f.id = c.parent_id
    )
    SELECT EXISTS (SELECT 1 FROM chain WHERE role_allows(org_id, p_account, p_action, 'folders:uid:' || uid))
$$;

-- Whether the account may do an alert rule action in a folder. As Grafana has it, the folder has to
-- be visible and its rules readable for any of them. A custom role on the folder gives an action.
-- So does the level of the folder, unless the org took the action from the basic role and the folder
-- has no permission list of its own.
CREATE FUNCTION may_rules(p_folder BIGINT, p_account BIGINT, p_role TEXT, p_action TEXT)
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT coalesce(bool_and(
        role_allows_folder(p_folder, p_account, a.action)
        OR (f.level >= CASE a.action WHEN 'alert.rules:read' THEN 1 ELSE 2 END
            AND (NOT role_removed(f.org_id, p_role, p_account, ARRAY[a.action])
                 OR (p_role <> 'Admin' AND EXISTS (SELECT 1 FROM acl_of(NULL, p_folder)))))
    ), false)
    FROM (SELECT org_id, access_level(NULL, id, p_account, p_role) AS level FROM folder WHERE id = p_folder) f,
         unnest(ARRAY[p_action, 'alert.rules:read']) a(action)
    WHERE f.level > 0
$$;
