-- Logos uploaded for report branding, one per place and org.
CREATE TABLE report_image (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    data BYTEA NOT NULL,
    PRIMARY KEY (org_id, name)
);
