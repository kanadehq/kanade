#!/usr/bin/env python3
"""Verify pinned official Linux admin CLI release tarballs and drive opt-in acceptance.

Reuses `release_archive.read_binary` to enforce the strict bare `kanade` archive
contract without repackaging or relaxing admission rules. Downloaded artifact bytes
are checked against pinned metadata and GitHub Releases API asset metadata (`id`,
`size`, `digest`, `browser_download_url`, and `state=uploaded`). That API check is independent of local
hashing, but shares GitHub as the distribution origin and is neither an official
Kanade publisher signature nor a build-provenance proof.

Exit 0 = verification/selected harness passed, 1 = verification failed, 2 = usage.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tarfile
from urllib.parse import quote
import urllib.request

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from release_archive import read_binary  # noqa: E402

REPO = "kanadehq/kanade"
DEFAULT_PINS_FILE = HERE / "linux_cli_acceptance_pins.json"
ARCH_TARGETS = {
    "x86_64": "x86_64-unknown-linux-musl",
    "aarch64": "aarch64-unknown-linux-musl",
}
LIFECYCLE_MARKERS = (
    "fresh_install",
    "real_version",
    "same_version_noop",
    "update_running_old_cli",
    "receipt_swap_interruption_recovery",
)


@dataclass(frozen=True)
class ReleaseAssetPin:
    tag: str
    version: str
    arch: str
    asset_name: str
    url: str
    asset_id: int
    size: int
    sha256: str

    @property
    def target(self) -> str:
        if self.arch not in ARCH_TARGETS:
            raise ValueError(f"unsupported Linux architecture: {self.arch!r}")
        return ARCH_TARGETS[self.arch]

    @property
    def legacy_member(self) -> str:
        return f"kanade-{self.target}"

    @classmethod
    def from_dict(cls, data: dict) -> "ReleaseAssetPin":
        pin = cls(
            tag=str(data["tag"]),
            version=str(data["version"]),
            arch=str(data["arch"]),
            asset_name=str(data["asset_name"]),
            url=str(data["url"]),
            asset_id=int(data["asset_id"]),
            size=int(data["size"]),
            sha256=str(data["sha256"]).lower(),
        )
        _ = pin.target
        if pin.tag != f"v{pin.version}":
            raise ValueError(f"tag {pin.tag!r} does not match version {pin.version!r}")
        expected_asset = f"kanade-{pin.target}.tar.gz"
        if pin.asset_name != expected_asset:
            raise ValueError(
                f"asset_name {pin.asset_name!r} does not match expected {expected_asset!r}"
            )
        if len(pin.sha256) != 64 or any(c not in "0123456789abcdef" for c in pin.sha256):
            raise ValueError(f"invalid sha256 pin: {pin.sha256!r}")
        if pin.size <= 0 or pin.asset_id <= 0:
            raise ValueError("asset_id and size must be positive integers")
        return pin


@dataclass(frozen=True)
class ArchiveInspection:
    compliant: bool
    members: tuple[str, ...]
    reason: str
    binary_size: int | None = None
    binary_sha256: str | None = None

    @property
    def is_legacy_suffixed(self) -> bool:
        return not self.compliant and len(self.members) == 1 and self.members[0].startswith(
            "kanade-"
        )


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> tuple[int, str]:
    hasher = hashlib.sha256()
    total = 0
    with path.open("rb") as handle:
        while chunk := handle.read(65536):
            total += len(chunk)
            hasher.update(chunk)
    return total, hasher.hexdigest()


def load_pins(pins_file: Path) -> dict[str, tuple[ReleaseAssetPin, ReleaseAssetPin]]:
    raw = json.loads(pins_file.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("pins file must be a JSON object keyed by architecture")
    parsed: dict[str, tuple[ReleaseAssetPin, ReleaseAssetPin]] = {}
    for arch, pair in raw.items():
        if arch not in ARCH_TARGETS:
            raise ValueError(f"unsupported architecture key {arch!r}")
        if not isinstance(pair, list) or len(pair) != 2:
            raise ValueError(f"{arch}: expected exactly two distinct release pins [old, new]")
        old_pin = ReleaseAssetPin.from_dict(pair[0])
        new_pin = ReleaseAssetPin.from_dict(pair[1])
        if old_pin.arch != arch or new_pin.arch != arch:
            raise ValueError(f"{arch}: pin arch mismatch")
        if old_pin.version == new_pin.version:
            raise ValueError(f"{arch}: old and new pins must be distinct versions")
        if old_pin.sha256 == new_pin.sha256:
            raise ValueError(f"{arch}: old and new pins must have distinct artifact digests")
        parsed[arch] = (old_pin, new_pin)
    if not parsed:
        raise ValueError("pins file must define at least one architecture")
    return parsed


def verify_release_api_metadata(pin: ReleaseAssetPin, release_json: dict) -> dict:
    """Verify a pinned asset against a GitHub Releases API tag payload."""
    tag_name = release_json.get("tag_name")
    if tag_name != pin.tag:
        raise ValueError(f"release API tag_name {tag_name!r} != pinned {pin.tag!r}")
    if release_json.get("draft"):
        raise ValueError(f"release {pin.tag} is a draft, not a published release")
    assets = release_json.get("assets")
    if not isinstance(assets, list):
        raise ValueError(f"release {pin.tag} has no assets list")
    matches = [asset for asset in assets if asset.get("name") == pin.asset_name]
    if not matches:
        names = [str(asset.get("name", "")) for asset in assets]
        raise ValueError(
            f"release {pin.tag} has no published {pin.asset_name!r} asset "
            f"(available assets: {names})"
        )
    if len(matches) != 1:
        raise ValueError(f"release {pin.tag} has duplicate {pin.asset_name!r} assets")
    asset = matches[0]
    if asset.get("state") != "uploaded":
        raise ValueError(f"asset {pin.asset_name} state is {asset.get('state')!r}, not uploaded")
    if asset.get("id") != pin.asset_id:
        raise ValueError(f"asset id {asset.get('id')!r} != pinned {pin.asset_id!r}")
    if asset.get("size") != pin.size:
        raise ValueError(f"asset size {asset.get('size')!r} != pinned {pin.size!r}")
    expected_digest = f"sha256:{pin.sha256}"
    if asset.get("digest") != expected_digest:
        raise ValueError(f"asset digest {asset.get('digest')!r} != pinned {expected_digest!r}")
    if asset.get("browser_download_url") != pin.url:
        raise ValueError(
            f"asset url {asset.get('browser_download_url')!r} != pinned {pin.url!r}"
        )
    return asset


def inspect_tarball(path: Path, pin: ReleaseAssetPin) -> ArchiveInspection:
    """Verify downloaded bytes against `pin` and inspect with `release_archive.read_binary`."""
    size, digest = sha256_file(path)
    if size != pin.size:
        raise ValueError(f"{path}: size {size} != pinned {pin.size}")
    if digest != pin.sha256:
        raise ValueError(f"{path}: sha256 {digest} != pinned {pin.sha256}")

    try:
        binary = read_binary(path, "kanade")
        return ArchiveInspection(
            compliant=True,
            members=("kanade",),
            reason="strict bare `kanade` archive contract satisfied",
            binary_size=len(binary),
            binary_sha256=sha256_bytes(binary),
        )
    except ValueError as err:
        # Read-only member inspection to distinguish legacy suffixed tarballs from
        # malformed/corrupt archives. Never repackages or modifies the tarball.
        with tarfile.open(path, "r:gz") as archive:
            members = tuple(member.name for member in archive.getmembers())
            while archive.fileobj.read(65536):
                pass
        if members == (pin.legacy_member,):
            # Confirm the legacy single member itself passes the regular/executable check.
            read_binary(path, pin.legacy_member)
            return ArchiveInspection(
                compliant=False,
                members=members,
                reason=f"legacy suffixed member {pin.legacy_member!r} rejected by bare `kanade` contract ({err})",
            )
        raise ValueError(f"{path}: non-compliant archive ({err}); members={list(members)}") from err


def classify_pair(
    old_pin: ReleaseAssetPin,
    new_pin: ReleaseAssetPin,
    old_info: ArchiveInspection,
    new_info: ArchiveInspection,
) -> str:
    """Return 'lifecycle' only when both distinct official tarballs satisfy bare `kanade`."""
    if old_pin.arch != new_pin.arch:
        raise ValueError("old and new pins must share an architecture")
    if old_pin.version == new_pin.version:
        raise ValueError("old and new pins must be distinct versions")
    if old_pin.sha256 == new_pin.sha256:
        raise ValueError("old and new pins must have distinct digests")
    if old_info.compliant and new_info.compliant:
        return "lifecycle"
    if (
        not old_info.compliant
        and not new_info.compliant
        and old_info.members == (old_pin.legacy_member,)
        and new_info.members == (new_pin.legacy_member,)
    ):
        return "legacy-rejection"
    raise ValueError(
        "mixed or unsupported archive contract pair: "
        f"old={old_info.members}, new={new_info.members}"
    )


def fetch_release_api(tag: str) -> dict:
    url = f"https://api.github.com/repos/{REPO}/releases/tags/{quote(tag, safe='')}"
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "kanade-linux-cli-acceptance",
    }
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.loads(response.read().decode("utf-8"))


def ensure_downloaded(pin: ReleaseAssetPin, cache_dir: Path, allow_download: bool) -> Path:
    dest = cache_dir / f"{pin.tag}-{pin.asset_name}"
    if dest.is_file():
        return dest
    if not allow_download:
        raise FileNotFoundError(f"missing cached tarball {dest} (pass --download to fetch)")
    cache_dir.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    request = urllib.request.Request(
        pin.url,
        headers={"User-Agent": "kanade-linux-cli-acceptance"},
    )
    with urllib.request.urlopen(request, timeout=120) as response, tmp.open("wb") as out:
        while chunk := response.read(65536):
            out.write(chunk)
    tmp.replace(dest)
    return dest


def host_linux_arch() -> str | None:
    if sys.platform != "linux":
        return None
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        return "x86_64"
    if machine in ("aarch64", "arm64"):
        return "aarch64"
    return None


def verify_pair_files(
    old_pin: ReleaseAssetPin,
    new_pin: ReleaseAssetPin,
    cache_dir: Path,
    *,
    allow_download: bool,
    fetch_api: bool,
    api_dir: Path | None,
) -> tuple[ArchiveInspection, ArchiveInspection, str]:
    api_cache: dict[str, dict] = {}
    for pin in (old_pin, new_pin):
        if api_dir is not None:
            payload = json.loads((api_dir / f"{pin.tag}.json").read_text(encoding="utf-8"))
            verify_release_api_metadata(pin, payload)
        elif fetch_api:
            if pin.tag not in api_cache:
                api_cache[pin.tag] = fetch_release_api(pin.tag)
            verify_release_api_metadata(pin, api_cache[pin.tag])
    old_path = ensure_downloaded(old_pin, cache_dir, allow_download)
    new_path = ensure_downloaded(new_pin, cache_dir, allow_download)
    old_info = inspect_tarball(old_path, old_pin)
    new_info = inspect_tarball(new_path, new_pin)
    classification = classify_pair(old_pin, new_pin, old_info, new_info)
    return old_info, new_info, classification


def run_rust_installer(
    arch: str, pins_file: Path, cache_dir: Path, *, reject_version: str | None = None
) -> list[str]:
    host_arch = host_linux_arch()
    if host_arch is None:
        raise ValueError(f"installer check requires Linux (current host: {sys.platform})")
    if reject_version is None and host_arch != arch:
        raise ValueError(f"positive lifecycle requires Linux {arch} (current arch: {host_arch})")
    env = os.environ.copy()
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env.update(
        {
            "KANADE_ACCEPTANCE_PINS_FILE": str(pins_file.resolve()),
            "KANADE_ACCEPTANCE_CACHE_DIR": str(cache_dir.resolve()),
        }
    )
    if reject_version is None:
        test = "official_linux_cli_release_lifecycle"
    else:
        test = "official_linux_cli_legacy_rejection"
        env["KANADE_ACCEPTANCE_REJECT_ARCH"] = arch
        env["KANADE_ACCEPTANCE_REJECT_VERSION"] = reject_version
    test = f"native_install::linux_cli_acceptance::{test}"
    result = subprocess.run(
        [
            "cargo",
            "test",
            "--offline",
            "--locked",
            "-p",
            "kanade-agent",
            "--bin",
            "kanade-agent",
            "--",
            test,
            "--ignored",
            "--exact",
            "--show-output",
        ],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        encoding="utf-8",
        errors="replace",
    )
    print(result.stdout, file=sys.stderr, end="", flush=True)
    result.check_returncode()
    output = re.sub(r"\x1b\[[0-9;]*m", "", result.stdout)
    running = re.findall(r"^running (\d+) tests?$", output, re.MULTILINE)
    summaries = re.findall(r"^test result: (.*)$", output, re.MULTILINE)
    if (
        running != ["1"]
        or len(summaries) != 1
        or not summaries[0].startswith("ok. 1 passed; 0 failed; 0 ignored;")
        or f"test {test} ... ok" not in output.splitlines()
    ):
        raise ValueError(f"expected exactly one passing test: {test}")
    if reject_version is not None:
        return []
    markers = re.findall(r"^KANADE_ACCEPTANCE_PASS (.*)$", output, re.MULTILINE)
    if tuple(markers) != LIFECYCLE_MARKERS:
        raise ValueError(f"expected all lifecycle markers {LIFECYCLE_MARKERS!r}, got {markers!r}")
    return markers


def linux_execution_host() -> str:
    kind = "wsl2" if "wsl2" in platform.release().lower() else "linux"
    return f"{kind}_{host_linux_arch()}"


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Verify official Linux admin CLI release pins and run opt-in offline acceptance."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    for name in ("verify-pins", "run-installer"):
        cmd = sub.add_parser(name)
        cmd.add_argument("--pins-file", type=Path, default=DEFAULT_PINS_FILE)
        cmd.add_argument(
            "--arch",
            choices=("x86_64", "aarch64", "all"),
            default="all" if name == "verify-pins" else None,
            required=(name == "run-installer"),
        )
        cmd.add_argument("--cache-dir", type=Path, required=True)
        cmd.add_argument("--download", action="store_true")
        if name == "verify-pins":
            api_group = cmd.add_mutually_exclusive_group()
            api_group.add_argument("--fetch-api", action="store_true")
            api_group.add_argument("--api-dir", type=Path)
        else:
            cmd.add_argument("--fetch-api", action="store_true", required=True)
            cmd.set_defaults(api_dir=None)
            cmd.add_argument(
                "--mode",
                choices=("auto", "lifecycle", "legacy-rejection"),
                default="auto",
            )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    pins_by_arch = load_pins(args.pins_file)
    arches = list(pins_by_arch.keys()) if args.arch == "all" else [args.arch]

    if args.fetch_api:
        release_integrity = "github_release_api"
    elif args.api_dir is not None:
        release_integrity = "cached_api_metadata"
    else:
        release_integrity = "pins_only"

    summary = []
    for arch in arches:
        if arch not in pins_by_arch:
            raise ValueError(f"no pins configured for architecture {arch!r}")
        old_pin, new_pin = pins_by_arch[arch]
        old_info, new_info, classification = verify_pair_files(
            old_pin,
            new_pin,
            args.cache_dir,
            allow_download=args.download,
            fetch_api=args.fetch_api,
            api_dir=args.api_dir,
        )
        record = {
            "arch": arch,
            "target": old_pin.target,
            "old": {
                "tag": old_pin.tag,
                "asset_id": old_pin.asset_id,
                "size": old_pin.size,
                "sha256": old_pin.sha256,
                "compliant": old_info.compliant,
                "members": list(old_info.members),
            },
            "new": {
                "tag": new_pin.tag,
                "asset_id": new_pin.asset_id,
                "size": new_pin.size,
                "sha256": new_pin.sha256,
                "compliant": new_info.compliant,
                "members": list(new_info.members),
            },
            "classification": classification,
            "release_integrity": release_integrity,
            "positive_lifecycle_status": "not_run",
        }
        if args.command == "run-installer":
            if args.mode == "lifecycle" and classification != "lifecycle":
                raise ValueError(
                    f"{arch}: positive lifecycle requested, but pinned releases are {classification} "
                    f"(never repackaging or relaxing bare `kanade` contract)"
                )
            if args.mode == "legacy-rejection" and classification != "legacy-rejection":
                raise ValueError(
                    f"{arch}: legacy-rejection requested, but pinned releases are {classification}"
                )
            if classification == "lifecycle":
                record["lifecycle_markers"] = run_rust_installer(
                    arch, args.pins_file, args.cache_dir
                )
                record["execution"] = linux_execution_host()
                record["positive_lifecycle_status"] = "passed_test_only_trust"
            else:
                for pin in (old_pin, new_pin):
                    run_rust_installer(
                        arch, args.pins_file, args.cache_dir, reject_version=pin.version
                    )
                host = linux_execution_host()
                record["legacy_rejection_execution"] = (
                    host if host_linux_arch() == arch else f"cross_host_inspection_on_{host}"
                )
        summary.append(record)

    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:  # noqa: BLE001
        print(f"ERROR: {error}", file=sys.stderr)
        sys.exit(1)
