from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import linux_cli_acceptance as acc  # noqa: E402


def write_tarball(path: Path, entries: list[tuple[str, bytes, int, bytes]]) -> tuple[int, str]:
    with tarfile.open(path, "w:gz") as archive:
        for name, data, mode, kind in entries:
            info = tarfile.TarInfo(name)
            info.type = kind
            info.mode = mode
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    raw = path.read_bytes()
    return len(raw), hashlib.sha256(raw).hexdigest()


def make_pin(tag: str, arch: str, asset_id: int, size: int, sha256: str) -> acc.ReleaseAssetPin:
    version = tag.removeprefix("v")
    target = acc.ARCH_TARGETS[arch]
    asset_name = f"kanade-{target}.tar.gz"
    return acc.ReleaseAssetPin(
        tag=tag,
        version=version,
        arch=arch,
        asset_name=asset_name,
        url=f"https://github.com/kanadehq/kanade/releases/download/{tag}/{asset_name}",
        asset_id=asset_id,
        size=size,
        sha256=sha256,
    )


def api_payload(pin: acc.ReleaseAssetPin, *, assets: list[dict] | None = None) -> dict:
    if assets is None:
        assets = [
            {
                "id": pin.asset_id,
                "name": pin.asset_name,
                "size": pin.size,
                "digest": f"sha256:{pin.sha256}",
                "browser_download_url": pin.url,
                "state": "uploaded",
            }
        ]
    return {"tag_name": pin.tag, "draft": False, "assets": assets}


class LinuxCliAcceptanceTests(unittest.TestCase):
    def test_default_legacy_pins_cover_both_arches_with_distinct_versions(self):
        pins = acc.load_pins(acc.DEFAULT_PINS_FILE)
        self.assertEqual(set(pins), {"x86_64", "aarch64"})
        for arch, (old_pin, new_pin) in pins.items():
            self.assertEqual(old_pin.arch, arch)
            self.assertEqual(new_pin.arch, arch)
            self.assertNotEqual(old_pin.version, new_pin.version)
            self.assertNotEqual(old_pin.sha256, new_pin.sha256)
            self.assertEqual(old_pin.tag, "v0.109.0")
            self.assertEqual(new_pin.tag, "v0.109.1")

    def test_verify_release_api_metadata_accepts_match_and_rejects_mismatches(self):
        pin = acc.load_pins(acc.DEFAULT_PINS_FILE)["x86_64"][0]
        good = api_payload(pin)
        self.assertEqual(acc.verify_release_api_metadata(pin, good)["id"], pin.asset_id)

        # SBOM-only release (like v0.109.2..v0.112.2) must fail loudly.
        sbom_only = api_payload(
            pin,
            assets=[{"id": 1, "name": "kanade.cdx.json", "size": 100, "state": "uploaded"}],
        )
        with self.assertRaisesRegex(ValueError, "no published"):
            acc.verify_release_api_metadata(pin, sbom_only)

        for field, bad_value in (
            ("id", pin.asset_id + 1),
            ("size", pin.size + 1),
            ("digest", "sha256:" + "0" * 64),
            ("browser_download_url", pin.url + ".tampered"),
            ("state", "starter"),
            ("state", None),
        ):
            bad = api_payload(pin)
            bad["assets"][0][field] = bad_value
            with self.subTest(field=field):
                with self.assertRaises(ValueError):
                    acc.verify_release_api_metadata(pin, bad)

        missing_state = api_payload(pin)
        del missing_state["assets"][0]["state"]
        with self.assertRaisesRegex(ValueError, "not uploaded"):
            acc.verify_release_api_metadata(pin, missing_state)

        draft = api_payload(pin)
        draft["draft"] = True
        with self.assertRaisesRegex(ValueError, "draft"):
            acc.verify_release_api_metadata(pin, draft)

    def test_compliant_pair_passes_strict_bare_kanade_contract(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for arch in ("x86_64", "aarch64"):
                old_path = root / f"v0.200.0-kanade-{acc.ARCH_TARGETS[arch]}.tar.gz"
                new_path = root / f"v0.200.1-kanade-{acc.ARCH_TARGETS[arch]}.tar.gz"
                old_sz, old_sha = write_tarball(old_path, [("kanade", b"old-elf", 0o755, tarfile.REGTYPE)])
                new_sz, new_sha = write_tarball(new_path, [("kanade", b"new-elf", 0o755, tarfile.REGTYPE)])
                old_pin = make_pin("v0.200.0", arch, 1001, old_sz, old_sha)
                new_pin = make_pin("v0.200.1", arch, 1002, new_sz, new_sha)

                old_info = acc.inspect_tarball(old_path, old_pin)
                new_info = acc.inspect_tarball(new_path, new_pin)
                self.assertTrue(old_info.compliant)
                self.assertTrue(new_info.compliant)
                self.assertEqual(acc.classify_pair(old_pin, new_pin, old_info, new_info), "lifecycle")

    def test_legacy_suffixed_pair_is_classified_for_rejection_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for arch in ("x86_64", "aarch64"):
                target = acc.ARCH_TARGETS[arch]
                member = f"kanade-{target}"
                old_path = root / f"v0.109.0-kanade-{target}.tar.gz"
                new_path = root / f"v0.109.1-kanade-{target}.tar.gz"
                old_sz, old_sha = write_tarball(old_path, [(member, b"old-elf", 0o755, tarfile.REGTYPE)])
                new_sz, new_sha = write_tarball(new_path, [(member, b"new-elf", 0o755, tarfile.REGTYPE)])
                old_pin = make_pin("v0.109.0", arch, 2001, old_sz, old_sha)
                new_pin = make_pin("v0.109.1", arch, 2002, new_sz, new_sha)

                old_info = acc.inspect_tarball(old_path, old_pin)
                new_info = acc.inspect_tarball(new_path, new_pin)
                self.assertFalse(old_info.compliant)
                self.assertTrue(old_info.is_legacy_suffixed)
                self.assertEqual(old_info.members, (member,))
                self.assertEqual(
                    acc.classify_pair(old_pin, new_pin, old_info, new_info),
                    "legacy-rejection",
                )

                # Tampering with a single byte must fail digest verification before tar inspection.
                tampered = bytearray(old_path.read_bytes())
                tampered[-1] ^= 0xFF
                old_path.write_bytes(bytes(tampered))
                with self.assertRaisesRegex(ValueError, "sha256"):
                    acc.inspect_tarball(old_path, old_pin)

    def test_malformed_or_mixed_archives_and_same_versions_are_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            p1 = root / "bad.tar.gz"
            sz, sha = write_tarball(
                p1,
                [
                    ("kanade", b"a", 0o755, tarfile.REGTYPE),
                    ("extra", b"b", 0o644, tarfile.REGTYPE),
                ],
            )
            pin = make_pin("v0.200.0", "x86_64", 3001, sz, sha)
            with self.assertRaisesRegex(ValueError, "non-compliant"):
                acc.inspect_tarball(p1, pin)

            pins_path = root / "pins.json"
            same = {
                "x86_64": [
                    {
                        "tag": "v0.200.0",
                        "version": "0.200.0",
                        "arch": "x86_64",
                        "asset_name": "kanade-x86_64-unknown-linux-musl.tar.gz",
                        "url": "https://example.invalid/a.tar.gz",
                        "asset_id": 1,
                        "size": 10,
                        "sha256": "a" * 64,
                    },
                    {
                        "tag": "v0.200.0",
                        "version": "0.200.0",
                        "arch": "x86_64",
                        "asset_name": "kanade-x86_64-unknown-linux-musl.tar.gz",
                        "url": "https://example.invalid/b.tar.gz",
                        "asset_id": 2,
                        "size": 10,
                        "sha256": "b" * 64,
                    },
                ]
            }
            pins_path.write_text(json.dumps(same), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "distinct versions"):
                acc.load_pins(pins_path)

    def test_installer_requires_one_success_from_the_selected_test(self):
        prefix = "native_install::linux_cli_acceptance::"
        for version, name in (
            (None, "official_linux_cli_release_lifecycle"),
            ("0.109.0", "official_linux_cli_legacy_rejection"),
        ):
            test_line = f"test {prefix}{name} ... ok"
            summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 42 filtered out"
            markers = []
            if version is None:
                markers = [
                    "fresh_install",
                    "real_version",
                    "same_version_noop",
                    "update_running_old_cli",
                    "receipt_swap_interruption_recovery",
                ]
            evidence = [f"KANADE_ACCEPTANCE_PASS {marker}" for marker in markers]
            passing = "\n".join(["running 1 test", test_line, *evidence, summary, ""])
            with (
                patch.object(acc, "host_linux_arch", return_value="x86_64"),
                patch.object(acc.subprocess, "run") as cargo,
                redirect_stderr(io.StringIO()),
            ):
                for output in (
                    f"echo {prefix}{name} --ignored --exact\n",
                    "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored;\n",
                    passing.replace("... ok", "... ignored").replace(
                        "1 passed; 0 failed; 0 ignored", "0 passed; 0 failed; 1 ignored"
                    ),
                    passing.replace(name, "wrong_test"),
                    passing.replace("running 1 test", "running 2 tests"),
                    passing + passing,
                ):
                    with self.subTest(name=name, output=output):
                        cargo.return_value = subprocess.CompletedProcess("cargo", 0, stdout=output)
                        with self.assertRaisesRegex(ValueError, "exactly one passing test"):
                            acc.run_rust_installer(
                                "x86_64", Path("pins"), Path("cache"), reject_version=version
                            )
                for missing in evidence:
                    cargo.return_value = subprocess.CompletedProcess(
                        "cargo", 0, stdout=passing.replace(f"{missing}\n", "")
                    )
                    with self.subTest(missing=missing):
                        with self.assertRaisesRegex(ValueError, "all lifecycle markers"):
                            acc.run_rust_installer("x86_64", Path("pins"), Path("cache"))
                if evidence:
                    cargo.return_value = subprocess.CompletedProcess(
                        "cargo", 0, stdout=passing + evidence[-1] + "\n"
                    )
                    with self.assertRaisesRegex(ValueError, "all lifecycle markers"):
                        acc.run_rust_installer("x86_64", Path("pins"), Path("cache"))
                cargo.return_value = subprocess.CompletedProcess("cargo", 0, stdout=passing)
                self.assertEqual(
                    acc.run_rust_installer(
                        "x86_64", Path("pins"), Path("cache"), reject_version=version
                    ),
                    markers,
                )

    def test_verify_pins_cli_with_offline_api_dir_reports_not_run_for_legacy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            api_dir = root / "api"
            cache.mkdir()
            api_dir.mkdir()
            pins = {}
            for arch in ("x86_64", "aarch64"):
                target = acc.ARCH_TARGETS[arch]
                member = f"kanade-{target}"
                pair = []
                for idx, tag in enumerate(("v0.109.0", "v0.109.1"), start=1):
                    tar_path = cache / f"{tag}-kanade-{target}.tar.gz"
                    sz, sha = write_tarball(
                        tar_path,
                        [(member, f"bin-{arch}-{tag}".encode(), 0o755, tarfile.REGTYPE)],
                    )
                    pin = make_pin(tag, arch, 4000 + idx + (0 if arch == "x86_64" else 10), sz, sha)
                    pair.append(
                        {
                            "tag": pin.tag,
                            "version": pin.version,
                            "arch": pin.arch,
                            "asset_name": pin.asset_name,
                            "url": pin.url,
                            "asset_id": pin.asset_id,
                            "size": pin.size,
                            "sha256": pin.sha256,
                        }
                    )
                    api_file = api_dir / f"{tag}.json"
                    existing = json.loads(api_file.read_text(encoding="utf-8")) if api_file.exists() else None
                    payload = api_payload(pin)
                    if existing:
                        existing["assets"].extend(payload["assets"])
                        payload = existing
                    api_file.write_text(json.dumps(payload), encoding="utf-8")
                pins[arch] = pair

            pins_file = root / "pins.json"
            pins_file.write_text(json.dumps(pins), encoding="utf-8")

            stdout = io.StringIO()
            with redirect_stdout(stdout):
                rc = acc.main(
                    [
                        "verify-pins",
                        "--pins-file",
                        str(pins_file),
                        "--cache-dir",
                        str(cache),
                        "--api-dir",
                        str(api_dir),
                    ]
                )
            self.assertEqual(rc, 0)
            result = json.loads(stdout.getvalue())
            self.assertEqual(len(result), 2)
            for row in result:
                self.assertEqual(row["classification"], "legacy-rejection")
                self.assertEqual(row["positive_lifecycle_status"], "not_run")
                self.assertEqual(row["release_integrity"], "cached_api_metadata")

            installer_args = [
                "run-installer", "--arch", "x86_64", "--pins-file", str(pins_file),
                "--cache-dir", str(cache),
            ]
            with patch.object(acc, "run_rust_installer") as installer:
                for evidence in ([], ["--api-dir", str(api_dir)]):
                    with self.subTest(evidence=evidence), redirect_stderr(io.StringIO()):
                        with self.assertRaises(SystemExit) as error:
                            acc.main(installer_args + evidence)
                        self.assertEqual(error.exception.code, 2)
                with patch.object(acc, "fetch_release_api", return_value={"tag_name": "other"}):
                    with self.assertRaisesRegex(ValueError, "release API tag_name"):
                        acc.main(installer_args + ["--fetch-api"])
                installer.assert_not_called()

            stdout = io.StringIO()
            payloads = {
                path.stem: json.loads(path.read_text(encoding="utf-8"))
                for path in api_dir.glob("*.json")
            }
            with (
                redirect_stdout(stdout),
                patch.object(acc, "fetch_release_api", side_effect=payloads.__getitem__),
                patch.object(acc, "run_rust_installer") as installer,
            ):
                self.assertEqual(acc.main(installer_args + ["--fetch-api"]), 0)
                self.assertEqual(installer.call_count, 2)
            self.assertEqual(json.loads(stdout.getvalue())[0]["release_integrity"], "github_release_api")


if __name__ == "__main__":
    unittest.main()
