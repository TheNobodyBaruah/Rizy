"""Starts a job's program without rights and without any way to open a connection.

Colab allows no network namespaces, so a filter in the kernel refuses every new socket. It holds for
all children too, and nothing can take it away. Its only argument is a file for its eyes only.
"""

import ctypes
import json
import os
import socket
import struct
import subprocess
import sys


def drop_rights(user):
    os.setgroups([])
    os.setresgid(user, user, user)
    os.setresuid(user, user, user)


def cut_network():
    if os.uname().machine != "x86_64":
        raise OSError("this works only on x86-64 processors")

    def op(code, value, yes=0, no=0):
        return struct.pack("HBBI", code, yes, no, value)

    load, equal, at_least, answer = 0x20, 0x15, 0x35, 0x06
    kill, refuse, allow = 0x80000000, 0x00050001, 0x7FFF0000
    # Calls in the ways of other processors would have other numbers, so they end the program.
    rules = [op(load, 4), op(equal, 0xC000003E, 1, 0), op(answer, kill)]
    rules += [op(load, 0), op(at_least, 0x40000000, 0, 1), op(answer, kill)]
    # socket. io_uring_*, which opens sockets past this filter. ptrace, process_vm_*, pidfd_open,
    # pidfd_getfd, unshare, setns: ways to what other programs have.
    for number in (41, 425, 426, 427, 101, 310, 311, 434, 438, 272, 308):
        rules += [op(equal, number, 0, 1), op(answer, refuse)]
    rules.append(op(answer, allow))
    code = ctypes.create_string_buffer(b"".join(rules))
    program = struct.pack("HxxxxxxP", len(rules), ctypes.addressof(code))
    libc = ctypes.CDLL(None, use_errno=True)
    no_new_rights, set_filter = 38, 22
    if libc.prctl(no_new_rights, 1, 0, 0, 0) or libc.prctl(set_filter, 2, program, 0, 0):
        raise OSError(ctypes.get_errno(), "the filter was refused")
    # What was asked for is not enough. It has to be so.
    for kind in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX):
        try:
            socket.socket(kind, socket.SOCK_STREAM).close()
        except PermissionError:
            continue
        raise OSError("connections are still possible")


def main():
    with open(sys.argv[1]) as file:
        run = json.load(file)
    # Closes by itself when the program starts, so that the program cannot write to it.
    said = run["said"]
    os.set_inheritable(said, False)
    try:
        os.chdir(run["folder"])
        if run["user"] is not None:
            drop_rights(run["user"])
        cut_network()
    except Exception as error:
        os.write(said, f"its network cannot be cut off: {error}".encode()[:500])
        sys.exit(1)
    if run["probe"]:
        # Otherwise many programs would take the processor instead, and nobody would notice.
        command = [sys.executable, "-I", "-c", run["probe"]]
        if subprocess.run(command, env=run["env"], capture_output=True).returncode != 0:
            os.write(said, b"the graphics card cannot be used without network and rights")
            sys.exit(1)
    os.write(said, b"ready\n")
    try:
        # Only now: these variables come with the job and must not reach a program with rights.
        os.execvpe(run["program"], [run["program"], *run["args"]], run["env"])
    except (OSError, ValueError) as error:
        os.write(said, f"it cannot be started: {error}".encode()[:500])
        sys.exit(1)


main()
