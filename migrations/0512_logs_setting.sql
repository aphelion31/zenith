-- How the logs pages look. account_id 0 holds the defaults of the org.
CREATE TABLE logs_setting (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL,
    data JSONB NOT NULL,
    PRIMARY KEY (org_id, account_id)
);
