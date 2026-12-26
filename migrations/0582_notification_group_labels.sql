-- Earlier notification attempts did not retain the grouping labels.
ALTER TABLE notification_history ADD COLUMN group_labels JSONB;
