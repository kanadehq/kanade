#!/usr/bin/env python3
"""既存の focused e2e を実行し、空振りと CI の NATS ピンのずれを拒否する。"""

import argparse
import ctypes
import json
import os
import platform
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[2]
OFFLINE_MIRROR_TEST = "publisher_trust_mirror_offline_expiry_does_not_change_signed_upload_or_readback"


def publisher_trust_mirror_commands():
    # Each group gets a separate nonempty assertion; a passing broker case
    # must not mask a missing auth or offline coverage test.
    for test_filter in (
        "publisher_trust_mirror::broker::tests::",
        "projector::nats_conns::tests::publisher_trust_dedicated_user_preserves_backend_auth_audit",
        "api::app_artifacts::tests::signed::" + OFFLINE_MIRROR_TEST,
    ):
        yield ["cargo", "test", "--locked", "-p", "kanade-backend",
               "--bin", "kanade-backend", test_filter, "--", "--ignored"]
    yield ["cargo", "test", "--locked", "-p", "kanade-backend",
           "--bin", "kanade-backend",
           "publisher_trust_mirror::tests::contended_store_does_not_delay_shutdown",
           "--", "--exact"]


def commands():
    if os.name == "posix":
        yield ["python3", "tools/nats-identity/verify.py"]
        yield from publisher_trust_mirror_commands()
    yield ["cargo", "test", "-p", "kanade-backend", "--",
           "api::agent_releases", "api::app_artifacts",
           "api::exec::typed_gate_e2e", "--ignored", "--skip", OFFLINE_MIRROR_TEST]
    for module in ("package_manifest", "publisher_trust", "package_admission",
                   "typed_operation", "wire::typed_command", "wire::envelope",
                   "wire::command"):
        yield ["cargo", "test", "-p", "kanade-shared", "--lib", "--",
               module + "::tests::"]
    # Stage 3: typed deployment is schema-only; every delivery path refuses it.
    yield ["cargo", "test", "-p", "kanade-backend", "--bins", "--",
           "api::exec::tests::typed_deployment_is_refused",
           "api::jobs::tests::job_list_row_for_a_typed"]
    # Stage 4: plan persistence, the shared gate, capability evidence and
    # preflight run against real SQLite databases and the real plan routes.
    yield ["cargo", "test", "-p", "kanade-shared", "--lib", "--",
           "deploy_plan::tests::", "wire::deploy_capabilities::tests::",
           "wire::heartbeat::tests::"]
    yield ["cargo", "test", "-p", "kanade-backend", "--bins", "--",
           "api::deploy_plans::tests::", "deploy_gate::tests::",
           "api::agents::tests::deploy_capabilities",
           "api::agent_releases::tests::agent_self_update_is_not_gated"]
    yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--",
           "deploy_handlers::tests::"]
    # Stage 5a: isolated native CLI installer, including recovery and ACL checks.
    yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--",
           "native_install::tests::", "native_install::fs::",
           "native_install::archive::", "native_install::macho::",
           "native_install::probe::", "native_install::model::"]
    # Stage 5b must pass its own nonempty harness: pkg transactions, native
    # read-only validators, current approval/trust and conservative recovery.
    if os.name == "posix":
        yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--",
               "native_install::client_pkg::"]
    yield ["cargo", "test", "-p", "kanade-shared", "--lib", "--", "client_lifecycle::"]
    yield ["cargo", "test", "-p", "kanade-client", "--lib", "--", "startup::", "session::", "macos_storage::", "macos_lifecycle::"]
    yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--", "typed"]
    yield ["cargo", "test", "-p", "kanade", "--bins", "--", "typed"]
    yield ["cargo", "test", "-p", "kanade", "--test", "app_manifest_cli",
           "--test", "app_trust_cli"]


def executed_tests(output):
    # Cargo が複数の harness を起動する場合も、実行件数と結果を突き合わせる。
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    running = re.findall(r"^running (\d+) tests?\s*$", output, re.MULTILINE)
    results = re.findall(
        r"^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored;",
        output, re.MULTILINE)
    passed = sum(int(row[0]) for row in results)
    return (bool(running) and len(running) == len(results) and passed > 0
            and passed == sum(map(int, running))
            and all(int(count) == int(row[0])
                    for count, row in zip(running, results))
            and all(int(failed) == 0 and int(ignored) == 0
                    for _, failed, ignored in results))


def run(command, env):
    print(shlex.join(command), flush=True)
    result = subprocess.run(command, cwd=ROOT, env=env, text=True,
                            encoding="utf-8", errors="replace",
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    print(result.stdout, end="", flush=True)
    if result.returncode:
        return max(1, result.returncode)
    if not executed_tests(result.stdout):
        print("ERROR: テストが 0 件、ignored を含む、または実行・成功件数が不一致です。",
              file=sys.stderr)
        return 1
    return 0


def nats_version():
    workflow = (ROOT / ".github/workflows/integration.yml").read_text(encoding="utf-8")
    version = re.search(r'^  NATS_SERVER_VERSION: "(\d+\.\d+\.\d+)"$', workflow,
                        re.MULTILINE)
    if version is None:
        raise ValueError("integration.yml の NATS ピンを確認できません。")
    return version[1]


def check_nats(binary="nats-server", version=None, env=None):
    expected = "nats-server: v" + (version or nats_version())
    if binary == "nats-server" and env is not None:
        # Windows CreateProcess resolves bare executables against the parent's
        # PATH, not the environment supplied for the child.
        binary = shutil.which(binary, path=env.get("PATH", ""))
        if binary is None:
            raise FileNotFoundError("nats-server not found on child PATH")
    result = subprocess.run([str(binary), "--version"], env=env, text=True,
                            encoding="utf-8", errors="replace",
                            capture_output=True, check=True)
    if result.stdout.strip() != expected:
        raise ValueError(f"NATS バージョン不一致: expected {expected}, got {result.stdout.strip()}")


def nats_platform():
    system = platform.system().lower()
    arch = {"aarch64": "arm64", "arm64": "arm64",
            "x86_64": "amd64", "amd64": "amd64"}.get(platform.machine().lower())
    if system not in ("darwin", "linux", "windows") or arch is None:
        raise ValueError("このホスト用の NATS 配布物は未対応です。")
    return f"{system}-{arch}"


def download_nats(version, host, destination):
    archive = f"nats-server-v{version}-{host}"
    suffix = ".zip" if host.startswith("windows-") else ".tar.gz"
    url = f"https://github.com/nats-io/nats-server/releases/download/v{version}/{archive}{suffix}"
    bundle = destination.parent / ("nats" + suffix)
    print(f"NATS 検証用ツールを取得: {url}", flush=True)
    with urllib.request.urlopen(url, timeout=30) as response, bundle.open("wb") as out:
        shutil.copyfileobj(response, out)
    member = f"{archive}/{destination.name}"
    if suffix == ".zip":
        with zipfile.ZipFile(bundle) as package, package.open(member) as source:
            with destination.open("wb") as out:
                shutil.copyfileobj(source, out)
    else:
        with tarfile.open(bundle) as package:
            entry = package.getmember(member)
            if not entry.isfile():
                raise ValueError("NATS 配布物の実行ファイルが通常ファイルではありません。")
            with package.extractfile(entry) as source, destination.open("wb") as out:
                shutil.copyfileobj(source, out)
        destination.chmod(0o755)


def prepare_nats(env):
    version = nats_version()
    host = nats_platform()
    name = "nats-server.exe" if host.startswith("windows-") else "nats-server"
    bin_dir = ROOT / "target" / "magi-tools" / "nats" / version / host / "bin"
    binary = bin_dir / name
    source = env.get("KANADE_TEST_NATS_SERVER")
    if source:
        source = Path(source).resolve(strict=True)
        check_nats(source, version, env)
    elif binary.is_file():
        check_nats(binary, version, env)
    else:
        source = shutil.which("nats-server", path=env.get("PATH", ""))
        if source:
            try:
                check_nats(source, version, env)
            except (ValueError, subprocess.SubprocessError):
                source = None
    if source or not binary.is_file():
        bin_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=bin_dir.parent) as staging:
            staged = Path(staging) / name
            if source:
                shutil.copy2(source, staged)
            else:
                download_nats(version, host, staged)
            check_nats(staged, version, env)
            staged.replace(binary)
    env = env.copy()
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    # Rust fixture と同じ PATH 解決でも固定版を選ぶことを起動前に検査する。
    check_nats(version=version, env=env)
    return env


def main(mirror_only=False):
    if sys.version_info < (3, 11):
        raise ValueError("ローカル E2E には tomllib を備えた Python 3.11 以上が必要です。")
    if mirror_only and os.name != "posix":
        raise ValueError("Publisher trust mirror E2E requires Unix.")
    env = os.environ.copy()
    if mirror_only:
        check_nats(env=env)
    else:
        env = prepare_nats(env)
    env["KANADE_APP_ARTIFACT_PUBLICATION"] = "backend-exclusive"
    env["CARGO_TERM_COLOR"] = "never"
    selected = publisher_trust_mirror_commands() if mirror_only else commands()
    for command in selected:
        code = run(command, env)
        if code:
            return code
    return 0


GATE3_TEST = "gate3::delivery_canary"
GATE3_CASES = (
    "independent_baseline_and_explicit_init", "connected", "reconnect_backend_stopped",
    "authenticated_reconnect_ids", "same_revision_no_write", "offline_restart_readback",
    "bad_signature", "other_root", "other_set", "older_sequence", "same_sequence_conflict",
    "future", "expired", "oversized", "delivery_disabled_normal_agent",
)


def signal_group(pid, sig):
    try:
        os.killpg(pid, sig)
    except ProcessLookupError:
        pass


def reap_adopted_children():
    # The normal echo job can leave the process group via the Agent's job
    # launcher. Linux reparents it here, not to init, if a test is interrupted.
    children = Path(f"/proc/self/task/{os.getpid()}/children")
    end = time.monotonic() + 5
    while pids := children.read_text().split():
        for raw in pids:
            pid = int(raw)
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, os.WNOHANG)
            except (ProcessLookupError, ChildProcessError):
                pass
        if time.monotonic() > end:
            raise RuntimeError("Gate 3 did not reap its adopted children")
        time.sleep(0.01)


def gate3_command(command, env, work, cancelled, seconds):
    print(shlex.join(command), flush=True)
    end = time.monotonic() + seconds
    with (work / "command.log").open("w+", encoding="utf-8", errors="replace") as log:
        if cancelled():
            raise RuntimeError("Gate 3 was interrupted")
        child = subprocess.Popen(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                                 stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        marker = work / "process-group"
        try:
            marker.write_text(str(child.pid), encoding="ascii")
            while True:
                if cancelled() or time.monotonic() >= end:
                    raise RuntimeError("Gate 3 command interrupted or timed out")
                try:
                    status = child.wait(timeout=1)
                    break
                except subprocess.TimeoutExpired:
                    continue
        finally:
            signal_group(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass
            signal_group(child.pid, signal.SIGKILL)
            child.wait()
            reap_adopted_children()
            marker.unlink(missing_ok=True)
        log.seek(0)
        if status:
            locations = re.findall(
                r"panicked at (crates/kanade-agent/tests/[a-z_/.]+\.rs:\d+:\d+)",
                log.read(),
            )
            location = f" at {locations[0]}" if locations else ""
            raise RuntimeError(f"Gate 3 command exited {status}{location}; private logs discarded")
        return log.read()


def gate3_counts(output):
    return (executed_tests(output)
            and re.findall(r"^running (\d+) tests?\s*$", output, re.MULTILINE) == ["1"])


def publisher_trust_gate3(evidence_path):
    if sys.platform != "linux" or sys.version_info < (3, 11):
        raise ValueError("Gate 3 needs native Linux and Python 3.11 or newer.")
    # PR_SET_CHILD_SUBREAPER; adopted grandchildren are only from this runner.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "could not make Gate 3 runner a child subreaper")
    tested_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                         text=True).strip()
    head_sha = os.environ.get("GATE3_PR_HEAD_SHA")
    version = nats_version()
    record = {
        "tested_sha": tested_sha, "pr_head_sha": head_sha, "nats_version": version,
        "job_url": os.environ.get("GATE3_JOB_URL"),
        "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
        "cases": [], "passed": False, "stage": "prepare_nats",
    }
    # The evidence file lives outside the disposable directory and is the
    # only file the workflow uploads. Never copy child output into it.
    evidence_path = evidence_path.resolve()
    work_parent = os.environ.get("GATE3_WORK_PARENT")
    parent = Path(work_parent).resolve(strict=True) if work_parent else None
    interrupted = False

    def on_signal(_number, _frame):
        nonlocal interrupted
        interrupted = True

    previous = {sig: signal.signal(sig, on_signal) for sig in (signal.SIGINT, signal.SIGTERM)}
    old_umask = os.umask(0o077)
    try:
        if head_sha is not None and (head_sha != tested_sha or not record["job_url"]):
            raise ValueError("Gate 3 checkout SHA or job identity does not match the PR event")
        with tempfile.TemporaryDirectory(prefix="gate3-", dir=parent) as directory:
            work = Path(directory)
            env = {k: v for k, v in os.environ.items() if not k.startswith("KANADE_")}
            env.update(TMPDIR=str(work), CARGO_TERM_COLOR="never", NO_COLOR="1",
                       NATS_SERVER_VERSION=version, CI="true")
            # Keep the extract, fixture files and all Rust tempdirs under
            # the same protected work directory; the Cargo cache stays shared.
            binary = work / "nats-server"
            source = os.environ.get("KANADE_TEST_NATS_SERVER")
            if source:
                shutil.copy2(Path(source).resolve(strict=True), binary)
            else:
                download_nats(version, nats_platform(), binary)
            check_nats(binary, version, env)
            env["PATH"] = str(work) + os.pathsep + env["PATH"]
            fixtures = work / "acl"
            fixtures.mkdir()
            cases_path = work / "cases.jsonl"
            cases_path.touch()
            env["KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES"] = str(fixtures)
            env["KANADE_GATE3_CASES"] = str(cases_path)

            def run_gate(command, seconds):
                return gate3_command(command, env, work, lambda: interrupted, seconds)

            try:
                record["stage"] = "render_installer_acl"
                run_gate(["bash", "deploy/test-nats-auth-mode.sh", str(fixtures)], 90)
                record["stage"] = "build_binaries"
                metadata = run_gate(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], 30)
                cargo_info = next((line for line in metadata.splitlines() if line.startswith("{")), "{}")
                profile = Path(json.loads(cargo_info)["target_directory"]) / "debug"
                run_gate(["cargo", "build", "--locked", "-p", "kanade-backend",
                          "-p", "kanade-agent", "-p", "kanade"], 1800)
                # The Agent removes interrupted-upgrade siblings of its own
                # executable on boot. Run the copy, not the shared build.
                shutil.copy2(profile / "kanade-agent", work / "kanade-agent")
                for name in ("kanade-backend", "kanade"):
                    (work / name).symlink_to(profile / name)
                env["KANADE_GATE3_AGENT_BIN"] = str(work / "kanade-agent")
                record["binary_versions"] = {}
                for name in ("kanade-backend", "kanade-agent", "kanade"):
                    version_line = run_gate([str(work / name), "--version"], 15).strip()
                    if not re.fullmatch(re.escape(name) + r" \d+\.\d+\.\d+(?:[-+][\w.+-]+)?",
                                        version_line, flags=re.ASCII):
                        raise ValueError(f"Unexpected version format for {name}")
                    record["binary_versions"][name] = version_line.split()[1]
                record["stage"] = "canary"
                output = run_gate(["cargo", "test", "--locked", "-p", "kanade-agent", "--test",
                                   "nats_role_conformance", GATE3_TEST, "--", "--ignored", "--exact"], 900)
            finally:
                record["cases"] = [json.loads(line) for line in cases_path.read_text().splitlines()]
            if not gate3_counts(output):
                raise ValueError("Gate 3 must execute exactly one passing test with zero ignored")
            if ([case["case"] for case in record["cases"] if case["passed"]] != list(GATE3_CASES)
                    or len(record["cases"]) != len(GATE3_CASES)):
                raise ValueError("Gate 3 case evidence is missing or not in order")
            record["test_counts"] = {"passed": 1, "failed": 0, "ignored": 0}
            if interrupted:
                raise RuntimeError("Gate 3 was interrupted")
        record["stage"] = "complete"
        record["passed"] = True
        return 0
    finally:
        os.umask(old_umask)
        for sig, handler in previous.items():
            signal.signal(sig, handler)
        evidence_path.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with Path(summary).open("a", encoding="utf-8") as out:
                out.write("### Publisher trust delivery — Linux Gate 3\n\n```json\n")
                out.write(json.dumps(record, indent=2) + "\n```\n")


def cli(argv=None):
    # Preserve the caller's console encoding without losing diagnostics that
    # cannot be represented in it.
    sys.stdout.reconfigure(errors="backslashreplace")
    sys.stderr.reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--publisher-trust-mirror", action="store_true",
                      help="run Unix Backend mirror tests with the pinned nats-server on PATH")
    mode.add_argument("--publisher-trust-gate3", type=Path, metavar="EVIDENCE_JSON",
                      help="run the Linux real-process delivery canary and write sanitized evidence")
    args = parser.parse_args(argv)
    try:
        if args.publisher_trust_gate3 is not None:
            return publisher_trust_gate3(args.publisher_trust_gate3)
        return main(mirror_only=args.publisher_trust_mirror)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError,
            tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(cli())
