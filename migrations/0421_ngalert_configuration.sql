-- Where the alerts of an org are handed: its own policies, external Alertmanagers, or both.
CREATE TABLE ngalert_configuration (
    org_id BIGINT PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    send_alerts_to TEXT NOT NULL CHECK (send_alerts_to IN ('internal', 'external', 'all'))
);
