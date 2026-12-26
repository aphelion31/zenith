-- The plugins inside a plugin: their folder and `plugin.json`.
ALTER TABLE plugin ADD COLUMN children JSONB NOT NULL DEFAULT '[]';

-- What each org chose for a plugin. Kept when the plugin is removed, for when it comes back.
CREATE TABLE plugin_setting (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    plugin_id TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    pinned BOOLEAN NOT NULL,
    json_data JSONB NOT NULL,
    secrets BYTEA NOT NULL,
    PRIMARY KEY (org_id, plugin_id)
);
