-- One row per attempt to notify a contact point, kept for 30 days.
CREATE TABLE notification_history (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    at TIMESTAMPTZ NOT NULL,
    receiver TEXT NOT NULL,
    integration TEXT NOT NULL,
    status TEXT NOT NULL,
    alerts JSONB NOT NULL,
    -- Empty when it arrived.
    error TEXT NOT NULL
);
CREATE INDEX notification_history_org ON notification_history (org_id, at);
CREATE INDEX notification_history_at ON notification_history (at);
