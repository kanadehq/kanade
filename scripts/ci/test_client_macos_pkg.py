#!/usr/bin/env python3
"""Regression tests for client_macos_pkg.py (run: python3 -I scripts/ci/test_client_macos_pkg.py).

Pure parsing tests run everywhere. Tests that build a synthetic arm64 app and a
real .pkg need an Apple Silicon Mac with Xcode tools; elsewhere they are reported
as skipped, and a skip is not a pass. Nothing is installed or launched.
"""
import gzip
import io
import json
import os
import pathlib
import plistlib
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET
import zlib

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import client_macos_pkg as m  # noqa: E402

FIXTURES = m.ROOT / "crates/kanade-agent/src/native_install/client_pkg/fixtures"
NATIVE = (
    sys.platform == "darwin"
    and hasattr(os, "uname")
    and os.uname().machine == "arm64"
    and shutil.which("pkgbuild")
    and shutil.which("cc")
)
needs_mac = unittest.skipUnless(NATIVE, "requires Apple Silicon macOS with pkgbuild and cc")
VERSION = m.expected_version()


def sh(*cmd):
    subprocess.run([str(c) for c in cmd], check=True, capture_output=True)


def make_macho(
    *,
    magic=m.MH_MAGIC_64,
    cputype=m.CPU_TYPE_ARM64,
    filetype=m.MH_EXECUTE,
    minos=(14, 0, 0),
    platform_id=m.PLATFORM_MACOS,
    cmd=m.LC_BUILD_VERSION,
    cmdsize=24,
    ncmds=1,
    sizeofcmds=None,
    extra_cmds=b"",
    tail=b"",
):
    encoded_minos = (minos[0] << 16) | (minos[1] << 8) | minos[2]
    first_cmd = struct.pack("<6I", cmd, cmdsize, platform_id, encoded_minos, 0, 0)
    cmds = first_cmd + extra_cmds
    total_cmds_size = len(cmds) if sizeofcmds is None else sizeofcmds
    header = struct.pack("<8I", magic, cputype, 0, filetype, ncmds, total_cmds_size, 0, 0)
    return header + cmds + tail


def make_info_plist(version=VERSION, *, extra_xml="", include_doctype=True, binary=False):
    if binary:
        return plistlib.dumps(
            dict(
                CFBundleName=m.PRODUCT_NAME,
                CFBundleIdentifier=m.BUNDLE_ID,
                CFBundleExecutable=m.EXECUTABLE,
                CFBundleVersion=version,
                CFBundleShortVersionString=version,
                CFBundlePackageType="APPL",
                LSMinimumSystemVersion=m.MIN_OS,
            ),
            fmt=plistlib.FMT_BINARY,
        )
    doctype = f"{m.APPLE_PLIST_DOCTYPE}\n" if include_doctype else ""
    return (
        f'<?xml version="1.0" encoding="UTF-8"?>\n'
        f"{doctype}"
        f'<plist version="1.0">\n<dict>\n'
        f"  <key>CFBundleIdentifier</key><string>{m.BUNDLE_ID}</string>\n"
        f"  <key>CFBundleName</key><string>{m.PRODUCT_NAME}</string>\n"
        f"  <key>CFBundlePackageType</key><string>APPL</string>\n"
        f"  <key>CFBundleExecutable</key><string>{m.EXECUTABLE}</string>\n"
        f"  <key>CFBundleVersion</key><string>{version}</string>\n"
        f"  <key>CFBundleShortVersionString</key><string>{version}</string>\n"
        f"  <key>LSMinimumSystemVersion</key><string>{m.MIN_OS}</string>\n"
        f"  {extra_xml}\n"
        f"</dict>\n</plist>\n"
    ).encode("utf-8")


def make_appledouble(provenance=b"\x01" * 11):
    assert len(provenance) == 11
    return (
        m.APPLEDOUBLE_PREFIX
        + (b"\x00" * 34)
        + b"ATTR"
        + m.APPLEDOUBLE_ATTR_META
        + m.APPLEDOUBLE_ATTR_ENTRY
        + m.APPLEDOUBLE_ATTR_NAME
        + provenance
    )


def make_app(base, *, target="14.0", version=VERSION, bundle_id=m.BUNDLE_ID, arch="arm64", sign=True):
    app = base / m.APP_NAME
    (app / "Contents/MacOS").mkdir(parents=True)
    (app / "Contents/Resources").mkdir()
    src = base / "main.c"
    src.write_text("int main(void){return 0;}\n", encoding="utf-8")
    sh("cc", "-arch", arch, f"-mmacosx-version-min={target}", src, "-o", app / "Contents/MacOS" / m.EXECUTABLE)
    (app / "Contents/Resources/icon.icns").write_bytes(b"icns")
    (app / "Contents/Resources/THIRD-PARTY-NOTICES.md").write_text("notices\n", encoding="utf-8")
    with (app / "Contents/Info.plist").open("wb") as f:
        plistlib.dump(
            dict(
                CFBundleName=m.PRODUCT_NAME,
                CFBundleDisplayName=m.PRODUCT_NAME,
                CFBundleIdentifier=bundle_id,
                CFBundleExecutable=m.EXECUTABLE,
                CFBundleVersion=version,
                CFBundleShortVersionString=version,
                CFBundlePackageType="APPL",
                CFBundleIconFile="icon.icns",
                LSMinimumSystemVersion=m.MIN_OS,
                KanadeLifecycleProtocol="1",
            ),
            f,
        )
    if sign:
        sh("codesign", "--force", "--sign", "-", app)
    return app


def build_xar(members, *, mutate=lambda toc: None):
    root = ET.Element("xar")
    toc = ET.SubElement(root, "toc")
    payload = bytearray()

    def member(parent, name, data=None, directory=False):
        node = ET.SubElement(parent, "file")
        ET.SubElement(node, "name").text = name
        ET.SubElement(node, "type").text = "directory" if directory else "file"
        if not directory:
            raw = b"x" if data is None else data
            data_el = ET.SubElement(node, "data")
            for key, value in (("length", len(raw)), ("size", len(raw)), ("offset", len(payload))):
                ET.SubElement(data_el, key).text = str(value)
            ET.SubElement(data_el, "encoding", style="application/octet-stream")
            payload.extend(raw)
        return node

    member(toc, "Distribution", members.get("Distribution"))
    component = member(toc, m.COMPONENT_FILE, directory=True)
    for name in ("Bom", "Payload", "PackageInfo"):
        member(component, name, members.get(f"{m.COMPONENT_FILE}/{name}"))
    mutate(toc)
    xml_bytes = ET.tostring(root)
    compressed = zlib.compress(xml_bytes)
    return struct.pack(">4sHHQQI", b"xar!", 28, 1, len(compressed), len(xml_bytes), 0) + compressed + payload


class Pure(unittest.TestCase):
    def test_artifact_key_matches_shared_identity(self):
        self.assertEqual(m.artifact_key("0.96.0"), "client/0.96.0/macos-aarch64-darwin14.pkg")
        for bad in ("1.2", "v1.2.3", "1.2.3-rc.1", "1.2.3+b", "01.2.3", ""):
            with self.assertRaises(m.PkgError):
                m.artifact_key(bad)

    def test_workspace_tauri_versions_are_synchronized(self):
        self.assertRegex(VERSION, r"^\d+\.\d+\.\d+$")

    def test_expected_version_checks_tauri_macos_config_contract(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "crates/kanade-client").mkdir(parents=True)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "1.2.3"\n', encoding="utf-8")
            base_cfg = {"identifier": m.BUNDLE_ID, "version": "1.2.3"}
            mac_cfg = {
                "productName": m.PRODUCT_NAME,
                "bundle": {"macOS": {"minimumSystemVersion": m.MIN_OS, "signingIdentity": "-"}},
            }
            (root / "crates/kanade-client/tauri.conf.json").write_text(json.dumps(base_cfg), encoding="utf-8")
            (root / "crates/kanade-client/tauri.macos.conf.json").write_text(json.dumps(mac_cfg), encoding="utf-8")
            self.assertEqual(m.expected_version(root), "1.2.3")

            for mutate_mac in (
                lambda d: d.__setitem__("productName", "Other"),
                lambda d: d["bundle"]["macOS"].__setitem__("minimumSystemVersion", "15.0"),
                lambda d: d["bundle"]["macOS"].__setitem__("signingIdentity", "Developer ID"),
            ):
                bad = json.loads(json.dumps(mac_cfg))
                mutate_mac(bad)
                (root / "crates/kanade-client/tauri.macos.conf.json").write_text(json.dumps(bad), encoding="utf-8")
                with self.assertRaises(m.PkgError):
                    m.expected_version(root)

    def test_rejects_dangerous_paths(self):
        for bad in ("/abs", "../x", "a/../b", "a//b", "a/./b", "a\nb", "a/._b", "", "a/"):
            with self.assertRaises(m.PkgError, msg=bad):
                m.check_rel_path(bad)
        m.check_rel_path("Contents/MacOS/kanade-client")

    def _bom(self):
        expected = m.expected_app_tree()
        rows = [(".", 0o40755, "root", "wheel"), (f"./{m.APP_NAME}", 0o40755, "root", "wheel")]
        for rel, (d, mac) in expected.items():
            rows.append((f"./{m.APP_NAME}/{rel}", (0o40000 if d else 0o100000) | m.expected_mode(rel, d, mac), "root", "wheel"))
        return rows, expected

    def test_bom_accepts_exact_tree_and_rejects_deviations(self):
        rows, expected = self._bom()
        m.check_bom(rows, expected)
        cases = {
            "owner": [(p, md, "501", g) if i == 3 else (p, md, u, g) for i, (p, md, u, g) in enumerate(rows)],
            "mode": [(p, 0o100777, u, g) if i == 3 else (p, md, u, g) for i, (p, md, u, g) in enumerate(rows)],
            "symlink": rows + [(f"./{m.APP_NAME}/Contents/link", 0o120755, "root", "wheel")],
            "traversal": rows + [("./../etc/passwd", 0o100644, "root", "wheel")],
            "absolute": rows + [("/etc/passwd", 0o100644, "root", "wheel")],
            "duplicate": rows + [rows[2]],
            "missing": rows[:-1],
            "extra-script": rows + [("./Scripts/postinstall", 0o100755, "root", "wheel")],
            "carrier-mode-mismatch": rows + [(f"./._" + m.APP_NAME, 0o100644, "root", "wheel")],
        }
        for name, bad in cases.items():
            with self.assertRaises(m.PkgError, msg=name):
                m.check_bom(bad, expected)

    def test_real_bom_fixture_validates_and_rejects_carrier_drift(self):
        bom_text = (FIXTURES / "Bom.txt").read_text(encoding="utf-8")
        rows = m.parse_bom(bom_text)
        m.check_bom(rows, m.expected_app_tree())
        bad_text = bom_text.replace("./._Kanade Client.app\t40755", "./._Kanade Client.app\t100644")
        with self.assertRaises(m.PkgError):
            m.check_bom(m.parse_bom(bad_text), m.expected_app_tree())

    def test_bom_parser_rejects_malformed_rows(self):
        with self.assertRaises(m.PkgError):
            m.parse_bom("./a\t100644\troot")
        with self.assertRaises(m.PkgError):
            m.parse_bom("./a\tb\t100644\troot\twheel")
        with self.assertRaises(m.PkgError):
            m.parse_bom("./a\tnotoctal\troot\twheel")
    @unittest.skipUnless(shutil.which("cksum"), "requires POSIX cksum")
    def test_posix_cksum_matches_system_command(self):
        for data in (b"", b"icns", bytes(range(256)) * 257):
            result = subprocess.run(["cksum"], input=data, capture_output=True, check=True)
            crc, size = map(int, result.stdout.split())
            self.assertEqual((m.posix_cksum(data), len(data)), (crc, size))


    def test_posix_cksum_and_bom_payload_validation(self):
        self.assertEqual(m.posix_cksum(b"icns"), 4266274611)
        self.assertEqual(m.posix_cksum(b"notices\n"), 1413671364)
        payload = {
            "": (0o40755, b""),
            m.APP_NAME: (0o40755, b""),
        }
        for rel, (is_dir, is_macho) in m.expected_app_tree().items():
            mode = (0o40000 if is_dir else 0o100000) | m.expected_mode(rel, is_dir, is_macho)
            data = b"" if is_dir else (make_macho(tail=b"bin") if is_macho else b"content:" + rel.encode("utf-8"))
            payload[f"{m.APP_NAME}/{rel}"] = (mode, data)
        lines = []
        for name, (mode, data) in sorted(payload.items()):
            path = "." if not name else f"./{name}"
            if stat.S_ISDIR(mode):
                lines.append(f"{path}\t{mode:o}\t\troot\twheel\t")
            else:
                lines.append(f"{path}\t{mode:o}\t{len(data)}\troot\twheel\t{m.posix_cksum(data)}")
        bom_text = "\n".join(lines) + "\n"
        m.check_bom_payload(bom_text, payload)
        # Valid AppleDouble carrier in BOM has mode == target mode and size=0, cksum=0.
        with_carrier = bom_text + f"./{m.APP_NAME}/Contents/._Info.plist\t100644\t0\troot\twheel\t0\n"
        m.check_bom_payload(with_carrier, payload)

        bad_cases = {
            "cksum-mismatch": bom_text.replace(f"\t{m.posix_cksum(payload[f'{m.APP_NAME}/Contents/Info.plist'][1])}", "\t0", 1),
            "size-mismatch": bom_text.replace(f"\t{len(payload[f'{m.APP_NAME}/Contents/Info.plist'][1])}\troot", "\t999\troot", 1),
            "carrier-nonzero-size": bom_text + f"./{m.APP_NAME}/Contents/._Info.plist\t100644\t163\troot\twheel\t0\n",
            "carrier-mode-mismatch": bom_text + f"./{m.APP_NAME}/Contents/._Info.plist\t100755\t0\troot\twheel\t0\n",
            "dir-has-size": bom_text.replace(".\t40755\t\troot\twheel\t", ".\t40755\t0\troot\twheel\t", 1),
            "wrong-owner": bom_text.replace("\troot\twheel\t", "\t501\twheel\t", 1),
            "bad-columns": ".\t40755\troot\twheel\n",
        }
        for label, bad in bad_cases.items():
            with self.assertRaises(m.PkgError, msg=label):
                m.check_bom_payload(bad, payload)

    def test_distribution_template_and_generated_fixture_are_validated_distinctly(self):
        dist_fixture = (FIXTURES / "Distribution.xml").read_text(encoding="utf-8")
        # Real productbuild output passes check_distribution.
        self.assertEqual(m.check_distribution(dist_fixture.encode("utf-8"), "0.97.0"), m.COMPONENT_FILE)
        with self.assertRaises(m.PkgError):
            m.check_distribution(dist_fixture.encode("utf-8"), "9.9.9")

        # Input template passes check_distribution_template, NOT generated check_distribution.
        template = m.distribution_xml(VERSION, 10)
        self.assertEqual(m.check_distribution_template(template.encode("utf-8"), VERSION), m.COMPONENT_FILE)
        with self.assertRaises(m.PkgError):
            m.check_distribution(template.encode("utf-8"), VERSION)

        mutations = (
            ('hostArchitectures="arm64"', 'hostArchitectures="x86_64"'),
            ('min="14.0"', 'min="13.0"'),
            ('enable_currentUserHome="false"', 'enable_currentUserHome="true"'),
            ('customize="never"', 'customize="never" installation-check="evil()"'),
            ('updateKBytes="0"', 'updateKBytes="1"'),
            ("#kanade-client-component.pkg", "kanade-client-component.pkg"),
            ("</installer-gui-script>", "<installation-check script='x()'/></installer-gui-script>"),
            ("</installer-gui-script>", "<script>evil()</script></installer-gui-script>"),
            ('<?xml version="1.0" encoding="utf-8" standalone="yes"?>', '<?xml version="1.0"?><!DOCTYPE foo>'),
        )
        for old, new in mutations:
            mutated = dist_fixture.replace(old, new)
            self.assertNotEqual(mutated, dist_fixture, msg=old)
            with self.assertRaises(m.PkgError, msg=new):
                m.check_distribution(mutated.encode("utf-8"), "0.97.0")

        root = ET.fromstring(dist_fixture)
        root[:] = reversed(root[:])
        m.check_distribution(ET.tostring(root), "0.97.0")
        root.find("options").tail = "unexpected content"
        with self.assertRaises(m.PkgError):
            m.check_distribution(ET.tostring(root), "0.97.0")

    def test_package_info_fixture_strict_allowlist(self):
        pkg_info = (FIXTURES / "PackageInfo.xml").read_text(encoding="utf-8")
        gen = m.check_package_info(pkg_info.encode("utf-8"), "0.97.0")
        self.assertTrue(gen)
        with self.assertRaises(m.PkgError):
            m.check_package_info(pkg_info.encode("utf-8"), "0.96.0")

        mutations = (
            ('relocatable="false"', 'relocatable="true"'),
            ('format-version="2"', 'format-version="1"'),
            ('overwrite-permissions="true"', 'overwrite-permissions="false"'),
            ('postinstall-action="none"', 'postinstall-action="restart"'),
            ('auth="root"', 'auth="none"'),
            ('install-location="/Applications"', 'install-location="/tmp"'),
            ('install-location="/Applications"', 'install-location="/Applications" unexpected="bad"'),
            ("<bundle-version/>", f'<bundle-version><bundle id="{m.BUNDLE_ID}"/></bundle-version>'),
            ("<relocate/>", f'<relocate><bundle id="{m.BUNDLE_ID}"/></relocate>'),
            ("<update-bundle/>", f'<update-bundle><bundle id="{m.BUNDLE_ID}"/></update-bundle>'),
            ("<atomic-update-bundle/>", f'<atomic-update-bundle><bundle id="{m.BUNDLE_ID}"/></atomic-update-bundle>'),
            (f'<upgrade-bundle>\n        <bundle id="{m.BUNDLE_ID}"/>\n    </upgrade-bundle>', "<upgrade-bundle/>"),
            (f'<strict-identifier>\n        <bundle id="{m.BUNDLE_ID}"/>\n    </strict-identifier>', "<strict-identifier/>"),
            ("</pkg-info>", "<scripts><postinstall file='./post'/></scripts></pkg-info>"),
            ('<?xml version="1.0" encoding="utf-8"?>', '<?xml version="1.0"?><!DOCTYPE x>'),
        )
        for old, new in mutations:
            mutated = pkg_info.replace(old, new)
            self.assertNotEqual(mutated, pkg_info, msg=old)
            with self.assertRaises(m.PkgError, msg=new):
                m.check_package_info(mutated.encode("utf-8"), "0.97.0")

        root = ET.fromstring(pkg_info)
        root[:] = reversed(root[:])
        m.check_package_info(ET.tostring(root), "0.97.0")
        root.find("payload").text = "unexpected content"
        with self.assertRaises(m.PkgError):
            m.check_package_info(ET.tostring(root), "0.97.0")

    def test_macho_header_and_load_command_contract(self):
        self.assertEqual(m.check_arm64_macho_bytes(make_macho(minos=(14, 0, 0))), 14 << 16)
        self.assertEqual(m.check_arm64_macho_bytes(make_macho(minos=(11, 0, 0))), 11 << 16)
        self.assertEqual(m.format_macho_version(14 << 16), "14.0")
        self.assertEqual(m.format_macho_version((14 << 16) | (2 << 8) | 1), "14.2.1")

        # Non-macOS platform LC_BUILD_VERSION + valid macOS LC_BUILD_VERSION should still accept macOS entry.
        macos_cmd = struct.pack("<6I", m.LC_BUILD_VERSION, 24, m.PLATFORM_MACOS, 14 << 16, 0, 0)
        dup_macos = make_macho(minos=(14, 0, 0), ncmds=2, extra_cmds=macos_cmd)

        bad_images = {
            "x86_64": make_macho(cputype=0x0100_0007),
            "dylib": make_macho(filetype=6),
            "minos-15": make_macho(minos=(15, 0, 0)),
            "minos-14.1": make_macho(minos=(14, 1, 0)),
            "minos-14.0.1": make_macho(minos=(14, 0, 1)),
            "fat": b"\xca\xfe\xba\xbe\x00\x00\x00\x02",
            "elf": b"\x7fELF\x02\x01\x01\x00rest",
            "empty": b"",
            "truncated": make_macho()[:20],
            "legacy-version-min-macosx": make_macho(cmd=0x24),
            "no-build-version": make_macho(cmd=0x19),
            "ios-platform": make_macho(platform_id=2),
            "duplicate-macos-build-version": dup_macos,
            "cmdsize-past-table": make_macho(cmdsize=1000, sizeofcmds=24),
            "cmdsize-unaligned": make_macho(cmdsize=20, sizeofcmds=20),
            "cmdsize-too-small-for-build-ver": make_macho(cmdsize=16, sizeofcmds=16),
            "zero-ncmds": make_macho(ncmds=0),
            "too-many-ncmds": make_macho(ncmds=m.MAX_LOAD_COMMANDS + 1),
        }
        for label, img in bad_images.items():
            with self.assertRaises(m.PkgError, msg=label):
                m.check_arm64_macho_bytes(img)

    def test_info_plist_xml_contract_and_lifecycle_extensibility(self):
        # Standard XML plist passes.
        m.check_info_plist_bytes(make_info_plist(VERSION), VERSION)
        # Future lifecycle keys are NOT rejected.
        lifecycle_xml = (
            "<key>LSUIElement</key><true/>"
            "<key>NSSupportsAutomaticTermination</key><false/>"
        )
        m.check_info_plist_bytes(make_info_plist(VERSION, extra_xml=lifecycle_xml), VERSION)

        bad_plists = {
            "binary": make_info_plist(VERSION, binary=True),
            "duplicate-key": make_info_plist(VERSION, extra_xml=f"<key>CFBundleName</key><string>{m.PRODUCT_NAME}</string>"),
            "url-types": make_info_plist(VERSION, extra_xml="<key>CFBundleURLTypes</key><array/>"),
            "wrong-version": make_info_plist("0.0.1"),
            "custom-doctype": b'<!DOCTYPE plist SYSTEM "http://example.com/evil.dtd"><plist><dict/></plist>',
            "entity": b"<!ENTITY x 'y'><plist><dict/></plist>",
            "invalid-utf8": b"\xff\xfe<plist/>",
            "malformed-xml": b"<plist><dict></plist>",
            "wrong-value-type": make_info_plist(VERSION).replace(
                f"<string>{m.MIN_OS}</string>".encode("utf-8"),
                f"<real>{m.MIN_OS}</real>".encode("utf-8"),
            ),
        }
        for label, data in bad_plists.items():
            with self.assertRaises(m.PkgError, msg=label):
                m.check_info_plist_bytes(data, VERSION)

    def test_lifecycle_marker_required_for_new_artifacts(self):
        marker = "<key>KanadeLifecycleProtocol</key><string>1</string>"
        m.check_info_plist_bytes(make_info_plist(VERSION, extra_xml=marker), VERSION, require_lifecycle=True)
        for xml in ("", marker.replace("<string>1</string>", "<integer>1</integer>"),
                    marker.replace("<string>1</string>", "<string>2</string>")):
            with self.assertRaises(m.PkgError):
                m.check_info_plist_bytes(make_info_plist(VERSION, extra_xml=xml), VERSION, require_lifecycle=True)

    def test_component_plist_is_not_relocatable(self):
        (item,) = plistlib.loads(m.component_plist())
        self.assertFalse(item["BundleIsRelocatable"])
        self.assertTrue(item["BundleHasStrictIdentifier"])
        self.assertEqual(item["RootRelativeBundlePath"], m.APP_NAME)


class ArchiveParsing(unittest.TestCase):
    def setUp(self):
        self.rows, self.expected = Pure()._bom()

    def cpio(self, rows=None, overrides=None, data_map=None):
        result = bytearray()
        default_data = {
            f"./{m.APP_NAME}/Contents/MacOS/{m.EXECUTABLE}": make_macho(tail=b"exe"),
            f"./{m.APP_NAME}/Contents/Info.plist": make_info_plist(VERSION),
            f"./{m.APP_NAME}/Contents/Resources/icon.icns": b"icns",
            f"./{m.APP_NAME}/Contents/Resources/THIRD-PARTY-NOTICES.md": b"notices\n",
            f"./{m.APP_NAME}/Contents/_CodeSignature/CodeResources": b"sig",
        }
        if data_map:
            default_data.update(data_map)
        for name, mode, _, _ in rows or self.rows:
            body = b"" if stat.S_ISDIR(mode) else default_data.get(name, b"x")
            raw_name = name.encode("utf-8") + b"\0"
            fields = [1, len(result), mode, 0, 0, 1, 0, 0, len(raw_name), len(body)]
            if overrides:
                overrides(raw_name, fields)
            result += b"070707" + b"".join(f"{v:0{w}o}".encode() for v, w in zip(fields, (6, 6, 6, 6, 6, 6, 6, 11, 6, 11)))
            result += raw_name
            result += body[: fields[-1]]
        result += b"070707" + b"000000" * 7 + b"00000000000" + b"000013" + b"00000000000" + b"TRAILER!!!\0"
        return bytes(result)

    def test_cpio_roundtrip(self):
        entries = m.payload_entries(io.BytesIO(self.cpio()), self.expected, version=VERSION)
        with tempfile.TemporaryDirectory() as t:
            root = pathlib.Path(t) / "restored"
            m.restore_payload(entries, root)
            self.assertEqual((root / m.APP_NAME / "Contents/Resources/icon.icns").read_bytes(), b"icns")

    def test_cpio_rejects_paths_types_metadata_and_limits(self):
        for index, value in ((2, 0o120644), (2, 0o020644), (2, 0o100777),
                             (3, 501), (4, 20), (5, 2), (8, 5000), (9, m.MAX_PAYLOAD_BYTES + 1)):
            def change(name, fields):
                if name.endswith(b"Info.plist\0"):
                    fields[index] = value
            with self.subTest(index=index, value=value), self.assertRaises(m.PkgError):
                m.payload_entries(io.BytesIO(self.cpio(overrides=change)), self.expected)
        for rows in (self.rows + [("./../escape", 0o100644, "root", "wheel")],
                     self.rows + [("/absolute", 0o100644, "root", "wheel")],
                     self.rows + [self.rows[-1]], self.rows[1:],
                     self.rows + [("./._orphan", 0o100644, "root", "wheel")]):
            with self.assertRaises(m.PkgError):
                m.payload_entries(io.BytesIO(self.cpio(rows)), self.expected)
        for data in (self.cpio()[:-1], self.cpio() + b"evil", self.cpio().replace(b"070707", b"070708", 1)):
            with self.assertRaises(m.PkgError):
                m.payload_entries(io.BytesIO(data), self.expected)

    def test_cpio_rejects_bad_macho_script_empty_and_unexpected_macho(self):
        bad_payloads = {
            "x86_64-exe": {f"./{m.APP_NAME}/Contents/MacOS/{m.EXECUTABLE}": make_macho(cputype=0x0100_0007)},
            "minos-15-exe": {f"./{m.APP_NAME}/Contents/MacOS/{m.EXECUTABLE}": make_macho(minos=(15, 0, 0))},
            "script-resource": {f"./{m.APP_NAME}/Contents/Resources/icon.icns": b"#!/bin/sh\n"},
            "empty-resource": {f"./{m.APP_NAME}/Contents/Resources/icon.icns": b""},
            "unexpected-macho-resource": {f"./{m.APP_NAME}/Contents/Resources/icon.icns": make_macho()},
            "bad-info-plist": {f"./{m.APP_NAME}/Contents/Info.plist": make_info_plist("0.0.1")},
        }
        for label, dmap in bad_payloads.items():
            with self.assertRaises(m.PkgError, msg=label):
                m.payload_entries(io.BytesIO(self.cpio(data_map=dmap)), self.expected, version=VERSION)

    def test_cpio_requires_directory_parents_before_restoration(self):
        rows = [(".", 0o40755, "root", "wheel"), ("./file/child", 0o100644, "root", "wheel")]
        with patch.object(m, "check_bom"), self.assertRaisesRegex(m.PkgError, "directory parent"):
            m.payload_entries(io.BytesIO(self.cpio(rows)), self.expected)

    def test_cpio_aggregate_limits_and_appledouble_contract(self):
        # Pick a byte limit above the largest single entry but below the aggregate total.
        aggregate_limit = len(make_info_plist(VERSION)) + 1
        for key, value in (("MAX_PAYLOAD_BYTES", aggregate_limit), ("MAX_FILES", 1)):
            with patch.object(m, key, value), self.assertRaisesRegex(m.PkgError, "expansion limit"):
                m.payload_entries(io.BytesIO(self.cpio()), self.expected)

        carrier_path = f"./{m.APP_NAME}/Contents/._Info.plist"
        rows = self.rows + [(carrier_path, 0o100644, "root", "wheel")]
        valid_carrier = make_appledouble(b"\x01" * 11)
        entries = m.payload_entries(
            io.BytesIO(self.cpio(rows, data_map={carrier_path: valid_carrier})),
            self.expected,
            version=VERSION,
        )
        self.assertNotIn(f"{m.APP_NAME}/Contents/._Info.plist", entries)

        # Link count mismatch rejected.
        def change_links(name, fields):
            if name.endswith(b"._Info.plist\0"):
                fields[5] = 2
        with self.assertRaisesRegex(m.PkgError, "AppleDouble link count"):
            m.payload_entries(
                io.BytesIO(self.cpio(rows, overrides=change_links, data_map={carrier_path: valid_carrier})),
                self.expected,
            )

        # Malformed AppleDouble carrier bytes rejected (wrong xattr, non-empty Finder info, short payload).
        for label, bad_carrier in (
            ("short", b"x"),
            ("wrong-xattr-name", valid_carrier.replace(b"com.apple.provenance\x00", b"com.apple.quarantine\x00")),
            ("dirty-finder-info", valid_carrier[:55] + b"\x01" + valid_carrier[56:]),
            ("extra-byte", valid_carrier + b"\x00"),
        ):
            with self.assertRaises(m.PkgError, msg=label):
                m.payload_entries(
                    io.BytesIO(self.cpio(rows, data_map={carrier_path: bad_carrier})),
                    self.expected,
                )

    def test_xar_roundtrip_and_rejects_before_writing(self):
        with tempfile.TemporaryDirectory() as t:
            pkg = pathlib.Path(t) / "test.pkg"
            pkg.write_bytes(build_xar({}))
            dest = pathlib.Path(t) / "good"
            m.inspect_xar(pkg, dest)
            self.assertEqual((dest / m.COMPONENT_FILE / "Payload").read_bytes(), b"x")

            def overlap_streams(toc):
                files = toc.findall(".//file")
                # Force two files to point at the exact same heap byte offset 0.
                for f in files:
                    off = f.find("data/offset")
                    if off is not None:
                        off.text = "0"

            mutations = [
                lambda toc: setattr(toc.find("file/name"), "text", "../escape"),
                lambda toc: setattr(toc.find("file/type"), "text", "symlink"),
                lambda toc: toc.find("file/type").set("link", "1"),
                lambda toc: toc.find("file/type").set("extra", "1"),
                lambda toc: ET.SubElement(toc.find("file"), "link"),
                lambda toc: ET.SubElement(toc.find("file/data"), "link"),
                lambda toc: setattr(toc.find("file/data/size"), "text", str(m.MAX_PAYLOAD_BYTES + 1)),
                lambda toc: setattr(toc.find("file/data/offset"), "text", "999999"),
                lambda toc: setattr(toc.find("file/data/size"), "text", "-1"),
                lambda toc: setattr(toc.find("file/data/size"), "text", "abc"),
                lambda toc: setattr(ET.SubElement(toc.find("file"), "name"), "text", "elsewhere"),
                lambda toc: toc.append(toc.find("file")),
                lambda toc: toc.remove(toc.find("file")),
                overlap_streams,
            ]
            for mutate in mutations:
                pkg.write_bytes(build_xar({}, mutate=mutate))
                dest = pathlib.Path(t) / "bad"
                with self.assertRaises(m.PkgError):
                    m.inspect_xar(pkg, dest)
                self.assertFalse(dest.exists())

    def test_bounded_zlib_and_gzip_reject_bombs_truncation_and_trailing_data(self):
        compressed = zlib.compress(b"a" * 10000)
        self.assertEqual(m.bounded_zlib(compressed, 10000), b"a" * 10000)
        for data, size in ((compressed, 10), (compressed[:-1], 10000), (compressed + b"extra", 10000)):
            with self.assertRaises(m.PkgError):
                m.bounded_zlib(data, size)

        gz = gzip.compress(b"hello payload")
        self.assertEqual(m.bounded_gzip(gz), b"hello payload")
        for bad in (gz[:-2], gz + b"trailing", b"not-gzip"):
            with self.assertRaises(m.PkgError):
                m.bounded_gzip(bad)
        with patch.object(m, "MAX_PAYLOAD_BYTES", 8), self.assertRaises(m.PkgError):
            m.bounded_gzip(gz)

    def test_synthetic_pkg_reproducibility_ignores_provenance_and_generator_version(self):
        dist = (FIXTURES / "Distribution.xml").read_text(encoding="utf-8").replace("0.97.0", VERSION).encode("utf-8")
        info_a = (FIXTURES / "PackageInfo.xml").read_text(encoding="utf-8").replace("0.97.0", VERSION).encode("utf-8")
        info_b = info_a.replace(b"InstallCmds-883 (26A434)", b"InstallCmds-999 (26B999)")
        carrier_path = f"./{m.APP_NAME}/Contents/._Info.plist"
        rows_with_carrier = self.rows + [(carrier_path, 0o100644, "root", "wheel")]
        cpio_a = gzip.compress(self.cpio())
        cpio_b = gzip.compress(
            self.cpio(rows_with_carrier, data_map={carrier_path: make_appledouble(b"\x99" * 11)})
        )
        with tempfile.TemporaryDirectory() as t:
            pkg_a = pathlib.Path(t) / "a.pkg"
            pkg_b = pathlib.Path(t) / "b.pkg"
            pkg_a.write_bytes(
                build_xar({
                    "Distribution": dist,
                    f"{m.COMPONENT_FILE}/PackageInfo": info_a,
                    f"{m.COMPONENT_FILE}/Bom": b"bom",
                    f"{m.COMPONENT_FILE}/Payload": cpio_a,
                })
            )
            pkg_b.write_bytes(
                build_xar({
                    "Distribution": dist,
                    f"{m.COMPONENT_FILE}/PackageInfo": info_b,
                    f"{m.COMPONENT_FILE}/Bom": b"bom",
                    f"{m.COMPONENT_FILE}/Payload": cpio_b,
                })
            )
            res_a = m.inspect_pkg_structure(pkg_a, VERSION)
            res_b = m.inspect_pkg_structure(pkg_b, VERSION)
            self.assertNotEqual(m.sha256(pkg_a), m.sha256(pkg_b))
            self.assertEqual(res_a["payload_sha256"], res_b["payload_sha256"])
            self.assertEqual(res_a["executable_sha256"], res_b["executable_sha256"])
            self.assertEqual(res_a["semantic_metadata"], res_b["semantic_metadata"])
            self.assertEqual(res_a["semantic_metadata_sha256"], res_b["semantic_metadata_sha256"])

    def test_build_failure_preserves_existing_artifacts_and_records_reused_app_source(self):
        with tempfile.TemporaryDirectory() as t:
            root = pathlib.Path(t)
            app = root / m.APP_NAME
            (app / "Contents/MacOS").mkdir(parents=True)
            (app / "Contents/Resources").mkdir()
            (app / "Contents/_CodeSignature").mkdir()
            (app / "Contents/MacOS" / m.EXECUTABLE).write_bytes(make_macho(tail=b"exe"))
            (app / "Contents/Info.plist").write_bytes(make_info_plist(VERSION))
            (app / "Contents/Resources/icon.icns").write_bytes(b"icns")
            (app / "Contents/Resources/THIRD-PARTY-NOTICES.md").write_text("notices\n", encoding="utf-8")
            (app / "Contents/_CodeSignature/CodeResources").write_bytes(b"sig")

            out = root / "out"
            existing_pkg = out / m.artifact_key(VERSION)
            existing_pkg.parent.mkdir(parents=True)
            existing_pkg.write_bytes(b"previous-valid-pkg")
            existing_record = out / "build-record.json"
            existing_record.write_text('{"previous": true}\n', encoding="utf-8")

            def fake_run(*cmd, check=True):
                if cmd[0] == "pkgbuild" and "--analyze" in cmd:
                    pathlib.Path(cmd[-1]).write_bytes(plistlib.dumps([{"RootRelativeBundlePath": m.APP_NAME}]))
                elif cmd[0] == "productbuild":
                    pathlib.Path(cmd[-1]).write_bytes(b"new-staged-pkg")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            # Failure during validation must NOT touch existing_pkg or existing_record.
            with (
                patch.object(m, "validate_app"),
                patch.object(m, "check_app_modes"),
                patch.object(m, "run", side_effect=fake_run),
                patch.object(m, "_validate_pkg_details", side_effect=m.PkgError("boom")),
                self.assertRaisesRegex(m.PkgError, "boom"),
            ):
                m.build(app, out, production=False, app_source="reused")
            self.assertEqual(existing_pkg.read_bytes(), b"previous-valid-pkg")
            self.assertEqual(existing_record.read_text(encoding="utf-8"), '{"previous": true}\n')

            # A failed record replacement rolls back the published package.
            fake_details = {
                "generator_version": "InstallCmds-test",
                "payload_sha256": "a" * 64,
                "executable_sha256": "b" * 64,
                "executable_min_os": "14.0",
                "semantic_metadata_sha256": "c" * 64,
            }
            real_replace = m.os.replace

            def fail_record(src, dest):
                if dest == existing_record:
                    raise PermissionError("record replacement blocked")
                real_replace(src, dest)

            with (
                patch.object(m, "validate_app"),
                patch.object(m, "check_app_modes"),
                patch.object(m, "run", side_effect=fake_run),
                patch.object(m, "_validate_pkg_details", return_value=(VERSION, fake_details)),
                patch.object(m.os, "replace", side_effect=fail_record),
                self.assertRaisesRegex(PermissionError, "record replacement blocked"),
            ):
                m.build(app, out, production=False, app_source="reused")
            self.assertEqual(existing_pkg.read_bytes(), b"previous-valid-pkg")
            self.assertEqual(existing_record.read_text(encoding="utf-8"), '{"previous": true}\n')

            with (
                patch.object(m, "validate_app"),
                patch.object(m, "check_app_modes"),
                patch.object(m, "run", side_effect=fake_run),
                patch.object(m, "_validate_pkg_details", return_value=(VERSION, fake_details)),
            ):
                pkg, record = m.build(app, out, production=False, app_source="reused")
            self.assertEqual(pkg.read_bytes(), b"new-staged-pkg")
            self.assertEqual(record["app_source"], "reused")
            self.assertFalse(record["app_provenance_guaranteed"])
            self.assertEqual(record["payload_sha256"], "a" * 64)
            self.assertEqual(record["executable_sha256"], "b" * 64)
            self.assertEqual(record["minimum_os"], m.MIN_OS)
            self.assertEqual(record["tool_versions"]["pkg_generator"], "InstallCmds-test")
            self.assertFalse(record["reproducibility"]["pkg_bytes_reproducible"])
            self.assertFalse(record["reproducibility"]["app_rebuild_reproducible"])

            with (
                patch.object(m, "validate_app"),
                patch.object(m, "check_app_modes"),
                patch.object(m, "run", side_effect=fake_run),
                patch.object(m, "_validate_pkg_details", return_value=(VERSION, fake_details)),
                patch.object(m, "git_dirty", return_value=False),
            ):
                _, built_record = m.build(app, out, production=False, app_source="built")
            self.assertFalse(built_record["app_provenance_guaranteed"])

    def test_analyzed_components_must_be_exactly_one_expected_bundle(self):
        for bad in ([], {}, [{"RootRelativeBundlePath": "Other.app"}],
                    [{"RootRelativeBundlePath": m.APP_NAME}] * 2):
            with self.assertRaises(m.PkgError):
                m.component_plist(bad)
        result = plistlib.loads(m.component_plist([dict(RootRelativeBundlePath=m.APP_NAME, Extra="retained")]))
        self.assertEqual(result[0]["Extra"], "retained")
        self.assertFalse(result[0]["BundleIsVersionChecked"])


@needs_mac
class Native(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = pathlib.Path(tempfile.mkdtemp(prefix="kanade-pkgtest-"))
        cls.app = make_app(cls.tmp)
        cls.out = cls.tmp / "out"
        cls.pkg, cls.record = m.build(cls.app, cls.out, production=False)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def fresh(self, **kw):
        d = pathlib.Path(tempfile.mkdtemp(dir=self.tmp))
        return make_app(d, **kw)

    def test_good_app_and_pkg_validate(self):
        m.validate_app(self.app)
        self.assertEqual(m.validate_pkg(self.pkg, self.app), VERSION)
        self.assertEqual(m.validate_pkg(self.pkg), VERSION)
        self.assertEqual(self.pkg.relative_to(self.out).as_posix(), m.artifact_key(VERSION))
        self.assertFalse(self.record["gatekeeper_trusted"])
        self.assertEqual(self.record["installer_signature"], "none")
        self.assertEqual(len(self.record["sha256"]), 64)
        self.assertEqual(len(self.record["payload_sha256"]), 64)
        self.assertEqual(len(self.record["executable_sha256"]), 64)
        self.assertEqual(self.record["minimum_os"], m.MIN_OS)
        self.assertEqual(self.record["executable_min_os"], m.MIN_OS)

    def test_same_app_reproducible_payload_and_semantic_metadata(self):
        out_a = self.tmp / "repro-a"
        out_b = self.tmp / "repro-b"
        pkg_a, rec_a = m.build(self.app, out_a, production=False, app_source="reused")
        pkg_b, rec_b = m.build(self.app, out_b, production=False, app_source="reused")
        self.assertEqual(rec_a["payload_sha256"], rec_b["payload_sha256"])
        self.assertEqual(rec_a["executable_sha256"], rec_b["executable_sha256"])
        self.assertEqual(rec_a["semantic_metadata_sha256"], rec_b["semantic_metadata_sha256"])
        self.assertEqual(rec_a["app_source"], "reused")
        self.assertFalse(rec_a["app_provenance_guaranteed"])
        self.assertEqual(
            m.inspect_pkg_structure(pkg_a, VERSION)["semantic_metadata"],
            m.inspect_pkg_structure(pkg_b, VERSION)["semantic_metadata"],
        )

    def test_pkg_has_no_scripts_and_root_wheel_payload(self):
        members = subprocess.run(["xar", "-tf", self.pkg], capture_output=True, text=True).stdout.split()
        self.assertFalse([x for x in members if "Scripts" in x])
        with tempfile.TemporaryDirectory() as t:
            dest = pathlib.Path(t) / "x"
            sh("pkgutil", "--expand", self.pkg, dest)
            bom = subprocess.run(
                ["lsbom", "-p", "fmUG", dest / m.COMPONENT_FILE / "Bom"], capture_output=True, text=True
            ).stdout
        self.assertTrue(all(row.endswith("root\twheel") for row in bom.splitlines()))

    def test_pkgutil_metadata(self):
        out = subprocess.run(["pkgutil", "--payload-files", self.pkg], capture_output=True, text=True).stdout
        self.assertIn(f"./{m.APP_NAME}/Contents/MacOS/{m.EXECUTABLE}", out.splitlines())

    def test_version_and_identifier_mismatch(self):
        with self.assertRaises(m.PkgError):
            m.validate_app(self.fresh(version="0.0.1"))
        with self.assertRaises(m.PkgError):
            m.validate_app(self.fresh(bundle_id="com.example.other"))

    def test_wrong_architecture_and_deployment_target(self):
        with self.assertRaises(m.PkgError):
            m.validate_app(self.fresh(arch="x86_64"))
        with self.assertRaises(m.PkgError):
            m.validate_app(self.fresh(target="15.0"))

    def test_signature_integrity(self):
        with self.assertRaises(m.PkgError):
            m.validate_app(self.fresh(sign=False))
        app = self.fresh()
        with open(app / "Contents/Resources/icon.icns", "ab") as f:
            f.write(b"tamper")
        with self.assertRaises(m.PkgError):
            m.validate_app(app)

    def test_missing_resources(self):
        for rel in ("Contents/Resources/icon.icns", "Contents/Resources/THIRD-PARTY-NOTICES.md"):
            app = self.fresh()
            (app / rel).unlink()
            with self.assertRaises(m.PkgError, msg=rel):
                m.validate_app(app)

    def test_symlink_and_extra_files_rejected(self):
        app = self.fresh()
        os.symlink("/etc/passwd", app / "Contents/Resources/link")
        with self.assertRaises(m.PkgError):
            m.walk_app(app)
        app = self.fresh()
        (app / "Contents/Resources/run.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        with self.assertRaises(m.PkgError):
            m.walk_app(app)
        app = self.fresh()
        os.symlink(app / "Contents/MacOS", app / "Contents/Alias")
        with self.assertRaises(m.PkgError):
            m.walk_app(app)

    def test_pkg_validated_against_a_different_app_fails(self):
        other = self.fresh()
        (other / "Contents/Resources/icon.icns").write_bytes(b"different-icon")
        sh("codesign", "--force", "--sign", "-", other)
        with self.assertRaises(m.PkgError):
            m.validate_pkg(self.pkg, other)

    def test_pkg_with_scripts_is_rejected(self):
        with tempfile.TemporaryDirectory(dir=self.tmp) as t:
            t = pathlib.Path(t)
            scripts = t / "scripts"
            scripts.mkdir()
            (scripts / "postinstall").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(scripts / "postinstall", 0o755)
            payload = t / "payload"
            payload.mkdir()
            m.stage(self.app, payload)
            (t / "c.plist").write_bytes(m.component_plist())
            parts = t / "parts"
            parts.mkdir()
            sh("pkgbuild", "--root", payload, "--component-plist", t / "c.plist", "--identifier", m.COMPONENT_ID,
               "--version", VERSION, "--install-location", m.INSTALL_LOCATION, "--ownership", "recommended",
               "--scripts", scripts, parts / m.COMPONENT_FILE)
            (t / "Distribution").write_text(m.distribution_xml(VERSION, 10), encoding="utf-8")
            bad = t / "out" / m.artifact_key(VERSION)
            bad.parent.mkdir(parents=True)
            sh("productbuild", "--distribution", t / "Distribution", "--package-path", parts, bad)
            with self.assertRaises(m.PkgError):
                m.validate_pkg(bad, self.app)

    def test_pkg_with_symlink_payload_is_rejected(self):
        with tempfile.TemporaryDirectory(dir=self.tmp) as t:
            t = pathlib.Path(t)
            payload = t / "payload"
            payload.mkdir()
            staged = m.stage(self.app, payload)
            os.symlink("/etc", staged / "Contents/Resources/escape")
            (t / "c.plist").write_bytes(m.component_plist())
            parts = t / "parts"
            parts.mkdir()
            sh("pkgbuild", "--root", payload, "--component-plist", t / "c.plist", "--identifier", m.COMPONENT_ID,
               "--version", VERSION, "--install-location", m.INSTALL_LOCATION, "--ownership", "recommended",
               parts / m.COMPONENT_FILE)
            (t / "Distribution").write_text(m.distribution_xml(VERSION, 10), encoding="utf-8")
            bad = t / "out" / m.artifact_key(VERSION)
            bad.parent.mkdir(parents=True)
            sh("productbuild", "--distribution", t / "Distribution", "--package-path", parts, bad)
            with self.assertRaises(m.PkgError):
                m.validate_pkg(bad, self.app)

    def test_wrong_artifact_name_rejected(self):
        wrong = self.tmp / "client" / VERSION / "other.pkg"
        wrong.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(self.pkg, wrong)
        with self.assertRaises(m.PkgError):
            m.validate_pkg(wrong, self.app)


if __name__ == "__main__":
    unittest.main(verbosity=2)
