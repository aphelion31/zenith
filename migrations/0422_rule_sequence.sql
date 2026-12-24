-- Rule groups whose rules run one after another, recording rules first.
CREATE TABLE rule_sequence (
    org_id     bigint NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    folder_uid text NOT NULL,
    rule_group text NOT NULL,
    PRIMARY KEY (org_id, folder_uid, rule_group)
);
