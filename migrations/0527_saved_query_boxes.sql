-- The boxes of a saved query besides its main one, by field path.
ALTER TABLE saved_query ADD COLUMN more JSONB NOT NULL DEFAULT '{}';
