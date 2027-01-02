#!/usr/bin/env bash
# Exercises the command-signing key step of deploy/linux/setup.sh without
# root or systemd: the marked region is cut out of the real script and run
# against a scratch /etc/kanade, with kanade-backend replaced by a stub that
# records how it was called.
#
#   bash deploy/test-command-key.sh
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
setup="$here/linux/setup.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/command-key-test.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
check() { # name, ok(0/1)
	if [ "$2" -eq 0 ]; then echo "  PASS  $1"; else echo "  FAIL  $1"; fail=$((fail + 1)); fi
}

region() { # name
	sed -n "/^# >>> $1\$/,/^# <<< $1\$/p" "$setup" \
		| sed -e "s#/usr/local/bin/kanade-backend#$tmp/bin/kanade-backend#g" \
		      -e "s#/etc/kanade#$tmp/etc#g"
}
[ -n "$(region command-key)" ]; check "setup.sh has the command-key region" $?
[ -n "$(region fresh-install-input)" ]; check "setup.sh has the fresh-install-input region" $?

mkdir -p "$tmp/bin"
cat > "$tmp/bin/kanade-backend" <<EOF
#!/usr/bin/env bash
echo "\$*" >> "$tmp/calls"
[ "\${STUB_FAIL:-0}" = 1 ] && { echo "stub failure" >&2; exit 1; }
echo "KANADE_COMMAND_SIGNING_KEY=c2VjcmV0" >> "$tmp/etc/kanade.env"
echo "KANADE_COMMAND_SIGNING_KID=backend-test" >> "$tmp/etc/kanade.env"
echo "private output the script must not need"
EOF
chmod +x "$tmp/bin/kanade-backend"

# One run of the key step. $1 = fresh_install (kanade.env created by this
# run), $2 = KANADE_FRESH_INSTALL as validated, the rest are env assignments.
run() {
	local fresh="$1" requested="$2"; shift 2
	rm -f "$tmp/calls"
	env "$@" bash -c 'set -euo pipefail; fresh_install="$1"; fresh_requested="$2"; eval "$(cat "$3")"' \
		_ "$fresh" "$requested" <(region command-key) >"$tmp/out" 2>"$tmp/err"
}
# The input check alone; exit status is the script's would-be status.
run_input() { # env assignments...
	env -u KANADE_FRESH_INSTALL "$@" bash -c 'set -euo pipefail; eval "$(cat "$1")"; echo "$fresh_requested"' \
		_ <(region fresh-install-input) >"$tmp/out" 2>"$tmp/err"
}
reset_etc() { # kanade.env contents
	rm -rf "$tmp/etc"; mkdir -p "$tmp/etc"
	printf '%s' "$1" > "$tmp/etc/kanade.env"
	echo "KANADE_NATS_TOKEN=tok" > "$tmp/etc/nats.env"
}

# --- the flag is set only where kanade.env is first created ---
new_branch="$(sed -n '/^if \[ ! -f \/etc\/kanade\/kanade.env \]; then$/,/^else$/p' "$setup")"
printf '%s\n' "$new_branch" | grep -q '^	fresh_install=1$'; check "fresh_install=1 is set in the branch that creates kanade.env" $?
! printf '%s\n' "$new_branch" | grep -q 'fresh_install=0'; check "that branch never sets fresh_install=0" $?
[ "$(grep -c '^	fresh_install=1$' "$setup")" = 1 ]; check "fresh_install=1 is set nowhere else" $?
sed -n '/^else$/,/^fi$/p' "$setup" | grep -q '^	fresh_install=0$'; check "the existing-installation branch sets fresh_install=0" $?
# The key must be written before the service is first started.
key_line="$(grep -n '^# >>> command-key$' "$setup" | cut -d: -f1)"
start_line="$(grep -n 'enable --now kanade-backend.service' "$setup" | cut -d: -f1)"
[ -n "$key_line" ] && [ -n "$start_line" ] && [ "$key_line" -lt "$start_line" ]; check "the key is created before the backend starts" $?

# --- KANADE_FRESH_INSTALL input: validated before anything changes ---
rm -rf "$tmp/etc"; mkdir -p "$tmp/etc"
run_input; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$tmp/out")" = 0 ]; check "flag unset -> not a fresh install" $?
run_input KANADE_FRESH_INSTALL=1; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$tmp/out")" = 1 ]; check "flag=1 on a host without kanade.env -> fresh install" $?
run_input KANADE_FRESH_INSTALL=yes; rc=$?
[ "$rc" -ne 0 ]; check "flag other than 1 is refused" $?
reset_etc "KANADE_JWT_SECRET=j
"
run_input KANADE_FRESH_INSTALL=1; rc=$?
[ "$rc" -ne 0 ] && grep -q 'already exists' "$tmp/err"; check "flag=1 with an existing kanade.env is refused" $?
# The input check runs before kanade.env can be created.
input_line="$(grep -n '^# >>> fresh-install-input$' "$setup" | cut -d: -f1)"
create_line="$(grep -n '^if \[ ! -f /etc/kanade/kanade.env \]; then$' "$setup" | cut -d: -f1)"
[ "$input_line" -lt "$create_line" ]; check "the flag is validated before kanade.env is written" $?

# --- declared new installation: a key is generated ---
reset_etc "KANADE_JWT_SECRET=j
"
run 1 1; rc=$?
check "new installation -> exit 0" $rc
[ "$(cat "$tmp/calls" 2>/dev/null)" = "command-key-generate" ]; check "new installation runs command-key-generate (no --rotate)" $?
grep -q '^KANADE_COMMAND_SIGNING_KEY=' "$tmp/etc/kanade.env"; check "new installation leaves a key in kanade.env" $?
grep -q 'command-key-export' "$tmp/out"; check "new installation tells the operator to back the key up" $?
! grep -q 'private output' "$tmp/out"; check "generator output is not echoed" $?

# --- new installation, generation fails: nothing half-installed is kept ---
reset_etc "KANADE_JWT_SECRET=j
"
run 1 1 STUB_FAIL=1; rc=$?
[ "$rc" -ne 0 ]; check "failed generation -> non-zero exit" $?
[ ! -e "$tmp/etc/kanade.env" ] && [ ! -e "$tmp/etc/nats.env" ]; check "failed generation removes the new kanade.env and nats.env" $?

# --- rebuilt host: kanade.env was just created, but no flag -> no key ---
reset_etc "KANADE_JWT_SECRET=j
"
run 1 0; rc=$?
check "new kanade.env without the flag -> exit 0" $rc
[ ! -e "$tmp/calls" ]; check "new kanade.env without the flag never runs kanade-backend" $?
! grep -q '^KANADE_COMMAND_SIGNING_KEY=' "$tmp/etc/kanade.env"; check "new kanade.env without the flag holds no key" $?
grep -q 'command-key-import' "$tmp/out" && grep -q 'KANADE_FRESH_INSTALL=1' "$tmp/out"; check "rebuilt host is told to import the backup" $?

# --- existing installation without a key: never generated ---
reset_etc "KANADE_JWT_SECRET=j
"
before="$(cat "$tmp/etc/kanade.env")"
run 0 0; rc=$?
check "existing installation -> exit 0" $rc
[ ! -e "$tmp/calls" ]; check "existing installation never runs kanade-backend" $?
[ "$(cat "$tmp/etc/kanade.env")" = "$before" ]; check "existing installation leaves kanade.env untouched" $?
grep -q 'command-key-import' "$tmp/out" && grep -q 'command-key-generate' "$tmp/out"; check "existing installation names the import and generate commands" $?
grep -q 'cannot command PCs' "$tmp/out"; check "existing installation says why no key is created" $?

# --- existing installation with a key: silent, untouched ---
reset_etc "KANADE_JWT_SECRET=j
KANADE_COMMAND_SIGNING_KEY=a2V5
KANADE_COMMAND_SIGNING_KID=backend-1
"
before="$(cat "$tmp/etc/kanade.env")"
run 0 0; rc=$?
check "existing installation with a key -> exit 0" $rc
[ ! -e "$tmp/calls" ] && [ "$(cat "$tmp/etc/kanade.env")" = "$before" ]; check "existing key is left alone" $?
[ ! -s "$tmp/out" ]; check "existing key prints nothing" $?

echo
if [ "$fail" -eq 0 ]; then echo "all command-key checks passed"; else echo "$fail check(s) failed"; exit 1; fi
