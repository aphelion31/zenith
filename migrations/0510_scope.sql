-- Named label filters. A dashboard or a query seen within a scope gets them in every selector.
CREATE TABLE scope (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    title TEXT NOT NULL,
    -- The heading it is listed under, may be empty.
    section TEXT NOT NULL,
    -- As typed: env=prod, job=~"api.*"
    filters TEXT[] NOT NULL,
    -- The uids of the dashboards that belong to it.
    dashboards TEXT[] NOT NULL,
    -- Other places to go from it, as typed: Runbook | https://example.com
    links TEXT[] NOT NULL DEFAULT '{}',
    -- Whether it applies where nobody chose a scope.
    is_default BOOLEAN NOT NULL DEFAULT false,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, uid)
);
