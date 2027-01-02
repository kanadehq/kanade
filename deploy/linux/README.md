# kanade — Linux (ARM64) production-like deployment

Stands up the backend + NATS + Caddy on a single Ubuntu ARM64 VM
(e.g. Oracle Cloud **Always Free** Ampere), internet-exposed behind
Caddy's automatic HTTPS. This is the "one company = one deployment"
shape from #1172, used here as a production-like validation environment.

## Model: collect artifacts, then install — the target never builds or fetches

This mirrors the Windows model (CI produces artifacts → the target only
installs them) and works in **closed networks**: you assemble a
self-contained bundle on a machine that *has* internet, copy it to the
server, and install entirely from local files. The deployment server needs
**no external access** — no `apt`, no `curl`, no toolchain.

```
[build/staging box, has internet]          [server, closed network]
  bundle.sh  ──assembles──▶  tarball  ──scp──▶  tar -xzf ; sudo ./setup.sh
   ├─ backend  (prebuilt aarch64 artifact)
   ├─ nats-server (aarch64, checksum-verified)
   └─ caddy       (aarch64, checksum-verified)
```

The backend already targets Linux: `default_paths.rs` resolves
`/etc/kanade`, `/var/lib/kanade`, `/var/log/kanade`; the Windows SCM
module is `#[cfg]`-gated off; the registry secret reader is a
`None`-returning stub off Windows, so every secret falls back to an env
var. CI builds + tests it on `ubuntu-latest` every PR. The scripts provide the deployment path below; CI compilation alone does not
prove acceptance on a particular distribution or host.

## Layout

| File | Where it runs | Role |
| --- | --- | --- |
| `bundle.sh` | build/staging box, **Linux/mac** (internet) | Collect backend + nats-server + caddy + configs into one offline tarball |
| `bundle.ps1` | build/staging box, **Windows** (internet) | Same, PowerShell-native — no Git Bash needed |
| `setup.sh` | server (offline) | Install everything from the bundle; generate secrets; enable services |
| `build-aarch64.sh` | build box (interim) | Optional local aarch64 backend build |
| `nats-server.conf` | — | NATS: localhost `:4222` for the backend + localhost WS `:8443` for agents behind Caddy; token from env; JetStream under `/var/lib/kanade` |
| `Caddyfile` | — | `:443` auto-HTTPS → backend; `nats.<domain>` → NATS WebSocket |
| `systemd/*.service` | — | backend / nats-server / caddy units; `Restart=on-failure` replicates the Windows self-restart |

## Getting the backend binary

GitHub Releases build backend and agent artifacts for both
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
The supported CPU floors and release verification procedure are defined in
[CPU requirements](../../README.md#cpu-requirements). Build from the repository
root so Cargo applies `.cargo/config.toml` to Rust and native dependencies.

Use `build-release.sh` / `build-release.ps1` below to collect them, or build
locally on an ARM64 build host:

```bash
./deploy/linux/build-aarch64.sh          # SPA + backend → target/release/kanade-backend
```

Pass either the downloaded backend binary or the locally built binary to
`bundle.sh --backend` for manual assembly.

## Quick path: one command (symmetric with the Windows `build-release.ps1`)

`build-release.sh` (and its Windows twin `build-release.ps1`) is the
role-parameterized collector — the counterpart of the Windows
`scripts/build-release.ps1`. It downloads the kanade role binaries from
Releases for the target arch and packs a bundle per role, in one call:

```bash
# Both roles, version from Cargo.toml, arch from `uname -m`:
./deploy/linux/build-release.sh
# → dist/kanade-linux-<arch>-bundle.tar.gz  (backend + nats + caddy)
#   dist/kanade-linux-agent-bundle.tar.gz   (agent)

# Pin a version / target an x86_64 box / one role:
./deploy/linux/build-release.sh --roles backend --version 0.44.35 --arch x86_64
```

`fleet-deploy.sh` takes it the rest of the way — the counterpart of the
Windows `scripts/fleet-deploy.ps1 -Role`: collect → scp → install over
ssh, in one command (it probes the target's arch itself):

```bash
# Backend (needs the public domain):
./deploy/linux/fleet-deploy.sh --role backend --host ubuntu@1.2.3.4 \
    --domain kanade.example.com --identity ~/.ssh/key

# Agent, co-located with a backend (reuses its token):
./deploy/linux/fleet-deploy.sh --role agent --host ubuntu@1.2.3.4 --identity ~/.ssh/key
```

### First deploy vs. update — same split as Windows

Like the Windows `fleet-deploy.ps1`, the agent has two paths:

- **`--mode install`** (default, shown above) — the first deploy: bundle →
  scp → `setup-agent.sh` over ssh.
- **`--mode update`** — 2nd-deploy-onwards over **NATS**, no ssh (the twin
  of the Windows agent rollout): publishes the agent ELF to the release
  object store and flips `target_version` on a scope; the on-box agents
  self-update on their next watch tick and systemd restarts each onto the
  new binary.

```bash
# Roll a version out to a scope over NATS (needs `kanade` on PATH, pointed
# at the backend via KANADE_BACKEND_URL / KANADE_AUTH_TOKEN):
./deploy/linux/fleet-deploy.sh --role agent --mode update --arch x86_64 \
    --version 0.44.36 --group canary --jitter 5m       # or --pc <id> / --all
```

This works because the agent's self-update (`self_update.rs`) is
OS-neutral — a three-step binary swap then `exit(64)`, which the
`kanade-agent.service` `Restart`/`RestartForceExitStatus=64` turns into a
restart, exactly as SCM failure-actions do on Windows. `kanade agent publish` derives the version from embedded release metadata on
every platform; optional `--version` must match it (see the book's *Agent
release admission* page).

The rest of this doc is the **manual, step-by-step** path the one-command
tools automate — useful for closed networks where the collector can't
reach the target directly.

## 1. Assemble the bundle (on a box with internet)

**Linux / macOS:**

```bash
./deploy/linux/bundle.sh --backend target/release/kanade-backend
# → kanade-linux-aarch64-bundle.tar.gz (+ .sha256)
# amd64 box? add --arch x86_64  (→ kanade-linux-x86_64-bundle.tar.gz)
```

**Windows** (PowerShell 7, no Git Bash needed):

```powershell
.\deploy\linux\bundle.ps1 -Backend C:\path\to\kanade-backend   # -Arch x86_64 for amd64
```

Either downloads `nats-server` and `caddy` for the selected arch (default
aarch64), verifies each against its official checksums, and packs them
with the backend, the configs, the systemd units and `setup.sh`. Both
produce the same tarball.

## 2. Install on the server (offline)

```bash
# (aarch64 shown; swap for kanade-linux-x86_64-bundle on an amd64 box)
scp kanade-linux-aarch64-bundle.tar.gz  server:
ssh server
tar -xzf kanade-linux-aarch64-bundle.tar.gz
cd kanade-linux-aarch64-bundle
# `bash ./setup.sh` (not `./setup.sh`) so it runs regardless of whether the
# archive carried the exec bit — a Windows-built bundle may not.
sudo KANADE_DOMAIN=kanade.example.com bash ./setup.sh
```

`setup.sh` (no network):
1. creates the `kanade` and `caddy` system users and the `/etc/kanade`,
   `/var/lib/kanade`, `/var/log/kanade`, `/var/lib/caddy`, `/etc/caddy` dirs;
2. installs the three binaries from the bundle into `/usr/local/bin`;
3. installs `backend.toml`, binding the backend to `127.0.0.1:8080` (so
   Caddy is the only public surface) and setting
   `server.public_url = https://$KANADE_DOMAIN` (Host-header hardening);
4. **generates** the NATS token, JWT secret, static token and bootstrap
   admin password — the token into a broker-only `nats.env` (least
   privilege) and the full set into `kanade.env`, both mode `0600`. This is
   the #1172 floor: real per-deployment secrets, never the `dev`/placeholder;
5. installs the NATS conf, Caddyfile (with your domain) and the three
   systemd units, then enables and starts everything.

`KANADE_NATS_DEPLOYMENT_ARTIFACTS=enabled|disabled` is an explicit opt-in
(users mode only) for one exact direct GET grant on the dedicated deployment
artifact store. The choice is recorded in `/etc/kanade/nats-deployment-artifacts`
(root, `0600`); a redeploy without the variable keeps it, the default is
`disabled`, and switching an enabled broker to `token` needs
`KANADE_NATS_DEPLOYMENT_ARTIFACTS=disabled` in the same run. All
Agents share one broker role, so every Agent can read every approved artifact
delivered there; plan targeting decides who installs it. See
[deployment artifact delivery](../../docs/deployment-artifact-delivery.md).

Optional, and off by default: `KANADE_NATS_AUTH_MODE=users` switches the
broker from the shared token to the three role users (`agent`, `backend`,
`breakglass`); `token` is the default and the revert.

```bash
sudo KANADE_DOMAIN=kanade.example.com KANADE_NATS_AUTH_MODE=users \
     KANADE_NATS_AGENT_PASSWORD_HASH='$2a$…' \
     KANADE_NATS_BACKEND_PASSWORD_HASH='$2a$…' \
     KANADE_NATS_BREAKGLASS_PASSWORD_HASH='$2a$…' bash ./setup.sh
sudo systemctl restart nats-server     # setup.sh does not restart a running broker
```

- The values are bcrypt hashes (`scripts/ops/nats-password-hash.sh` mints one
  without echoing the password); plaintext stays on the roles' own hosts.
  Default cost 8 requires a long random password (32 random alphanumeric
  characters recommended); see [Choosing the bcrypt cost](../../book/src/operations/nats-user-switch.md#choosing-the-bcrypt-cost).
  Non-bcrypt values are refused before a file changes.
- `users` installs the shipped broker config with its `authorization` block
  replaced by an include of `/etc/kanade/nats-server.users.conf`, and puts the
  hashes in `nats.env` (0600) beside the token — never plaintext or another
  role's credential.
- The mode is recorded in `/etc/kanade/nats-auth-mode` (root only), so a plain
  re-run installs the recorded configuration instead of reverting it, and
  reuses the hashes already in `nats.env`. `KANADE_NATS_AUTH_MODE=token`
  reinstalls the token config, removes the hashes and records `token`.
- Choosing a mode restarts nothing: `setup.sh` only `enable --now`s the unit.
  The change applies when you run `systemctl restart nats-server`.
- **The switch is atomic.** A config cannot hold both a token and users, and a
  token is rejected once users exist, so every agent, backend and CLI host
  must already hold a user pair first (the readiness procedure is documented
  separately).

Point two DNS records at the server's public IP first (Caddy needs them to
issue certs): `kanade.example.com` and `nats.kanade.example.com`.

### Firewall — open 80/443, keep everything else private

DNS is not enough: Caddy's ACME challenge and all public traffic need
inbound **TCP 80 and 443**. On many clouds (Oracle especially) there are
**two** layers and both must allow them — the cloud Security List / NSG
**and** the instance's own firewall (Oracle's Ubuntu images ship with a
restrictive `iptables`):

```bash
# instance-level (Oracle Ubuntu images block by default). Insert BEFORE the
# REJECT rule — on these images it's at line 5, so a hardcoded `-I INPUT 6`
# would land after it and 80/443 would stay blocked (ACME then fails).
rej=$(sudo iptables -L INPUT --line-numbers | awk '$1 ~ /^[0-9]+$/ && /REJECT/{print $1; exit}')
sudo iptables -I INPUT "${rej:-1}" -p tcp --dport 443 -j ACCEPT
sudo iptables -I INPUT "${rej:-1}" -p tcp --dport 80  -j ACCEPT
sudo netfilter-persistent save
```

Keep NATS `:4222`, its monitoring `:8222`, the WebSocket `:8443`, and the
backend `:8080` **private** — they all bind localhost and are reached only
through Caddy, so nothing but 80/443 should be open at either layer.

Agents then connect with:

```toml
nats_url = "wss://nats.kanade.example.com"
```

## The one critical secret: `KANADE_JWT_SECRET`

`auth.rs` warns that with no JWT secret it uses a **hard-coded dev
fallback (NEVER in production)** — anyone could forge admin JWTs. On an
internet-exposed box that is game over. `setup.sh` generates it into
`kanade.env`; do not remove it. This is why secret generation is part of
the floor, not an afterthought.

## The command-signing key: create, back up, restore

The backend signs every command with one key, kept in `kanade.env`
(`KANADE_COMMAND_SIGNING_KEY` / `_KID`). It is the only key a deployment
keeps: agents that require signed commands accept nothing else, and a lost
key cannot be replaced on them remotely.

- **New deployment**: declare it, like `-FreshInstall` on Windows:
  `sudo KANADE_DOMAIN=… KANADE_FRESH_INSTALL=1 bash ./setup.sh`. The key is
  created before the backend first starts. The flag is refused when
  `/etc/kanade/kanade.env` already exists.
- **Anything else** — an existing installation, or a rebuilt / reimaged host
  (which also has no `kanade.env`) run without the flag: `setup.sh` creates
  no key, since a backend with a new key could not command PCs that trust the
  old one. After `setup.sh`, restore the backup, or — only if this deployment
  never had a key — generate one:

```bash
sudo kanade-backend command-key-import backup.age     # --replace to overwrite a different key
sudo kanade-backend command-key-generate              # only for a deployment that never had a key
sudo systemctl restart kanade-backend                 # the key is read at startup
```

**Rotation is two explicit steps, and a restart never performs either.**
`--rotate` stores the new key as the *next* key beside the current one
(`KANADE_COMMAND_SIGNING_NEXT_KEY` / `_NEXT_KID`, which the service does not
read); the backend keeps signing with the current key until you activate:

```bash
sudo kanade-backend command-key-generate --rotate     # prepare; prints kid, public key, fingerprint
sudo kanade-backend command-key-export --out /root/kanade-command-key-next.age
# distribute old + new public keys with kanade-manifests (rotate-command-keys.ps1,
# provision-command-keys). The command-signing-ready groups check only the current
# key; the counts below tell whether the next key has arrived. Answer no to wait.
sudo kanade-backend command-key-activate              # shows PC counts, asks; --yes to skip
sudo systemctl restart kanade-backend                 # the switch takes effect here
sudo kanade-backend command-key-export --out /root/kanade-command-key.age
```

`sudo kanade-backend command-key-discard` drops a prepared next key;
`--rotate` is refused while one exists. `--rotate --now` replaces the
current key at once — only for a leaked or lost key, since PCs that require
signed commands and lack the new key then refuse everything except commands
signed with the break-glass key. See
[deploy-operations.md §2](../../docs/deploy-operations.md).

**Back it up right after it is created, and again after preparing and after
activating a next key.** A backup taken while a next key is prepared holds
both, so it still restores a working backend after activation (run
`command-key-activate` after the import).
The passphrase is asked twice on a terminal (or read from stdin); the file
is age-encrypted (scrypt) and is never overwritten:

```bash
sudo kanade-backend command-key-export --out /root/kanade-command-key.age
```

Keep the file and its passphrase offline and apart. The Settings page shows
the key's fingerprint and whether it (and a prepared next key) has been
backed up, and turning on "Require signed commands from install" is refused
until it has. On Windows the same commands work against the registry.

## First-run checks

```bash
systemctl status nats-server kanade-backend caddy
journalctl -u kanade-backend -f
# Validate TLS for real — no -k, so a failed cert/ACME/DNS shows up here
# instead of being hidden:
curl https://kanade.example.com/               # SPA
# log in as admin; read the password from the root-only env file:
sudo sed -n 's/^KANADE_BOOTSTRAP_ADMIN_PASSWORD=//p' /etc/kanade/kanade.env
```

## Deploying a Linux agent

Same collect-then-install model, for the **agent** (`bundle-agent.sh` /
`bundle-agent.ps1` → tarball → `setup-agent.sh` → a `kanade-agent`
systemd service). Unlike the backend bundle there is nothing to fetch
(no NATS/Caddy), so it is **arch-agnostic** — you pass the `kanade-agent`
binary matching the target's architecture
(`kanade-agent` inside `kanade-agent-<arch>-unknown-linux-musl.tar.gz` from a Release).

```bash
# On a box with internet — collect the agent binary + config + unit:
./bundle-agent.sh --agent /path/to/kanade-agent
# → kanade-linux-agent-bundle.tar.gz (+ .sha256)   (bundle-agent.ps1 on Windows)

# On the target — extract and install. Use `bash ./setup-agent.sh` (not
# `./setup-agent.sh`): a Windows-built bundle's tar may not carry the
# exec bit, so a bare invocation fails with "command not found".
tar -xzf kanade-linux-agent-bundle.tar.gz
cd kanade-linux-agent-bundle

# Co-located with a backend on the same box — reuses the backend's
# /etc/kanade/nats.env token and the local broker (nats://127.0.0.1:4222):
sudo bash ./setup-agent.sh

# Standalone agent box talking to a remote broker over wss:
sudo KANADE_NATS_URL=wss://nats.kanade.example.com \
     KANADE_NATS_TOKEN=<the deployment's token> bash ./setup-agent.sh
```

Optional per-role NATS user, beside the token — both or neither (a half
pair is refused before anything is written):

```bash
sudo KANADE_NATS_USER=<agent-user> KANADE_NATS_PASSWORD=<agent-password> \
     bash ./setup-agent.sh
```

It is written to the root-only `/etc/kanade/agent.env` (mode 0600) in a form
systemd reads back literally, so spaces, quotes and `$` survive. Re-running
without them leaves an installed pair untouched; new values replace both
halves. The token is unchanged and a host given both keeps both; the client chooses between them. Nothing here switches the broker from the shared token to per-role users: that is a separate, broker-side change, and the user is inert until it happens.

The same two variables work on the backend host: `sudo KANADE_DOMAIN=…
KANADE_NATS_USER=<backend-user> KANADE_NATS_PASSWORD=<backend-password> bash
./setup.sh` writes the backend's own pair into `/etc/kanade/kanade.env` —
never `nats.env`, which the broker reads, and never into anything handed to
agents. Operator machines get their CLI credential by hand.

The agent runs as **root** (so `kanade run` / jobs can manage the box —
the Linux analog of the Windows LocalSystem agent) with an isolated data
dir at `/var/lib/kanade-agent`. It appears in the SPA fleet under the
host's name. `setup-agent.sh` ends with `systemctl restart`, so a
re-deploy swaps the running binary. Check it with:

```bash
systemctl status kanade-agent
journalctl -u kanade-agent -f
```

### Easier path: the backend-generated installer tarball

The backend can also generate the Linux installer for you — the
counterpart of the Windows Agent Install ZIP: `GET
/api/agents/installer?os=linux&arch=x86_64|aarch64` (or the SPA Agent
Install page) returns a tar.gz with the same layout as the manual bundle
above (`bin/`, `etc/`, `systemd/`, `setup-agent.sh`) plus a generated
`install.sh` that bakes in the NATS token configured under Settings →
server settings (`agent_install`). Extract and `sudo ./install.sh` — no
`KANADE_NATS_TOKEN` to pass by hand. The release it bundles comes from
the `agent_releases` Object Store (`<version>-linux-<arch>` keys,
published with `kanade agent publish --version …`); the manual
bundle-agent.sh flow above remains the way to install a binary that was
never published to the store. When the backend signs commands, the
tarball's `install.sh` also provisions its command-signing public key
(and, if the require-signed-commands server setting is on, enforcement).

### Command signing on a Linux agent

`setup-agent.sh` takes the same inputs as the Windows deploy script:

```sh
sudo KANADE_COMMAND_KEYS='[{"kid":"backend-1","public_key":"<base64>"}]' \
     KANADE_REQUIRE_SIGNED_COMMANDS=1 bash ./setup-agent.sh
```

- `KANADE_COMMAND_KEYS` (JSON array) is written to
  `/etc/kanade/command-keys.json` (root-owned, 0600). The agent reads it
  when the registry yields nothing (always, off-Windows), re-reads it on
  an unknown key id and on every heartbeat, so adding or removing a key
  takes effect without a restart. A ring that is empty, not a JSON array,
  has a blank `kid`/`public_key` or repeats a `kid` is refused.
- `KANADE_REQUIRE_SIGNED_COMMANDS=1` writes `1` to
  `/etc/kanade/require-signed-commands` (root-owned, 0600); `0` removes
  it; unset keeps the current setting. It is read once at agent start and
  is deliberately not settable through KV / `agent_config`. Enforcement fails closed even with an empty
  keyring; the script refuses `=1` without a keyring to avoid locking out commands.
- `/etc/kanade` is root-owned so the shared `kanade` account cannot
  replace these files; the agent also refuses a keyring file that is
  group/other-writable.

Linux jobs can use `shell: sh` or `shell: pwsh` (`pwsh`,
which must be installed separately). Older agents predating #1198 could
register but failed execution at `spawn powershell`.

macOS agents install the same way (backend-generated `?os=macos`
tarball, or the same `installer.sh` one-liner, which branches on
`uname -s`) as a launchd daemon — see
[`deploy/macos/README.md`](../macos/README.md).

## Open items

- This bundle is the #1172 floor (TLS, real secrets, one public surface).
  The fast-follow — per-agent identity (#1162), update signing — is not
  wired here.
- `Restart=on-failure` maps the Windows "exit(1) → SCM recovery" self-
  restart onto systemd. The boot-sentinel quarantine (#582) is Windows-
  deploy-script logic and has no Linux equivalent yet.
