#!/usr/bin/python3 -IS
"""Pretends to be the `colab` program, version 0.8.1, and the service behind it.

What it prints is what the real one prints (see docs/adr/0010-colab.md). Its computers are folders
in `world`, beside this file, and their kernels are ordinary programs. Files in `world` change how it
behaves:

    balance      paid units (0.00)          signed_in    without it, every command asks for a code
    refuse       the start fails this way   gives        the graphics card it gives instead
    offline      nothing can be reached     damage       this many downloads of results are damaged
    dies         `new` dies after the computer exists, before it is written down
    strangers    computers that somebody else started
    listed_late  so many times, `sessions` does not know new computers yet
    forgets      so many commands do not find the sign-in, although it is there
    card_works   the graphics card can be used
"""

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(sys.argv[0]))
WORLD = f"{HERE}/world"
ADDRESS = "https://8080-ENDPOINT-b.example.colab.dev/api?authuser=0&colab-runtime-proxy-token=SECRET123&content=1"


def knob(name, usual=None):
    try:
        with open(f"{WORLD}/{name}") as file:
            return file.read().strip()
    except FileNotFoundError:
        return usual


def fail(text, code=1, where=sys.stdout):
    print(text, file=where, flush=True)
    sys.exit(code)


def processes():
    parents = {}
    for one in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{one}/stat") as file:
                parents[int(one)] = int(file.read().rsplit(")", 1)[1].split()[1])
        except OSError:
            pass
    return parents


def end(endpoint):
    """Takes a computer away with all that runs on it."""
    folder = f"{WORLD}/computers/{endpoint}"
    try:
        with open(f"{folder}/kernel") as file:
            wanted = {int(file.read())}
    except (OSError, ValueError):
        wanted = set()
    parents, size = processes(), -1
    while len(wanted) != size:
        size = len(wanted)
        wanted |= {one for one, parent in parents.items() if parent in wanted}
    for one in wanted:
        try:
            os.kill(one, signal.SIGKILL)
        except OSError:
            pass
    shutil.rmtree(folder, ignore_errors=True)


def computers():
    found = {}
    for name in sorted(os.listdir(f"{WORLD}/computers")):
        hardware = knob(f"computers/{name}/hardware")
        if hardware:
            found[name] = hardware
    return found


class Sessions:
    def __init__(self, path):
        self.path = path

    def all(self):
        try:
            with open(self.path) as file:
                return json.load(file)
        except (OSError, ValueError):
            return {}

    def save(self, sessions):
        with open(f"{self.path}.{os.getpid()}", "w") as file:
            json.dump(sessions, file)
        os.replace(file.name, self.path)

    def find(self, name):
        endpoint = self.all().get(name, {}).get("endpoint")
        if endpoint not in computers():
            fail(f"[colab] Session '{name}' not found.")
        return endpoint


def main():
    args = sys.argv[1:]
    with open(f"{WORLD}/calls", "a") as file:
        file.write(json.dumps({"args": args, "env": sorted(os.environ), "stdin": os.isatty(0), "leads": os.getpgrp() == os.getpid()}) + "\n")
    path = "/nonexistent"
    if args[0] == "--config":
        path, args = args[1], args[2:]
    sessions = Sessions(path)
    command, args = args[0], args[1:]
    if command == "version":
        fail(f"Version: {knob('version', '0.8.1')}", 0)
    if command == "end-all":
        for one in os.listdir(f"{WORLD}/computers"):
            end(one)
        return
    forgets = int(knob("forgets", 0))
    if forgets and command != "version":
        with open(f"{WORLD}/forgets", "w") as file:
            file.write(str(forgets - 1))
    if knob("signed_in") is None or forgets:
        if forgets:
            print("Warning: Could not read the OAuth token from the OS keyring (Item does not exist!).", file=sys.stderr)
        print("\nTo authorize colab-cli, visit this URL in any browser:\n", file=sys.stderr)
        print("  https://accounts.example/o/oauth2/auth?client_id=1&state=SECRET123\n", file=sys.stderr)
        print("After approving, Google will display an authorization code.", file=sys.stderr)
        sys.stderr.flush()
        try:
            input("Enter the authorization code: ")
        except EOFError as error:
            sys.stdout.flush()
            fail(f"[colab] Warning: failed to fetch compute-unit info: {error}", where=sys.stderr)
    if knob("offline") is not None:
        fail(f"[colab] Download failed: HTTPSConnectionPool(host='x.colab.dev', port=443): Max retries exceeded with url: {ADDRESS} (Caused by Network is unreachable)")
    if command == "usage":
        print(f"Current balance: {knob('balance', '0.00')} compute units")
        print(f"Usage rate: 0.00/hr\nActive assignments: {len(computers())}")
    elif command == "sessions":
        strangers = [f"[?] stranger-{n} | Hardware: CPU | Shape: Standard | Variant: DEFAULT" for n in range(int(knob("strangers", 0)))]
        names = {one["endpoint"]: name for name, one in sessions.all().items()}
        found = computers()
        if late := int(knob("listed_late", 0)):
            with open(f"{WORLD}/listed_late", "w") as file:
                file.write(str(late - 1))
            found = {}
        left = {name: one for name, one in sessions.all().items() if one["endpoint"] in found}
        if pruned := len(names) - len(left):
            print(f"[colab] Pruned {pruned} stale local session(s).")
        sessions.save(left)
        if not found and not strangers:
            print("[colab] No active sessions found on server.")
        for endpoint, hardware in found.items():
            print(f"[{names.get(endpoint, '?')}] {endpoint} | Hardware: {hardware} | Shape: Standard | Variant: DEFAULT")
        for stranger in strangers:
            print(stranger)
    elif command == "new":
        name, hardware = args[1], (args[3] if len(args) > 2 else "CPU")
        print(f"[colab] Creating session '{name}'...", flush=True)
        refuse = knob("refuse")
        if refuse == "quota":
            fail("[colab] Allocation refused (precondition failed). This can mean too many active sessions, or a temporary usage or capacity limit for the requested runtime. Run `colab stop` to free up a session, wait and retry, or try a different accelerator.", where=sys.stderr)
        if refuse == "gpu" and hardware != "CPU":
            fail(f"[colab] Backend rejected accelerator '{hardware}'. You may not have quota or entitlement for this accelerator on your account. Try a different one (e.g. --gpu T4) or omit --gpu/--tpu for a CPU runtime.", where=sys.stderr)
        if refuse == "503":
            fail(f"[colab] Backend returned HTTP 503 while allocating {hardware}. If this is a newly entitled or first-time Colab account, open https://colab.research.google.com/ once in a browser to accept the Colab Terms of Service. Otherwise, capacity for this runtime may be temporarily unavailable; wait and retry, try another accelerator, or check `colab sessions`.", where=sys.stderr)
        time.sleep(float(knob("slow_new", 0)))
        endpoint = f"m-s-{os.getpid()}-{time.monotonic_ns()}"
        os.makedirs(f"{WORLD}/computers/{endpoint}/content")
        with open(f"{WORLD}/computers/{endpoint}/hardware", "w") as file:
            file.write(knob("gives", hardware))
        if knob("dies") is not None:
            os.remove(f"{WORLD}/dies")
            os.kill(os.getpid(), signal.SIGKILL)
        sessions.save(sessions.all() | {name: {"name": name, "token": "SECRET123", "endpoint": endpoint}})
        print("[colab] Session READY.")
    elif command == "stop":
        wanted = args[1]
        endpoint = sessions.all().get(wanted, {}).get("endpoint", wanted)
        if endpoint not in computers():
            fail(f"[colab] Session '{wanted}' not found.", where=sys.stderr)
        end(endpoint)
        print(f"[colab] Stopping session '{wanted}'...\n[colab] Session terminated.")
    elif command == "upload":
        folder = f"{WORLD}/computers/{sessions.find(args[1])}"
        try:
            with open(args[2], "rb") as file:
                content = file.read()
            if knob("damage_upload") is not None and "-in." in args[3]:
                content = bytes([content[0] ^ 1]) + content[1:]
            with open(folder + args[3], "wb") as file:
                file.write(content)
        except OSError:
            fail(f"[colab] Upload failed: 500 Server Error: Internal Server Error for url: {ADDRESS}")
        print(f"[colab] Uploaded '{args[2]}' to '{args[3]}'")
    elif command == "download":
        folder = f"{WORLD}/computers/{sessions.find(args[1])}"
        try:
            with open(folder + args[2], "rb") as file:
                content = file.read()
        except OSError:
            fail(f"[colab] Download failed: File or directory not found: {args[2]}")
        damage = int(knob("damage", 0))
        if damage and "/out." in args[2]:
            with open(f"{WORLD}/damage", "w") as file:
                file.write(str(damage - 1))
            content = content[:-1] + bytes([content[-1] ^ 1])
        with open(args[3], "wb") as file:
            file.write(content)
        print(f"[colab] Downloaded '{args[2]}' to '{args[3]}'")
    elif command == "exec":
        endpoint = sessions.find(args[1])
        if args[2:5] != ["--timeout", "0", "-f"]:
            fail("[colab] Error: Execution timed out")
        folder = f"{WORLD}/computers/{endpoint}"
        with open(args[5]) as file:
            code = file.read().replace("/content", f"{folder}/content")
        if knob("no_filter") is not None:
            cut = f"{folder}/content/rizy-cut.py"
            with open(cut) as file:
                broken = file.read().replace("set_filter = 38, 22", "set_filter = 38, 99")
            with open(cut, "w") as file:
                file.write(broken)
        if knob("card_works") is not None:
            code = re.sub(r"(?m)^PROBE = .*$", 'PROBE = "pass"', code)
        # A module that only exists on Colab.
        code = f"""
import sys, types
def unassign():
    import subprocess
    subprocess.Popen([{HERE!r} + "/colab", "stop", "-s", {endpoint!r}], start_new_session=True)
google = types.ModuleType("google"); colab = types.ModuleType("google.colab")
colab.runtime = types.SimpleNamespace(unassign=unassign); google.colab = colab
sys.modules |= {{"google": google, "google.colab": colab}}
""" + code
        with open(f"{folder}/code.py", "w") as file:
            file.write(code)
        environment = {"PATH": os.environ["PATH"], "RIZY_PRETEND": "1", "COLAB_JUPYTER_TOKEN": "SECRET123", "TBE_CREDS_ADDR": "SECRET123"}
        with open(f"{folder}/output", "w") as output:
            kernel = subprocess.Popen(["/usr/bin/python3", f"{folder}/code.py"], cwd=folder, env=environment, stdin=subprocess.DEVNULL, stdout=output, stderr=output, start_new_session=True)
        with open(f"{folder}/kernel", "w") as file:
            file.write(str(kernel.pid))
        kernel.wait()
        print(knob(f"computers/{endpoint}/output", ""))
    else:
        fail(f"No such command '{command}'.", 2)


main()
