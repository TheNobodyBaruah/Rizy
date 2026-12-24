# 7. Traces and replay

Date: 2026-12-23

## Status

Accepted. Builds on [0005](0005-agent-core.md) and [0006](0006-sessions-and-storage.md).

## Context

FR-5 asks for a record of what every model did that is good enough to judge a change to the
harness by. Such a record is worth only as much as it is complete, and it holds the most
sensitive things there are: prompts, results, and whatever was pasted into them.

## Decision

**The agent records directly.** It calls a `Tracer` itself. The event channel may drop events when
its reader is slow, so a recorder that listened to it would have gaps. If a step cannot be
recorded, its request is not sent, or the run ends after it. The conversation stays whole.

**The level is part of the type.** Everything that quotes the conversation, error messages
included, is in one optional field of a step, `content`. The writer refuses a step that has it at
`metadata` or lacks it at `full`. That is why the record is nested differently from the example in
the requirements, which puts hashes next to counts. A tool's name counts as content until a real
tool of that name has started, because until then it is only something the model wrote.

**A step begins and ends in the file.** A short line is written before the request, and the step
itself when it is over. A beginning without an end is a step that a crash cut off. A step stays in
the segment, and at the level, that it began with.

**Traces have a content store of their own.** They are deleted after a while. Artefacts and their
provenance are not. Content is deleted once no remaining step refers to it, and never while a step
is being recorded, since content is stored before the step that refers to it.

**Text is scrubbed before it is hashed.** Signatures are not touched, because they would be
worthless afterwards. Scrubbing twice changes nothing, which replays rely on.

**The user's own settings decide.** A project's settings can lower the level and nothing else. A
cloned repository must not be able to start recording, or change where records go or what may leave.
Data without a class counts as proprietary in an export.

**The index holds nothing of its own.** It is read from the files, only the new part each time, and
can be deleted at any moment. Verdicts are in a separate file per session and never change a step.

**`verify` runs the real agent loop.** It gets the recorded answers from a provider that plays them
back, and is recorded in turn; the two traces are compared. Because both are scrubbed alike,
credentials do not show up as differences. Tools do not run: their arguments are checked, and the
recorded result is returned. So this proves that the harness is unchanged, not that the tools are.
Steps that were cancelled or failed depend on timing, so they are left out and listed, and the next
one starts from the recorded conversation.

**`rerun` repeats prompts, not steps.** Another model takes other steps, so what the user said while
the agent worked is said after it is done. Tools do run.

**`fork` makes an ordinary session.** The new file says where it comes from even if recording is
off. Keeping the reasoning ties it to the model that signed it, and another model is refused before
anything is written or sent. Without the reasoning, any model can go on.

**Replays are as careful as the most sensitive moment of the session.** `rerun` and `fork` take the
highest data class that any recorded step had, also a later one, as branches do (ADR 0006).

**A signature is there, or the provider sent none.** The field `signature.state` says which, and
with `encrypted` it stands for the `reasoning_opaque` flag of FR-2.2. There is no third state for a
dropped one, because the trace never drops any. What is left out of a request (FR-2.5) is still
recorded in it.

**The format is published.** `docs/schemas/` has JSON Schemas made from the types, for the lines
and for the messages and tools in the content store. A test fails if a type no longer matches,
and CI fails if a published file is changed. A new version needs new files, a fixture and a reader
for the old ones.

## Consequences

- The user's settings are read by a function that nothing calls yet. The command line comes with a
  later phase, and so do commands for grading, export and pruning.
- Oracle verdicts have a place in the format, but nothing fills them yet. `verify` compares them
  already. Approvals are filled in for jobs ([0009](0009-jobs.md)).
- The only sampling parameter is the output limit, as in requests (ADR 0003).
- Pruning waits two seconds for steps to end and then reports that recording is under way. It is
  best run before a session starts.
- An image is stored as it was sent. Credentials that are visible in a picture stay in it.
- Scrubbing finds known kinds of keys and values of fields with known names. A secret in plain prose
  is not recognised.
- A step that cannot be recorded because the disk is full has a beginning and no end, as after a
  crash.
- With recording on, going back to an earlier point adds an entry to the session file that names
  the new branch.
- An export of 10,000 steps needs about 4 MB more than one of 1,000. Holding the steps would take
  24 MB. A test keeps it that way.
- Exports hold numbers and names, no content.
