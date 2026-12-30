-- Every write receives a distinct version, even after deletion and recreation.
CREATE SEQUENCE user_storage_revision_seq;
ALTER TABLE user_storage ADD COLUMN revision BIGINT NOT NULL DEFAULT nextval('user_storage_revision_seq');
