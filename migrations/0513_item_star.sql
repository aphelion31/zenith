-- Folders and data sources a person starred. Dashboards have the star table.
CREATE TABLE item_star (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('folder', 'datasource')),
    uid TEXT NOT NULL,
    PRIMARY KEY (org_id, account_id, kind, uid)
);
