-- The version 2 document a dashboard was saved as. NULL once it is written as classic JSON.
ALTER TABLE dashboard ADD COLUMN v2 jsonb;
ALTER TABLE dashboard_version ADD COLUMN v2 jsonb;
