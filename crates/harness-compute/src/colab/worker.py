"""Runs one launch of a job on a Colab computer. Rizy sends this to the notebook's kernel.

It goes on if the connection is lost. Rizy only reads files that this leaves in its own folder:
`status`, the log and the outputs in parts. The program cannot reach that folder.
"""

import hashlib
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import threading
import time

OWN = "/content/rizy"
JOB = "/content/rizy-job"
CUT = "/content/rizy-cut.py"
# Nobody has this number, so all that runs under it belongs to the job.
USER = 61234
LOG_PART = 256 << 10
LONGEST_LOG = 16 << 20
# Whether the graphics card can be used the way the program will use it.
PROBE = "import ctypes; card = ctypes.CDLL('libcuda.so.1'); number = ctypes.c_int(); assert card.cuInit(0) == 0 and card.cuDeviceGetCount(ctypes.byref(number)) == 0 and number.value > 0"
# With `RIZY_PRETEND`, a test runs this without rights on an ordinary computer.
PRETENDS = "RIZY_PRETEND" in os.environ


class Problem(Exception):
    """Why the job fails."""


class Worker:
    def __init__(self):
        os.makedirs(OWN, mode=0o700)
        with open(f"{OWN}-run") as file:
            self.run = json.load(file)
        # The program must not read it.
        os.remove(f"{OWN}-run")
        self.child = None
        self.lock = threading.Lock()
        self.said = {"phase": "running"}
        self.beat = 0
        self.saying = threading.Lock()
        self.length = 0
        self.tail = b""
        self.tell()
        threading.Thread(target=self.live, daemon=True).start()

    def tell(self, **more):
        with self.saying:
            self.said |= more
            self.beat += 1
            text = json.dumps({**self.said, "log": self.length, "beat": self.beat})
            with open(f"{OWN}/new", "w") as file:
                file.write(text)
            os.replace(f"{OWN}/new", f"{OWN}/status")

    def live(self):
        """Shows Rizy that this has not crashed."""
        while True:
            time.sleep(0.05 if PRETENDS else 2)
            self.tell()

    def prepare(self):
        shutil.rmtree(JOB, ignore_errors=True)
        for part in ("in", "out"):
            os.makedirs(f"{JOB}/{part}")
        for number, one in enumerate(self.run["inputs"]):
            path = f"{JOB}/in/{one['name']}"
            os.makedirs(os.path.dirname(path), exist_ok=True)
            digest = hashlib.sha256()
            with open(path, "wb") as file:
                for part in range(one["parts"]):
                    source = f"{OWN}-in.{number}.{part}"
                    with open(source, "rb") as content:
                        content = content.read()
                    digest.update(content)
                    file.write(content)
                    os.remove(source)
            if digest.hexdigest() != one["sha256"]:
                raise Problem(f"its input {one['name']!r} was damaged on the way")
            os.chmod(path, 0o444)
        # From here on the program could put a link in its place.
        self.place = os.open(JOB, os.O_RDONLY | os.O_DIRECTORY)
        if not PRETENDS:
            if os.getuid() != 0:
                raise Problem("Colab gives us no right to protect it")
            # Nobody but us may put something else in the place of our folders.
            os.chmod(os.path.dirname(JOB), 0o755)
            os.chmod(JOB, 0o700)
            for folder in (JOB, f"{JOB}/out"):
                os.chown(folder, USER, USER)

    def processes(self):
        """Everything that belongs to the job, with its memory."""
        found = {}
        for one in filter(str.isdigit, os.listdir("/proc")):
            try:
                with open(f"/proc/{one}/status") as file:
                    fields = dict(line.split(":", 1) for line in file if ":" in line)
                if PRETENDS:
                    with open(f"/proc/{one}/stat") as file:
                        belongs = self.child and int(file.read().rsplit(")", 1)[1].split()[3]) == self.child.pid
                else:
                    belongs = str(USER) in fields["Uid"].split()
                if belongs and fields["State"].split()[0] != "Z":
                    found[int(one)] = int(fields.get("VmRSS", "0 kB").split()[0]) << 10
            except (OSError, ValueError, LookupError):
                continue
        return found

    def stop(self):
        """Ends the program and all it has started, however it hides."""
        until = time.monotonic() + 20
        while left := self.processes():
            if time.monotonic() > until:
                raise Problem("its program cannot be stopped")
            for one in left:
                try:
                    os.kill(one, signal.SIGKILL)
                except OSError:
                    pass
            time.sleep(0.02)

    def write_log(self, content):
        with self.lock:
            while content:
                part, inside = divmod(self.length, LOG_PART)
                fits = content[: LOG_PART - inside]
                self.tail = (self.tail if inside else b"") + fits
                with open(f"{OWN}/log.new", "wb") as file:
                    file.write(self.tail)
                os.replace(f"{OWN}/log.new", f"{OWN}/log.{part}")
                self.length += len(fits)
                content = content[len(fits) :]

    def follow(self, pipe):
        room = LONGEST_LOG
        while content := os.read(pipe, 1 << 16):
            if room > 0:
                self.write_log(content[:room])
                if len(content) >= room:
                    self.write_log(b"\n[the rest of the log was left out]\n")
                # Many short lines would otherwise mean a new file for each.
                time.sleep(0.05)
            room -= len(content)
        os.close(pipe)

    def program(self):
        heard, said = os.pipe()
        log, output = os.pipe()
        order = {name: self.run[name] for name in ("program", "args")}
        # Nothing of what the notebook knows, such as its keys.
        order["env"] = {"HOME": JOB, "LANG": "C.UTF-8"}
        for name in ("PATH", "LD_LIBRARY_PATH"):
            if name in os.environ:
                order["env"][name] = os.environ[name]
        order["env"] |= self.run["env"]
        order |= {"user": None if PRETENDS else USER, "folder": JOB, "said": said}
        order["probe"] = PROBE if self.run["card"] else None
        with open(f"{OWN}/order", "w") as file:
            json.dump(order, file)
        self.child = subprocess.Popen(
            [sys.executable, "-I", CUT, f"{OWN}/order"],
            env={"PATH": os.environ["PATH"]},
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=output,
            pass_fds=[said],
            start_new_session=True,
        )
        os.close(said)
        os.close(output)
        reader = threading.Thread(target=self.follow, args=(log,), daemon=True)
        reader.start()
        with os.fdopen(heard, "rb") as heard:
            first = heard.readline().decode(errors="replace")
            if first != "ready\n":
                self.stop()
                raise Problem(f"it was not run: {first.strip()}")
            if fault := heard.read().decode(errors="replace"):
                raise Problem(fault)
        ending, until = None, time.monotonic() + self.run["seconds"]
        while self.child.poll() is None:
            if time.monotonic() >= until:
                ending = {"kind": "timed_out"}
                break
            if sum(self.processes().values()) > self.run["memory"]:
                ending = {"kind": "failed", "reason": f"it used more than {self.run['memory'] >> 20} MB of memory"}
                break
            time.sleep(0.05 if PRETENDS else 0.5)
        self.stop()
        code = self.child.wait()
        reader.join(20)
        if ending is None and code != 0:
            code = 128 - code if code < 0 else code
            ending = {"kind": "failed", "reason": f"the program ended with code {code}"}
        return ending

    def outputs(self):
        """Splits the outputs. The program chose what is there, so no link is followed."""
        found = []
        for number, name in enumerate(self.run["outputs"]):
            try:
                place = self.place
                *folders, last = f"out/{name}".split("/")
                for folder in folders:
                    place = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=place)
                source = os.open(last, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=place)
                what = os.fstat(source)
                if not stat.S_ISREG(what.st_mode):
                    raise OSError("it is not an ordinary file")
                if what.st_size > self.run["most_output"]:
                    raise OSError(f"it is larger than {self.run['most_output'] >> 20} MB")
            except OSError as error:
                raise Problem(f"its output {name!r} cannot be used: {error}".replace("'" + name + "'", json.dumps(name), 1))
            parts = []
            with os.fdopen(source, "rb") as source:
                while content := source.read(self.run["part"]):
                    with open(f"{OWN}/out.{number}.{len(parts)}", "wb") as file:
                        file.write(content)
                    parts.append(hashlib.sha256(content).hexdigest())
            found.append({"name": name, "parts": parts})
        return found

    def work(self):
        try:
            self.prepare()
            ending = self.program() or {"kind": "succeeded", "outputs": self.outputs()}
        except Problem as problem:
            ending = {"kind": "failed", "reason": str(problem)}
        except Exception as error:
            ending = {"kind": "failed", "reason": f"the worker failed: {error!r}"[:500]}
        self.tell(phase="ended", ending=ending)
        # An idle computer is taken back, with the results. But nobody should pay for a forgotten one.
        time.sleep(self.run["linger"])
        from google.colab import runtime

        runtime.unassign()


def rizy_worker():
    Worker().work()


rizy_worker()
