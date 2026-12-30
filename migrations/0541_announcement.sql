-- One banner per org, written by its admins and shown above every page.
CREATE TABLE announcement (
    org_id BIGINT PRIMARY KEY REFERENCES org (id) ON DELETE CASCADE,
    message TEXT NOT NULL,
    dismissible BOOLEAN NOT NULL,
    -- Grows with each change, so that a changed banner shows again.
    revision BIGINT NOT NULL DEFAULT 1
);

CREATE TABLE announcement_dismissal (
    org_id BIGINT NOT NULL REFERENCES org (id) ON DELETE CASCADE,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    revision BIGINT NOT NULL,
    PRIMARY KEY (org_id, account_id)
);
