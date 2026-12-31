# Operations overview

Day-2 operations in kanade fall into two flows:

1. **Direct install** — drop binaries + config on a fresh host and
   register the Windows service. Used to bootstrap the first agent,
   the initial backend, and the NATS server. Scripts:
   `scripts/deploy/agent.ps1`, `scripts/deploy/backend.ps1`,
   `scripts/deploy/nats.ps1`. Run **manually** on the target host.

2. **Agent-mediated update** — once an agent is running, the agent
   itself can install / update other components on its own host
   without ssh / RDP. The operator publishes binaries + script
   bodies to the broker, then fires a job; the agent fetches,
   verifies, swaps, and restarts services. This is the bulk of
   day-2 operations.

The agent-mediated flow has the same shape regardless of what
you're updating:

```text
operator host ─► kanade CLI ─► backend HTTP API ─► NATS ─► agent
                    │                              │
                    ├── publish binary ────────────► fetches from
                    │   to OBJECT_APP_PACKAGES        OBJECT_APP_PACKAGES
                    ├── publish script ────────────► fetches from
                    │   to OBJECT_SCRIPTS             OBJECT_SCRIPTS
                    ├── register / update job ─────► reads job manifest
                    │                                 from `jobs` KV
                    └── exec job ──────────────────► PowerShell child
                                                      runs the script
```

The diagram shows the Windows installer jobs. Linux has bundle/setup scripts
and cross-platform agent rollout; see
[Linux deployment](https://github.com/kanadehq/kanade/blob/main/deploy/linux/README.md) and
[macOS agent deployment](https://github.com/kanadehq/kanade/blob/main/deploy/macos/README.md).

Component-specific guides:

- [kanade-backend](./agent-mediated-updates/backend.md) — the
  HTTP / projector binary
- [kanade-client](./agent-mediated-updates/client.md) — the Tauri
  end-user app
- [NATS server](./agent-mediated-updates/nats.md) — the broker
  itself (yes, you can update the broker over the broker)
- [kanade-agent itself](./agent-mediated-updates/agent-self.md) —
  the agent self-update path (different from the other three; it
  uses a dedicated rollout bucket, not the generic
  OBJECT_APP_PACKAGES + script pair)

## Enabling passkey sign-in

Use **Operator Settings → Server Settings → Passkeys** to configure and enable
WebAuthn. This is the only supported configuration path; passkeys are disabled
by default. Enter the externally trusted RP ID and HTTPS origins explicitly,
save, and check the effective state. Updates apply without a restart and
invalidate pending ceremonies across backend instances. See [configuration
reference](../reference/config.md#passkeys-webauthn) for validation rules,
credential management and multi-instance routing requirements. Existing
password/TOTP login and recovery continue to work.

## Windows foreground app usage

Upgrades leave collection off. Only enable it on a Windows test endpoint with
the console user's consent. Set `app_usage_mode` and `app_usage_accounts` on
that PC's Config scope (`pcs.<pc>`), never on a group or global scope. For
example, using a **synthetic** endpoint and SID:

```sh
kanade config set --pc synthetic-endpoint 'app_usage_mode=app+duration'
kanade config set --pc synthetic-endpoint 'app_usage_accounts={"S-1-5-21-1-2-3-1001":"app+duration"}'
```

Use the consenting Windows account's SID, not its display or logon name.
An endpoint ceiling and an explicit matching SID are both required. Each
accepts `off`, `app+duration`, or `app+duration+title`; the more restrictive
value wins. To stop collection for the endpoint, unset `app_usage_mode`.
To revoke a single account, delete it from `app_usage_accounts`.

- **Events → Operational timeline** shows confirmed foreground intervals.
  Unobserved intervals are gaps, not idle time. Short-lived window changes
  between confirmations may be missed. The agent does not inspect background
  windows or read browser URLs, screenshots, or input.
- **Analytics → Daily foreground app usage** adds observed duration by
  executable basename and UTC calendar day. Title changes do not affect
  totals. Existing `app_sample` reports are still point-sample estimates;
  ProcessPerf is still time-boxed CPU, memory, and I/O telemetry.
- **Window titles** require named NATS roles with the supplied ACLs, not
  shared-token mode. They are available only through an Events detail to an
  administrator and only while the PC still permits title collection. They
  expire within 24 hours of the observed title interval. Offline title retries
  use a bounded in-memory queue; stopping the agent or filling that queue can
  lose title details, not app durations. Empty details do not indicate a title
  was collected. Keep the volatile `OBS_APP_TITLES` stream out of backups.
  Titles are not available through Events export, SQL, Views, or Analytics.
- App spans are retained for 90 days and app-only daily totals for 365 days.
  Projector rebuilds can replay only the app history still on the broker.

For native smoke testing, use a disposable local account on the physical
console of an isolated Windows VM with no private windows open. Set
`KANADE_ISOLATED_CONSOLE_TEST=1` in that VM and run:

```sh
cargo test -p kanade-agent --test session_sensor running_console_sensor -- --ignored --nocapture
```

Leave the synthetic dialog open. At the prompt, lock the VM console for at
least five seconds, then unlock and refocus the dialog. This runs the actual
session-agent child without starting a service or contacting a broker, and
checks same-window captions, app-only frames, and the locked-console gap.
