-- What was made over the provisioning API, by the kind of resource and its uid or name.
CREATE TABLE alert_provenance (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    PRIMARY KEY (org_id, kind, key)
);

-- However a resource is removed, its mark goes with it.
CREATE FUNCTION forget_provenance() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM alert_provenance WHERE org_id = OLD.org_id AND kind = TG_ARGV[0]
        AND key = coalesce(to_jsonb(OLD) ->> TG_ARGV[1], '');
    RETURN NULL;
END $$;

CREATE TRIGGER forget_provenance AFTER DELETE ON alert_rule
    FOR EACH ROW EXECUTE FUNCTION forget_provenance('rule', 'uid');
CREATE TRIGGER forget_provenance AFTER DELETE ON contact_point
    FOR EACH ROW EXECUTE FUNCTION forget_provenance('contact', 'uid');
CREATE TRIGGER forget_provenance AFTER DELETE ON mute_timing
    FOR EACH ROW EXECUTE FUNCTION forget_provenance('mute', 'name');
CREATE TRIGGER forget_provenance AFTER DELETE ON notification_template
    FOR EACH ROW EXECUTE FUNCTION forget_provenance('template', 'name');
CREATE TRIGGER forget_provenance AFTER DELETE ON notification_policy
    FOR EACH ROW EXECUTE FUNCTION forget_provenance('policy', '');
