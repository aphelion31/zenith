-- Label rules per team: {"<team id>": ["{label=\"value\"}", ...]}. It lives on the data source row,
-- so every query that loads a source also loads its rules and none can be forgotten.
ALTER TABLE data_source ADD COLUMN label_rules JSONB NOT NULL DEFAULT '{}';
