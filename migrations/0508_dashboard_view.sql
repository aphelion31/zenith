-- When each person last opened a dashboard, for their recently viewed list.
CREATE TABLE dashboard_view (
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    dashboard_id BIGINT NOT NULL REFERENCES dashboard (id) ON DELETE CASCADE,
    viewed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, dashboard_id)
);
