-- Notebooks: pages of markdown and query cells.
CREATE TABLE notebook (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL DEFAULT replace(gen_random_uuid()::text, '-', ''),
    title TEXT NOT NULL,
    cells JSONB NOT NULL DEFAULT '[]',
    version INT NOT NULL DEFAULT 1,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, uid)
);
