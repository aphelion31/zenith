-- What upstream's connection pages keep beside the token. A GitHub App is `githubApp`, its ids
-- are in the spec and its private key is sealed like a token.
ALTER TABLE git_connection ADD COLUMN spec JSONB;
ALTER TABLE git_connection ADD COLUMN created_at TIMESTAMPTZ NOT NULL DEFAULT now();
ALTER TABLE git_connection ADD COLUMN generation BIGINT NOT NULL DEFAULT 1;
