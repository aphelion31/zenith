-- What each query of the rule said about the alert, which its labels and annotations can mention.
ALTER TABLE alert_instance ADD COLUMN queries JSONB NOT NULL DEFAULT '{}';
