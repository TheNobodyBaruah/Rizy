-- Finds trace steps without reading the trace files, from which it can always be rebuilt.
CREATE TABLE trace_file (
    name TEXT PRIMARY KEY,
    bytes INTEGER NOT NULL
) STRICT;
CREATE TABLE trace_step (
    step TEXT PRIMARY KEY,
    file TEXT NOT NULL REFERENCES trace_file (name) ON DELETE CASCADE,
    offset INTEGER NOT NULL,
    session TEXT NOT NULL,
    campaign TEXT,
    model TEXT,
    stage TEXT,
    -- 0 public, 1 internal, 2 proprietary or unknown.
    data_class INTEGER NOT NULL,
    at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX trace_step_session ON trace_step (session, step);
CREATE INDEX trace_step_file ON trace_step (file);
CREATE TABLE trace_verdict (
    step TEXT NOT NULL,
    file TEXT NOT NULL REFERENCES trace_file (name) ON DELETE CASCADE,
    offset INTEGER NOT NULL,
    position INTEGER NOT NULL,
    oracle TEXT,
    passed INTEGER,
    PRIMARY KEY (file, offset, position)
) STRICT;
CREATE INDEX trace_verdict_step ON trace_verdict (step);
