#!/usr/bin/env python3
"""A process whose main thread is under a seccomp filter and whose other thread is not.

From the M1 item 1 security review (finding 6, rv6_thread.py), used by tests/sandbox.rs.
Linux x86_64 only.

`before` (the default): the worker thread starts first. The main thread then sets no_new_privs and installs a
filter that refuses openat (EPERM), without SECCOMP_FILTER_FLAG_TSYNC, as a host does that
sandboxes itself after its toolkit started a thread. The main thread can no longer open a
file; the worker can, and its own status says Seccomp 0, NoNewPrivs 0.

`after`: the worker starts after the filter and inherits it: every thread is confined.
"""
import ctypes
import os
import struct
import sys
import threading

libc = ctypes.CDLL(None, use_errno=True)
ready = threading.Event()


def fields(path):
    out = {}
    with open(path) as status:
        for line in status:
            key, _, value = line.partition(":")
            if key in ("Seccomp", "NoNewPrivs"):
                out[key] = value.strip()
    return "Seccomp %s, NoNewPrivs %s" % (out.get("Seccomp"), out.get("NoNewPrivs"))


def worker():
    tid = threading.get_native_id()
    ready.wait()
    home = os.environ.get("HOME", "/")
    try:
        seen = len(os.listdir(home))
        reach = "lists %d entries of the home folder" % seen
    except OSError as error:
        reach = "home folder refused: %s" % error
    try:
        status = fields("/proc/self/task/%d/status" % tid)
    except OSError as error:
        status = "status refused: %s" % error.strerror
    print("worker: thread %d: %s; %s" % (tid, status, reach), flush=True)
    threading.Event().wait()  # stay alive while the verdict is asked


MODE = sys.argv[1] if len(sys.argv) > 1 else "before"
thread = threading.Thread(target=worker, daemon=True)
if MODE == "before":
    thread.start()


class Prog(ctypes.Structure):
    _fields_ = [("len", ctypes.c_ushort), ("filter", ctypes.c_char_p)]


NR_OPENAT = 257  # x86_64
code = b"".join(
    [
        struct.pack("HBBI", 0x20, 0, 0, 0),  # load the syscall number
        struct.pack("HBBI", 0x15, 0, 1, NR_OPENAT),  # openat?
        struct.pack("HBBI", 0x06, 0, 0, 0x00050001),  # refuse with EPERM
        struct.pack("HBBI", 0x06, 0, 0, 0x7FFF0000),  # allow
    ]
)
prog = Prog(4, code)
status = open("/proc/self/status")  # opened before the filter, read after it
assert libc.prctl(38, 1, 0, 0, 0) == 0  # PR_SET_NO_NEW_PRIVS
assert libc.prctl(22, 2, ctypes.byref(prog), 0, 0) == 0  # PR_SET_SECCOMP, SECCOMP_MODE_FILTER

out = {}
for line in status:
    key, _, value = line.partition(":")
    if key in ("Seccomp", "NoNewPrivs"):
        out[key] = value.strip()
try:
    os.listdir(os.environ.get("HOME", "/"))
    reach = "lists the home folder"
except OSError as error:
    reach = "home folder refused (%s)" % error.strerror
print("main: thread %d: Seccomp %s, NoNewPrivs %s; %s" % (os.getpid(), out.get("Seccomp"), out.get("NoNewPrivs"), reach), flush=True)
if MODE == "after":
    thread.start()
ready.set()
sys.stdin.buffer.read(1)
