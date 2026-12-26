-- A custom role may give an alert rule action on a folder, which also holds for what is below it.
CREATE FUNCTION role_allows_folder(p_folder BIGINT, p_account BIGINT, p_action TEXT)
    RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    WITH RECURSIVE chain AS (
        SELECT id, parent_id, org_id, uid FROM folder WHERE id = p_folder
        UNION SELECT f.id, f.parent_id, f.org_id, f.uid FROM folder f JOIN chain c ON f.id = c.parent_id
    )
    SELECT EXISTS (SELECT 1 FROM chain WHERE role_allows(org_id, p_account, p_action, 'folders:uid:' || uid))
$$;

-- Whether the alert rules of a folder may be seen: the folder is, or a custom role says so.
CREATE FUNCTION rule_level(p_folder BIGINT, p_account BIGINT, p_role TEXT)
    RETURNS INTEGER LANGUAGE sql STABLE AS $$
    SELECT greatest(access_level(NULL, p_folder, p_account, p_role),
        CASE WHEN role_allows_folder(p_folder, p_account, 'alert.rules:read') THEN 1 ELSE 0 END)
$$;
