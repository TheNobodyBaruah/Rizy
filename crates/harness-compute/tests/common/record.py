#!/usr/bin/python3 -IS
"""Stands in for the real `colab` program, passes everything on, and writes down what it said.

Beside it, the file `real` holds the path of the real one. Names of computers, keys and addresses do not
get into the recording.
"""

import json
import os
import re
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(sys.argv[0]))


def scrub(text, folder):
    text = re.sub(r"https?://\S+", "ADDRESS", text)
    text = re.sub(r"\S*colab\.dev\S*", "ADDRESS", text)
    text = re.sub(r"(?i)\S*(token|authuser|code=)\S*", "SECRET", text)
    text = re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "EMAIL", text)
    text = re.sub(r"(?m)^(\[[^\]\n]*\]) \S+ \| Hardware", r"\1 ENDPOINT | Hardware", text)
    text = re.sub(r"\b(?:m|gpu|tpu)-[a-z0-9-]*-[a-z0-9]{6,}\b", "ENDPOINT", text)
    text = re.sub(r"rizy-[0-9A-HJKMNP-TV-Z]{26}", "rizy-JOB", text)
    return text.replace(folder, "FOLDER").replace(HERE, "HERE").replace(os.path.expanduser("~"), "HOME")


def main():
    with open(f"{HERE}/real") as file:
        real = file.read().strip()
    args = sys.argv[1:]
    # It is stopped before it ends, so there is nothing to write down.
    if "exec" in args:
        with open(f"{HERE}/recording", "a") as file:
            file.write(json.dumps({"args": ["exec"], "at": round(time.time(), 1)}) + "\n")
        os.execv(real, [real, *args])
    start = time.time()
    done = subprocess.run([real, *args], capture_output=True)
    sys.stdout.buffer.write(done.stdout)
    sys.stderr.buffer.write(done.stderr)
    folder = os.path.dirname(args[1]) if args[0] == "--config" else HERE
    out, err = (scrub(one.decode(errors="replace"), folder) for one in (done.stdout, done.stderr))
    args = [scrub(one, folder) for one in args[2 if args[0] == "--config" else 0 :]]
    if args[0] == "stop":
        args = ["stop", "-s", "ENDPOINT"]
    line = {"args": args, "exit": done.returncode, "at": round(start, 1), "seconds": round(time.time() - start, 1), "out": out, "err": err}
    with open(f"{HERE}/recording", "a") as file:
        file.write(json.dumps(line) + "\n")
    sys.stdout.flush()
    sys.exit(done.returncode)


main()
