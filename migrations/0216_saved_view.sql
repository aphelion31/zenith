-- Named sets of variables, filters and time range of a dashboard, kept as the address query.
CREATE TABLE saved_view (
    id BIGSERIAL PRIMARY KEY,
    dashboard_id BIGINT NOT NULL REFERENCES dashboard (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    query TEXT NOT NULL,
    shared BOOLEAN NOT NULL DEFAULT false,
    UNIQUE (dashboard_id, account_id, name)
);
