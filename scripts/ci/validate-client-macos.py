#!/usr/bin/env python3
"""Validate the production .app without launching it or requiring a dev server."""
import os
import pathlib
import re
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import client_macos_pkg as pkg_contract  # noqa: E402

root = HERE.parent.parent
app = pathlib.Path(sys.argv[1])
assert os.environ.get("KANADE_CLIENT_DEMO") != "1", "Production validation refused while KANADE_CLIENT_DEMO=1"
version = pkg_contract.expected_version(root)
info = pkg_contract.check_info_plist_bytes((app / "Contents/Info.plist").read_bytes(), version, require_lifecycle=True)
binary = app / "Contents/MacOS" / info["CFBundleExecutable"]
pkg_contract.check_arm64_macho_bytes(binary.read_bytes(), binary.name)
arch = subprocess.check_output(
    ["lipo", "-archs", str(binary)], text=True, encoding="utf-8", errors="replace"
).strip()
assert arch == "arm64", arch
libraries = subprocess.check_output(
    ["otool", "-L", str(binary)], text=True, encoding="utf-8", errors="replace"
)
assert "WebKit.framework" in libraries, libraries
commands = subprocess.check_output(
    ["otool", "-l", str(binary)], text=True, encoding="utf-8", errors="replace"
)
assert "minos 14.0" in commands, commands
# Tauri embeds the SPA bytes in the executable; the stub contains no asset names.
html = (root / "crates/kanade-client/web/dist/index.html").read_text(encoding="utf-8")
assert "/assets/" in html and 'src="/src/main.ts"' not in html
embedded = binary.read_bytes()
assets = re.findall(r'"/(assets/[^" ]+)"', html)
assert assets, "Production asset references missing"
for asset in assets:
    assert asset.encode("utf-8") in embedded, f"Embedded production asset missing: {asset}"
assert (app / "Contents/Resources/icon.icns").is_file()
assert (app / "Contents/Resources/THIRD-PARTY-NOTICES.md").is_file()
subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)
signature = subprocess.run(
    ["codesign", "-d", "--verbose=4", str(app)],
    capture_output=True,
    text=True,
    encoding="utf-8",
    errors="replace",
    check=True,
).stderr
signature_lines = signature.splitlines()
assert "Signature=adhoc" in signature_lines, signature
assert f"Identifier={pkg_contract.BUNDLE_ID}" in signature_lines, signature
print("Validated arm64 production Client.app: identity, versions, macOS 14, WebKit, SPA, ad-hoc signature")
