ALTER TABLE notebook ADD COLUMN folder_id BIGINT REFERENCES folder (id) ON DELETE CASCADE;

-- Comments stay with a cell by its id, wherever the cell moves.
CREATE TABLE notebook_comment (
    id BIGSERIAL PRIMARY KEY,
    notebook_id BIGINT NOT NULL REFERENCES notebook (id) ON DELETE CASCADE,
    cell TEXT NOT NULL,
    account_id BIGINT NOT NULL REFERENCES account (id) ON DELETE CASCADE,
    text TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
