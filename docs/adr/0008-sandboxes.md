# 8. Sandboxes

Date: 2026-12-24

## Status

Accepted for the process sandbox (FR-6.1, FR-6.3, FR-6.5), safe paths (FR-6.2), the network gate
(FR-6.6), project trust (FR-6.7) and virtual machines (FR-6.4, without graphics cards). Builds on [0001](0001-layering.md) and
[0005](0005-agent-core.md).

## Context

Programs that a model writes or picks must not read keys, see the whole disk or reach the network.
A sandbox that quietly gives up is worse than none, because people rely on it.

## Decision

**The core decides whether a call runs, not the tool.** Before each call it checks that the sandbox
starts, and writes the call to the audit log. If either fails, the tool is not started, whether it
needs the sandbox or not. An agent without a sandbox can call no tool at all.

**A tool cannot hide a failure.** Tools start programs only through `ToolContext::run`. The core
remembers if a program did not run, and the call then fails whatever the tool returns. After a call
has ended, its context starts nothing more. This binds tools that use the context; a built-in tool
is code of Rizy and could start a process directly, so that must be caught in review.

**The recorded tier is the one that was used:** `process` if a program was started, `in_process` if
the tool is only code of Rizy. When a call starts, the audit log names the tier that is available to
it. It names programs, but not their arguments, which can hold what a user pasted.

**`harness-ext` and `harness-sandbox` do not know each other.** Both use `Command` from
`harness-types`. The core connects them.

**Bubblewrap must say itself that the program ran.** An exit code cannot tell a sandbox that failed
from a program that failed. Bubblewrap reports the program's end through a file that the program
cannot reach. Without that report, the result is "the sandbox
cannot start", or, if the sandbox was killed, that nobody knows what the program did.

**A program sees a list of things, not the disk minus a list.** That is `/usr`, a few harmless files
from `/etc`, its own `/tmp`, and what it was granted. Inside a granted folder, credentials, `.env`
files, git hooks, sockets and Rizy's own settings are hidden, and `.git` cannot be changed. Folders
such as `/proc`, `/run`, `/tmp` and `~/.ssh` cannot be granted, and neither can the home folder as a
whole, because it holds the settings of programs that run outside, such as `.bashrc`.

**Windows drives cannot be granted.** Files are hidden by name, and on `/mnt/c` one file has several:
`.ENV` and `ENV~1` can both open `.env`. Only file systems that are known to have exact names are
allowed. A project that is to be worked on must be on the Linux disk.

**Its environment starts empty.** A command with a known kind of key in its variables,
arguments or input is refused.

**The user can turn credentials on,** one file or variable at a time, for all programs. Only the
user's own settings count. A file appears in the sandbox's home folder, where programs look for it,
and cannot be changed. It stays hidden in a granted project. If something is turned on but missing,
no tool runs, and the error says why. Values of variables are removed from output; that prevents
accidents, not theft.

**System calls are filtered.** Only local sockets can be opened. The network namespace alone is not
enough: under WSL we could open `AF_VSOCK`, which reaches Windows, and could start Windows programs
from a plain bubblewrap sandbox. The filter is written by hand, about twenty instructions, for x86-64
and 64-bit ARM. On other processors nothing runs.

**Two ways to limit memory.** With systemd, cgroups limit all processes of a program together.
Elsewhere each process is limited, as is their number.
Systemd is told not to replace `$` expressions in arguments, not to log the arguments, and not to stop
the sandbox when one process runs out of memory. By default it does all three. Both ways are limits, so changing from one to
the other is not a fallback to running unprotected.

**A command can ask for its own amount of memory,** up to `Limits::most_memory`, which the caller cannot change.
More is refused, not reduced. Since phase 5, output can also be followed while a program runs, without the known
credentials ([0009](0009-jobs.md)).

**Tools reach files through the core too,** with `ToolContext::open_file` and `replace_file`. The
kernel resolves each path inside the agent's folder, so nothing can be exchanged between a check and
the use. Private files are refused by their real name, not the one that was asked for. Files are
replaced in one step, and links are not written through. Refusals are in the audit log.

**What a sandbox shows was opened when it was checked.** Bubblewrap gets the open folder, not its
path.

**Trust is a consent, not a sandbox.** It decides whether Rizy uses the settings, prompts and code
that a project keeps in `.rizy`. It does not limit what trusted code can do; that is the sandbox's
job. The user sees names, kinds and sizes, and is asked. Without a terminal, the answer is no.
Consent covers the content of the files at that moment, and each file is compared again when it is
read. Code also needs an explicit flag each time, and a project's `providers.toml` is never used.
Anything unknown counts as code. Rizy's own folder is not a project, even in the home folder.

**The network is closed unless the user lists hosts.** Then the sandbox still has no network but its
own `127.0.0.1`. A helper, `rizy-way-out`, starts first in the sandbox, listens there, hands the
listening socket to Rizy and becomes the real program. So each gate serves exactly one sandbox, and
exit codes stay the program's own. If the helper does not report, only the helper ran, and the result
is "the sandbox cannot start".

**The gate checks every request, not only the tunnel.** The host must be in the list and be the same
in the tunnel and in the request, because many hosts share a server. Rizy looks up the address, refuses
any that is not on the public internet, such as the metadata service of a cloud, and connects to the
address that it checked. It does not follow redirects.

**Keys are swapped in at the gate.** The program gets a random placeholder, new for each run. The key
is put in only at its own hosts, and is removed from answers. See entries 11 and 12 in
`docs/prd-changes.md`.

**Each request is in the audit log before it is sent:** method, host and names of keys, but not the
path, which can hold secrets. If that fails, nothing is sent and the call fails. After 10,000 requests
of one program, no more are sent or recorded.

**The audit log is a chain of Ed25519 signatures.** Each covers its entry and the signature before
it. The first one also covers all entries from before the log was signed.

**The command says what it needs, and that decides the tier.** `untrusted` means a virtual machine and
`gpu` a sandbox for graphics cards. There is exactly one tier for each command. If its sandbox is
missing or broken, the command fails; it never moves to another tier. The check before each call covers
only the process sandbox, because starting a machine for calls that need none would be slow. The
audit log names the tier of each command. The trace has room for one per call, so it names the weakest
that was used.

**Untrusted programs get a virtual machine each,** run by Firecracker. A program would have to break
out of the Linux kernel in the machine and then out of Firecracker. Firecracker's own `jailer` needs
administrator rights, so Firecracker runs in bubblewrap instead, with our filter for system calls and
its own. It sees `/dev/kvm`, its three files and a folder with sockets.

**What a machine is made of has a checksum** in `machine-files.txt`: Firecracker, a Linux kernel and
Ubuntu's minimal image. They are checked when they are first used and again whenever their times
change. Rizy downloads nothing itself; `scripts/vm-files.sh` does. Its first program is part of Rizy.
`src/guest.rs` uses only the standard library, and the build script compiles it without any
libraries, because the machine has none when it starts.

**The machine is distrusted.** It talks to Rizy through one socket that is closed to others before the
program starts. Rizy limits the number and size of all messages and accepts them only in their order.
Exit codes count only after the whole answer has arrived.

**Files go in and out through the process sandbox,** as archives. `tar` sees there exactly what a
trusted program with the same command would see. So there is one set of rules for private files, and an
archive from a hostile machine can write only what was granted.

**The gate works for machines too.** In the machine, its first program listens on `127.0.0.1` and passes
connections on through the machine's socket.

**Every program has a time limit,** two minutes if the caller sets none. When it is over, or when the
call is cancelled, the whole sandbox is stopped.

## Consequences

- **Not contained by the process sandbox:** an attack on the kernel. It is for work that is trusted not
  to try that. Whoever calls it has to mark everything else as `untrusted`; nothing finds that out.
- **Programs with a graphics card do not run yet,** and the PRD's test for them is open.
- Machines need x86-64 and `/dev/kvm`. Its group can start virtual machines, and the user has to join it.
- The kernel comes from Firecracker's own tests. Nobody publishes a checksum for it, so ours is from
  our first download. All three files can disappear from their servers, and then need new versions.
  They also need new versions for security fixes, which nothing reminds us of.
- Firecracker is tested by its makers with other host kernels than the one of WSL.
- Two machines run at the same time; others wait. The wait does not count as the program's time.
- On Linux, building Rizy needs the C library in its static form, `libc.a`. Debian and Ubuntu install it
  with their C compiler; other systems have a package of its own for it.
- Files for a machine are held in memory, at most 256 MB each way.
- If Rizy is stopped or the call is cancelled while changes are copied back, only some of them may have arrived. If that fails, the
  call fails and says so.
- In a machine, a connection to the gate cannot be closed in one direction only. Usual HTTPS programs
  do not do that.
- The programs in the image are not those of the computer. Programs for chemistry need an image of their
  own later.
- Without cgroups, many processes together can use far more memory than the limit for one. Nothing
  records which of the two ways was used.
- Without cgroups, the limit is on address space. Programs that reserve much more than they use, such
  as Node, may then fail.
- Private files are looked for by name, six folders deep, and not in `target` or `node_modules`. One
  with an unusual name or place is visible if its folder is granted. A link to one is not followed.
- A folder that `core.hooksPath` names is only protected if it is called `.husky`.
- A program with write access can create a git repository with hooks, or move the folder around a
  nested one and put another in its place. In general, what a program wrote into a project is not to
  be trusted when it is later built or run outside.
- The granted folder and `.git` cannot be exchanged after the check, but the other private files in
  it are hidden by path. Another program that may write there could rename a folder in between, and
  a private file in it would then be visible.
- `open_file` and `replace_file` stay in the agent's folder. `Command::reads` and `writes` do not:
  they only refuse places that are off limits for everyone. A tool must not put a path from the
  model there unchecked.
- A second name (hard link) for a private file is not recognised.
- **An allowed host can receive everything the program can read.** The gate limits where data goes,
  not what is sent. List only hosts you would trust with the project.
- A program can also do with a key whatever the key allows at its host, though it never sees it.
- If a listed key is not set, or `rizy-way-out` is missing, every tool call is refused, also those that
  need no network.
- A host can repeat a key in another form, such as encoded or reversed. That is not recognised.
- An allowed name whose address is private, such as a server in the office, cannot be reached.
- `rizy-way-out` has to be shipped with Rizy. As a release is one program, `rizy` itself can take that
  part when the interfaces come in phase 7.
- Bubblewrap must be 0.10 or newer. An older one stops with an error, and no tool runs.
- No command loads a project's prompts or code yet. The flag for code comes with FR-8.
- A Linux file system can be set to ignore case for single folders. That is not noticed.
- No command reads the settings for credentials and the network yet. That comes with the interfaces in phase 7.
- Each tool call costs one start of an empty sandbox.
- The tests of machines need `/dev/kvm`, which the hooks hide. They are marked as ignored, run in CI, and
  must be run by hand after every change:
  `cargo test -p harness-sandbox --test machine -- --include-ignored`.
- The other tests need bubblewrap and fail without it. Six are marked as ignored, because they need cgroups,
  Windows or the internet, which the hooks or CI do not have. With `RIZY_TEST_CGROUPS=1` the others use cgroups too.
  Run them that way after every change to the sandbox: the hooks once missed a serious mistake there. They must be run by hand.
