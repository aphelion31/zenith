-- When a short link was last followed, so that never followed ones can expire.
ALTER TABLE short_url ADD COLUMN seen_at TIMESTAMPTZ;
