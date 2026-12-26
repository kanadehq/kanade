#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn managed_linux_retry_preserves_installation_and_retries_failed_connection() {
    run_fixture(TEST);
}

#[test]
fn managed_macos_retry_prepares_editor_and_loads_existing_unloaded_daemon() {
    run_fixture(MACOS_TEST);
}

fn run_fixture(script: &str) {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = Command::new("bash")
        .arg("-c")
        .arg(format!("{FRESH_INSTALL_HELPER}\n{script}"))
        .arg("test")
        .arg(root.path())
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/assets"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "managed installer fixture failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const FRESH_INSTALL_HELPER: &str = r#"
check_killed_repair() {
    touch "$ROOT/kill-after-edit"
    status=0
    run || status=$?
    [ "$status" -eq 137 ]
    [ ! -e "$ROOT/kill-after-edit" ]
}

check_concurrent_fresh_install() {
    setup=$1
    rm -f "$bundle/install-stage"
    cp -a "$bundle" "$ROOT/other-bundle"
    mkfifo "$ROOT/install-paused" "$ROOT/resume-install"
    exec 8<>"$ROOT/install-paused" 9<>"$ROOT/resume-install"
    TEST_PAUSE_INSTALL=yes run --repair-broker-unavailable &
    installer=$!
    second_rc=0
    if read -r -t 10 -u 8; then
        timeout 5 bash "$ROOT/other-bundle/$setup" --repair-broker > "$ROOT/concurrent-output" 2>&1 || second_rc=$?
        printf 'resume\n' >&9
    fi
    wait "$installer"
    [ "$second_rc" -eq 1 ]
    grep -q 'Retry after the other installer exits' "$ROOT/concurrent-output"
    [ ! -e "$ROOT/other-bundle/install-stage" ]
    # Once the winner has installed the service a legacy retry must refuse
    # rather than fall through and reinstall it.
    if bash "$ROOT/other-bundle/$setup" --repair-broker-unavailable > "$ROOT/refusal" 2>&1; then exit 1; fi
    grep -q 'publish a newer agent' "$ROOT/refusal"
}
"#;

// Relocate the fixed host paths to a private fixture and stand in for the
// privileged manager and native binaries. This exercises the real setup entry
// point without needing root, a live broker or a systemd runner.
const TEST: &str = r#"
set -eu
umask 022
export ROOT=$1
assets=$2
bundle=$ROOT/bundle
config=$ROOT/etc/kanade/agent.toml
unit=$ROOT/etc/systemd/system/kanade-agent.service
credentials=$ROOT/etc/kanade/agent.env
installed=$ROOT/usr/local/bin/kanade-agent
mkdir -p "$ROOT/fake" "$bundle/bin" "$bundle/etc" "$bundle/systemd" \
    "${unit%/*}" "${config%/*}" "${installed%/*}" "$ROOT/var/run"
# Virtualize file paths, including the paths expected from systemctl show.
sed -e "s|/etc/kanade|$ROOT/etc/kanade|g" \
    -e "s|/etc/systemd/system|$ROOT/etc/systemd/system|g" \
    -e "s|/usr/local|$ROOT/usr/local|g" \
    -e "s|/var/log/kanade|$ROOT/var/log/kanade|g" \
    -e "s|/var/lib/kanade-agent|$ROOT/var/lib/kanade-agent|g" \
    -e "s|/var/run/kanade-agent-setup.flock|$ROOT/var/run/kanade-agent-setup.flock|g" \
    "$assets/setup-agent.sh" > "$bundle/setup-agent.sh"
cp "$assets/kanade-agent.service" "$bundle/systemd/kanade-agent.service"
cp "$bundle/systemd/kanade-agent.service" "$unit"
printf 'nats_url = "nats://127.0.0.1:4222"\nkeep = true\n' > "$config"
printf 'nats_url = "tls://broker.example:4222"\nkeep = true\n' > "$ROOT/expected"
printf 'nats_url = "tls://broker.example:4222"\n' > "$bundle/etc/agent.toml"
printf 'KANADE_NATS_TOKEN=installed-token\nKANADE_NATS_USER="agent"\nKANADE_NATS_PASSWORD="password"\n' > "$credentials"
chmod 0600 "$credentials"
cat > "$installed" <<'SH'
#!/bin/sh
[ "$*" = '--help' ] || exit 99
if [ ! -e "${0%/usr/local/bin/*}/old-checker" ]; then
    printf '      --check-connection  Probe the broker\n'
fi
SH
cp "$installed" "$ROOT/installed-before"
cp "$credentials" "$ROOT/credentials-before"
cp "$config" "$ROOT/config-before"
cat > "$ROOT/fake/id" <<'SH'
#!/bin/sh
case "$*" in '-u'|'-u kanade') printf '0\n' ;; *) exit 99 ;; esac
SH
cat > "$ROOT/fake/stat" <<'SH'
#!/bin/sh
[ "$2" = '%u %a' ] || exit 1
# Ignore the unprivileged fixture owner, but use the real permission bits.
printf '0 %s\n' "$(/usr/bin/stat -c '%a' "$4")"
SH
cat > "$ROOT/fake/systemctl" <<'SH'
#!/bin/sh
case "$1 $2" in
    'show --property=LoadState') [ -f "$ROOT/etc/systemd/system/kanade-agent.service" ] && echo loaded || echo not-found ;;
    'show --all')
        cat <<EOF
FragmentPath=$ROOT/etc/systemd/system/kanade-agent.service
NeedDaemonReload=no
DropInPaths=${TEST_DROPIN:-}
PassEnvironment=
UnsetEnvironment=
Environment=KANADE_AGENT_CONFIG=$ROOT/etc/kanade/agent.toml KANADE_AGENT_DATA_DIR=$ROOT/var/lib/kanade-agent
EnvironmentFiles=$ROOT/etc/kanade/agent.env (ignore_errors=no)
ExecStartEx={ path=$ROOT/usr/local/bin/kanade-agent ; argv[]=$ROOT/usr/local/bin/kanade-agent ; flags= ; pid=10 }
EOF
        ;;
    'show-environment ') echo LANG=C ;;
    'daemon-reload ') ;;
    'enable kanade-agent.service') touch "$ROOT/enabled-at-boot" ;;
    'restart kanade-agent.service')
        [ -f "$ROOT/enabled-at-boot" ] || exit 99
        printf 'restart\n' >> "$ROOT/etc/kanade/events" ;;
    *) exit 99 ;;
esac
SH
cat > "$ROOT/fake/systemd-run" <<'SH'
#!/bin/sh
printf 'check\n' >> "$ROOT/etc/kanade/events"
if [ "${TEST_FRESH:-}" = yes ]; then
    exec "$ROOT/usr/local/bin/kanade-agent" --check-connection
fi
if [ "${TEST_FAIL_CHECK:-}" = yes ]; then
    echo 'install-diagnostic: broker_auth_rejected'
    exit 4
fi
SH
cat > "$bundle/bin/kanade-agent" <<'SH'
#!/bin/sh
[ "$#" -eq 4 ] && [ "$1" = --config ] && [ "$3" = --install-broker-from ] || exit 98
printf 'edit\n' >> "${2%/*}/events"
if grep -q 'nats://127.0.0.1:4222' "$2"; then
    target=$(head -n 1 "$4")
    sed "1s|.*|$target|" "$2" > "$2.new"
    mv "$2.new" "$2"
fi
marker="${0%/bundle/bin/*}/kill-after-edit"
if [ -f "$marker" ]; then
    rm "$marker"
    exec 7>&-
    kill -KILL "$PPID"
fi
SH
cat > "$ROOT/fake/install" <<'SH'
#!/bin/bash
if [ "${TEST_PAUSE_INSTALL:-}" = yes ] && mkdir "$ROOT/at-placement" 2>/dev/null; then
    printf 'paused\n' > "$ROOT/install-paused"
    read -r -t 10 < "$ROOT/resume-install" || exit 99
fi
args=()
while [ "$#" -gt 0 ]; do
    case "$1" in -o|-g) shift 2 ;; *) args+=("$1"); shift ;; esac
done
exec /usr/bin/install "${args[@]}"
SH
cat > "$ROOT/fake/chown" <<'SH'
#!/bin/sh
case "$*" in
    "root:root $ROOT/etc/kanade/agent.env"|"root:root $ROOT/etc/kanade/.kanade-cfg."*) ;;
    *) exit 99 ;;
esac
SH
chmod +x "$ROOT/fake/"* "$bundle/bin/kanade-agent" "$installed"
export PATH="$ROOT/fake:/usr/bin:/bin"
unset KANADE_NATS_URL KANADE_COMMAND_KEYS KANADE_REQUIRE_SIGNED_COMMANDS
export KANADE_NATS_TOKEN=installed-token KANADE_NATS_USER=agent KANADE_NATS_PASSWORD=password
run() { bash "$bundle/setup-agent.sh" "${1:---repair-broker}"; }

if run --repair-broker-unavailable > "$ROOT/refusal" 2>&1; then exit 1; fi
grep -q 'publish a newer agent' "$ROOT/refusal"
touch "$ROOT/old-checker"
if run > "$ROOT/refusal" 2>&1; then exit 1; fi
grep -q 'upgrade it' "$ROOT/refusal"
rm "$ROOT/old-checker"
if KANADE_NATS_TOKEN= KANADE_INSTALL_FRESH_TOKEN=installed-token run; then exit 1; fi
if KANADE_NATS_PASSWORD=wrong run; then exit 1; fi
if TEST_DROPIN=/extra.conf run; then exit 1; fi
if KANADE_REQUIRE_SIGNED_COMMANDS=1 run; then exit 1; fi
[ ! -e "$ROOT/etc/kanade/events" ]
[ ! -e "$ROOT/enabled-at-boot" ]
cmp "$config" "$ROOT/config-before"

check_killed_repair
cmp "$config" "$ROOT/expected"
[ ! -e "$ROOT/enabled-at-boot" ]
rc=0
TEST_FAIL_CHECK=yes run || rc=$?
[ "$rc" -eq 4 ]
[ "$(cat "$bundle/install-diagnostic")" = broker_auth_rejected ]
cmp "$config" "$ROOT/expected"
KANADE_INSTALL_FRESH_COMMAND_KEYS='invalid caller ring' KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=1 \
    KANADE_INSTALL_FRESH_USER=wrong KANADE_INSTALL_FRESH_PASSWORD=wrong \
    KANADE_INSTALL_FRESH_URL='tls://ignored.example:4222' run
cmp "$config" "$ROOT/expected"
cmp "$installed" "$ROOT/installed-before"
cmp "$credentials" "$ROOT/credentials-before"
cmp "$unit" "$bundle/systemd/kanade-agent.service"
printf 'edit\nedit\nrestart\ncheck\nedit\nrestart\ncheck\n' > "$ROOT/expected-events"
cmp "$ROOT/etc/kanade/events" "$ROOT/expected-events"

# A legacy bundle with an embedded token can still install on a fresh host
# and provision signing settings from the caller.
rm "$unit" "$config" "$credentials" "$installed" "$ROOT/enabled-at-boot"
cat > "$bundle/bin/kanade-agent" <<'SH'
#!/bin/sh
case "$1" in
    --check-command-keys) cmp "$2" "$ROOT/expected-ring" && echo 'fresh key' ;;
    --check-connection) ;;
    *) exit 99 ;;
esac
SH
fresh_ring='[{"kid":"fresh key","public_key":"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA="}]'
printf '%s\n' "$fresh_ring" > "$ROOT/expected-ring"
if KANADE_NATS_USER= KANADE_NATS_PASSWORD= KANADE_INSTALL_FRESH_USER='caller user' \
    run --repair-broker-unavailable > "$ROOT/refusal" 2>&1; then exit 1; fi
grep -q 'must be set together' "$ROOT/refusal"
[ ! -e "$installed" ]
TEST_FRESH=yes KANADE_NATS_TOKEN='embedded token' KANADE_NATS_USER= KANADE_NATS_PASSWORD= \
    KANADE_INSTALL_FRESH_USER='caller user' KANADE_INSTALL_FRESH_PASSWORD='caller password' \
    KANADE_INSTALL_FRESH_URL='tls://override.example:4222' \
    KANADE_INSTALL_FRESH_COMMAND_KEYS="$fresh_ring" KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=1 \
    check_concurrent_fresh_install setup-agent.sh
printf 'KANADE_NATS_TOKEN=embedded token\nKANADE_NATS_USER="caller user"\nKANADE_NATS_PASSWORD="caller password"\n' > "$ROOT/expected-credentials"
cmp "$credentials" "$ROOT/expected-credentials"
grep -Fx "nats_url = 'tls://override.example:4222'" "$config"
cmp "$ROOT/etc/kanade/command-keys.json" "$ROOT/expected-ring"
[ "$(cat "$ROOT/etc/kanade/require-signed-commands")" = 1 ]
"#;

const MACOS_TEST: &str = r#"
set -eu
umask 022
export ROOT=$1
assets=$2
bundle=$ROOT/bundle
config=$ROOT/etc/kanade/agent.toml
credentials=$ROOT/etc/kanade/agent.env
installed=$ROOT/usr/local/bin/kanade-agent
plist=$ROOT/Library/LaunchDaemons/com.kanade.agent.plist
mkdir -p "$ROOT/fake" "$bundle/bin" "$bundle/etc" "$bundle/launchd" \
    "${config%/*}" "${installed%/*}" "${plist%/*}" "$ROOT/var/run"
sed -e "s|/etc/kanade|$ROOT/etc/kanade|g" \
    -e "s|/usr/local|$ROOT/usr/local|g" \
    -e "s|/Library/LaunchDaemons|$ROOT/Library/LaunchDaemons|g" \
    -e "s|/var/log/kanade|$ROOT/var/log/kanade|g" \
    -e "s|/var/lib/kanade-agent|$ROOT/var/lib/kanade-agent|g" \
    -e "s|/var/run/kanade-agent-setup.flock|$ROOT/var/run/kanade-agent-setup.flock|g" \
    "$assets/setup-agent-macos.sh" > "$bundle/setup-agent-macos.sh"
cp "$assets/com.kanade.agent.plist" "$bundle/launchd/com.kanade.agent.plist"
cp "$bundle/launchd/com.kanade.agent.plist" "$plist"
printf 'nats_url = "nats://127.0.0.1:4222"\n' > "$config"
printf 'nats_url = "tls://broker.example:4222"\n' > "$bundle/etc/agent.toml"
printf 'KANADE_NATS_TOKEN=installed-token\n' > "$credentials"
chmod 0600 "$credentials"
printf '[1]\n' > "$ROOT/etc/kanade/command-keys.json"
cat > "$ROOT/fake/id" <<'SH'
#!/bin/sh
[ "$*" = '-u' ] && printf '0\n'
SH
cat > "$ROOT/fake/uname" <<'SH'
#!/bin/sh
[ "$*" = '-s' ] && printf 'Darwin\n'
SH
cat > "$ROOT/fake/stat" <<'SH'
#!/bin/sh
[ "$1 $2" = '-f %u %Lp' ] || exit 99
printf '0 %s\n' "$(/usr/bin/stat -c '%a' "$3")"
SH
cat > "$ROOT/fake/ls" <<'SH'
#!/bin/sh
[ "$1" = '-lde' ] && exec /usr/bin/ls -ld "$2"
SH
cat > "$ROOT/fake/launchctl" <<'SH'
#!/bin/sh
case "$*" in
    'print system/com.kanade.agent') exit "${TEST_PRINT_STATUS:-113}" ;;
    "bootstrap system $ROOT/Library/LaunchDaemons/com.kanade.agent.plist")
        [ -f "$ROOT/enabled-at-boot" ] || exit 99
        if [ "${TEST_FRESH:-}" = yes ]; then
            grep -Fxq "nats_url = 'tls://override.example:4222'" "$ROOT/etc/kanade/agent.toml" || exit 99
        else
            cmp "$ROOT/etc/kanade/agent.toml" "$ROOT/bundle/etc/agent.toml" || exit 99
        fi
        printf 'bootstrap\n' >> "$ROOT/events" ;;
    'enable system/com.kanade.agent')
        touch "$ROOT/enabled-at-boot"
        printf 'enable\n' >> "$ROOT/events" ;;
    'kickstart -k system/com.kanade.agent') ;;
    *) exit 99 ;;
esac
SH
cat > "$ROOT/fake/xattr" <<'SH'
#!/bin/sh
[ "$*" = "-d com.apple.quarantine $ROOT/bundle/bin/kanade-agent" ] || exit 99
rm -f "$ROOT/bundle/quarantine"
printf 'prepare\n' >> "$ROOT/events"
SH
cat > "$installed" <<'SH'
#!/bin/sh
if [ "$*" = '--help' ]; then
    if [ ! -e "${0%/usr/local/bin/*}/old-checker" ]; then
        printf '      --check-connection  Probe the broker\n'
    fi
    exit 0
fi
[ "$1" = --check-connection ] && [ "$KANADE_NATS_TOKEN" = installed-token ] || exit 99
printf 'check\n' >> "$ROOT/events"
SH
cat > "$bundle/bin/kanade-agent" <<'SH'
#!/bin/sh
bundle=${0%/bin/*}
root=${bundle%/bundle}
[ ! -e "$bundle/quarantine" ] || exit 99
case "$1" in
    --check-command-keys) [ "$2" = "$root/etc/kanade/command-keys.json" ] || exit 99
        printf 'validate\n' >> "$root/events" ;;
    --config) [ "$2" = "$root/etc/kanade/agent.toml" ] && [ "$3" = '--install-broker-from' ] || exit 99
        cp "$4" "$2"
        printf 'edit\n' >> "$root/events"
        if [ -f "$root/kill-after-edit" ]; then
            rm "$root/kill-after-edit"
            exec 7>&-
            kill -KILL "$PPID"
        fi ;;
    *) exit 99 ;;
esac
SH
chmod +x "$ROOT/fake/"* "$installed" "$bundle/bin/kanade-agent"
cp "$installed" "$ROOT/installed-before"
cp "$credentials" "$ROOT/credentials-before"
cp "$config" "$ROOT/config-before"
touch "$bundle/quarantine"
export PATH="$ROOT/fake:/usr/bin:/bin"
unset KANADE_NATS_URL KANADE_NATS_USER KANADE_NATS_PASSWORD KANADE_REQUIRE_SIGNED_COMMANDS
export KANADE_NATS_TOKEN=installed-token KANADE_COMMAND_KEYS='[1]'
run() { bash "$bundle/setup-agent-macos.sh" "${1:---repair-broker}"; }
if run --repair-broker-unavailable > "$ROOT/refusal" 2>&1; then exit 1; fi
grep -q 'publish a newer agent' "$ROOT/refusal"
touch "$ROOT/old-checker"
if run > "$ROOT/refusal" 2>&1; then exit 1; fi
grep -q 'upgrade it' "$ROOT/refusal"
rm "$ROOT/old-checker"
if TEST_PRINT_STATUS=42 run; then exit 1; fi
if KANADE_NATS_TOKEN=wrong run; then exit 1; fi
printf '\n' >> "$plist"
if run; then exit 1; fi
[ ! -e "$ROOT/events" ]
cmp "$config" "$ROOT/config-before"
cp "$bundle/launchd/com.kanade.agent.plist" "$plist"
check_killed_repair
cmp "$config" "$bundle/etc/agent.toml"
[ ! -e "$ROOT/enabled-at-boot" ]
KANADE_INSTALL_FRESH_COMMAND_KEYS='invalid caller ring' KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=1 \
    KANADE_INSTALL_FRESH_USER=wrong KANADE_INSTALL_FRESH_PASSWORD=wrong \
    KANADE_INSTALL_FRESH_URL='tls://ignored.example:4222' run
cmp "$config" "$bundle/etc/agent.toml"
cmp "$credentials" "$ROOT/credentials-before"
cmp "$installed" "$ROOT/installed-before"
cmp "$plist" "$bundle/launchd/com.kanade.agent.plist"
printf 'prepare\nvalidate\nedit\nprepare\nvalidate\nedit\nenable\nbootstrap\ncheck\n' > "$ROOT/expected-events"
cmp "$ROOT/events" "$ROOT/expected-events"

# A legacy release can still install and run its connection check on a fresh host.
rm "$plist" "$config" "$credentials" "$installed" "$ROOT/etc/kanade/command-keys.json" "$ROOT/enabled-at-boot"
cat > "$ROOT/fake/install" <<'SH'
#!/bin/bash
if [ "${TEST_PAUSE_INSTALL:-}" = yes ] && mkdir "$ROOT/at-placement" 2>/dev/null; then
    printf 'paused\n' > "$ROOT/install-paused"
    read -r -t 10 < "$ROOT/resume-install" || exit 99
fi
args=()
while [ "$#" -gt 0 ]; do
    case "$1" in -o|-g) shift 2 ;; *) args+=("$1"); shift ;; esac
done
exec /usr/bin/install "${args[@]}"
SH
cat > "$ROOT/fake/chown" <<'SH'
#!/bin/sh
case "$*" in
    "root:wheel $ROOT/etc/kanade/agent.env"|"root:wheel $ROOT/etc/kanade/.kanade-cfg."*) ;;
    *) exit 99 ;;
esac
SH
cat > "$bundle/bin/kanade-agent" <<'SH'
#!/bin/sh
case "$1" in
    --check-command-keys) cmp "$2" "$ROOT/expected-ring" && echo 'fresh key' ;;
    --check-connection) [ "$KANADE_NATS_TOKEN" = 'caller token' ] &&
        [ "$KANADE_NATS_USER" = 'caller user' ] && [ "$KANADE_NATS_PASSWORD" = 'caller password' ] ;;
    *) exit 99 ;;
esac
SH
chmod +x "$ROOT/fake/install" "$ROOT/fake/chown"
fresh_ring='[{"kid":"fresh key","public_key":"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA="}]'
printf '%s\n' "$fresh_ring" > "$ROOT/expected-ring"
TEST_FRESH=yes KANADE_NATS_TOKEN= KANADE_COMMAND_KEYS= KANADE_INSTALL_FRESH_TOKEN='caller token' \
    KANADE_INSTALL_FRESH_USER='caller user' KANADE_INSTALL_FRESH_PASSWORD='caller password' \
    KANADE_INSTALL_FRESH_URL='tls://override.example:4222' \
    KANADE_INSTALL_FRESH_COMMAND_KEYS="$fresh_ring" KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=1 \
    check_concurrent_fresh_install setup-agent-macos.sh
cmp "$plist" "$bundle/launchd/com.kanade.agent.plist"
cmp "$installed" "$bundle/bin/kanade-agent"
cmp "$ROOT/etc/kanade/command-keys.json" "$ROOT/expected-ring"
[ "$(cat "$ROOT/etc/kanade/require-signed-commands")" = 1 ]
"#;
