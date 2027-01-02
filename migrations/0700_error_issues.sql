-- Errors of browser apps, read from a Loki data source and grouped into issues.
CREATE TABLE issue_source (
    org_id BIGINT PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    datasource_uid TEXT NOT NULL,
    selector TEXT NOT NULL,
    -- Everything older than this was read. Each read starts a little before it again.
    read_until TIMESTAMPTZ,
    last_error TEXT
);

CREATE TABLE issue (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    app TEXT NOT NULL,
    fingerprint BYTEA NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved', 'ignored')),
    regression BOOLEAN NOT NULL DEFAULT false,
    assignee_id BIGINT REFERENCES account (id) ON DELETE SET NULL,
    first_seen TIMESTAMPTZ NOT NULL,
    last_seen TIMESTAMPTZ NOT NULL,
    count BIGINT NOT NULL DEFAULT 0,
    resolved_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (org_id, app, fingerprint)
);
CREATE INDEX issue_recent ON issue (org_id, last_seen DESC);

-- The digest of the line is what makes a second read of it count nothing.
CREATE TABLE issue_occurrence (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    digest BYTEA NOT NULL,
    issue_id BIGINT NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    seen_at TIMESTAMPTZ NOT NULL,
    -- By the clock of the browser, which is the one a replay is recorded with.
    happened_at TIMESTAMPTZ NOT NULL,
    session_id TEXT NOT NULL,
    page_url TEXT NOT NULL,
    browser TEXT NOT NULL,
    environment TEXT NOT NULL,
    release TEXT NOT NULL,
    stacktrace TEXT NOT NULL,
    PRIMARY KEY (org_id, digest)
);
CREATE INDEX issue_occurrence_recent ON issue_occurrence (issue_id, seen_at DESC);
CREATE INDEX issue_occurrence_age ON issue_occurrence (seen_at);
