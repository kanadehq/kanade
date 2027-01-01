#!/usr/bin/env bash
# Exercises the opt-in NATS auth mode (token / users) of the Linux setup.sh
# without root, systemd or a network: the marked regions are cut out of the
# real script and run against a scratch directory. When `nats-server` is in
# PATH the installed users configuration is also parsed by it.
#
#   bash deploy/test-nats-auth-mode.sh
# Pass an existing scratch directory to save the four rendered users fixtures
# for the pinned broker role-conformance test.
set -u

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
setup="$here/linux/setup.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/nats-auth-mode-test.XXXXXX")" || { echo "cannot create a temporary directory" >&2; exit 1; }
[ -n "$tmp" ] && [ -d "$tmp" ] || { echo "cannot create a temporary directory" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT
fail=0
check() { # name, ok(0/1)
	if [ "$2" -eq 0 ]; then echo "  PASS  $1"; else echo "  FAIL  $1"; fail=$((fail + 1)); fi
}

ha='$2a$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzoOi'
hb='$2a$04$tPooi64/C8SMMIZ9Dr0i9eAduFcR9jOZ/Wl.upFfo4KdDFRqVLIzO'
hc='$2a$04$JM0AX5q9kVFyZDkRC5R9AuazrRXX8UeHwH8o760Ku5LXkn0OyW9eG'

mkdir -p "$tmp/etc" "$tmp/bundle/etc"
cp "$here/linux/nats-server.conf" "$tmp/bundle/etc/nats-server.conf"
cp "$repo/configs/nats-server.users.conf" "$tmp/bundle/etc/nats-server.users.conf"
nsbin="$(command -v nats-server || true)"
[ -n "$nsbin" ] || { nsbin="$tmp/nats-server-stub"; printf '#!/bin/sh\nexit 0\n' > "$nsbin"; chmod +x "$nsbin"; echo "  note: no nats-server in PATH, the parse step is a stub"; }
mkdir -p "$tmp/bundle/bin"
ln -s "$nsbin" "$tmp/bundle/bin/nats-server"
fixtures="${1:-}"
save_acl() {
	[ -z "$fixtures" ] || cp "$usersf" "$fixtures/$1.conf"
}

# The code between the markers, aimed at the scratch dir instead of /etc.
region() { # name
	sed -n "/^# >>> $1\$/,/^# <<< $1\$/p" "$setup" \
		| sed -e "s#/etc/kanade#$tmp/etc#g" -e "s#/usr/local/bin/nats-server#$nsbin#g" \
		      -e 's/-o kanade -g kanade //' -e 's/chown [a-z]*:[a-z]* /: /'
}
reset() { # fresh etc dir with the broker's env file as the first run leaves it
	rm -rf "$tmp/etc"; mkdir -p "$tmp/etc"
	printf 'KANADE_NATS_TOKEN=tok\n' > "$tmp/etc/nats.env"; chmod 0600 "$tmp/etc/nats.env"
}
run() { # env assignments...: validate then install; exit status is the script's
	( env "$@" bash -c '
		set -euo pipefail
		umask 022
		if [ "$(uname -s)" = Darwin ]; then
			# The extracted Linux installer uses GNU mktemp without a template.
			mktemp() {
				if [ "$#" -eq 1 ] && [ "$1" = -d ]; then
					command mktemp -d "${TMPDIR:-/tmp}/nats-auth-stage.XXXXXX"
				else
					command mktemp "$@"
				fi
			}
		fi
		bundle="$1"
		eval "$(cat "$2")"
		eval "$(cat "$3")"
		if [ "${INTERRUPT_AFTER_USERS_CONFIG:-}" = 1 ]; then
			install() {
				command install "$@" || return
				case "${!#}" in
					*/nats-server.users.conf) exit 73 ;;
				esac
			}
		fi
		eval "$(cat "$4")"
	' _ "$tmp/bundle" <(region nats-auth-input) <(region nats-auth-stage) <(region nats-auth-install) ) >"$tmp/out" 2>"$tmp/err"
}
snapshot() { ( cd "$tmp/etc" && find . -type f | sort | while read -r f; do printf '%s %s\n' "$f" "$(cksum < "$f")"; done ); }
# GNU first: on Linux `stat -f` is filesystem status and succeeds with other text.
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
conf="$tmp/etc/nats-server.conf"; envf="$tmp/etc/nats.env"; modef="$tmp/etc/nats-auth-mode"; usersf="$tmp/etc/nats-server.users.conf"
aclf="$tmp/etc/nats-publisher-trust-sync"
daclf="$tmp/etc/nats-deployment-artifacts"
save_delivery() {
	[ -z "$fixtures" ] || cp "$usersf" "$fixtures/deployment-$1.conf"
}

# 1. Default: byte for byte what the unconditional install used to produce.
reset
run; rc=$?
check "default: exit 0" $rc
cmp -s "$conf" "$tmp/bundle/etc/nats-server.conf"; check "default: the token config is installed unchanged" $?
[ "$(cat "$envf")" = "KANADE_NATS_TOKEN=tok" ]; check "default: nats.env untouched" $?
[ ! -e "$modef" ] && [ ! -e "$usersf" ]; check "default: no mode file, no users file" $?
! grep -q 'restart' "$tmp/out"; check "default: nothing about a restart" $?

# 1b. A users file nobody asked this run about is left alone by a default run.
reset
printf 'operator-owned\n' > "$usersf"
run; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$usersf")" = operator-owned ]; check "default: an existing users file is not deleted" $?

# 2. users without the three hashes, or with a malformed one: nothing changes.
reset
before="$(snapshot)"
run KANADE_NATS_AUTH_MODE=users "KANADE_NATS_AGENT_PASSWORD_HASH=$ha"; rc=$?
[ "$rc" -ne 0 ]; check "users with two hashes missing is refused" $?
[ "$before" = "$(snapshot)" ]; check "...and writes nothing" $?
for bad in 'hunter2' '$2y$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzoOi' "$ha\"x" "${ha}\\x" "$(printf '%s\nextra' "$ha")"; do
	run KANADE_NATS_AUTH_MODE=users "KANADE_NATS_AGENT_PASSWORD_HASH=$bad" "KANADE_NATS_BACKEND_PASSWORD_HASH=$hb" "KANADE_NATS_BREAKGLASS_PASSWORD_HASH=$hc"; rc=$?
	[ "$rc" -ne 0 ] && [ "$before" = "$(snapshot)" ] && ! grep -qF -- "$bad" "$tmp/err"; check "malformed hash refused, nothing written, value not echoed: ${bad:0:12}" $?
done
run KANADE_NATS_AUTH_MODE=bogus; rc=$?
[ "$rc" -ne 0 ] && [ "$before" = "$(snapshot)" ]; check "an unknown mode is refused" $?

# 3. users: installed, recorded, hashes only in the broker's env file.
reset
users_env=(KANADE_NATS_AUTH_MODE=users "KANADE_NATS_AGENT_PASSWORD_HASH=$ha" "KANADE_NATS_BACKEND_PASSWORD_HASH=$hb" "KANADE_NATS_BREAKGLASS_PASSWORD_HASH=$hc")
run "${users_env[@]}"; rc=$?
check "users: exit 0" $rc
[ "$(cat "$modef")" = users ] && [ "$(mode_of "$modef")" = 600 ]; check "users: recorded, mode 0600" $?
[ "$(mode_of "$envf")" = 600 ]; check "users: nats.env is mode 0600" $?
grep -q '^KANADE_NATS_TOKEN=tok$' "$envf"; check "users: the token line is kept" $?
[ "$(grep -cE "^KANADE_NATS_[A-Z]+_PASSWORD_HASH='\"[\$]2a[\$]" "$envf")" -eq 3 ]; check "users: three quoted hashes in nats.env" $?
! grep -qE '^KANADE_NATS_(USER|PASSWORD)=' "$envf"; check "users: no plaintext pair or other credential in nats.env" $?
grep -qx 'include "nats-server.users.conf"' "$conf" && ! grep -q '^authorization' "$conf" && ! grep -q 'token:' "$conf"; check "users: main config includes the users file in place of the token block" $?
cmp -s "$usersf" "$tmp/bundle/etc/nats-server.users.conf"; check "users: the template is installed verbatim" $?
[ ! -e "$aclf" ]; check "users: default-off is not recorded as an explicit choice" $?
save_acl default || exit 1
# every other line of the main config is the shipped one
diff <(grep -v '^include "nats-server.users.conf"$' "$conf") <(sed '/^authorization {/,/^}/d' "$tmp/bundle/etc/nats-server.conf") >/dev/null; check "users: the rest of the main config is unchanged" $?
if [ -n "$(command -v nats-server)" ]; then
	# the env file read the way systemd hands it to the broker
	( set -a; . "$envf"; set +a; cd "$tmp/etc"; mkdir -p js
	  sed -e "s#/var/lib/kanade/nats/jetstream#$tmp/etc/js#" "$conf" > "$tmp/etc/parse.conf"
	  nats-server -t -c "$tmp/etc/parse.conf" ) >"$tmp/out" 2>&1
	check "users: a real nats-server parses the installed set with nats.env's values" $?
	rm -f "$tmp/etc/parse.conf"
fi

# 4. A plain re-run keeps users (the unconditional overwrite is gone).
snap="$(snapshot)"
run; rc=$?
[ "$rc" -eq 0 ] && grep -qx 'include "nats-server.users.conf"' "$conf" && [ "$(cat "$modef")" = users ]; check "re-run without the variable keeps users" $?
[ "$snap" = "$(snapshot)" ]; check "...and reuses the recorded hashes unchanged" $?
run KANADE_NATS_AUTH_MODE=users; rc=$?
[ "$rc" -eq 0 ] && [ "$snap" = "$(snapshot)" ]; check "users requested again without hashes reuses nats.env" $?

# Deployment artifact opt-in: one exact grant, independent of publisher trust.
enable=KANADE_NATS_PUBLISHER_TRUST_SYNC=enabled
disable=KANADE_NATS_PUBLISHER_TRUST_SYNC=disabled
denable=KANADE_NATS_DEPLOYMENT_ARTIFACTS=enabled
ddisable=KANADE_NATS_DEPLOYMENT_ARTIFACTS=disabled
bundled="$tmp/bundle/etc/nats-server.users.conf"
sed 's/# DEPLOYMENT_ARTIFACTS: //' "$bundled" > "$tmp/delivery.conf"
sed -e 's/# DEPLOYMENT_ARTIFACTS: //' -e 's/# PUBLISHER_TRUST_SYNC: //' "$bundled" > "$tmp/both.conf"
sed 's/# PUBLISHER_TRUST_SYNC: //' "$bundled" > "$tmp/trust-only.conf"
save_delivery default || exit 1
run "$denable"; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$daclf")" = enabled ] && [ "$(mode_of "$daclf")" = 600 ] && [ ! -e "$aclf" ]; check "delivery ACL: enable is recorded privately, alone" $?
cmp -s "$usersf" "$tmp/delivery.conf"; check "delivery ACL: only the one exact grant is uncommented" $?
save_delivery enabled || exit 1
snap="$(snapshot)"
run; rc=$?
[ "$rc" -eq 0 ] && [ "$snap" = "$(snapshot)" ]; check "delivery ACL: omitted on redeploy preserves enable" $?
save_delivery redeployed || exit 1
chmod 0644 "$daclf"
run; rc=$?
[ "$rc" -ne 0 ] && grep -q 'Unsafe deployment artifact ACL record' "$tmp/err"; check "delivery ACL: non-private record is refused" $?
chmod 0600 "$daclf"
run KANADE_NATS_AUTH_MODE=token; rc=$?
[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ] && grep -q 'KANADE_NATS_DEPLOYMENT_ARTIFACTS=disabled' "$tmp/err"; check "delivery ACL: token switch requires explicit disable" $?
run "$enable"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmp/both.conf"; check "delivery ACL: combines with the publisher trust opt-in" $?
run "$ddisable"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmp/trust-only.conf" && [ "$(cat "$aclf")" = enabled ] && [ "$(cat "$daclf")" = disabled ]; check "delivery ACL: disable leaves the publisher trust choice alone" $?
run "$disable" "$denable"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmp/delivery.conf"; check "delivery ACL: re-enable alone" $?
# Independence, the other direction: the publisher trust knob changes only
# its own two lines and its own record.
run "$enable"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmp/both.conf" && [ "$(cat "$daclf")" = enabled ]; check "independence: enabling publisher trust keeps the delivery grant" $?
run "$disable"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmp/delivery.conf" && [ "$(cat "$daclf")" = enabled ] && [ "$(cat "$aclf")" = disabled ]; check "independence: disabling publisher trust keeps the delivery grant" $?
run "$ddisable" INTERRUPT_AFTER_USERS_CONFIG=1; rc=$?
[ "$rc" -eq 73 ] && cmp -s "$usersf" "$bundled"; check "delivery ACL: interrupt after installing the disabled users config" $?
run; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$daclf")" = disabled ] && cmp -s "$usersf" "$bundled"; check "delivery ACL: redeploy after an interrupted disable must not restore the grant" $?
save_delivery disabled || exit 1
cp "$tmp/delivery.conf" "$usersf"
rm "$daclf"
snap="$(snapshot)"
run; rc=$?
[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ] && grep -q 'Unrecorded deployment artifact ACL' "$tmp/err"; check "delivery ACL: an unrecorded manual grant blocks migration" $?
run "$ddisable"; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$daclf")" = disabled ] && cmp -s "$usersf" "$bundled"; check "delivery ACL: explicit disable renders the default users ACL" $?
for bad in '' bogus; do
	snap="$(snapshot)"
	run "KANADE_NATS_DEPLOYMENT_ARTIFACTS=$bad"; rc=$?
	[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ]; check "delivery ACL: invalid input is rejected without changes ($bad)" $?
done
cp "$bundled" "$tmp/original.conf"
snap="$(snapshot)"
for mutation in missing duplicate misplaced uncommented; do
	case "$mutation" in
		missing) sed '/# DEPLOYMENT_ARTIFACTS: /d' "$tmp/original.conf" > "$bundled" ;;
		duplicate) sed '/# DEPLOYMENT_ARTIFACTS: /p' "$tmp/original.conf" > "$bundled" ;;
		uncommented) cp "$tmp/delivery.conf" "$bundled" ;;
		misplaced)
			awk '/# DEPLOYMENT_ARTIFACTS: / { grant = $0; next }
				/user: "breakglass"/ { glass = 1 }
				{ print } glass && /allow: \[/ { print grant; glass = 0 }' "$tmp/original.conf" > "$bundled"
			;;
	esac
	run "$denable"; rc=$?
	[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ] && grep -q 'deployment artifact grant' "$tmp/err"; check "delivery ACL: $mutation grant is rejected without changes" $?
done
cp "$tmp/original.conf" "$bundled"

# Publisher trust opt-in: the only diff is the two uncommented lines.
run "$enable"; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$aclf")" = enabled ] && [ "$(mode_of "$aclf")" = 600 ]; check "trust ACL: enable is recorded privately" $?
sed 's/# PUBLISHER_TRUST_SYNC: //' "$tmp/bundle/etc/nats-server.users.conf" > "$tmp/enabled.conf"
cmp -s "$usersf" "$tmp/enabled.conf"; check "trust ACL: only the two exact grants are uncommented" $?
save_acl enabled || exit 1
snap="$(snapshot)"
run; rc=$?
[ "$rc" -eq 0 ] && [ "$snap" = "$(snapshot)" ]; check "trust ACL: omitted on redeploy preserves enable" $?
save_acl redeployed || exit 1
chmod 0644 "$aclf"
run; rc=$?
[ "$rc" -ne 0 ] && grep -q 'Unsafe publisher trust ACL record' "$tmp/err"; check "trust ACL: non-private record is refused" $?
chmod 0600 "$aclf"
run KANADE_NATS_AUTH_MODE=token; rc=$?
[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ]; check "trust ACL: token switch requires explicit disable" $?
run "$disable" INTERRUPT_AFTER_USERS_CONFIG=1; rc=$?
[ "$rc" -eq 73 ] && cmp -s "$usersf" "$tmp/bundle/etc/nats-server.users.conf"; check "trust ACL: interrupt after installing the disabled users config" $?
run; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$aclf")" = disabled ] && cmp -s "$usersf" "$tmp/bundle/etc/nats-server.users.conf"; check "trust ACL: redeploy after an interrupted disable must not restore grants" $?
run "$enable"; rc=$?
check "trust ACL: re-enable before testing unrecorded manual grants" $rc
rm "$aclf"
snap="$(snapshot)"
run; rc=$?
[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ]; check "trust ACL: unrecorded manual grants block migration" $?
run "$disable"; rc=$?
[ "$rc" -eq 0 ] && [ "$(cat "$aclf")" = disabled ] && cmp -s "$usersf" "$tmp/bundle/etc/nats-server.users.conf"; check "trust ACL: explicit disable renders the default users ACL" $?
save_acl disabled || exit 1
snap="$(snapshot)"
for bad in '' bogus; do
	run "KANADE_NATS_PUBLISHER_TRUST_SYNC=$bad"; rc=$?
	[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ]; check "trust ACL: invalid input is rejected without changes ($bad)" $?
done
printf 'enabled\n\n' > "$aclf"
bad_snap="$(snapshot)"
run "$disable"; rc=$?
[ "$rc" -ne 0 ] && [ "$bad_snap" = "$(snapshot)" ]; check "trust ACL: malformed record is rejected even with an override" $?
printf 'disabled\n' > "$aclf"
tmpl="$tmp/bundle/etc/nats-server.users.conf"
cp "$tmpl" "$tmp/original.conf"
for mutation in missing duplicate misplaced; do
	case "$mutation" in
		missing) sed '/# PUBLISHER_TRUST_SYNC: .*STREAM.INFO/d' "$tmp/original.conf" > "$tmpl" ;;
		duplicate) sed '/# PUBLISHER_TRUST_SYNC: .*STREAM.INFO/p' "$tmp/original.conf" > "$tmpl" ;;
		misplaced)
			awk '/# PUBLISHER_TRUST_SYNC: .*STREAM.INFO/ { grant = $0; next }
				/user: "breakglass"/ { glass = 1 }
				{ print } glass && /allow: \[/ { print grant; glass = 0 }' "$tmp/original.conf" > "$tmpl"
			;;
	esac
	run "$enable"; rc=$?
	[ "$rc" -ne 0 ] && [ "$snap" = "$(snapshot)" ]; check "trust ACL: $mutation grant is rejected without changes" $?
done
cp "$tmp/original.conf" "$tmpl"
run "$enable"; rc=$?
check "trust ACL: explicitly re-enable before token switch" $rc

# 5. Back to token.
run KANADE_NATS_AUTH_MODE=token "$disable"; rc=$?
check "revert: exit 0" $rc
cmp -s "$conf" "$tmp/bundle/etc/nats-server.conf"; check "revert: the token config is restored byte for byte" $?
[ "$(cat "$envf")" = "KANADE_NATS_TOKEN=tok" ] && [ "$(mode_of "$envf")" = 600 ]; check "revert: hashes removed, token kept, still 0600" $?
[ ! -e "$usersf" ] && [ "$(cat "$modef")" = token ]; check "revert: users file gone, token recorded" $?
run; rc=$?
cmp -s "$conf" "$tmp/bundle/etc/nats-server.conf" && [ "$(cat "$modef")" = token ]; check "re-run after the revert stays on token" $?
run "$enable"; rc=$?
[ "$rc" -ne 0 ] && [ "$(cat "$aclf")" = disabled ]; check "trust ACL: cannot enable in token mode" $?
run "$denable"; rc=$?
[ "$rc" -ne 0 ] && [ "$(cat "$daclf")" = disabled ] && grep -q 'Deployment artifact ACL requires users mode' "$tmp/err"; check "delivery ACL: cannot enable in token mode" $?
run "${users_env[@]}"; rc=$?
[ "$rc" -eq 0 ] && cmp -s "$usersf" "$tmpl"; check "trust ACL: returning to users does not resurrect grants" $?

# 6. The hash helper: only the hash on stdout, the password in the child's
#    environment rather than its argument list, a mismatch refused.
helper="$repo/scripts/ops/nats-password-hash.sh"
mkdir -p "$tmp/stub"
cat > "$tmp/stub/nats" <<STUB
#!/bin/sh
printf '%s\n' "\$*" > "$tmp/stub/argv"
[ -n "\${PASSWORD:-}" ] || exit 1
printf '%s\n' '$ha'
STUB
chmod +x "$tmp/stub/nats"
out="$(printf 'a-long-password-1\na-long-password-1\n' | PATH="$tmp/stub:$PATH" bash "$helper" 2>"$tmp/err")"; rc=$?
[ "$rc" -eq 0 ] && [ "$out" = "$ha" ]; check "helper prints only the hash" $?
! grep -qF 'a-long-password-1' "$tmp/stub/argv" "$tmp/err"; check "helper: the password is not on the command line or in the output" $?
# Low cost warns about obvious weakness, while keeping stdout hash-only.
check_hash() { # password, optional cost, expected warning, forwarded cost
	local password="$1" cost_arg="$2" warn="$3" forwarded="$4" rc out
	if [ -n "$cost_arg" ]; then
		out="$(printf '%s\n%s\n' "$password" "$password" | PATH="$tmp/stub:$PATH" bash "$helper" "$cost_arg" 2>"$tmp/err")"; rc=$?
	else
		out="$(printf '%s\n%s\n' "$password" "$password" | PATH="$tmp/stub:$PATH" bash "$helper" 2>"$tmp/err")"; rc=$?
	fi
	[ "$rc" -eq 0 ] && [ "$out" = "$ha" ]; check "hash helper succeeds with hash-only stdout ($forwarded)" $?
	[ "$(cat "$tmp/stub/argv")" = "server passwd --cost $forwarded" ]; check "hash helper forwards cost $forwarded" $?
	if [ "$warn" -eq 1 ]; then
		grep -q 'low bcrypt cost is only appropriate for long random passwords' "$tmp/err" && grep -q 'openssl rand -base64 36' "$tmp/err"
	else
		! grep -q 'warning:' "$tmp/err"
	fi
	check "hash helper expected warning=$warn ($forwarded)" $?
	! grep -qF "$password" "$tmp/err" "$tmp/stub/argv"; check 'hash helper never exposes plaintext' $?
}
check_hash 'short-pass-1' '' 1 8
check_hash 'abcdefghijklmnopqrstuvwxyzABCDEF' 8 1 8
check_hash '12345678901234567890123456789012' 9 1 9
for word in PASSWORD QwErTy letmein welcome admin kanade; do
	check_hash "7xZ2mR9vK4sT8pL3nB6cD1fH5$word" 8 1 8
done
check_hash '7xZ2mR9vK4sT8pL3nB6cD1fH5qJ0aW9u' '' 0 8
check_hash '7xZ2mR9vK4sT8pL3nB6cD1fH5qJ0aW9u' 9 0 9
check_hash 'short-pass-1' 10 0 10
check_hash 'short-pass-1' 11 0 11
check_hash 'short-pass-1' 08 1 08
printf 'a-long-password-1\nsomething-else-1\n' | PATH="$tmp/stub:$PATH" bash "$helper" >/dev/null 2>&1; rc=$?
[ "$rc" -ne 0 ]; check "helper refuses a mismatched confirmation" $?
printf 'a-long-password-1\na-long-password-1\n' | PATH="/usr/bin:/bin" bash "$helper" >/dev/null 2>"$tmp/err"; rc=$?
[ "$rc" -ne 0 ] && grep -q natscli "$tmp/err"; check "helper without the nats CLI says where to get it" $?

[ "$fail" -eq 0 ] || { echo "$fail check(s) failed"; exit 1; }
echo "all checks passed"
