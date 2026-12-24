-- `git` reads an archive address, `github` speaks the GitHub API, `local` a folder of the server.
ALTER TABLE git_sync ADD COLUMN kind TEXT NOT NULL DEFAULT 'git';
ALTER TABLE git_sync ADD COLUMN branch TEXT NOT NULL DEFAULT '';
