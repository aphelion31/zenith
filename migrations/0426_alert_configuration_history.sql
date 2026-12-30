-- Past states of the notification settings of an org, one row per transaction that changed them.
CREATE TABLE alert_configuration_history (
    id       bigserial PRIMARY KEY,
    org_id   bigint NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    txid     bigint NOT NULL,
    saved_at timestamptz NOT NULL DEFAULT now(),
    config   jsonb NOT NULL,
    UNIQUE (org_id, txid)
);

-- Secrets stay sealed inside the copy, as they are in their own table.
CREATE FUNCTION record_alert_configuration() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changed bigint;
BEGIN
    IF TG_OP = 'DELETE' THEN changed := OLD.org_id; ELSE changed := NEW.org_id; END IF;
    -- An org that is being removed keeps nothing.
    INSERT INTO alert_configuration_history (org_id, txid, config)
    SELECT o.id, txid_current(), jsonb_build_object(
        'contact_points', (SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]') FROM contact_point t WHERE t.org_id = o.id),
        'policy', (SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]') FROM notification_policy t WHERE t.org_id = o.id),
        'policy_trees', (SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]') FROM policy_tree t WHERE t.org_id = o.id),
        'mute_timings', (SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]') FROM mute_timing t WHERE t.org_id = o.id),
        'templates', (SELECT coalesce(jsonb_agg(to_jsonb(t)), '[]') FROM notification_template t WHERE t.org_id = o.id))
    FROM org o WHERE o.id = changed
    ON CONFLICT (org_id, txid) DO UPDATE SET config = excluded.config;
    DELETE FROM alert_configuration_history WHERE org_id = changed AND id <= (
        SELECT id FROM alert_configuration_history WHERE org_id = changed ORDER BY id DESC OFFSET 100 LIMIT 1);
    RETURN NULL;
END $$;

CREATE CONSTRAINT TRIGGER contact_point_history AFTER INSERT OR UPDATE OR DELETE ON contact_point
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_alert_configuration();
CREATE CONSTRAINT TRIGGER notification_policy_history AFTER INSERT OR UPDATE OR DELETE ON notification_policy
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_alert_configuration();
CREATE CONSTRAINT TRIGGER policy_tree_history AFTER INSERT OR UPDATE OR DELETE ON policy_tree
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_alert_configuration();
CREATE CONSTRAINT TRIGGER mute_timing_history AFTER INSERT OR UPDATE OR DELETE ON mute_timing
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_alert_configuration();
CREATE CONSTRAINT TRIGGER notification_template_history AFTER INSERT OR UPDATE OR DELETE ON notification_template
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_alert_configuration();
