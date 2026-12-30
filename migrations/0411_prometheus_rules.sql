-- The Prometheus form of an imported rule, so it can be listed as it was written.
ALTER TABLE alert_rule ADD COLUMN prometheus JSONB;
