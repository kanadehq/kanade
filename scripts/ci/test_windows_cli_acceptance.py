from dataclasses import replace
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from zipfile import ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import windows_cli_acceptance as acc  # noqa: E402


class WindowsAcceptanceTests(unittest.TestCase):
    def test_canonical_member_digest_and_machine(self):
        pin = acc.load_pins()[0]
        pe = bytearray(128)
        pe[:2] = b"MZ"
        struct.pack_into("<I", pe, 0x3C, 64)
        pe[64:70] = b"PE\0\0\x64\x86"
        struct.pack_into("<H", pe, 88, 0x20B)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "asset.zip"

            def archive(name):
                with ZipFile(path, "w") as output:
                    output.writestr(name, pe)
                size, digest = acc.sha256_file(path)
                return replace(pin, size=size, sha256=digest)

            local = archive("kanade.exe")
            self.assertEqual(acc.inspect_zip(path, local)["binary_sha256"], acc.sha256_bytes(pe))
            with self.assertRaisesRegex(ValueError, "size or SHA-256"):
                acc.inspect_zip(path, replace(local, sha256="f" * 64))
            suffixed = archive(f"kanade-{acc.TARGET}.exe")
            with self.assertRaisesRegex(ValueError, "exactly one member"):
                acc.inspect_zip(path, suffixed)
            pe[68:70] = b"\x64\xaa"
            arm = archive("kanade.exe")
            with self.assertRaisesRegex(ValueError, "not AMD64 PE32\\+"):
                acc.inspect_zip(path, arm)
            pe[68:70] = b"\x64\x86"
            struct.pack_into("<H", pe, 88, 0x10B)
            pe32 = archive("kanade.exe")
            with self.assertRaisesRegex(ValueError, "not AMD64 PE32\\+"):
                acc.inspect_zip(path, pe32)

    def test_requires_one_matching_passing_test_and_all_markers_in_order(self):
        markers = "\n".join(f"KANADE_ACCEPTANCE_PASS {marker}" for marker in acc.MARKERS)
        summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 999 filtered out"
        log = f"running 1 test\ntest {acc.TEST} ... ok\n{markers}\n{summary}\n"
        self.assertEqual(acc.passing_markers(log), list(acc.MARKERS))
        for text in (log.replace("running 1 test", "running 0 tests"),
                     log.replace(acc.TEST, "fixture_test"),
                     log.replace(markers, "\n".join(reversed(markers.splitlines()))),
                     log.replace(f"KANADE_ACCEPTANCE_PASS {acc.MARKERS[-1]}\n", "")):
            with self.assertRaises(ValueError):
                acc.passing_markers(text)


if __name__ == "__main__":
    unittest.main()
