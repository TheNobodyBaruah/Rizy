CREATE TABLE audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms INTEGER NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    detail TEXT NOT NULL
) STRICT;
CREATE TRIGGER audit_keeps BEFORE DELETE ON audit
BEGIN SELECT RAISE(ABORT, 'the audit log can only grow'); END;
CREATE TRIGGER audit_stays BEFORE UPDATE ON audit
BEGIN SELECT RAISE(ABORT, 'the audit log can only grow'); END;

-- attempt counts the claims, and tells a holder whether it still is the latest.
CREATE TABLE job (
    row INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    input TEXT NOT NULL,
    checkpoint TEXT,
    result TEXT,
    attempt INTEGER NOT NULL DEFAULT 0,
    held_until_ms INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX job_open ON job (kind, row) WHERE result IS NULL;

CREATE TABLE candidate (
    row INTEGER PRIMARY KEY,
    campaign TEXT NOT NULL,
    structure TEXT NOT NULL,
    accepted INTEGER,
    reason TEXT,
    decided_ms INTEGER,
    attempt INTEGER NOT NULL,
    held_until_ms INTEGER NOT NULL,
    UNIQUE (campaign, structure)
) STRICT;
