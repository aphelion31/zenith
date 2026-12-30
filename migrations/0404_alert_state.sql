-- What the last evaluation of each rule found, one row per label set.
ALTER TABLE alert_rule ADD COLUMN evaluated_at TIMESTAMPTZ;

CREATE TABLE alert_instance (
    org_id BIGINT NOT NULL,
    rule_uid TEXT NOT NULL,
    -- Hash of the labels, which can be too long for an index.
    key TEXT NOT NULL,
    labels JSONB NOT NULL,
    state JSONB NOT NULL,
    value DOUBLE PRECISION,
    reason TEXT NOT NULL,
    missed INTEGER NOT NULL,
    PRIMARY KEY (org_id, rule_uid, key),
    FOREIGN KEY (org_id, rule_uid) REFERENCES alert_rule (org_id, uid) ON DELETE CASCADE
);

-- Every change of state, kept for 30 days, also after the rule is gone.
CREATE TABLE alert_history (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    rule_uid TEXT NOT NULL,
    at TIMESTAMPTZ NOT NULL,
    labels JSONB NOT NULL,
    previous TEXT NOT NULL,
    current TEXT NOT NULL,
    value DOUBLE PRECISION,
    reason TEXT NOT NULL
);
CREATE INDEX alert_history_rule ON alert_history (org_id, rule_uid, at);
CREATE INDEX alert_history_at ON alert_history (at);
