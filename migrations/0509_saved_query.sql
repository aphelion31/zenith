-- Queries people gave a name to use again. A shared one is for the whole org and outlives its author.
CREATE TABLE saved_query (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT REFERENCES account (id) ON DELETE SET NULL,
    uid TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    datasource_uid TEXT NOT NULL,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    query TEXT NOT NULL,
    view TEXT NOT NULL,
    shared BOOLEAN NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX saved_query_org ON saved_query (org_id, lower(title));
