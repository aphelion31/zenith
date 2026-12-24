-- Quotas on dashboards, data sources and correlations, per org and for the server. Alert rules have
-- their own check in 0412.
ALTER TABLE quota DROP CONSTRAINT quota_kind_check;
ALTER TABLE quota ADD CONSTRAINT quota_kind_check CHECK (kind IN ('org', 'user', 'global'));

CREATE OR REPLACE FUNCTION quota_used(kind text, subject bigint, target text) RETURNS bigint LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN kind = 'user' THEN (SELECT count(*) FROM org_member WHERE account_id = subject)
        WHEN target = 'team' THEN (SELECT count(*) FROM team WHERE org_id = subject)
        WHEN target = 'api_key' THEN (SELECT count(*) FROM service_token WHERE org_id = subject)
        WHEN target = 'dashboard' THEN (SELECT count(*) FROM dashboard WHERE org_id = subject)
        WHEN target = 'data_source' THEN (SELECT count(*) FROM data_source WHERE org_id = subject)
        WHEN target = 'alert_rule' THEN (SELECT count(*) FROM alert_rule WHERE org_id = subject)
        ELSE (SELECT count(*) FROM org_member m JOIN account a ON a.id = m.account_id
              WHERE m.org_id = subject AND a.is_service = (target = 'service_account'))
    END
$$;

-- Checked after the insert, so that an upsert of an existing row is not refused. The lock makes
-- two inserts at the limit wait for each other.
CREATE FUNCTION enforce_quota() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    wanted TEXT := TG_ARGV[0];
    org BIGINT := (to_jsonb(NEW) ->> 'org_id')::bigint;
    allowed BIGINT;
    used BIGINT;
BEGIN
    SELECT max INTO allowed FROM quota WHERE kind = 'global' AND subject_id = 0 AND target = wanted;
    IF allowed >= 0 THEN
        PERFORM pg_advisory_xact_lock(hashtext('quota:' || wanted));
        IF wanted = 'user' THEN
            SELECT count(*) INTO used FROM account WHERE NOT is_service;
        ELSE
            EXECUTE format('SELECT count(*) FROM %I', TG_TABLE_NAME) INTO used;
        END IF;
        IF used > allowed THEN
            RAISE EXCEPTION 'quota reached' USING ERRCODE = 'ZQ001';
        END IF;
    END IF;
    IF TG_ARGV[1] = 'org' THEN
        SELECT max INTO allowed FROM quota
        WHERE kind = 'org' AND subject_id IN (org, 0) AND target = wanted ORDER BY subject_id DESC LIMIT 1;
        IF allowed >= 0 THEN
            PERFORM pg_advisory_xact_lock(hashtext('quota:' || wanted));
            IF quota_used('org', org, wanted) > allowed THEN
                RAISE EXCEPTION 'quota reached' USING ERRCODE = 'ZQ001';
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER quota AFTER INSERT ON dashboard FOR EACH ROW EXECUTE FUNCTION enforce_quota('dashboard', 'org');
CREATE TRIGGER quota AFTER INSERT ON data_source FOR EACH ROW EXECUTE FUNCTION enforce_quota('data_source', 'org');
CREATE TRIGGER quota AFTER INSERT ON correlation FOR EACH ROW EXECUTE FUNCTION enforce_quota('correlation', 'global');
CREATE TRIGGER quota AFTER INSERT ON org FOR EACH ROW EXECUTE FUNCTION enforce_quota('org', 'global');
CREATE TRIGGER quota AFTER INSERT ON service_token FOR EACH ROW EXECUTE FUNCTION enforce_quota('api_key', 'global');
CREATE TRIGGER quota AFTER INSERT ON account FOR EACH ROW WHEN (NOT NEW.is_service)
    EXECUTE FUNCTION enforce_quota('user', 'global');
