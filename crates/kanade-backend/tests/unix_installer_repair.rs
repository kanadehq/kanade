#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn managed_linux_retry_preserves_installation_and_retries_failed_connection() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = Command::new("bash")
        .arg("-c")
        .arg(TEST)
        .arg("test")
        .arg(root.path())
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/assets"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "managed repair fixture failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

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
    "${unit%/*}" "${config%/*}" "${installed%/*}"
# Virtualize file paths, including the paths expected from systemctl show.
sed -e "s|/etc/kanade|$ROOT/etc/kanade|g" \
    -e "s|/etc/systemd/system|$ROOT/etc/systemd/system|g" \
    -e "s|/usr/local|$ROOT/usr/local|g" "$assets/setup-agent.sh" > "$bundle/setup-agent.sh"
cp "$assets/kanade-agent.service" "$bundle/systemd/kanade-agent.service"
cp "$bundle/systemd/kanade-agent.service" "$unit"
printf 'nats_url = "nats://127.0.0.1:4222"\nkeep = true\n' > "$config"
printf 'nats_url = "tls://broker.example:4222"\nkeep = true\n' > "$ROOT/expected"
printf 'nats_url = "tls://broker.example:4222"\n' > "$bundle/etc/agent.toml"
printf 'KANADE_NATS_TOKEN=installed-token\nKANADE_NATS_USER="agent"\nKANADE_NATS_PASSWORD="password"\n' > "$credentials"
chmod 0600 "$credentials"
printf 'installed executable, not the editor\n' > "$installed"
cp "$installed" "$ROOT/installed-before"
cp "$credentials" "$ROOT/credentials-before"
cp "$config" "$ROOT/config-before"
cat > "$ROOT/fake/id" <<'SH'
#!/bin/sh
[ "$*" = '-u' ] && printf '0\n'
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
    'show --property=LoadState') echo loaded ;;
    'show --all')
        cat <<EOF
FragmentPath=$ROOT/etc/systemd/system/kanade-agent.service
NeedDaemonReload=no
DropInPaths=${TEST_DROPIN:-}
PassEnvironment=
UnsetEnvironment=
Environment=KANADE_AGENT_CONFIG=$ROOT/etc/kanade/agent.toml KANADE_AGENT_DATA_DIR=/var/lib/kanade-agent
EnvironmentFiles=$ROOT/etc/kanade/agent.env (ignore_errors=no)
ExecStartEx={ path=$ROOT/usr/local/bin/kanade-agent ; argv[]=$ROOT/usr/local/bin/kanade-agent ; flags= ; pid=10 }
EOF
        ;;
    'show-environment ') echo LANG=C ;;
    'restart kanade-agent.service') printf 'restart\n' >> "$ROOT/etc/kanade/events" ;;
    *) exit 99 ;;
esac
SH
cat > "$ROOT/fake/systemd-run" <<'SH'
#!/bin/sh
printf 'check\n' >> "$ROOT/etc/kanade/events"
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
SH
chmod +x "$ROOT/fake/"* "$bundle/bin/kanade-agent" "$installed"
export PATH="$ROOT/fake:/usr/bin:/bin"
unset KANADE_NATS_URL KANADE_COMMAND_KEYS KANADE_REQUIRE_SIGNED_COMMANDS
export KANADE_NATS_TOKEN=installed-token KANADE_NATS_USER=agent KANADE_NATS_PASSWORD=password
run() { bash "$bundle/setup-agent.sh" --repair-broker; }

if KANADE_NATS_PASSWORD=wrong run; then exit 1; fi
if TEST_DROPIN=/extra.conf run; then exit 1; fi
if KANADE_REQUIRE_SIGNED_COMMANDS=1 run; then exit 1; fi
[ ! -e "$ROOT/etc/kanade/events" ]
cmp "$config" "$ROOT/config-before"

rc=0
TEST_FAIL_CHECK=yes run || rc=$?
[ "$rc" -eq 4 ]
[ "$(cat "$bundle/install-diagnostic")" = broker_auth_rejected ]
cmp "$config" "$ROOT/expected"
run
cmp "$config" "$ROOT/expected"
cmp "$installed" "$ROOT/installed-before"
cmp "$credentials" "$ROOT/credentials-before"
cmp "$unit" "$bundle/systemd/kanade-agent.service"
printf 'edit\nrestart\ncheck\nedit\nrestart\ncheck\n' > "$ROOT/expected-events"
cmp "$ROOT/etc/kanade/events" "$ROOT/expected-events"
"#;
