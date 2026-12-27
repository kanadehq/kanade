"""外部サービスなしで空振り検出を検証する。"""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "magi_e2e", Path(__file__).with_name("magi-e2e.py"))
e2e = importlib.util.module_from_spec(spec)
spec.loader.exec_module(e2e)


def output(running, passed, ignored=0):
    return (f"running {running} tests\n"
            f"test result: ok. {passed} passed; 0 failed; {ignored} ignored;\n")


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
