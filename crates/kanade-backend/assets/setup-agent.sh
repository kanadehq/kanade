#!/usr/bin/env bash
# Install a kanade AGENT as a systemd service FROM A LOCAL BUNDLE — no
# network access required (closed-network friendly). Assemble the bundle
# on a machine with internet using bundle-agent.sh (or bundle-agent.ps1),
# copy it to the target, extract, then run this from the bundle root:
#
#   # Co-located with a backend on the same box (reuses its NATS token):
#   sudo bash ./setup-agent.sh
#
#   # Standalone agent box talking to a remote broker:
#   sudo KANADE_NATS_URL=wss://nats.kanade.example.com \
#        KANADE_NATS_TOKEN=<the deployment's token> bash ./setup-agent.sh
#
#   # Per-role NATS user (optional), both or neither, kept beside the token.
#   # Re-running without them leaves an installed pair alone. The broker is
#   # not switched to users by this:
#   sudo KANADE_NATS_USER=<agent-user> KANADE_NATS_PASSWORD=<agent-password> \
#        bash ./setup-agent.sh
#
#   # Command signing (optional): trust the backend's signing key, and refuse
#   # commands that do not verify against it:
#   sudo KANADE_COMMAND_KEYS='[{"kid":"backend-1","public_key":"<base64>"}]' \
#        KANADE_REQUIRE_SIGNED_COMMANDS=1 bash ./setup-agent.sh
#
# Invoke via `bash ./setup-agent.sh` (not `./setup-agent.sh`): a
# Windows-built bundle's tar may not carry the exec bit, so a bare
# `./setup-agent.sh` fails with "command not found".
#
# This mirrors the Windows model and setup.sh: CI/build produces the
# artifacts, the target only installs them — it never builds or fetches.
#
# Idempotent: re-running keeps an existing /etc/kanade/agent.env (so the
# token is stable), overwrites the binary + config + unit, and RESTARTS
# the service so a re-deploy actually swaps the running binary.
set -euo pipefail

repair_broker=0
broker_editor_available=1
case "$#:$*" in
	0:) ;;
	1:--repair-broker) repair_broker=1 ;;
	1:--repair-broker-unavailable) repair_broker=1; broker_editor_available=0 ;;
	*) echo "usage: bash setup-agent.sh [--repair-broker|--repair-broker-unavailable]" >&2; exit 1 ;;
esac

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

# The bundle root is this script's directory. Everything is installed
# from here; nothing is downloaded.
bundle="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "==> Verifying bundle contents"
for f in bin/kanade-agent etc/agent.toml systemd/kanade-agent.service; do
	[ -e "$bundle/$f" ] || { echo "bundle is missing $f — rebuild it with bundle-agent.sh" >&2; exit 1; }
done

# Per-role NATS user (optional): KANADE_NATS_USER + KANADE_NATS_PASSWORD, both
# or neither. It sits beside the token, never instead of it -- the client
# chooses between them -- and it is this agent's own credential: there is
# deliberately no shared user, so nothing here reads or writes another role's.
# Nothing in this script switches the broker from the token to users.
#
# Validated before anything on the box is changed, so a half pair fails the run
# with the old install still in place. Messages name the variables, never the
# values.
# >>> nats-user
agent_env=/etc/kanade/agent.env
nats_user="${KANADE_NATS_USER:-}"
nats_pass="${KANADE_NATS_PASSWORD:-}"
nats_user_lines=""
# systemd parses EnvironmentFile values itself, so a raw `'`, `"` or `\` in a
# password would be read as quoting. Written inside double quotes, only the
# four characters `\ " $` and the backtick are special, so those are
# backslash-escaped; everything else (spaces, single quotes) stays literal.
env_quote() {
	printf '%s' "$1" | sed -e 's/[\\"$`]/\\&/g'
}
prepare_nats_user() {
	if [ -z "$nats_user" ] && [ -z "$nats_pass" ]; then
		# No new pair: carry an existing one over verbatim, because the env
		# file is rewritten whole below and must not lose a credential just
		# because this run did not repeat it.
		[ ! -f "$agent_env" ] || nats_user_lines="$(grep -E '^KANADE_NATS_(USER|PASSWORD)=' "$agent_env" || true)"
		return 0
	fi
	if [ -z "$nats_user" ] || [ -z "$nats_pass" ]; then
		echo "KANADE_NATS_USER and KANADE_NATS_PASSWORD must be set together (or neither) — nothing was changed" >&2
		exit 1
	fi
	case "$nats_user$nats_pass" in
		*$'\n'*|*$'\r'*) echo "KANADE_NATS_USER / KANADE_NATS_PASSWORD must not contain a line break — nothing was changed" >&2; exit 1 ;;
	esac
	nats_user_lines="KANADE_NATS_USER=\"$(env_quote "$nats_user")\"
KANADE_NATS_PASSWORD=\"$(env_quote "$nats_pass")\""
}
# <<< nats-user

agent_config=/etc/kanade/agent.toml
keys_file=/etc/kanade/command-keys.json
enforce_file=/etc/kanade/require-signed-commands
unit=kanade-agent.service

repair_error() {
	printf 'Cannot repair the installed agent broker: %s.\n' "$1" >&2
	exit 1
}

root_controlled() {
	local metadata mode
	[ ! -L "$1" ] && metadata="$(stat -c '%u %a' -- "$1")" || return 1
	[[ "$metadata" =~ ^0\ ([0-7]{3,4})$ ]] || return 1
	mode="${BASH_REMATCH[1]}"
	(( (8#$mode & 022) == 0 ))
}

repair_credentials_match() {
	local LC_ALL=C token="${KANADE_NATS_TOKEN:-}"
	# For the unquoted token emitted by this installer, systemd interprets
	# backslashes and quotes at the beginning, and trims edge whitespace.
	# Refuse ambiguous values rather than comparing their raw spelling.
	case "$token" in
		''|[[:space:]]*|*[[:space:]]|*[![:print:]]*|"'"*|'"'*|*'\'*) return 1 ;;
	esac
	case "$nats_user$nats_pass" in *[![:print:]]*) return 1 ;; esac
	{ [ -n "$nats_user" ] && [ -n "$nats_pass" ]; } ||
		{ [ -z "$nats_user" ] && [ -z "$nats_pass" ]; } || return 1
	[ -f "$agent_env" ] && [ "$(stat -c '%u %a' -- "$agent_env")" = '0 600' ] &&
		root_controlled "$agent_env" || return 1
	# Exact canonical serialization excludes extra assignments, duplicates,
	# continuations and hidden bytes without sourcing a secret file.
	cmp -s "$agent_env" <(
		printf 'KANADE_NATS_TOKEN=%s\n' "$token"
		if [ -n "$nats_user" ]; then
			printf 'KANADE_NATS_USER="%s"\nKANADE_NATS_PASSWORD="%s"\n' \
				"$(env_quote "$nats_user")" "$(env_quote "$nats_pass")"
		fi
	)
}

repair_unit_matches() {
	local settings manager_env property
	root_controlled /etc/systemd/system &&
		cmp -s "/etc/systemd/system/$unit" "$bundle/systemd/$unit" &&
		root_controlled "/etc/systemd/system/$unit" || return 1
	settings="$(systemctl show --all \
		-p FragmentPath -p NeedDaemonReload -p DropInPaths -p Environment \
		-p EnvironmentFiles -p PassEnvironment -p UnsetEnvironment -p ExecStartEx \
		"$unit" 2>/dev/null)" || return 1
	settings=$'\n'"$settings"$'\n'
	for property in "FragmentPath=/etc/systemd/system/$unit" NeedDaemonReload=no \
		'DropInPaths=' 'PassEnvironment=' 'UnsetEnvironment=' \
		"Environment=KANADE_AGENT_CONFIG=$agent_config KANADE_AGENT_DATA_DIR=/var/lib/kanade-agent" \
		"EnvironmentFiles=$agent_env (ignore_errors=no)"; do
		[[ "$settings" == *$'\n'"$property"$'\n'* ]] || return 1
	done
	[[ "$settings" == *$'\nExecStartEx={ path=/usr/local/bin/kanade-agent ; argv[]=/usr/local/bin/kanade-agent ; flags= ; '* ]] ||
		return 1
	# In particular, a manager credential must not supply an absent pair.
	manager_env="$(systemctl show-environment 2>/dev/null)" || return 1
	while IFS= read -r property; do
		case "$property" in ''|LANG=*|LANGUAGE=*|LC_*=*|PATH=*) ;; *) return 1 ;; esac
	done <<< "$manager_env"
}

repair_signing_matches() {
	if [ -n "${KANADE_COMMAND_KEYS:-}" ] || [ "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" = 1 ]; then
		[ -f "$keys_file" ] && root_controlled "$keys_file" &&
			"$bundle/bin/kanade-agent" --check-command-keys "$keys_file" >/dev/null 2>&1 || return 1
	fi
	if [ -n "${KANADE_COMMAND_KEYS:-}" ]; then
		cmp -s "$keys_file" <(printf '%s\n' "$KANADE_COMMAND_KEYS") || return 1
	fi
	case "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" in
		'') ;;
		0) [ ! -e "$enforce_file" ] && [ ! -L "$enforce_file" ] || return 1 ;;
		1) [ -f "$enforce_file" ] && root_controlled "$enforce_file" &&
			cmp -s "$enforce_file" <(printf '1\n') || return 1 ;;
		*) return 1 ;;
	esac
}

repair_installed_agent() {
	[ -z "${KANADE_NATS_URL:-}" ] ||
		repair_error "use the managed bundle's broker address, not KANADE_NATS_URL"
	[ -d /etc/kanade ] && root_controlled /etc/kanade &&
		[ -f "$agent_config" ] && root_controlled "$agent_config" &&
		root_controlled /usr/local && root_controlled /usr/local/bin &&
		[ -f /usr/local/bin/kanade-agent ] && [ -x /usr/local/bin/kanade-agent ] &&
		root_controlled /usr/local/bin/kanade-agent &&
		repair_unit_matches || repair_error "the installed systemd service is not canonical"
	repair_credentials_match || repair_error "the explicitly provisioned credentials do not match the installed credentials"
	# Inspect help without contacting the broker or using the service credentials.
	local installed_help
	installed_help="$(env -i LC_ALL=C /usr/local/bin/kanade-agent --help 2>/dev/null)" &&
		grep -Eq '^[[:space:]]+--check-connection([[:space:]]|$)' <<< "$installed_help" ||
		repair_error "the installed agent cannot run the connection check; upgrade it using your normal deployment procedure before retrying"
	[ -x "$bundle/bin/kanade-agent" ] || repair_error "the bundled editor is not executable"
	repair_signing_matches || repair_error "the requested command-signing policy does not match the installed policy"

	echo "==> Repairing only the installed broker address"
	printf 'placement\n' >> "$bundle/install-stage" 2>/dev/null || true
	env -i "$bundle/bin/kanade-agent" --config "$agent_config" \
		--install-broker-from "$bundle/etc/agent.toml" >/dev/null 2>&1 ||
		repair_error "the bundled editor did not accept the installed and requested broker addresses"
	echo "==> Enabling and restarting the installed agent"
	printf 'service_start\n' >> "$bundle/install-stage" 2>/dev/null || true
	systemctl enable "$unit"
	systemctl restart "$unit"
}

finish_install() {
	local check_code=0 check_output check_kind diagnostic
	echo "==> Checking the installed agent's broker connection"
	printf 'connection_check\n' >> "$bundle/install-stage" 2>/dev/null || true
	# Let systemd read the same EnvironmentFile as the installed service.
	# No secret is passed via argv or evaluated by the shell.
	check_output=$(systemd-run --quiet --wait --pipe --service-type=exec \
		--property="Environment=KANADE_NATS_TOKEN= KANADE_NATS_USER= KANADE_NATS_PASSWORD=" \
		--property="EnvironmentFile=$agent_env" \
		/usr/local/bin/kanade-agent --check-connection --config "$agent_config" \
		2>&1) || check_code=$?
	if [ "$check_code" -ne 0 ]; then
		case "$check_code" in
			3) check_kind=configuration_error ;;
			4) check_kind=authentication_failed ;;
			*) check_kind=connection_failed ;;
		esac
		diagnostic=$(printf '%s\n' "$check_output" |
			sed -nE 's/^install-diagnostic: (invalid_agent_config|invalid_broker_address|credential_configuration|broker_auth_rejected|broker_loopback|broker_timeout|broker_dns|broker_connection_refused|broker_tls|broker_transport|broker_protocol)$/\1/p' |
			head -n 1)
		printf '%s\n' "${diagnostic:-check_no_diagnostic}" > "$bundle/install-diagnostic" 2>/dev/null || true
		printf '%s\n' "$check_kind" > "$bundle/install-error-kind" 2>/dev/null || true
		printf 'Agent connection check failed: %s.\n' "$check_kind" >&2
		exit "$check_code"
	fi
	echo "    authenticated broker connection succeeded (not backend registration)"
	echo
	echo "==> Done. Checks:"
	echo "    systemctl status kanade-agent"
	echo "    journalctl -u kanade-agent -f"
	echo "    # the agent should appear in the SPA fleet as this host's name"
}

# Hold the same inode across bundles and standalone setups. The kernel
# releases the lock when its last descriptor closes, even after SIGKILL.
saved_umask="$(umask)"
umask 077
exec 7>>/var/run/kanade-agent-setup.flock
umask "$saved_umask"
if ! flock -n 7; then
	echo "Could not lock agent setup. Retry after the other installer exits." >&2
	exit 1
fi
keys_stage=""
trap 'if [ -n "$keys_stage" ]; then rm -f "$keys_stage"; fi' EXIT
trap 'exit 1' HUP INT TERM

if [ "$repair_broker" -eq 1 ]; then
	load_state="$(systemctl show --property=LoadState --value "$unit" 2>/dev/null)" ||
		[ "$load_state" = not-found ] || repair_error "could not determine whether a systemd service is installed"
	[ -n "$load_state" ] || repair_error "systemd returned no service load state"
	if [ "$load_state" != not-found ] || [ -e "/etc/systemd/system/$unit" ] || [ -L "/etc/systemd/system/$unit" ]; then
		[ "$broker_editor_available" -eq 1 ] ||
			repair_error "this bundle has no broker editor; publish a newer agent and generate a new installer"
		unset KANADE_INSTALL_FRESH_USER KANADE_INSTALL_FRESH_PASSWORD KANADE_INSTALL_FRESH_URL
		unset KANADE_INSTALL_FRESH_TOKEN KANADE_INSTALL_FRESH_COMMAND_KEYS KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS
		repair_installed_agent
		finish_install
		exit 0
	fi
	# Only a fresh install may fall back to caller settings not embedded in the bundle.
	if [ -n "${KANADE_INSTALL_FRESH_TOKEN:-}" ]; then
		export KANADE_NATS_TOKEN="$KANADE_INSTALL_FRESH_TOKEN"
	fi
	if [ -n "${KANADE_INSTALL_FRESH_USER:-}${KANADE_INSTALL_FRESH_PASSWORD:-}" ]; then
		nats_user="${KANADE_INSTALL_FRESH_USER:-}"
		nats_pass="${KANADE_INSTALL_FRESH_PASSWORD:-}"
	fi
	if [ -n "${KANADE_INSTALL_FRESH_URL:-}" ]; then
		export KANADE_NATS_URL="$KANADE_INSTALL_FRESH_URL"
	fi
	if [ -n "${KANADE_INSTALL_FRESH_COMMAND_KEYS:-}" ]; then
		export KANADE_COMMAND_KEYS="$KANADE_INSTALL_FRESH_COMMAND_KEYS"
	fi
	if [ -n "${KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS:-}" ]; then
		export KANADE_REQUIRE_SIGNED_COMMANDS="$KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS"
	fi
	unset KANADE_INSTALL_FRESH_USER KANADE_INSTALL_FRESH_PASSWORD KANADE_INSTALL_FRESH_URL
	unset KANADE_INSTALL_FRESH_TOKEN KANADE_INSTALL_FRESH_COMMAND_KEYS KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS
fi

prepare_nats_user

# Command-signing keyring + enforcement (optional). Validated here, before
# anything on the box is stopped or changed, so a bad ring fails the run with
# the old agent still in place.
#
#   KANADE_COMMAND_KEYS                 JSON array of {kid, public_key[, label,
#                                       max_age_secs, audit_every_use]}; replaces
#                                       the host's keyring. Unset keeps the
#                                       existing one.
#   KANADE_REQUIRE_SIGNED_COMMANDS      1 = refuse unsigned/unverified commands
#                                       (needs a non-empty keyring), 0 = stop
#                                       enforcing, unset = keep as is.
#
# Both land in root-only 0600 files the agent reads (command-keys.json and
# require-signed-commands) — local config, deliberately not something a NATS
# message or the agent_config KV can change.
case "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" in
	""|0|1) ;;
	*) echo "KANADE_REQUIRE_SIGNED_COMMANDS must be 1 (enforce), 0 (stop enforcing) or unset (keep the current setting)" >&2; exit 1 ;;
esac
# Validation is the agent's own parser (same strict rules it applies at run
# time, plus the deploy-agent.ps1 checks: JSON array, non-empty, string kid +
# public_key on every entry, no duplicate kid) so nothing can be accepted here
# that the agent would then reject, and no jq is needed.
#
# Run the bundled binary in place when it is executable, so a noexec temp
# directory is never in the way; otherwise from a private executable copy, so a
# bundle extracted from a tar that lost the exec bit still validates. Exit 3 is
# "ring rejected"; any other failure means the checker itself could not run (an
# older agent without the flag, a binary for another architecture, or no place
# to exec from), which is reported as that rather than as a bad ring.
check_keys() {
	if [ -x "$bundle/bin/kanade-agent" ]; then
		"$bundle/bin/kanade-agent" --check-command-keys "$1"
		return $?
	fi
	_chk="$(umask 077; mktemp "${TMPDIR:-/tmp}/kanade-agent-check.XXXXXX")"
	_rc=0
	{ cp "$bundle/bin/kanade-agent" "$_chk" && chmod 0700 "$_chk" && "$_chk" --check-command-keys "$1"; } || _rc=$?
	rm -f "$_chk"
	return "$_rc"
}
check_failed() {
	if [ "$1" -eq 3 ]; then
		echo "$2 rejected — nothing was changed" >&2
	else
		echo "could not run the bundled agent's keyring check (exit $1): its kanade-agent is probably older than this script or built for another architecture — rebuild the bundle, or make bin/kanade-agent executable and re-run. Nothing was changed" >&2
	fi
	exit 1
}
if [ -n "${KANADE_COMMAND_KEYS:-}" ]; then
	keys_stage="$(umask 077; mktemp "${TMPDIR:-/tmp}/kanade-command-keys.XXXXXX")"
	printf '%s\n' "$KANADE_COMMAND_KEYS" > "$keys_stage"
	keys_kids="$(check_keys "$keys_stage")" || check_failed "$?" "KANADE_COMMAND_KEYS"
elif [ -f "$keys_file" ] && [ "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" = "1" ]; then
	check_keys "$keys_file" >/dev/null || check_failed "$?" "the existing $keys_file (pass KANADE_COMMAND_KEYS to replace it)"
fi
if [ "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" = "1" ] && [ -z "$keys_stage" ] && [ ! -f "$keys_file" ]; then
	echo "KANADE_REQUIRE_SIGNED_COMMANDS=1 but this host has no keyring (and none was passed). Enforcing with an empty ring refuses commands, so pass KANADE_COMMAND_KEYS too." >&2
	exit 1
fi

echo "==> Creating user and directories"
# Reuse the `kanade` service user if a backend already made it; the agent
# itself runs as root (see the unit), but the data/log dirs are owned by
# kanade for parity with the backend's layout.
id -u kanade >/dev/null 2>&1 || useradd --system --home /var/lib/kanade --shell /usr/sbin/nologin kanade
printf 'placement\n' >> "$bundle/install-stage" 2>/dev/null || true
install -d -o kanade -g kanade /var/log/kanade
# /etc/kanade is root-owned: the keyring and enforcement files in it are the
# agent's trust root, and a directory the shared `kanade` account owns would
# let it delete or replace them (renaming needs directory write, not file
# write). A redeploy also puts this back if an earlier install left it
# kanade-owned.
install -d -o root -g root -m 0755 /etc/kanade
# The agent runs as root; keep its data dir root-owned (0700) so the
# shared, lower-privileged `kanade` account can't read or tamper with
# agent state.
install -d -o root -g root -m 0700 /var/lib/kanade-agent

echo "==> Installing agent binary (from bundle, offline)"
install -m 0755 "$bundle/bin/kanade-agent" /usr/local/bin/kanade-agent

echo "==> Agent config (/etc/kanade/agent.toml)"
# agent.toml templates its Linux paths via teravars is_windows() at
# startup and defaults to nats://127.0.0.1:4222 (co-located broker).
#
# Preserve an existing deployment's broker across a redeploy: capture the
# current nats_url BEFORE overwriting, so a standalone agent (deployed
# once with KANADE_NATS_URL) doesn't silently revert to the bundle's
# localhost default when re-run without it. An explicit KANADE_NATS_URL
# still wins.
prev_url=""
[ -f /etc/kanade/agent.toml ] && \
	prev_url="$(sed -n "s/^ *nats_url *= *['\"]\\(.*\\)['\"].*/\\1/p" /etc/kanade/agent.toml | head -n1)"
# Root-owned (not the shared `kanade` user): the agent runs as root, so a
# config the lower-privileged backend account could rewrite would let it
# redirect the root agent to an attacker-controlled broker.
install -o root -g root -m 0644 "$bundle/etc/agent.toml" /etc/kanade/agent.toml
url="${KANADE_NATS_URL:-$prev_url}"
if [ -n "$url" ]; then
	# Reject characters that would break the TOML single-quoted literal or
	# be mangled by awk's -v backslash processing.
	case "$url" in
		*"'"*) echo "KANADE_NATS_URL must not contain a single quote" >&2; exit 1 ;;
		*'"'*) echo "KANADE_NATS_URL must not contain a double quote" >&2; exit 1 ;;
		*'\'*) echo "KANADE_NATS_URL must not contain a backslash" >&2; exit 1 ;;
	esac
	# awk with -v (not `sed s///`): the URL is passed as data, so `&` (from
	# query params) and `|` are never treated as replacement
	# metacharacters. `cat >` back into the file keeps its root:root 0644.
	tmpf="$(mktemp)"
	awk -v url="$url" -v q="'" '
		$0 ~ /^[[:space:]]*nats_url[[:space:]]*=/ { print "nats_url = " q url q; next }
		{ print }
	' /etc/kanade/agent.toml > "$tmpf" && cat "$tmpf" > /etc/kanade/agent.toml
	rm -f "$tmpf"
	echo "    nats_url -> ${url}"
fi

echo "==> Token and NATS user (/etc/kanade/agent.env — root-only)"
# Resolve the NATS token, in priority order:
#   1. an explicit KANADE_NATS_TOKEN (standalone / override)
#   2. an existing /etc/kanade/nats.env from a co-located backend
#   3. an already-installed /etc/kanade/agent.env (idempotent re-run)
# Anything else is a hard error — never fall back to a dev/placeholder
# token (#1172 floor).
if [ -n "${KANADE_NATS_TOKEN:-}" ]; then
	token="$KANADE_NATS_TOKEN"
elif [ -f /etc/kanade/nats.env ]; then
	token="$(sed -n 's/^KANADE_NATS_TOKEN=//p' /etc/kanade/nats.env | head -n1)"
	echo "    reusing the co-located backend's token from /etc/kanade/nats.env"
elif [ -f /etc/kanade/agent.env ]; then
	token="$(sed -n 's/^KANADE_NATS_TOKEN=//p' /etc/kanade/agent.env | head -n1)"
	echo "    keeping the existing /etc/kanade/agent.env token"
else
	echo "no NATS token: set KANADE_NATS_TOKEN=... (or run on a box that already has /etc/kanade/nats.env)" >&2
	exit 1
fi
[ -n "$token" ] || { echo "resolved an empty NATS token — aborting" >&2; exit 1; }
umask 077
{
	printf 'KANADE_NATS_TOKEN=%s\n' "$token"
	[ -z "$nats_user_lines" ] || printf '%s\n' "$nats_user_lines"
} > /etc/kanade/agent.env
# Root-owned, not the shared `kanade` account — a compromised backend
# process must not be able to read the root agent's token file.
chown root:root /etc/kanade/agent.env
chmod 0600 /etc/kanade/agent.env

echo "==> Command-signing keyring (root-only)"
# Write to a temp file beside the target, fix owner/mode, then rename: the
# agent re-reads these while running, and a rename means it never sees a
# half-written ring (which it would reject and keep its old one, but there is
# no reason to offer it the chance).
put_root_file() {
	_tmp="$(umask 077; mktemp /etc/kanade/.kanade-cfg.XXXXXX)"
	cat "$1" > "$_tmp"
	chown root:root "$_tmp"
	chmod 0600 "$_tmp"
	mv -f "$_tmp" "$2"
}
if [ -n "$keys_stage" ]; then
	put_root_file "$keys_stage" "$keys_file"
	echo "    $keys_file provisioned, kids: $keys_kids"
elif [ -f "$keys_file" ]; then
	echo "    keeping the existing $keys_file"
else
	echo "    none provisioned (pass KANADE_COMMAND_KEYS to enable signature verification)"
fi
case "${KANADE_REQUIRE_SIGNED_COMMANDS:-}" in
	1)
		_one="$(umask 077; mktemp "${TMPDIR:-/tmp}/kanade-enforce.XXXXXX")"
		echo 1 > "$_one"
		put_root_file "$_one" "$enforce_file"
		rm -f "$_one"
		echo "    enforcing: unsigned/unverified commands will be refused"
		;;
	0)
		rm -f "$enforce_file"
		echo "    enforcement off"
		;;
esac

echo "==> systemd unit (from bundle)"
install -m 0644 "$bundle/systemd/kanade-agent.service" /etc/systemd/system/kanade-agent.service

echo "==> Enabling + (re)starting the agent"
printf 'service_start\n' >> "$bundle/install-stage" 2>/dev/null || true
systemctl daemon-reload
systemctl enable kanade-agent.service
# `restart` (not `enable --now`): on a re-deploy the unit is already
# running with the OLD binary, and `enable --now` would leave it running.
# restart swaps to the just-installed binary (and starts it if stopped).
systemctl restart kanade-agent.service
finish_install
