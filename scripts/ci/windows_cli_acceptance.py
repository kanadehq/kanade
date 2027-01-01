#!/usr/bin/env python3
"""Verify official Windows ZIPs and collect offline installer acceptance evidence."""

import argparse
import ctypes
from ctypes import wintypes
from dataclasses import asdict, dataclass
import json
import os
from pathlib import Path
import re
import struct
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
PINS = HERE / "windows_cli_acceptance_pins.json"
TARGET = "x86_64-pc-windows-msvc"
MEMBER = "kanade.exe"
TEST = "native_install::windows_cli::tests::acceptance::official_windows_cli_release_lifecycle"
MARKERS = (
    "fresh_install",
    "real_version",
    "same_version_noop",
    "update_running_old_cli",
    "retired_executable_cleanup",
    "receipt_swap_interruption_recovery",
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
        name = f"kanade-{TARGET}.zip"
        url = f"https://github.com/kanadehq/kanade/releases/download/{pin.tag}/{name}"
        if (pin.asset_name, pin.url) != (name, url):
            raise ValueError(f"unexpected asset name or URL for {pin.tag}")
        if min(pin.asset_id, pin.size) <= 0 or not re.fullmatch(r"[0-9a-f]{64}", pin.sha256):
            raise ValueError(f"invalid asset identity or integrity pin for {pin.tag}")
    return pins


def inspect_zip(path, pin):
    if sha256_file(path) != (pin.size, pin.sha256):
        raise ValueError(f"{pin.tag}: archive size or SHA-256 differs from pin")
    data = read_binary(path, MEMBER)
    pe = struct.unpack_from("<I", data, 0x3C)[0] if len(data) >= 64 else 0
    if not (
        data.startswith(b"MZ")
        and 64 <= pe <= len(data) - 26
        and data[pe:pe + 6] == b"PE\0\0\x64\x86"
        and data[pe + 24:pe + 26] == b"\x0b\x02"
    ):
        raise ValueError(f"{pin.tag}: {MEMBER} is not AMD64 PE32+")
    return {
        **asdict(pin), "member": MEMBER, "machine": "AMD64", "format": "PE32+",
        "binary_size": len(data), "binary_sha256": sha256_bytes(data),
    }


def windows_host():
    if sys.platform != "win32":
        raise ValueError("installer check requires native AMD64 Windows")
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.GetCurrentProcess.restype = wintypes.HANDLE
    machine = wintypes.WORD()
    process = wintypes.WORD()
    query = kernel.IsWow64Process2
    query.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.WORD), ctypes.POINTER(wintypes.WORD))
    query.restype = wintypes.BOOL
    if not query(kernel.GetCurrentProcess(), ctypes.byref(process), ctypes.byref(machine)):
        raise ctypes.WinError(ctypes.get_last_error())
    version = sys.getwindowsversion()
    return {
        "os": "Windows", "os_version": f"{version.major}.{version.minor}.{version.build}",
        "measured_arch": "AMD64" if machine.value == 0x8664 else hex(machine.value),
    }


def passing_markers(output):
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    running = re.findall(r"^running (\d+) tests?$", output, re.MULTILINE)
    summaries = re.findall(r"^test result: (.*)$", output, re.MULTILINE)
    if (running != ["1"] or len(summaries) != 1
            or not summaries[0].startswith("ok. 1 passed; 0 failed; 0 ignored;")
            or f"test {TEST} ... ok" not in output.splitlines()):
        raise ValueError(f"expected exactly one passing test: {TEST}")
    markers = re.findall(r"^KANADE_ACCEPTANCE_PASS (.*)$", output, re.MULTILINE)
    if tuple(markers) != MARKERS:
        raise ValueError(f"expected lifecycle markers {MARKERS!r}, got {markers!r}")
    return markers


def run_installer(cache, evidence, runner):
    if runner["measured_arch"] != "AMD64":
        raise ValueError("installer check requires native AMD64 Windows")
    env = {k: v for k, v in os.environ.items() if k.upper() not in ("GH_TOKEN", "GITHUB_TOKEN")}
    with tempfile.TemporaryDirectory(prefix="kanade-cli-acceptance-") as owned:
        env.update(
            KANADE_WINDOWS_CLI_ACCEPTANCE_ROOT=owned,
            KANADE_WINDOWS_CLI_ACCEPTANCE_CACHE=str(cache.resolve()),
            KANADE_WINDOWS_CLI_ACCEPTANCE_OS=runner["os_version"],
        )
        log = evidence / "installer.log"
        with log.open("wb") as out:
            result = subprocess.run(
                ["cargo", "test", "--offline", "--locked", "-p", "kanade-agent", "--bin",
                 "kanade-agent", "--", TEST, "--ignored", "--exact", "--show-output"],
                cwd=ROOT, env=env, stdout=out, stderr=subprocess.STDOUT, timeout=1200,
            )
        output = log.read_text(encoding="utf-8", errors="replace")
        print(output, file=sys.stderr, end="", flush=True)
        result.check_returncode()
        return passing_markers(output)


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
                        help="confirm this is an authorized disposable Windows VM")
    parser.add_argument("--job-id", help="GitHub Actions check run ID, if hosted")
    args = parser.parse_args()
    execute = args.mode == "run-installer"
    if execute and not args.disposable_runner:
        parser.error("run-installer requires --disposable-runner")
    args.evidence_dir.mkdir(parents=True, exist_ok=False)
    record = {"target": TARGET, "release_integrity": "not_verified",
              "positive_lifecycle_status": "not_run", "assets": []}
    try:
        if execute:
            run_url = None
            if "GITHUB_RUN_ID" in os.environ:
                run_url = (f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}"
                           f"/actions/runs/{os.environ['GITHUB_RUN_ID']}")
            runner = {
                **windows_host(),
                "tested_sha": subprocess.check_output(["git", "rev-parse", "HEAD"],
                                                      cwd=ROOT, text=True).strip(),
                "run_url": run_url, "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
                "job_url": f"{run_url}/job/{args.job_id}" if run_url and args.job_id else None,
            }
            write_json(args.evidence_dir / "runner.json", runner)
        for pin in load_pins():
            verify_release_api_metadata(pin, fetch_release_api(pin.tag))
            archive = ensure_downloaded(pin, args.cache_dir, args.download)
            record["assets"].append(inspect_zip(archive, pin))
        record["release_integrity"] = "github_release_api"
        if execute:
            record["positive_lifecycle_status"] = "failed"
            record["lifecycle_markers"] = run_installer(args.cache_dir, args.evidence_dir, runner)
            record["positive_lifecycle_status"] = "passed_test_only_trust"
    except Exception as error:
        record["error"] = str(error)
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    finally:
        write_json(args.evidence_dir / "lifecycle.json", record)
    return 0


if __name__ == "__main__":
    sys.exit(main())
