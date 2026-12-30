-- How the last evaluation of a rule went, also for recording rules, which have no alerts.
ALTER TABLE alert_rule
    ADD COLUMN error TEXT NOT NULL DEFAULT '',
    ADD COLUMN took_seconds DOUBLE PRECISION NOT NULL DEFAULT 0;
