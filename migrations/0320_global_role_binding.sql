-- A global role held by a person in every org, unlike account_role which holds in one.
CREATE TABLE global_role_binding (
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    role_id BIGINT NOT NULL REFERENCES role (id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, role_id)
);
