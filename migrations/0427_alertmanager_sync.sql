-- The Alertmanager whose configuration an org keeps imported, and what the last import made.
CREATE TABLE alertmanager_sync (
    org_id         bigint PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    datasource_uid text NOT NULL,
    account_id     bigint NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    config         text NOT NULL DEFAULT '',
    -- The data source the last import came from, it names the policy made then.
    imported       text NOT NULL DEFAULT '',
    points         text[] NOT NULL DEFAULT '{}',
    timings        text[] NOT NULL DEFAULT '{}',
    synced_at      timestamptz,
    error          text NOT NULL DEFAULT ''
);
