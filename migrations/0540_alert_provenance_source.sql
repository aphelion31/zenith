-- What made a resource: the API, a provisioning file or an import that was not promoted yet.
ALTER TABLE alert_provenance ADD COLUMN provenance TEXT NOT NULL DEFAULT 'api';
ALTER TABLE alert_provenance ADD COLUMN source TEXT NOT NULL DEFAULT '';

-- What provisioning files made before this column existed.
INSERT INTO alert_provenance (org_id, kind, key, provenance)
SELECT org_id, split_part(uid, ':', 1),
    CASE WHEN uid = 'policy' THEN '' ELSE substr(uid, strpos(uid, ':') + 1) END, 'file'
FROM provisioned WHERE kind = 'alerting' AND (uid LIKE 'rule:%' OR uid LIKE 'mute:%' OR uid = 'policy')
ON CONFLICT DO NOTHING;
