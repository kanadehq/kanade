import sys
import unittest
from pathlib import Path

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


if __name__ == "__main__":
    unittest.main()
