-- Which server holds the claim of a rule: the id of the advisory lock it keeps while it lives.
ALTER TABLE alert_rule ADD COLUMN running_by INTEGER;
