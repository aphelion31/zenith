-- Permissions on one contact point. A contact point is its name, which its integrations share, so
-- the list hangs on a row of its own.
CREATE TABLE receiver_resource (
    id     BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name   TEXT NOT NULL,
    UNIQUE (org_id, name)
);

ALTER TABLE resource_acl DROP CONSTRAINT resource_acl_kind_check;
ALTER TABLE resource_acl ADD CONSTRAINT resource_acl_kind_check
    CHECK (kind IN ('datasources', 'serviceaccounts', 'receivers'));

-- A name no integration carries any more keeps no permissions, so that a new contact point of that
-- name does not inherit them. Checked at commit, as saving replaces all integrations.
CREATE FUNCTION forget_receiver() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM contact_point WHERE org_id = OLD.org_id AND name = OLD.name) THEN
        DELETE FROM resource_acl WHERE org_id = OLD.org_id AND kind = 'receivers' AND resource_id IN
            (SELECT id FROM receiver_resource WHERE org_id = OLD.org_id AND name = OLD.name);
        DELETE FROM receiver_resource WHERE org_id = OLD.org_id AND name = OLD.name;
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER receiver_forgotten AFTER DELETE OR UPDATE OF name ON contact_point
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION forget_receiver();
