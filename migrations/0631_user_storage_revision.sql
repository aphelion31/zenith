-- Every write receives a distinct version, even after deletion and recreation.
CREATE SEQUENCE user_storage_revision_seq;
ALTER TABLE user_storage ADD COLUMN revision BIGINT NOT NULL DEFAULT nextval('user_storage_revision_seq');
CREATE FUNCTION user_storage_set_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.revision := nextval('user_storage_revision_seq');
    RETURN NEW;
END
$$;
CREATE TRIGGER user_storage_revision_before_update BEFORE UPDATE ON user_storage
    FOR EACH ROW EXECUTE FUNCTION user_storage_set_revision();
