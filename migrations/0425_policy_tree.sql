-- Policy trees besides the default one, a rule names the tree its alerts go through.
CREATE TABLE policy_tree (
    org_id     bigint NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name       text NOT NULL,
    tree       jsonb NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, name)
);
