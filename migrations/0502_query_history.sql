-- Queries a person ran, kept so they can find them again. Private to that person in that org.
CREATE TABLE query_history (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    uid TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    datasource_uid TEXT NOT NULL,
    queries JSONB NOT NULL,
    comment TEXT NOT NULL DEFAULT '',
    starred BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX query_history_owner ON query_history (org_id, account_id, created_at);
