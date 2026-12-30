-- Labels and annotations every alert rule of an org must have.
CREATE TABLE rule_requirements (
    org_id      bigint PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    labels      text[] NOT NULL,
    annotations text[] NOT NULL
);
