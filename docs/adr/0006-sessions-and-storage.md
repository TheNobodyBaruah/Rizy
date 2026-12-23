# 6. Sessions, repair and the stores

Date: 2026-12-23

## Status

Accepted. Builds on [0005](0005-agent-core.md).

## Context

FR-4 asks that nothing be lost, nothing be silently rewritten, and every number be traceable to
the run that produced it. A conversation must survive the process being killed at any moment, and
must come back in a state every provider accepts. Scientific files are far too large for the
conversation, and analytical queries over them must not fight each other for a lock.

The agent core already existed and kept its conversation in memory, announcing what it did
through an event channel that a slow reader may miss (ADR 0005).

## Decision

**The agent writes to the file itself, before it acts.** A record is written and flushed before
the thing it describes happens: the prompt before the request, the answer before its tools start,
each tool's start before it runs. If the file cannot be written, the run ends and no further tool starts. The event channel is for watching, not for storing: it is
allowed to drop events, and a recorder built on it would lose them.

**Each tool's start and finish are their own records.** After a kill, a tool that has no start
never ran, and one that started but has no result has unknown effects. These say different things
to the model, and the difference decides whether work can simply be redone. No tool is ever run
again automatically.

**Sessions are a tree of lines that are only ever added** (`harness-store::Session`). It is
generic over what it stores, because this crate may not know what a message is. One process holds
an exclusive lock on the file. A line that cannot be read is skipped and reported; the file is
never rewritten, not even to remove a half-written last line, which is instead completed with a
line break before the next record. Opening at an earlier point starts a branch, and the branch
that was worked on last is what opens next.

**A repair only appends.** Calls at the end that lack a result get an error result each. Anything else, such as misplaced or duplicate results, is mended by one `Repaired` record holding the conversation from the first changed message on, so that repair either happened or did not. Its place in the file is after the old branch rather than beside it, so that the data class and the chosen model carry over. Reading the file replays the
records, so an old line is never reinterpreted. Repairing twice adds nothing the second time.

**Reasoning signatures are dropped from what is sent when their past changes**: after a repair,
after compaction, and when the instructions or tools differ from the stored ones. They stay in
the record, because they are evidence of what the model did (FR-5.3). The instructions and tools
are therefore stored with the session.

**Context size comes from the provider's own count,** plus an estimate for the messages that came
after it. An answer that broke off or failed is not counted. A session remembers the last count,
so a restart does not fall back to guessing.

**The summary request goes through the router and the ledger,** under the session's data class
and the stage `compaction`, so protected data cannot reach a cloud model by this route. The older half is summarised. The cut never separates a call from its results, and a prompt without an answer always stays. Tool results the model has not seen yet stay too, unless the conversation no longer fits; the summary then says so. Files the agent read or changed are kept as data and added to every
summary, so they survive any number of compactions. If the summary fails, the conversation stays
as it was and `CompactionFailed` says why.

**Traces get their own content store under the trace root** (FR-5.4, built next). The store's
code is shared, the directory is not: pruning old traces must not delete what provenance needs.

**Large files are addressed by their hash** (`ContentStore`), written to a temporary file and
moved into place in one step, so a reader never sees half of one. Reading verifies the hash.

**Analytics are columnar files in that store, read by an engine in this process** (DataFusion over
Parquet). This is the design FR-4.5 demands: a shared mutable analytics database takes a
process-level lock and refuses a second opener, even for reading. Immutable files take no lock at
all. A query may name only the tables its caller registered, and cannot create, change or export
anything, so a query may come from a model.

**Live state is one SQLite database in write-ahead mode** (`Database`): jobs, the audit log and
the candidate ledger. Triggers stop the audit log from being changed or deleted by mistake; they do not stop someone who has the file and wants to. Signatures show such changes ([0008](0008-sandboxes.md)).
Work is claimed with a lease that runs out, so a process that dies loses its claim and the next
one resumes from the last checkpoint; a late holder's writes are refused. Opening checks that
write-ahead mode really took effect and refuses otherwise, since some network file systems cannot
provide it.

**A candidate is claimed before any compute runs,** in one step with looking it up, so two agents
cannot both evaluate the same structure. The key is a standard InChIKey, because other notations
write one structure many ways. Novelty is checked through a trait: a database that cannot answer
leaves the result `Unknown`, never "new".

**Provenance is one small file per record, named by the record's own hash** (`Manifest`). Git
merges two branches by keeping both sides' files, with no conflict. A record names its parents by
their record, not merely by content, so a result walks back to raw inputs; an artefact whose parent has no record is refused at write time. Tools hand over what they made; the agent itself adds the model and the turn, so a tool cannot misstate them, and tells the model the record's identifier. A call whose result cannot be recorded fails.

## Consequences

- A session is as durable as `fsync` on its file system. On a crash the last record may be
  half-written, which the reader handles.
- Writing twice per tool call costs a little; it is what makes recovery honest.
- Spending is still only in memory (ADR 0005). Persisting it is a later task; the database now
  has somewhere to put it.
- Queued messages are not stored, so a kill loses what was queued but not delivered. They are the
  user's own words and can be typed again; storing them would mean recording work the agent has
  not accepted.
- The columnar engine is a large dependency: about two minutes of a clean build here. With its
  debugging information every test program was almost 1 GB, a dozen of which are linked at
  once, so the workspace leaves that out for third-party code (70 MB each now) and builds with
  at most 6 jobs. That is meant for laptops with 8 GB of memory.
- SQLite is bundled, so the harness does not depend on what is installed.
- Content is hashed whenever it is read, which costs a pass over large files.
- Lowering a session's data class is recorded in the session file. FR-3.6 also wants it in the
  audit log; the command that offers it to the user will write both.
- No summary or model choice for a summary is shown to the user yet, only that the conversation
  was shortened. The trace adds the rest.
- Real databases of known structures, and computing an InChIKey from a structure, come with
  FR-10.
- The stores and sessions were also tested on a Windows drive under WSL (`/mnt/c`). Everything
  worked except keeping files private to their owner, which WSL ignores there, and writing is much
  slower. Interfaces should therefore keep sessions, traces and the database under `~/.rizy` by
  default. The manifest belongs in the project, where git can track it.
- A session's data class is the last one set anywhere in the file, not on the current branch, so
  going back to an earlier point does not lower it.
