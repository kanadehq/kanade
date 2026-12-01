#!/bin/sh
# Local managed/test .pkg only: builds the app, wraps it in an unsigned payload-only
# package and validates it. Never runs installer, writes /Applications or touches the agent.
set -eu
cd "$(dirname "$0")/.."
[ "$(uname -sm)" = "Darwin arm64" ] || { echo 'Requires an Apple Silicon Mac' >&2; exit 1; }
unset TAURI_CONFIG KANADE_CLIENT_DEMO KANADE_CLIENT_DEMO_PORT
app='target/aarch64-apple-darwin/release/bundle/macos/Kanade Client.app'
case "${SKIP_APP_BUILD:-0}" in
    0)
        sh scripts/build-client-macos.sh
        app_source='built'
        ;;
    1)
        app_source='reused'
        ;;
    *)
        echo "SKIP_APP_BUILD must be 0 or 1, got: ${SKIP_APP_BUILD}" >&2
        exit 1
        ;;
esac
python3 -I scripts/ci/client_macos_pkg.py build --app "$app" --out target/client-macos-pkg --app-source "$app_source"
