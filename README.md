<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/kanadehq/kanade/main/assets/logo-dark.svg">
  <img src="https://raw.githubusercontent.com/kanadehq/kanade/main/assets/logo.svg" alt="kanade — orchestrate fleets of Windows endpoints" width="540">
</picture>

[![CI](https://github.com/kanadehq/kanade/actions/workflows/ci.yml/badge.svg)](https://github.com/kanadehq/kanade/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/kanadehq/kanade/graph/badge.svg)](https://codecov.io/gh/kanadehq/kanade)
[![crates.io](https://img.shields.io/crates/v/kanade.svg)](https://crates.io/crates/kanade)
[![docs](https://img.shields.io/badge/docs-kanadehq.github.io%2Fkanade-blue)](https://kanadehq.github.io/kanade/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/kanadehq/kanade/blob/main/LICENSE)

📚 **Docs site:** <https://kanadehq.github.io/kanade/>

</div>

> 奏 — *orchestrate*. A self-hosted Rust pub/sub backbone for managing
> thousands of Windows endpoints without Active Directory. NATS / JetStream
> carries inventory polling, fleet-wide rollouts, and ad-hoc emergency
> commands on a single channel.

**Current implementation:** agent, backend (axum + SQLite + JetStream),
admin CLI, embedded administration SPA, and an optional desktop client.
Agents run on Windows, Linux (x86_64 / aarch64), and Apple Silicon macOS;
capabilities differ by platform. The client GUI runs on Windows and Apple
Silicon macOS 14+, with [macOS integration limits](crates/kanade-client/MACOS.md).
See the [operations guides](book/src/operations/overview.md) for current
procedures. [docs/SPEC.md](docs/SPEC.md) also contains historical designs and
explicitly deferred work; it is not a list of enabled features.

## CPU requirements

Official native binaries use the following CPU floors. These are independent of
the build host's CPU and toolchain version; the operating system, WebView/GUI
runtime, and separately installed third-party programs can impose stricter
requirements.

| Release target | Minimum CPU |
| --- | --- |
| Linux `x86_64-unknown-linux-musl` | Original x86-64 (x86-64-v1), including SSE2; AVX/AVX2 are **not** required |
| Windows `x86_64-pc-windows-msvc` | Original x86-64/SSE2 for Kanade's native code; supported Windows and WebView2 requirements still apply |
| Linux `aarch64-unknown-linux-musl` | 64-bit ARMv8-A, including floating point and Advanced SIMD |
| macOS `aarch64-apple-darwin` | Apple Silicon M1 or newer; the desktop client additionally requires macOS 14+ |

The Linux CPU contract covers `kanade-agent`, `kanade-backend`, and the `kanade`
CLI. `kanade-client` is not a Linux GUI application: its Linux binary deliberately
exits with an unsupported-platform message. Intel macOS is not a release target.

`.cargo/config.toml` specifies both Rust CPU options and target-specific C/C++
options for native dependencies. Local Linux GNU builds use the same CPU floor as
the musl releases. CPU-dispatched library routines may use newer instructions
**after** checking CPU/OS support; the baseline does not disable those fast paths.
Prebuilt native libraries must also satisfy the floor: compiler options cannot
rewrite code that was already compiled.

Keep Rust stable, native compilers, dependencies, and build images current.
Toolchain/image updates must pass the compatibility gate rather than implicitly
raise the minimum CPU. Do not inject stronger ISA options through `RUSTFLAGS`,
`CARGO_ENCODED_RUSTFLAGS`, native compiler flags, or compiler wrappers when
producing official releases.

### CPU compatibility verification

The repo-owned `CPU baseline` workflow builds the release workspace on
`ubuntu-latest`, then executes the packaged Linux x86-64 agent, backend, and CLI
on QEMU's `qemu64,-sse3,-cx16,-lahf-lm` model (the original x86-64 floor).
The release post-build hook runs the same gate on the final archives before
upload. It requires each binary's `--version` to exit successfully and report
the expected product/version; missing artifacts/tools, SIGILL, and timeouts fail
the gate.

Release assets retain the target triple in their filenames
(`<bin>-<target>.tar.gz` or `<bin>-<target>.zip`), but contain exactly one
regular executable named `<bin>` (Unix) or `<bin>.exe` (Windows).
The macOS native CLI installer requires this layout; older archives with
target-suffixed members are not accepted by that installer.

To check trusted, locally built release archives:

```sh
python3 scripts/ci/verify-linux-cpu.py dist <version>
# Install qemu-user/qemu-user-static, or set QEMU_X86_64 to its executable.
```

This startup gate catches pre-main native-library failures; it is not a sandbox
or exhaustive execution of every feature. Windows and ARM builds retain their
native CI coverage; the QEMU gate described here checks Linux x86-64 only.

A future minimum-CPU increase is an explicit compatibility change: update this
contract, `.cargo/config.toml`, the emulator model/CI checks, and release notes
together, then check affected fleet CPUs before promoting the release. A newer
build runner alone is never a reason to change the supported CPU floor.


## Why

The off-the-shelf endpoint managers (Intune, Tanium, Workspace ONE, …)
either require Active Directory, lock you into a vendor cloud, or both.
For shops that want AD-independent, on-prem, scriptable fleet control
the answer has historically been "build something on top of a message
broker" — which everyone reinvents from scratch.

`kanade` aims to be the reusable shape of that build:

- **NATS + JetStream as the only moving part.** Agents speak to the
  broker over outbound TLS; the broker fans out commands, fans in
  inventory and results. No AD, no client-pull-from-server, no opening
  inbound ports on user PCs.
- **Declarative job manifests in Git.** Review, history, rollback all
  come for free; register YAML manifests from `configs/jobs/` with `kanade job create`,
  then execute a job ID with explicit targets or reference it from a
  schedule in `configs/schedules/`.
- **Three layers of stop-the-bleed.** Stream max-msgs-per-subject
  replaces stale rollouts in the broker; consumer-side version checks
  guard execution; `kanade kill <exec_id>` terminates running children.
  The emergency-stop path is wired from MVP, not bolted on later (see
  [SPEC.md §2.6](https://github.com/kanadehq/kanade/blob/main/docs/SPEC.md)).
- **Phased build-out.** One server is enough for a few hundred
  endpoints; a 3-node NATS cluster, replicated
  backend and Postgres are scaling designs, not the current SQLite runtime.

## Crates

| crate            | kind | role |
|------------------|------|------|
| `kanade-shared`  | lib  | wire types (`Command` / `ExecResult` / `Heartbeat` / `HwInventory`), NATS subject + KV helpers, YAML manifest schema, [teravars]-backed config loader |
| `kanade-agent`   | bin  | Cross-platform resident daemon: subscribes to `commands.*`, runs child processes, publishes results + heartbeats + platform-specific inventory; watches the layered `agent_config` + `agent_groups` KV buckets and reacts live to cadence / membership / target_version changes |
| `kanade-backend` | bin  | axum HTTP server: `/health`, `/api/{agents,results,audit,deploy,schedules,config,…}`, embedded SPA at `/`. Auto-bootstraps every required JetStream resource at startup, runs durable projectors (INVENTORY/RESULTS/AUDIT → SQLite) and a `tokio-cron-scheduler` driven by the schedules KV |
| `kanade`         | bin  | operator-side admin CLI (`kubectl`-style single entry point); subcommands talk to NATS directly for `run`/`kill` and to the backend over HTTP for `agent`/`ping`/`revoke`/`config`/`exec`/`schedule`/`jetstream` |

## Install

For backend one-liner agent installation diagnostics, see
[installation logs and operator retrieval](scripts/install/README.md).

You'll need:

- The pinned stable Rust toolchain (edition 2024; backend WebAuthn dependencies require at least Rust 1.88)
- A NATS server (Go binary, ~15 MB)

```powershell
# 1. NATS server
scoop install nats-server         # or: winget install nats-io.nats-server

# 2. The three kanade binaries — straight from crates.io.
cargo install kanade kanade-agent kanade-backend
```

`kanade`, `kanade-agent`, and `kanade-backend` are now on your PATH
(under `~/.cargo/bin/`).

You'll also want the sample configs (`configs/agent.toml` / `configs/backend.toml`) and
the example manifests (`configs/jobs/*.yaml`). The fastest way is a shallow
clone of this repo:

```powershell
git clone --depth=1 https://github.com/kanadehq/kanade.git
cd kanade
```

(or `curl` the individual files from
`https://raw.githubusercontent.com/kanadehq/kanade/main/...` into your
own working dir if you'd rather not clone).

> **Build it yourself from source.** Skip the `cargo install` step,
> `git clone` the full repo, and run `cargo install --path crates/kanade`,
> `cargo install --path crates/kanade-agent`, and
> `cargo install --path crates/kanade-backend`. That path
> matters if you're hacking on the crates.

## Quick start (4 terminals, ~2 minutes)

Run each step in its own PowerShell window so the daemons stay up. All
of them assume `cd` into the repo root (which holds `configs/agent.toml`
/ `configs/backend.toml` / `configs/jobs/`).

### 1 — start NATS

```powershell
nats-server -js -p 4223
```

### 2 — start the backend

```powershell
$env:KANADE_AUTH_DISABLE = "1"   # JWT off for development
kanade-backend --config configs/backend.dev.toml
```

The first time it starts against a broker it creates every stream, KV
bucket and Object Store itself, so a fresh NATS server + `kanade-backend`
is enough to get a working fleet (`kanade jetstream status` shows what
exists). If a stream has drifted or is corrupted so the backend cannot
start, stop it and use the `nats` CLI with an administrative credential
(not `kanade`) via the operator scripts, then start it again:

```powershell
./scripts/ops/jetstream-delete.ps1 -Kind stream -Name RESULTS -Server nats://127.0.0.1:4223 -Creds ./admin.creds
./scripts/ops/jetstream-reset.ps1 -Server nats://127.0.0.1:4223 -Creds ./admin.creds        # dry run
./scripts/ops/jetstream-reset.ps1 -Server nats://127.0.0.1:4223 -Creds ./admin.creds -Yes   # wipe all kanade resources
```

The backend serves the dashboard at <http://127.0.0.1:8081> and the JSON API at
`/api/*`. This dev config connects to NATS on `:4223` and creates SQLite at
`./target/dev-data/backend.db`. Both projectors and the
cron scheduler start in the background.

### 3 — start the agent

```powershell
$env:KANADE_AGENT_DATA_DIR = "$PWD/target/dev-data/agent"
kanade-agent --config configs/agent.dev.toml
```

Loads `./configs/agent.dev.toml`, uses the hostname as `pc_id` (or
`KANADE_DEV_AGENT_ID` when set),
subscribes to `commands.all` + `commands.pc.{pc_id}`, then spawns the
config_supervisor (watches `agent_config` + `agent_groups` KV) plus
the heartbeat / inventory / self-update / groups-manager loops. Group
membership and cadence settings are read from the KV buckets — see
`kanade group` (via the backend API) and `kanade config` to drive them.

### 4 — drive it

```powershell
# Point this operator shell at the same dev services.
$env:KANADE_NATS_URL = "nats://127.0.0.1:4223"
$env:KANADE_BACKEND_URL = "http://127.0.0.1:8081"

# Round-trip a script via NATS, request/reply.
kanade run $env:COMPUTERNAME -- 'echo hello from kanade'

# Register a job, then execute its ID with a target.
kanade job create configs/jobs/check-disk-space.yaml
kanade exec check-disk-space --pcs $env:COMPUTERNAME

# Liveness probe (auth is disabled in this dev example).
kanade ping $env:COMPUTERNAME

# Inspect via curl…
curl http://127.0.0.1:8081/api/agents
curl http://127.0.0.1:8081/api/results
curl http://127.0.0.1:8081/api/audit

# …or open the dashboard.
start http://127.0.0.1:8081
```

## Client App offline operation

The Client App can browse the last synchronized catalog and notifications
without broker connectivity; running a job offline is denied unless its manifest
sets `client.offline: { allow: true }` (30-day default). An optional
`max_age` accepts whole seconds from `1s` through `30d`, for example `1h`. See
[docs/client-offline.md](docs/client-offline.md).

## CLI cheat sheet

Identity-addressed immutable app publication is an explicit opt-in; see the
[stage 1b API, authorization prerequisites, and recovery contract](docs/app-artifacts.md).

```text
kanade run    <pc_id> -- <script>                # request/reply via NATS
kanade ping   <pc_id> [--wait N]                 # ask the agent for a fresh heartbeat (via backend API)
kanade kill   <exec_id>                          # publish kill.{exec_id}
kanade revoke <cmd_id>                           # script_status = REVOKED (via backend API)
kanade unrevoke <cmd_id>                         # → ACTIVE (via backend API)

kanade jetstream status                          # health snapshot (via backend API)

kanade job create   <path...>                    # upsert into the jobs catalog; accepts files / dirs / globs (configs/jobs/*.yaml)
kanade job export <id> [--out-dir <dir>]         # dump registered YAML to stdout (or <dir>/<id>.yaml)
kanade job export --all --out-dir <dir>          # dump every registered job to <dir>/<id>.yaml
kanade job list                                  # every registered job
kanade job delete <id>                           # refuses if any schedule references it

kanade exec     <job-id> --pcs <pc_id>           # fire a registered job ad-hoc (POST /api/exec/<id>)

kanade app    publish <name> <file> [--version V] # upload an installer to the app-packages store (via backend API; operator role)
kanade app    publish-artifact --identity identity.json <file> # explicit identity; integrity + HTTP read-back, no publisher trust claim
kanade app    list | delete <name> <version>     # (via backend API)
kanade script publish <name> <version> <file>    # upload a manifest script body, 4 MB max (via backend API; operator role)
kanade script list | delete <name> <version>     # (via backend API)

kanade schedule create <path...>                 # schedule YAML { id, when, job_id, target, enabled }; accepts files / dirs / globs
kanade schedule export <id> [--out-dir <dir>]    # dump registered YAML to stdout (or <dir>/<id>.yaml)
kanade schedule export --all --out-dir <dir>     # dump every registered schedule
kanade schedule list
kanade schedule delete <id>

# `kanade agent …` goes through the backend HTTP API (KANADE_AUTH_TOKEN; operator role to publish
# or roll out) — no NATS connection or broker token needed. `publish` is capped by the backend at
# 64 MB for the whole upload.
kanade agent publish <binary> [--version <v>]    # upload binary to Object Store (no KV touch)
kanade agent rollout <v> --global  [--jitter <d>]            # fleet-wide
kanade agent rollout <v> --group <name> [--jitter <d>]       # canary / wave
kanade agent rollout <v> --pc    <pc_id> [--jitter <d>]      # single-host pin
kanade agent current                             # read agent_config.global.target_version (global scope only)
kanade agent logs <pc_id> [--tail <n>]           # tail an online agent's log file (via the backend)

# `kanade group …` goes through the backend HTTP API (KANADE_AUTH_TOKEN; operator role to change
# membership) — no NATS connection or broker token needed.
kanade group list                                # fleet-wide: every known group + member count + config flag
kanade group list --pc <pc_id>                   # one PC's memberships
kanade group members <name>                      # PCs in this group
kanade group add  <pc_id> <name>                 # add membership (idempotent)
kanade group rm   <pc_id> <name>                 # drop membership
kanade group set  <pc_id> <name> ...             # replace whole list

# `kanade config …` goes through the backend HTTP API (KANADE_AUTH_TOKEN; operator role to change
# anything) — no NATS connection or broker token needed. Automation that calls it authenticates
# with an auth token like the other HTTP subcommands.
kanade config get  [--group <name>|--pc <pc_id>] # ConfigScope at this scope (default: global)
kanade config set  <field>=<value> [...]         # set one field (target_version / inventory_* / heartbeat_*)
kanade config unset <field> [...]                # clear one field
kanade config clear [--group <name>|--pc <pc_id>] # delete the whole scope row
kanade config effective <pc_id>                  # resolved view for a PC (built-in -> global -> groups -> pc)

# `kanade meta …` (per-PC operator key/value metadata) goes through the backend HTTP API
# (KANADE_AUTH_TOKEN; operator role to change anything) — no NATS connection or broker token
# needed, and the backend must be up. A directory-sync job that calls `kanade meta set` from the
# backend host authenticates with an auth token too. `set` / `rm` touch only their own key (the
# backend does the compare-and-swap), so they never drop keys written concurrently.
kanade meta get   <pc_id>                        # all attributes
kanade meta set   <pc_id> <key> <value>          # upsert one key (empty value keeps the key, blank)
kanade meta rm    <pc_id> <key>                  # drop one key (idempotent)
kanade meta clear <pc_id>                        # drop every key
```

`kanade <subcommand> --help` for argument details.

### Terminal colors

Human-facing output (help, usage errors, table headings, status words, ✓/✗/⚠
marks, log lines) is colorized with one shared palette: bold headings, cyan
labels, green success, yellow warnings, bold red failures, all basic ANSI
colors so they follow your terminal theme on light and dark backgrounds.
JSON / YAML, tokens, manifests and remote command output are never colorized.

```sh
kanade --color auto   job list   # default: color only on a terminal
kanade --color always job validate configs/jobs/*.yaml | less -R
kanade --color never  jetstream status
KANADE_COLOR=never kanade query "SELECT 1"
```

Precedence: `--color` flag, then `KANADE_COLOR`, then `auto`. Under `auto`
each stream (stdout, stderr) is decided separately: `NO_COLOR` disables,
`CLICOLOR_FORCE` forces, `CLICOLOR=0` disables, otherwise color is used only
when the stream is a terminal (Windows consoles included). An explicit
`--color always|never` overrides those environment variables.

## Authoring jobs

YAML manifests in `configs/jobs/*.yaml` (see [spec §2.4.1](https://github.com/kanadehq/kanade/blob/main/docs/SPEC.md)).
Examples include `configs/jobs/check-disk-space.yaml` and its schedule
`configs/schedules/check-disk-space.yaml`. Jobs define execution; schedules
hold targets, timing, jitter and rollout waves. Ad-hoc `exec` requires
`--pcs`, `--groups` or `--all`.

```powershell
kanade job create configs/jobs/check-disk-space.yaml
kanade exec check-disk-space --pcs PC1234
kanade schedule create configs/schedules/check-disk-space.yaml
```

## Config files

Both use [teravars] templating — `{{ system.host }}`, `{{ env(name="X", default="Y") }}`, `{% if is_windows() %}…{% endif %}` are all available.

`agent.toml` (intentionally minimal — fleet policy lives in the
`agent_config` + `agent_groups` KV buckets, edited via
`kanade config` / `kanade group`):

```toml
[agent]
id = '{{ system.host }}'
nats_url = 'nats://127.0.0.1:4222'

[log]
path = 'logs/agent.log'
level = 'info'
```

Older `[agent] groups = […]` is parsed for compatibility and logged as
ignored at startup. An obsolete `[inventory]` section is ignored by the
current config decoder. Use layered server configuration for both policies.

`backend.toml`:

```toml
[server]
bind = '0.0.0.0:8080'

[nats]
url = 'nats://127.0.0.1:4222'

[db]
sqlite_path = './backend.db'

[log]
path = 'logs/backend.log'
level = 'info'
```

## Authentication & RBAC

Most `/api/*` routes use authentication middleware (`crates/kanade-backend/src/auth.rs`).
Login, passkey login, password setup/reset and installer reporting have their
own public or capability-based entry points; route-specific role and feature
gates still apply.
A request is admitted by the first of these that matches:

| Mode | Selector | Use for |
|---|---|---|
| open | `KANADE_AUTH_DISABLE=1` | local dev, `cargo run` (synthesises an admin) |
| service token | `StaticToken` registry value or `$KANADE_AUTH_STATIC_TOKEN` | CI / non-interactive automation — **admin-equivalent**, no account row |
| account JWT | username + password (and TOTP when enrolled) → `POST /api/auth/login` mints an HS256 token | the normal path for humans; carries the caller's role |

A non-matching bearer falls through from the service token to JWT validation,
so a service token and per-user JWTs coexist. Without a configured JWT secret the
backend falls back to a hard-coded dev secret and logs a loud warning — fine
for one-shot debugging, **never** for production.

### Roles

Accounts live in the SQLite `users` table (argon2id password hashes). Each
account has one hierarchical role — `admin ⊇ operator ⊇ viewer`:

| Role | Can |
|---|---|
| `viewer` | read-only routes permitted by the account’s feature allow-list; some GET routes (accounts, SQL query, NATS evidence) require admin |
| `operator` | viewer **+** fleet mutations (exec / kill / schedules / jobs / config / releases / uploads) |
| `admin` | operator **+** account management (create / role / disable / delete) |

Enforcement is server-side (`route_layer` guards reject 403); the SPA also
hides controls above the caller's role. **Role and `disabled` are re-read from
the DB on every authenticated account request**, so disabling an account or changing its role takes
effect immediately — existing tokens don't stay valid until expiry.

### Secrets

`JwtSecret` signs and verifies the minted tokens; it's the fleet-wide skeleton
key, so it lives **only on the backend host**. Each secret resolves
registry-first, env-second:

```text
StaticToken:           HKLM\SOFTWARE\kanade\backend\StaticToken            →  $KANADE_AUTH_STATIC_TOKEN
JwtSecret:             HKLM\SOFTWARE\kanade\backend\JwtSecret              →  $KANADE_JWT_SECRET
BootstrapAdminPassword:HKLM\SOFTWARE\kanade\backend\BootstrapAdminPassword →  $KANADE_BOOTSTRAP_ADMIN_PASSWORD
```

Provision the registry values with `deploy-backend.ps1` so the script can
strip non-admin ACEs from the key (SYSTEM + Administrators read only). The
env vars stay for `cargo run` / `cargo make dev` / non-Windows hosts.
`KANADE_AUTH_DISABLE` stays env-only — it's a presence flag, not a secret.

> **Note:** the registry values are stored as plaintext `REG_SZ` protected by
> a SYSTEM + Administrators ACL. That defends against non-admin users but not
> against offline disk / hive-backup theft; DPAPI / external-vault hardening is
> a tracked follow-up.

### Bootstrapping the first admin

On startup, if the `users` table is empty the backend seeds a single admin
from `BootstrapAdminPassword` (registry) / `$KANADE_BOOTSTRAP_ADMIN_PASSWORD`
(username defaults to `admin`, override with `$KANADE_BOOTSTRAP_ADMIN_USER`).
The seeded account is flagged must-change-password. If no bootstrap password is
configured, no admin is seeded (a warning is logged) — set one and restart, or
fall back to the static service token.

### Clients

Clients send `Authorization: Bearer <token>` on every `/api/*` request:

- **SPA**: sign in with username + password on the login page; the token is
  kept in `localStorage`. Role is shown in the sidebar; admins get an
  **Accounts** page. A 401 auto-clears the token and re-prompts.
- **CLI**: `kanade login` exchanges credentials for a token; export it as
  `$env:KANADE_AUTH_TOKEN` for subsequent commands. `kanade account …`
  (admin) manages users.

```powershell
# Backend side — production (registry, hardened ACL)
.\deploy-backend.ps1 -JwtSecret 'sign-key-2026' -BootstrapAdminPassword 'change-me-now'

# Operator side (CLI) — log in, then run fleet commands
$env:KANADE_AUTH_TOKEN = (kanade login --username admin --token-only)
kanade account create alice --role operator      # admin only
kanade exec check-disk-space --pcs PC1234         # registered job; operator+

# CI / automation — admin-equivalent service token, no login round-trip
$env:KANADE_AUTH_TOKEN = "<your-fleet-token>"   # matches backend StaticToken
```

### NATS authentication

Separate from the backend HTTP layer above. By default `nats-server -js`
listens on `:4222` without auth — anyone on the LAN who can reach the broker
can publish `commands.pc.<host>` and execute scripts on every agent. Lock
it down for production with token auth:

1. Start nats-server with the bundled config:

   ```powershell
   nats-server -c configs/nats-server.conf
   ```

   The shipped `configs/nats-server.conf` enables JetStream + an
   `authorization.token` block. Pick your own secret. For
   production, run as a Windows service via `deploy-nats.ps1`
   (the script applies a SYSTEM + Administrators-only ACL on the
   installed config so the token isn't readable by other users).

   > **Generate your own token — never ship the sample.** The value in
   > `configs/nats-server.conf` is a placeholder committed to a public
   > repository, so a fleet deployed with it has a credential anyone can
   > read. Mint one per fleet, e.g.
   > `[Convert]::ToBase64String((1..32|%{Get-Random -Max 256}))`.

2. Provision the token on every kanade host. The shared
   `kanade_shared::nats_client::connect()` helper takes the caller's
   **role** (agent / backend / cli) and resolves the token in this order:

   **(1) `HKLM\SOFTWARE\kanade\<role>\NatsToken` (REG_SZ) — production.**
   `deploy-agent.ps1` / `deploy-backend.ps1` accept `-NatsToken` and
   write the value with a hardened ACL (SYSTEM + Administrators only).
   Low-privilege users on the host cannot read it back, which a
   Machine-scope environment variable cannot prevent.

   **(2) `HKLM\SOFTWARE\kanade\agent\NatsToken` — the shared fallback.**
   Before roles existed every binary read this one path, so it stays as a
   fallback and an unmigrated fleet keeps working unchanged. Splitting the
   credentials is what lets the broker tell the roles apart, which is a
   prerequisite for `authorization { users: [...] }` subject permissions —
   see #1155 for why one fleet-wide token is worth moving off.

   ```powershell
   # On agent + backend hosts
   .\deploy-agent.ps1   -NatsToken '<your-fleet-token>'
   .\deploy-backend.ps1 -NatsToken '<your-fleet-token>'
   ```

   **Optional per-role NATS user, beside the token.** `deploy-agent.ps1`
   and `deploy-backend.ps1` also accept `-NatsUser` / `-NatsPassword`,
   and the Linux / macOS setup scripts take `KANADE_NATS_USER` /
   `KANADE_NATS_PASSWORD`. Both or neither: a half pair is refused before
   anything is written. Each role's pair goes to its **own** key
   (`HKLM\SOFTWARE\kanade\agent` or `…\backend`, same hardened ACL as the
   token) or env file (0600) — there is deliberately no shared user, no
   installer provisions a CLI credential (operator machines get it by hand),
   and nothing puts the backend's or the break-glass credential into what is
   distributed to agents. Re-running without them leaves an installed pair untouched; new
   values replace both halves. A host given both keeps both and the client
   chooses between them. **None of this switches the broker from the shared
   token to users** — that is a separate, broker-side change.

   **The backend-generated installer can carry the agent role's pair.**
   The Settings page (`agent_install`) takes a write-only `nats_user` /
   `nats_password` pair next to the token; the generated Windows ZIP and the
   Linux / macOS tarballs pass it to the scripts above (`-NatsUser` /
   `-NatsPassword`, `KANADE_NATS_USER` / `KANADE_NATS_PASSWORD`) **only when
   both are set**, and still embed the token, so a newly kitted host already
   holds the credential the broker may later require. This pair is the agent
   role's credential, **shared by every agent by design**; the backend's own
   credential and the break-glass credential never go in these settings. Like
   the token it is never shown again (the API reports only `nats_user_set` /
   `nats_password_set`), a save that leaves both fields blank keeps the stored
   pair, and the two are always changed together, so rotating just the
   password means typing the user again. An installer's `README.txt` says
   whether it carries a user pair (never the values); a README without that
   paragraph means no pair was embedded.

   ```powershell
   .\deploy-agent.ps1   -NatsToken '<your-fleet-token>' -NatsUser '<agent-user>'   -NatsPassword '<agent-password>'
   .\deploy-backend.ps1 -NatsToken '<your-fleet-token>' -NatsUser '<backend-user>' -NatsPassword '<backend-password>'
   ```

   **(3) `$KANADE_NATS_TOKEN` environment variable — dev / fallback.**
   Used only when neither registry value is present. Service binaries run
   as LocalSystem and never see user-session env vars, so this branch
   fires for `cargo run`, the operator CLI, and `cargo make dev`:

   ```powershell
   $env:KANADE_NATS_TOKEN = '<your-fleet-token>'
   kanade run <pc_id> -- hostname
   ```

   **(3) No token → unauthenticated connect.** Works against a broker
   started without `authorization { ... }` — fine for local dev.

`nats_url` in `agent.toml` / `backend.toml` stays plain. The secret
never lands in config files or process listings.

#### Role-level permissions (opt-in)

`configs/nats-server.users.conf` is the `authorization { users: [...] }` block
that replaces the shared token: three users (`agent`, `backend`,
`breakglass`) with explicit publish / subscribe permissions. **Nothing selects
it by default**; both broker deployment paths install the token configuration
until an operator asks for this one. It is validated by a conformance test that
starts a real `nats-server` from that same file, with bcrypt hashes of
throwaway passwords supplied the way `setup.sh` supplies them, and drives every
role's real flows (the backend, agent and `kanade run` / `kill` binaries),
asserts each denial from the broker's permission-violation error, and
exercises the token → users → token switch with processes left running. Run it
with `nats-server` in `PATH`:

```sh
cargo build -p kanade-backend -p kanade-agent -p kanade
cargo test -p kanade-agent --test nats_role_conformance -- --ignored --skip gate3:: --skip publisher_trust_agent::windows:: --skip typed_deploy_production::
```

The switch scenario needs a signal-driven reload and runs on Unix only; the
rest also runs on Windows in CI. The skipped Windows publisher trust cases (Agent
sync, and the Backend mirror end to end and under a real SCM stop) need an
elevated shell and a release Backend, and run through
`python scripts/ci/magi-e2e.py --windows-publisher-trust`. Re-run the test
after any edit to the block.

**The broker holds hashes only.** The template's passwords are
`$KANADE_NATS_<ROLE>_PASSWORD_HASH` references to bcrypt (`$2a$`) hashes; the
plaintext stays on each role's own hosts, where `deploy-agent.ps1` /
`deploy-backend.ps1` (or the shell setup scripts) already write it. Mint a hash
without echoing the password or leaving it in history or a file:

```sh
scripts/ops/nats-password-hash.sh        # or nats-password-hash.ps1; wraps `nats server passwd`
```

Use the default bcrypt cost **8** with a long random password (32 random
alphanumeric characters recommended). See [Choosing the bcrypt cost](book/src/operations/nats-user-switch.md#choosing-the-bcrypt-cost)
for measurements and how to re-measure on the broker host.

**The two switches**

| | Windows (`deploy-nats.ps1`) | Linux (`setup.sh`) |
|---|---|---|
| to users | `-UseNatsUsers` with `-AgentPasswordHash`, `-BackendPasswordHash`, `-BreakglassPasswordHash` (or the `KANADE_NATS_<ROLE>_PASSWORD_HASH` variables) | `KANADE_NATS_AUTH_MODE=users` with the same three variables |
| installs | the installed `nats-server.conf` with its `authorization` block replaced by `include "nats-server.users.conf"`, plus that file (the template with the hashes substituted as quoted strings); both SYSTEM + Administrators only | the same two files in `/etc/kanade`, the hashes in the broker's own `nats.env` (0600, next to the token, never plaintext or another role's credential) |
| to token (revert) | `-UseNatsToken -NatsToken '<token>'`: restores the shipped token block, substitutes the token, removes the users file | `KANADE_NATS_AUTH_MODE=token`: reinstalls the token config, drops the hashes from `nats.env` |
| remembered | no: without a switch the script behaves as before | yes: recorded in `/etc/kanade/nats-auth-mode` (root only); a plain re-run keeps installing the recorded mode |
| takes effect | the script's existing stop / start of the service (`-NoStart` to defer) | not until you run `systemctl restart nats-server`; `setup.sh` only `enable --now`s |

Hashes that are not `$2a$` bcrypt (plaintext, `$2y$`, anything with a quote or
backslash) are refused before any file changes. A revert puts the *shipped*
`authorization` block back, so hand edits made inside that block are not
restored.

> **The switch is atomic.** A config cannot carry both a token and users, and
> once users exist a client presenting a token is rejected. Every agent,
> backend and CLI host must already hold a user pair (`NatsUser` /
> `NatsPassword`) before the broker flips, or it is locked out. The readiness
> procedure is documented separately; follow it first.

**Switching a live fleet is a manual procedure, never automated.** The broker
cannot accept the token and the users at once, so a host without a working
user pair is locked out the moment it flips, and looks just like a powered-off
one. Follow [Switching the broker to role-level users](book/src/operations/nats-user-switch.md)
— readiness check, snapshot, switch, compare, revert — which uses
`scripts/ops/nats-switch-check.ps1` (backend API only, never the broker).

#### Seeing which credential each host actually used

Provisioning a credential and a host *presenting* it are different facts,
and only the second one is worth acting on. The backend polls the broker's
monitoring endpoint (`/connz`) every 60 s and records, per host, the NATS
user its live connection authenticated as — reported by NATS, not by the
agent, because a host kitted from a stale image is exactly the one whose
own account of itself cannot be trusted (#1270). It surfaces on
`GET /api/agents` as `nats_user`, with `nats_user_since` marking when that
last changed:

| value | meaning |
| --- | --- |
| *(absent)* | never correlated — no live connection seen, or the agent predates #1270 and announces no pc_id. **Unknown, not "old credential".** |
| `shared-token` | the single fleet-wide token. The migration queue. |
| `no-auth` | the broker authenticated nobody (no `authorization` block). |
| `unknown` | connected, credential unnameable without printing a secret. |
| anything else | the NATS username, verbatim. |

```powershell
# How many hosts are still on the shared token?
(irm http://<backend>/api/agents -Headers $h) |
  Group-Object nats_user | Select-Object Count, Name
```

Under today's token auth every host that *correlates* lands in the one
`shared-token` bucket — hosts whose agent announces no pc_id stay absent,
and a connection the backend cannot vouch for reads `unknown`. That is the
endpoint's answer rather than a shortcut: nats-server reports which
credential a connection authenticated with, and for token auth it reports
only that a token was used (`[REDACTED]`, measured on 2.14.3). A `users`
split is what makes the answer per-role — and the value is never stored raw
regardless, because whether the broker hides a credential is the broker
build's choice, not this code's.

Treat the monitoring port as sensitive: it enumerates every connection, its
IP and its subscriptions, and NATS provides no authentication for it. Both
shipped broker configs bind it to loopback (`http: "127.0.0.1:8222"`), which
is right for the usual deploy where the backend runs on the broker host —
note that the bare `http_port: 8222` form listens on **all** interfaces. If
you split backend and broker across hosts, widen the bind to a management
interface and set `monitor_url` to match.

Set `[nats] monitor_url` in `backend.toml` if monitoring does not live at
`http://<nats-host>:8222`. If it is unreachable or switched off, the
projection simply stops updating: values already recorded are kept (they
remain the best answer about each host), and a host that was never
correlated stays empty until the first successful poll.

For multi-tenant / per-agent identity (NKeys, NATS JWT, mTLS), see
[spec §2.7.1](https://github.com/kanadehq/kanade/blob/main/docs/SPEC.md).
Stick with the shared token while operating ≤ ~1000 hosts.

## Dev workflow

```powershell
cargo make check       # fmt-check + clippy + test + lock-check (same as CI)
cargo make fmt         # apply formatting
cargo make on-add      # renri post_create hook (apm install + vcs fetch)
```

The workspace pins `[profile.dev] debug = "line-tables-only"` because
Windows MSVC `link.exe` hits `LNK1318` (PDB record limit) once axum +
sqlx + reqwest + tokio-cron-scheduler + jsonwebtoken all sit in one
workspace; line-tables-only keeps backtraces useful without exploding
the PDB.

### Integration tests (kanade-agent)

`crates/kanade-agent/tests/offline_boot.rs` exercises the offline-
tolerant boot path from #137 end-to-end by spawning a real
`nats-server` and the agent binary. The tests are `#[ignore]`-gated
so `cargo test` (and `cargo make check`) stays fast for local dev
without needing `nats-server` on every machine. The dedicated
[`Integration` workflow] installs `nats-server` per runner (Linux /
macOS / Windows) and opts in via `--ignored`.

To run them locally, install `nats-server` first:

| Platform | Command                              |
|----------|--------------------------------------|
| Windows  | `scoop install nats-server`          |
| macOS    | `brew install nats-server`           |
| Linux    | [GitHub release], or your distro's package manager |

Then:

```powershell
cargo test -p kanade-agent --test offline_boot -- --ignored --nocapture
```

Total runtime is ~30 s. Each test spawns its own broker on a free
port and a fresh agent process with a temp `agent.toml`, asserts
either "agent stays alive without broker" or "agent's heartbeat
arrives within timeout" depending on the case, and tears everything
down on Drop. If `nats-server` isn't on `PATH`, each test logs a
clear "skipping" message instead of panicking.

[GitHub release]: https://github.com/nats-io/nats-server/releases
[`Integration` workflow]: ./.github/workflows/integration.yml

## Production install layout

`cargo install` drops the binaries under `~/.cargo/bin/` (user-local).
For a real deployment, copy them into the spec §2.11 layout and register
a service so they survive reboots.

### Path layout

```text
Windows                                    Linux
C:\Program Files\Kanade\                   /usr/local/bin/
  ├── kanade-agent.exe                       ├── kanade-agent
  ├── kanade-backend.exe                     ├── kanade-backend
  ├── kanade.exe                             ├── kanade
  └── nats-server.exe                        └── nats-server

C:\ProgramData\Kanade\config\              /etc/kanade/
  ├── agent.toml                             ├── agent.toml
  ├── backend.toml                           ├── backend.toml
  └── nats-server.conf  (hardened ACL)       └── nats-server.conf

C:\ProgramData\Kanade\data\                /var/lib/kanade/
  ├── state.db        (agent)                ├── state.db
  ├── outbox\         (agent)                ├── outbox/
  ├── staging\        (self-update)          ├── staging/
  ├── backend.db      (backend)              ├── backend.db
  ├── certs\                                 ├── certs/
  └── nats\           (JetStream data)       └── nats/

C:\ProgramData\Kanade\logs\                /var/log/kanade/
  ├── agent.log                              ├── agent.log
  ├── backend.log                            ├── backend.log
  └── nats-server.log                        └── nats-server.log
```

### Config discovery

The agent and backend look up their service config file in this order (no cwd
fallback — too easy to load the wrong file by accident):

1. `--config <path>` CLI flag (always honored, even if the file
   doesn't exist — that's the caller's choice).
2. Environment variable: `KANADE_AGENT_CONFIG` for `kanade-agent`,
   `KANADE_BACKEND_CONFIG` for `kanade-backend`. Non-empty value
   wins.
3. `<config_dir>/<basename>`:
   - Windows: `%ProgramData%\Kanade\config\agent.toml`
   - Linux / macOS: `/etc/kanade/agent.toml` (or `backend.toml`)

If none of the three is reachable, the binary exits with a message
listing every option an operator can use to fix it.

### Install scripts (Windows, recommended)

PowerShell scripts under
[`scripts/`](https://github.com/kanadehq/kanade/blob/main/scripts/)
handle the whole "drop a folder onto the target, run as Admin" path
— no Rust toolchain, no bun, no git required on the deploy host:

```powershell
# 1. On any Windows box (no dev tooling needed): pull pre-built
#    binaries straight from GitHub Releases via Invoke-WebRequest
#    and assemble one stage folder per role under .\dist\.
PS> .\scripts\build-release.ps1
# → dist\agent\, dist\backend\, dist\nats\
#   each contains: <role>.exe, <role>.{toml,conf}, deploy-<role>.ps1
#
# Variants:
#   -Roles agent,backend           # skip nats
#   -NatsVersion 2.11.10           # pin a specific NATS broker tag
#   -FromSource                    # compile from this checkout (cargo + bun required)
#   -FromCrates                    # install from crates.io (cargo required)
#   -Zip                           # also produce dist\<role>.zip

# 2. Copy each stage folder onto the target host (xcopy, robocopy,
#    scp, USB stick — whatever fits your environment).

# 3. On the target host, run the matching script as Administrator:
#    (<your-fleet-token> is one you generated — see "NATS authentication";
#     the value in configs/nats-server.conf is a public placeholder.)
PS> .\deploy-nats.ps1     -NatsToken '<your-fleet-token>'    # broker host (run once)
PS> .\deploy-agent.ps1    -NatsToken '<your-fleet-token>'    # every endpoint
PS> .\deploy-backend.ps1  -NatsToken '<your-fleet-token>' `
                          -StaticToken '<api-token>'                # admin box
```

Re-running the script upgrades the binary in place and preserves
the edited config. Pass `-ForceConfig` to overwrite the installed
config from the source folder, or `-NoStart` to skip the
post-install service start.

### Windows Service registration (sc.exe)

If you'd rather not use the deploy scripts (or want to understand
exactly what they do), here are the equivalent manual commands:

```powershell
# Stage the binaries
New-Item -ItemType Directory -Force 'C:\Program Files\Kanade'
Copy-Item "$env:USERPROFILE\.cargo\bin\kanade-agent.exe"   'C:\Program Files\Kanade\'
Copy-Item "$env:USERPROFILE\.cargo\bin\kanade-backend.exe" 'C:\Program Files\Kanade\'

# Stage the config (review + edit first)
New-Item -ItemType Directory -Force 'C:\ProgramData\Kanade\config'
Copy-Item .\configs\agent.toml   'C:\ProgramData\Kanade\config\'
Copy-Item .\configs\backend.toml 'C:\ProgramData\Kanade\config\'

# Register the agent as a service running under LocalSystem.
sc.exe create KanadeAgent `
  binPath= '"C:\Program Files\Kanade\kanade-agent.exe"' `
  start= auto `
  obj= LocalSystem `
  DisplayName= "Kanade Endpoint Agent"
sc.exe failure KanadeAgent reset= 86400 actions= restart/60000/restart/60000/restart/60000

# Register the backend the same way.
sc.exe create KanadeBackend `
  binPath= '"C:\Program Files\Kanade\kanade-backend.exe"' `
  start= auto `
  obj= LocalSystem `
  DisplayName= "Kanade Backend"

sc.exe start KanadeAgent
sc.exe start KanadeBackend
```

### Linux systemd units

```ini
# /etc/systemd/system/kanade-backend.service
[Unit]
Description=Kanade Backend
After=network.target nats.service

[Service]
ExecStart=/usr/local/bin/kanade-backend
Restart=always
User=kanade
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now kanade-backend.service
```

For the agent, use the shipped `deploy/linux/systemd/kanade-agent.service`: it
runs as root and sets `KANADE_AGENT_DATA_DIR=/var/lib/kanade-agent`. The backend
unit above is a minimal manual example; the deployment bundle includes its own
service hardening and environment-file wiring.

## Scaffolded with kata

The skeleton (`AGENTS.md` / `Makefile.toml` / `clippy.toml` /
`rustfmt.toml` / `.github/workflows/*` / etc.) was applied via
[`github.com/yukimemi/pj-presets:rust-cli`](https://github.com/yukimemi/pj-presets)
through `kata init`. The Cargo workspace layout under `crates/` is
hand-written because the preset is single-crate by default; a
`pj-rust-workspace` layer is on the future TODO once the multi-crate
patterns stabilise.

## License

MIT — see [LICENSE](https://github.com/kanadehq/kanade/blob/main/LICENSE).

The shipped binaries statically link their Rust dependencies, and
`kanade-backend` embeds the compiled SPA, so those third-party licences
travel with the artifacts:
[THIRD-PARTY-NOTICES.md](https://github.com/kanadehq/kanade/blob/main/THIRD-PARTY-NOTICES.md)
(generated by `cargo make notices`, kept current by the `Licenses`
workflow). No dependency is under the GPL, the AGPL, or an LGPL-only
licence; a handful are under the file-scoped MPL-2.0, which the notices
file names explicitly.

[teravars]: https://github.com/yukimemi/teravars
