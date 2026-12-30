-- Limits on alert rules. A trigger, because rules are written by the API, the group API, the file
-- import and provisioning. Deferred, so that replacing the rules of a group counts what remains.
CREATE OR REPLACE FUNCTION quota_used(kind text, subject bigint, target text) RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN kind = 'user' THEN (SELECT count(*) FROM org_member WHERE account_id = subject)
        WHEN target = 'alert_rule' THEN (SELECT count(*) FROM alert_rule WHERE org_id = subject)
        WHEN target = 'team' THEN (SELECT count(*) FROM team WHERE org_id = subject)
        WHEN target = 'api_key' THEN (SELECT count(*) FROM service_token WHERE org_id = subject)
        ELSE (SELECT count(*) FROM org_member m JOIN account a ON a.id = m.account_id
              WHERE m.org_id = subject AND a.is_service = (target = 'service_account'))
    END
$$;

CREATE FUNCTION check_alert_rule_quota() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    most bigint;
BEGIN
    -- One writer counts at a time, held until the transaction ends.
    PERFORM pg_advisory_xact_lock(hashtext('alert_rule_quota'));
    IF TG_OP = 'INSERT' THEN
        SELECT max INTO most FROM quota
            WHERE kind = 'org' AND subject_id IN (NEW.org_id, 0) AND target = 'alert_rule'
            ORDER BY subject_id DESC LIMIT 1;
        IF most >= 0 AND quota_used('org', NEW.org_id, 'alert_rule') > most THEN
            RAISE check_violation USING CONSTRAINT = 'alert_rule_quota';
        END IF;
        SELECT value::bigint INTO most FROM server_setting WHERE key = 'quota.global_alert_rule';
        IF most >= 0 AND (SELECT count(*) FROM alert_rule) > most THEN
            RAISE check_violation USING CONSTRAINT = 'alert_rule_quota';
        END IF;
    END IF;
    SELECT value::bigint INTO most FROM server_setting WHERE key = 'quota.alerting_rule_group_rules';
    IF most > 0 AND (SELECT count(*) FROM alert_rule
        WHERE org_id = NEW.org_id AND folder_uid = NEW.folder_uid AND rule_group = NEW.rule_group) > most THEN
        RAISE check_violation USING CONSTRAINT = 'alert_rule_quota';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER alert_rule_quota AFTER INSERT OR UPDATE OF folder_uid, rule_group ON alert_rule
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_alert_rule_quota();
