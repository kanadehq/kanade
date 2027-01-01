import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import typed_deploy_production as harness  # noqa: E402

HOSTED = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted"}


def output(counts, ok=harness.REQUIRED):
    lines = [f"running {counts[0]} tests"]
    lines += [f"test {name} ... ok" for name in ok]
    lines.append(
        f"test result: ok. {counts[1]} passed; 0 failed; {counts[2]} ignored; "
        "0 measured; 40 filtered out; finished in 9.00s"
    )
    return "\n".join(lines) + "\n"


class RunnerGuard(unittest.TestCase):
    def test_only_a_hosted_github_runner_as_root_is_accepted(self):
        self.assertIsNone(harness.refusal(HOSTED, 0, "linux"))
        self.assertIsNone(harness.refusal(HOSTED, 0, "darwin", "arm64"))

    def test_everything_else_is_refused(self):
        for env, euid, platform, machine in [
            ({}, 0, "linux", None),
            ({"GITHUB_ACTIONS": "true"}, 0, "linux", None),
            ({**HOSTED, "RUNNER_ENVIRONMENT": "self-hosted"}, 0, "linux", None),
            ({**HOSTED, "GITHUB_ACTIONS": "false"}, 0, "linux", None),
            (HOSTED, 1000, "linux", None),
            (HOSTED, 0, "win32", None),
            (HOSTED, 0, "darwin", "x86_64"),
        ]:
            self.assertIsNotNone(harness.refusal(env, euid, platform, machine), (env, euid, platform))

    def test_main_refuses_before_touching_anything(self):
        self.assertEqual(harness.main(env={}, euid=0, platform="linux"), 2)

    def test_an_existing_cli_or_state_means_the_host_is_not_disposable(self):
        self.assertEqual(harness.clean_host("linux", exists=lambda p: p == "/usr/local/bin/kanade"),
                         ["/usr/local/bin/kanade"])
        self.assertEqual(harness.clean_host("linux", exists=lambda p: False), [])


class Counts(unittest.TestCase):
    def test_a_complete_run_passes(self):
        self.assertIsNone(harness.verify_output(output((3, 3, 0))))

    def test_nothing_matched_fails(self):
        self.assertIsNotNone(harness.verify_output(output((0, 0, 0), ok=())))
        self.assertIsNotNone(harness.verify_output(""))

    def test_an_ignored_test_fails(self):
        self.assertIsNotNone(harness.verify_output(output((3, 3, 1))))

    def test_counts_that_disagree_fail(self):
        self.assertIsNotNone(harness.verify_output(output((4, 3, 0))))

    def test_a_required_test_that_did_not_pass_fails(self):
        self.assertIn("required tests", harness.verify_output(output((2, 2, 0), ok=harness.REQUIRED[:2])))

    def test_missing_api_case_fails_on_both_required_hosts(self):
        for key, machine in [("linux", "x86_64"), ("darwin", "arm64")]:
            required = harness.required_tests(key, machine)
            self.assertIn(harness.API_REQUIRED,
                          harness.verify_output(output((3, 3, 0)), required))
            self.assertIsNone(harness.verify_output(output((4, 4, 0), ok=required), required))
        self.assertIsNone(harness.verify_output(
            output((3, 3, 0)), harness.required_tests("linux", "aarch64")))


class Releases(unittest.TestCase):
    def test_two_distinct_pinned_releases_per_supported_host(self):
        for key, machine in [("linux", "x86_64"), ("linux", "aarch64"), ("darwin", "arm64")]:
            older, newer = harness.load_pins(key, machine)
            self.assertNotEqual(older.version, newer.version)
            self.assertTrue(older.asset_name.endswith(".tar.gz"))

    def test_an_unpinned_linux_architecture_is_refused(self):
        with self.assertRaises(ValueError):
            harness.load_pins("linux", "riscv64")

    def test_an_archive_that_differs_from_its_pin_is_refused(self):
        import tempfile

        pin = harness.load_pins("linux", "x86_64")[0]
        with tempfile.TemporaryDirectory() as d:
            fake = Path(d) / "archive.tar.gz"
            fake.write_bytes(b"not the release")
            with mock.patch.object(harness, "verify_release_api_metadata"):
                with self.assertRaisesRegex(ValueError, "differs from its pin"):
                    harness.fetch_releases([pin], d, fetch=lambda tag: {},
                                           download=lambda *_: fake)


class InstallDirs(unittest.TestCase):
    @staticmethod
    def stat(uid, mode):
        return mock.Mock(st_uid=uid, st_gid=80, st_mode=0o040000 | mode)

    def test_a_runner_owned_directory_is_made_root_owned_and_recorded(self):
        stats = {"/usr/local": self.stat(0, 0o755), "/usr/local/bin": self.stat(501, 0o775)}
        chown, chmod = mock.Mock(), mock.Mock()
        notes = harness.prepare_install_dirs(None, lstat=stats.__getitem__, chown=chown, chmod=chmod)
        chown.assert_called_once_with("/usr/local/bin", 0, -1)
        chmod.assert_called_once_with("/usr/local/bin", 0o755)
        self.assertIn("uid=501", notes[1])
        self.assertIn("disposable runner preparation", notes[1])
        self.assertNotIn("->", notes[0])

    def test_an_absent_directory_is_recorded_and_not_created(self):
        def lstat(path):
            raise FileNotFoundError(path)

        chown = mock.Mock()
        notes = harness.prepare_install_dirs(None, lstat=lstat, chown=chown, chmod=chown)
        self.assertEqual(notes, ["/usr/local: absent", "/usr/local/bin: absent"])
        chown.assert_not_called()


class Cleanup(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.env = {**HOSTED, "RUNNER_TEMP": self.temp.name}
        self.claim = Path(self.temp.name) / harness.CLAIM_NAME

    def main(self, *argv):
        return harness.main(env=self.env, euid=0, platform="linux", argv=argv)

    def test_a_refused_run_leaves_no_claim_and_cleanup_removes_nothing(self):
        self.claim.write_text('{"existed": []}', encoding="utf-8")  # stale
        with mock.patch.object(harness, "clean_host", return_value=["/usr/local/bin/kanade"]), \
                mock.patch.object(harness, "cleanup") as cleanup:
            self.assertEqual(self.main(), 2)
            self.assertFalse(self.claim.exists())
            self.assertEqual(self.main("--cleanup"), 0)
        cleanup.assert_not_called()

    def test_cleanup_without_runner_temp_removes_nothing_and_fails(self):
        del self.env["RUNNER_TEMP"]
        with mock.patch.object(harness, "cleanup") as cleanup:
            self.assertEqual(self.main("--cleanup"), 1)
        cleanup.assert_not_called()

    def test_an_unreadable_claim_removes_nothing_and_fails(self):
        self.claim.write_text('{"existed": ["/etc/kanade"]}', encoding="utf-8")
        with mock.patch.object(harness, "cleanup") as cleanup:
            self.assertEqual(self.main("--cleanup"), 1)
        cleanup.assert_not_called()
        self.assertTrue(self.claim.exists())

    def test_cleanup_after_an_interrupted_run_spares_what_predated_it(self):
        harness.write_claim(self.claim, {"/etc/kanade"})
        with mock.patch.object(harness, "cleanup", return_value=["/run/kanade"]) as cleanup, \
                mock.patch.object(harness, "leftovers", return_value=[]):
            self.assertEqual(self.main("--cleanup"), 0)
        cleanup.assert_called_once_with("linux", {"/etc/kanade"})
        self.assertFalse(self.claim.exists())

    def test_cleanup_after_a_finished_run_checks_again_and_fails_on_leftovers(self):
        harness.write_claim(self.claim, set(), cleaned=True)
        with mock.patch.object(harness, "cleanup", return_value=[]), \
                mock.patch.object(harness, "leftovers", return_value=["/run/kanade"]):
            self.assertEqual(self.main("--cleanup"), 1)
        # Kept, so the evidence of what the run claimed survives the failure.
        self.assertTrue(self.claim.exists())

    def test_leftovers_include_a_test_keyring_in_a_preexisting_directory(self):
        keyring = "/etc/kanade/command-keys.json"
        present = {"/usr/local/bin/kanade", "/etc/kanade", keyring}
        for key in ("linux", "darwin"):
            self.assertEqual(
                harness.leftovers(key, {"/etc/kanade"}, exists=present.__contains__),
                ["/usr/local/bin/kanade", keyring],
            )


if __name__ == "__main__":
    unittest.main()
