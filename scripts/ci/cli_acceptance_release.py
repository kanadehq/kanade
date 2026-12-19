"""Format-neutral GitHub release asset verification for offline acceptance."""

import hashlib
import json
import os
from pathlib import Path
from typing import Protocol
from urllib.parse import quote
import urllib.request

REPO = "kanadehq/kanade"


class AssetPin(Protocol):
    tag: str
    asset_name: str
    url: str
    asset_id: int
    size: int
    sha256: str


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


def verify_release_api_metadata(pin: AssetPin, release_json: dict) -> dict:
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


def fetch_release_api(tag: str) -> dict:
    url = f"https://api.github.com/repos/{REPO}/releases/tags/{quote(tag, safe='')}"
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "kanade-cli-acceptance",
    }
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.loads(response.read().decode("utf-8"))


def ensure_downloaded(pin: AssetPin, cache_dir: Path, allow_download: bool) -> Path:
    dest = cache_dir / f"{pin.tag}-{pin.asset_name}"
    if dest.is_file():
        return dest
    if not allow_download:
        raise FileNotFoundError(f"missing cached archive {dest} (pass --download to fetch)")
    cache_dir.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    request = urllib.request.Request(
        pin.url,
        headers={"User-Agent": "kanade-cli-acceptance"},
    )
    with urllib.request.urlopen(request, timeout=120) as response, tmp.open("wb") as out:
        while chunk := response.read(65536):
            out.write(chunk)
    tmp.replace(dest)
    return dest
