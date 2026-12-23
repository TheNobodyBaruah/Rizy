# Decisions so far

Written on 2026-12-23, after phase 3. This is the overview: the reasons behind each design decision are in
`docs/adr/`, the specification is `Rizy — product requirements document.md`, and what changed is in
`CHANGELOG.md`.

## Where things stand

| Phase | Requirements | State |
| --- | --- | --- |
| 0 Foundations | | merged, pull request 1 |
| 1 Model layer | FR-2, FR-3 | merged, pull request 2 |
| 2 Agent core | FR-1 | merged, pull request 3 |
| 3 Sessions and provenance | FR-4 | merged, pull request 4 |
| 3 Recording and replay | FR-5 | commit `390fb70` on `phase-3-recording-and-replay`, not yet merged when this was written |
| 4 Safety | FR-6 | next |

Only `rizy route explain` and `rizy route validate` can be run. Everything else is a library until
the interfaces come in phase 7.

## How we work

- The phases of the delivery plan are built in order, each on its own branch.
- A failing test comes first, then the code. Every "Tests first" item in the PRD gets a named test.
- When a feature is finished, faults are planted in the code one at a time to see that a test
  catches each. Every file is restored afterwards.
- Claude asks before committing. The user pushes, opens pull requests and merges.
- Claude never reads or asks for API keys. They are in `.env` in the project folder, which git
  ignores.
- Explanations to the user are in plain language, step by step.
- Slow commands are split up or shortened, but no test or check is left out.
- DrugBank data never goes into tests, fixtures, documents or commits.

## Choices the user made

- The layering in the PRD is used as it is.
- GitHub is reached over SSH.
- The key is read from a `.env` file, not typed into the terminal.
- Real recordings come from NVIDIA NIM. Kimi timed out, so the model is Inkling.
- The Anthropic adapter stays marked as untested against the real service.

## Design decisions

| Topic | In short | Details |
| --- | --- | --- |
| Layers | Crates may only depend downward, and the build fails with an explanation otherwise. | [0001](adr/0001-layering.md) |
| Test recordings | Provider traffic is replayed in order, without network. One scrubber removes credentials everywhere. | [0002](adr/0002-recordings.md) |
| Providers | All models speak through one interface. An answer that breaks off is a result, not an error, and none of its tool calls run. | [0003](adr/0003-provider-contract.md) |
| Choosing a model | One decision, with its reasons, is both acted on and shown. `local_only` always holds. | [0004](adr/0004-model-routing.md) |
| Agent | History is always valid. Budgets are set aside before a request. Tools are defined in `harness-ext`. | [0005](adr/0005-agent-core.md) |
| Sessions and storage | Records are written before anything happens, and only ever added. No tool is run again automatically. | [0006](adr/0006-sessions-and-storage.md) |
| Recording | Off by default. A project can only lower the level. A prompt that cannot be recorded is not sent. | [0007](adr/0007-traces.md) |

Published trace formats in `docs/schemas/` and their fixtures never change. A change needs a new
version with its own files. CI checks this on pull requests.

## Practical lessons

- `cargo` needs `CARGO_TARGET_DIR=~/.cache/rizy-target` outside of Claude Code. Builds on `/mnt/c`
  are slow.
- Third-party debug information is off and builds use 6 jobs. Before that, a full test run was
  killed, probably because memory ran out.
- Claude's commands should not `cd` into `crates/`: the sandbox leaves an empty `crates/.claude`
  there. Files are staged by name, because the sandbox shows placeholder files.
- `bwrap` and `unshare` fail in Claude's Bash tool. Tests that need them can only be run by the
  hooks or by the user.
- WSL ignores owner-only file permissions on `/mnt/c`, so sessions, traces and the database belong
  under `~/.rizy`.

## Still open

- **Vision recording for Inkling.** The service was unavailable. To try again, run
  `CARGO_TARGET_DIR=~/.cache/rizy-target cargo run -p harness-ai --example record -- nvidia/thinkingmachines/inkling-2-mini`,
  then remove the entry from `UNRECORDED` in `crates/harness-ai/tests/recorded.rs`.
- **Anthropic adapter.** Not tested against the real service.
- **Budgets.** Totals are not kept when the program ends.
- **Queued messages.** Not stored until they are delivered.
- **Audit log.** Lowering a session's data class is noted in the session file only.
- **Recording.** Nothing fills in the sandbox tier, approvals or oracle verdicts yet. Phase 4 adds
  the sandbox tier.
- **Local model servers.** They are found, but not registered while running (FR-2.4).
- **Reference databases and InChIKeys.** They come with FR-10.
