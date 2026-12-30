-- Connections that are authorized at the Git host with OAuth instead of given a token.
ALTER TABLE git_connection ADD COLUMN client_id TEXT NOT NULL DEFAULT '';
ALTER TABLE git_connection ADD COLUMN authorize_url TEXT NOT NULL DEFAULT '';
ALTER TABLE git_connection ADD COLUMN token_url TEXT NOT NULL DEFAULT '';
ALTER TABLE git_connection ADD COLUMN scope TEXT NOT NULL DEFAULT '';
