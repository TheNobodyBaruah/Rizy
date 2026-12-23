"""Claude Code verification hooks. Usage: check.py edit|task|stop  (hook JSON on stdin)

edit  PostToolUse    format the edited .rs file; report syntax errors
task  TaskCompleted  clippy + tests for the crates with uncommitted changes
stop  Stop           fmt, clippy and tests for the whole workspace

Hooks run outside Claude Code's sandbox, and `cargo test` executes build scripts and
dependencies, so cargo runs in its own bubblewrap sandbox: no network, no credentials,
writes only to the target dir and the project, minus the READ_ONLY paths. If that sandbox can't start, the check
fails; it never falls back to the host.

Blocks are JSON on stdout, not exit code 2: Claude Code ignores exit 2 on Stop and
TaskCompleted when stderr contains "No such file", which failing Rust tests often print.
"""
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HOME = Path.home()
ROOT = Path(os.environ.get("CLAUDE_PROJECT_DIR") or os.getcwd()).resolve()
TARGET = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve()
STATE = TARGET / ".claude-check.json"
# All cargo runs share one deadline, below the 900 s hook timeout: a hook that times out
# does not block.
DEADLINE = time.monotonic() + float(os.environ.get("RIZY_CHECK_SECONDS", 840))
os.environ["PATH"] = f"{HOME}/.cargo/bin:{os.environ.get('PATH', '')}"

HIDDEN = [HOME / p for p in (
    ".ssh", ".aws", ".azure", ".gnupg", ".kube", ".docker", ".claude", ".config",
    ".netrc", ".npmrc", ".git-credentials", ".cargo/credentials.toml",
)] + [Path("/mnt/c/Users")]
# Data that git can't restore, and files that later run outside any sandbox.
READ_ONLY = [ROOT / p for p in (
    ".git", ".claude", "archive", "archive.zip", "drugbank_full_database.xml",
)]
UNREADABLE = [ROOT / p for p in (".env", ".env.local")]
SECRET_ENV = re.compile(r"KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|^WSL_INTEROP$", re.I)


def emit(**fields):
    print(json.dumps(fields))
    sys.exit(0)


def block(reason):
    emit(decision="block", reason=reason)


def sandboxed(cmd):
    if os.environ.get("CLAUDE_CODE_REMOTE") == "true":
        return cmd  # cloud session: already a disposable machine without local secrets
    if not shutil.which("bwrap"):
        block("bubblewrap is not installed, so checks cannot run. Ask the user to install it.")
    args = ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
            "--tmpfs", "/tmp", "--tmpfs", "/run"]
    for path in HIDDEN:
        real = path.resolve()
        if real.is_dir():
            args += ["--tmpfs", str(real)]
        elif real.exists():
            args += ["--ro-bind", "/dev/null", str(real)]
    # After the masks, so a project that lives under a masked path stays visible.
    for path in (ROOT, TARGET):
        args += ["--bind", str(path), str(path)]
    for path in READ_ONLY:
        args += ["--ro-bind-try", str(path), str(path)]
    for path in UNREADABLE:
        if path.exists():
            args += ["--ro-bind", "/dev/null", str(path)]
    return args + ["--unshare-net", "--unshare-pid", "--die-with-parent",
                   "--chdir", str(ROOT), "--"] + cmd


def cargo(*args):
    """Run cargo; block with the tail of its output if it fails."""
    env = {k: v for k, v in os.environ.items() if not SECRET_ENV.search(k)}
    env["CARGO_TERM_COLOR"] = "never"
    cmd = ["cargo", *args]
    with tempfile.TemporaryFile("w+", errors="replace") as out:
        proc = subprocess.Popen(sandboxed(cmd), cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            code = proc.wait(timeout=max(1, DEADLINE - time.monotonic()))
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
            code = "out of time"
        out.seek(0)
        text = out.read()
    if code == 0:
        return
    hint = ""
    if "--offline" in text or "offline mode" in text:
        hint = "\nChecks run without network. If a dependency is missing, run `cargo fetch`."
    save(failed=fingerprint())
    block(f"`{' '.join(cmd)}` failed ({code}):\n{text[-6000:]}{hint}")


def git(*args):
    out = subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True)
    if out.returncode:
        block(f"git {args[0]} failed: {out.stderr.strip()}")
    return [p for p in out.stdout.split("\0") if p]


def fingerprint():
    """Hash of everything that can affect a build or test (docs and Claude config can't)."""
    digest = hashlib.sha256()
    for name in sorted(set(git("ls-files", "-z", "-co", "--exclude-standard"))):
        if name.startswith(".claude/") or (name.endswith(".md") and "/" not in name):
            continue
        try:
            stat = (ROOT / name).stat()
        except OSError:
            continue
        digest.update(f"{name}\0{stat.st_size}\0{stat.st_mtime_ns}\n".encode())
    return digest.hexdigest()


def load():
    try:
        return json.loads(STATE.read_text())
    except (OSError, ValueError):
        return {}


def save(**fields):
    STATE.write_text(json.dumps({**load(), **fields}))


def changed_packages():
    """Package names with uncommitted changes, or None for the whole workspace."""
    names = set(git("ls-files", "-z", "-mo", "--exclude-standard"))
    has_head = subprocess.run(["git", "-C", str(ROOT), "rev-parse", "-q", "--verify", "HEAD"],
                              capture_output=True).returncode == 0
    names.update(git("diff", "-z", "--name-only", "--cached", *(["HEAD"] if has_head else [])))
    packages = set()
    for name in names:
        if name.startswith(".claude/") or (name.endswith(".md") and "/" not in name):
            continue
        folder = (ROOT / name).parent
        while folder != ROOT and not (folder / "Cargo.toml").exists():
            folder = folder.parent
        manifest = (folder / "Cargo.toml").read_text()
        match = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', manifest, re.M | re.S)
        if folder == ROOT or not match:
            return None
        packages.add(match[1])
    return sorted(packages)


def edit(data):
    path = Path((data.get("tool_input") or {}).get("file_path") or "")
    if path.suffix != ".rs" or not path.is_file():
        return
    source = path.read_bytes()
    # Through stdin, so rustfmt doesn't follow `mod` lines into other files.
    out = subprocess.run(["rustfmt", "--edition", "2024", "--emit", "stdout"],
                         input=source, capture_output=True, cwd=path.parent)
    if out.returncode:
        block(f"rustfmt could not parse {path}:\n{out.stderr.decode(errors='replace')[-3000:]}")
    if out.stdout != source:
        path.write_bytes(out.stdout)


def task(_):
    packages = changed_packages()
    if not packages and fingerprint() == load().get("passed"):
        return
    # Nothing uncommitted: the work may already be committed, so check everything.
    scope = ["--workspace"] if not packages else [a for p in packages for a in ("-p", p)]
    cargo("clippy", "--offline", *scope, "--all-targets", "--", "-D", "warnings")
    cargo("test", "--offline", *scope)


def stop(data):
    now, state = fingerprint(), load()
    if now == state.get("passed"):
        return
    if data.get("stop_hook_active") and now == state.get("failed"):
        emit(systemMessage="Stopping with failing checks: nothing changed since the last failure.")
    cargo("fmt", "--all", "--check", "--", "--color", "never")
    cargo("clippy", "--offline", "--workspace", "--all-targets", "--", "-D", "warnings")
    cargo("test", "--offline", "--workspace")
    save(passed=fingerprint(), failed=None)


if __name__ == "__main__":
    payload = json.load(sys.stdin)
    mode = sys.argv[1]
    if mode == "edit":
        edit(payload)
    elif (ROOT / "Cargo.toml").exists():
        TARGET.mkdir(parents=True, exist_ok=True)
        {"task": task, "stop": stop}[mode](payload)
