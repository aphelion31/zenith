-- The number the provisioning API gives next to the uid of a rule.
ALTER TABLE alert_rule ADD COLUMN id BIGSERIAL UNIQUE;

-- The file a provisioned dashboard came from.
ALTER TABLE provisioned ADD COLUMN source TEXT NOT NULL DEFAULT '';
