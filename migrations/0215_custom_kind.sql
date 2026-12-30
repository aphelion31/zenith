-- Kinds of objects an org declares for itself.
CREATE TABLE custom_api (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    title TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (org_id, name)
);

CREATE TABLE custom_kind (
    org_id BIGINT NOT NULL,
    api TEXT NOT NULL,
    resource TEXT NOT NULL,
    kind TEXT NOT NULL,
    schema JSONB NOT NULL,
    PRIMARY KEY (org_id, api, resource),
    FOREIGN KEY (org_id, api) REFERENCES custom_api (org_id, name) ON DELETE CASCADE
);

CREATE TABLE custom_object (
    org_id BIGINT NOT NULL,
    api TEXT NOT NULL,
    resource TEXT NOT NULL,
    name TEXT NOT NULL,
    spec JSONB NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, api, resource, name),
    FOREIGN KEY (org_id, api, resource) REFERENCES custom_kind (org_id, api, resource) ON DELETE CASCADE
);
