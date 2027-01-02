#!/usr/bin/env python3
"""Verify official macOS tarballs and collect offline admin CLI acceptance evidence."""

import argparse
import ctypes
from dataclasses import asdict, dataclass
import errno
import json
import os
from pathlib import Path
import platform
import re
import signal
import subprocess
import sys
import tempfile

from cli_acceptance_release import (
    ensure_downloaded,
    fetch_release_api,
    sha256_bytes,
    sha256_file,
    verify_release_api_metadata,
)
from release_archive import read_binary

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PINS = HERE / "macos_cli_acceptance_pins.json"
TARGET = "aarch64-apple-darwin"
MEMBER = "kanade"
TEST = "native_install::macos_cli_acceptance::official_macos_cli_release_lifecycle"
SCENARIOS = (
    "fresh_install",
    "same_version_noop",
    "update_running_old_cli",
    "interrupt_rollback",
    "recover_prior_pair",
)


@dataclass(frozen=True)
class Pin:
    tag: str
    asset_name: str
    url: str
    asset_id: int
    size: int
    sha256: str


def load_pins():
    pins = [Pin(**entry) for entry in json.loads(PINS.read_text(encoding="utf-8"))]
    if [pin.tag for pin in pins] != ["v0.112.4", "v0.112.5"]:
        raise ValueError("expected v0.112.4 and v0.112.5 in lifecycle order")
    for pin in pins:
        name = f"kanade-{TARGET}.tar.gz"
        url = f"https://github.com/kanadehq/kanade/releases/download/{pin.tag}/{name}"
        if (pin.asset_name, pin.url) != (name, url):
            raise ValueError(f"unexpected asset name or URL for {pin.tag}")
        if min(pin.asset_id, pin.size) <= 0 or not re.fullmatch(r"[0-9a-f]{64}", pin.sha256):
            raise ValueError(f"invalid asset identity or integrity pin for {pin.tag}")
    return pins


def inspect_tarball(path, pin):
    if sha256_file(path) != (pin.size, pin.sha256):
        raise ValueError(f"{pin.tag}: archive size or SHA-256 differs from pin")
    data = read_binary(path, MEMBER)
    return {**asdict(pin), "member": MEMBER, "binary_size": len(data),
            "binary_sha256": sha256_bytes(data)}


def is_translated():
    query = ctypes.CDLL(None, use_errno=True).sysctlbyname
    query.argtypes = (ctypes.c_char_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t),
                      ctypes.c_void_p, ctypes.c_size_t)
    query.restype = ctypes.c_int
    value = ctypes.c_int()
    size = ctypes.c_size_t(ctypes.sizeof(value))
    if query(b"sysctl.proc_translated", ctypes.byref(value), ctypes.byref(size), None, 0):
        error = ctypes.get_errno()
        if error == errno.ENOENT:  # Apple documents a missing OID as native execution.
            return False
        raise OSError(error, os.strerror(error))
    return bool(value.value)


def host_info():
    system, machine = platform.system(), platform.machine()
    info = {"os": system, "measured_arch": machine, "os_version": None, "rosetta": None}
    if system == "Darwin":
        info["os_version"] = subprocess.check_output(
            ["/usr/bin/sw_vers", "-productVersion"], text=True, timeout=10
        ).strip()
        info["rosetta"] = is_translated()
    return info


def record_runner(job_id):
    run_url = None
    if os.environ.get("GITHUB_RUN_ID"):
        run_url = (f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}"
                   f"/actions/runs/{os.environ['GITHUB_RUN_ID']}")
    return {
        "runner": "GitHub-hosted macos-15" if run_url else "direct disposable runner",
        "tested_sha": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                               text=True, timeout=10).strip(),
        "pr_head_sha": os.environ.get("PR_HEAD_SHA"),
        "run_url": run_url, "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
        "job_url": f"{run_url}/job/{job_id}" if run_url and job_id else None,
        "artifacts_url": f"{run_url}#artifacts" if run_url else None,
    }


def collect_scenarios(output, scenarios):
    events = re.findall(r"^KANADE_ACCEPTANCE_(BEGIN|PASS) (.*)$", output, re.MULTILINE)
    expected = [(event, name) for name in SCENARIOS for event in ("BEGIN", "PASS")]
    if events != expected[:len(events)]:
        raise ValueError(f"unexpected scenario markers: {events!r}")
    for event, name in events:
        scenarios[name] = "passed" if event == "PASS" else "failed"
    return events == expected


def passed_one_test(output):
    return (
        re.findall(r"^running (\d+) tests?$", output, re.MULTILINE) == ["1"]
        and re.findall(r"^test (.*) \.\.\. (.*)$", output, re.MULTILINE) == [(TEST, "ok")]
        and len(re.findall(r"^test result:", output, re.MULTILINE)) == 1
        and re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", output, re.MULTILINE)
    )


def logged_command(command, env, log, timeout):
    with log.open("wb") as out:
        # Bound Cargo and its descendants, including a stalled test.
        with subprocess.Popen(command, cwd=ROOT, env=env, stdout=out,
                              stderr=subprocess.STDOUT, start_new_session=True) as child:
            try:
                return child.wait(timeout)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
                raise
            finally:
                out.flush()
                print(log.read_text(encoding="utf-8", errors="replace"),
                      file=sys.stderr, end="", flush=True)


def run_installer(cache, evidence, runner, record):
    env = {k: v for k, v in os.environ.items() if k.upper() not in ("GH_TOKEN", "GITHUB_TOKEN")}
    env["CARGO_TERM_COLOR"] = "never"
    if logged_command(["cargo", "fetch", "--locked", "--target", TARGET], env,
                      evidence / "dependencies.log", 300):
        raise RuntimeError("locked Cargo dependency fetch failed")
    with tempfile.TemporaryDirectory(prefix="kanade-cli-acceptance-", dir="/private/tmp") as owned:
        env.update(
            KANADE_MACOS_CLI_ACCEPTANCE_ROOT=owned,
            KANADE_MACOS_CLI_ACCEPTANCE_CACHE=str(cache.resolve()),
            KANADE_MACOS_CLI_ACCEPTANCE_OS=runner["os_version"],
        )
        log = evidence / "installer.log"
        # Cargo offline covers resolution; Seatbelt denies networking to the test and CLI too.
        command = ["/usr/bin/sandbox-exec", "-p", "(version 1) (allow default) (deny network*)",
                   "cargo", "test", "--offline", "--locked", "--target", TARGET,
                   "-p", "kanade-agent", "--bin", "kanade-agent", "--",
                   TEST, "--ignored", "--exact", "--show-output"]
        record["lifecycle_status"] = "failed"
        try:
            status = logged_command(command, env, log, 1200)
        finally:
            output = log.read_text(encoding="utf-8", errors="replace")
            all_scenarios = collect_scenarios(output, record["scenarios"])
        if status or not all_scenarios or not passed_one_test(output):
            raise RuntimeError(f"expected exactly one passing test and all scenario markers: {TEST}")
        record["lifecycle_status"] = "passed_fixture_manifest"


def write_json(path, data):
    text = json.dumps(data, indent=2) + "\n"
    path.write_text(text, encoding="utf-8")
    print(text, end="", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("verify-pins", "run-installer"))
    parser.add_argument("--cache-dir", type=Path, required=True)
    parser.add_argument("--evidence-dir", type=Path, required=True)
    parser.add_argument("--download", action="store_true")
    parser.add_argument("--disposable-runner", action="store_true",
                        help="confirm this is an authorized disposable Apple Silicon macOS runner")
    parser.add_argument("--job-id", help="GitHub Actions check run ID, if hosted")
    args = parser.parse_args()
    execute = args.mode == "run-installer"
    if execute and not args.disposable_runner:
        parser.error("run-installer requires --disposable-runner")
    args.evidence_dir.mkdir(parents=True, exist_ok=False)
    record = {
        "target": TARGET, "release_integrity": "not_verified", "lifecycle_status": "not_run",
        "manifest": "fixture package manifest over the unchanged archive; not an official manifest",
        "interruption": "synthetic EIO at BeforePhase(Committed), then Crash at AfterPhase(RollingBack)",
        "scenarios": dict.fromkeys(SCENARIOS, "not_run"), "assets": [],
    }
    try:
        if execute:
            runner = record_runner(args.job_id)
            try:
                runner.update(host_info())
            finally:
                write_json(args.evidence_dir / "runner.json", runner)
            if (runner["os"], runner["measured_arch"], runner["rosetta"]) != ("Darwin", "arm64", False):
                raise ValueError("installer check requires native Apple Silicon macOS, not Rosetta")
        for pin in load_pins():
            verify_release_api_metadata(pin, fetch_release_api(pin.tag))
            archive = ensure_downloaded(pin, args.cache_dir, args.download)
            record["assets"].append(inspect_tarball(archive, pin))
        record["release_integrity"] = "github_release_api"
        if execute:
            run_installer(args.cache_dir, args.evidence_dir, runner, record)
    except Exception as error:
        record["error"] = str(error)
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    finally:
        write_json(args.evidence_dir / "lifecycle.json", record)
    return 0


if __name__ == "__main__":
    sys.exit(main())
