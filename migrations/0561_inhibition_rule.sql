-- While an alert matching the source fires, alerts matching the target are not sent.
CREATE TABLE inhibition_rule (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    spec JSONB NOT NULL,
    PRIMARY KEY (org_id, name)
);
