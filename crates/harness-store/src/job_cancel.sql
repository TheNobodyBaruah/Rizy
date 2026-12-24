-- Set by whoever wants the job to stop. Its holder stops it and writes the result.
ALTER TABLE job ADD COLUMN cancelled INTEGER NOT NULL DEFAULT 0;
