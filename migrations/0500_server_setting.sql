-- Server settings read from the environment at start, so requests can honour them.
CREATE TABLE server_setting (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
