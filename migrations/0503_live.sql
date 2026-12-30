-- Tell live subscribers that a dashboard changed, however the change was made.
CREATE FUNCTION announce_dashboard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    d dashboard;
BEGIN
    IF TG_OP = 'DELETE' THEN d := OLD; ELSE d := NEW; END IF;
    PERFORM pg_notify('zenith_live', json_build_object(
        'org', d.org_id, 'uid', d.uid, 'action', lower(TG_OP), 'version', d.version)::text);
    RETURN NULL;
END
$$;

CREATE TRIGGER dashboard_live AFTER INSERT OR UPDATE OR DELETE ON dashboard
    FOR EACH ROW EXECUTE FUNCTION announce_dashboard();
