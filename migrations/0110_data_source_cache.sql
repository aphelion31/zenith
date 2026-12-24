CREATE TABLE data_source_cache (
    data_source_id BIGINT PRIMARY KEY REFERENCES data_source (id) ON DELETE CASCADE,
    enabled BOOLEAN NOT NULL DEFAULT false,
    use_default_ttl BOOLEAN NOT NULL DEFAULT true,
    ttl_queries_ms BIGINT NOT NULL DEFAULT 300000 CHECK (ttl_queries_ms > 0),
    ttl_resources_ms BIGINT NOT NULL DEFAULT 300000 CHECK (ttl_resources_ms > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
