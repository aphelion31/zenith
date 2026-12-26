-- Earlier notification attempts did not retain the grouping labels.
ALTER TABLE notification_history ADD COLUMN group_labels JSONB;
ALTER TABLE notification_history ADD COLUMN group_key TEXT;
ALTER TABLE notification_history ADD COLUMN duration_ns BIGINT;
ALTER TABLE notification_history ADD COLUMN retry BOOLEAN;
ALTER TABLE notification_history ADD COLUMN integration_index BIGINT;
ALTER TABLE notification_history ADD COLUMN integration_kind TEXT;
