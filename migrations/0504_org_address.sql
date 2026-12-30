-- Postal address of an org, shown and edited through the org API.
ALTER TABLE org ADD COLUMN address JSONB NOT NULL DEFAULT '{}';
