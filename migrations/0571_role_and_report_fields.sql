-- When each permission of a role was given, which is when the role was last written, and whether
-- the role came from a mapping of outside groups, which Zenith has none of.
CREATE OR REPLACE FUNCTION role_json(r role) RETURNS json LANGUAGE sql STABLE AS $$
    SELECT json_build_object(
        'uid', r.uid, 'name', r.name, 'displayName', r.display_name, 'description', r.description,
        'group', r.group_name, 'hidden', r.hidden, 'global', r.org_id IS NULL, 'version', r.version,
        'mapped', false, 'created', r.created_at, 'updated', r.updated_at,
        'permissions', (SELECT coalesce(json_agg(json_build_object('action', p.action, 'scope', p.scope,
                                                     'created', r.updated_at, 'updated', r.updated_at)
                                                 ORDER BY p.action, p.scope), '[]')
                        FROM role_permission p WHERE p.role_id = r.id))
$$;

-- Who last changed the report settings of the org.
ALTER TABLE report_setting ADD COLUMN updated_by BIGINT NOT NULL DEFAULT 0;
