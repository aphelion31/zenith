CREATE TABLE report (
    id BIGSERIAL PRIMARY KEY,
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    user_id BIGINT NOT NULL,
    spec JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX report_org ON report (org_id);

CREATE TABLE report_setting (
    org_id BIGINT PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    settings JSONB NOT NULL
);
