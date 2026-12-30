-- AWS Secrets Manager as a second kind of keeper. `url` is then another endpoint, empty for AWS's.
ALTER TABLE secret_keeper ADD COLUMN kind TEXT NOT NULL DEFAULT 'vault';
ALTER TABLE secret_keeper ADD COLUMN region TEXT NOT NULL DEFAULT '';
ALTER TABLE secret_keeper ADD COLUMN role_arn TEXT NOT NULL DEFAULT '';
ALTER TABLE secret_keeper ADD COLUMN external_id TEXT NOT NULL DEFAULT '';
ALTER TABLE secret_keeper ADD COLUMN kms_key_id TEXT NOT NULL DEFAULT '';
