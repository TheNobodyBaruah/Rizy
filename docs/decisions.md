# Decisions so far

Written on 2026-12-24, last changed in phase 5. This is the overview: the reasons behind each design decision are in
`docs/adr/`, the specification is `Rizy — product requirements document.md`, and what changed is in
`CHANGELOG.md`.

## Where things stand

| Phase | Requirements | State |
| --- | --- | --- |
| 0 Foundations | | merged, pull request 1 |
| 1 Model layer | FR-2, FR-3 | merged, pull request 2 |
| 2 Agent core | FR-1 | merged, pull request 3 |
| 3 Sessions and provenance | FR-4 | merged, pull request 4 |
| 3 Recording and replay | FR-5 | merged, pull requests 5 and 6 |
| 4 Safety, part 1: the process sandbox | FR-6.1, 6.3, 6.5 | merged, pull request 7 |
| 4 Safety, part 2: safe paths and project trust | FR-6.2, 6.7 | merged, pull request 8 |
| 4 Safety, part 3: the network gate | FR-6.6 | merged, pull request 9 |
| 4 Safety, part 4: virtual machines | FR-6.4, without graphics cards | merged, pull request 10 |
| 5 Compute fabric, part 1: jobs on this computer | FR-7.1, 7.2 | merged, pull request 11 |
| 5 Compute fabric, part 2: chunks and checkpoints, the parity suite | FR-7.3, start of 7.6 | merged, pull request 12 |
| 5 Compute fabric, part 3: asking before spending | FR-7.5 | merged, pull request 13 |
| 5 Compute fabric, part 4: Google Colab, without graphics cards | FR-7.4 | on `phase-5-colab` |
| 5 Compute fabric, part 5: one paid service or a cluster | rest of FR-7.4 and 7.6 | planned, the user chooses which |
| Sandbox for graphics cards | the rest of FR-6.4 | open; programs that need one are refused |

Only `rizy route explain`, `rizy route validate` and `rizy trust` can be run. Everything else is a library until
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
- The PRD's design may be changed for something better, but not what the project is for. Every change
  is explained in [prd-changes.md](prd-changes.md).
- Phase 4 is split into four pull requests.
- The network gate opens HTTPS with a temporary certificate that only the sandbox trusts.
- Sandboxed programs see no real credentials unless the user turns single ones on. Off is the default.
- There is no real GPU sandbox until there is a machine to test it on. GPU jobs are refused.
- Phase 5 is split into five pull requests. Asking before spending comes before anything that can cost money.
- Jobs that cost anything at all, or that can take more than an hour, need the user's yes. Both limits can be changed.
- Jobs with proprietary or unclassified data do not leave this computer, except to Google Colab. The user allowed that
  for now; the switch is `Colab::takes_private`.
- Programs that a model submits do not run on Google Colab until the user allows it (`Colab::takes_untrusted`).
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
| Sandboxes | Without a working sandbox no tool runs. The core decides that, not the tool. | [0008](adr/0008-sandboxes.md) |
| Jobs | Written down before they start, and owned by one process at a time. Where they run is a setting, not part of the job. | [0009](adr/0009-jobs.md) |
| Approval | Checked before every start of a job. A yes covers an amount. Only interfaces can give it, never an agent, and silence is never a yes. | [0009](adr/0009-jobs.md) |
| Google Colab | For exploration and teaching. The program gets no network and no rights, or it does not run. A computer that is not ours is never stopped. | [0010](adr/0010-colab.md) |
| Data classes | A result is as sensitive as the most sensitive thing it was made from. What nobody has classified leaves this computer only for Colab. | [0010](adr/0010-colab.md), [30](prd-changes.md) |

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
- The hooks and CI cannot use cgroups, but this computer does by default. After every change to the
  sandbox, the user runs both of these in a terminal, with `CARGO_TARGET_DIR=~/.cache/rizy-target`:
  `RIZY_TEST_CGROUPS=1 cargo test -p harness-sandbox --test process` and
  `cargo test -p harness-sandbox -- --ignored`. Systemd once changed the arguments of programs, and
  only these tests showed it.
- A sandbox does not accept folders under `/mnt/c`. Projects that Rizy works on belong on the Linux
  disk.

## Still open

- **Vision recording for Inkling.** The service was unavailable. To try again, run
  `CARGO_TARGET_DIR=~/.cache/rizy-target cargo run -p harness-ai --example record -- nvidia/thinkingmachines/inkling-2-mini`,
  then remove the entry from `UNRECORDED` in `crates/harness-ai/tests/recorded.rs`.
- **Anthropic adapter.** Not tested against the real service.
- **Budgets.** Totals are not kept when the program ends.
- **Queued messages.** Not stored until they are delivered.
- **Audit log.** Lowering a session's data class is noted in the session file only.
- **Recording.** Nothing fills in oracle verdicts yet.
- **Approvals.** No command shows the questions or answers them before phase 7, so jobs above the limits only wait.
  The limits cannot be set in a file yet. When they can, a project must not be able to raise them. They hold for each
  job, not for all together, and what jobs cost does not count towards the budgets.
- **Audit log.** It is signed, but no command checks the signatures yet (`Database::verify_audit`).
- **Sandbox tests with cgroups.** Not run since part 4 of phase 4, and never for virtual machines, because the
  user's service `user@1000` did not start.
- **Jobs.** No command submits or runs them yet. Nothing deletes old job logs or old results. The number of
  processors is told to the program, not enforced, and nothing limits how much disk a running job fills.
- **Backend parity.** The suite covers this computer, a simulated service, and Colab with a program that pretends to be
  `colab`. A paid service joins it with part 5.
- **Colab with a graphics card.** Never tried on a real one. It is not known whether the network filter disturbs CUDA. If it
  does, such jobs are refused and never run on the processor instead.
- **Colab for real.** On 2026-12-24 the user ran `the_real_colab_does_the_same` twice. All checks of rights, network, files and
  leftovers passed. That a chunk interrupted halfway is repeated there is NOT PROVEN: the first run took the computer away
  too late, and in the second one Colab had no computer left (HTTP 503). The test has to be run again.
- **Colab's refusals.** A refused second computer and a full service are recorded from the real service. The answer for an
  unavailable graphics card is known only from the source of its program.
- **Files without a data class.** Those stored before part 4 of phase 5 have none, and no command can add one yet.
- **Local model servers.** They are found, but not registered while running (FR-2.4).
- **Reference databases and InChIKeys.** They come with FR-10.
