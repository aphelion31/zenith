-- Rules of a data source that are imported again and again, one source per org.
CREATE TABLE ruler_sync (
    org_id         bigint PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    datasource_uid text NOT NULL,
    folder_uid     text NOT NULL,
    account_id     bigint NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    synced_at      timestamptz,
    error          text NOT NULL DEFAULT ''
);
