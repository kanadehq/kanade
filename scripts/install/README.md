# One-liner installation diagnostics

Each authenticated fetch of `/api/agents/installer.sh` or
`/api/agents/installer.ps1` creates an installation attempt UUID and a
one-hour, write-only reporting capability. The generated script reports
straight to HTTP, independently of NATS, agent registration and the issuing
user's session lifetime. The archive download still requires that user's
valid session. Each attempt permits one successfully generated archive download.
Unavailable releases or archive generation errors do not consume that download.
After a terminal installer outcome, obtain a **fresh one-liner** for every retry. Manually downloaded archives do not create
backend installation attempts.

Operators with the **Agent Install** page permission can select an attempt
in the page's **Installation logs** card. It refreshes every five seconds.
The authenticated APIs are:

- `GET /api/agents/install-attempts`: latest 100 attempts, issuer, platform,
  timestamps and status (never the reporting capability).
- `GET /api/agents/install-attempts/{id}`: ordered structured events with
  stage, outcome, exit code and backend receipt time.

Use a normal operator session's `Authorization: Bearer ...` header for both
APIs. Viewer accounts, including download-only accounts, cannot read logs;
Audit permission alone does not grant access.

`unreported` means the script has sent no event. `running` means progress
was received without a final result. After the one-hour reporting window,
either becomes `unknown`. Neither means failure: network loss, forced process
termination, or failure fetching the initial script can prevent reporting.
A failure fetching the initial script cannot have a script-generated event.
`succeeded` means installation, service startup and an authenticated NATS
handshake completed, **not** that backend registration was observed. Starting
a service alone is not enough: its offline-tolerant NATS client can keep
retrying rejected credentials while the process appears healthy. Historical
success records from older installers do not establish this connection check.
`failed` includes the last known stage and the original child exit code;
PowerShell exceptions (including UAC cancellation) use exit 1.
Placement, service-start and `connection_check` stages are collected from a
safe child-process file; only complete lines are collected during polling
and after exit.

After service startup, every platform runs the installed binary's
`--check-connection --config <installed-agent.toml>` diagnostic with the
installed service credentials, not credentials inherited from the caller.
Linux uses systemd's EnvironmentFile parser, macOS uses the launcher's
literal-value reader, and Windows uses the agent-role registry lookup.
The network check is bounded to ten seconds and neither starts the daemon
nor writes agent state/logs, subscribes to subjects, or publishes traffic.
It retains the normal user-credential probe and shared-token fallback policy.

| Diagnostic exit | Meaning | Reported `error_kind` |
| --- | --- | --- |
| 0 | Authenticated NATS handshake | None |
| 3 | Invalid configuration or incomplete credentials | `configuration_error` |
| 4 | Broker rejected authentication | `authentication_failed` |
| 5 | Network failure, unreachable broker, or timeout | `connection_failed` |

A failed check leaves the installed service in place, still able to reconnect,
but the installer exits nonzero and reports failure at `connection_check`.
If the diagnostic is `broker_loopback`, rerun a fresh one-liner from the
intended backend. The installer can repair a standard installed service
in place when its existing broker credentials match the bundle. It
replaces the loopback address, restarts the existing service, and checks
its connection. It does not replace the executable, service definition,
or credentials. If the connection check still fails, the repaired
address is retained for the next retry. Changing between different
non-loopback brokers or provisioning new credentials is not part of
this repair.
Fix the provisioning credentials or network before retrying with a fresh
one-liner. Windows `-NoStart` is explicitly staging-only and skips both service
startup and the connection check.

These setup scripts require an agent binary with `--check-connection`.
Publish matching agent releases for each platform before distributing the
updated installers. An older binary's unsupported-argument exit is a failure,
not a silently skipped check.

Only enumerated stages/outcomes/error causes, bounded sequence numbers and
integer exit codes are accepted. `error_kind` also distinguishes permission
denial, missing files, invalid archives, I/O failures, service failures, UAC
cancellation, HTTP failures and generic command failure. Windows classifies exception types,
fixed categories and numeric native codes; neither the message nor source text
is retained. The elevated child leaves the same safe classification in
`install-error-kind` and `install.log`, including manual ZIP installs.
When the connection check fails, the same HTTP event can carry a fixed
diagnostic code for the underlying failure. This distinguishes the installed
configuration, loopback destinations, authentication rejection, and available
transport errors such as DNS failure, connection refusal, and timeout.
Launch failure or an older agent without a diagnostic record is reported
separately. The operator sees the reason in **Installation logs** even when
NATS is unreachable, provided the HTTP report reaches the backend.
No command output, exception text, transcript, config,
environment or source lines are uploaded. Invalid/extra fields are rejected
instead of storing and attempting to mask potentially secret content.
Reports are limited to 1 KiB per request and 128 sequence positions per
attempt; this also bounds stored event content. Identical retries are
idempotent; conflicting duplicates, backwards sequences and changes to
terminal outcomes are refused. Gaps are accepted so a lost progress request
does not block the final outcome. Reporting is best effort with a short
network timeout and cannot replace the installer's failure exit code.

The one-liner displays the result in the original terminal and waits for Enter
when run interactively. On failure it shows the last stage, safe error kind and
exit code when available. If the script could not be fetched, the one-liner shows
a separate download failure; no attempt ID may be available. In PowerShell,
the command leaves the caller open and sets `$LASTEXITCODE` to the installer
status. For unattended automation, append `; exit $LASTEXITCODE` to return
that exact status rather than PowerShell's generic command failure code.
On Linux and macOS, paste the one-liner in Bash, Zsh, or Fish.
Turn off shell tracing and terminal recording before pasting:
the caller sees the token in the paste before the installer runs.

The console prints the attempt ID at startup. On failure it also prints the
location of `progress.jsonl` if available in the private temporary extraction
directory. If reporting fails on a successful installation, that directory is
retained too. The Windows child also writes fixed safe outcome
labels to `install.log`; raw transcripts are deliberately disabled. The
retained archive/config contains provisioning credentials: share only the
safe event files, and delete the directory after investigation. Never share
the generated script or its embedded credentials.

Attempts/events are retained for 30 days. Expired data is removed on script
issuance and log listing; detail reads exclude events older than 30 days.
If attempt creation fails (including telemetry retention/storage errors), the
backend still serves a local-only installer. It prints that backend installation
logging is unavailable, records safe events locally, and does not add an attempt
parameter to the authenticated archive URL. Its printed local attempt ID has no
backend record. This fallback retains local diagnostics even on success.

Data is local SQLite state, not re-projectable from NATS: a database wipe
also removes these diagnostics. HTTP ingress/access logs must not record
`X-Install-Key` or Authorization headers. The report capability cannot read
logs, download an archive, or report to another attempt.
