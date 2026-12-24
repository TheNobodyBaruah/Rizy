-- What the user has to decide before a job goes on. While a question is open, the job is not handed
-- out, unless it was cancelled or the time in until_ms has come.
CREATE TABLE question (
    row INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    job INTEGER NOT NULL REFERENCES job (row),
    request TEXT NOT NULL,
    until_ms INTEGER NOT NULL,
    -- 1 for yes and 0 for no. Empty until someone has decided.
    granted INTEGER,
    answered_ms INTEGER
) STRICT;
CREATE INDEX question_job ON question (job);
