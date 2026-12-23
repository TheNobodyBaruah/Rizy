# Rizy — product requirements document

Dec 23, 2026 · @RizBaruah

*A Rust agent harness for pharmaceutical research. Written as an implementation specification: the reader is an AI coding agent, not a stakeholder.*

## How to read this document

This is the build specification for Rizy, written to be handed to a coding agent as the standing source of truth for what to build and in what order. It is not a pitch and not a design exploration; every section states a requirement that can be tested.

**Requirement IDs.** Functional requirements are numbered `FR-n.m`. Each one carries a *Behaviour* (what the system does), *Tests first* (the failing tests to write before the code), and where the boundary is non-obvious, *Refuses* (what the system must decline to do). An ID never changes meaning once assigned; superseded requirements are struck and renumbered, not rewritten in place.

**The test-first contract is binding.** No commit adds behaviour without a test that failed first. An agent harness is almost entirely edge cases — interrupted runs, half-finished tool calls, preempted GPUs, providers that disagree — and those cases cannot be reproduced by hand once the code exists. Where this document says *Tests first*, those tests are the acceptance criteria; an implementation that passes a differently-shaped test has not met the requirement.

**Reading order for an implementer.** Design rules, then architecture, then the functional requirements in FR order. The delivery plan at the end maps requirements onto phases; nothing in a later phase may be started by weakening an invariant from an earlier one.

**Two requirements are new to this revision** and are specified in more depth than the rest, because they are the ones with no precedent in the source material: FR-3, which puts model selection under the user’s explicit control while keeping automatic routing as the default, and FR-5, which records model activity — reasoning content, thought signatures, tool calls and routing decisions — as a durable, replayable trajectory store so the harness can later become a meta-harness.

## What Rizy is

Rizy is one Rust program that runs AI research agents for drug discovery, and it does three things: it runs the agent loop, it runs the science in isolated worker processes, and it keeps receipts for every number it produces.

1. **Runs the agent loop.** It talks to a language model, executes the tools the model asks for, feeds results back, and continues until the work is finished or a human stops it.
2. **Runs the science somewhere safe.** Docking, molecular dynamics, statistics and database queries run in separate sandboxed worker processes, never inside the agent’s own process. A crashing chemistry library must not kill the agent.
3. **Keeps receipts.** Every dataset, pose, simulation, claim and model turn gets a hash, a parent, and a record of the tool, model and settings that produced it.

### What separates it from a chat wrapper with tools

- **Science checks are fail-closed.** A docked pose that fails geometry checks does not move forward. A retracted citation is stripped. A statistical test used wrongly is blocked. The agent cannot argue its way past these, because they are code in the result path rather than instructions in a prompt.
- **Untrusted code is sandboxed from day one.** Both reference harnesses this design draws on run extensions as ordinary code with the user’s full permissions and ship no operating-system sandbox. Rizy closes that hole before the first tool is written, because retrofitting it later is a rewrite.
- **Compute moves.** The same molecular dynamics job runs on a laptop, a Google Colab GPU or a rented cloud GPU without being rewritten.
- **Any model, and the user decides which.** Claude, OpenAI, Gemini, DeepSeek, Kimi, NVIDIA NIM and local servers sit behind one interface. The harness picks per stage by default; the user can override that at any scope, down to a single turn (FR-3).
- **Every turn is recordable.** Reasoning content, thought signatures, tool calls, routing decisions and oracle verdicts can be captured as a replayable trajectory, which is the substrate a meta-harness would later learn from (FR-5).

### Scope

**In scope for v1.0.** One researcher on one machine, able to burst to cloud GPUs, running single-agent or multi-agent workflows with full provenance, user-controlled model routing, and optional trajectory recording.

**Out of scope for v1.0.** A hosted multi-tenant service, a laboratory information management system, regulatory validation, automated self-improvement without human sign-off, and anything that claims to replace a chemist’s judgement.

### Two findings that shape every decision below

**The harness matters as much as the model.** Across the benchmarks in the source material, holding the model fixed and changing only the surrounding harness moved results by roughly 9 to 14 rubric points — a wider gap than between consecutive model generations. Engineering effort spent here is the product, not overhead.

**Agents fail at judgement, not at plumbing.** The trajectory audits found agents calling the right API and then drawing the wrong scientific conclusion: the wrong statistical test, an un-deduplicated adverse-event table, a neutral-molecule solubility formula applied to a charged salt. Autonomous accuracy sits between roughly 40% and 75% on these benchmarks for that reason. Deterministic checks therefore sit between the agent and every conclusion, and a human approves anything expensive or irreversible.

## Users and the jobs they bring

The primary user is one computational chemist or pharmacology researcher working on their own machine, who may have no GPU and no cloud budget. Every design decision that trades convenience for this user’s reach — Colab support, local models, single static binaries — is made in their favour.

| User | What they bring | What the harness must give them |
| --- | --- | --- |
| Computational chemist | A target, a hypothesis, a candidate series | A campaign that runs unattended, pauses for approval before expensive compute, and produces a traceable candidate set |
| Pharmacology or biostatistics researcher | An analysis they do not want silently botched | Oracles that block the wrong statistical test, and a trajectory they can audit afterwards |
| Lab with an existing Python pipeline | Code they will not rewrite | A C ABI the harness loads into their process (FR-11.4), not a service to deploy |
| Harness builder (the author) | Prompts, skills and tools to tune | Recorded trajectories and a benchmark suite, so a change is scored before it ships (FR-5, FR-12) |
| Privacy-bound lab | Assay data that must not leave the building | Routing rules that pin sensitive work to local models and refuse to send it elsewhere (FR-3.6) |

### Jobs, in the order they appear in a session

1. Curate bioactivity data for a target without mixing protein families into it.
2. Screen and optimise a series without re-testing molecules already disqualified.
3. Dock, validate poses physically, and simulate the survivors.
4. Have the statistics and the citations checked by something that is not a language model.
5. Get a report whose every figure links back to the artefact and the model turn that produced it.

## Design rules

These thirteen rules are decided now and are not revisited per phase. Every milestone is checked against them, and a requirement that would break one is wrong even if it passes its own tests.

| # | Rule | What it means in the code |
| --- | --- | --- |
| R1 | Small kernel, rich userland | The core stays tiny and stable. Subagents, planners, to-do trackers and all domain logic live outside it as plugins, skills and tools |
| R2 | One-way layering | `harness-ai` knows nothing of the agent; `harness-core` knows nothing of the screen. Cargo enforces this at compile time, so a bad import fails the build |
| R3 | Push, do not pull | Events are pushed into a channel the moment they happen. A pull-based generator buffers tool progress until the tool finishes; Rizy starts push-based |
| R4 | Parallel tools by default | Independent tool calls run at the same time; a tool declares itself sequential when it must be. Writes to the same path are serialised |
| R5 | All-or-nothing edits | A multi-part file edit is validated fully in memory before one byte is written, and line endings are preserved |
| R6 | History is append-only and heals itself | Session files are never rewritten. On resume, a deterministic repair pass appends a provider-safe branch when an interrupted run left a dangling tool call |
| R7 | The user owns the provider list | Provider endpoints and credentials come from the user’s own config only. A cloned repository can never redirect where keys are sent |
| R8 | Settled, not finished | `agent_settled` is the only signal that the agent is idle. Compaction, retries and queued prompts can all fire after the model stops talking |
| R9 | Two subagent lanes | In-process child sessions for cheap read-only work that can be steered live; sandboxed child processes on separate git worktrees for anything that writes files |
| R10 | Sandbox by default, fail-closed | If the requested sandbox cannot start, the tool does not run. There is no fallback to host execution |
| R11 | Oracles cannot be bypassed | Scientific checks are code the result passes through, not prompts asking the model to be careful. Each has a test proving the wrong analysis is blocked, not merely warned about |
| R12 | The user outranks the router | Automatic model selection is a default, never a constraint. An explicit user choice wins over every heuristic, and the harness refuses rather than silently substituting a different model |
| R13 | Recording is opt-in, local and lossless | Activity capture is off until the user turns it on, never leaves the machine on its own, and stores provider-opaque fields such as thought signatures verbatim rather than normalising them away |

**R12 and R13 are new.** They are not inherited from the source material, and the requirements that implement them (FR-3 and FR-5) are specified below in more detail than the rest for that reason.

## Architecture

*Diagram: Nothing in the kernel knows what a molecule is (crate workspace, 6 layers, kernel highlighted)*

+ Rust crate workspace; dependencies point downward only, and the build fails if that is broken
+ Interfaces
  + Desktop and TUI
  + CLI, headless
  + JSON-RPC
  + C ABI embed
+ Team layer
  + harness-team · Team compiler, six orchestration patterns, in-process and worktree subagents
+ The kernel
  + harness-core · The agent loop: push events, parallel tools, steering queues, cancellation · Budget counters. Asks for capabilities, never for a model by name
+ Services
  + harness-ai
  + harness-route
  + harness-store
  + harness-trace
  + harness-ext
+ Safety and compute
  + harness-sandbox and egress proxy · No real secret reaches foreign code
  + harness-compute · One job contract: chunked, resumable
+ Where work runs
  + Science workers · Docking, MD, stats, R
  + Local machine · CPU and any GPU you own
  + Colab and cloud · Colab CLI, spot GPU, SLURM
+ Interfaces → Team layer
+ Team layer → The kernel
+ The kernel → Services
+ Services → Safety and compute
+ Safety and compute → Where work runs

Each box is one Rust crate or one place work runs. The kernel in the middle handles loops, tools, sessions and budgets; everything that knows what a molecule is sits in the bottom band, behind a sandbox and a job contract. That separation is what lets the same harness serve a different scientific field later without the core being touched.

| Crate | Owns | May depend on |
| --- | --- | --- |
| `harness-types` | Typed errors, content hashes, time-ordered identifiers | nothing |
| `harness-ai` | The `Provider` trait, one adapter per wire format, streaming events, capability flags | `harness-types` |
| `harness-route` | Model policy resolution, precedence, capability matching, routing decisions (FR-3) | `harness-ai` |
| `harness-store` | Append-only sessions, provenance manifest, candidate ledger, content store, operational database | `harness-types` |
| `harness-trace` | Activity capture, trajectory records, replay, export (FR-5) | `harness-store`, `harness-ai` |
| `harness-ext` | Tools, Wasm plugins, MCP client and server, skills, the tool forge | `harness-types` |
| `harness-sandbox` | Sandbox tiers, path fencing, timeouts, the egress proxy | `harness-types` |
| `harness-compute` | The job contract and every compute backend | `harness-sandbox`, `harness-store` |
| `harness-core` | The agent loop, event channel, steering, cancellation, budget counters | all of the above |
| `harness-team` | Subagents, worktrees, orchestration patterns, the team compiler | `harness-core` |
| Interface crates | TUI, CLI, JSON-RPC server, C ABI, Tauri shell | `harness-team` |

**The word “molecule” must not appear in `harness-core`.** If a reviewer finds it there, that is a bug in the implementation, not a shortcut. The same applies to `harness-ai`, `harness-route`, `harness-trace`, `harness-sandbox` and `harness-compute`: they are domain-neutral, and the meta-harness path depends on their staying that way.

## FR-1 Agent core runtime

The core turns a prompt into tool calls and results, with no screen, no files and no opinion about what the tools are. This is the heart of the harness and the part worth over-testing.

**FR-1.1 The event channel.** Events are pushed into a bounded channel as they happen, each tagged with the agent and nesting depth that produced it.

*Tests first:* a slow consumer slows the producer instead of growing memory without limit; events arrive in production order; a tool that reports progress for sixty seconds delivers those reports live, not batched at the end.

**FR-1.2 The turn loop.** Request, stream, validate tool calls, execute, append results, decide whether to continue.

*Tests first:* a malformed tool call fails validation before execution and the validation error returns to the model as a tool result; the loop terminates on a stop signal; a loop with a cycle in its continuation logic hits the iteration cap rather than running forever.

**FR-1.3 Parallel tool execution.** Independent calls run together; calls marked sequential run alone; results commit in the order the model asked for them, not the order they finished.

*Tests first:* three slow independent tools finish in about the time of the slowest, not the sum; two writes to the same path never interleave; one tool failing does not cancel its siblings; results appear in model order.

**FR-1.4 Steering and follow-up queues.** A message sent mid-run is injected after the current tool batch finishes. A follow-up is delivered only if the agent would otherwise go idle.

*Tests first:* a steering message never lands between a tool call and its result; two queued prompts are delivered one at a time by default and all at once when configured; a run ended early preserves queued prompts for the next run rather than dropping them.

**FR-1.5 Turn-end hooks and terminating batches.** The host gets a callback after each turn that can end the run, force another turn, or stay out of the way. A tool can declare that its result finishes the job, but only when every tool in the batch agrees.

*Tests first:* a mixed batch where one tool wants to finish continues normally; a unanimous batch stops without an extra model call; on an errored turn the hook is still called for observation but its decision is ignored.

**FR-1.6 Cancellation that reaches everywhere.** One cancellation token per run, cascading into every child task and checked at tool boundaries.

*Tests first:* cancelling mid-tool leaves no orphan process and no half-written file; cancelling a nested subagent tree takes down the whole tree; a cancelled run reports cleanly rather than looking like a crash.

**FR-1.7 The settled signal.** One authoritative “the agent is now idle” event, emitted after compaction, retries and queued continuations have all had their turn.

*Tests first:* a run that compacts after the model stops talking does not report settled until compaction completes; every interface waits on settled and never on the model’s own stop reason.

## FR-2 The model layer

One trait, `Provider`, sits in `harness-ai`. Everything above it sees the same message shapes, the same streaming events and the same stop reasons, whichever model answers. Adding a provider means writing one adapter and passing the shared conformance suite; nothing in the agent changes.

**FR-2.1 The provider contract and its conformance suite.** Define message types, streaming events, stop reasons and a capability descriptor, then write the suite every adapter must pass. The suite is written before the first adapter.

*Tests first:* text streams in order; thinking blocks are separated from output; a tool call arriving in fragments is assembled correctly; partial argument fragments parse into usable incomplete objects so a screen can show arguments while they arrive; a stream that dies halfway produces an aborted stop reason and executes no tool calls.

**FR-2.2 Capability descriptors.** Every adapter publishes, per model, what it supports: tool calling, vision, structured output, context window, reasoning or thinking blocks, prompt caching, cost per million tokens in and out, and a `reasoning_opaque` flag marking providers whose reasoning content carries a signature that must be preserved verbatim. These descriptors are the input to both routing (FR-3) and recording (FR-5).

*Tests first:* a descriptor loaded from config validates against its schema and rejects unknown capability names; a model whose descriptor claims vision but whose recorded responses reject images fails the suite.

**FR-2.3 Adapters.**

| Provider | Reached via | What the adapter must handle |
| --- | --- | --- |
| Anthropic | Native API | Prompt caching with explicit breakpoints; retention differs between subscription OAuth and direct API keys, so the adapter picks per auth type |
| OpenAI | Native API | Session-derived cache keys that rotate on a new branch or session |
| Google Gemini | Native API | Multimodal input: patent figures, tables, pocket images |
| DeepSeek, Kimi, NVIDIA NIM, OpenRouter | OpenAI-compatible endpoint | One shared adapter configured per endpoint; a self-hosted NIM container is a different base URL and nothing else, which also covers air-gapped deployments |
| Local servers | llama.cpp, vLLM, SGLang or Ollama on an OpenAI-compatible port | Discovered at runtime, no rebuild to add one; the route for anything that must not leave the building |

*Tests first, per adapter:* the full conformance suite over recorded sessions; a gateway that rejects cache breakpoints still works with them omitted; adding a new OpenAI-compatible endpoint needs a configuration entry and no code.

**FR-2.4 Local model discovery.** Detect a local server on a known port, read its model list, register it at runtime without a restart, and publish a conservative capability descriptor for it.

*Tests first:* a fake local server is discovered, used, then disappears mid-run and produces a clean error rather than a hang.

**FR-2.5 Cross-provider history compilation.** Switching model mid-session rewrites the outgoing history — tool-call identifiers translated, foreign reasoning signatures stripped — while the stored log stays untouched.

*Tests first:* a session started on one provider and continued on two others is accepted by all three; the file on disk is byte-identical before and after each switch; a stripped reasoning signature is still present in the stored session and in the activity record (FR-5.3).

**FR-2.6 Every provider is tested offline.** Recorded request and response pairs let the whole suite run in CI with no API keys and no spend. Recordings are scrubbed of secrets and reviewed before commit.

*Tests first:* `cargo test` passes with networking disabled at the operating-system level; a recording containing an API key fails the scrub check.

## FR-3 Model selection and user control

The harness chooses a model for every stage by default, and the user can override that choice at any scope, at any time, including mid-run. This is rule R12 made concrete: automatic routing is a convenience, never a constraint, and an explicit choice is never silently second-guessed.

*Diagram: An explicit user choice always beats the router (model resolution, 6 scopes, 1 gate, 2 outcomes)*

+ Model resolution, highest priority first; the first scope that names a model wins
+ 1\. Per-call pin · A model named for this one turn, in the picker or on the command line
+ 2\. Session override · Set for this session until cleared; survives resume and compaction
+ 3\. Role binding · A model bound to one agent or subagent role, such as the reviewer
+ 4\. Workspace policy · Rules in the campaign config, matched on stage and data class
+ 5\. User global default · The user's own config file, outside any project
+ 6\. Harness auto-route (the default) · Stage-aware pick from capability flags, measured cost and latency
+ Capability and budget gate · Does the chosen model meet every capability the stage declared? · No silent downgrade, no substitution, no quiet fallback
+ Turn runs · Decision written to the trace
+ Refused · The missing capability is named
+ 1\. Per-call pin → 2. Session override: if unset
+ 2\. Session override → 3. Role binding: if unset
+ 3\. Role binding → 4. Workspace policy: if unset
+ 4\. Workspace policy → 5. User global default: if unset
+ 5\. User global default → 6. Harness auto-route (the default): if unset
+ 6\. Harness auto-route (the default) → Capability and budget gate
+ Capability and budget gate → Turn runs
+ Capability and budget gate → Refused

### FR-3.1 The core never names a model

**Behaviour.** `harness-core` asks `harness-route` for a model by declaring a *stage* and a set of *required capabilities* — “a model that supports tool calling, vision and 100k of context, for the `structural` stage”. It never asks for a product name. `harness-route` returns a resolved handle plus the reason it chose that model. New models therefore appear without the core being touched.

*Tests first:* no string literal naming a model vendor or product appears anywhere in `harness-core` (enforced by a source-scanning test, not by review); a request for capabilities that no configured model satisfies returns a typed refusal naming the unmet capability.

### FR-3.2 Stages

A stage is a named point in the work where the right model differs. The built-in set is fixed; users add their own in config.

| Stage | Typical work | Default bias |
| --- | --- | --- |
| `plan` | Decomposing a campaign, choosing an approach | Strongest reasoning available |
| `synthesis` | Writing up findings, merging specialist outputs | Strongest reasoning available |
| `critique` | Adversarial review of another agent’s conclusion | Strongest reasoning, and preferably a different family from the one that produced the work |
| `structural` | Binding pockets, patent figures, tables, images | Best vision and spatial reasoning |
| `tool_loop` | High-volume database and bioinformatics iteration | Local or self-hosted open-weight model |
| `format` | Natural language to SQL, GraphQL or REST | Cheapest fast model |
| `compaction` | Summarising history to stay in context | Cheap, long-context |

*Tests first:* an unknown stage name in config is rejected at load with the line number; the `critique` stage, when configured to prefer a different family, picks one and records why; a stage with no rule falls through to the global default rather than erroring.

### FR-3.3 Five override scopes, one precedence order

**Behaviour.** Resolution walks the scopes in the order drawn above and stops at the first that names a model. Each scope is independently settable and independently clearable.

1. **Per-call pin** — `--model` on a headless invocation, the model picker in the desktop or terminal interface, or an explicit field on an RPC request. Applies to the next turn only.
2. **Session override** — set once, applies to every subsequent turn of this session, survives resume and compaction, cleared by an explicit command.
3. **Role binding** — a model bound to a named agent or subagent role in the team definition.
4. **Workspace policy** — rules in the campaign’s config file, matched on stage, data class and estimated cost.
5. **User global default** — the user’s own config, outside any project.
6. **Harness auto-route** — the built-in stage-aware default.

*Tests first:* a per-call pin beats a session override which beats a role binding which beats workspace policy which beats the global default which beats auto-route, proven as six separate tests and one that sets all six at once; clearing a scope falls through to the next, not to auto-route; a session override set mid-run takes effect on the next turn and not in the middle of the current tool batch.

### FR-3.4 Pin modes

A pin does not have to be an exact model. All four forms resolve through the same gate.

| Form | Example | Meaning |
| --- | --- | --- |
| Exact | `anthropic/claude-opus-5-5` | This model or refuse |
| Family | `anthropic/*` | Best model from this vendor that meets the capabilities |
| Capability | `caps:[vision,tools,200k]` | Any model meeting these, cheapest first |
| Ceiling | `max_cost_per_mtok:3.00` | Auto-route, but only among models under this price |

*Tests first:* a family pin with no qualifying member refuses and lists the family’s members and the capability each lacks; a ceiling pin that excludes every model refuses rather than ignoring the ceiling; an exact pin for a model not in the configured provider list refuses and does not attempt a network call.

### FR-3.5 Fail-closed, never a silent downgrade

**Behaviour.** If the resolved model lacks a capability the stage declared as required, the turn does not run. The error names the model, the missing capability and the scope that pinned it.

**Refuses.** Substituting a different model; dropping the attachment and proceeding text-only; truncating context to fit a smaller window; retrying on another provider without being told to.

**The one exception** is explicit: `allow_downgrade = true` on a rule permits falling back, and when it does, the fallback is surfaced as a visible event and written to the trace with both the requested and the actual model.

*Tests first:* a vision-required stage pinned to a text-only model refuses, and the message names all three of model, capability and scope; with `allow_downgrade` set, the same case proceeds, emits a downgrade event, and records both models; an over-budget resolution stops at the boundary and reports what was spent, including subagent spend.

### FR-3.6 Data-class routing

**Behaviour.** Rules may match on a data classification tag carried by the session or the artefact — `public`, `internal`, `proprietary`. A rule may declare `local_only = true`, and a session carrying a matching tag will then refuse any provider that is not a local or self-hosted endpoint.

*Tests first:* a session tagged `proprietary` with a `local_only` rule refuses a cloud model even when the user pins one explicitly, and the refusal explains that the data class, not the router, blocked it; removing the tag requires an explicit user action that is written to the audit log.

This is the one place a user pin does not win, and it is deliberate: the rule protects data the user’s employer owns, not the user’s convenience. The config documents it in those words.

### FR-3.7 Explaining and auditing the choice

**Behaviour.** Three affordances, all reading the same resolution logic:

- `rizy route explain --stage structural --data-class internal` prints the scope that would win, the model, the capabilities matched, the estimated cost and every rule that was considered and skipped. It makes no network call.
- Every turn emits a `ModelResolved` event carrying the same structure, which the interfaces display and FR-5 records.
- `rizy route validate` checks the policy file against the live capability descriptors and reports rules that can never match.

*Tests first:* `route explain` output and the actual resolution for the same inputs are asserted identical, so the explanation can never drift from the behaviour; a rule referencing a model no provider offers is reported by `validate` with its line number; `explain` with networking disabled still works.

### FR-3.8 Hot reload and interface surfaces

**Behaviour.** The policy file is watched; a valid change applies to the next turn without a restart, and an invalid change is rejected with the old policy left in force and an error surfaced. The desktop and terminal interfaces show the model in use for the current turn with a one-line reason, and offer a picker that sets the session override or a per-call pin. Subagent panels show their own model, inherited or bound.

*Tests first:* a policy file saved with a syntax error leaves the previous policy active and raises one visible error, not a crash; the model shown in the interface for a turn equals the model recorded in the trace for that turn, asserted over a recorded run; a subagent with no binding shows the inherited model and says it is inherited.

### FR-3.9 Budgets interact with routing, and the kernel enforces both

**Behaviour.** Token and cost ceilings are counters in the runtime, not advice in a prompt, and they cover subagents. Budgets may be scoped per stage and per model, so “at most $5 of the expensive reasoning model per campaign” is expressible.

*Tests first:* a run that would exceed its budget stops at the boundary and reports what it spent, by model and by stage; a per-model budget exhausted mid-run causes subsequent resolutions for that model to refuse, with the option to fall through to the next scope only if the rule says so; subagent spend counts against the parent’s budget.

## FR-4 Sessions, memory and provenance

Nothing is ever lost, nothing is ever silently rewritten, and every scientific number traces back to the exact tool run that produced it.

**FR-4.1 Append-only session trees.** Sessions are files of one record per line, each pointing at its parent, so a conversation can branch.

*Tests first:* a round trip through the format returns exactly what went in; a file with a corrupt final line still loads everything before it; two branches from one point stay independent; a file written by an older schema version still reads.

**FR-4.2 Transcript self-healing.** On resume, a repair pass finds tool calls with missing, duplicated, misplaced or orphaned results and appends a safe branch. It never edits a historical line.

*Tests first:* kill the process at twelve different points in a turn and prove each resumes into a history every provider accepts; prove the repair is idempotent; prove the original lines are byte-identical afterwards.

**FR-4.3 Context accounting and compaction.** Context size comes from what the provider actually reported, with an estimate used only for messages not yet measured. Compaction is evaluated before a prompt, after a successful turn, and after an overflow error.

*Tests first:* usage from a failed or aborted response is discarded, not counted; a conversation that overflows compacts once and retries once, then gives up with a clear message; compaction leaves stored history untouched; file operations are tracked cumulatively across nested compactions, so the agent does not forget it already read a file.

**FR-4.4 The operational database.** A local database in write-ahead mode holds live state: durable long-running jobs, checkpoints, the audit log and the candidate ledger. It is owned by the host process only and reached from sandboxes through RPC, never by sharing the file.

*Tests first:* a reader and a writer work at the same time; two writers contend safely through a lease; the database survives a hard kill with no corruption; a job that was running when the process died is found and resumed on startup.

**FR-4.5 The content-addressed store and the analytics store.** Large scientific files — bioactivity tables, pose ensembles, trajectories — live outside the database and outside git, addressed by hash. Analytical queries run against immutable columnar files through an in-memory engine.

*Tests first:* the same input always produces the same address; a corrupted file fails verification on read; two processes query the same columnar file at once without a lock fight. That last test exists because the obvious design, a shared mutable analytics database file, fails exactly there: the engine takes a process-level lock and refuses the second opener even read-only.

**FR-4.6 The provenance manifest.** Every produced artefact records its hash, its parents, the tool and version that made it, the settings used, the model that asked for it, and why.

*Tests first:* a final result can be walked back to its raw inputs; an artefact whose parent is missing is rejected at write time; the manifest survives a branch and a merge; the model identity recorded here matches the one in the trace for the same turn.

**FR-4.7 The candidate ledger.** A per-campaign record, keyed on a canonical chemical identifier, of every molecule already evaluated and why it was rejected.

*Tests first:* re-proposing an already-rejected molecule short-circuits before any compute runs and returns the earlier reason; a molecule claimed as novel that already exists in a public database is flagged. This milestone exists because repeatedly re-testing disqualified structures, and presenting known drugs as new designs, are two of the three recurring failure modes the benchmark audits identified.

## FR-5 Activity and trajectory recording

The harness can record what every model actually did — reasoning content and thought signatures, tool calls and results, routing decisions, oracle verdicts, approvals and costs — as a durable, replayable trajectory. This is rule R13, and it exists for one reason: a meta-harness cannot score a change to a prompt, a skill or an oracle unless the runs it is comparing were captured faithfully. Capture is designed now because retrofitting it means every earlier run is unusable as evidence.

The session log (FR-4.1) is what the agent needs to resume. The trace is what an evaluator needs to judge. They are separate stores with separate retention, and neither is derived from the other.

### FR-5.1 Capture is opt-in and tiered

**Behaviour.** Four levels, set per workspace and overridable per session. The default for a fresh install is `off`.

| Level | Captures | Rough cost |
| --- | --- | --- |
| `off` | Nothing. No trace files are created | none |
| `metadata` | Model, stage, routing decision, token and cost counts, timings, stop reasons, tool names, oracle verdicts. No message content | kilobytes per run |
| `full` | Everything in `metadata`, plus prompt and completion content, reasoning blocks, thought signatures, tool arguments and tool results | megabytes per run |
| `full+artifacts` | Everything in `full`, plus content-store references for every artefact read or written during the turn | unchanged; references, not copies |

*Tests first:* at `off`, no file is created and no capture code path allocates; at `metadata`, a trace containing any message content fails the level assertion; raising the level mid-session starts a new trace segment rather than back-filling, and the segment records why it starts there; the level in force is itself recorded, so a reader can never mistake absence for silence.

### FR-5.2 What one record holds

**Behaviour.** The unit is a *step*: one model request and everything that followed from it before the next request. Steps form a typed graph, not a flat list, because subagents branch.

Each step records: step and parent step identifiers; session and branch; agent role and nesting depth; the stage requested and the capabilities required; the full `ModelResolved` structure from FR-3.7, including every scope considered and the one that won; the provider, model identifier and all sampling parameters; the request message list by hash, with content stored once in the content store and referenced; the response, split into output content, reasoning content and tool calls; the stop reason; token counts and cost as the provider reported them; wall-clock timings for first token and completion; each tool call with its arguments, its result, its duration, its sandbox tier and its exit status; oracle verdicts raised during the step; approval requests and their outcomes; compaction, retry and downgrade events; and the schema version.

*Tests first:* a recorded step round-trips through serialisation unchanged; a step whose parent is absent is rejected at write time; a subagent step carries its parent’s identifier and its own depth; two steps never share an identifier across a branch.

### FR-5.3 Thought signatures and other opaque fields

**Behaviour.** Some providers return reasoning content accompanied by a signature or an encrypted blob that is meaningful only to that provider. These are stored byte-for-byte, under the provider and model that issued them, with the `reasoning_opaque` flag from FR-2.2 recorded alongside. They are never normalised, re-encoded, trimmed or merged across providers.

**Refuses.** Replaying a stored signature to a different provider; including an opaque field in a cross-provider comparison without marking it provider-bound; treating a missing signature as an empty one.

This matters because FR-2.5 strips foreign reasoning signatures from outgoing history. Stripping is correct for the wire and wrong for the record: the signature is evidence of what the model did, so it stays in the trace even though it never leaves it. The two behaviours have one shared test to keep them from drifting.

*Tests first:* a signature stripped from outgoing history is still present in the trace for that step, asserted byte-for-byte; a replay (FR-5.5) that would send a stored signature to a different provider refuses before any network call; a provider that returns no signature records an explicit absence, distinguishable from a signature that was dropped.

### FR-5.4 Storage layout

**Behaviour.** Append-only JSONL per session under the trace root, one file per session segment, with large payloads — prompts, tool results, reasoning blocks — written to the content store and referenced by hash so that repeated context is stored once. An index in the operational database maps session, step, model, stage and timestamp to file offsets, so queries do not scan. An export command writes any selection to columnar files for analysis.

*Tests first:* a 200-turn session with heavily repeated context stores each unique payload once, proven by comparing store size against the naive sum; a trace survives a hard kill with every completed step readable and the partial step detectable; the index can be rebuilt from the JSONL alone, and a test deletes it and rebuilds it; an export of 10,000 steps completes without loading them all into memory.

### FR-5.5 Replay

**Behaviour.** A recorded trajectory can be replayed in three modes.

| Mode | What it does | Used for |
| --- | --- | --- |
| `verify` | Re-runs the harness against the recorded provider responses, asserting the same tool calls and the same oracle verdicts | Proving a harness change did not alter behaviour |
| `rerun` | Re-runs the same prompts against a live model, which may differ from the recorded one | Comparing models on an identical task |
| `fork` | Replays to a chosen step, then continues live | Investigating where a run went wrong |

*Tests first:* `verify` on an unchanged harness reproduces the trajectory exactly; `verify` after a deliberate behaviour change fails and names the first diverging step; `rerun` against a different model produces a comparable trace tagged with both the original and the new model; `fork` at step *n* produces a session the agent can continue, with provenance linking it to the parent trajectory.

### FR-5.6 Grading hooks

**Behaviour.** A step can carry zero or more verdicts attached by a grader: a deterministic oracle, a rubric score, or a human annotation. Verdicts are additive and never overwrite the step. A trajectory can therefore be graded repeatedly, by different graders, without being re-run.

*Tests first:* two graders attaching verdicts to the same step both persist; a grader run twice is idempotent for the same grader identity and version; a rubric score is stored with the grader, the rubric version and the sample size, so a comparison can never be made across incompatible versions; querying “which steps failed an oracle in this campaign” returns results from the index without reading the content store.

### FR-5.7 Redaction, portability and retention

**Behaviour.** Traces stay on the machine. Nothing is uploaded, and there is no telemetry path out of `harness-trace`. Secrets are scrubbed on write by the same scrubber the recording test harness uses. Each step carries the data classification of its session, so an export can filter by it. Retention is configurable by age, by total size and by session, with the oldest segments pruned first, and pruning is logged.

**Refuses.** Writing a trace outside the configured trace root; exporting steps whose data class exceeds the export’s declared class; pruning a trajectory that a grading run currently references.

*Tests first:* a credential pattern planted in a prompt is absent from the written trace; an export declared `public` that encounters a `proprietary` step refuses and names the step; the trace root filling to its size limit prunes oldest-first and logs what went; a trace written while the disk is full fails the step cleanly and does not corrupt earlier records.

### FR-5.8 The schema is a public contract

**Behaviour.** The trace schema is versioned, documented, and generated from the Rust types so it cannot drift from what is written. A reader must be able to parse an older trace. Breaking changes require a major version and a migration that is tested against fixtures from every prior version.

*Tests first:* fixtures from each released schema version parse under the current reader; a change to a recorded type without a version bump fails a CI check; the published JSON Schema and the Rust types are asserted equal by a generated test.

This is the requirement the meta-harness depends on most. Everything else in FR-5 can be rebuilt; a corpus of traces written against a schema nobody can read again cannot.

## FR-6 Sandboxes and the egress proxy

Code the agent writes, and plugins other people wrote, must not be able to read the user’s keys, reach the whole filesystem, or phone home. This phase comes before tools and plugins deliberately: if sandboxing arrives afterwards, every tool written in the meantime assumes full permissions and retrofitting becomes a rewrite.

**FR-6.1 The sandbox trait and the fail-closed rule.** One interface, several backends, one absolute rule: if the requested sandbox cannot start, the tool does not run. It never falls back to the host.

*Tests first:* with the sandbox backend deliberately broken, every tool call fails rather than succeeding unconfined — this is the single most important test in the project; the chosen tier is recorded in the audit log and in the trace for every call.

**FR-6.2 Path fencing.** Paths are canonicalised and checked against an allowed root before any file operation.

*Tests first:* `../../etc/passwd`, a symbolic link pointing outside the root, a home-directory shortcut and a Windows device path are all refused. These tests encode a real audited gap: paths passing through home-directory expansion with no directory fence at all.

**FR-6.3 Process-level isolation for trusted local work.** The cheap tier: operating-system sandboxing using the native mechanism on each platform, capabilities dropped, read-only root filesystem, memory and process limits attached.

*Tests first:* a program inside the sandbox cannot read a file outside the allowed root, cannot open a network socket, and cannot fork without limit; credential directories and git hook directories are not visible at all.

**FR-6.4 Hardware-level isolation for untrusted work.** The strong tier: a lightweight virtual machine for untrusted CPU workloads, and a sandboxed GPU runtime for GPU workloads. These are separate backends because the common microVM option does not pass GPUs through.

*Tests first:* an untrusted script cannot see the host filesystem or network; a GPU workload gets the device and nothing else; the GPU tier is selected automatically when a job declares a GPU need.

**FR-6.5 A default timeout on every command.** No shell command runs without a time limit, and a timeout kills the whole process group, not just the parent.

*Tests first:* a command that spawns children and hangs is fully reaped; the default applies even when the caller forgets to set one.

**FR-6.6 The zero-secret egress proxy.** Sandboxes never receive real credentials. They get placeholder tokens. A proxy on the host swaps a placeholder for the real secret only on a request to that secret’s own allowed domain.

*Tests first:* a sandboxed process reading its own environment finds no usable key; a request to an allowed domain succeeds; a request to any other domain is blocked; a request to the cloud metadata address is blocked; every outbound call is written to the signed audit log. This design answers a real attack: supply-chain malware that harvests environment variables.

**FR-6.7 Project trust, and what it is not.** Repository-local settings, extensions and prompts are inspected by name and metadata only, then the user is asked. Loading project code requires both trust and an explicit flag.

*Tests first:* a cloned repository cannot redirect the provider endpoint or inject a plugin without two separate consents; in headless mode, trust is declined by default. The documentation states plainly that trust is a consent gate, not a sandbox — the sandbox is FR-6.1 to FR-6.6.

## FR-7 The compute fabric

Molecular dynamics is the hardest demand in this project: a useful simulation runs for hours or days on a GPU, and most users do not own one. Compute is therefore a swappable backend, not a hard-coded call.

### FR-7.1 One job contract

**Behaviour.** Everything heavy is described as a *job*: a container image or environment lock file, an input bundle addressed by hash, a command, resource needs (CPU, memory, GPU type, time limit), and where results go. The agent never says “run this here”. It submits a job and gets back a job identifier.

Three rules make a job portable, and they are tested before any backend is written.

1. **Chunk and checkpoint.** Long simulations run as a chain of short chunks. Each chunk writes its own output and a checkpoint, then uploads both.
2. **Resume from the checkpoint, not from the start.** To restart, a worker needs only the input and the latest checkpoint. Nothing large is re-uploaded.
3. **Inputs and outputs are content-addressed.** Both sides fetch by hash from a shared store, so a job is reproducible and an output can never silently be the wrong file.

*Tests first:* the same job submitted twice produces byte-identical outputs; a job whose input hash does not verify is refused before it starts; a job exceeding its time limit is killed and reported, not left running; logs stream back live.

*Done when:* a short simulation completes locally through the agent, inside a sandbox, with its trajectory in the content store.

### FR-7.2 Durable job tracking

**Behaviour.** Jobs outlive the process. A submitted job is written to the database before it is launched and found again on restart.

*Tests first:* kill the harness mid-job and prove the job is re-attached on startup rather than orphaned or duplicated; prove a job is never launched twice; prove polling intervals and time-to-live are honoured.

### FR-7.3 Chunk-and-checkpoint simulation

*Tests first:* a 100-step run executed as one chunk and as ten chunks produces equivalent results within tolerance; killing the run after chunk four and resuming reproduces the same final state as an uninterrupted run; only the input and the latest checkpoint are transferred on resume, never the whole trajectory.

*Done when:* interruption is a normal event, not an error.

### FR-7.4 The backends

| Backend | Best for | Real limits | How it is driven |
| --- | --- | --- | --- |
| Local | Development, short runs, CPU work, anyone with a GPU | One machine | Direct process or container launch, with the sandbox tier applied |
| Google Colab | Occasional GPU bursts, labs with no budget | Sessions time out, runtimes are reclaimed, quota is not guaranteed | The official Colab CLI: provision a runtime, run a script on it, retrieve outputs, tear it down |
| Colab REST API | The same, driven directly | Beta and allowlist-only, so it cannot be depended on | Behind the same backend trait, once access is granted |
| Colab Enterprise | Labs already on Google Cloud wanting scheduled runs | Needs a cloud project, IAM roles, a service account | Scheduled notebook runs with results to a storage bucket |
| Serverless GPU | Unattended production runs, parallel sweeps | Costs money; cold starts | Submit a container and a command; mount a persistent volume |
| Multi-cloud broker | Cheapest available GPU, spot instances with auto-recovery | Cloud credentials per provider | A job file per run; the broker picks the region and handles preemption |
| HPC / SLURM | Institutions with a cluster | Queue waits; no root | Job script submission over SSH |

**Colab needs the most care**, because it is the one backend that can disappear mid-run. Its implementation assumes preemption is normal: short chunks, a checkpoint after every chunk, immediate upload, automatic resume on a fresh runtime. The same code path then makes spot instances safe elsewhere, because the failure mode is identical. The documentation says plainly that free Colab is for exploration and teaching, and that a production campaign belongs on paid compute.

*Tests first:* against a recorded CLI session, a reclaimed runtime triggers re-provisioning and resume from checkpoint; authentication is requested once and cached; results are verified by hash after download; a quota refusal produces a clear, actionable message rather than a stack trace; a simulated preemption mid-chunk resumes on a fresh instance; a job requesting an unavailable GPU type either waits or fails clearly, never silently running on the wrong hardware.

### FR-7.5 The approval gate for expensive work

**Behaviour.** Anything above a configured cost or duration pauses and asks a human, through whichever interface is attached. The agent can never approve its own spending.

*Tests first:* a job over budget pauses rather than running; the pause survives a restart; in unattended mode the job is held and reported instead of being approved automatically; the approval request and its outcome are written to the trace (FR-5.2).

### FR-7.6 Backend parity suite

**Behaviour.** One suite of jobs that every backend must pass identically.

*Tests first:* the same job on local, Colab and cloud produces equivalent results; each backend reports progress in the same shape; each handles cancellation, timeout and resume the same way.

*Done when:* adding a new backend is a day of work, because the suite says exactly what it must do.

## FR-8 Tools, plugins, MCP and skills

The four basic tools every coding agent needs, plus three ways to extend the harness that do not require trusting arbitrary code with the whole machine.

**FR-8.1 The four built-in tools.** Read, write, edit and shell. Simple to describe and full of edge cases — in the reference harness these four account for more than half the entire codebase.

*Tests first, per tool:*

- **Read** — output is capped with a continuation hint; a binary file is refused; an image is resized within limits; a model without vision gets a text notice rather than silently dropped data; an out-of-range offset errors clearly.
- **Write** — parent directories are created; two concurrent writes to one path are serialised, never interleaved.
- **Edit** — a search string that appears twice is refused rather than guessed at; all edits in a batch are validated in memory before any is applied; original line endings are preserved; the result includes a readable diff.
- **Shell** — output is capped with the full log written to a file and its path returned; the process group is killed on timeout; the timeout always exists.

**FR-8.2 WebAssembly plugins, the safe default.** Plugins compile to WebAssembly and run inside an embedded runtime with no permissions except those granted, plus an execution-fuel limit so a runaway plugin stops instead of spinning.

*Tests first:* a plugin cannot open a file or socket it was not granted; an infinite loop is stopped by the fuel limit; a plugin that panics returns an error without harming the host; plugin start-up stays in the low milliseconds.

**FR-8.3 MCP client and server.** Speak the Model Context Protocol both ways, so existing tool servers plug in and Rizy’s own tools are usable from other hosts.

*Tests first:* long jobs are exposed as asynchronous tasks with polling, cancellation and mid-run input; task state survives a restart, because the default in-memory store does not; an approval request pauses correctly for both synchronous and task-based calls.

**FR-8.4 Dynamic tool registration.** Tools can appear mid-session, announced to clients that support live refresh.

*Tests first:* a newly registered tool is callable immediately; the built-in client invalidates its cache on notification; a static “invoke by name” meta-tool lets hosts that ignore the notification still reach new tools. The fallback exists because an audit of MCP clients found only about half reliably refresh their tool list.

**FR-8.5 Progressive skills.** Playbooks stored as files, where only a short header stays in context and the full procedure loads on demand.

*Tests first:* ten installed skills add roughly a thousand tokens of context, not ten thousand; the body loads only when the agent enters that stage; a skill file whose checksum does not match is refused. The reason is measured: dumping every tool schema and rule into the prompt degrades tool choice.

**FR-8.6 The scripting bridge, opt-in only.** A feature-flagged lane for local prototyping in Python or JavaScript, off by default, trust-gated, and documented as the unsafe lane.

*Tests first:* the bridge is absent from a default build; enabling it requires both a build flag and explicit consent; the binary without it has no interpreter linked in.

**FR-8.7 The tool forge.** The agent writes a new tool, and it passes gates before it ever runs: dependency resolution into an isolated environment, static security scanning, type and schema-signature checking, then execution in a sandbox where it must pass its own tests and at least one domain correctness check.

*Tests first:* a tool that reads environment variables for secrets is blocked by the security scan; a tool whose schema and function signature disagree is rejected; a tool that is syntactically fine but scientifically wrong fails its domain check; a tool failing repeatedly stops after a fixed number of retries; promotion to the shared tool library requires human sign-off with the diff, the scan report and the lock file attached.

## FR-9 Subagents and the team factory

Many agents working on one problem without stepping on each other, and a compiler that turns a description of a domain into a working team.

**FR-9.1 In-process subagents.** Child sessions inside the same process, each restricted to an allowed set of tools, with shared read-only context, live steering and a stop control. Each child’s model is resolved through FR-3.3 scope 3, so a child may be bound to a cheaper or a stronger model than its parent.

*Tests first:* a child’s events reach the top-level interface tagged with its identity and depth, in bounded memory and without buffering; steering a child mid-run works; stopping a child does not disturb its siblings; recursion is capped by depth and a semaphore caps concurrency; a child with no model binding inherits its parent’s resolved model and the trace records that it was inherited.

**FR-9.2 Sandboxed subprocess subagents on git worktrees.** For anything that writes files: each child gets its own linked working tree on its own branch, in its own sandbox.

*Tests first:* two children editing the same file on different branches never collide; a merge conflict is detected in memory before any checkout is touched; the git internals directory is read-only inside the sandbox, so a child cannot plant a hook that runs on the host’s next git command — a real sandbox-escape route; worktrees are created outside the main repository and cleaned up after merge; a worktree with a running job is locked so garbage collection cannot remove it.

**FR-9.3 Shared artefact handoff.** Children exchange results as typed artefacts in a shared workspace, not as prose in a transcript. Heavy files stay in the content store; only manifests are committed.

*Tests first:* a handoff that does not match its declared schema is rejected at the boundary; a large file placed in a worktree instead of the content store fails a size check. The second test exists because uncontrolled worktrees have been reported ballooning a 2 GB repository to nearly 10 GB within twenty minutes.

**FR-9.4 The six orchestration patterns.** Pipeline, fan-out/fan-in, expert pool, producer-reviewer, supervisor, and hierarchical delegation — implemented as a typed graph with explicit barriers, not as prose instructions to a coordinator model.

*Tests first:* a fan-in barrier waits for every branch, or for a quorum where configured, and times out rather than hanging; a producer-reviewer loop stops after a fixed number of repair rounds instead of looping forever; a failed branch does not re-run the branches that already succeeded; depth and concurrency limits are enforced by the runtime, not by the prompt.

*This is the key upgrade over the source material.* In the existing harnesses, handoff schemas, repair-loop caps and budgets are conventions written in Markdown that a model interprets. Here they are checks that fail.

**FR-9.5 The team compiler.** One sentence describing a domain in, a working team out: agent definitions, skills, orchestration graph, model bindings and a validation run.

*Tests first:* generated definitions are schema-valid; generated names do not collide with existing ones; the compiler refuses to overwrite a hand-edited definition without consent; a generated team passes a smoke run before it is offered; a generated role carries either an explicit model binding or none, never a guessed one.

**FR-9.6 Evaluation and evolution.** Run a generated team with and without its skills on the same task and compare, then feed the failures back into the next revision. The comparison runs on recorded trajectories (FR-5.5 `rerun`), so it is reproducible.

*Tests first:* the comparison is reproducible from recordings; the reported difference is accompanied by its sample size. Rizy records its own numbers honestly: the headline improvement quoted in the source repositories was measured by its author on a different runtime and has not been independently replicated, so figures here stand on their own rather than inheriting that claim.

## FR-10 The science layer and its oracles

The actual drug-discovery work, built on everything above. This is a series of vertical slices: each ships a working end-to-end capability rather than a layer of scaffolding. The governing rule is R11 — an oracle is code the result passes through, and each has a test proving the wrong analysis is blocked rather than warned about.

**FR-10.1 Database access with curation guardrails.** Rust clients for the public bioactivity, structure and compound databases, with rate limiting, retries and local caching.

*Tests first, against recorded responses:* a target search returns only single proteins when asked, never protein families or fusion constructs mixed in; non-exact and non-molar measurements are filtered out; a low-confidence assay is excluded; a result of ten thousand rows is written to a columnar file and the model receives a short summary with a query handle, never the rows; published golden values from the teaching notebooks are reproduced exactly.

**FR-10.2 Local cheminformatics.** Fast two-dimensional work in pure Rust: structure parsing, descriptors, fingerprints, similarity, scaffolds, substructure search.

*Tests first:* a structure survives a parse-and-write round trip including stereochemistry; fingerprints agree with the reference toolkit on a large validation set; drug-likeness and problem-substructure filters return advisory flags with matched atom positions and never silently delete a row — because treating them as hard filters discards valid leads, including approved drugs.

**FR-10.3 Structure preparation and docking.** An isolated worker for the three-dimensional pipeline, with a hard validation gate on every pose.

*Tests first:* preparation uses pH-aware protonation, not rule-based conversion, because the rule-based path disagrees with reference tools on hundreds of thousands of molecules; a docking box not validated against a reference ligand or a detected pocket is refused, because a misplaced box produces plausible rubbish with no error; every pose must pass the full physical-validity check suite, and an empty result set is treated as a failure rather than a pass — the validation tool prints zero rows and exits successfully on a malformed input file, which is a trap worth one test of its own; a known complex re-docks to within the accepted deviation.

**FR-10.4 Molecular dynamics, properly staged.** System preparation and production simulation are separate steps, with equilibration and pressure control in between.

*Tests first:* a system is minimised and equilibrated before production begins; an un-equilibrated system is refused; production runs through the FR-7 compute fabric with checkpointing; a short reference simulation reproduces a known value. The teaching notebook’s hundred-picosecond demonstration without pressure control is explicitly not the default, because it is far too short to say anything about pose stability.

**FR-10.5 Machine learning with honest splits.**

*Tests first:* a random split is refused by default and requires an explicit override; scaffold, cluster and cold-target splits are available; every prediction carries a calibrated uncertainty and an out-of-distribution warning; a model evaluated on a leaking split is detected by the test suite itself.

**FR-10.6 Literature and the citation oracle.** Federated search across the major scholarly sources, plus a check that no citation leaving the system is fabricated or retracted.

*Tests first:* every generated citation is verified for existence against live metadata; every verified citation is screened against retraction records; an injected fake citation is caught every time; a retracted paper is caught even though its link still resolves. That last case is the important one: an audit of nearly 300 million works found around 98.5% of retracted papers still resolve to a working link, so checking the link alone misses almost all of them.

**FR-10.7 The specialist agents and their oracles.** Six domain agents, each bound to deterministic checks in its own field.

| Agent | Oracle that must block, not warn |
| --- | --- |
| Medicinal chemistry | Canonical-identifier deduplication against the candidate ledger; novelty claims checked against public databases; pose geometry checks with a non-zero-row assertion |
| Pharmacology | Potency-to-affinity conversion refused when the inhibition mechanism, substrate concentration or Hill slope make the standard formula invalid; cardiac risk assessed across balancing ion channels, not on one channel alone |
| Pharmaceutics | Solubility estimate refused on a charged structure without a pH profile; dissolution similarity rules enforced with the correct regulatory interpretation; excipient precedent amounts not confused with maximum daily exposure |
| Pharmacognosy | Identification confidence level mandatory; the top level refused without a reference-standard match on mass, fragmentation and retention time; known promiscuous interference compounds flagged |
| Biostatistics | Proportional-hazards assumption tested and violations blocked from being reported as-is; a trend claim across ordered dose groups refused if it rests on a test that only detects whether any group differs; underpowered designs flagged for sign and magnitude error |
| Pharmacovigilance | Adverse-event tables deduplicated before any signal is calculated; unstable small counts masked; a non-removable framing statement that disproportionality is hypothesis-generating, never causal proof |

*Done when:* each oracle has a test proving the wrong analysis is actually blocked, not merely warned about.

**FR-10.8 Licence gating.** Every data source and tool carries a licence class, and commercial mode hides the non-commercial ones before planning starts.

*Tests first:* in commercial mode, a non-commercial database is invisible to the retriever and a direct call to it is refused; the refusal names the licence and suggests a permitted alternative. Several core pharmaceutical sources are non-commercial or restricted, so this is a control, not a policy document.

## FR-11 Interfaces

Four ways to drive the same core, with no logic duplicated between them. Every interface is driven by the event channel, so a recorded event stream replays into a deterministic set of frames that can be asserted.

**FR-11.1 The terminal interface.** A redrawing terminal UI: live streaming text, tool cards that update as tools run, nested subagent progress, an inline approval prompt, a fuzzy file picker, and a model indicator showing the current model with its one-line routing reason.

*Tests first:* a recorded event stream replays into deterministic frames; an approval prompt blocks only the tool that needs it, not the whole run; a thousand events a second does not drop frames or deadlock.

**FR-11.2 Headless modes.** Print mode for a single answer, and a machine-readable event stream for scripting. `--model` sets a per-call pin (FR-3.3).

*Tests first:* the same prompt produces the same final answer in both modes; the event stream is valid line-delimited JSON for every event type; exit codes distinguish success, tool failure, budget stop, routing refusal and cancellation.

**FR-11.3 The RPC protocol.** A line-framed request/response protocol so editors and other programs can host the agent, with a record size cap and rejection of the line separators that break naive parsers.

*Tests first:* a record above the cap is rejected cleanly rather than truncating; a client that disconnects mid-run does not kill the run; subagents are listable, steerable and stoppable over the protocol; model pins and trace level are settable over it.

**FR-11.4 Embedding.** A narrow C interface over the core so Python, TypeScript, Go and others can load the harness in-process rather than shipping a whole interpreter.

*Tests first:* a small Python program drives a full session through the interface; memory is not leaked across many sessions; a panic inside Rust surfaces as an error to the caller instead of aborting the host process.

*Why it matters:* this is what makes the harness usable as a library inside a lab’s existing Python pipeline, which is where most computational chemistry already lives.

**FR-11.5 The desktop shell.** A Tauri window with three panes: conversation on the left, 3D view on the right, run inspector along the bottom showing artefacts produced, oracle verdicts, job progress, the model in use and cost so far. It links the core directly as a Rust dependency, so there is no second process and no protocol between the window and the agent.

*Tests first:* the event channel reaches the window with no polling and no lost events; an approval prompt in the window resolves the same code path the terminal interface uses; closing the window while a job runs detaches cleanly and the job survives; the application starts on all three platforms from a clean machine.

*Done when:* the same session opens in the terminal interface and the desktop application and behaves identically.

**FR-11.6 The molecular viewer and the view contract.** A mature web molecular viewer embedded in the right-hand pane, driven by declarative view documents the agent produces as artefacts — not by camera commands.

The tempting design is a tool called `rotate_to` or `highlight_residue`. It is rejected. The agent emits a view document saying which structure, which representations, which residues, which interactions and where the camera sits, and the viewer renders it. That buys three things: the view is a file, so it enters the content store with a hash and a provenance record like any other artefact; the same document reproduces the same picture next year, which is what makes a figure in a report defensible; and the agent cannot put the viewer into a state nobody can reconstruct.

The viewer is also an input. What the user has selected — a residue, a pocket, a trajectory frame — is offered to the agent as context on the next message, so “why is this one buried?” means something.

*Tests first:* a view document renders to the same picture twice, and renders again after a restart from its stored hash alone; a protein-ligand complex loads with its interactions drawn; a trajectory plays and scrubs; a structure of a few hundred thousand atoms stays interactive; the agent cannot issue an imperative camera command, because no such tool exists; a user’s current selection is offered to the agent as context on the next message.

*Done when:* a figure in a generated report links to the view document that produced it, and opening that document reproduces the figure.

**FR-11.7 The graphics check and the external viewer handoff.** On Linux the webview reports a convincing graphics context even when rendering in software, and masks the renderer string, so a 3D-heavy application can be silently slow for exactly the likely users: computational chemists on Linux workstations with discrete GPUs. The problem cannot be detected by asking the platform.

**Mitigation.** At first launch, render a known scene and measure the frame time. A machine that fails gets a warning and a one-click handoff to an external native viewer rather than a mysteriously sluggish window.

*Tests first:* a machine forced into software rendering fails the check and is warned; the documented environment-variable workarounds are applied before the webview starts; the handoff writes a session a native viewer opens, with the same structures, representations and selections.

**The fallback, decided in advance.** If the render check fails for a meaningful share of real users, the fallback is a Chromium-based shell with the same viewer, and the harness running as a sidecar behind the RPC interface that FR-11.3 builds anyway. Nothing in the core changes — only which process owns the window. This is written down now so the decision is made on evidence later rather than in frustration. The cost is known: a retrospective on three production applications moving the other way reported installers shrinking by about 60% and platform-specific bugs rising by about 22%.

**What is deliberately not being built.** A pure-Rust interface with a hand-written molecular renderer: ribbons, surfaces, trajectory playback and interaction detection are a multi-year project on their own, and building them would consume the time this project owes to the science. A Chromium shell first: it gives consistent graphics everywhere, but demotes the Rust core to a sidecar and adds a bundled browser for a problem that may not exist.

## FR-12 Evaluation, benchmarks and the meta-harness path

**FR-12.1 The deterministic oracle suite in CI.** Every published golden value, every physical-validity check, every statistical guardrail and every fake-citation interception, run on each change.

*Done when:* a prompt change, a skill edit or a tool revision that quietly breaks a scientific check fails the pipeline, not a user’s campaign.

**FR-12.2 Process-level benchmarks.** Run the public benchmark suites that grade the whole reasoning trajectory, not just the final answer. These consume the traces FR-5 produces.

*Tests first:* benchmark runs are pinned to a dataset version and a judge model, and the harness refuses to compare results across versions — one of these suites revised a dozen tasks and changed its default judge between releases, which makes cross-version comparison meaningless.

*Done when:* a score can be stated with its dataset version, judge, model, date and cost per task, and someone else can reproduce it.

**FR-12.3 Cost and latency reporting.** Every run reports what it spent, by model, by stage and by backend, read from the trace index.

*Done when:* a user can answer “what did last week’s campaign cost, and which model and which GPU ate it” without reading logs.

**FR-12.4 Release engineering.** Single static binaries for Linux, macOS and Windows, reproducible builds, signed releases, one-command install.

*Tests first:* the binary runs on a clean machine with no toolchain, no interpreter and no package manager; the container image starts and passes a smoke test; the build is byte-identical when rebuilt.

**FR-12.5 Documentation and a worked example.** A getting-started guide, a security page stating plainly what is and is not sandboxed, a model-routing page explaining the precedence order and how to override it, and one complete worked campaign from a target to a validated, simulated, statistically checked candidate set.

*Done when:* someone who did not build it can follow the example end to end on a free Colab GPU.

### The meta-harness, and what this plan does to keep it possible

A harness runs agents. A **meta-harness** generates and manages harnesses: given a new scientific domain, it produces the agent roles, tools, oracles, skills and evaluation suite for that domain, then measures how well they do and revises them. FR-9.5 is the first step. The full version adds three things.

1. **Domain packs as first-class objects.** A pack bundles agent definitions, tool servers, oracles, skills, licence classes and benchmarks for one field, installable and versionable. Drug discovery becomes the first pack rather than the hard-coded content of the program.
2. **Automatic oracle discovery.** Today a human reads a paper and writes the oracle. A meta-harness reads the methods sections, proposes the invariant, writes a failing test for it, and asks an expert to confirm — the same closed loop as the tool forge, applied to correctness rules rather than tools.
3. **Measured self-improvement.** Each pack carries its own benchmark, so a change to a prompt, skill or oracle can be scored against recorded trajectories before it ships, and a revision that makes things worse is rejected automatically.

**What keeps this reachable.** Nothing in FR-1 to FR-9 may hard-code anything specific to chemistry or pharmacology, and FR-5.8 keeps the trace schema readable across versions so a corpus of runs accumulates as usable evidence rather than as dead files.

**What is not promised.** A meta-harness that improves itself without human judgement is not on this roadmap. Every benchmark cited in the source material shows autonomous agents in this field landing between roughly 40% and 75% accuracy, failing most often on scientific judgement rather than execution. Expert sign-off stays in the loop.

## Engineering standards and the definition of done

### A milestone is done when all of these are true

- [ ] Tests were written first, and the suite passes with no network access
- [ ] Coverage of new logic is meaningful, not decorative — the error paths are covered, not only the happy path
- [ ] `cargo clippy -- -D warnings` and `cargo fmt --check` pass
- [ ] No `unsafe` block without a comment explaining why it is sound, and no `unwrap` or `expect` outside tests and startup
- [ ] Public functions and types have documentation comments; doc examples compile
- [ ] The crate’s dependency rules still hold — no upward imports
- [ ] Errors are typed and carry context; nothing is swallowed
- [ ] Anything new that can fail slowly emits a trace span
- [ ] A line in the changelog, written for a user rather than a committer
- [ ] A second pair of eyes reviewed it, human or agent

### Standing practices

**Small crates, clear boundaries.** Many small crates compile faster, parallelise better and make the layering rules enforceable. The slow compile-test loop is the main day-to-day cost of choosing Rust, and crate granularity is the main defence.

**Errors are values.** `thiserror` for libraries, `anyhow` at the top level. A tool failure the model should see and recover from is a successful call with an error payload; a protocol failure is a hard error. Confusing the two is a bug.

**Schemas are generated from types.** Tool input schemas and the trace schema are derived from the Rust structs. Schema and handler cannot drift apart, which is a documented, recurring failure in the Python systems the source material audits.

**Structured concurrency only.** Every task lives in an owned task set with a cancellation token that cascades to children. No detached background tasks, because they become invisible zombie agents. No lock held across an await point.

**Bounded channels everywhere.** Event channels have fixed capacity so a fast producer applies backpressure instead of consuming all memory.

**Observability is opt-in and redacted.** Tracing spans follow the standard conventions for AI workloads, prompts and tool arguments are redacted by default, and nothing is sent anywhere unless the user turns it on. This is distinct from FR-5: spans are for debugging the harness, traces are for evaluating the agent.

**Documentation lives beside the code.** An architecture decision record for each significant choice, in the repository, in plain language. Future-you is the main reader.

### Non-functional targets

| Property | Target | How it is checked |
| --- | --- | --- |
| Cold start to first token | Under 400 ms on a laptop, excluding model latency | Benchmark in CI, regression-gated |
| Event delivery | No dropped frames at 1,000 events per second | FR-11.1 test |
| Trace write overhead at `full` | Under 5% of turn wall time | Benchmark comparing `off` and `full` on a recorded run |
| Memory under a 200-turn session | Bounded; no growth proportional to history held in RAM | Soak test |
| Install | One command, no toolchain, no interpreter, no package manager | FR-12.4 clean-machine test |
| Offline operation | Full test suite passes with networking disabled at the OS level | CI job |

## Configuration reference

These shapes are normative. The Rust types are the source of truth and the published schemas are generated from them; the examples below show the intended surface.

### The model policy file

Merged from three locations in increasing precedence: user global, workspace, session. Each location uses the same schema, and a value set in a later one replaces — never merges into — the matching rule in an earlier one.

```toml
[defaults]
stage_fallback = "plan"          # stage used when a caller declares none
allow_downgrade = false          # global; a rule may override

[[rule]]
name         = "reasoning-heavy"
stage        = ["plan", "synthesis", "critique"]
require      = ["tools", "context>=200k"]
prefer       = "anthropic/claude-opus-5-5"
max_cost_per_mtok_out = 20.0

[[rule]]
name         = "structural"
stage        = ["structural"]
require      = ["vision", "tools"]
prefer       = "google/*"        # family pin: best qualifying member

[[rule]]
name         = "private-assays"
data_class   = ["proprietary"]
local_only   = true              # overrides even an explicit user pin (FR-3.6)
prefer       = "local/*"

[[rule]]
name         = "bulk-formatting"
stage        = ["format", "compaction"]
require      = ["tools"]
prefer       = "caps:cheapest"

[budget]
campaign_usd = 50.0
per_stage.plan_usd = 15.0
per_model."anthropic/claude-opus-5-5".usd = 20.0
include_subagents = true

[roles]
reviewer = { prefer = "openai/*", reason = "different family from the producer" }
```

**Rule matching.** A rule matches when every field it declares matches the request. More specific rules win; ties are broken by declaration order, and `rizy route validate` reports any rule that can never match.

### Activity recording config

```toml
[trace]
level          = "metadata"      # off | metadata | full | full+artifacts
root           = "~/.rizy/traces"
retain_days    = 90
retain_max_gb  = 20
redact         = ["api_key", "authorization", "password", "token"]
export_class   = "internal"      # highest data class an export may contain
```

### The step record

One JSONL line per step, large fields stored by hash. Abbreviated:

```json
{
  "schema": "rizy.trace/1",
  "step_id": "01JG7X...",
  "parent_step_id": "01JG7W...",
  "session_id": "...", "branch": "main",
  "agent": { "role": "medchem", "depth": 1 },
  "resolution": {
    "stage": "structural",
    "required": ["vision", "tools"],
    "winning_scope": "workspace_policy",
    "winning_rule": "structural",
    "considered": [
      { "scope": "per_call", "result": "unset" },
      { "scope": "session", "result": "unset" },
      { "scope": "role", "result": "unset" }
    ],
    "model": "google/gemini-...",
    "downgraded_from": null
  },
  "request": { "messages_hash": "blake3:...", "params": { "temperature": 1.0 } },
  "response": {
    "output_hash": "blake3:...",
    "reasoning": { "content_hash": "blake3:...", "signature": "<verbatim>", "opaque": true },
    "stop_reason": "tool_use"
  },
  "tools": [
    { "name": "dock_ligand", "args_hash": "blake3:...", "result_hash": "blake3:...",
      "sandbox_tier": "microvm", "exit": "ok", "ms": 48213 }
  ],
  "verdicts": [ { "oracle": "pose_validity", "pass": true, "version": "2.1" } ],
  "usage": { "in": 18422, "out": 912, "usd": 0.141 },
  "timing": { "first_token_ms": 820, "total_ms": 51003 },
  "data_class": "internal",
  "trace_level": "full"
}
```

**`signature` is stored verbatim and never replayed to another provider** (FR-5.3). **`considered` is what makes a routing decision auditable** — it records the scopes that were checked and found empty, so “why did it use that model?” is answerable from the record alone.

## Delivery plan

The phases are ordered so that stopping after any of them leaves something that works. One person cannot build all of this quickly; the ordering is the mitigation.

*Chart: Phases 0 to 7 are a usable harness on their own (11 phases by week, release gate marked)*

+ Cumulative weeks at the upper estimate; stopping after any phase leaves something that works
+ 0 · 8 · 16 · 24 · 32 · 40 · 48 · 56 · 64
+ week · credible public release
+ 0 Foundations · 2-3 wk
+ 1 Model layer · 3-4 wk
+ 2 Agent core · 4-5 wk
+ 3 Sessions and provenance · 4 wk
+ 4 Safety · 4-5 wk
+ 5 Compute fabric · 6-7 wk
+ 6 Tools and plugins · 5-6 wk
+ 7 Interfaces · 7-9 wk
+ 8 Subagents and teams · 5-6 wk
+ 9 Science layer · 10-14 wk
+ 10 Evaluation and release · 4-5 wk

| Phase | Goal | Exit criterion |
| --- | --- | --- |
| 0 Foundations | Make it impossible to write code that breaks the architecture, and easy to test code that talks to the outside world | An attempt to import the screen layer from the agent core fails to compile, with a message that explains why; `cargo test` passes with networking disabled |
| 1 Model layer | One interface every model speaks through, provable against recordings, with no agent logic in it | Two adapters with different wire formats pass the full conformance suite with no provider-specific branch above the adapter |
| 2 Agent core | The loop that turns a prompt into tool calls and results, with no screen, no files and no opinion about the tools | Every FR-1 test passes, including the twelve interruption points |
| 3 Sessions and provenance | Nothing lost, nothing silently rewritten, every number traceable | A final result walks back to its raw inputs; a killed process resumes into a history every provider accepts |
| 4 Safety | Close the hole both reference harnesses leave open | With the sandbox deliberately broken, every tool call fails rather than running unconfined |
| 5 Compute fabric | Submit a long GPU job and get a correct result back, wherever it ran | Moving a job from Colab to a cloud GPU is a one-line configuration change |
| 6 Tools and plugins | Four built-in tools and three safe ways to extend | A forged tool that reads environment variables for secrets is blocked before it runs |
| 7 Interfaces | Four ways to drive the same core | The same session opens in the terminal and the desktop app and behaves identically |
| 8 Subagents and teams | Many agents on one problem without collisions | Barriers, repair-loop caps and budgets are runtime checks that fail, not Markdown conventions |
| 9 Science layer | The actual drug-discovery work, as vertical slices | Each oracle has a test proving the wrong analysis is blocked |
| 10 Evaluation and release | Prove it is good, in public, with reproducible numbers | Someone who did not build it follows the worked example end to end on a free Colab GPU |

### Where the two new subsystems land

**FR-3 is built across phases 1 and 2 and finished in 7.** The capability descriptors and the resolution logic ship with the model layer; budget enforcement lands with the kernel; the pickers and the inherited-model display land with the interfaces. `route explain` ships in phase 1, because a resolution that cannot be explained is a resolution nobody will trust.

**FR-5 is built in phase 3 and used from phase 8 onward.** The trace store is built alongside sessions and provenance, because they share the content store and the index. It is not useful until there is something worth comparing, which is phase 8’s team evaluation and phase 10’s benchmarks — but it must exist earlier, because runs that happen before capture exists are lost as evidence.

### Parallelism, if more than one person is building

Phases 1 and 4 have no dependency on each other and can run concurrently. Phase 6 depends on phase 4 and must not start before it. Phase 9 is many independent slices and parallelises better than anything else in the plan.

## Risks and deferred decisions

| Risk | Why it is real | What is done about it |
| --- | --- | --- |
| Rust slows the work down | A production Rust agent ported to Python was reported at roughly 16 times less code with comparable benchmark results, because model latency dominates a single session | Keep crates small so compiles stay fast; keep the opt-in scripting lane for prototyping; revisit the decision in writing if unattended concurrency and sandboxing stop being the priorities |
| Scope is enormous | Three source papers describe a platform, not a project | Phases 0 to 7 produce a useful general harness on their own; the science layer is vertical slices, each shippable alone |
| Free Colab is not dependable | Runtimes are reclaimed and quota is not guaranteed | Treat preemption as normal: short chunks, checkpoint every chunk, resume automatically. Document that production work belongs on paid compute |
| The Colab REST API may never open up | It is beta and allowlist-only | The CLI path is supported; the API is an optional upgrade behind the same trait |
| Pure-Rust chemistry is young | The maintainers of the leading pure-Rust toolkit say the established C++ toolkit remains the default, and their own audit found force-field atom-typing failures on most of a test set | Use Rust only where it is validated — fast 2D work — and keep established engines in isolated workers for 3D. Validate against the reference toolkit on large sets, continuously |
| Upstream data sources change or vanish | One major drug database paused academic downloads for months; a patent API migration deactivated old keys | Every client sits behind an internal interface with recorded tests, so a change breaks one adapter and one test, not a campaign |
| A clever agent routes around a guardrail | It will try, because guardrails look like obstacles | Oracles are code in the result path. Each has a test proving the wrong analysis is blocked. Bypass attempts are logged and recorded in the trace |
| Security theatre | A sandbox that silently falls back to the host is worse than none, because it is believed | The fail-closed test in FR-6.1 is treated as the project’s most important test. The security page states exactly what is and is not contained |
| Benchmark numbers mislead | Scores move with dataset version and judge model, and the headline improvement in the source repositories was self-measured on a different runtime and never independently replicated | Always publish version, judge, model, date and cost alongside a score. Never inherit someone else’s figure as evidence |
| **Trace storage grows without bound** | At `full`, a long campaign writes megabytes per run, and the natural instinct is to keep everything | Content-addressed dedup, retention by age and size, pruning logged. The default level is `off`, and the docs state the disk cost of each level plainly |
| **Routing config becomes its own maintenance burden** | A policy language is a language, and languages grow | The rule schema is deliberately small, `route validate` reports dead rules, and `route explain` shares its code path with resolution so the two cannot drift |
| **A user pins a model and blames the harness for the result** | Overriding the router is allowed and sometimes wrong | The trace records which scope won and why, so a bad outcome can be attributed. The gate refuses rather than downgrading, so the failure is loud rather than silent |
| One person cannot build all of this | Honestly, they cannot build it quickly | The phases are ordered so stopping after any of them leaves something that works. Phase 7 is a credible public release on its own |

### Decisions deliberately deferred

- **Which exact models map to which stage by default.** The capability flags are the contract; the default mapping is configuration and will be set from measurement once FR-12.2 runs, not from current reputation.
- **Whether the desktop shell stays on the Rust-backed webview.** Decided on the FR-11.7 render-check data from real users, not in frustration.
- **Whether traces ever leave the machine.** There is no upload path, and adding one is a separate decision with its own consent design. Nothing in FR-5 assumes it.
- **The second domain pack.** Drug discovery is the first; a second one is what proves the core is really domain-neutral, and attempting it before phase 10 would be premature.

## Glossary

This plan mixes agent engineering with pharmaceutical science, so both vocabularies are defined.

**Harness** — the program around a language model: it sends prompts, runs the tools the model asks for, keeps history, and decides when to stop. The model is the engine; the harness is the rest of the car.

**Agent loop** — ask the model, run its tools, feed results back, repeat.

**Tool** — a function the model can call, with a declared input shape.

**Subagent** — a child agent given a narrow job and its own fresh context, so a long investigation does not flood the parent’s history.

**Stage** — a named point in the work where the right model differs: planning, critique, structural reasoning, bulk formatting.

**Capability flag** — something a model can do (tool calling, vision, a context size). The core asks for capabilities; the router turns them into a model.

**Thought signature** — a provider-issued token accompanying reasoning content, meaningful only to that provider. Stored verbatim in the trace, stripped from history sent to any other provider.

**Trajectory** — the recorded sequence of steps a run took: requests, reasoning, tool calls, results, verdicts. What an evaluator grades.

**Step** — one model request and everything that followed from it before the next request. The unit of the trace.

**MCP** — the standard way an agent connects to external tool servers, so a tool written once works in many harnesses.

**Skill** — a written playbook the agent loads on demand. Only a short header sits in context until the full procedure is needed.

**Fail-closed** — when a safety check cannot run, the action is refused. The opposite, fail-open, continues unprotected, which is the dangerous default.

**Sandbox** — a restricted environment where code runs without access to files, keys or network unless explicitly granted.

**Git worktree** — a second working copy of the same repository on its own branch, sharing one history. It lets parallel agents edit files without colliding.

**Content-addressed store** — files saved under the hash of their contents, so the same input always has the same name and corruption is detectable.

**Provenance** — the record of where a result came from: which tool, which version, which settings, which inputs, which model.

**Compaction** — summarising older conversation to stay inside the model’s context limit.

**Oracle** — here, a deterministic check that decides whether a scientific result is acceptable. Not a model, not a prompt — code.

**CADD (computer-aided drug design)** — designing and assessing drug candidates with software before touching a laboratory.

**Docking** — predicting how a small molecule sits in a protein’s binding pocket, and scoring how well it fits.

**Pose** — one predicted position and shape of the molecule in that pocket.

**Molecular dynamics** — simulating the movement of atoms over time to see whether a predicted arrangement holds together. The expensive part of this project.

**Equilibration** — letting a simulated system settle to a realistic temperature and pressure before measurements begin. Skipping it produces confident nonsense.

**Checkpoint** — a saved snapshot a simulation can restart from, which is what makes interruptible compute usable.

**ADMET** — absorption, distribution, metabolism, excretion and toxicity: whether a molecule behaves like a usable drug in a body.

**Pharmacovigilance** — monitoring side effects of drugs already on the market.

**Retracted paper** — a published study formally withdrawn. Most retracted papers still have working links, which is why citation checks must consult retraction records rather than whether a link loads.
