from dataclasses import replace
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

import macos_cli_acceptance as acc


class MacOSAcceptanceTests(unittest.TestCase):
    def test_rehashes_and_requires_single_canonical_executable(self):
        pin = acc.load_pins()[0]
        payload = b"release member bytes"
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / pin.asset_name

            def archive(*entries):
                with tarfile.open(path, "w:gz") as out:
                    for name, mode, kind in entries:
                        member = tarfile.TarInfo(name)
                        member.mode = mode
                        member.type = kind
                        if member.isreg():
                            member.size = len(payload)
                            out.addfile(member, io.BytesIO(payload))
                        else:
                            member.linkname = "different-file"
                            out.addfile(member)
                size, sha = acc.sha256_file(path)
                return replace(pin, size=size, sha256=sha)

            good = ("kanade", 0o755, tarfile.REGTYPE)
            local = archive(good)
            self.assertEqual(acc.inspect_tarball(path, local)["binary_sha256"],
                             acc.sha256_bytes(payload))
            with self.assertRaisesRegex(ValueError, "size or SHA-256"):
                acc.inspect_tarball(path, replace(local, sha256="0" * 64))
            for entries, error in (
                (((f"kanade-{acc.TARGET}", 0o755, tarfile.REGTYPE),), "exactly one member"),
                ((good, good), "exactly one member"),
                ((("kanade", 0o644, tarfile.REGTYPE),), "not executable"),
                ((("kanade", 0o755, tarfile.SYMTYPE),), "must be a regular file"),
            ):
                with self.subTest(entries=entries), self.assertRaisesRegex(ValueError, error):
                    acc.inspect_tarball(path, archive(*entries))

    def test_partial_failure_records_only_reached_scenarios(self):
        fresh, noop, *later = acc.SCENARIOS
        scenarios = dict.fromkeys(acc.SCENARIOS, "not_run")
        output = (f"KANADE_ACCEPTANCE_BEGIN {fresh}\nKANADE_ACCEPTANCE_PASS {fresh}\n"
                  f"KANADE_ACCEPTANCE_BEGIN {noop}\nthread panicked\n")
        self.assertFalse(acc.collect_scenarios(output, scenarios))
        self.assertEqual(scenarios, {fresh: "passed", noop: "failed",
                                     **dict.fromkeys(later, "not_run")})
        with self.assertRaisesRegex(ValueError, "unexpected scenario markers"):
            acc.collect_scenarios(output + f"KANADE_ACCEPTANCE_PASS {later[0]}\n", scenarios)

    def test_success_needs_all_markers_and_one_exact_passing_test(self):
        events = [f"KANADE_ACCEPTANCE_{event} {name}\n"
                  for name in acc.SCENARIOS for event in ("BEGIN", "PASS")]
        scenarios = dict.fromkeys(acc.SCENARIOS, "not_run")
        self.assertTrue(acc.collect_scenarios("".join(events), scenarios))
        self.assertFalse(acc.collect_scenarios("".join(events[:-1]), scenarios))
        output = (f"running 1 test\ntest {acc.TEST} ... ok\n"
                  "test result: ok. 1 passed; 0 failed; 0 ignored; 999 filtered out\n")
        self.assertTrue(acc.passed_one_test(output))
        for invalid in (output.replace("running 1 test", "running 0 tests"),
                        output.replace(acc.TEST, "some_other_test"),
                        output.replace("... ok", "... FAILED"),
                        output + output):
            self.assertFalse(acc.passed_one_test(invalid))


if __name__ == "__main__":
    unittest.main()
