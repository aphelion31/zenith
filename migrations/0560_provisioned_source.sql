-- What deleting and locking need to know about a provisioned object: the dashboard provider it
-- came from, whether a data source is removed once no file lists it, and whether pages may change it.
-- `source` (0570) already names the file. Numbers only order the files, this one runs before 0570.
ALTER TABLE provisioned
    ADD COLUMN provider TEXT NOT NULL DEFAULT '',
    ADD COLUMN prune BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN locked BOOLEAN NOT NULL DEFAULT false;
