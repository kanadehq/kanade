#!/bin/sh
# Local managed/test bundle only; never writes /Applications or touches the agent.
set -eu
cd "$(dirname "$0")/.."
[ "$(uname -sm)" = "Darwin arm64" ] || { echo 'Requires an Apple Silicon Mac' >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=14.0
unset TAURI_CONFIG KANADE_CLIENT_DEMO KANADE_CLIENT_DEMO_PORT
(cd crates/kanade-client/web && bun install --frozen-lockfile --ignore-scripts && bun run build)
cargo build --locked --release -p kanade-client --target aarch64-apple-darwin --target-dir target
bundle_dir='target/aarch64-apple-darwin/release/bundle/macos'
app="$bundle_dir/Kanade Client.app"
mkdir -p "$bundle_dir"
stage_dir="$(mktemp -d "$bundle_dir/.Kanade-Client-stage.XXXXXX")"
backup="$stage_dir/previous.app"
cleanup() {
    trap '' HUP INT TERM
    if [ -e "$backup" ] && [ ! -e "$app" ]; then
        if ! mv "$backup" "$app"; then
            printf 'Could not restore previous app; retained at %s\n' "$backup" >&2
            return 1
        fi
    fi
    rm -rf "$stage_dir"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
staged_app="$stage_dir/Kanade Client.app"
python3 -I - "$staged_app" <<'PY'
import json, os, pathlib, plistlib, shutil, sys, tomllib
root = pathlib.Path('.')
base = root / 'crates/kanade-client'
config = json.loads((base / 'tauri.conf.json').read_text(encoding='utf-8'))
mac = json.loads((base / 'tauri.macos.conf.json').read_text(encoding='utf-8'))
version = tomllib.loads((root / 'Cargo.toml').read_text(encoding='utf-8'))['workspace']['package']['version']
assert config['identifier'] == 'com.yukimemi.kanade-client'
assert config['version'] == version
assert mac['productName'] == 'Kanade Client'
assert mac['bundle']['macOS']['minimumSystemVersion'] == '14.0'
assert mac['bundle']['macOS']['signingIdentity'] == '-'
assert (base / 'web/dist/assets').is_dir()
app = pathlib.Path(sys.argv[1])
contents = app / 'Contents'
(contents / 'MacOS').mkdir(parents=True, mode=0o755)
(contents / 'Resources').mkdir(mode=0o755)
shutil.copyfile(root / 'target/aarch64-apple-darwin/release/kanade-client', contents / 'MacOS/kanade-client')
shutil.copyfile(base / 'icons/icon.icns', contents / 'Resources/icon.icns')
shutil.copyfile(root / 'THIRD-PARTY-NOTICES.md', contents / 'Resources/THIRD-PARTY-NOTICES.md')
with (contents / 'Info.plist').open('wb') as out:
    plistlib.dump(dict(CFBundleName=mac['productName'], CFBundleDisplayName=mac['productName'],
        CFBundleIdentifier=config['identifier'], CFBundleExecutable='kanade-client',
        CFBundleVersion=version, CFBundleShortVersionString=version,
        CFBundlePackageType='APPL', CFBundleIconFile='icon.icns',
        LSMinimumSystemVersion=mac['bundle']['macOS']['minimumSystemVersion'],
        KanadeLifecycleProtocol='1', NSHighResolutionCapable=True), out)
for directory in (app, contents, contents / 'MacOS', contents / 'Resources'):
    os.chmod(directory, 0o755)
os.chmod(contents / 'MacOS/kanade-client', 0o755)
for resource in (contents / 'Info.plist', contents / 'Resources/icon.icns', contents / 'Resources/THIRD-PARTY-NOTICES.md'):
    os.chmod(resource, 0o644)
PY
/usr/bin/xattr -cr "$staged_app"
/usr/bin/codesign --force --sign - "$staged_app"
python3 -I scripts/ci/validate-client-macos.py "$staged_app"
if [ -e "$app" ]; then
    mv "$app" "$backup"
fi
mv "$staged_app" "$app"
printf '%s\n' "$app"
