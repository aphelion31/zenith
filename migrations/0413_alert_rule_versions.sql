-- Every change and deletion of a rule, so it can be looked at and brought back.
CREATE TABLE alert_rule_version (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    rule_uid TEXT NOT NULL,
    folder_uid TEXT NOT NULL,
    rule_group TEXT NOT NULL,
    title TEXT NOT NULL,
    is_paused BOOLEAN NOT NULL,
    interval_seconds INTEGER NOT NULL,
    spec JSONB NOT NULL,
    deleted BOOLEAN NOT NULL,
    at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX alert_rule_version_rule ON alert_rule_version (org_id, rule_uid, id);

CREATE FUNCTION keep_alert_rule_version() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    rule alert_rule;
BEGIN
    IF TG_OP = 'DELETE' THEN
        rule := OLD;
        -- Nothing is kept of an org that is being removed.
        IF NOT EXISTS (SELECT 1 FROM org WHERE id = OLD.org_id) THEN
            RETURN NULL;
        END IF;
    ELSE
        rule := NEW;
        -- Saving a group writes all its rules, only the changed ones are a new version.
        IF TG_OP = 'UPDATE' AND (OLD.spec, OLD.title, OLD.folder_uid, OLD.rule_group, OLD.is_paused,
            OLD.interval_seconds) IS NOT DISTINCT FROM (NEW.spec, NEW.title, NEW.folder_uid, NEW.rule_group,
            NEW.is_paused, NEW.interval_seconds) THEN
            RETURN NULL;
        END IF;
    END IF;
    INSERT INTO alert_rule_version
        (org_id, rule_uid, folder_uid, rule_group, title, is_paused, interval_seconds, spec, deleted)
    VALUES (rule.org_id, rule.uid, rule.folder_uid, rule.rule_group, rule.title, rule.is_paused,
        rule.interval_seconds, rule.spec, TG_OP = 'DELETE');
    RETURN NULL;
END
$$;

CREATE TRIGGER alert_rule_version
    AFTER INSERT OR DELETE OR UPDATE OF spec, title, folder_uid, rule_group, is_paused, interval_seconds
    ON alert_rule FOR EACH ROW EXECUTE FUNCTION keep_alert_rule_version();
