# 2. Provider tests replay scrubbed recordings

**Decision.** `harness-testkit` stores provider traffic as JSON under `crates/<crate>/tests/recordings/`. Saving removes credentials; loading refuses a file that still has one; a test loads every committed recording.

**Matching.** Replay is strictly in order and compares method, URL and body, not headers, since those change with client versions. An unexpected request is an error and never reaches the network.

**One scrubber.** It lives in `harness-types::secrets`, because traces must use the same one (FR-5.7) and `harness-types` is the only crate both can reach.

**Limits.** The scrubber knows common credential formats, not all of them, so new recordings still need review before commit.
