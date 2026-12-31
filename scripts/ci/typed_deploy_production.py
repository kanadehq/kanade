#!/usr/bin/env python3
"""A release Agent installs the admin CLI in the real production roots (#1726).

Runs `typed_deploy_production::` of the `nats_role_conformance` test binary as
root: a real release Agent, a disposable NATS 2.14.3 broker with the
installer-rendered users configuration, test-only keys, and the fixed
`/usr/local/bin/kanade`. That changes the host, so this refuses to run
anywhere but a GitHub-hosted disposable runner, on a host with none of the
paths it uses, and removes whatever it created. It is not a production check:
no production host, key or broker is involved.

The test binary and the release Agent are built beforehand by the workflow
(`cargo test --release --no-run`), so this runs them rather than building as
root. A run where nothing matched, a test stayed ignored, or a required test
did not pass fails.

`--cleanup` removes what a run could have left (for the workflow's final
`always()` step); it applies the same refusal rules.

Exit 0 = every required test passed, 1 = a check failed, 2 = refused to run.
"""

from __future__ import annotations

import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
NATS_SERVER_VERSION = "2.14.3"
FILTER = "typed_deploy_production::"
REQUIRED = (
    "typed_deploy_production::a_release_agent_installs_and_updates_the_real_cli",
    "typed_deploy_production::an_unmanaged_cli_is_refused_and_left_byte_for_byte",
    "typed_deploy_production::a_killed_agent_leaves_a_whole_pair_and_the_ledger_reports_the_real_outcome",
)
FIXTURE = "deployment-enabled.conf"
MACOS_CLI_VERSIONS = [f"1.{n}.0" for n in range(10)]

# What a run may create, by platform. Each is removed afterwards only when it
# did not exist before the run.
OWNED_PATHS = {
    "linux": (
        "/usr/local/bin/kanade",
        "/usr/local/bin/.kanade-deploy-staging",
        "/var/lib/kanade-agent",
        "/run/kanade",
        "/etc/kanade",
    ),
    "darwin": (
        "/usr/local/bin/kanade",
        "/usr/local/bin/.kanade-deploy-staging",
        "/Library/Application Support/Kanade",
        "/var/run/kanade",
        "/etc/kanade",
    ),
}
# Paths whose pre-existence means this is not a disposable host.
MUST_BE_ABSENT = {
    "linux": (
        "/usr/local/bin/kanade",
        "/var/lib/kanade-agent",
        "/etc/kanade/command-keys.json",
    ),
    "darwin": (
        "/usr/local/bin/kanade",
        "/Library/Application Support/Kanade",
        "/etc/kanade/command-keys.json",
    ),
}


def platform_key(platform=sys.platform):
    if platform.startswith("linux"):
        return "linux"
    if platform == "darwin":
        return "darwin"
    return None


def refusal(env, euid, platform=sys.platform, machine=None):
    """Why this must not run here, or None on a hosted disposable runner."""
    key = platform_key(platform)
    if key is None:
        return f"unsupported platform {platform}"
    if env.get("GITHUB_ACTIONS") != "true":
        return "not a GitHub Actions run"
    if env.get("RUNNER_ENVIRONMENT") != "github-hosted":
        return "not a GitHub-hosted runner (self-hosted hosts are never disposable)"
    if euid != 0:
        return "must run as root, as the Agent does"
    if key == "darwin" and machine not in (None, "arm64"):
        return "macOS Apple Silicon only"
    return None


def clean_host(key, exists=os.path.lexists):
    """The paths that prove the host is not clean, if any."""
    return [path for path in MUST_BE_ABSENT[key] if exists(path)]


def executed_tests(output):
    """Every harness ran its tests, with at least one passed and none ignored."""
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    running = re.findall(r"^running (\d+) tests?\s*$", output, re.MULTILINE)
    results = re.findall(
        r"^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored;",
        output,
        re.MULTILINE,
    )
    passed = sum(int(row[0]) for row in results)
    return (
        bool(running)
        and len(running) == len(results)
        and passed > 0
        and passed == sum(map(int, running))
        and all(int(count) == int(row[0]) for count, row in zip(running, results))
        and all(int(failed) == 0 and int(ignored) == 0 for _, failed, ignored in results)
    )


def missing_tests(output, required=REQUIRED):
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    passed = set(re.findall(r"^test (\S+) \.\.\. ok\s*$", output, re.MULTILINE))
    return [name for name in required if name not in passed]


def verify_output(output):
    if not executed_tests(output):
        return "no test ran, a test was ignored, or the counts disagree"
    missing = missing_tests(output)
    if missing:
        return "required tests did not pass: " + ", ".join(missing)
    return None


def broker_version(run=subprocess.run):
    out = run(["nats-server", "--version"], capture_output=True, text=True)
    return out.stdout.strip()


def compile_macos_clis(directory):
    """Thin arm64 executables that print `kanade <version>`, for macOS 14."""
    for version in MACOS_CLI_VERSIONS:
        source = Path(directory) / f"cli-{version}.c"
        source.write_text(
            f'#include <stdio.h>\nint main(void) {{ puts("kanade {version}"); return 0; }}\n'
        )
        subprocess.run(
            ["clang", "-arch", "arm64", "-mmacosx-version-min=14.0", "-O1",
             "-o", str(Path(directory) / f"kanade-{version}"), str(source)],
            check=True,
        )


def cleanup(key, existed):
    for path in OWNED_PATHS[key]:
        if path in existed:
            continue
        target = Path(path)
        if target.is_symlink() or target.is_file():
            target.unlink()
        elif target.is_dir():
            shutil.rmtree(target, ignore_errors=True)


def main(env=None, euid=None, platform=sys.platform, argv=()):
    env = dict(os.environ if env is None else env)
    euid = os.geteuid() if euid is None else euid
    why = refusal(env, euid, platform, os.uname().machine if hasattr(os, "uname") else None)
    if why:
        print(f"ERROR: refusing to run: {why}", file=sys.stderr)
        return 2
    key = platform_key(platform)
    if list(argv) == ["--cleanup"]:
        # The workflow's last step, whatever happened before it: a disposable
        # runner has none of these paths to begin with (the run refused
        # otherwise), so everything a run could have left is removed.
        cleanup(key, set())
        return 0
    if argv:
        print("usage: typed_deploy_production.py [--cleanup]", file=sys.stderr)
        return 2
    dirty = clean_host(key)
    if dirty:
        print("ERROR: not a clean disposable host: " + ", ".join(dirty), file=sys.stderr)
        return 2
    if env.get("NATS_SERVER_VERSION") != NATS_SERVER_VERSION:
        print(f"ERROR: NATS_SERVER_VERSION must be {NATS_SERVER_VERSION}", file=sys.stderr)
        return 1
    found = broker_version()
    if NATS_SERVER_VERSION not in found:
        print(f"ERROR: nats-server {NATS_SERVER_VERSION} required, found {found!r}", file=sys.stderr)
        return 1
    fixtures = env.get("KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES")
    if not fixtures or not (Path(fixtures) / FIXTURE).is_file():
        print(f"ERROR: installer-rendered {FIXTURE} is required in "
              "KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES", file=sys.stderr)
        return 1

    existed = {path for path in OWNED_PATHS[key] if os.path.lexists(path)}
    env["KANADE_E2E_DISPOSABLE_HOST"] = "github-hosted"
    env["CI"] = "true"
    scratch = tempfile.mkdtemp(prefix="kanade-typed-production.")
    try:
        if key == "darwin":
            compile_macos_clis(scratch)
            env["KANADE_E2E_MACOS_CLI_DIR"] = scratch
        command = ["cargo", "test", "--locked", "--release", "-p", "kanade-agent",
                   "--test", "nats_role_conformance", "--", FILTER, "--ignored",
                   "--test-threads=1"]
        print(shlex.join(command), flush=True)
        result = subprocess.run(command, cwd=ROOT, env=env, text=True, encoding="utf-8",
                                errors="replace", stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT)
        print(result.stdout, end="", flush=True)
        if result.returncode:
            return max(1, result.returncode)
        problem = verify_output(result.stdout)
        if problem:
            print(f"ERROR: {problem}", file=sys.stderr)
            return 1
        return 0
    finally:
        cleanup(key, existed)
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main(argv=sys.argv[1:]))
