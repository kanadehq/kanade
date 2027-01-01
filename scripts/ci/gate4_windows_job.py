"""Run Windows commands in kill-on-close jobs, assigning them before user code runs."""

import ctypes
from ctypes import wintypes
import os
import shutil
import subprocess
import time


class SupervisionError(OSError):
    pass


class CleanupError(OSError):
    pass


class Interrupted(Exception):
    pass


class BasicLimits(ctypes.Structure):
    _fields_ = [("process_time", ctypes.c_int64), ("job_time", ctypes.c_int64),
                ("flags", wintypes.DWORD), ("working_set_min", ctypes.c_size_t),
                ("working_set_max", ctypes.c_size_t), ("active_process_limit", wintypes.DWORD),
                ("affinity", ctypes.c_size_t), ("priority", wintypes.DWORD),
                ("scheduling_class", wintypes.DWORD)]


class ExtendedLimits(ctypes.Structure):
    _fields_ = [("basic", BasicLimits), ("io_counters", ctypes.c_uint64 * 6),
                ("memory_limits", ctypes.c_size_t * 4)]


class BasicAccounting(ctypes.Structure):
    _fields_ = [("times", ctypes.c_int64 * 4), ("page_faults", wintypes.DWORD),
                ("total", wintypes.DWORD), ("active", wintypes.DWORD),
                ("terminated", wintypes.DWORD)]


JOB_BASIC_ACCOUNTING = 1
JOB_PROCESS_IDS = 3
JOB_EXTENDED_LIMITS = 9
KILL_ON_JOB_CLOSE = 0x2000
CREATE_SUSPENDED = 0x4
WAIT_OBJECT_0 = 0
WAIT_TIMEOUT = 258

if os.name == "nt":
    import _winapi
    import msvcrt

    _kernel = ctypes.WinDLL("kernel32", use_last_error=True)

    def _bind(name, result, *arguments):
        fn = getattr(_kernel, name)
        fn.restype = result
        fn.argtypes = arguments
        return fn

    _create_job = _bind("CreateJobObjectW", wintypes.HANDLE, wintypes.LPVOID, wintypes.LPCWSTR)
    _set_job = _bind("SetInformationJobObject", wintypes.BOOL, wintypes.HANDLE,
                     ctypes.c_int, wintypes.LPVOID, wintypes.DWORD)
    _query_job = _bind("QueryInformationJobObject", wintypes.BOOL, wintypes.HANDLE,
                       ctypes.c_int, wintypes.LPVOID, wintypes.DWORD, wintypes.LPDWORD)
    _assign = _bind("AssignProcessToJobObject", wintypes.BOOL, wintypes.HANDLE, wintypes.HANDLE)
    _terminate = _bind("TerminateJobObject", wintypes.BOOL, wintypes.HANDLE, wintypes.UINT)
    _in_job = _bind("IsProcessInJob", wintypes.BOOL, wintypes.HANDLE, wintypes.HANDLE, wintypes.LPBOOL)
    _resume = _bind("ResumeThread", wintypes.DWORD, wintypes.HANDLE)


def _process_ids(job, end):
    capacity = 16
    header = wintypes.DWORD * 2  # assigned count, then count returned in the PID list
    while True:
        pids = ctypes.c_size_t * capacity
        buffer = ctypes.create_string_buffer(ctypes.sizeof(header) + ctypes.sizeof(pids))
        if _query_job(job, JOB_PROCESS_IDS, buffer, len(buffer), None):
            _, count = header.from_buffer(buffer)
            return pids.from_buffer(buffer, ctypes.sizeof(header))[:count]
        error = ctypes.get_last_error()
        if error != 234 or time.monotonic() >= end:  # ERROR_MORE_DATA
            raise CleanupError(error)
        capacity *= 2


def _drain(job):
    end = time.monotonic() + 10
    processes = []
    try:
        # Job accounting can reach zero while a terminating descendant still
        # owns its log handles. Keep handles to the members observed before
        # termination and wait for their actual exit as well as zero active.
        for pid in _process_ids(job, end):
            try:
                handle = _winapi.OpenProcess(0x00101000, False, pid)  # SYNCHRONIZE | QUERY_LIMITED_INFORMATION
            except OSError as error:
                if error.winerror != 87:  # process has already exited
                    raise
                continue
            member = wintypes.BOOL()
            if not _in_job(handle, job, ctypes.byref(member)):
                _winapi.CloseHandle(handle)
                raise CleanupError(ctypes.get_last_error())
            if member.value:
                processes.append(handle)
            else:
                _winapi.CloseHandle(handle)  # PID was recycled
        if not _terminate(job, 1):
            raise CleanupError(ctypes.get_last_error())
        for handle in processes:
            remaining = max(0, int((end - time.monotonic()) * 1000))
            if _winapi.WaitForSingleObject(handle, remaining) != WAIT_OBJECT_0:
                raise CleanupError("Windows job member did not exit")
        accounting = BasicAccounting()
        while True:
            if not _query_job(job, JOB_BASIC_ACCOUNTING, ctypes.byref(accounting),
                              ctypes.sizeof(accounting), None):
                raise CleanupError(ctypes.get_last_error())
            if not accounting.active:
                return
            if time.monotonic() >= end:
                raise CleanupError("Windows job did not drain")
            time.sleep(0.02)
    finally:
        for handle in processes:
            _winapi.CloseHandle(handle)


def _spawn(executable, command, cwd, env, log):
    # Keep only the redirected standard handles inheritable, and no job
    # handle. Any descendants still holding the log belong to this job.
    startup = subprocess.STARTUPINFO(dwFlags=subprocess.STARTF_USESTDHANDLES)
    current = _winapi.GetCurrentProcess()

    def duplicate(file):
        return _winapi.DuplicateHandle(current, msvcrt.get_osfhandle(file.fileno()),
                                       current, 0, True, _winapi.DUPLICATE_SAME_ACCESS)

    with open(os.devnull, "rb") as null:
        stdin = duplicate(null)
        try:
            stdout = duplicate(log)
            try:
                startup.hStdInput, startup.hStdOutput, startup.hStdError = stdin, stdout, stdout
                startup.lpAttributeList = {"handle_list": [stdin, stdout]}
                return _winapi.CreateProcess(executable, subprocess.list2cmdline(command),
                                             None, None, True,
                                             CREATE_SUSPENDED | subprocess.CREATE_NEW_PROCESS_GROUP,
                                             env, str(cwd), startup)
            finally:
                _winapi.CloseHandle(stdout)
        finally:
            _winapi.CloseHandle(stdin)


def run(command, *, cwd, env, log, timeout, cancelled):
    """Return the leader status only after every process in its job is gone."""
    if cancelled():
        raise Interrupted()
    end = time.monotonic() + timeout
    executable = shutil.which(command[0], path=env.get("PATH", ""))
    if executable is None:
        raise FileNotFoundError(command[0])
    job = _create_job(None, None)
    if not job:
        raise SupervisionError(ctypes.get_last_error())
    try:
        limits = ExtendedLimits()
        limits.basic.flags = KILL_ON_JOB_CLOSE
        if not _set_job(job, JOB_EXTENDED_LIMITS, ctypes.byref(limits), ctypes.sizeof(limits)):
            raise SupervisionError(ctypes.get_last_error())
        process, thread, _, _ = _spawn(executable, command, cwd, env, log)
        assigned = False
        try:
            assigned = bool(_assign(job, process))
            if not assigned or _resume(thread) != 1:
                raise SupervisionError(ctypes.get_last_error())
            while True:
                if cancelled():
                    raise Interrupted()
                remaining = end - time.monotonic()
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(command, timeout)
                status = _winapi.WaitForSingleObject(process, max(1, int(min(remaining, 0.25) * 1000)))
                if status == WAIT_OBJECT_0:
                    return _winapi.GetExitCodeProcess(process)
                if status != WAIT_TIMEOUT:
                    raise SupervisionError("unexpected process wait status")
        finally:
            try:
                if assigned:
                    _drain(job)
                else:
                    # Assignment failed; this process was never resumed.
                    _winapi.TerminateProcess(process, 1)
                    if _winapi.WaitForSingleObject(process, 10_000) != WAIT_OBJECT_0:
                        raise CleanupError("suspended process did not terminate")
            except OSError as error:
                raise CleanupError() from error
            finally:
                _winapi.CloseHandle(thread)
                _winapi.CloseHandle(process)
    finally:
        _winapi.CloseHandle(job)
