-- Alert rules of an org. The full rule is kept as JSON, the columns are what queries filter on.
CREATE TABLE alert_rule (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL DEFAULT gen_random_uuid()::text,
    folder_uid TEXT NOT NULL,
    rule_group TEXT NOT NULL,
    title TEXT NOT NULL,
    is_paused BOOLEAN NOT NULL,
    -- Shared by the whole group: rules of one group run together, in this order.
    interval_seconds INTEGER NOT NULL CHECK (interval_seconds > 0),
    position INTEGER NOT NULL,
    spec JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, uid),
    -- Checked at commit, so two rules can swap titles.
    UNIQUE (org_id, folder_uid, title) DEFERRABLE INITIALLY DEFERRED,
    -- No cascade: a folder cannot disappear while it still holds a rule.
    FOREIGN KEY (org_id, folder_uid) REFERENCES folder (org_id, uid)
);
