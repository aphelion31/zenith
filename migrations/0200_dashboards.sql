-- Folders, dashboards and everything organised around them. Every row belongs to one org.
CREATE TABLE folder (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    parent_id BIGINT REFERENCES folder (id),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    created_by BIGINT NOT NULL REFERENCES account (id),
    updated_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, uid)
);

-- No cascade from folder: a folder cannot disappear while it still holds a dashboard.
CREATE TABLE dashboard (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    folder_id BIGINT REFERENCES folder (id),
    title TEXT NOT NULL,
    slug TEXT NOT NULL,
    tags TEXT[] NOT NULL,
    data JSONB NOT NULL,
    version INTEGER NOT NULL,
    created_by BIGINT NOT NULL REFERENCES account (id),
    updated_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, uid)
);

CREATE TABLE dashboard_version (
    dashboard_id BIGINT NOT NULL REFERENCES dashboard (id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    parent_version INTEGER NOT NULL,
    restored_from INTEGER,
    message TEXT NOT NULL,
    data JSONB NOT NULL,
    created_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (dashboard_id, version)
);

CREATE TABLE star (
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    dashboard_id BIGINT NOT NULL REFERENCES dashboard (id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, dashboard_id)
);

-- account_id 0 holds the preferences of the org itself.
CREATE TABLE preference (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL,
    data JSONB NOT NULL,
    PRIMARY KEY (org_id, account_id)
);

CREATE TABLE library_element (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    folder_id BIGINT REFERENCES folder (id),
    name TEXT NOT NULL,
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    model JSONB NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    created_by BIGINT NOT NULL REFERENCES account (id),
    updated_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, uid)
);

CREATE UNIQUE INDEX library_element_name ON library_element (org_id, coalesce(folder_id, 0), kind, name);

CREATE FUNCTION uses_library_element(data JSONB, element_uid TEXT) RETURNS BOOLEAN
    LANGUAGE sql IMMUTABLE
    RETURN jsonb_path_exists(data, '$.**.libraryPanel.uid ? (@ == $uid)', jsonb_build_object('uid', element_uid));

CREATE TABLE playlist (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL DEFAULT replace(gen_random_uuid()::text, '-', ''),
    name TEXT NOT NULL,
    play_interval TEXT NOT NULL,
    items JSONB NOT NULL,
    UNIQUE (org_id, uid)
);

CREATE TABLE snapshot (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    key TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    delete_key TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    name TEXT NOT NULL,
    data JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ
);

CREATE TABLE short_url (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL DEFAULT replace(gen_random_uuid()::text, '-', ''),
    path TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, uid)
);

CREATE TABLE annotation (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    dashboard_id BIGINT REFERENCES dashboard (id) ON DELETE CASCADE,
    panel_id BIGINT,
    time BIGINT NOT NULL,
    time_end BIGINT NOT NULL,
    text TEXT NOT NULL,
    tags TEXT[] NOT NULL,
    data JSONB,
    created_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX annotation_time ON annotation (org_id, time);

CREATE TABLE public_dashboard (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL DEFAULT replace(gen_random_uuid()::text, '-', ''),
    dashboard_id BIGINT NOT NULL UNIQUE REFERENCES dashboard (id) ON DELETE CASCADE,
    access_token TEXT NOT NULL UNIQUE DEFAULT replace(gen_random_uuid()::text, '-', ''),
    is_enabled BOOLEAN NOT NULL,
    annotations_enabled BOOLEAN NOT NULL,
    time_selection_enabled BOOLEAN NOT NULL,
    created_by BIGINT NOT NULL REFERENCES account (id),
    updated_by BIGINT NOT NULL REFERENCES account (id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, uid)
);
