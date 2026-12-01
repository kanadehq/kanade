#!/usr/bin/env python3
"""Build and validate the payload-only Kanade Client .pkg (Apple Silicon, macOS 14+).

    client_macos_pkg.py build --app <Kanade Client.app> --out <dir> [--app-source built|reused|external]
    client_macos_pkg.py validate --pkg <file.pkg> [--app <Kanade Client.app>]

The package carries exactly /Applications/Kanade Client.app: no scripts, no
LaunchAgent, no session helper. It is NOT signed (Developer ID Installer and
notarization are deferred); the ad-hoc signature covers the app bundle only.
Every check raises PkgError so callers and tests get a precise failure.
"""
import argparse
import datetime
import hashlib
import io
import json
import os
import pathlib
import platform
import plistlib
import re
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import tomllib
import xml.etree.ElementTree as ET
import zlib

ROOT = pathlib.Path(__file__).resolve().parents[2]

BUNDLE_ID = "com.yukimemi.kanade-client"
PRODUCT_NAME = "Kanade Client"
APP_NAME = "Kanade Client.app"
EXECUTABLE = "kanade-client"
COMPONENT_ID = BUNDLE_ID + ".pkg"
PRODUCT_ID = BUNDLE_ID + ".product"
COMPONENT_FILE = "kanade-client-component.pkg"
INSTALL_LOCATION = "/Applications"
MIN_OS = "14.0"
# Shared ArtifactIdentity: role=client os=macos arch=aarch64 distro_abi=darwin14 format=pkg.
IDENTITY = dict(role="client", os="macos", arch="aarch64", distro_abi="darwin14", format="pkg")
ARTIFACT_BASENAME = "macos-aarch64-darwin14.pkg"
VERSION_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
MAX_FILES = 64
MAX_PAYLOAD_BYTES = 256 * 1024 * 1024
MACHO_MAGIC = {
    b"\xcf\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xfe\xed\xfa\xce",
    b"\xca\xfe\xba\xbe",
    b"\xbe\xba\xfe\xca",
    b"\xca\xfe\xba\xbf",
    b"\xbf\xba\xfe\xca",
}
APP_FILES = {
    "Contents/Info.plist",
    f"Contents/MacOS/{EXECUTABLE}",
    "Contents/Resources/icon.icns",
    "Contents/Resources/THIRD-PARTY-NOTICES.md",
    "Contents/_CodeSignature/CodeResources",
}
APP_DIRS = {"Contents", "Contents/MacOS", "Contents/Resources", "Contents/_CodeSignature"}

# Mach-O header and load-command constants matching crates/kanade-agent/src/native_install/macho.rs.
MH_MAGIC_64 = 0xFEED_FACF
CPU_TYPE_ARM64 = 0x0100_000C
MH_EXECUTE = 2
LC_BUILD_VERSION = 0x32
PLATFORM_MACOS = 1
MACHO_HEADER_LEN = 32
MAX_LOAD_COMMANDS = 4096
MAX_LOAD_COMMANDS_BYTES = 1 << 20
SUPPORTED_MIN_OS_ENCODED = 14 << 16

APPLE_PLIST_DOCTYPE = (
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
    '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
)

# Narrow AppleDouble form emitted by pkgbuild when build hosts stamp com.apple.provenance:
# empty Finder info/resource fork and exactly one 11-byte provenance attribute.
APPLEDOUBLE_PREFIX = bytes([
    0, 5, 22, 7, 0, 2, 0, 0, 77, 97, 99, 32, 79, 83, 32, 88, 32, 32, 32, 32, 32, 32, 32,
    32, 0, 2, 0, 0, 0, 9, 0, 0, 0, 50, 0, 0, 0, 113, 0, 0, 0, 2, 0, 0, 0, 163, 0, 0, 0, 0,
])
APPLEDOUBLE_ATTR_META = bytes([
    0, 0, 0, 0, 0, 0, 0, 163, 0, 0, 0, 152, 0, 0, 0, 11, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 1,
])
APPLEDOUBLE_ATTR_ENTRY = bytes([0, 0, 0, 152, 0, 0, 0, 11, 0, 0, 21])
APPLEDOUBLE_ATTR_NAME = b"com.apple.provenance\x00"

VALID_APP_SOURCES = {"built", "reused", "external"}


class PkgError(Exception):
    pass


def require(cond, message):
    if not cond:
        raise PkgError(message)


def run(*cmd, check=True):
    done = subprocess.run(
        [str(c) for c in cmd],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if check and done.returncode != 0:
        raise PkgError(f"{cmd[0]} failed ({done.returncode}): {done.stderr.strip() or done.stdout.strip()}")
    return done


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def parse_uint(text, label="number"):
    require(isinstance(text, str) and text.isascii() and text.isdigit(), f"invalid {label}: {text!r}")
    return int(text)


def parse_xml_bytes(raw, label):
    require(isinstance(raw, (bytes, bytearray)), f"{label}: expected bytes")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as err:
        raise PkgError(f"{label}: invalid UTF-8: {err}") from err
    require("<!ENTITY" not in text and "<!DOCTYPE" not in text, f"{label}: XML declarations forbidden")
    try:
        return ET.fromstring(text)
    except ET.ParseError as err:
        raise PkgError(f"{label}: malformed XML: {err}") from err


def _read_bytes_or_path(source):
    if isinstance(source, (bytes, bytearray)):
        return bytes(source)
    return pathlib.Path(source).read_bytes()


def _one_child(node, tag, label):
    children = [child for child in node if child.tag == tag]
    require(len(children) == 1, f"{label}: expected exactly one <{tag}>, found {len(children)}")
    return children[0]


def _exact_attrs(node, expected, label):
    require(
        dict(node.attrib) == expected,
        f"{label}: <{node.tag}> attributes {dict(node.attrib)!r} != {expected!r}",
    )


def _require_leaf(node, label):
    require(len(node) == 0, f"{label}: unexpected child elements under <{node.tag}>")


# --- POSIX cksum (matches crates/kanade-agent/src/native_install/client_pkg/structure.rs) ---


def _build_cksum_table():
    table = []
    for i in range(256):
        val = i << 24
        for _ in range(8):
            if val & 0x80000000:
                val = ((val << 1) ^ 0x04C11DB7) & 0xFFFFFFFF
            else:
                val = (val << 1) & 0xFFFFFFFF
        table.append(val)
    return tuple(table)


_CKSUM_TABLE = _build_cksum_table()


def posix_cksum(data):
    """POSIX CRC-32 used by BOM regular-file records (not publisher authentication)."""
    crc = 0
    for byte in data:
        crc = ((crc << 8) & 0xFFFFFFFF) ^ _CKSUM_TABLE[((crc >> 24) ^ byte) & 0xFF]
    length = len(data)
    while length:
        crc = ((crc << 8) & 0xFFFFFFFF) ^ _CKSUM_TABLE[((crc >> 24) ^ (length & 0xFF)) & 0xFF]
        length >>= 8
    return (~crc) & 0xFFFFFFFF


# --- identity -----------------------------------------------------------------


def expected_version(root=ROOT):
    """Workspace version, which must match Tauri base and macOS configs; numeric x.y.z only."""
    root = pathlib.Path(root)
    workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    config = json.loads((root / "crates/kanade-client/tauri.conf.json").read_text(encoding="utf-8"))
    macos_cfg = json.loads((root / "crates/kanade-client/tauri.macos.conf.json").read_text(encoding="utf-8"))
    require(config.get("identifier") == BUNDLE_ID, f"tauri identifier drifted: {config.get('identifier')!r}")
    require(config.get("version") == workspace, f"tauri version {config.get('version')!r} != workspace {workspace!r}")
    require(macos_cfg.get("productName") == PRODUCT_NAME, f"tauri macOS productName drifted: {macos_cfg.get('productName')!r}")
    macos_bundle = (macos_cfg.get("bundle") or {}).get("macOS") or {}
    require(
        macos_bundle.get("minimumSystemVersion") == MIN_OS,
        f"tauri macOS minimumSystemVersion drifted: {macos_bundle.get('minimumSystemVersion')!r}",
    )
    require(
        macos_bundle.get("signingIdentity") == "-",
        f"tauri macOS signingIdentity drifted: {macos_bundle.get('signingIdentity')!r}",
    )
    require(
        VERSION_RE.fullmatch(workspace),
        f"version {workspace!r} is not plain numeric x.y.z (prerelease/build metadata unsupported)",
    )
    return workspace


def artifact_key(version):
    require(VERSION_RE.fullmatch(version), f"unsupported version {version!r}")
    return f"client/{version}/{ARTIFACT_BASENAME}"


def expected_app_tree():
    tree = {rel: (True, False) for rel in APP_DIRS}
    tree.update({rel: (False, rel == f"Contents/MacOS/{EXECUTABLE}") for rel in APP_FILES})
    return tree


# --- path safety --------------------------------------------------------------


def check_rel_path(rel):
    """A payload-relative path must be plain, normalized and free of control characters."""
    require(isinstance(rel, str) and rel, "empty path")
    require(not rel.startswith("/"), f"absolute path: {rel!r}")
    require(not any(ord(c) < 32 or ord(c) == 127 for c in rel), f"control character in path: {rel!r}")
    parts = rel.split("/")
    require(all(p not in ("", ".", "..") for p in parts), f"non-normalized path: {rel!r}")
    require(not any(p.startswith("._") or p == ".DS_Store" for p in parts), f"AppleDouble/Finder metadata: {rel!r}")


# macOS archivers store extended attributes as `._name` AppleDouble companions. A
# build host may stamp com.apple.provenance on every file (it cannot be removed),
# so those companions are tolerated only as xattr carriers: each must sit beside
# the real entry it annotates, carry only the observed provenance attribute shape,
# and the restored tree must hold no `._` files and no xattr other than com.apple.provenance.
ALLOWED_XATTRS = {"com.apple.provenance"}


def split_carriers(paths):
    """Return (real, carriers) for payload-relative paths; orphan `._` entries are rejected."""
    paths = list(paths)
    names = set(paths)
    carriers = [p for p in paths if p.rsplit("/", 1)[-1].startswith("._")]
    for c in carriers:
        head, _, tail = c.rpartition("/")
        target = f"{head}/{tail[2:]}" if head else tail[2:]
        require(len(tail) > 2 and not tail[2:].startswith("._") and target in names, f"orphan AppleDouble entry: {c!r}")
    carrier_set = set(carriers)
    return [p for p in paths if p not in carrier_set], carriers


def check_appledouble_provenance(data, name):
    require(
        len(data) == 163
        and data[:50] == APPLEDOUBLE_PREFIX
        and data[50:84] == b"\x00" * 34
        and data[84:88] == b"ATTR"
        and data[88:120] == APPLEDOUBLE_ATTR_META
        and data[120:131] == APPLEDOUBLE_ATTR_ENTRY
        and data[131:152] == APPLEDOUBLE_ATTR_NAME,
        f"AppleDouble attribute contract violation: {name!r}",
    )


def check_restored_xattrs(tree):
    out = run("xattr", "-r", tree).stdout.splitlines()
    for line in out:
        require(line.rsplit(": ", 1)[-1] in ALLOWED_XATTRS, f"unexpected extended attribute: {line!r}")


def expected_mode(rel, is_dir, is_macho):
    if is_dir:
        return 0o755
    return 0o755 if is_macho and rel.startswith("Contents/MacOS/") else 0o644


# --- Mach-O and Info.plist pure structural validation -------------------------


def format_macho_version(encoded):
    major = (encoded >> 16) & 0xFFFF
    minor = (encoded >> 8) & 0xFF
    patch = encoded & 0xFF
    return f"{major}.{minor}" if patch == 0 else f"{major}.{minor}.{patch}"


def check_arm64_macho_bytes(data, label=EXECUTABLE):
    """Validate thin arm64 MH_EXECUTE with macOS LC_BUILD_VERSION <= 14.0 (matches macho.rs)."""
    require(isinstance(data, (bytes, bytearray)) and len(data) >= 4, f"{label}: not a thin 64-bit little-endian Mach-O image")
    (magic,) = struct.unpack_from("<I", data, 0)
    require(magic == MH_MAGIC_64, f"{label}: not a thin 64-bit little-endian Mach-O image")
    require(len(data) >= MACHO_HEADER_LEN, f"{label}: Mach-O header truncated")
    _, cputype, _, filetype, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    require(cputype == CPU_TYPE_ARM64, f"{label}: executable is not built for arm64")
    require(filetype == MH_EXECUTE, f"{label}: Mach-O file type is not an executable")
    require(
        1 <= ncmds <= MAX_LOAD_COMMANDS and sizeofcmds <= MAX_LOAD_COMMANDS_BYTES,
        f"{label}: Mach-O load commands are malformed",
    )
    end = MACHO_HEADER_LEN + sizeofcmds
    require(end <= len(data), f"{label}: Mach-O load commands are malformed")
    at = MACHO_HEADER_LEN
    minos = None
    for _ in range(ncmds):
        require(at + 8 <= end, f"{label}: Mach-O load commands are malformed")
        cmd, cmdsize = struct.unpack_from("<2I", data, at)
        require(cmdsize >= 8 and cmdsize % 8 == 0 and at + cmdsize <= end, f"{label}: Mach-O load commands are malformed")
        if cmd == LC_BUILD_VERSION:
            require(cmdsize >= 24, f"{label}: Mach-O load commands are malformed")
            platform_id, version = struct.unpack_from("<2I", data, at + 8)
            if platform_id == PLATFORM_MACOS:
                require(minos is None, f"{label}: duplicate macOS LC_BUILD_VERSION")
                minos = version
        at += cmdsize
    require(minos is not None, f"{label}: executable has no macOS build version")
    require(
        minos <= SUPPORTED_MIN_OS_ENCODED,
        f"{label}: executable requires macOS newer than {MIN_OS} ({format_macho_version(minos)})",
    )
    return minos


def check_info_plist_bytes(data, version):
    """Validate UTF-8 XML Info.plist and required keys without rejecting future lifecycle keys."""
    require(isinstance(data, (bytes, bytearray)) and not data.startswith(b"bplist"), "Info.plist must be XML, not binary plist")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as err:
        raise PkgError(f"Info.plist encoding: {err}") from err
    cleaned = text.replace(APPLE_PLIST_DOCTYPE, "")
    root = parse_xml_bytes(cleaned.encode("utf-8"), "Info.plist")
    require(root.tag == "plist", "Info.plist root must be <plist>")
    children = list(root)
    require(len(children) == 1 and children[0].tag == "dict", "Info.plist must contain a single <dict>")
    nodes = list(children[0])
    require(len(nodes) % 2 == 0, "Info.plist dict must contain key/value pairs")
    values = {}
    for i in range(0, len(nodes), 2):
        key_node, val_node = nodes[i], nodes[i + 1]
        require(key_node.tag == "key", "Info.plist expected <key>")
        key = key_node.text or ""
        require(key not in values, f"duplicate Info.plist key: {key!r}")
        values[key] = val_node
    required = {
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleName": PRODUCT_NAME,
        "CFBundlePackageType": "APPL",
        "CFBundleExecutable": EXECUTABLE,
        "CFBundleVersion": version,
        "CFBundleShortVersionString": version,
        "LSMinimumSystemVersion": MIN_OS,
    }
    for key, want in required.items():
        node = values.get(key)
        require(
            node is not None and node.tag == "string" and node.text == want,
            f"Info.plist {key}: expected <string>{want}</string>",
        )
    require("CFBundleURLTypes" not in values, "URL scheme registration belongs to a later stage")
    return required


# --- app bundle validation ----------------------------------------------------


def _is_macho_bytes(data):
    return len(data) >= 4 and bytes(data[:4]) in MACHO_MAGIC


def _is_macho(path):
    with open(path, "rb") as f:
        return _is_macho_bytes(f.read(4))


def walk_app(app):
    """Return {rel: (is_dir, is_macho)} after rejecting links, specials and unexpected paths."""
    require(app.name == APP_NAME and app.is_dir() and not app.is_symlink(), f"not a real {APP_NAME} directory: {app}")
    seen = {}
    for path in sorted(app.rglob("*")):
        rel = path.relative_to(app).as_posix()
        check_rel_path(rel)
        st = path.lstat()
        if stat.S_ISDIR(st.st_mode):
            seen[rel] = (True, False)
        elif stat.S_ISREG(st.st_mode):
            require(st.st_nlink == 1, f"hard link: {rel}")
            with open(path, "rb") as f:
                require(f.read(2) != b"#!", f"script payload not allowed: {rel}")
            seen[rel] = (False, _is_macho(path))
        else:
            raise PkgError(f"symlink or special file: {rel}")
    require(set(seen) == APP_FILES | APP_DIRS, f"unexpected bundle contents: {sorted(set(seen) ^ (APP_FILES | APP_DIRS))}")
    require(len(seen) <= MAX_FILES, "too many entries")
    return seen


def check_app_modes(app):
    """Verify normalized POSIX permissions on a staged or restored .app bundle."""
    app = pathlib.Path(app)
    tree = walk_app(app)
    root_mode = stat.S_IMODE(app.lstat().st_mode)
    require(root_mode == 0o755, f"{APP_NAME}: mode {mode_str(root_mode)}, expected 0o755")
    for rel, (is_dir, macho) in tree.items():
        actual = stat.S_IMODE((app / rel).lstat().st_mode)
        want = expected_mode(rel, is_dir, macho)
        require(actual == want, f"{rel}: mode {mode_str(actual)}, expected {mode_str(want)}")


def macho_facts(binary):
    binary = pathlib.Path(binary)
    minos_encoded = check_arm64_macho_bytes(binary.read_bytes(), binary.name)
    archs = run("lipo", "-archs", binary).stdout.split()
    require(archs == ["arm64"], f"{binary.name}: architectures {archs}, expected ['arm64']")
    load = run("otool", "-l", binary).stdout
    minos = re.findall(r"^\s+minos (\S+)$", load, re.M)
    require(minos, f"{binary.name}: no macOS LC_BUILD_VERSION minos in otool -l")
    for value in minos:
        require(
            tuple(int(x) for x in value.split(".")) <= tuple(int(x) for x in MIN_OS.split(".")),
            f"{binary.name}: deployment target {value} is newer than macOS {MIN_OS}",
        )
    require(re.search(r"^\s+platform (1|MACOS)$", load, re.M), f"{binary.name}: not a macOS LC_BUILD_VERSION binary")
    libs = [line.split()[0] for line in run("otool", "-L", binary).stdout.splitlines()[1:] if line.strip()]
    for lib in libs:
        require(lib.startswith(("/usr/lib/", "/System/Library/")), f"{binary.name}: external dependency {lib}")
    return [format_macho_version(minos_encoded)], libs


def validate_app(app, version=None, *, root=ROOT):
    """Check identity, versions, every Mach-O, resources and the ad-hoc signature of an .app."""
    app = pathlib.Path(app)
    version = version or expected_version(root)
    tree = walk_app(app)
    plist_bytes = (app / "Contents/Info.plist").read_bytes()
    check_info_plist_bytes(plist_bytes, version)
    info = plistlib.loads(plist_bytes)
    machos = [rel for rel, (is_dir, macho) in tree.items() if macho]
    require(machos == [f"Contents/MacOS/{EXECUTABLE}"], f"Mach-O files: {machos}")
    for rel in machos:
        macho_facts(app / rel)
    for rel in APP_FILES - {"Contents/_CodeSignature/CodeResources"}:
        require((app / rel).stat().st_size > 0, f"empty resource: {rel}")
    run("codesign", "--verify", "--deep", "--strict", app)
    detail_lines = run("codesign", "-d", "--verbose=4", app).stderr.splitlines()
    require("Signature=adhoc" in detail_lines, "app is not ad-hoc signed")
    require(f"Identifier={BUNDLE_ID}" in detail_lines, "signature identifier differs from bundle id")
    return info


def validate_production_app(app):
    """Production-only checks (SPA embedded, WebKit): the existing validator."""
    done = subprocess.run(
        [sys.executable, "-I", str(ROOT / "scripts/ci/validate-client-macos.py"), str(app)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    require(done.returncode == 0, f"validate-client-macos.py failed: {(done.stderr or done.stdout).strip()[-400:]}")


# --- staging and build --------------------------------------------------------


def tree_digest(app):
    return {rel: (is_dir, None if is_dir else sha256(app / rel)) for rel, (is_dir, _) in walk_app(app).items()}


def canonical_payload_digest(entries):
    """Deterministic payload SHA-256 matching Rust client_pkg::transaction::tree_digest."""
    body = {
        name: [mode, sha256_bytes(data)]
        for name, (mode, data) in sorted(entries.items())
    }
    encoded = json.dumps(body, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return sha256_bytes(encoded)


def semantic_metadata(dist_bytes, pkg_info_bytes, info_plist_bytes, entries, version):
    """Canonical reproducibility summary of payload, ownership, permissions and installer metadata."""
    dist_root = parse_xml_bytes(dist_bytes, "Distribution")
    info_root = parse_xml_bytes(pkg_info_bytes, "PackageInfo")
    plist_required = check_info_plist_bytes(info_plist_bytes, version)
    exe_key = f"{APP_NAME}/Contents/MacOS/{EXECUTABLE}"
    exe_data = entries[exe_key][1]
    exe_minos = format_macho_version(check_arm64_macho_bytes(exe_data, EXECUTABLE))
    options = _one_child(dist_root, "options", "Distribution")
    os_ver = _one_child(_one_child(dist_root, "allowed-os-versions", "Distribution"), "os-version", "Distribution")
    domains = _one_child(dist_root, "domains", "Distribution")
    product = _one_child(dist_root, "product", "Distribution")
    info_bundle = _one_child(info_root, "bundle", "PackageInfo")
    return {
        "payload": {
            name: {
                "mode": oct(mode),
                "owner": "root:wheel",
                "size": len(data),
                "sha256": sha256_bytes(data),
            }
            for name, (mode, data) in sorted(entries.items())
        },
        "distribution": {
            "product_id": product.get("id"),
            "version": product.get("version"),
            "component_id": COMPONENT_ID,
            "component_file": COMPONENT_FILE,
            "host_architectures": options.get("hostArchitectures"),
            "require_scripts": options.get("require-scripts"),
            "customize": options.get("customize"),
            "min_os": os_ver.get("min"),
            "domains": dict(sorted(domains.attrib.items())),
        },
        "package_info": {
            "identifier": info_root.get("identifier"),
            "version": info_root.get("version"),
            "install_location": info_root.get("install-location"),
            "relocatable": info_root.get("relocatable"),
            "auth": info_root.get("auth"),
            "format_version": info_root.get("format-version"),
            "overwrite_permissions": info_root.get("overwrite-permissions"),
            "postinstall_action": info_root.get("postinstall-action") or "none",
            "bundle": dict(sorted(info_bundle.attrib.items())),
            "upgrade_bundle": [BUNDLE_ID],
            "strict_identifier": [BUNDLE_ID],
            "bundle_version_checked": False,
            "relocate": [],
        },
        "info_plist": dict(sorted(plist_required.items())),
        "executable": {
            "path": exe_key,
            "sha256": sha256_bytes(exe_data),
            "min_os": exe_minos,
        },
    }


def semantic_metadata_digest(meta):
    encoded = json.dumps(meta, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return sha256_bytes(encoded)


def stage(app, dest):
    """Copy the app into dest/Kanade Client.app with normalized modes and no xattrs."""
    tree = walk_app(app)
    out = dest / APP_NAME
    out.mkdir(mode=0o755)
    for rel, (is_dir, macho) in sorted(tree.items()):
        target = out / rel
        if is_dir:
            target.mkdir(mode=0o755, exist_ok=True)
        else:
            shutil.copyfile(app / rel, target)
        os.chmod(target, expected_mode(rel, is_dir, macho))
    os.chmod(out, 0o755)
    run("xattr", "-cr", out)
    return out


def component_plist(analyzed=None):
    # Relocation off so the bundle cannot be installed elsewhere. Version checking
    # is off so an operator re-run of an older package can recover. None of this
    # protects an existing unmanaged bundle: the typed handler must check first.
    values = analyzed if analyzed is not None else [dict(RootRelativeBundlePath=APP_NAME)]
    require(
        isinstance(values, list) and len(values) == 1 and isinstance(values[0], dict)
        and values[0].get("RootRelativeBundlePath") == APP_NAME,
        "unexpected analyzed component set",
    )
    values[0].update(
        BundleHasStrictIdentifier=True,
        BundleIsRelocatable=False,
        BundleIsVersionChecked=False,
        BundleOverwriteAction="upgrade",
    )
    return plistlib.dumps(values)


def distribution_xml(version, installed_kb):
    return f"""<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>{PRODUCT_NAME}</title>
    <options customize="never" require-scripts="false" hostArchitectures="arm64"/>
    <allowed-os-versions>
        <os-version min="{MIN_OS}"/>
    </allowed-os-versions>
    <domains enable_anywhere="false" enable_currentUserHome="false" enable_localSystem="true"/>
    <product id="{PRODUCT_ID}" version="{version}"/>
    <choices-outline>
        <line choice="default"/>
    </choices-outline>
    <choice id="default" title="{PRODUCT_NAME}">
        <pkg-ref id="{COMPONENT_ID}"/>
    </choice>
    <pkg-ref id="{COMPONENT_ID}" version="{version}" installKBytes="{installed_kb}">{COMPONENT_FILE}</pkg-ref>
</installer-gui-script>
"""


def _probe_cmd_stdout(*cmd):
    try:
        done = subprocess.run(
            [str(c) for c in cmd],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError:
        return None
    if done.returncode != 0:
        return None
    out = done.stdout.strip()
    return out or None


def git_commit(root=ROOT):
    return _probe_cmd_stdout("git", "-C", str(root), "rev-parse", "HEAD")


def git_dirty(root=ROOT):
    try:
        done = subprocess.run(
            ["git", "-C", str(root), "status", "--porcelain"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError:
        return None
    if done.returncode != 0:
        return None
    return bool(done.stdout.strip())


def collect_tool_versions(generator_version=None):
    return {
        "python": platform.python_version(),
        "macos": _probe_cmd_stdout("sw_vers", "-productVersion"),
        "macos_build": _probe_cmd_stdout("sw_vers", "-buildVersion"),
        "pkg_generator": generator_version,
        "rustc": _probe_cmd_stdout("rustc", "--version"),
        "cargo": _probe_cmd_stdout("cargo", "--version"),
        "bun": _probe_cmd_stdout("bun", "--version"),
    }


def _atomic_write_bytes(dest, data):
    dest = pathlib.Path(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dest.name}.tmp.", dir=dest.parent)
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, dest)
    except BaseException:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
        raise


def _atomic_copy_file(src, dest):
    dest = pathlib.Path(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dest.name}.tmp.", dir=dest.parent)
    tmp_path = pathlib.Path(tmp_name)
    try:
        with open(src, "rb") as reader, os.fdopen(fd, "wb") as writer:
            shutil.copyfileobj(reader, writer, 1 << 20)
            writer.flush()
            os.fsync(writer.fileno())
        os.replace(tmp_path, dest)
    except BaseException:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
        raise


def build(app, out_dir, *, production=True, app_source="external"):
    """Validate, stage, pkgbuild + productbuild in a temp dir, validate, then atomically commit."""
    require(app_source in VALID_APP_SOURCES, f"invalid app_source {app_source!r}")
    app = pathlib.Path(app)
    out_dir = pathlib.Path(out_dir)
    version = expected_version()
    validate_app(app, version)
    if production:
        validate_production_app(app)
    key = artifact_key(version)
    pkg = out_dir / key
    with tempfile.TemporaryDirectory(prefix="kanade-pkg-") as tmp:
        tmp = pathlib.Path(tmp)
        payload = tmp / "payload"
        payload.mkdir(mode=0o755)
        staged = stage(app, payload)
        require(tree_digest(staged) == tree_digest(app), "staged bundle differs from input app")
        check_app_modes(staged)
        validate_app(staged, version)
        components = tmp / "component.plist"
        run("pkgbuild", "--analyze", "--root", payload, components)
        components.write_bytes(component_plist(plistlib.loads(components.read_bytes())))
        parts = tmp / "parts"
        parts.mkdir()
        run(
            "pkgbuild",
            "--root", payload,
            "--component-plist", components,
            "--identifier", COMPONENT_ID,
            "--version", version,
            "--install-location", INSTALL_LOCATION,
            "--ownership", "recommended",
            parts / COMPONENT_FILE,
        )
        kb = sum(p.stat().st_size for p in staged.rglob("*") if p.is_file()) // 1024 + 1
        dist_text = distribution_xml(version, kb)
        check_distribution_template(dist_text.encode("utf-8"), version)
        (tmp / "Distribution").write_text(dist_text, encoding="utf-8")
        staged_pkg = tmp / "staged-out" / key
        staged_pkg.parent.mkdir(parents=True, exist_ok=True)
        run(
            "productbuild",
            "--distribution", tmp / "Distribution",
            "--package-path", parts,
            "--identifier", PRODUCT_ID,
            "--version", version,
            staged_pkg,
        )
        _, details = _validate_pkg_details(staged_pkg, app)
        source_commit = git_commit()
        source_dirty = git_dirty()
        record = dict(
            artifact_key=key,
            identity=dict(IDENTITY, version=version),
            sha256=sha256(staged_pkg),
            size=staged_pkg.stat().st_size,
            payload_sha256=details["payload_sha256"],
            executable_sha256=details["executable_sha256"],
            semantic_metadata_sha256=details["semantic_metadata_sha256"],
            minimum_os=MIN_OS,
            executable_min_os=details["executable_min_os"],
            source_commit=source_commit,
            source_dirty=source_dirty,
            app_source=app_source,
            app_provenance_guaranteed=(app_source == "built" and source_dirty is False),
            tool_versions=collect_tool_versions(details.get("generator_version")),
            reproducibility=dict(
                scope="same_app_payload_and_semantic_metadata",
                pkg_bytes_reproducible=False,
                app_rebuild_reproducible=False,
                payload_sha256=details["payload_sha256"],
                semantic_metadata_sha256=details["semantic_metadata_sha256"],
            ),
            bundle_id=BUNDLE_ID,
            component_id=COMPONENT_ID,
            product_id=PRODUCT_ID,
            install_location=f"{INSTALL_LOCATION}/{APP_NAME}",
            app_signature="adhoc",
            installer_signature="none",
            notarized=False,
            gatekeeper_trusted=False,
            signed_manifest=False,
            note=(
                "Build record only; not a signed package manifest. "
                "Reproducible payload and semantic metadata from the same .app input; "
                ".pkg bytes and same-commit .app rebuilds are not guaranteed byte-identical. "
                "Reused apps (SKIP_APP_BUILD=1) do not guarantee provenance from source_commit."
            ),
            built_at=datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        )
        record_bytes = (json.dumps(record, indent=2) + "\n").encode("utf-8")
        # Commit staged artifacts only after full validation succeeds.
        _atomic_copy_file(staged_pkg, pkg)
        _atomic_write_bytes(out_dir / "build-record.json", record_bytes)
    return pkg, record


# --- package validation -------------------------------------------------------


def bounded_zlib(data, size):
    require(0 <= size <= MAX_PAYLOAD_BYTES, "zlib expansion limit")
    try:
        decoder = zlib.decompressobj()
        result = decoder.decompress(data, size + 1)
    except zlib.error as err:
        raise PkgError(f"invalid zlib stream: {err}") from err
    require(
        len(result) == size and decoder.eof and not decoder.unused_data and not decoder.unconsumed_tail,
        "invalid or oversized zlib stream",
    )
    return result


def bounded_gzip(data):
    try:
        decoder = zlib.decompressobj(16 + zlib.MAX_WBITS)
        result = decoder.decompress(data, MAX_PAYLOAD_BYTES + 1)
    except zlib.error as err:
        raise PkgError(f"invalid gzip stream: {err}") from err
    require(
        len(result) <= MAX_PAYLOAD_BYTES
        and decoder.eof
        and not decoder.unused_data
        and not decoder.unconsumed_tail,
        "invalid or oversized gzip stream",
    )
    return result


def inspect_xar_bytes(pkg_bytes):
    """Parse bounded XAR TOC and members in memory (matches structure.rs::xar)."""
    limit = MAX_PAYLOAD_BYTES
    pkg_size = len(pkg_bytes)
    require(28 <= pkg_size <= limit, "package size out of bounds")
    magic, size, version, compressed, expanded, checksum = struct.unpack_from(">4sHHQQI", pkg_bytes, 0)
    require(magic == b"xar!" and size == 28 and version == 1 and checksum in (0, 1, 2), "invalid xar header")
    require(0 < compressed <= 1024 * 1024 and 0 < expanded <= 4 * 1024 * 1024, "xar TOC size limit")
    heap = 28 + compressed
    require(heap <= pkg_size, "truncated xar TOC")
    xml_bytes = bounded_zlib(pkg_bytes[28:heap], expanded)
    toc_root = parse_xml_bytes(xml_bytes, "xar TOC")
    require(toc_root.tag == "xar" and len(toc_root.findall("toc")) == 1, "invalid xar TOC")
    require(toc_root.find(".//signature") is None and toc_root.find(".//link") is None, "unsigned regular XAR required")
    allowed = {
        "Distribution",
        COMPONENT_FILE,
        f"{COMPONENT_FILE}/Bom",
        f"{COMPONENT_FILE}/PackageInfo",
        f"{COMPONENT_FILE}/Payload",
    }
    entries = {}
    total = 0
    streams = []
    ranges = []

    def data_record(data_node, name):
        nonlocal total
        require(
            all(len(data_node.findall(tag)) == 1 for tag in ("length", "size", "offset", "encoding")),
            "missing/ambiguous xar data fields",
        )
        length = parse_uint(data_node.findtext("length"), "xar length")
        expanded_size = parse_uint(data_node.findtext("size"), "xar size")
        offset = parse_uint(data_node.findtext("offset"), "xar offset")
        start = heap + offset
        end = start + length
        require(
            length <= limit and expanded_size <= limit and end <= pkg_size,
            "xar data range/size limit",
        )
        require(
            all(end <= existing_start or start >= existing_end for existing_start, existing_end in ranges),
            "overlapping xar streams",
        )
        ranges.append((start, end))
        total += expanded_size
        require(total <= limit, "xar expansion limit")
        streams.append((name, start, end, expanded_size, data_node.find("encoding")))

    def visit(node, parent=""):
        for item in node.findall("file"):
            name_nodes = item.findall("name")
            leaf = name_nodes[0].text if name_nodes else None
            # productbuild can emit identical name elements twice.
            require(
                bool(name_nodes) and isinstance(leaf, str) and bool(leaf)
                and all(n.text == leaf for n in name_nodes)
                and len(item.findall("type")) == 1,
                "ambiguous xar name/type",
            )
            require("/" not in leaf, "xar name must be one component")
            name = parent + leaf
            check_rel_path(name)
            require(name in allowed and name not in entries, "unexpected/duplicate xar member")
            directory = name == COMPONENT_FILE
            type_node = item.find("type")
            require(
                type_node.text == ("directory" if directory else "file") and len(type_node.attrib) == 0,
                "xar link/special file",
            )
            entries[name] = directory
            if directory:
                require(item.find("data") is None, "xar directory has data")
            else:
                require(not item.findall("file"), "xar file has children")
                require(len(item.findall("data")) == 1, "missing/ambiguous xar data")
                data_record(item.find("data"), name)
            attrs = item.findall("ea")
            require(len(attrs) <= 1, "too many xar attributes")
            for attr in attrs:
                require(
                    len(attr.findall("name")) == 1 and attr.findtext("name") in ALLOWED_XATTRS,
                    "unexpected xar extended attribute",
                )
                ea_size = parse_uint(attr.findtext("size"), "xar ea size")
                require(ea_size <= 4096, "xar attribute size limit")
                data_record(attr, None)
            visit(item, name + "/")

    visit(toc_root.find("toc"))
    require(set(entries) == allowed, "incomplete xar package")
    decoded = {}
    for name, start, end, exp_size, encoding in streams:
        raw = pkg_bytes[start:end]
        style = encoding.get("style")
        if style == "application/x-gzip":
            value = bounded_zlib(raw, exp_size)
        else:
            require(style == "application/octet-stream" and len(raw) == exp_size, "unsupported xar encoding/size")
            value = raw
        if name is not None:
            decoded[name] = value
    return decoded


def inspect_xar(pkg, dest):
    """Parse bounded XAR TOC and members before writing; no native extraction."""
    pkg = pathlib.Path(pkg)
    require(pkg.stat().st_size <= MAX_PAYLOAD_BYTES, "package too large")
    decoded = inspect_xar_bytes(pkg.read_bytes())
    dest = pathlib.Path(dest)
    dest.mkdir()
    (dest / COMPONENT_FILE).mkdir()
    for name, data in decoded.items():
        (dest / name).write_bytes(data)
    return decoded


def payload_entries(stream, expected, *, version=None):
    """Parse odc cpio with bounded reads; validate all paths, carriers, Mach-O and metadata first."""
    entries = {}
    total = 0
    link_counts = {}
    while True:
        header = stream.read(76)
        require(len(header) == 76 and header[:6] == b"070707", "expected odc cpio")
        fields, offset = [], 6
        for width in (6, 6, 6, 6, 6, 6, 6, 11, 6, 11):
            field = header[offset:offset + width]
            require(all(c in b"01234567" for c in field), "invalid cpio octal field")
            fields.append(int(field, 8))
            offset += width
        dev, ino, mode, uid, gid, links, rdev, mtime, namesize, size = fields
        require(0 < namesize <= 4096 and size <= MAX_PAYLOAD_BYTES, "cpio entry size limit")
        raw = stream.read(namesize)
        require(len(raw) == namesize and raw[-1:] == b"\0" and b"\0" not in raw[:-1], "invalid cpio name")
        try:
            name = raw[:-1].decode("utf-8")
        except UnicodeDecodeError as err:
            raise PkgError(f"invalid cpio UTF-8 name: {err}") from err
        if name == "TRAILER!!!":
            require(size == 0, "invalid cpio trailer")
            tail = stream.read(1024 * 1024)
            require(not tail.strip(b"\0") and not stream.read(1), "unexpected cpio tail")
            break
        require(name == "." or name.startswith("./"), "cpio path not relative")
        name = "" if name == "." else name[2:]
        head, _, leaf = name.rpartition("/")
        carrier = leaf.startswith("._")
        clean = f"{head}/{leaf[2:]}" if head else leaf[2:]
        if name:
            check_rel_path(clean if carrier else name)
        require(name not in entries, "duplicate cpio path")
        directory = stat.S_ISDIR(mode)
        require(directory or stat.S_ISREG(mode), "cpio link/special file")
        require(directory or carrier or links == 1, "cpio hardlink")
        require(uid == gid == 0, "cpio owner must be root:wheel")
        executable = name == f"{APP_NAME}/Contents/MacOS/{EXECUTABLE}"
        require(stat.S_IMODE(mode) == (0o755 if directory or executable else 0o644), "unexpected cpio mode")
        require(not directory or size == 0, "cpio directory has data")
        require(not carrier or (not directory and size <= 4096), "AppleDouble carrier must be a small regular file")
        total += size
        require(total <= MAX_PAYLOAD_BYTES and len(entries) < MAX_FILES + 2, "cpio expansion limit")
        data = stream.read(size)
        require(len(data) == size, "truncated cpio data")
        entries[name] = (mode, data)
        link_counts[name] = links
    real, carriers = split_carriers(entries)
    for name in carriers:
        head, _, leaf = name.rpartition("/")
        target = f"{head}/{leaf[2:]}" if head else leaf[2:]
        # Apple's packer copies a directory's nlink onto its AppleDouble carrier.
        require(link_counts[name] == link_counts[target], "AppleDouble link count differs from target")
        check_appledouble_provenance(entries[name][1], name)
    rows = [("." if not name else "./" + name, mode, "root", "wheel")
            for name, (mode, _) in entries.items() if name not in set(carriers)]
    check_bom(rows, expected)
    for name in entries:
        if name:
            parent = name.rpartition("/")[0]
            require(parent in entries and stat.S_ISDIR(entries[parent][0]), "missing cpio directory parent")
    result = {name: entries[name] for name in real}
    exe_key = f"{APP_NAME}/Contents/MacOS/{EXECUTABLE}"
    plist_key = f"{APP_NAME}/Contents/Info.plist"
    for name, (mode, data) in result.items():
        if stat.S_ISREG(mode):
            require(bool(data) and not data.startswith(b"#!"), f"empty or script payload: {name!r}")
            if name == exe_key:
                check_arm64_macho_bytes(data, EXECUTABLE)
            else:
                require(not _is_macho_bytes(data), f"unexpected Mach-O in payload: {name!r}")
    if version is not None:
        check_info_plist_bytes(result[plist_key][1], version)
    return result


def restore_payload(entries, dest):
    """Restore only validated regular files/directories, excluding xattr carriers."""
    dest = pathlib.Path(dest)
    dest.mkdir()
    for name in sorted(entries, key=lambda p: (p.count("/"), p)):
        mode, data = entries[name]
        path = dest / name
        if stat.S_ISDIR(mode):
            path.mkdir(exist_ok=True)
        else:
            with path.open("xb") as target:
                target.write(data)
        path.chmod(stat.S_IMODE(mode))


def parse_bom(text):
    """Parse `lsbom -p fmUG` lines (path, mode, user, group); malformed rows are rejected."""
    entries = []
    for line in text.splitlines():
        fields = line.split("\t")
        require(len(fields) == 4, f"malformed BOM row: {line!r}")
        require(fields[1] and all(c in "01234567" for c in fields[1]), f"invalid BOM mode: {fields[1]!r}")
        entries.append((fields[0], int(fields[1], 8), fields[2], fields[3]))
    return entries


def check_bom(entries, expected):
    """expected: {rel: (is_dir, is_macho)} of the app. Everything else is rejected."""
    seen = {}
    for path, mode, user, group in entries:
        require((user, group) == ("root", "wheel"), f"{path}: owner {user}:{group}, expected root:wheel")
        if path == ".":
            rel = ""
        else:
            require(path.startswith("./"), f"BOM path not relative: {path!r}")
            rel = path[2:]
            head, _, leaf = rel.rpartition("/")
            carrier = leaf.startswith("._")
            clean = f"{head}/{leaf[2:]}" if head else leaf[2:]
            check_rel_path(clean if carrier else rel)
        require(rel not in seen, f"duplicate BOM path: {path!r}")
        seen[rel] = mode
    _, carriers = split_carriers(seen.keys())
    for carrier in carriers:
        head, _, leaf = carrier.rpartition("/")
        target = f"{head}/{leaf[2:]}" if head else leaf[2:]
        require(
            seen.get(target) == seen.get(carrier),
            f"BOM AppleDouble mode mismatch: {carrier!r}",
        )
        del seen[carrier]
    root_app = APP_NAME
    want = {"": 0o40755, root_app: 0o40755}
    for rel, (is_dir, macho) in expected.items():
        full = f"{root_app}/{rel}"
        want[full] = (0o40000 if is_dir else 0o100000) | expected_mode(rel, is_dir, macho)
    require(set(seen) == set(want), f"BOM paths differ from app: {sorted(set(seen) ^ set(want))}")
    for rel, mode in want.items():
        require(seen[rel] == mode, f"{rel or '.'}: mode {mode_str(seen[rel])}, expected {mode_str(mode)}")


def parse_bom_payload(text):
    """Parse `lsbom -p fmsUGc` lines (path, mode, size, user, group, cksum)."""
    rows = []
    for line in text.splitlines():
        fields = line.split("\t")
        require(len(fields) == 6, f"malformed BOM content row: {line!r}")
        require(fields[1] and all(c in "01234567" for c in fields[1]), f"invalid BOM mode: {fields[1]!r}")
        rows.append((fields[0], int(fields[1], 8), fields[2], fields[3], fields[4], fields[5]))
    return rows


def check_bom_payload(text, payload, expected=None):
    """Compare 6-column `lsbom -p fmsUGc` paths, modes, owners, sizes and POSIX cksums against payload."""
    rows = parse_bom_payload(text)
    metadata_rows = []
    for path, mode, size_str, user, group, crc_str in rows:
        metadata_rows.append((path, mode, user, group))
        if path == ".":
            rel = ""
        else:
            require(path.startswith("./"), f"BOM path not relative: {path!r}")
            rel = path[2:]
        if rel.rsplit("/", 1)[-1].startswith("._"):
            require(size_str == "0" and crc_str == "0", f"BOM carrier size/checksum mismatch: {path!r}")
        else:
            require(rel in payload, f"BOM unexpected path: {path!r}")
            entry_mode, entry_data = payload[rel]
            if stat.S_ISDIR(entry_mode):
                require(size_str == "" and crc_str == "", f"BOM directory data mismatch: {path!r}")
            else:
                require(
                    parse_uint(size_str, "BOM size") == len(entry_data)
                    and parse_uint(crc_str, "BOM cksum") == posix_cksum(entry_data),
                    f"BOM payload size/checksum mismatch: {path!r}",
                )
    check_bom(metadata_rows, expected if expected is not None else expected_app_tree())


def mode_str(mode):
    return oct(mode)


def _check_distribution_common(root, version, label):
    require(root.tag == "installer-gui-script", f"{label}: root tag")
    _exact_attrs(root, {"minSpecVersion": "2"}, label)
    title = _one_child(root, "title", label)
    _exact_attrs(title, {}, label)
    _require_leaf(title, label)
    require(title.text == PRODUCT_NAME, f"{label}: title")

    options = _one_child(root, "options", label)
    _exact_attrs(
        options,
        {"customize": "never", "require-scripts": "false", "hostArchitectures": "arm64"},
        label,
    )
    _require_leaf(options, label)

    allowed_os = _one_child(root, "allowed-os-versions", label)
    _exact_attrs(allowed_os, {}, label)
    require(len(allowed_os) == 1, f"{label}: allowed-os-versions child count")
    os_ver = _one_child(allowed_os, "os-version", label)
    _exact_attrs(os_ver, {"min": MIN_OS}, label)
    _require_leaf(os_ver, label)

    domains = _one_child(root, "domains", label)
    _exact_attrs(
        domains,
        {
            "enable_anywhere": "false",
            "enable_currentUserHome": "false",
            "enable_localSystem": "true",
        },
        label,
    )
    _require_leaf(domains, label)

    product = _one_child(root, "product", label)
    _exact_attrs(product, {"id": PRODUCT_ID, "version": version}, label)
    _require_leaf(product, label)

    outline = _one_child(root, "choices-outline", label)
    _exact_attrs(outline, {}, label)
    require(len(outline) == 1, f"{label}: choices-outline child count")
    line = _one_child(outline, "line", label)
    _exact_attrs(line, {"choice": "default"}, label)
    _require_leaf(line, label)

    choice = _one_child(root, "choice", label)
    _exact_attrs(choice, {"id": "default", "title": PRODUCT_NAME}, label)
    require(len(choice) == 1, f"{label}: choice child count")
    choice_ref = _one_child(choice, "pkg-ref", label)
    _exact_attrs(choice_ref, {"id": COMPONENT_ID}, label)
    _require_leaf(choice_ref, label)
    require(not (choice_ref.text or "").strip(), f"{label}: choice pkg-ref text")


def check_distribution_template(source, version):
    """Validate the input Distribution template passed to productbuild."""
    root = parse_xml_bytes(_read_bytes_or_path(source), "Distribution template")
    _check_distribution_common(root, version, "Distribution template")
    require(len(root) == 8, f"Distribution template: expected 8 children, found {len(root)}")
    refs = [child for child in root if child.tag == "pkg-ref"]
    require(len(refs) == 1, "Distribution template: expected 1 root pkg-ref")
    ref = refs[0]
    kb = parse_uint(ref.get("installKBytes"), "Distribution template installKBytes")
    require(kb <= MAX_PAYLOAD_BYTES // 1024, "Distribution template installKBytes out of bounds")
    _exact_attrs(
        ref,
        {"id": COMPONENT_ID, "version": version, "installKBytes": str(kb)},
        "Distribution template",
    )
    _require_leaf(ref, "Distribution template")
    require(ref.text == COMPONENT_FILE, "Distribution template component reference")
    return COMPONENT_FILE


def check_distribution(source, version):
    """Strict allowlist validator for productbuild-generated Distribution XML (matches structure.rs)."""
    root = parse_xml_bytes(_read_bytes_or_path(source), "Distribution")
    _check_distribution_common(root, version, "Distribution")
    require(len(root) == 9, f"Distribution: expected 9 children, found {len(root)}")
    refs = [child for child in root if child.tag == "pkg-ref"]
    require(len(refs) == 2, f"Distribution: expected 2 root pkg-ref elements, found {len(refs)}")
    meta_refs = [ref for ref in refs if len(ref) > 0]
    locator_refs = [ref for ref in refs if len(ref) == 0]
    require(len(meta_refs) == 1 and len(locator_refs) == 1, "Distribution: ambiguous pkg-ref structure")

    locator = locator_refs[0]
    kb = parse_uint(locator.get("installKBytes"), "Distribution installKBytes")
    require(kb <= MAX_PAYLOAD_BYTES // 1024, "Distribution installKBytes out of bounds")
    _exact_attrs(
        locator,
        {
            "id": COMPONENT_ID,
            "version": version,
            "installKBytes": str(kb),
            "updateKBytes": "0",
        },
        "Distribution",
    )
    require(locator.text == f"#{COMPONENT_FILE}", "Distribution local component reference")

    meta_ref = meta_refs[0]
    _exact_attrs(meta_ref, {"id": COMPONENT_ID}, "Distribution")
    require(not (meta_ref.text or "").strip(), "Distribution metadata pkg-ref must not name another package")
    require(len(meta_ref) == 1, "Distribution metadata pkg-ref child count")
    bv = _one_child(meta_ref, "bundle-version", "Distribution")
    _exact_attrs(bv, {}, "Distribution")
    require(len(bv) == 1, "Distribution bundle-version child count")
    bundle = _one_child(bv, "bundle", "Distribution")
    _exact_attrs(
        bundle,
        {
            "id": BUNDLE_ID,
            "path": APP_NAME,
            "CFBundleVersion": version,
            "CFBundleShortVersionString": version,
        },
        "Distribution",
    )
    _require_leaf(bundle, "Distribution")
    return COMPONENT_FILE


def check_package_info(source, version, expected=None):
    """Strict allowlist validator for pkgbuild-generated PackageInfo XML (matches structure.rs)."""
    root = parse_xml_bytes(_read_bytes_or_path(source), "PackageInfo")
    require(root.tag == "pkg-info", "PackageInfo root")
    required_root_attrs = {
        "identifier": COMPONENT_ID,
        "version": version,
        "install-location": INSTALL_LOCATION,
        "relocatable": "false",
        "auth": "root",
        "format-version": "2",
        "overwrite-permissions": "true",
    }
    allowed_root_attrs = set(required_root_attrs) | {"generator-version", "postinstall-action"}
    for key, val in required_root_attrs.items():
        require(root.get(key) == val, f"PackageInfo {key}={root.get(key)!r}, expected {val!r}")
    for key in root.attrib:
        require(key in allowed_root_attrs, f"PackageInfo unexpected attribute: {key!r}")
    require(root.get("postinstall-action") in (None, "none"), "PackageInfo postinstall-action must be none")

    expected_children = {
        "payload",
        "bundle",
        "bundle-version",
        "upgrade-bundle",
        "update-bundle",
        "atomic-update-bundle",
        "strict-identifier",
        "relocate",
    }
    require(len(root) == 8, f"PackageInfo child count {len(root)}, expected 8")
    require({child.tag for child in root} == expected_children, "PackageInfo unexpected/missing child elements")

    bundle = _one_child(root, "bundle", "PackageInfo")
    _require_leaf(bundle, "PackageInfo")
    require(len(bundle.attrib) == 4, "PackageInfo bundle attributes")
    require(
        bundle.get("id") == BUNDLE_ID
        and bundle.get("path") in (f"./{APP_NAME}", APP_NAME)
        and bundle.get("CFBundleVersion") == version
        and bundle.get("CFBundleShortVersionString") == version,
        f"PackageInfo bundle record {bundle.attrib}",
    )

    for tag in (
        "bundle-version",
        "upgrade-bundle",
        "update-bundle",
        "atomic-update-bundle",
        "strict-identifier",
        "relocate",
    ):
        node = _one_child(root, tag, "PackageInfo")
        _exact_attrs(node, {}, "PackageInfo")
        children = list(node)
        if tag in ("upgrade-bundle", "strict-identifier"):
            require(len(children) == 1 and children[0].tag == "bundle", f"PackageInfo {tag} bundle selection")
            _exact_attrs(children[0], {"id": BUNDLE_ID}, "PackageInfo")
            _require_leaf(children[0], "PackageInfo")
        else:
            require(len(children) == 0, f"PackageInfo {tag} must be empty")

    payload = _one_child(root, "payload", "PackageInfo")
    _require_leaf(payload, "PackageInfo")
    require(set(payload.attrib) == {"numberOfFiles", "installKBytes"}, "PackageInfo payload attributes")
    num_files = parse_uint(payload.get("numberOfFiles"), "PackageInfo numberOfFiles")
    install_kb = parse_uint(payload.get("installKBytes"), "PackageInfo installKBytes")
    require(num_files <= MAX_FILES and install_kb * 1024 <= MAX_PAYLOAD_BYTES, "PackageInfo payload size/count out of bounds")
    return root.get("generator-version")


def inspect_pkg_structure(pkg, version, *, expected=None):
    """Pure-Python structural validation of a .pkg without running macOS binaries."""
    pkg = pathlib.Path(pkg)
    require(pkg.is_file() and not pkg.is_symlink(), f"package file missing: {pkg}")
    require(pkg.stat().st_size <= MAX_PAYLOAD_BYTES, "package too large")
    expected_tree = expected if expected is not None else expected_app_tree()
    members = inspect_xar_bytes(pkg.read_bytes())
    dist_bytes = members["Distribution"]
    pkg_info_bytes = members[f"{COMPONENT_FILE}/PackageInfo"]
    payload_gz = members[f"{COMPONENT_FILE}/Payload"]
    require(check_distribution(dist_bytes, version) == COMPONENT_FILE, "pkg-ref file name")
    generator_version = check_package_info(pkg_info_bytes, version, expected_tree)
    cpio_bytes = bounded_gzip(payload_gz)
    entries = payload_entries(io.BytesIO(cpio_bytes), expected_tree, version=version)
    plist_bytes = entries[f"{APP_NAME}/Contents/Info.plist"][1]
    meta = semantic_metadata(dist_bytes, pkg_info_bytes, plist_bytes, entries, version)
    return {
        "members": members,
        "entries": entries,
        "generator_version": generator_version,
        "payload_sha256": canonical_payload_digest(entries),
        "executable_sha256": meta["executable"]["sha256"],
        "executable_min_os": meta["executable"]["min_os"],
        "semantic_metadata": meta,
        "semantic_metadata_sha256": semantic_metadata_digest(meta),
    }


def _validate_pkg_details(pkg, app=None, *, root=ROOT):
    pkg = pathlib.Path(pkg)
    app_path = pathlib.Path(app) if app is not None else None
    version = expected_version(root)
    require(pkg.is_file() and not pkg.is_symlink() and pkg.name == ARTIFACT_BASENAME, f"artifact name must be {ARTIFACT_BASENAME}")
    require(pkg.parent.as_posix().endswith(f"client/{version}"), f"artifact directory must end in client/{version}")
    expected = walk_app(app_path) if app_path is not None else expected_app_tree()
    with tempfile.TemporaryDirectory(prefix="kanade-pkgcheck-") as tmp:
        dest = pathlib.Path(tmp) / "x"
        members = inspect_xar(pkg, dest)
        comp = dest / COMPONENT_FILE
        require(not (comp / "Scripts").exists() and not (dest / "Resources").exists(), "installer scripts/resources present")
        require(sorted(p.name for p in dest.iterdir()) == sorted(["Distribution", COMPONENT_FILE]), "expanded layout")
        require(sorted(p.name for p in comp.iterdir()) == ["Bom", "PackageInfo", "Payload"], "component layout")
        require(check_distribution(dest / "Distribution", version) == COMPONENT_FILE, "pkg-ref file name")
        generator_version = check_package_info(comp / "PackageInfo", version, expected)
        cpio_bytes = bounded_gzip(members[f"{COMPONENT_FILE}/Payload"])
        entries = payload_entries(io.BytesIO(cpio_bytes), expected, version=version)
        # All cpio entries are checked before either manual or native restoration.
        manual = pathlib.Path(tmp) / "manual"
        restore_payload(entries, manual)
        check_app_modes(manual / APP_NAME)
        validate_app(manual / APP_NAME, version, root=root)
        manual_digest = tree_digest(manual / APP_NAME)
        if app_path is not None:
            require(manual_digest == tree_digest(app_path), "parsed payload differs from input app")
        bom_text = run("lsbom", "-p", "fmsUGc", comp / "Bom").stdout
        check_bom_payload(bom_text, entries, expected)
        # Independently restore with pkgutil to check xattrs, modes and restored bytes.
        full = pathlib.Path(tmp) / "full"
        run("pkgutil", "--expand-full", pkg, full)
        restored = full / COMPONENT_FILE / "Payload"
        require(sorted(p.name for p in restored.iterdir()) == [APP_NAME], "payload root must contain only the app")
        check_restored_xattrs(restored / APP_NAME)
        check_app_modes(restored / APP_NAME)
        validate_app(restored / APP_NAME, version, root=root)
        restored_digest = tree_digest(restored / APP_NAME)
        require(restored_digest == manual_digest, "restored payload differs from parsed cpio")
        if app_path is not None:
            require(restored_digest == tree_digest(app_path), "restored payload differs from input app")
        plist_bytes = entries[f"{APP_NAME}/Contents/Info.plist"][1]
        meta = semantic_metadata(
            members["Distribution"],
            members[f"{COMPONENT_FILE}/PackageInfo"],
            plist_bytes,
            entries,
            version,
        )
        details = {
            "generator_version": generator_version,
            "payload_sha256": canonical_payload_digest(entries),
            "executable_sha256": meta["executable"]["sha256"],
            "executable_min_os": meta["executable"]["min_os"],
            "semantic_metadata": meta,
            "semantic_metadata_sha256": semantic_metadata_digest(meta),
        }
    return version, details


def validate_pkg(pkg, app=None, *, root=ROOT):
    """Inspect XAR/cpio/BOM before restoring, then compare metadata and restored bundles."""
    version, _ = _validate_pkg_details(pkg, app, root=root)
    return version


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build")
    b.add_argument("--app", required=True)
    b.add_argument("--out", required=True)
    b.add_argument("--app-source", choices=sorted(VALID_APP_SOURCES), default="external")
    v = sub.add_parser("validate")
    v.add_argument("--pkg", required=True)
    v.add_argument("--app", default=None)
    args = ap.parse_args(argv)
    try:
        if args.cmd == "build":
            pkg, record = build(args.app, args.out, app_source=args.app_source)
            print(
                f"{pkg}\nsha256={record['sha256']} payload_sha256={record['payload_sha256']} "
                f"size={record['size']} key={record['artifact_key']} app_source={record['app_source']}"
            )
        else:
            version, details = _validate_pkg_details(args.pkg, args.app)
            print(
                f"Validated {version} payload_sha256={details['payload_sha256']} "
                f"semantic_metadata_sha256={details['semantic_metadata_sha256']}"
            )
    except PkgError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
