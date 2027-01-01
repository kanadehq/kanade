"""外部サービスなしで空振り検出を検証する。"""

from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
import errno
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "magi_e2e", Path(__file__).with_name("magi-e2e.py"))
e2e = importlib.util.module_from_spec(spec)
spec.loader.exec_module(e2e)


def output(running, passed, ignored=0):
    return (f"running {running} tests\n"
            f"test result: ok. {passed} passed; 0 failed; {ignored} ignored;\n")


class Gate3DiagnosticsTests(unittest.TestCase):
    def test_gate3_injected_failures_publish_only_allowlisted_diagnostics(self):
        sha = "a" * 40
        secret = "private_test_password_and_payload"
        identity = {
            "root_id": "ed25519:" + sha + "a" * 24, "trust_set": "gate3-fixture",
            "sequence": 1, "revision": 1, "canonical_digest": "b" * 64,
        }
        baseline = {"case": "independent_baseline_and_explicit_init", "passed": True,
                    "details": identity}
        for kind, stage, reason in (
            ("prepare", "prepare_nats", "operation_failed"),
            ("version", "check_nats_version", "invalid_version"),
            ("hung_version", "check_nats_version", "deadline_exceeded"),
            ("interrupted_version", "check_nats_version", "interrupted"),
            ("installer", "render_installer_acl", "command_failed"),
            ("test", "canary", "test_failed"),
            ("evidence", "canary", "invalid_evidence"),
        ):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "debug").mkdir()
                (root / "debug" / "kanade-agent").touch()
                evidence, summary = root / "evidence.json", root / "summary.md"
                stdout, stderr = io.StringIO(), io.StringIO()
                real_command = e2e.gate3_command
                real_signal_group = e2e.groups.signal_group
                real_popen = subprocess.Popen
                children = {}

                def spawn(*args, **kwargs):
                    child = real_popen(*args, **kwargs)
                    children[child.pid] = child
                    if kind == "interrupted_version":
                        signal.raise_signal(signal.SIGTERM)
                    return child

                def terminate(pid, sig):
                    if os.name != "nt":
                        real_signal_group(pid, sig)
                    elif children[pid].poll() is None:
                        children[pid].terminate()

                def command(args, env, work, cancelled, seconds, *, canary, registry):
                    if args[0] == "bash" and kind != "installer":
                        return ""
                    if args[:2] == ["cargo", "metadata"]:
                        return json.dumps({"target_directory": str(root)})
                    if args[:2] == ["cargo", "build"]:
                        return ""
                    if args[-1] == "--version":
                        name = Path(args[0]).name
                        if name == "nats-server":
                            if kind in ("hung_version", "interrupted_version"):
                                return real_command(
                                    [sys.executable, "-c", "import time; time.sleep(30)"],
                                    env, work, cancelled, 0.1 if kind == "hung_version" else seconds,
                                    canary=False)
                            return secret if kind == "version" else "nats-server: v2.14.3"
                        return f"{name} 0.116.0"
                    if canary:
                        with Path(env["KANADE_GATE3_CASES"]).open("w", encoding="utf-8") as cases:
                            cases.write(json.dumps(baseline) + "\n")
                            cases.write(json.dumps({"case": "connected", "passed": True,
                                                    "details": {"payload": secret}}) + "\n")
                        if kind == "evidence":
                            return output(1, 1)
                    message = f'panicked at crates/kanade-agent/tests/{secret}.rs:1:2'
                    child = ("import sys; print(sys.argv[1]); print(sys.argv[2], file=sys.stderr); "
                             "print(sys.argv[3]); sys.exit(101)")
                    return real_command(
                        [sys.executable, "-c", child, secret, message, "test result: FAILED."],
                        env, work, cancelled, seconds, canary=canary)

                overrides = {
                    "GATE3_WORK_PARENT": tmp, "GATE3_PR_HEAD_SHA": sha,
                    "GATE3_JOB_URL": "https://github.com/example/repo/actions/runs/1/job/2",
                    "GITHUB_RUN_ATTEMPT": "1", "GITHUB_STEP_SUMMARY": str(summary),
                    "KANADE_TEST_NATS_SERVER": "",
                }
                with patch.dict(os.environ, overrides), patch.object(e2e.sys, "platform", "linux"), \
                        patch.object(e2e.platform, "machine", return_value="x86_64"), \
                        patch.object(e2e.platform, "release", return_value="6.12.0"), \
                        patch.object(e2e.ctypes, "CDLL") as libc, \
                        patch.object(e2e.subprocess, "check_output", return_value=sha), \
                        patch.object(e2e, "download_nats", side_effect=OSError(secret) if kind == "prepare" else None), \
                        patch.object(e2e, "nats_platform"), \
                        patch.object(Path, "symlink_to"), patch.object(e2e.groups, "signal_group", side_effect=terminate), \
                        patch.object(e2e.subprocess, "Popen", side_effect=spawn), \
                        patch.object(e2e.signal, "SIGKILL", 9, create=True), \
                        patch.object(e2e, "reap_adopted_children"), \
                        patch.object(e2e, "gate3_command", side_effect=command), \
                        redirect_stdout(stdout), redirect_stderr(stderr):
                    libc.return_value.prctl.return_value = 0
                    self.assertEqual(e2e.publisher_trust_gate3(evidence), 1)

                if kind in ("hung_version", "interrupted_version"):
                    self.assertEqual(len(children), 1)
                    self.assertIsNotNone(next(iter(children.values())).returncode)
                artifact_text = evidence.read_text(encoding="utf-8")
                summary_text = summary.read_text(encoding="utf-8")
                report = json.loads(artifact_text)
                self.assertFalse(report["passed"])
                self.assertEqual((report["stage"], report["reason"]), (stage, reason))
                prefix = [baseline] if stage == "canary" else []
                self.assertEqual(report["cases"], prefix)
                self.assertEqual(report.get("next_case"), "connected" if prefix else None)
                next_case = " next_case=connected" if prefix else ""
                self.assertEqual(stderr.getvalue(), f"Gate 3 failed: stage={stage} reason={reason}{next_case}\n")
                self.assertEqual(stdout.getvalue(), "")
                summary_report = json.loads(summary_text.split("```json\n", 1)[1].split("```", 1)[0])
                self.assertEqual(summary_report, {k: v for k, v in report.items() if k != "passed"})
                for public in (stdout.getvalue(), stderr.getvalue(), artifact_text, summary_text):
                    self.assertNotIn(secret, public)
                    self.assertNotIn("panicked at", public)

    def test_gate3_report_write_failures_remove_stale_pass_before_running(self):
        secret = "private I/O diagnostic"
        for failure in ("json_write", "json_close", "summary_write", "summary_close", "replace"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                evidence, summary = root / "evidence.json", root / "summary.md"
                evidence.write_text('{"passed":true}\n', encoding="utf-8")
                stderr = io.StringIO()
                open_path = Path.open
                open_draft = tempfile.NamedTemporaryFile

                class FailedWriter:
                    def __init__(self, real):
                        self.real = real

                    def __enter__(self):
                        self.real.__enter__()
                        self.name = self.real.name
                        return self

                    def write(self, text):
                        if failure.endswith("_close"):
                            return self.real.write(text)
                        self.real.write(text[:8])
                        raise OSError(secret)

                    def __exit__(self, *exc):
                        self.real.__exit__(*exc)
                        if failure.endswith("_close"):
                            raise OSError(secret)

                def open_summary(path, *args, **kwargs):
                    out = open_path(path, *args, **kwargs)
                    if path == summary and failure.startswith("summary_"):
                        return FailedWriter(out)
                    return out

                def draft(*args, **kwargs):
                    out = open_draft(*args, **kwargs)
                    return FailedWriter(out) if failure.startswith("json_") else out

                def run(_record):
                    self.assertFalse(evidence.exists())

                def replace(*_args):
                    raise OSError(secret)

                with patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)), \
                        patch.object(e2e, "run_publisher_trust_gate3", side_effect=run), \
                        patch.object(Path, "open", open_summary), \
                        patch.object(tempfile, "NamedTemporaryFile", side_effect=draft), \
                        patch.object(os, "replace", replace if failure == "replace" else os.replace), \
                        redirect_stderr(stderr):
                    self.assertEqual(e2e.publisher_trust_gate3(evidence), 1)

                self.assertFalse(evidence.exists())
                self.assertEqual(list(root.glob(".gate3-report-*")), [])
                if summary.exists():
                    self.assertNotIn('"passed": true', summary.read_text(encoding="utf-8"))
                self.assertEqual(stderr.getvalue(),
                                 "Gate 3 failed: stage=write_report reason=operation_failed\n")

    def test_gate3_rejects_intel_macos_before_starting(self):
        with patch.object(e2e.sys, "platform", "darwin"), \
                patch.object(e2e.platform, "machine", return_value="x86_64"):
            with self.assertRaises(e2e.Gate3Failure) as rejected:
                e2e.run_publisher_trust_gate3({})
        self.assertIs(rejected.exception.reason, e2e.Gate3Reason.UNSUPPORTED_HOST)


class Gate4EvidenceTests(unittest.TestCase):
    @staticmethod
    def rows():
        def state(sequence):
            return {"root_id": "ed25519:" + "a" * 64, "trust_set": "gate3-fixture",
                    "sequence": sequence, "revision": sequence + 10,
                    "canonical_digest": str(sequence) * 64}

        overlap, revoked = state(2), state(3)
        both = {"old": "accepted", "new": "accepted"}
        cutover = {"old": "revoked", "new": "accepted"}
        offline = dict(cutover, offline_sync="broker_unreachable")
        details = [
            {"state": overlap, "hosts": {"a": dict(both, readback_ms=120_000),
                                         "b": dict(both, readback_ms=0)}},
            {"state": revoked, "updated_hosts": 1,
             "hosts": {"a": dict(cutover, status="updated", readback_ms=1),
                       "b": dict(both, status="not_yet_updated", retained=dict(overlap))},
             "notice": "Revocation is not immediate for a disconnected host."},
            {"state": dict(revoked), "updated_hosts": 2, "hosts": {"b": dict(cutover, readback_ms=120_000)}},
            {"retained": dict(revoked), "hosts": {"a": dict(offline), "b": dict(offline)}},
            {"candidate": state(4), "retained": dict(revoked), "hosts": {"a": "conflict", "b": "conflict"}},
            {"candidate": state(5), "retained": dict(revoked), "hosts": {"a": "conflict", "b": "conflict"}},
        ]
        return [{"case": case, "passed": True, "details": row}
                for case, row in zip(e2e.GATE4_CASES, details)]

    def test_gate4_evidence_rejects_incomplete_out_of_order_or_unsubstantiated_results(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cases.jsonl"
            valid = self.rows()

            def verify(rows, expected, prefix_length):
                path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
                accepted = []
                self.assertIs(e2e.gate4_cases(path, accepted), expected)
                self.assertEqual(accepted, valid[:prefix_length])

            verify(valid, True, 6)
            verify(valid[:-1], False, 5)
            verify(valid + valid[:1], False, 6)
            verify([valid[1], valid[0], *valid[2:]], False, 0)
            missing_attempt = deepcopy(valid)
            del missing_attempt[3]["details"]["hosts"]["b"]["offline_sync"]
            verify(missing_attempt, False, 3)
            for index, keys, value in (
                (0, ("hosts", "b", "readback_ms"), 120_001),
                (1, ("updated_hosts",), 2),
                (1, ("updated_hosts",), True),
                (1, ("hosts", "b", "status"), "updated"),
                (1, ("hosts", "b", "retained", "sequence"), 3),
                (1, ("state", "root_id"), "ed25519:" + "b" * 64),
                (2, ("hosts", "b", "readback_ms"), 120_001),
                (2, ("state", "revision"), 13.0),
                (3, ("hosts", "b", "old"), "accepted"),
                (3, ("hosts", "a", "offline_sync"), "worker_started"),
                (4, ("candidate", "sequence"), 3),
                (5, ("candidate", "revision"), 14),
                (5, ("retained", "canonical_digest"), "5" * 64),
            ):
                with self.subTest(case=valid[index]["case"], keys=keys, value=value):
                    rows = deepcopy(valid)
                    target = rows[index]["details"]
                    for key in keys[:-1]:
                        target = target[key]
                    target[keys[-1]] = value
                    verify(rows, False, index)

    def test_gate4_invalid_row_is_not_published_in_report_or_summary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path, report, summary = (root / name for name in ("cases", "report", "summary"))
            rows = self.rows()
            secret = "unallowlisted test payload"
            rows[1]["details"]["hosts"]["b"]["extra"] = secret
            path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

            def run(record, *, rotation):
                self.assertTrue(rotation)
                record["stage"] = "canary"
                if not e2e.gate4_cases(path, record["cases"]):
                    raise e2e.Gate3Failure(e2e.Gate3Reason.INVALID_EVIDENCE)

            stderr = io.StringIO()
            with patch.object(e2e, "run_publisher_trust_gate3", side_effect=run), \
                    patch.object(e2e.sys, "platform", "linux"), \
                    patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)), redirect_stderr(stderr):
                self.assertEqual(e2e.publisher_trust_gate4(report), 1)
            raw = report.read_text(encoding="utf-8")
            observed = json.loads(raw)
            self.assertFalse(observed["passed"])
            self.assertEqual(observed["cases"], rows[:1])
            self.assertEqual(observed["next_case"], "revocation_with_offline_host")
            self.assertEqual(stderr.getvalue(), "Gate 4 failed: stage=canary reason=invalid_evidence "
                             "next_case=revocation_with_offline_host\n")
            for text in (raw, summary.read_text(encoding="utf-8"), stderr.getvalue()):
                self.assertNotIn(secret, text)


class Gate4SwitchoverEvidenceTests(unittest.TestCase):
    @staticmethod
    def rows():
        def state(generation, root, sequence, revision, digest):
            return {"generation": generation, "root_id": "ed25519:" + root * 64,
                    "trust_set": "gate3-fixture", "sequence": sequence, "revision": revision,
                    "canonical_digest": digest * 64}

        old = state(1, "a", 4, 2, "a")
        init = state(2, "b", 5, 1, "b")
        new = state(2, "b", 6, 2, "c")
        offline = {"offline_sync": "broker_unreachable", "revoked": "refused", "active": "accepted"}
        cases = [
            ("old_cas_unresolved", {"current": old, "decision": "blocked"}),
            ("old_writer_fenced", {"current": old, "decision": "broker_readback_after_fence"}),
            ("stale_current_refused", {"current": old, "hosts": {"a": "root_mismatch", "b": "root_mismatch"},
                                       "mirror": "verification_failed"}),
            ("key_only_deletion_refused", {"generation": 1, "last_sequence": 2, "messages": 0,
                                           "mirror": "current_missing", "initialize": "not_pristine"}),
            ("administrative_baseline_refused", {"generation": 2, "messages": 0, "last_sequence": 0,
                                                 "reasons": ["sequence_not_above_floor", "issued_at_below_floor",
                                                             "missing_observed_revocation"]}),
            ("new_generation_initialized", {"state": init, "prior_messages": 0, "prior_last_sequence": 0}),
            ("prepared_hosts_resumed", {"state": new, "hosts": {
                "a": {"status": "switched", "readback_ms": 0},
                "b": {"status": "switched", "readback_ms": 120_000},
                "c": {"status": "not_switched", "reason": "root_mismatch",
                      "retained": state(1, "a", 2, 1, "d")}}}),
            ("offline_restart", {"retained": new, "hosts": {"a": offline, "b": offline}}),
        ]
        for case, candidate, reason in (
            ("old_root_refused", state(2, "a", 7, 3, "e"), "root_mismatch"),
            ("lower_sequence_refused", state(2, "b", 5, 4, "1"), "rollback"),
            ("dropped_revocation_refused", state(2, "b", 8, 5, "f"), "conflict"),
        ):
            cases.append((case, {"candidate": candidate, "retained": new, "hosts": {"a": reason, "b": reason}}))
        return [{"case": case, "passed": True, "details": row} for case, row in cases]

    def test_gate4_switchover_evidence_requires_ordered_and_linked_observations(self):
        valid = self.rows()
        lines = [json.dumps(row) + "\n" for row in valid]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cases.jsonl"

            def verify(observed, passed, length):
                path.write_text("".join(observed), encoding="utf-8")
                accepted = []
                self.assertIs(e2e.gate4_switchover_cases(path, accepted), passed)
                self.assertEqual(accepted, valid[:length])

            verify(lines, True, 11)
            verify(lines[:-1], False, 10)
            verify(lines + lines[:1], False, 11)
            verify([lines[1], lines[0], *lines[2:]], False, 0)
            duplicate = list(lines)
            duplicate[6] = duplicate[6].replace('"readback_ms": 0', '"readback_ms": -1, "readback_ms": 0')
            verify(duplicate, False, 6)
            for index, keys, value in (
                (0, ("current", "generation"), True),
                (1, ("current", "revision"), 2.0),
                (2, ("current", "canonical_digest"), "f" * 64),
                (2, ("mirror",), "root_mismatch"),
                (2, ("hosts", "a"), "verification_failed"),
                (3, ("last_sequence",), 4),
                (3, ("messages",), False),
                (4, ("last_sequence",), 1),
                (4, ("reasons",), ["sequence_not_above_floor", "issued_at_below_floor"]),
                (5, ("prior_last_sequence",), 1),
                (5, ("state", "root_id"), "ed25519:" + "a" * 64),
                (5, ("state", "canonical_digest"), "a" * 64),
                (6, ("hosts", "a", "readback_ms"), True),
                (6, ("hosts", "b", "readback_ms"), 120_001),
                (6, ("hosts", "c", "retained", "revision"), 0),
                (6, ("hosts", "c", "retained", "root_id"), "ed25519:" + "b" * 64),
                (6, ("hosts", "c", "retained", "canonical_digest"), "c" * 64),
                (7, ("hosts", "a", "revoked"), "accepted"),
                (7, ("retained", "sequence"), 5),
                (8, ("candidate", "root_id"), "ed25519:" + "b" * 64),
                (9, ("candidate", "canonical_digest"), "b" * 64),
                (10, ("candidate", "canonical_digest"), "1" * 64),
                (10, ("candidate", "canonical_digest"), "e" * 64),
                (10, ("hosts", "b"), "rollback"),
            ):
                with self.subTest(case=valid[index]["case"], keys=keys, value=value):
                    # Round trip just the row so editing a repeated observation
                    # cannot change its source identity in an earlier row.
                    row = json.loads(lines[index])
                    target = row["details"]
                    for key in keys[:-1]:
                        target = target[key]
                    target[keys[-1]] = value
                    verify([*lines[:index], json.dumps(row) + "\n", *lines[index + 1:]], False, index)

    def test_gate4_switchover_runner_only_publishes_verified_prefix(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            profile = root / "debug"
            profile.mkdir()
            (profile / "kanade-agent").touch()
            report, summary = root / "report.json", root / "summary.md"
            valid = self.rows()
            invalid = deepcopy(valid[6])
            secret = "unallowlisted switchover payload"
            invalid["details"]["hosts"]["c"]["extra"] = secret

            def command(args, env, _work, _cancelled, _seconds, *, canary, registry):
                if args[-1] == "--version":
                    name = Path(args[0]).name
                    return "nats-server: v2.14.3" if name == "nats-server" else f"{name} 0.116.0"
                if args[:2] == ["cargo", "metadata"]:
                    return json.dumps({"target_directory": str(root)})
                if canary:
                    self.assertEqual(args[-5:], ["nats_role_conformance",
                                                 "gate3::gate4::switchover::root_switchover_canary",
                                                 "--", "--ignored", "--exact"])
                    self.assertNotIn("KANADE_GATE3_CASES", env)
                    self.assertNotIn("KANADE_GATE4_CASES", env)
                    Path(env["KANADE_GATE4_SWITCHOVER_CASES"]).write_text(
                        "".join(json.dumps(row) + "\n" for row in [*valid[:6], invalid, *valid[7:]]),
                        encoding="utf-8")
                    return output(1, 1)
                return ""

            env = {"PATH": os.defpath, "GATE3_WORK_PARENT": str(root), "GITHUB_STEP_SUMMARY": str(summary),
                   "KANADE_GATE3_CASES": secret, "KANADE_GATE4_CASES": secret}
            with patch.dict(os.environ, env, clear=True), patch.object(e2e.sys, "platform", "linux"), \
                    patch.object(e2e.platform, "machine", return_value="x86_64"), \
                    patch.object(e2e.platform, "release", return_value="6.12.0"), \
                    patch.object(e2e.ctypes, "CDLL") as libc, \
                    patch.object(e2e.subprocess, "check_output", return_value="a" * 40), \
                    patch.object(e2e, "nats_version", return_value="2.14.3"), \
                    patch.object(e2e, "nats_platform"), patch.object(e2e, "download_nats"), \
                    patch.object(Path, "symlink_to"), patch.object(e2e, "gate3_command", side_effect=command), \
                    io.TextIOWrapper(io.BytesIO(), encoding="utf-8") as stdout, redirect_stdout(stdout), \
                    io.TextIOWrapper(io.BytesIO(), encoding="utf-8") as stderr, redirect_stderr(stderr):
                libc.return_value.prctl.return_value = 0
                self.assertEqual(e2e.cli(["--publisher-trust-gate4-switchover", str(report)]), 1)
                stderr.seek(0)
                diagnostics = stderr.read()

            raw = report.read_text(encoding="utf-8")
            observed = json.loads(raw)
            self.assertFalse(observed["passed"])
            self.assertEqual(observed["cases"], valid[:6])
            self.assertEqual(observed["next_case"], "prepared_hosts_resumed")
            self.assertEqual(diagnostics, "Gate 4 failed: stage=canary reason=invalid_evidence "
                             "next_case=prepared_hosts_resumed\n")
            for text in (raw, summary.read_text(encoding="utf-8"), diagnostics):
                self.assertNotIn(secret, text)


class Gate4WindowsTests(unittest.TestCase):
    def exercise(self, *, switchover=False, provided=True, cleanup_ok=True, valid_identity=True, push=False):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            work = base / ("kanade-gate4-" + "e" * 32)
            report, summary = base / "evidence.json", base / "summary.md"
            report.write_text("stale evidence", encoding="utf-8")
            sha = "a" * 40
            job_url = "https://github.com/owner/repo/actions/runs/12/job/34"
            case_env, case, rows, invoke = (
                ("KANADE_GATE4_SWITCHOVER_CASES", e2e.GATE4_SWITCHOVER_TEST,
                 Gate4SwitchoverEvidenceTests.rows(), e2e.publisher_trust_gate4_switchover)
                if switchover else
                ("KANADE_GATE4_CASES", e2e.GATE4_TEST,
                 Gate4EvidenceTests.rows(), e2e.publisher_trust_gate4))
            env = {
                "PROGRAMDATA": str(base), "GITHUB_STEP_SUMMARY": str(summary), "PATH": os.defpath,
                "GITHUB_RUN_ATTEMPT": "3", "GITHUB_ACTIONS": "true",
                "CARGO_TARGET_DIR": str(base / "managed-target"), "KANADE_GATE3_CASES": "must be stripped",
            }
            if push:
                env.update(GITHUB_EVENT_NAME="push", GITHUB_SHA=sha)
            else:
                env.update(GITHUB_EVENT_NAME="pull_request", GITHUB_SHA="c" * 40,
                           GATE3_PR_HEAD_SHA=sha, GATE3_JOB_URL=job_url)
            if provided:
                env[e2e.WINDOWS_GATE4_ROOT] = str(work)
                env[e2e.WINDOWS_GATE4_OWNER] = "a" * 32
                env[e2e.WINDOWS_GATE4_ATTEMPT] = "b" * 32
            source_nats = base / "pinned-nats.exe"
            source_nats.write_bytes(b"pinned nats")
            env["KANADE_TEST_NATS_SERVER"] = str(source_nats)
            bin_dir = work / "bin"

            def artifact(name, profile):
                path = base / "managed-target" / "custom-target" / profile / f"{name}.exe"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(profile.encode("ascii") + b" " + name.encode("ascii"))
                return json.dumps({"reason": "compiler-artifact", "executable": str(path),
                                   "target": {"name": name, "kind": ["bin"]}})

            def command(args, child_env, _timeout, *, cancelled, work=None, canary=False):
                self.assertFalse(cancelled())
                if args[0] == "pwsh" and args[4] == str(e2e.WINDOWS_GATE4_CLEANUP):
                    self.assertIsNone(work)
                    self.assertEqual(args[5:7], ["-RunRoot", str(bin_dir.parent)])
                    self.assertEqual(child_env[e2e.WINDOWS_GATE4_OWNER], ("a" if provided else "e") * 32)
                    self.assertEqual(child_env[e2e.WINDOWS_GATE4_ATTEMPT], ("b" if provided else "e") * 32)
                    if args[7:] == ["-Provision"]:
                        (bin_dir.parent / "tmp").mkdir(parents=True)
                    else:
                        self.assertEqual(args[7:], [])
                        self.assertFalse(report.exists())
                        self.assertFalse(summary.exists())
                        if not cleanup_ok:
                            raise e2e.Gate3Failure(e2e.Gate3Reason.COMMAND_FAILED)
                        shutil.rmtree(bin_dir.parent)
                    return ""
                self.assertEqual(work, bin_dir.parent)
                self.assertEqual(child_env["TEMP"], str(work / "tmp"))
                self.assertEqual(child_env["TMP"], child_env["TEMP"])
                if args[0] == "git":
                    return sha if valid_identity else "b" * 40
                self.assertTrue(valid_identity, "must not enter setup for a different checkout")
                if args[-1] == "--version":
                    binary = Path(args[0])
                    if binary.name == "nats-server.exe":
                        self.assertEqual(binary.read_bytes(), b"pinned nats")
                        return "nats-server: v2.14.3"
                    return f"{binary.stem} 0.116.0"
                if args[0] == "pwsh":
                    self.assertEqual(args[4], "scripts/deploy/nats-users.Tests.ps1")
                    self.assertEqual(child_env["NATS_SERVER_BIN"], str(bin_dir / "nats-server.exe"))
                    (Path(args[-1]) / "enabled.conf").write_text("from installer", encoding="utf-8")
                    return ""
                if args[:2] == ["cargo", "build"]:
                    self.assertEqual(child_env["CARGO_TARGET_DIR"], env["CARGO_TARGET_DIR"])
                    if "--release" in args:
                        self.assertEqual(args[-4:], ["-p", "kanade-backend", "--bin", "kanade-backend"])
                        return artifact("kanade-backend", "release")
                    return "\n".join(artifact(name, "debug") for name in ("kanade-agent", "kanade"))
                self.assertTrue(canary)
                self.assertEqual(args[-5:], ["nats_role_conformance", case, "--", "--ignored", "--exact"])
                self.assertEqual(child_env[e2e.WINDOWS_GATE4_ROOT], str(work))
                self.assertNotIn(e2e.WINDOWS_GATE4_OWNER, child_env)
                self.assertNotIn(e2e.WINDOWS_GATE4_ATTEMPT, child_env)
                self.assertEqual(Path(child_env["KANADE_CONFORMANCE_BACKEND_BIN"]).read_bytes(),
                                 b"release kanade-backend")
                self.assertEqual(Path(child_env["KANADE_GATE3_AGENT_BIN"]).read_bytes(), b"debug kanade-agent")
                self.assertEqual((bin_dir / "kanade.exe").read_bytes(), b"debug kanade")
                acl = Path(child_env["KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES"]) / "enabled.conf"
                self.assertEqual(acl.read_text(encoding="utf-8"), "from installer")
                self.assertNotIn("KANADE_GATE3_CASES", child_env)
                self.assertNotIn("KANADE_GATE4_CASES" if switchover else "KANADE_GATE4_SWITCHOVER_CASES", child_env)
                Path(child_env[case_env]).write_text("".join(json.dumps(row) + "\n" for row in rows),
                                                      encoding="utf-8")
                return f"test {case} ... ok\n" + output(1, 1)

            diagnostics = io.StringIO()
            with patch.dict(os.environ, env, clear=True), patch.object(e2e.sys, "platform", "win32"), \
                    patch.object(e2e.platform, "machine", return_value="AMD64"), \
                    patch.object(e2e.platform, "version", return_value="10.0.26300"), \
                    patch.object(e2e.uuid, "uuid4", return_value=e2e.uuid.UUID(hex="e" * 32)), \
                    patch.object(e2e, "nats_version", return_value="2.14.3"), \
                    patch.object(e2e, "gate4_windows_command", side_effect=command), redirect_stderr(diagnostics):
                self.assertEqual(invoke(report), int(not (cleanup_ok and valid_identity)))

            self.assertEqual(work.exists(), not cleanup_ok)
            if not cleanup_ok:
                self.assertFalse(report.exists())
                self.assertFalse(summary.exists())
                before = "" if valid_identity else "Gate 4 before cleanup: stage=identify_run reason=identity_mismatch\n"
                self.assertEqual(diagnostics.getvalue(), before + "Gate 4 failed: stage=cleanup reason=cleanup_failed\n")
                return
            result = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(result["passed"], valid_identity)
            if valid_identity:
                self.assertEqual(result["cases"], rows)
                self.assertEqual(result["os"], "windows")
                self.assertEqual(result["tested_sha"], sha)
                self.assertEqual(result["pr_head_sha"], None if push else sha)
                self.assertEqual(result["job_url"], None if push else job_url)
                self.assertEqual(result["run_attempt"], "3")
            else:
                self.assertEqual(result["reason"], "identity_mismatch")
                self.assertEqual(result["cases"], [])

    def test_gate4_windows_provision_failure_only_collects_its_staging(self):
        for failure in ("report_inside_scope", "root_conflict", "staging_conflict", "interrupted_provision"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                base = Path(directory).resolve()
                work = base / ("kanade-gate4-" + "e" * 32)
                staging = base / f"{work.name}-staging-{'a' * 32}"
                claim = base / f"{staging.name}-claim-{'b' * 32}"
                if failure == "staging_conflict":
                    staging.mkdir()
                elif failure != "interrupted_provision":
                    work.mkdir()
                report = work / "report.json" if failure == "report_inside_scope" else base / "report.json"
                env = {"PROGRAMDATA": str(base), e2e.WINDOWS_GATE4_ROOT: str(work),
                       e2e.WINDOWS_GATE4_OWNER: "a" * 32, e2e.WINDOWS_GATE4_ATTEMPT: "b" * 32}

                def workspace_command(path, _env, _timeout, option):
                    self.assertEqual(path, work)
                    if option == "-Provision":
                        if failure == "interrupted_provision":
                            claim.mkdir()
                            staging.mkdir()
                            (staging / "owner.txt").write_text("partial", encoding="utf-8")
                        raise e2e.Gate3Failure(e2e.Gate3Reason.COMMAND_FAILED)
                    self.assertEqual(option, "-AfterProvisionFailure")
                    self.assertTrue(claim.is_dir())
                    shutil.rmtree(staging)
                    claim.rmdir()

                with patch.dict(os.environ, env, clear=True), \
                        patch.object(e2e, "gate4_windows_workspace", side_effect=workspace_command) as workspace, \
                        redirect_stderr(io.StringIO()):
                    self.assertEqual(e2e.publisher_trust_gate4_windows(report, switchover=False), 1)
                if failure == "report_inside_scope":
                    workspace.assert_not_called()
                    self.assertFalse(report.exists())
                else:
                    expected = ["-Provision"]
                    if failure == "interrupted_provision":
                        expected.append("-AfterProvisionFailure")
                    self.assertEqual([call.args[-1] for call in workspace.call_args_list], expected)
                    self.assertFalse(json.loads(report.read_text(encoding="utf-8"))["passed"])
                self.assertFalse(claim.exists())
                self.assertEqual(staging.exists(), failure == "staging_conflict")
                self.assertEqual(work.exists(), failure in ("report_inside_scope", "root_conflict"))

    def test_gate4_windows_rejects_missing_ignored_and_wrong_test(self):
        case = e2e.GATE4_TEST
        self.assertTrue(e2e.gate4_windows_result(f"test {case} ... ok\n" + output(1, 1), case))
        for summary in (
            output(0, 0),
            f"test {case} ... ignored\n" + output(1, 0, 1),
            "test another_case ... ok\n" + output(1, 1),
            output(1, 1),
        ):
            with self.subTest(summary=summary):
                self.assertFalse(e2e.gate4_windows_result(summary, case))

    def test_hosted_rotation_runs_and_reports_after_cleanup(self):
        self.exercise()

    def test_hosted_push_uses_the_workflow_commit_without_pr_only_metadata(self):
        self.exercise(push=True)

    def test_local_switchover_uses_the_provisioned_scope_and_its_own_evidence(self):
        self.exercise(switchover=True, provided=False)

    def test_cleanup_failure_publishes_neither_evidence_nor_summary(self):
        self.exercise(cleanup_ok=False)

    def test_checkout_mismatch_fails_before_starting_fixtures(self):
        self.exercise(valid_identity=False)

    def test_cleanup_failure_preserves_the_earlier_failure_reason(self):
        self.exercise(cleanup_ok=False, valid_identity=False)

    def test_gate4_windows_failure_details_do_not_expose_raw_output(self):
        with tempfile.TemporaryDirectory() as directory:
            for work, text, expected in (
                (None, "Gate 4 cleanup detail: check=root_removal hresult=80070020\n",
                 "Gate 4 cleanup detail: check=root_removal hresult=80070020\n"),
                (None, "Gate 4 cleanup detail: check=agent_cache hresult=80004005 win32_error=5\n"
                 "Gate 4 cleanup detail: check=agent_cache hresult=80004005 win32_error=5 private text\n",
                 "Gate 4 cleanup detail: check=agent_cache hresult=80004005 win32_error=5\n"),
                (Path(directory),
                 "thread 'test' (47) panicked at crates\\kanade-agent\\tests\\"
                 "nats_role_conformance\\publisher_trust_gate4.rs:123:4:\ntest result: FAILED.\n",
                 "Gate 4 assertion: publisher_trust_gate4.rs:123\n"),
            ):
                def fail(_command, *, log, **_):
                    log.write("fixture payload and local path must stay private\n" + text)
                    log.flush()
                    return 1

                diagnostics = io.StringIO()
                with patch.object(e2e.windows_job, "run", side_effect=fail), redirect_stderr(diagnostics):
                    with self.assertRaises(e2e.Gate3Failure) as failure:
                        e2e.gate4_windows_command([], {}, 5, cancelled=lambda: False, work=work,
                                                  canary=work is not None)
                reason = e2e.Gate3Reason.COMMAND_FAILED if work is None else e2e.Gate3Reason.TEST_FAILED
                self.assertEqual(failure.exception.reason, reason)
                self.assertEqual(diagnostics.getvalue(), expected)


@unittest.skipUnless(os.name == "nt", "requires Windows Job Objects")
class Gate4WindowsJobTests(unittest.TestCase):
    def test_job_drains_descendants_on_success_and_timeout(self):
        import _winapi

        descendant = """
import os, sys, time
from pathlib import Path
Path(sys.argv[1]).write_text(str(os.getpid()))
time.sleep(15)
"""
        leader = """
import subprocess, sys, time
from pathlib import Path
subprocess.Popen([sys.executable, '-c', sys.argv[1], sys.argv[2]],
                 creationflags=subprocess.CREATE_NEW_PROCESS_GROUP)
while not Path(sys.argv[2]).exists():
    time.sleep(0.01)
if sys.argv[3] == 'timeout':
    time.sleep(15)
"""
        for mode in ("success", "timeout"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                ready = root / "descendant-pid"
                command = [sys.executable, "-c", leader, descendant, str(ready), mode]
                with (root / "commands.log").open("w+") as log:
                    kwargs = dict(cwd=root, env=os.environ.copy(), log=log, cancelled=lambda: False)
                    if mode == "timeout":
                        with self.assertRaises(subprocess.TimeoutExpired):
                            e2e.windows_job.run(command, timeout=3, **kwargs)
                    else:
                        self.assertEqual(e2e.windows_job.run(command, timeout=5, **kwargs), 0)
                pid = int(ready.read_text(encoding="utf-8"))
                try:
                    handle = _winapi.OpenProcess(0x00100000, False, pid)  # SYNCHRONIZE
                except OSError as error:
                    self.assertEqual(error.winerror, 87)  # exited PID no longer exists
                else:
                    try:
                        self.assertEqual(_winapi.WaitForSingleObject(handle, 0), 0)
                    finally:
                        _winapi.CloseHandle(handle)


GROUP_WORKER = """
import os, signal, sys, time
from pathlib import Path
signal.signal(signal.SIGTERM, signal.SIG_IGN)
ready = Path(sys.argv[1])
signal.signal(signal.SIGUSR1, lambda *_: ready.with_suffix('.alive').touch())
staged = ready.with_suffix('.tmp')
staged.write_text(str(os.getpid()))
staged.replace(ready)
time.sleep(25)
"""

GROUP_LEADER = """
import subprocess, sys, time
from pathlib import Path
worker, ready, mode = sys.argv[1:]
if mode == 'killed':
    subprocess.Popen([sys.executable, '-c', worker, ready + '-detached'], start_new_session=True)
subprocess.Popen([sys.executable, '-c', worker, ready])
while not Path(ready).exists():
    time.sleep(0.01)
if mode != 'complete':
    time.sleep(25)
"""

GROUP_SUPERVISOR = """
import os, signal, sys
from pathlib import Path
from gate3_process_groups import REGISTRY
from test_magi_e2e import e2e, GROUP_LEADER, GROUP_WORKER
work, mode = Path(sys.argv[1]), sys.argv[2]
registry = work / REGISTRY
registry.mkdir(mode=0o700)
interrupted = False
def on_signal(*_):
    global interrupted
    interrupted = True
signal.signal(signal.SIGTERM, on_signal)
try:
    e2e.gate3_command([sys.executable, '-c', GROUP_LEADER, GROUP_WORKER,
                       str(work / 'ready'), mode], os.environ, work,
                      lambda: interrupted, 3 if mode == 'deadline' else 20, registry=registry)
except e2e.Gate3Failure as error:
    print(error.reason.value)
    sys.exit(1)
"""


@unittest.skipUnless(os.name == "posix", "requires POSIX process groups")
class Gate3ProcessGroupTests(unittest.TestCase):
    def test_gate3_darwin_eperm_requires_confirming_the_group_is_gone(self):
        for zombie_only in (True, False):
            with self.subTest(zombie_only=zombie_only), tempfile.TemporaryDirectory() as directory:
                work = Path(directory)
                pgid = os.getpgrp() + 1
                entry = work / str(pgid)
                entry.mkdir()
                now = 0.0
                signals = []

                def sleep(delay):
                    nonlocal now
                    now += delay

                def killpg(group, sig):
                    self.assertEqual(group, pgid)
                    signals.append(sig)
                    if zombie_only and signals == [signal.SIGTERM, 0, 0]:
                        raise ProcessLookupError(errno.ESRCH, "zombie reaped")
                    raise PermissionError(errno.EPERM, "group could not be signalled")

                with patch.object(sys, "platform", "darwin"), \
                        patch.object(os, "killpg", side_effect=killpg), \
                        patch.object(time, "monotonic", side_effect=lambda: now), \
                        patch.object(time, "sleep", side_effect=sleep), \
                        patch.object(e2e.groups, "spawn") as spawn:
                    child = spawn.return_value
                    child.pid = pgid
                    child.wait.return_value = 0

                    def run():
                        e2e.gate3_command(["unused"], {}, work, lambda: False, 30, registry=work)

                    if zombie_only:
                        run()
                        self.assertFalse(entry.exists())
                        self.assertEqual(child.poll.call_count, 2)
                    else:
                        with self.assertRaises(e2e.Gate3Failure) as failure:
                            run()
                        self.assertIs(failure.exception.reason, e2e.Gate3Reason.CLEANUP_FAILED)
                        self.assertTrue(entry.exists())
                        self.assertEqual([sig for sig in signals if sig],
                                         [signal.SIGTERM, signal.SIGKILL])
                        self.assertEqual(now, 5)

    def test_gate3_payload_cannot_start_if_group_registration_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            marker = work / "ran"
            # Nothing can be registered beneath a nonexistent registry.
            with self.assertRaises(FileNotFoundError):
                e2e.groups.spawn([sys.executable, "-c", "from pathlib import Path; "
                                  "import sys; Path(sys.argv[1]).touch()", str(marker)],
                                 work / "missing")
            self.assertFalse(marker.exists())

    def test_gate3_groups_are_reclaimed_even_after_the_leader_or_supervisor_exits(self):
        for mode, reason in (("complete", ""), ("deadline", "deadline_exceeded"),
                             ("interrupt", "interrupted"), ("killed", None)):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                work = Path(directory)
                registry = work / e2e.groups.REGISTRY
                supervisor = subprocess.Popen(
                    [sys.executable, "-c", GROUP_SUPERVISOR, str(work), mode],
                    cwd=Path(__file__).resolve().parent, stdout=subprocess.PIPE, text=True)
                try:
                    ready = work / "ready"
                    end = time.monotonic() + 5
                    while not ready.exists() and supervisor.poll() is None and time.monotonic() < end:
                        time.sleep(0.02)
                    self.assertTrue(ready.exists(), "grandchild never reached readiness")
                    entries = list(registry.iterdir())
                    self.assertEqual(len(entries), 1)
                    pgid = int(entries[0].name)
                    if mode == "interrupt":
                        supervisor.terminate()
                    elif mode == "killed":
                        escaped = work / "ready-detached"
                        while not escaped.exists() and time.monotonic() < end:
                            time.sleep(0.02)
                        detached = int(escaped.read_text())
                        supervisor.kill()
                    stdout, _ = supervisor.communicate(timeout=8)
                    if mode == "killed":
                        self.assertEqual(supervisor.returncode, -signal.SIGKILL)
                        self.assertTrue(e2e.groups.signal_group(pgid, 0))
                        e2e.groups.cleanup_workspace(work)
                        self.assertTrue(e2e.groups.signal_group(detached, signal.SIGUSR1))
                        end = time.monotonic() + 2
                        alive = escaped.with_suffix(".alive")
                        while not alive.exists() and time.monotonic() < end:
                            time.sleep(0.02)
                        self.assertTrue(alive.exists(), "unregistered group did not survive cleanup")
                    else:
                        self.assertEqual(supervisor.returncode, int(bool(reason)), stdout)
                        self.assertEqual(stdout.strip(), reason)
                        self.assertEqual(list(registry.iterdir()), [])
                    self.assertFalse(e2e.groups.signal_group(pgid, 0))
                finally:
                    if supervisor.poll() is None:
                        supervisor.kill()
                        supervisor.communicate(timeout=5)
                    escaped = work / "ready-detached"
                    if escaped.exists():
                        e2e.groups.signal_group(int(escaped.read_text()), signal.SIGKILL)
                    e2e.groups.cleanup_workspace(work)


class E2eTests(unittest.TestCase):
    def test_gate3_counts_require_exactly_one_executed_test(self):
        self.assertTrue(e2e.gate3_counts(output(1, 1)))
        for result in (output(0, 0), output(1, 0, 1), output(2, 2),
                       output(1, 1) * 2):
            with self.subTest(result=result):
                self.assertFalse(e2e.gate3_counts(result))

    def test_empty_ignored_only_and_mismatched_counts_fail(self):
        for text in ("", output(0, 0), output(5, 0, 5), output(5, 4),
                     output(2, 3), output(1, 1) + "running 2 tests\n",
                     "test result: ok. 2 passed; 0 failed; 0 ignored;\n"):
            with self.subTest(text=text):
                self.assertFalse(e2e.executed_tests(text))

    def test_multiple_harness_counts_are_aggregated(self):
        self.assertTrue(e2e.executed_tests(output(2, 2) + output(6, 6)))
        self.assertTrue(e2e.executed_tests(output(0, 0) + output(3, 3)))
        self.assertFalse(e2e.executed_tests(output(2, 2) + output(6, 0, 6)))
        self.assertFalse(e2e.executed_tests(output(2, 3) + output(6, 5)))

    def test_child_failure_is_preserved(self):
        with patch.object(e2e.subprocess, "run", return_value=
                          subprocess.CompletedProcess([], 17, output(2, 2))):
            self.assertEqual(e2e.run(["cargo"], {}), 17)

    def test_success_exit_with_no_execution_fails(self):
        with patch.object(e2e.subprocess, "run", return_value=
                          subprocess.CompletedProcess([], 0, output(0, 0))):
            self.assertEqual(e2e.run(["cargo"], {}), 1)

    @staticmethod
    def named_ok(prefix, names):
        cases = [prefix + case for case in names]
        # A required case that was filtered out instead of run: the counts
        # still agree, so only the names catch it.
        filtered = (output(len(cases) - 1, len(cases) - 1)
                    + "".join(f"test {case} ... ok\n" for case in cases[1:]))
        return (output(len(cases), len(cases))
                + "".join(f"test {case} ... ok\n" for case in cases)), filtered

    def test_windows_trust_requires_every_elevated_harness(self):
        build = subprocess.CompletedProcess([], 0)
        store_ok, store_filtered = self.named_ok(e2e.WINDOWS_STORE_TRUST_FILTER,
                                                 e2e.WINDOWS_STORE_TRUST_CASES)
        agent_ok, agent_filtered = self.named_ok(e2e.WINDOWS_AGENT_TRUST_FILTER,
                                                 e2e.WINDOWS_AGENT_TRUST_CASES)
        mirror_ok, mirror_filtered = self.named_ok(e2e.WINDOWS_BACKEND_MIRROR_FILTER,
                                                   e2e.WINDOWS_BACKEND_MIRROR_CASES)
        # A failed harness stops before the next one; the builds sit between
        # the Backend mirror harness and the Agent harness.
        for shared, cli, mirror, agent, expected, reached in (
            (store_ok, output(2, 2), mirror_ok, agent_ok, 0, 6),
            (output(0, 0), output(2, 2), mirror_ok, agent_ok, 1, 1),
            (store_filtered, output(2, 2), mirror_ok, agent_ok, 1, 1),
            (store_ok, output(2, 1, 1), mirror_ok, agent_ok, 1, 2),
            (store_ok, output(2, 2), output(0, 0), agent_ok, 1, 3),
            (store_ok, output(2, 2), output(2, 1, 1), agent_ok, 1, 3),
            (store_ok, output(2, 2), mirror_filtered, agent_ok, 1, 3),
            (store_ok, output(2, 2), mirror_ok, output(0, 0), 1, 6),
            (store_ok, output(2, 2), mirror_ok, output(2, 1, 1), 1, 6),
            (store_ok, output(2, 2), mirror_ok, agent_filtered, 1, 6),
        ):
            results = [subprocess.CompletedProcess([], 0, out)
                       for out in (shared, cli, mirror)]
            results += [build, build, subprocess.CompletedProcess([], 0, agent)]
            results = results[:reached]
            with self.subTest(shared=shared, cli=cli, mirror=mirror, agent=agent), \
                    patch.object(e2e.os, "name", "nt"), \
                    patch.object(e2e, "prepare_nats", return_value={}), \
                    patch.object(e2e, "measurement_file", return_value="measurements"), \
                    patch.object(e2e, "print_measurements") as printed, \
                    patch.object(e2e.subprocess, "run", side_effect=results) as calls:
                self.assertEqual(e2e.windows_publisher_trust(), expected)
            self.assertEqual(calls.call_count, reached)
            # Measurements are printed whenever the measured harnesses ran.
            self.assertEqual(printed.call_count, int(reached >= 3))
            if reached >= 3:
                mirror_command = calls.call_args_list[2].args[0]
                self.assertIn(e2e.WINDOWS_BACKEND_MIRROR_FILTER, mirror_command)
                self.assertIn("--include-ignored", mirror_command)
                self.assertEqual(
                    calls.call_args_list[2].kwargs["env"]["KANADE_TRUST_MEASUREMENTS"],
                    "measurements")
            if reached == 6:
                self.assertIn("--release", calls.call_args_list[4].args[0])
                agent_command = calls.call_args_list[5].args[0]
                self.assertIn(e2e.WINDOWS_AGENT_TRUST_FILTER, agent_command)
                self.assertIn("--include-ignored", agent_command)
                env = calls.call_args_list[5].kwargs["env"]
                self.assertEqual(env["KANADE_CONFORMANCE_BACKEND_BIN"],
                                 e2e.release_backend({}))
                self.assertEqual(env["KANADE_TRUST_MEASUREMENTS"], "measurements")

    def test_windows_trust_stops_when_a_build_fails(self):
        store, _ = self.named_ok(e2e.WINDOWS_STORE_TRUST_FILTER, e2e.WINDOWS_STORE_TRUST_CASES)
        mirror, _ = self.named_ok(e2e.WINDOWS_BACKEND_MIRROR_FILTER,
                                  e2e.WINDOWS_BACKEND_MIRROR_CASES)
        for builds in ([subprocess.CompletedProcess([], 101)],
                       [subprocess.CompletedProcess([], 0),
                        subprocess.CompletedProcess([], 101)]):
            with self.subTest(builds=len(builds)), \
                    patch.object(e2e.os, "name", "nt"), \
                    patch.object(e2e, "prepare_nats", return_value={}), \
                    patch.object(e2e, "measurement_file", return_value="measurements"), \
                    patch.object(e2e, "print_measurements"), \
                    patch.object(e2e.subprocess, "run", side_effect=[
                        subprocess.CompletedProcess([], 0, store),
                        subprocess.CompletedProcess([], 0, output(2, 2)),
                        subprocess.CompletedProcess([], 0, mirror),
                        *builds,
                    ]):
                self.assertEqual(e2e.windows_publisher_trust(), 101)

    def test_windows_trust_measurements_are_printed_and_removed(self):
        path = e2e.measurement_file()
        with open(path, "w", encoding="utf-8") as out:
            out.write('{"case":"x","secs":1.5}\n')
        with patch("builtins.print") as printed:
            e2e.print_measurements(path)
        printed.assert_called_once_with('MEASUREMENT {"case":"x","secs":1.5}', flush=True)
        self.assertFalse(os.path.exists(path))

    def test_stage_filters_and_socket_opt_in(self):
        commands = list(e2e.commands())
        if e2e.os.name == "posix":
            self.assertEqual(commands[0], ["python3", "tools/nats-identity/verify.py"])
        publication = next(cmd for cmd in commands if "api::agent_releases" in cmd)
        self.assertIn("--ignored", publication)
        for module in ("package_manifest", "publisher_trust", "package_admission"):
            self.assertTrue(any(module + "::tests::" in cmd for cmd in commands))

    def test_mirror_only_rejects_zero_tests_in_each_group(self):
        filters = (
            "publisher_trust_mirror::broker::tests::",
            "projector::nats_conns::tests::publisher_trust_dedicated_user_preserves_backend_auth_audit",
            "api::app_artifacts::tests::signed::"
            "publisher_trust_mirror_offline_expiry_does_not_change_signed_upload_or_readback",
            "publisher_trust_mirror::tests::contended_store_does_not_delay_shutdown",
        )
        for missing in (*filters, None):
            def cargo(command, **kwargs):
                test_filter = command[command.index("--") - 1]
                return subprocess.CompletedProcess(
                    command, 0, output(0, 0) if missing == test_filter else output(1, 1))

            with self.subTest(missing=missing), patch.object(e2e.os, "name", "posix"), \
                    patch.object(e2e, "check_nats"), \
                    patch.object(e2e.subprocess, "run", side_effect=cargo):
                self.assertEqual(e2e.main(mirror_only=True), int(missing is not None))

    def test_unsupported_python_fails_before_preparing_external_tools(self):
        with patch.object(e2e.sys, "version_info", (3, 9)), \
                patch.object(e2e, "prepare_nats") as prepare:
            with self.assertRaisesRegex(ValueError, "Python 3.11"):
                e2e.main()
            prepare.assert_not_called()

    def test_client_lifecycle_is_required_nonempty_coverage(self):
        commands = list(e2e.commands())
        self.assertTrue(any("client_lifecycle::" in cmd for cmd in commands))
        self.assertTrue(any("startup::" in cmd and "session::" in cmd for cmd in commands))
        self.assertTrue(any("macos_lifecycle::" in cmd for cmd in commands))

    def test_deployment_artifact_delivery_is_required_coverage(self):
        commands = list(e2e.commands())
        backend = next(cmd for cmd in commands if "api::agent_releases" in cmd)
        self.assertIn("deployment_artifacts::tests::", backend)
        agent = next(cmd for cmd in commands
                     if "native_install::acquire::source::nats::" in cmd)
        self.assertIn("--ignored", agent)
        self.assertTrue(any("deployment_artifact_acl_is_an_exact_one_grant_opt_in" in cmd
                            and "--exact" in cmd for cmd in commands))

    def test_deployment_publish_retry_is_required_nonempty_coverage(self):
        name = ("deploy_dispatch::tests::"
                "publish_retry_reuses_committed_bytes_and_stops_on_revoke_expiry_and_rotation")
        command = next(cmd for cmd in e2e.commands() if name in cmd)
        self.assertEqual(command[command.index("--") + 1:], ["--ignored", "--exact"])

    def test_scheduler_startup_retry_is_required_coverage(self):
        command = next(cmd for cmd in e2e.commands() if "scheduler::tests::" in cmd)
        self.assertEqual(command[command.index("--") + 1:], ["--ignored"])

    def test_typed_deployment_unix_filters_are_required_coverage(self):
        for name, platform, unit, broker in (
                ("posix", "linux", True, True),
                ("posix", "darwin", True, False),
                ("nt", "win32", False, False)):
            with self.subTest(platform=platform), patch.object(e2e.os, "name", name), \
                    patch.object(e2e.sys, "platform", platform):
                commands = list(e2e.commands())
                self.assertEqual(unit, ["cargo", "test", "-p", "kanade-agent", "--bins",
                                        "--", "typed_deploy"] in commands)
                self.assertEqual(broker, any("nats_role_conformance" in cmd
                                             and "typed_deploy::" in cmd
                                             and "--ignored" in cmd for cmd in commands))

    def test_nats_version_matches_actual_ci_pin(self):
        for version, valid in (("2.14.3", True), ("0.0.0", False)):
            with self.subTest(version=version), patch.object(
                e2e.subprocess, "run", return_value=subprocess.CompletedProcess(
                    [], 0, f"nats-server: v{version}\n")):
                if valid:
                    e2e.check_nats()
                else:
                    with self.assertRaises(ValueError):
                        e2e.check_nats()

    def test_broker_version_check_uses_child_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / ("nats-server.exe" if os.name == "nt" else "nats-server")
            binary.touch()
            binary.chmod(0o755)
            env = dict(os.environ, PATH=tmp)
            with patch.object(e2e.subprocess, "run", return_value=
                              subprocess.CompletedProcess([], 0, "nats-server: v2.14.3\n")) as run:
                e2e.check_nats(env=env)
            self.assertEqual(Path(run.call_args.args[0][0]), binary)


class LegacyLocaleTests(unittest.TestCase):
    def test_runner_under_legacy_locale(self):
        # The child uses the real workflow and real subprocess output, but
        # replaces the network/tool preparation and Cargo commands.
        program = r"""
import importlib.util
import os
import sys

sys.path.insert(0, os.path.dirname(sys.argv[1]))
spec = importlib.util.spec_from_file_location("magi_e2e", sys.argv[1])
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)
assert runner.nats_version() == "2.14.3"
try:
    runner.check_nats(sys.executable)
except ValueError:
    pass
else:
    raise AssertionError("wrong broker version accepted")

def offline_main(mirror_only=False):
    payload = "\u65e5\u672c\u8a9e \U0001f680\n".encode("utf-8") + b"\xff\n"
    payload += b"running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n"
    command = [sys.executable, "-c",
               f"import sys; sys.stdout.buffer.write({payload!r}); sys.exit({sys.argv[2]})"]
    return runner.run(command, os.environ.copy())

runner.main = offline_main
sys.exit(runner.cli([]))
"""
        env = dict(os.environ, PYTHONUTF8="0", PYTHONIOENCODING="cp932:strict",
                   PYTHONCOERCECLOCALE="0", LC_ALL="C")
        for code in (0, 17):
            with self.subTest(code=code):
                result = subprocess.run(
                    [sys.executable, "-X", "warn_default_encoding", "-W",
                     "error::EncodingWarning", "-c", program, e2e.__file__, str(code)],
                    env=env, capture_output=True)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertIn("日本語".encode("cp932") + b" \\U0001f680", result.stdout)
                self.assertIn(b"\\ufffd", result.stdout)
                self.assertIn(b"1 passed; 0 failed; 0 ignored;", result.stdout)


class NatsSetupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.cache = self.root / "target/magi-tools/nats/2.14.3/linux-amd64/bin/nats-server"
        patcher = patch.object(e2e, "ROOT", self.root)
        patcher.start()
        self.addCleanup(patcher.stop)
        for target, value in (("nats_version", "2.14.3"), ("nats_platform", "linux-amd64")):
            patcher = patch.object(e2e, target, return_value=value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def download(self, version, host, destination):
        self.assertEqual((version, host), ("2.14.3", "linux-amd64"))
        destination.write_bytes(b"pinned broker")

    def test_wrong_global_version_downloads_and_prepends_only_child_path(self):
        env = {"PATH": "/global/bin"}
        with patch.object(e2e.shutil, "which", return_value="/global/bin/nats-server"), \
                patch.object(e2e, "check_nats", side_effect=[ValueError("wrong version"), None, None]) as check, \
                patch.object(e2e, "download_nats", side_effect=self.download) as download:
            child = e2e.prepare_nats(env)
        download.assert_called_once()
        self.assertEqual(self.cache.read_bytes(), b"pinned broker")
        self.assertEqual(child["PATH"].split(e2e.os.pathsep), [str(self.cache.parent), "/global/bin"])
        self.assertEqual(env, {"PATH": "/global/bin"})
        self.assertEqual(check.call_args.kwargs["env"], child)

    def test_matching_path_binary_is_copied_without_download(self):
        source = self.root / "installed-nats"
        source.write_bytes(b"installed")
        with patch.object(e2e.shutil, "which", return_value=str(source)), \
                patch.object(e2e, "check_nats"), \
                patch.object(e2e, "download_nats") as download:
            e2e.prepare_nats({"PATH": "/global/bin"})
        download.assert_not_called()
        self.assertEqual(self.cache.read_bytes(), b"installed")

    def test_valid_cached_version_needs_no_network_or_global_lookup(self):
        self.cache.parent.mkdir(parents=True)
        self.cache.write_bytes(b"cached")
        with patch.object(e2e, "check_nats"), \
                patch.object(e2e, "download_nats") as download, \
                patch.object(e2e.shutil, "which") as which:
            child = e2e.prepare_nats({"PATH": "/global/bin"})
        download.assert_not_called()
        which.assert_not_called()
        self.assertTrue(child["PATH"].startswith(str(self.cache.parent)))

    def test_explicit_offline_source_is_validated_and_copied(self):
        source = self.root / "offline-nats"
        source.write_bytes(b"offline")
        with patch.object(e2e, "check_nats") as check, \
                patch.object(e2e, "download_nats") as download:
            e2e.prepare_nats({"PATH": "", "KANADE_TEST_NATS_SERVER": str(source)})
        check.assert_any_call(source.resolve(), "2.14.3", {"PATH": "", "KANADE_TEST_NATS_SERVER": str(source)})
        download.assert_not_called()
        self.assertEqual(self.cache.read_bytes(), b"offline")

    def test_wrong_explicit_source_or_cache_fails_without_fallback(self):
        self.cache.parent.mkdir(parents=True)
        self.cache.write_bytes(b"wrong")
        for extra in ({}, {"KANADE_TEST_NATS_SERVER": str(self.cache)}):
            with self.subTest(extra=extra), \
                    patch.object(e2e, "check_nats", side_effect=ValueError("wrong version")), \
                    patch.object(e2e, "download_nats") as download:
                with self.assertRaises(ValueError):
                    e2e.prepare_nats({"PATH": "", **extra})
                download.assert_not_called()

    def test_failed_download_or_wrong_download_version_never_populates_cache(self):
        for failure in (OSError("offline"), ValueError("wrong version")):
            with self.subTest(failure=failure), \
                    patch.object(e2e.shutil, "which", return_value=None), \
                    patch.object(e2e, "check_nats", side_effect=failure), \
                    patch.object(e2e, "download_nats", side_effect=(
                        failure if isinstance(failure, OSError) else self.download)):
                with self.assertRaises(type(failure)):
                    e2e.prepare_nats({"PATH": ""})
                self.assertFalse(self.cache.exists())

    def test_tar_download_extracts_only_the_expected_binary(self):
        import io
        import tarfile
        payload = io.BytesIO()
        with tarfile.open(fileobj=payload, mode="w:gz") as package:
            for name in ("../../unwanted", "nats-server-v2.14.3-linux-amd64/nats-server"):
                entry = tarfile.TarInfo(name)
                entry.size = 6
                package.addfile(entry, io.BytesIO(b"binary"))
        payload.seek(0)
        destination = self.root / "nats-server"
        with patch.object(e2e.urllib.request, "urlopen", return_value=payload) as download:
            e2e.download_nats("2.14.3", "linux-amd64", destination)
        self.assertEqual(destination.read_bytes(), b"binary")
        self.assertEqual(set(self.root.iterdir()), {self.root / "nats.tar.gz", destination})
        self.assertEqual(download.call_args.args[0],
                         "https://github.com/nats-io/nats-server/releases/download/v2.14.3/"
                         "nats-server-v2.14.3-linux-amd64.tar.gz")

    def test_windows_download_uses_zip_and_expected_executable(self):
        import io
        import zipfile
        payload = io.BytesIO()
        with zipfile.ZipFile(payload, "w") as package:
            package.writestr("nats-server-v2.14.3-windows-amd64/nats-server.exe", b"binary")
        payload.seek(0)
        destination = self.root / "nats-server.exe"
        with patch.object(e2e.urllib.request, "urlopen", return_value=payload):
            e2e.download_nats("2.14.3", "windows-amd64", destination)
        self.assertEqual(destination.read_bytes(), b"binary")


if __name__ == "__main__":
    unittest.main()
