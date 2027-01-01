#!/usr/bin/env python3
"""既存の focused e2e を実行し、空振りと CI の NATS ピンのずれを拒否する。"""

import argparse
from contextlib import nullcontext
import ctypes
from enum import Enum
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
import uuid
import zipfile

import gate3_process_groups as groups
import gate4_windows_job as windows_job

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
           "api::exec::typed_gate_e2e", "deployment_artifacts::tests::",
           "--ignored", "--skip", OFFLINE_MIRROR_TEST]
    yield ["cargo", "test", "--locked", "-p", "kanade-backend", "--bin", "kanade-backend",
           "deploy_dispatch::tests::publish_retry_reuses_committed_bytes_and_stops_on_revoke_expiry_and_rotation",
           "--", "--ignored", "--exact"]
    # #1380: the scheduler retries opening its bucket and stays abortable.
    yield ["cargo", "test", "--locked", "-p", "kanade-backend", "--bin", "kanade-backend",
           "scheduler::tests::", "--", "--ignored"]
    # #1725: the Agent reads approved artifacts through its one exact grant,
    # with the installer-rendered users ACL, and installs into temporary
    # roots where the platform supports it.
    agent_delivery = ["native_install::acquire::source::nats::"]
    if os.name == "posix":
        agent_delivery.append("native_install::tests::acquisition::the_agent_installs_from_the_deployment_artifact_store")
    yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--", *agent_delivery, "--ignored"]
    yield ["cargo", "test", "-p", "kanade-agent", "--test", "nats_role_conformance", "--",
           "deployment_artifact_acl_is_an_exact_one_grant_opt_in", "--ignored", "--exact"]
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
        # #1725, Unix only: refusals, duplicate delivery, every crash point,
        # the journal read-back, revocation and cancellation against the real
        # installer. Its own nonempty harness, so a filter matching nothing
        # cannot pass; a Windows host runs none of it.
        yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--",
               "typed_deploy"]
        # #1726, Unix only: the fixed production roots over a temporary layout,
        # the shared lock order and a forked child that must never keep a lock.
        yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--",
               "native_install::production", "native_install::fs::tests"]
    if sys.platform.startswith("linux"):
        # A real Agent process receives the signed command through the
        # broker with installer-rendered permissions and installs it.
        yield ["cargo", "test", "-p", "kanade-agent", "--test",
               "nats_role_conformance", "--", "typed_deploy::", "--ignored"]
    yield ["cargo", "test", "-p", "kanade-shared", "--lib", "--", "client_lifecycle::"]
    yield ["cargo", "test", "-p", "kanade-client", "--lib", "--", "startup::", "session::", "macos_storage::", "macos_lifecycle::"]
    yield ["cargo", "test", "-p", "kanade-agent", "--bins", "--", "typed"]
    yield ["cargo", "test", "-p", "kanade", "--bins", "--", "typed"]
    cli = ["cargo", "test", "-p", "kanade", "--test", "app_manifest_cli",
           "--test", "app_trust_cli"]
    if os.name == "nt":
        # Elevated NTFS cases run separately in the Windows integration job.
        cli.extend(["--", "--skip", "ntfs_contention::",
                    "--skip", "provision_apply_status_and_rollback_refusal"])
    yield cli


WINDOWS_AGENT_TRUST_FILTER = "publisher_trust_agent::windows::"
# Every elevated Agent case must pass by name: a case that lost `#[ignore]`
# or was renamed would otherwise just drop out of the counts.
WINDOWS_AGENT_TRUST_CASES = (
    "agent_synchronizes_the_protected_ntfs_store",
    "scm_stop_during_a_commit_keeps_one_complete_record",
    "scm_stop_with_an_unreachable_broker_is_prompt_and_clean",
    "scm_stop_with_sync_disabled_is_prompt_and_clean",
    # The Windows Backend mirror against the real Agent and the real SCM.
    "backend_mirror_reaches_the_agent_durably_within_120_seconds",
    "backend_scm_stop_when_idle_is_prompt_with_and_without_the_opt_in",
    "backend_scm_stop_during_a_checkpoint_keeps_one_complete_record",
)
WINDOWS_STORE_TRUST_FILTER = "publisher_trust::windows_store::tests::"
WINDOWS_STORE_TRUST_CASES = (
    "delivery_reads_do_not_open_the_private_installer_directory",
    "sharing_contention_is_bounded_and_preserves_the_record",
    "successor_expiring_during_sharing_retry_checkpoints_the_baseline",
    "indeterminate_commit_resynchronizes_and_retains_trust_rules",
    "unsafe_owner_dacl_reparse_and_hard_links_are_refused",
    "process_termination_before_and_after_rename_leaves_complete_records",
    "confirmed_unchanged_records_are_not_flushed_again",
    "stopped_writer_abandons_the_lock_wait_and_does_not_start_a_commit",
    "synchronization_refuses_a_missing_or_unsafe_lock_without_repair",
    "artifact_alias_created_during_lock_acquisition_blocks_writer",
    # The Windows Backend publication source.
    "publication_snapshot_flushes_only_new_records_and_checkpoints",
    "publication_source_refuses_other_operations_and_stops_waiting",
    "publication_source_proves_separation_by_handle_identity",
    "publication_source_is_separate_from_the_installer_area",
)
WINDOWS_BACKEND_MIRROR_FILTER = "publisher_trust_mirror::windows::"
WINDOWS_BACKEND_MIRROR_CASES = (
    "disabled_mirror_starts_nothing_and_touches_no_store",
    "init_refuses_without_elevation_before_any_io",
    "explicit_initialization_needs_a_pristine_stream",
    "successor_unchanged_and_revocation_flush_only_new_records",
    "expiry_while_running_or_stopped_and_clock_rollback_are_never_published",
    "lost_ack_is_confirmed_by_reading_back_current",
    "broker_disconnect_reconnect_and_backend_restart_keep_the_value",
    "concurrent_cli_apply_wins_and_is_mirrored",
    "missing_or_unsafe_store_lock_and_ancestors_stop_only_the_mirror",
    "shared_or_aliased_stores_stop_only_the_mirror",
    "stop_is_prompt_when_idle_and_during_a_lock_wait_or_commit",
)


def release_backend(env):
    # A debug Backend overflows the 1 MiB main-thread stack on Windows (a
    # property of main, not of the mirror); the conformance cases run the
    # release binary, as shipped. Plain strings: a unit test may patch
    # `os.name`, which makes `pathlib.Path()` pick a flavour the host lacks.
    target = env.get("CARGO_TARGET_DIR") or os.path.join(str(ROOT), "target")
    return os.path.join(target, "release", "kanade-backend.exe")


def measurement_file():
    # The elevated cases append one JSON line per measured delivery time,
    # SCM stop time and volume flush count; printed after the run.
    fd, path = tempfile.mkstemp(prefix="windows-trust-", suffix=".jsonl")
    os.close(fd)
    return path


def print_measurements(path):
    try:
        with open(path, encoding="utf-8") as lines:
            for line in lines:
                print("MEASUREMENT " + line.rstrip("\n"), flush=True)
    finally:
        os.remove(path)


def windows_publisher_trust():
    if os.name != "nt":
        raise ValueError("Windows publisher trust storage requires an elevated Windows runner")
    # `--ignored`: a store case that lost `#[ignore]` is not selected and
    # then fails the by-name check, like a renamed or removed one.
    for args, helper, required in (
        (["-p", "kanade-shared", "--lib", "publisher_trust::windows_store::tests"], "process_helper",
         [WINDOWS_STORE_TRUST_FILTER + case for case in WINDOWS_STORE_TRUST_CASES]),
        (["-p", "kanade", "--test", "app_trust_cli"], "service_process", ()),
    ):
        command = ["cargo", "test", "--locked", *args, "--", "--ignored", "--skip", helper]
        result = run(command, os.environ.copy(), required)
        if result:
            return result
    # The Backend mirror and Agent sync cases need the pinned broker; the
    # conformance cases also need the real CLI and the release Backend. Each
    # harness has its own count check, and every case must pass by name.
    env = prepare_nats(os.environ.copy())
    measurements = measurement_file()
    env["KANADE_TRUST_MEASUREMENTS"] = measurements
    try:
        return windows_mirror_and_agent(env)
    finally:
        print_measurements(measurements)


def windows_mirror_and_agent(env):
    # `--include-ignored`, not `--ignored`: a case without `#[ignore]` still runs.
    result = run(["cargo", "test", "--locked", "-p", "kanade-backend", "--bin",
                  "kanade-backend", "--", "--include-ignored",
                  WINDOWS_BACKEND_MIRROR_FILTER], env,
                 [WINDOWS_BACKEND_MIRROR_FILTER + case for case in WINDOWS_BACKEND_MIRROR_CASES])
    if result:
        return result
    for build in (["cargo", "build", "--locked", "-p", "kanade"],
                  ["cargo", "build", "--locked", "--release", "-p", "kanade-backend"]):
        built = subprocess.run(build, cwd=ROOT, env=env)
        if built.returncode:
            return max(1, built.returncode)
    env.setdefault("KANADE_CONFORMANCE_BACKEND_BIN", release_backend(env))
    return run(["cargo", "test", "--locked", "-p", "kanade-agent", "--test",
                "nats_role_conformance", "--", "--include-ignored",
                WINDOWS_AGENT_TRUST_FILTER], env,
               [WINDOWS_AGENT_TRUST_FILTER + case for case in WINDOWS_AGENT_TRUST_CASES])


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


def missing_tests(output, required):
    output = re.sub(r"\x1b\[[0-9;]*m", "", output)
    passed = set(re.findall(r"^test (\S+) \.\.\. ok\s*$", output, re.MULTILINE))
    return [name for name in required if name not in passed]


def run(command, env, required=()):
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
    missing = missing_tests(result.stdout, required)
    if missing:
        print("ERROR: 必須テストが実行・成功していません: " + ", ".join(missing),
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


def download_nats(version, host, destination, *, announce=True):
    archive = f"nats-server-v{version}-{host}"
    suffix = ".zip" if host.startswith("windows-") else ".tar.gz"
    url = f"https://github.com/nats-io/nats-server/releases/download/v{version}/{archive}{suffix}"
    bundle = destination.parent / ("nats" + suffix)
    if announce:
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


def render_acl_fixtures(env):
    # The installer for this host renders the users ACL fixtures the broker
    # tests start from, so a template-only fallback cannot pass for them.
    parent = ROOT / "target" / "magi-tools"
    parent.mkdir(parents=True, exist_ok=True)
    fixtures = Path(tempfile.mkdtemp(prefix="acl-fixtures-", dir=parent))
    if os.name == "posix":
        command = ["bash", "deploy/test-nats-auth-mode.sh", str(fixtures)]
    else:
        command = ["pwsh", "-NoProfile", "-File", "scripts/deploy/nats-users.Tests.ps1",
                   "-AclFixtures", str(fixtures)]
    print(shlex.join(command), flush=True)
    subprocess.run(command, cwd=ROOT, env=env, check=True, stdout=subprocess.DEVNULL)
    env = env.copy()
    env["KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES"] = str(fixtures)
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
        env = render_acl_fixtures(prepare_nats(env))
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


GATE4_TEST = "gate3::gate4::rotation_canary"
GATE4_CASES = (
    "overlap_confirmed", "revocation_with_offline_host", "reconnect_backend_stopped",
    "offline_restart_retains_revocation", "dropped_revocation_refused", "reactivated_key_refused",
)

GATE4_SWITCHOVER_TEST = "gate3::gate4::switchover::root_switchover_canary"
GATE4_SWITCHOVER_CASES = (
    "old_cas_unresolved", "old_writer_fenced", "stale_current_refused",
    "key_only_deletion_refused", "administrative_baseline_refused", "new_generation_initialized",
    "prepared_hosts_resumed",
    "offline_restart", "old_root_refused", "lower_sequence_refused", "dropped_revocation_refused",
)


class Gate3Reason(Enum):
    UNSUPPORTED_HOST = "unsupported_host"
    SUPERVISION_UNAVAILABLE = "supervision_unavailable"
    IDENTITY_MISMATCH = "identity_mismatch"
    INTERRUPTED = "interrupted"
    DEADLINE_EXCEEDED = "deadline_exceeded"
    SPAWN_FAILED = "spawn_failed"
    COMMAND_FAILED = "command_failed"
    TEST_FAILED = "test_failed"
    CLEANUP_FAILED = "cleanup_failed"
    INVALID_VERSION = "invalid_version"
    INVALID_RESULT = "invalid_result"
    INVALID_EVIDENCE = "invalid_evidence"
    OPERATION_FAILED = "operation_failed"


class Gate3Failure(Exception):
    def __init__(self, reason):
        super().__init__(reason.value)
        self.reason = reason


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


def gate3_command(command, env, work, cancelled, seconds, *, canary=False, registry=None):
    end = time.monotonic() + seconds
    with (work / "command.log").open("w+", encoding="utf-8", errors="replace") as log:
        if cancelled():
            raise Gate3Failure(Gate3Reason.INTERRUPTED)
        options = dict(cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            if registry is None:
                child = subprocess.Popen(command, stdin=subprocess.DEVNULL,
                                         start_new_session=True, **options)
            else:
                child = groups.spawn(command, registry, **options)
        except groups.CleanupError:
            raise Gate3Failure(Gate3Reason.CLEANUP_FAILED) from None
        except OSError:
            raise Gate3Failure(Gate3Reason.SPAWN_FAILED) from None
        try:
            while True:
                if cancelled():
                    raise Gate3Failure(Gate3Reason.INTERRUPTED)
                remaining = end - time.monotonic()
                if remaining <= 0:
                    raise Gate3Failure(Gate3Reason.DEADLINE_EXCEEDED)
                try:
                    status = child.wait(timeout=min(1, remaining))
                    break
                except subprocess.TimeoutExpired:
                    continue
        finally:
            try:
                if registry is not None:
                    groups.cleanup(registry / str(child.pid), child.poll)
                else:
                    groups.signal_group(child.pid, signal.SIGTERM)
                    try:
                        child.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        pass
                    groups.signal_group(child.pid, signal.SIGKILL)
                    child.wait()
                    reap_adopted_children()
            except (OSError, RuntimeError, ValueError):
                raise Gate3Failure(Gate3Reason.CLEANUP_FAILED) from None
        log.seek(0)
        if status:
            reason = Gate3Reason.COMMAND_FAILED
            if canary and any(line.startswith("test result: FAILED.") for line in log):
                reason = Gate3Reason.TEST_FAILED
            raise Gate3Failure(reason)
        return log.read()


def gate3_counts(output):
    return (executed_tests(output)
            and re.findall(r"^running (\d+) tests?\s*$", output, re.MULTILINE) == ["1"])


def gate3_matches(value, schema):
    if isinstance(schema, dict):
        return (isinstance(value, dict) and value.keys() == schema.keys()
                and all(gate3_matches(value[key], check) for key, check in schema.items()))
    if isinstance(schema, list):
        return (isinstance(value, list) and len(value) == len(schema)
                and all(gate3_matches(item, check) for item, check in zip(value, schema)))
    return schema(value) if callable(schema) else type(value) is type(schema) and value == schema


def gate3_token(value, regex):
    return isinstance(value, str) and re.fullmatch(regex, value, flags=re.ASCII) is not None


def gate3_cases(path, accepted):
    def uint(value):
        return type(value) is int and 0 <= value < 2**64

    identity = {
        "root_id": lambda value: gate3_token(value, r"ed25519:[a-f0-9]{64}"),
        "trust_set": "gate3-fixture",
        "sequence": uint,
        "revision": uint,
        "canonical_digest": lambda value: gate3_token(value, r"[a-f0-9]{64}"),
    }
    window = {
        "state": identity, "attempt_to_readback_ms": uint,
        "observed_start_to_readback_ms": lambda value: uint(value) and value <= 120_000,
    }
    schema = {
        "connected": window,
        "reconnect_backend_stopped": window,
        "authenticated_reconnect_ids": {"old": [uint, uint], "new": [uint, uint]},
        "delivery_disabled_normal_agent": {
            "available": identity, "retained": identity,
            "heartbeat": lambda value: value is True,
            "command_round_trip": lambda value: value is True,
        },
    }
    for case, reason in (
        ("bad_signature", "invalid_signature"), ("other_root", "root_mismatch"),
        ("other_set", "conflict"), ("older_sequence", "rollback"),
        ("same_sequence_conflict", "conflict"), ("future", "not_yet_valid"),
        ("expired", "expired"), ("oversized", "broker_read_rejected"),
    ):
        schema[case] = {"reason": reason, "rejected_revision": uint, "retained": identity}

    try:
        with path.open(encoding="utf-8") as source:
            for index, line in enumerate(source):
                if index == len(GATE3_CASES):
                    return False
                case = GATE3_CASES[index]
                row = json.loads(line)
                if not gate3_matches(row, {"case": case, "passed": lambda value: value is True,
                                           "details": schema.get(case, identity)}):
                    return False
                accepted.append(row)
    except (OSError, ValueError):
        return False
    return len(accepted) == len(GATE3_CASES)


def distinct_evidence_keys(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate evidence key")
    return obj


def gate4_elapsed(value):
    return type(value) is int and 0 <= value <= 120_000


def gate4_cases(path, accepted):
    def uint(value):
        return type(value) is int and 0 < value < 2**64

    def identity(sequence):
        return {
            "root_id": lambda value: gate3_token(value, r"ed25519:[a-f0-9]{64}"),
            "trust_set": "gate3-fixture",
            "sequence": lambda value: type(value) is int and value == sequence,
            "revision": uint,
            "canonical_digest": lambda value: gate3_token(value, r"[a-f0-9]{64}"),
        }

    both = {"old": "accepted", "new": "accepted"}
    revoked = {"old": "revoked", "new": "accepted"}
    overlap_window = dict(both, readback_ms=gate4_elapsed)
    revoked_window = dict(revoked, readback_ms=gate4_elapsed)

    try:
        with path.open(encoding="utf-8") as source:
            for index, line in enumerate(source):
                if index >= len(GATE4_CASES):
                    return False
                if index == 0:
                    details = {"state": identity(2), "hosts": {"a": overlap_window, "b": overlap_window}}
                elif index == 1:
                    overlap = accepted[0]["details"]["state"]
                    details = {"state": identity(3), "updated_hosts": lambda value: type(value) is int and value == 1,
                               "hosts": {"a": dict(revoked_window, status="updated"),
                                         "b": dict(both, status="not_yet_updated", retained=overlap)},
                               "notice": "Revocation is not immediate for a disconnected host."}
                else:
                    current = accepted[1]["details"]["state"]
                    if index == 2:
                        details = {"state": current, "updated_hosts": lambda value: type(value) is int and value == 2,
                                   "hosts": {"b": revoked_window}}
                    elif index == 3:
                        offline = dict(revoked, offline_sync="broker_unreachable")
                        details = {"retained": current, "hosts": {"a": offline, "b": offline}}
                    else:
                        details = {"candidate": identity(index), "retained": current,
                                   "hosts": {"a": "conflict", "b": "conflict"}}
                row = json.loads(line, object_pairs_hook=distinct_evidence_keys)
                if not gate3_matches(row, {"case": GATE4_CASES[index],
                                           "passed": lambda value: value is True, "details": details}):
                    return False
                if index in (1, 4, 5):
                    state = row["details"]["state" if index == 1 else "candidate"]
                    prior = accepted[-1]["details"]["candidate" if index == 5 else
                                                    "retained" if index == 4 else "state"]
                    if (state["root_id"] != prior["root_id"] or state["revision"] <= prior["revision"]
                            or state["canonical_digest"] == prior["canonical_digest"]):
                        return False
                accepted.append(row)
    except (OSError, ValueError):
        return False
    return len(accepted) == len(GATE4_CASES)


def gate4_switchover_cases(path, accepted):
    digests = set()

    def root_id(value):
        return gate3_token(value, r"ed25519:[a-f0-9]{64}")

    def fresh_digest(value):
        return gate3_token(value, r"[a-f0-9]{64}") and value not in digests

    def identity(generation, sequence, revision, root=root_id):
        return {"generation": generation, "sequence": sequence, "revision": revision,
                "root_id": root, "trust_set": "gate3-fixture", "canonical_digest": fresh_digest}

    def both(check):
        return {"a": check, "b": check}

    def stages():
        yield {"current": identity(1, 4, 2), "decision": "blocked"}
        old = accepted[0]["details"]["current"]
        old_root = old["root_id"]
        digests.add(old["canonical_digest"])
        yield {"current": old, "decision": "broker_readback_after_fence"}
        yield {"current": old, "hosts": both("root_mismatch"), "mirror": "verification_failed"}
        yield {"generation": 1, "last_sequence": old["revision"], "messages": 0,
               "mirror": "current_missing", "initialize": "not_pristine"}
        yield {"generation": 2, "messages": 0, "last_sequence": 0,
               "reasons": ["sequence_not_above_floor", "issued_at_below_floor", "missing_observed_revocation"]}
        yield {"state": identity(2, 5, 1, lambda value: root_id(value) and value != old_root),
               "prior_messages": 0, "prior_last_sequence": 0}
        initialized = accepted[-1]["details"]["state"]
        new_root = initialized["root_id"]
        digests.add(initialized["canonical_digest"])

        switched = {"status": "switched", "readback_ms": gate4_elapsed}
        yield {"state": identity(2, 6, 2, new_root),
               "hosts": {**both(switched), "c": {"status": "not_switched", "reason": "root_mismatch",
                                                "retained": identity(1, 2, 1, old_root)}}}
        prepared = accepted[-1]["details"]
        current = prepared["state"]
        retained_old = prepared["hosts"]["c"]["retained"]["canonical_digest"]
        digests.update((current["canonical_digest"], retained_old))
        yield {"retained": current, "hosts": both({"offline_sync": "broker_unreachable",
                                                   "revoked": "refused", "active": "accepted"})}
        yield {"candidate": identity(2, 7, 3, old_root), "retained": current, "hosts": both("root_mismatch")}
        digests.add(accepted[-1]["details"]["candidate"]["canonical_digest"])
        yield {"candidate": identity(2, 5, 4, new_root), "retained": current, "hosts": both("rollback")}
        digests.add(accepted[-1]["details"]["candidate"]["canonical_digest"])
        yield {"candidate": identity(2, 8, 5, new_root), "retained": current, "hosts": both("conflict")}

    try:
        with path.open(encoding="utf-8") as source:
            schemas = stages()
            for index, line in enumerate(source):
                if index >= len(GATE4_SWITCHOVER_CASES):
                    return False
                row = json.loads(line, object_pairs_hook=distinct_evidence_keys)
                if not gate3_matches(row, {"case": GATE4_SWITCHOVER_CASES[index], "passed": True,
                                           "details": next(schemas)}):
                    return False
                if row["case"] == "prepared_hosts_resumed":
                    prepared = row["details"]
                    if prepared["state"]["canonical_digest"] == prepared["hosts"]["c"]["retained"]["canonical_digest"]:
                        return False
                accepted.append(row)
    except (OSError, ValueError):
        return False
    return len(accepted) == len(GATE4_SWITCHOVER_CASES)


def gate3_checkout_identity(record, tested_sha, *, hosted=False):
    head_sha = os.environ.get("GATE3_PR_HEAD_SHA")
    job_url = os.environ.get("GATE3_JOB_URL")
    attempt = os.environ.get("GITHUB_RUN_ATTEMPT")
    expected = head_sha
    if hosted and os.environ.get("GITHUB_EVENT_NAME") != "pull_request" and expected is None:
        expected = os.environ.get("GITHUB_SHA")
    identified = hosted or head_sha is not None
    if (not gate3_token(tested_sha, r"[a-f0-9]{40}")
            or (identified and (expected != tested_sha or not gate3_token(attempt, r"[1-9][0-9]*")))
            or ((head_sha is not None or (hosted and job_url is not None)) and not gate3_token(
                job_url, r"https://github\.com/[\w.-]+/[\w.-]+/actions/runs/[0-9]+/job/[0-9]+"))):
        raise Gate3Failure(Gate3Reason.IDENTITY_MISMATCH)
    record.update(tested_sha=tested_sha, pr_head_sha=head_sha,
                  job_url=job_url if identified else None, run_attempt=attempt if identified else None)


def run_publisher_trust_gate3(record, *, rotation=False, switchover=False):
    macos = sys.platform == "darwin"
    arch = platform.machine()
    if (sys.version_info < (3, 11) or sys.platform not in ("linux", "darwin")
            or (macos and arch != "arm64")):
        raise Gate3Failure(Gate3Reason.UNSUPPORTED_HOST)
    if not macos:
        # PR_SET_CHILD_SUBREAPER; adopted grandchildren are only from this runner.
        if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) != 0:
            raise Gate3Failure(Gate3Reason.SUPERVISION_UNAVAILABLE)
    record["stage"] = "identify_run"
    os_version = platform.mac_ver()[0] if macos else platform.release()
    if not (gate3_token(arch, r"[A-Za-z0-9_]{1,24}")
            and gate3_token(os_version, r"[0-9][A-Za-z0-9.+_-]{0,127}")):
        raise Gate3Failure(Gate3Reason.INVALID_VERSION)
    record.update(os="macos" if macos else "linux", os_version=os_version, arch=arch)
    tested_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                         stderr=subprocess.PIPE, text=True).strip()
    gate3_checkout_identity(record, tested_sha)
    record["stage"] = "prepare_workspace"
    work_parent = os.environ.get("GATE3_WORK_PARENT")
    registry = None
    if macos:
        if not work_parent:
            raise Gate3Failure(Gate3Reason.SUPERVISION_UNAVAILABLE)
        parent = groups.mac_work_parent(work_parent)
        registry = parent / groups.REGISTRY
        registry.mkdir(mode=0o700)
    else:
        parent = Path(work_parent).resolve(strict=True) if work_parent else None
    interrupted = False

    def on_signal(_number, _frame):
        nonlocal interrupted
        interrupted = True

    previous = {sig: signal.signal(sig, on_signal) for sig in (signal.SIGINT, signal.SIGTERM)}
    old_umask = os.umask(0o077)
    try:
        # On macOS the independent cleanup owns the workspace. In particular,
        # don't remove fixture paths if we could not drain a registered group.
        workspace = nullcontext(parent) if macos else tempfile.TemporaryDirectory(
            prefix="gate3-", dir=parent)
        with workspace as directory:
            record["stage"] = "prepare_nats"
            version = nats_version()
            record["nats_version"] = version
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
                download_nats(version, nats_platform(), binary, announce=False)

            def run_gate(stage, command, seconds):
                record["stage"] = stage
                return gate3_command(command, env, work, lambda: interrupted, seconds,
                                     canary=stage == "canary", registry=registry)

            banner = run_gate("check_nats_version", [str(binary), "--version"], 15)
            if banner.strip() != f"nats-server: v{version}":
                raise Gate3Failure(Gate3Reason.INVALID_VERSION)
            record["stage"] = "prepare_fixtures"
            env["PATH"] = str(work) + os.pathsep + env["PATH"]
            fixtures = work / "acl"
            fixtures.mkdir()
            cases_path = work / "cases.jsonl"
            cases_path.touch()
            env["KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES"] = str(fixtures)
            if switchover:
                case_env, test, validate = "KANADE_GATE4_SWITCHOVER_CASES", GATE4_SWITCHOVER_TEST, gate4_switchover_cases
            elif rotation:
                case_env, test, validate = "KANADE_GATE4_CASES", GATE4_TEST, gate4_cases
            else:
                case_env, test, validate = "KANADE_GATE3_CASES", GATE3_TEST, gate3_cases
            env[case_env] = str(cases_path)

            try:
                run_gate("render_installer_acl", ["bash", "deploy/test-nats-auth-mode.sh", str(fixtures)], 90)
                metadata = run_gate("cargo_metadata", ["cargo", "metadata", "--locked",
                                                       "--no-deps", "--format-version", "1"], 30)
                cargo_info = next((line for line in metadata.splitlines() if line.startswith("{")), "{}")
                profile = Path(json.loads(cargo_info)["target_directory"]) / "debug"
                run_gate("build_binaries", ["cargo", "build", "--locked", "-p", "kanade-backend",
                                            "-p", "kanade-agent", "-p", "kanade"], 1800)
                record["stage"] = "stage_binaries"
                # The Agent removes interrupted-upgrade siblings of its own
                # executable on boot. Run the copy, not the shared build.
                shutil.copy2(profile / "kanade-agent", work / "kanade-agent")
                for name in ("kanade-backend", "kanade"):
                    (work / name).symlink_to(profile / name)
                env["KANADE_GATE3_AGENT_BIN"] = str(work / "kanade-agent")
                record["binary_versions"] = {}
                for name in ("kanade-backend", "kanade-agent", "kanade"):
                    version_line = run_gate("check_binary_versions", [str(work / name), "--version"], 15).strip()
                    if not gate3_token(version_line, re.escape(name) + r" [0-9]+\.[0-9]+\.[0-9]+"):
                        raise Gate3Failure(Gate3Reason.INVALID_VERSION)
                    record["binary_versions"][name] = version_line.split()[1]
                output = run_gate("canary", ["cargo", "test", "--locked", "-p", "kanade-agent", "--test",
                                             "nats_role_conformance", test, "--", "--ignored", "--exact"], 900)
            finally:
                cases_complete = validate(cases_path, record["cases"])
            if not gate3_counts(output):
                raise Gate3Failure(Gate3Reason.INVALID_RESULT)
            if not cases_complete:
                raise Gate3Failure(Gate3Reason.INVALID_EVIDENCE)
            record["test_counts"] = {"passed": 1, "failed": 0, "ignored": 0}
            if interrupted:
                raise Gate3Failure(Gate3Reason.INTERRUPTED)
            record["stage"] = "cleanup"
    finally:
        os.umask(old_umask)
        for sig, handler in previous.items():
            signal.signal(sig, handler)


WINDOWS_GATE4_ROOT = "KANADE_GATE4_WINDOWS_ROOT"
WINDOWS_GATE4_OWNER = "KANADE_GATE4_WINDOWS_OWNER"
WINDOWS_GATE4_ATTEMPT = "KANADE_GATE4_WINDOWS_ATTEMPT"
WINDOWS_GATE4_CLEANUP = ROOT / "scripts" / "ci" / "cleanup-gate4-windows.ps1"


def gate4_windows_command(command, env, timeout, *, cancelled, work=None, canary=False):
    # Provision/validate/cleanup must not write a log under the managed root.
    with (tempfile.TemporaryFile(mode="w+", encoding="utf-8", errors="replace") if work is None else
          (work / "command.log").open("w+", encoding="utf-8", errors="replace")) as log:
        try:
            status = windows_job.run(command, cwd=ROOT, env=env, log=log,
                                     timeout=timeout, cancelled=cancelled)
        except windows_job.CleanupError:
            raise Gate3Failure(Gate3Reason.CLEANUP_FAILED) from None
        except windows_job.SupervisionError:
            raise Gate3Failure(Gate3Reason.SUPERVISION_UNAVAILABLE) from None
        except windows_job.Interrupted:
            raise Gate3Failure(Gate3Reason.INTERRUPTED) from None
        except subprocess.TimeoutExpired:
            raise Gate3Failure(Gate3Reason.DEADLINE_EXCEEDED) from None
        except OSError:
            raise Gate3Failure(Gate3Reason.SPAWN_FAILED) from None
        log.seek(0)
        if status:
            reason = Gate3Reason.COMMAND_FAILED
            if work is None:
                for line in log:
                    if re.fullmatch(r"Gate 4 cleanup detail: check=[a-z_]+ hresult=[0-9A-F]{8}"
                                    r"(?: win32_error=-?[0-9]{1,10})?\n?", line):
                        print(line.rstrip(), file=sys.stderr)
            elif canary:
                for line in log:
                    if line.startswith("test result: FAILED."):
                        reason = Gate3Reason.TEST_FAILED
                    location = re.fullmatch(
                        r"thread '[^'\r\n]+' \(\d+\) panicked at "
                        r"crates[\\/]kanade-agent[\\/]tests[\\/]nats_role_conformance"
                        r"(?:[\\/](publisher_trust_(?:gate3|gate4|gate4_windows|root_switchover)))?"
                        r"\.rs:(\d{1,5}):\d{1,5}:\n?", line)
                    if location:
                        module, number = location.groups()
                        print(f"Gate 4 assertion: {module or 'nats_role_conformance'}.rs:{number}",
                              file=sys.stderr)
            raise Gate3Failure(reason)
        return log.read() if work is not None else ""


def gate4_windows_workspace(work, env, timeout, *options):
    return gate4_windows_command(
        ["pwsh", "-NoProfile", "-NonInteractive", "-File", str(WINDOWS_GATE4_CLEANUP),
         "-RunRoot", str(work), *options], env, timeout, cancelled=lambda: False)


def gate4_windows_result(output, test):
    return (gate3_counts(output)
            and re.findall(r"^test (\S+) \.\.\. ok[ \t\r]*$", output, re.MULTILINE) == [test])


def windows_cargo_binaries(output, binaries):
    # Cargo reports the real artifact paths even with a managed target dir,
    # configured target triple or build directory, including cached builds.
    paths = {}
    for line in output.splitlines():
        if line.startswith("{"):
            artifact = json.loads(line)
            if artifact.get("reason") == "compiler-artifact" and artifact.get("executable"):
                target = artifact["target"]
                if target["kind"] == ["bin"] and target["name"] in binaries:
                    paths[target["name"]] = ROOT / artifact["executable"]
    if paths.keys() != set(binaries):
        raise Gate3Failure(Gate3Reason.INVALID_RESULT)
    return paths


def run_publisher_trust_gate4_windows(record, work, outer_env, cancelled, *, switchover):
    def run_gate(stage, command, seconds):
        record["stage"] = stage
        return gate4_windows_command(command, env, seconds, cancelled=cancelled, work=work,
                                     canary=stage == "canary")

    env = {key: value for key, value in outer_env.items() if not key.startswith("KANADE_")
           and key not in ("GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR")}
    temp = str(work / "tmp")
    env.update(TEMP=temp, TMP=temp, TMPDIR=temp, CARGO_TERM_COLOR="never", NO_COLOR="1", CI="true")
    record["stage"] = "identify_run"
    arch, os_version = platform.machine(), platform.version()
    if not (gate3_token(arch, r"[A-Za-z0-9_]{1,24}")
            and gate3_token(os_version, r"[0-9][A-Za-z0-9.+_-]{0,127}")):
        raise Gate3Failure(Gate3Reason.INVALID_VERSION)
    record.update(os="windows", os_version=os_version, arch=arch)
    tested_sha = run_gate("identify_run", ["git", "rev-parse", "HEAD"], 15).strip()
    gate3_checkout_identity(record, tested_sha, hosted=outer_env.get("GITHUB_ACTIONS") == "true")
    record["stage"] = "prepare_nats"
    version = nats_version()
    record["nats_version"] = version
    bin_dir = work / "bin"
    bin_dir.mkdir()
    binary = bin_dir / "nats-server.exe"
    if source := outer_env.get("KANADE_TEST_NATS_SERVER"):
        shutil.copy2(Path(source).resolve(strict=True), binary)
    else:
        download_nats(version, nats_platform(), binary, announce=False)
    env.update(PATH=str(bin_dir) + os.pathsep + env.get("PATH", ""),
               NATS_SERVER_BIN=str(binary), NATS_SERVER_VERSION=version)
    if run_gate("check_nats_version", [str(binary), "--version"], 15).strip() != f"nats-server: v{version}":
        raise Gate3Failure(Gate3Reason.INVALID_VERSION)

    record["stage"] = "prepare_fixtures"
    fixtures = work / "acl"
    fixtures.mkdir()
    env["KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES"] = str(fixtures)
    env[WINDOWS_GATE4_ROOT] = str(work)
    if switchover:
        case_env, test, validate = "KANADE_GATE4_SWITCHOVER_CASES", GATE4_SWITCHOVER_TEST, gate4_switchover_cases
    else:
        case_env, test, validate = "KANADE_GATE4_CASES", GATE4_TEST, gate4_cases
    cases_path = work / "cases.jsonl"
    cases_path.touch()
    env[case_env] = str(cases_path)
    try:
        run_gate("render_installer_acl", ["pwsh", "-NoProfile", "-NonInteractive", "-File",
                                         "scripts/deploy/nats-users.Tests.ps1", "-AclFixtures", str(fixtures)], 90)
        if not (fixtures / "enabled.conf").is_file():
            raise Gate3Failure(Gate3Reason.INVALID_RESULT)
        cargo_build = ["cargo", "build", "--locked", "--message-format=json"]
        backend = run_gate("build_binaries", [*cargo_build, "--release", "-p", "kanade-backend",
                                               "--bin", "kanade-backend"], 1800)
        clients = run_gate("build_binaries", [*cargo_build, "-p", "kanade-agent", "-p", "kanade",
                                               "--bin", "kanade-agent", "--bin", "kanade"], 1800)
        record["stage"] = "stage_binaries"
        binaries = windows_cargo_binaries(backend, ("kanade-backend",))
        binaries.update(windows_cargo_binaries(clients, ("kanade-agent", "kanade")))
        for name, artifact in binaries.items():
            shutil.copy2(artifact, bin_dir / f"{name}.exe")
        env["KANADE_GATE3_AGENT_BIN"] = str(bin_dir / "kanade-agent.exe")
        env["KANADE_CONFORMANCE_BACKEND_BIN"] = str(bin_dir / "kanade-backend.exe")
        record["binary_versions"] = {}
        for name in binaries:
            banner = run_gate("check_binary_versions", [str(bin_dir / f"{name}.exe"), "--version"], 15).strip()
            if not gate3_token(banner, re.escape(name) + r" [0-9]+\.[0-9]+\.[0-9]+"):
                raise Gate3Failure(Gate3Reason.INVALID_VERSION)
            record["binary_versions"][name] = banner.split()[1]
        output = run_gate("canary", ["cargo", "test", "--locked", "-p", "kanade-agent", "--test",
                                     "nats_role_conformance", test, "--", "--ignored", "--exact"], 900)
    finally:
        cases_complete = validate(cases_path, record["cases"])
    if not gate4_windows_result(output, test):
        raise Gate3Failure(Gate3Reason.INVALID_RESULT)
    if not cases_complete:
        raise Gate3Failure(Gate3Reason.INVALID_EVIDENCE)
    record["test_counts"] = {"passed": 1, "failed": 0, "ignored": 0}
    if cancelled():
        raise Gate3Failure(Gate3Reason.INTERRUPTED)
    record["stage"] = "cleanup"


def publisher_trust_gate4_windows(evidence_path, *, switchover):
    env = os.environ.copy()
    try:
        program_data = Path(env["PROGRAMDATA"]).resolve(strict=True)
        scope = env.get(WINDOWS_GATE4_ROOT)
        if scope is None:
            work = program_data / f"kanade-gate4-{uuid.uuid4().hex}"
            env[WINDOWS_GATE4_OWNER] = uuid.uuid4().hex
            env[WINDOWS_GATE4_ATTEMPT] = uuid.uuid4().hex
        else:
            work = Path(scope)
        if (not work.is_absolute() or work.parent != program_data
                or not gate3_token(work.name, r"kanade-gate4-[0-9a-f]{32}")
                or not gate3_token(env.get(WINDOWS_GATE4_OWNER), r"[0-9a-f]{32}")
                or not gate3_token(env.get(WINDOWS_GATE4_ATTEMPT), r"[0-9a-f]{32}")):
            raise ValueError("invalid Gate 4 root")
    except (KeyError, OSError, ValueError):
        print("Gate 4 failed: stage=prepare_workspace reason=operation_failed", file=sys.stderr)
        return 1

    # The workflow keeps these outside the root. Also handle local callers
    # with TEMP/TMP pointing into the run tree: cleanup cannot use that tree.
    for key in ("TEMP", "TMP", "TMPDIR"):
        if (value := env.get(key)) and Path(value).absolute().is_relative_to(work):
            env[key] = str(program_data)

    staging = work.with_name(f"{work.name}-staging-{env[WINDOWS_GATE4_OWNER]}")
    claim = staging.with_name(f"{staging.name}-claim-{env[WINDOWS_GATE4_ATTEMPT]}")
    interrupted = False

    def on_signal(_number, _frame):
        nonlocal interrupted
        interrupted = True

    attempted = acquired = False

    def cleanup():
        try:
            if acquired:
                gate4_windows_workspace(work, env, 180)
                return not work.exists() and not staging.exists() and not claim.exists()
            if attempted and claim.exists():
                gate4_windows_workspace(work, env, 180, "-AfterProvisionFailure")
                return not staging.exists() and not claim.exists()
            return True
        except (Gate3Failure, OSError, ValueError):
            return False

    def run(record):
        nonlocal attempted, acquired
        record["stage"] = "prepare_workspace"
        if sys.version_info < (3, 11):
            raise Gate3Failure(Gate3Reason.UNSUPPORTED_HOST)
        attempted = True
        gate4_windows_workspace(work, env, 60, "-Provision")
        acquired = True
        run_publisher_trust_gate4_windows(record, work, env, lambda: interrupted, switchover=switchover)

    signals = (signal.SIGINT, signal.SIGTERM)
    if hasattr(signal, "SIGBREAK"):
        signals += (signal.SIGBREAK,)
    previous = {sig: signal.signal(sig, on_signal) for sig in signals}
    try:
        try:
            destinations = [evidence_path]
            if summary := env.get("GITHUB_STEP_SUMMARY"):
                destinations.append(Path(summary))
            for path in destinations:
                if any(candidate.is_relative_to(scope) for candidate in (path.absolute(), path.resolve())
                       for scope in (work, staging, claim)):
                    raise ValueError("Gate 4 evidence must be outside the run scope")
        except (OSError, RuntimeError, ValueError):
            return gate3_report_failure(4)
        cases = GATE4_SWITCHOVER_CASES if switchover else GATE4_CASES
        return publisher_trust_canary(evidence_path, 4, cases, run, cleanup=cleanup,
                                      cancelled=lambda: interrupted)
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def gate4_windows_cleanup_failure(record=None):
    if record and "reason" in record:
        next_case = f" next_case={record['next_case']}" if "next_case" in record else ""
        print(f"Gate 4 before cleanup: stage={record['stage']} reason={record['reason']}{next_case}",
              file=sys.stderr)
    print("Gate 4 failed: stage=cleanup reason=cleanup_failed", file=sys.stderr)
    return 1


def publisher_trust_gate3(evidence_path):
    return publisher_trust_canary(evidence_path, 3, GATE3_CASES, run_publisher_trust_gate3)


def publisher_trust_gate4(evidence_path):
    if sys.platform == "win32":
        return publisher_trust_gate4_windows(evidence_path, switchover=False)
    return publisher_trust_canary(evidence_path, 4, GATE4_CASES,
                                  lambda record: run_publisher_trust_gate3(record, rotation=True))


def publisher_trust_gate4_switchover(evidence_path):
    if sys.platform == "win32":
        return publisher_trust_gate4_windows(evidence_path, switchover=True)
    return publisher_trust_canary(evidence_path, 4, GATE4_SWITCHOVER_CASES,
                                  lambda record: run_publisher_trust_gate3(record, switchover=True))


def publisher_trust_canary(evidence_path, gate, cases, run_canary, *, cleanup=None, cancelled=None):
    try:
        evidence_path.unlink(missing_ok=True)
    except (OSError, ValueError):
        if cleanup is not None and not cleanup():
            return gate4_windows_cleanup_failure()
        return gate3_report_failure(gate)
    record = {"stage": "startup", "passed": False, "cases": []}
    try:
        run_canary(record)
    except Gate3Failure as error:
        record["reason"] = error.reason.value
        if (error.reason in (Gate3Reason.TEST_FAILED, Gate3Reason.INVALID_EVIDENCE)
                and len(record["cases"]) < len(cases)):
            record["next_case"] = cases[len(record["cases"])]
    except Exception:
        # The canary owns its failure boundary. Neither I/O diagnostics nor child
        # output may reach the console or the uploaded report.
        record["reason"] = Gate3Reason.OPERATION_FAILED.value
    else:
        record.update(stage="complete", passed=True)
    if cleanup is not None:
        if not cleanup() or record.get("reason") == Gate3Reason.CLEANUP_FAILED.value:
            return gate4_windows_cleanup_failure(record)
        if record["passed"] and cancelled():
            record.update(stage="cleanup", passed=False, reason=Gate3Reason.INTERRUPTED.value)
    draft = None
    try:
        serialized = json.dumps(record, indent=2) + "\n"
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", delete=False,
                                         prefix=f".gate{gate}-report-", dir=evidence_path.parent) as out:
            draft = Path(out.name)
            out.write(serialized)
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            # The summary is written before the artifact is committed; it
            # must not announce success if the final replacement fails.
            summary_record = {key: value for key, value in record.items() if key != "passed"}
            with Path(summary).open("a", encoding="utf-8") as out:
                out.write(f"### Publisher trust delivery — Gate {gate}\n\n"
                          "Check the job result and published artifact for the final verdict.\n\n"
                          "```json\n" + json.dumps(summary_record, indent=2) + "\n```\n")
        os.replace(draft, evidence_path)
    except (OSError, ValueError):
        if draft is not None:
            try:
                draft.unlink(missing_ok=True)
            except OSError:
                pass  # The unpublished file is private and not an upload target.
        return gate3_report_failure(gate)
    if not record["passed"]:
        next_case = f" next_case={record['next_case']}" if "next_case" in record else ""
        print(f"Gate {gate} failed: stage={record['stage']} reason={record['reason']}{next_case}",
              file=sys.stderr)
    return int(not record["passed"])


def gate3_report_failure(gate):
    print(f"Gate {gate} failed: stage=write_report reason=operation_failed", file=sys.stderr)
    return 1


def cleanup_publisher_trust_gate3():
    try:
        parent = groups.mac_work_parent(os.environ["GATE3_WORK_PARENT"])
        groups.cleanup_workspace(parent)
        shutil.rmtree(parent)
    except (KeyError, OSError, RuntimeError, ValueError):
        print("Gate 3 failed: stage=cleanup reason=cleanup_failed", file=sys.stderr)
        return 1
    return 0


def cli(argv=None):
    # Preserve the caller's console encoding without losing diagnostics that
    # cannot be represented in it.
    sys.stdout.reconfigure(errors="backslashreplace")
    sys.stderr.reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--windows-publisher-trust", action="store_true",
                      help="run elevated Windows NTFS and CLI tests without NATS")
    mode.add_argument("--publisher-trust-mirror", action="store_true",
                      help="run Unix Backend mirror tests with the pinned nats-server on PATH")
    mode.add_argument("--publisher-trust-gate3", type=Path, metavar="EVIDENCE_JSON",
                      help="run the Linux or macOS arm64 delivery canary and write sanitized evidence")
    mode.add_argument("--publisher-trust-gate4", type=Path, metavar="EVIDENCE_JSON",
                      help="run publisher rotation and revocation in the delivery canary harness")
    mode.add_argument("--publisher-trust-gate4-switchover", type=Path, metavar="EVIDENCE_JSON",
                      help="run the publisher root switchover canary and write sanitized evidence")
    mode.add_argument("--publisher-trust-gate3-cleanup", action="store_true",
                      help="clean up the disposable macOS Gate 3 workspace")
    args = parser.parse_args(argv)
    if args.publisher_trust_gate3_cleanup:
        return cleanup_publisher_trust_gate3()
    if args.publisher_trust_gate3 is not None:
        return publisher_trust_gate3(args.publisher_trust_gate3)
    if args.publisher_trust_gate4 is not None:
        return publisher_trust_gate4(args.publisher_trust_gate4)
    if args.publisher_trust_gate4_switchover is not None:
        return publisher_trust_gate4_switchover(args.publisher_trust_gate4_switchover)
    try:
        if args.windows_publisher_trust:
            return windows_publisher_trust()
        return main(mirror_only=args.publisher_trust_mirror)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError,
            tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(cli())
