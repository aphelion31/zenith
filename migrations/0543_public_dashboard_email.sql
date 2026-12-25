-- A public link for named addresses only. Each gets single use links by mail, which open a
-- session. Keys are stored as hashes and go when the address or the link is removed.
ALTER TABLE public_dashboard ADD COLUMN share TEXT NOT NULL DEFAULT 'public' CHECK (share IN ('public', 'email'));

CREATE TABLE public_dashboard_email (
    org_id BIGINT NOT NULL,
    link_uid TEXT NOT NULL,
    email TEXT NOT NULL,
    PRIMARY KEY (org_id, link_uid, email),
    FOREIGN KEY (org_id, link_uid) REFERENCES public_dashboard (org_id, uid) ON DELETE CASCADE
);

CREATE TABLE public_dashboard_key (
    hash BYTEA PRIMARY KEY,
    org_id BIGINT NOT NULL,
    link_uid TEXT NOT NULL,
    email TEXT NOT NULL,
    session BOOLEAN NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    used_at TIMESTAMPTZ,
    FOREIGN KEY (org_id, link_uid, email) REFERENCES public_dashboard_email (org_id, link_uid, email)
        ON DELETE CASCADE
);
CREATE INDEX public_dashboard_key_email ON public_dashboard_key (org_id, link_uid, email);
