-- Small texts a program keeps for a person, as an object of strings for each service.
CREATE TABLE user_storage (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    service TEXT NOT NULL,
    data JSONB NOT NULL,
    PRIMARY KEY (org_id, account_id, service)
);
