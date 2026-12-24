-- Set while a server evaluates the rule, so it never runs twice at once. It expires, in case
-- that server dies.
ALTER TABLE alert_rule ADD COLUMN running_until TIMESTAMPTZ;
