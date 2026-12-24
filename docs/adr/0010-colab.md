# 10. Google Colab

Date: 2026-12-24

## Status

Accepted for computers without a graphics card (FR-7.4). Builds on [0008](0008-sandboxes.md) and
[0009](0009-jobs.md). Jobs with a graphics card are built, but have never run on a real one.

**Free Colab is for exploration and teaching. A production campaign belongs on paid compute.** Google can take
a computer back at any time, limits free use without saying how, and does not say whether unattended use of its
program is welcome.

## Context

Colab gives out computers for free, with an official command line program, `colab`. We do not own that computer,
its programs run as root beside keys of the notebook, and we reach it only through that program. Two trials with
the user's account showed what is possible:

- A program there goes on when the local one ends, and files can be fetched while it runs.
- No kind of network namespace is allowed. A filter for system calls (seccomp) is.
- Transfers reach about 0.8 MB per second with four at a time. Files above 4 MB often get stuck.

## Decision

**Each launch gets a computer of its own,** which is given back afterwards. It starts in a few seconds, and nothing of
one job can be left for another.

**A worker runs the job there** (`src/colab/worker.py`). It enforces the limits for time and memory itself, because
Rizy may be closed. It keeps its status, the log and the outputs in files, which Rizy fetches. It counts up as long
as it lives. If it is silent for five minutes, the computer is given back and the chunk starts again. It
waits an hour with finished results, and then gives the computer back by itself, so that a forgotten one does
not cost money.

**The program has no network and no rights** (`src/colab/cut.py`). It runs as a user that owns nothing else, with a
filter that refuses every new socket and all ways to reach into other programs. No child can take it off. The
filter is tried out before the program starts, and without it nothing runs. The program sees none of the notebook's
variables.

**What a model submits is refused** unless the user allows it for Colab (`takes_untrusted`). On this computer such a
program gets a virtual machine without rights to anything. On Colab it also has a machine to itself, but between it
and the internet there are only the filter and the missing rights.

**Hardware is compared, not assumed.** Colab says which graphics card a new computer has. If it is another one, the
computer is given back and the job fails with both names. The card is also tried behind the filter, because many
programs would quietly take the processor instead.

**A computer is never forgotten, and one that is not ours is never stopped.**

- The number of a launch is written down before a computer is asked for. An older number is refused.
- `colab new` holds the job's lock itself. If Rizy is killed, nobody touches the job until the program is done. It also
  has a process group of its own, so Ctrl-C does not reach it.
- Colab's own name of the computer is saved at once, and only that name is used to stop it.
- A launch counts as lost only if Colab answered and does not list the computer. A failed or unknown answer means
  "not at the moment".
- If the computer cannot be identified after an interrupted start, the log tells the user to look. It could be their
  notebook.

**Price.** Without paid units a job is free. Rizy asks for the balance before each start. With paid units nobody can say
what a job will cost, so the user is asked ([0009](0009-jobs.md)).

**Refusals are no failures.** If Colab has no computer, the job waits, its status says why and what helps, and no
approved start is used up. All starts that come to nothing are repeated with growing pauses, up to 15 minutes.

**Files travel in parts of 2 MB,** four at a time. Inputs are checked with SHA-256 there and outputs here. Damaged or
missing parts are fetched again.

**The user signs in with `colab`, not with Rizy.** The sign-in stays in the keyring of the system. If it is missing, the job
says so and waits. Rizy never sees it, and passes on nothing of what the program prints that looks like an address
or a key.

**Only version 0.8.1 of the program is used,** because Rizy has to understand its answers. Only the commands `version`,
`usage`, `sessions`, `new`, `exec`, `upload`, `download` and `stop` are used: Google does not allow remote shells on
free computers. Each job has its own list of sessions.

## How it is tested

`tests/common/colab.py` pretends to be the program and the service. The real worker and the real filter run in it, but
without the change of user, which needs root. Colab passes the same parity suite as the other backends.

`the_real_colab_does_the_same` runs on the real service and records what it says. Only the user can start it. The
recording, without names and keys, is in `tests/fixtures/colab.jsonl`, and a test compares the pretend program with
it. It includes the refusals for a second computer and when Colab had none left. The answer for an unavailable card was copied
from the program's source. Nobody has seen it for real.

On the real computers, two runs showed that a program runs without rights, opens no connections, reads neither
the worker's files nor what other programs know, and that what it leaves behind is stopped.
Not shown yet: a chunk that is interrupted halfway and repeated. In the first run the test was too late for that, and in
the second one Colab had no computer left.

## Consequences

- A free account got one computer at a time. Other jobs wait for it, and nothing is lost.
- If Rizy stays closed for more than an hour after a chunk has ended, that chunk is computed again.
- Each chunk costs a new computer and takes about half a minute besides its work. Chunks should be long.
- At most 2 processors, 12 GB of memory, 12 hours for each chunk, 256 MB for all inputs and for each output.
- Whoever has the user's account or controls Colab can see the data. The user has allowed all data there for now,
  also what is proprietary or not classified. `takes_private` takes that back. The audit log holds the class for each start.
- A program that opens local sockets fails, for example some ways of using several processes. Python's
  `multiprocessing` and NumPy worked in the trial.
- The filter knows only x86-64 processors.
- In WSL, a keyring has to be started first. Without one, `colab` asks for a new sign-in each time.
- A small file with the last number stays for each job.
- The endpoints of the computers and a short-lived key are in a folder that only the user can open.
