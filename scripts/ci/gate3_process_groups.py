"""Bounded process-group cleanup for the disposable Gate 3 runner."""

import errno
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import time

REGISTRY = "groups"
# The payload cannot run until its new session is registered. If the parent
# dies before registration, stdin reaches EOF and the wrapper exits instead.
START = 'IFS= read -r ready && [ "$ready" = "+" ] || exit 1; exec "$@" </dev/null'


class CleanupError(RuntimeError):
    pass


def mac_work_parent(raw):
    path = Path(raw)
    md = path.lstat()
    if (path.parent != Path("/private/tmp")
            or not re.fullmatch(r"k-g3\.[A-Za-z0-9]{6}", path.name)
            or path.resolve(strict=True) != path
            or not stat.S_ISDIR(md.st_mode) or stat.S_IMODE(md.st_mode) != 0o700
            or md.st_uid != os.geteuid()):
        raise ValueError("invalid Gate 3 workspace")
    return path


def spawn(command, registry, **options):
    child = subprocess.Popen(["/bin/sh", "-c", START, "gate3", *command], stdin=subprocess.PIPE,
                             start_new_session=True, **options)
    entry = registry / str(child.pid)
    try:
        entry.mkdir(mode=0o700)
    except OSError:
        child.stdin.close()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            raise CleanupError("unregistered Gate 3 launcher did not exit") from None
        raise
    try:
        with child.stdin:
            os.write(child.stdin.fileno(), b"+\n")
    except OSError:
        try:
            cleanup(entry, child.poll)
        except (OSError, ValueError) as error:
            raise CleanupError("cannot clean registered Gate 3 launcher") from error
        raise
    return child


def signal_group(pgid, sig):
    try:
        os.killpg(pgid, sig)
    except ProcessLookupError:
        return False
    except PermissionError as error:
        if sys.platform != "darwin" or error.errno != errno.EPERM:
            raise
        # Darwin can report EPERM for a group containing only zombies.
        # It can also mean a live but unsignalable member; require ESRCH.
    return True


def cleanup(entry, reap=lambda: None):
    if not re.fullmatch(r"[1-9][0-9]*", entry.name, flags=re.ASCII):
        raise ValueError("invalid Gate 3 process group")
    pgid = int(entry.name)
    if pgid <= 1 or pgid == os.getpgrp():
        raise ValueError("unsafe Gate 3 process group")
    start = time.monotonic()
    for sig, deadline in ((signal.SIGTERM, start + 1), (signal.SIGKILL, start + 5)):
        signal_group(pgid, sig)
        while True:
            reap()
            if not signal_group(pgid, 0):
                entry.rmdir()
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(0.05, remaining))
    raise CleanupError("Gate 3 process group did not exit")


def cleanup_workspace(parent):
    # The harness runs one payload at a time and cannot start another without
    # first confirming that its previous group disappeared.
    registry = parent / REGISTRY
    if registry.exists():
        for entry in registry.iterdir():
            cleanup(entry)
        registry.rmdir()
