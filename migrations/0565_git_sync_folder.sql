-- The folders made for the directories of a repository.
CREATE TABLE git_sync_folder (
    sync_id BIGINT NOT NULL REFERENCES git_sync (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (sync_id, uid)
);
