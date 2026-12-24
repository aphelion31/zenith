-- Links from the results of one data source to a query or an external address.
CREATE TABLE correlation (
    org_id BIGINT NOT NULL,
    uid TEXT NOT NULL,
    source_uid TEXT NOT NULL,
    target_uid TEXT,
    label TEXT NOT NULL,
    description TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('query', 'external')),
    provisioned BOOLEAN NOT NULL,
    config JSONB NOT NULL,
    PRIMARY KEY (org_id, uid),
    FOREIGN KEY (org_id, source_uid) REFERENCES data_source (org_id, uid) ON DELETE CASCADE,
    FOREIGN KEY (org_id, target_uid) REFERENCES data_source (org_id, uid) ON DELETE CASCADE
);
