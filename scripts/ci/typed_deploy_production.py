#!/usr/bin/env python3
"""A release Agent installs the admin CLI in the real production roots (#1726).

Runs `typed_deploy_production::` of the `nats_role_conformance` test binary as
root: a real release Agent, a disposable NATS 2.14.3 broker with the
installer-rendered users configuration, test-only keys, and the fixed
`/usr/local/bin/kanade`. That changes the host, so this refuses to run
anywhere but a GitHub-hosted disposable runner, on a host with none of the
paths it uses, and removes whatever it created. It is not a production check:
no production host, key or broker is involved.

The workflow builds the test binary and release Agent beforehand. On Linux
x86_64 and macOS arm64 it also builds the release Backend and requires the
API case: a target without typed deployment is refused without consuming its
approval, and a signed deployment to the capable target completes in the fixed
roots.
A run where nothing matched, a test stayed ignored, or a required test did
not pass fails.

The CLI the Agent installs is real: the two official releases pinned for the
offline acceptance (`linux_cli_acceptance_lifecycle_pins.json`,
`macos_cli_acceptance_pins.json`), checked against the GitHub release API and
their pinned size and SHA-256 before the tests see them. Nothing is compiled
for the run, so the macOS leg needs no C toolchain.

The production installer never repairs `/usr/local/bin` or its parent. A
hosted runner image may leave them owned by the runner account (Homebrew does
that on macOS), which a managed host would not; this throwaway runner is
prepared like a managed host first, and what that changed is written to the
evidence directory (`--evidence-dir`), with the test output.

`--cleanup` removes what a run could have left (for the workflow's final
`always()` step); it applies the same refusal rules, and acts only on the
claim a run records in `RUNNER_TEMP` after finding the host clean, so a
refused run never leads to removing what predates it. It says whether the run
had finished its own cleanup, what it removed itself, and fails if anything
the run created is still there.

Exit 0 = every required test passed, 1 = a check failed, 2 = refused to run.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from cli_acceptance_release import (  # noqa: E402
    ensure_downloaded,
    fetch_release_api,
    sha256_file,
    verify_release_api_metadata,
)
from release_archive import read_binary  # noqa: E402

NATS_SERVER_VERSION = "2.14.3"
FILTER = "typed_deploy_production::"
REQUIRED = (
    "typed_deploy_production::a_release_agent_installs_and_updates_the_real_cli",
    "typed_deploy_production::an_unmanaged_cli_is_refused_and_left_byte_for_byte",
    "typed_deploy_production::a_killed_agent_leaves_a_whole_pair_and_the_ledger_reports_the_real_outcome",
)
API_REQUIRED = (
    "typed_deploy_production::api::"
    "the_release_api_refuses_an_incapable_target_and_verifies_a_real_install"
)
FIXTURE = "deployment-enabled.conf"
# The install directory and its parent, which a managed host keeps root-owned
# and not writable by group or others.
INSTALL_DIRS = ("/usr/local", "/usr/local/bin")

# What a run may create, by platform. Each is removed afterwards only when it
# did not exist before the run.
OWNED_PATHS = {
    "linux": (
        "/usr/local/bin/kanade",
        "/usr/local/bin/.kanade-deploy-staging",
        "/var/lib/kanade-agent",
        "/run/kanade",
        "/etc/kanade/command-keys.json",
        "/etc/kanade",
    ),
    "darwin": (
        "/usr/local/bin/kanade",
        "/usr/local/bin/.kanade-deploy-staging",
        "/Library/Application Support/Kanade",
        "/var/run/kanade",
        "/etc/kanade/command-keys.json",
        "/etc/kanade",
    ),
}
# Paths whose pre-existence means this is not a disposable host.
# The runtime directory is among them: the recovery test empties it as a
# reboot would, which is only safe for a directory the run made itself.
MUST_BE_ABSENT = {
    "linux": (
        "/usr/local/bin/kanade",
        "/var/lib/kanade-agent",
        "/run/kanade",
        "/etc/kanade/command-keys.json",
    ),
    "darwin": (
        "/usr/local/bin/kanade",
        "/Library/Application Support/Kanade",
        "/var/run/kanade",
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


def required_tests(key, machine):
    if (key, machine) in (("linux", "x86_64"), ("darwin", "arm64")):
        return (*REQUIRED, API_REQUIRED)
    return REQUIRED


def missing_tests(output, required):
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    passed = set(re.findall(r"^test (\S+) \.\.\. ok\s*$", output, re.MULTILINE))
    return [name for name in required if name not in passed]


def verify_output(output, required=REQUIRED):
    if not executed_tests(output):
        return "no test ran, a test was ignored, or the counts disagree"
    missing = missing_tests(output, required)
    if missing:
        return "required tests did not pass: " + ", ".join(missing)
    return None


def broker_version(run=subprocess.run):
    out = run(["nats-server", "--version"], capture_output=True, text=True)
    return out.stdout.strip()


class Pin:
    """One pinned official CLI release asset."""

    def __init__(self, tag, asset_name, url, asset_id, size, sha256, **_):
        self.tag, self.asset_name, self.url = tag, asset_name, url
        self.asset_id, self.size, self.sha256 = asset_id, size, sha256

    @property
    def version(self):
        return self.tag.removeprefix("v")


def load_pins(key, machine):
    """The older and the newer pinned official release for this host."""
    if key == "linux":
        arch = {"x86_64": "x86_64", "amd64": "x86_64",
                "aarch64": "aarch64", "arm64": "aarch64"}.get(machine)
        if arch is None:
            raise ValueError(f"no pinned Linux CLI release for {machine!r}")
        entries = json.loads((HERE / "linux_cli_acceptance_lifecycle_pins.json")
                             .read_text(encoding="utf-8"))[arch]
    else:
        entries = json.loads((HERE / "macos_cli_acceptance_pins.json").read_text(encoding="utf-8"))
    pins = [Pin(**entry) for entry in entries]
    if len(pins) != 2 or pins[0].version == pins[1].version:
        raise ValueError("expected an older and a newer pinned release")
    return pins


def fetch_releases(pins, directory, fetch=fetch_release_api, download=ensure_downloaded):
    """Each pinned archive, verified against the release API and its pin."""
    archives = []
    for pin in pins:
        verify_release_api_metadata(pin, fetch(pin.tag))
        archive = download(pin, Path(directory), True)
        if sha256_file(archive) != (pin.size, pin.sha256):
            raise ValueError(f"{pin.tag}: the downloaded archive differs from its pin")
        read_binary(archive, "kanade")
        archives.append(archive)
    return archives


def prepare_install_dirs(evidence, lstat=os.lstat, chown=None, chmod=os.chmod):
    """Make the runner's install directory and its parent what a managed host
    has: root-owned and not group/other-writable. The installer refuses
    anything else and never repairs it. Returns, and records, what changed."""
    chown = chown or os.chown
    notes = []
    for path in INSTALL_DIRS:
        try:
            st = lstat(path)
        except FileNotFoundError:
            notes.append(f"{path}: absent")
            continue
        mode = st.st_mode & 0o7777
        note = f"{path}: uid={st.st_uid} gid={st.st_gid} mode={mode:o}"
        if st.st_uid != 0 or mode & 0o022:
            chown(path, 0, -1)
            chmod(path, mode & ~0o022)
            note += f" -> uid=0 mode={mode & ~0o022:o} (disposable runner preparation)"
        notes.append(note)
    text = "\n".join(notes) + "\n"
    print(text, end="", flush=True)
    if evidence is not None:
        (Path(evidence) / "install-dirs.txt").write_text(text, encoding="utf-8")
    return notes


# Written once the host has been found clean and before anything is changed,
# and marked `cleaned` after the run's own cleanup. Its presence is what lets
# the workflow's always-run cleanup step act at all: without it no run claimed
# this host, and whatever is there predates the job and is left alone. The
# step removes it once it has checked that nothing the run created is left.
CLAIM_NAME = "kanade-typed-deploy-production.claim.json"


def claim_path(env):
    temp = env.get("RUNNER_TEMP")
    return Path(temp) / CLAIM_NAME if temp else None


def write_claim(path, existed, cleaned=False):
    path.write_text(json.dumps({"existed": sorted(existed), "cleaned": cleaned}),
                    encoding="utf-8")


def read_claim(path):
    """`(existed, cleaned)`: the paths that existed before the claiming run,
    and whether the run finished its own cleanup. None if there is no claim
    or it is unreadable (then nothing is safe to remove)."""
    if path is None:
        return None
    try:
        record = json.loads(path.read_text(encoding="utf-8"))
        existed, cleaned = record["existed"], record["cleaned"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    if (not isinstance(existed, list) or not all(isinstance(p, str) for p in existed)
            or not isinstance(cleaned, bool)):
        return None
    return set(existed), cleaned


def cleanup(key, existed):
    """Remove what a run could have created, sparing what predates it.
    Returns the paths it removed."""
    removed = []
    for path in OWNED_PATHS[key]:
        if path in existed:
            continue
        target = Path(path)
        if target.is_symlink() or target.is_file():
            target.unlink()
            removed.append(path)
        elif target.is_dir():
            shutil.rmtree(target, ignore_errors=True)
            removed.append(path)
    return removed


def leftovers(key, existed, exists=os.path.lexists):
    """What the run created and is still there."""
    return [path for path in OWNED_PATHS[key] if path not in existed and exists(path)]


def parse_args(argv):
    parser = argparse.ArgumentParser(prog="typed_deploy_production.py")
    parser.add_argument("--cleanup", action="store_true")
    parser.add_argument("--evidence-dir", type=Path)
    try:
        return parser.parse_args(list(argv))
    except SystemExit:
        return None


def main(env=None, euid=None, platform=sys.platform, argv=()):
    env = dict(os.environ if env is None else env)
    euid = os.geteuid() if euid is None else euid
    machine = os.uname().machine if hasattr(os, "uname") else None
    why = refusal(env, euid, platform, machine)
    if why:
        print(f"ERROR: refusing to run: {why}", file=sys.stderr)
        return 2
    key = platform_key(platform)
    args = parse_args(argv)
    if args is None:
        return 2
    claim = claim_path(env)
    if args.cleanup:
        # The workflow's last step, whatever happened before it. Only a run
        # that found the host clean leaves a claim; a refused run (or none at
        # all) leaves none, and then nothing here is ours to remove.
        if claim is None:
            print("ERROR: RUNNER_TEMP is not set; the run's claim cannot be found",
                  file=sys.stderr)
            return 1
        record = read_claim(claim)
        if record is None:
            if claim.exists():
                print(f"ERROR: {claim} is unreadable; nothing removed", file=sys.stderr)
                return 1
            print("no run claimed this host (it refused or never started); nothing removed",
                  flush=True)
            return 0
        existed, cleaned = record
        removed = cleanup(key, existed)
        state = "had finished" if cleaned else "was interrupted before finishing"
        print(f"the run {state} its own cleanup; removed now: "
              + (", ".join(removed) or "nothing"), flush=True)
        left = leftovers(key, existed)
        if left:
            print("ERROR: still present after cleanup: " + ", ".join(left), file=sys.stderr)
            return 1
        claim.unlink(missing_ok=True)
        return 0
    if claim is None:
        print("ERROR: RUNNER_TEMP is required to record what predates the run",
              file=sys.stderr)
        return 2
    claim.unlink(missing_ok=True)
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

    evidence = args.evidence_dir
    if evidence is not None:
        evidence.mkdir(parents=True, exist_ok=True)
    existed = {path for path in OWNED_PATHS[key] if os.path.lexists(path)}
    write_claim(claim, existed)
    env["KANADE_E2E_DISPOSABLE_HOST"] = "github-hosted"
    env["CI"] = "true"
    scratch = tempfile.mkdtemp(prefix="kanade-typed-production.")
    try:
        pins = load_pins(key, machine)
        archives = fetch_releases(pins, scratch)
        for which, pin, archive in zip(("OLD", "NEW"), pins, archives):
            env[f"KANADE_E2E_CLI_{which}_ARCHIVE"] = str(archive.resolve())
            env[f"KANADE_E2E_CLI_{which}_VERSION"] = pin.version
        prepare_install_dirs(evidence)
        command = ["cargo", "test", "--locked", "--release", "-p", "kanade-agent",
                   "--test", "nats_role_conformance", "--", FILTER, "--ignored",
                   "--test-threads=1"]
        print(shlex.join(command), flush=True)
        result = subprocess.run(command, cwd=ROOT, env=env, text=True, encoding="utf-8",
                                errors="replace", stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT)
        print(result.stdout, end="", flush=True)
        if evidence is not None:
            (evidence / "production.log").write_text(result.stdout, encoding="utf-8")
        if result.returncode:
            return max(1, result.returncode)
        problem = verify_output(result.stdout, required_tests(key, machine))
        if problem:
            print(f"ERROR: {problem}", file=sys.stderr)
            return 1
        return 0
    finally:
        cleanup(key, existed)
        write_claim(claim, existed, cleaned=True)
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main(argv=sys.argv[1:]))
