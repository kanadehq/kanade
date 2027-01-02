mod agent_watchdog;
mod api;
mod audit;
mod auth;
mod cleanup;
mod command_key;
mod command_publisher;
mod controller;
mod deploy_dispatch;
mod deploy_gate;
mod deploy_preservation;
mod deploy_results;
mod deployment_artifacts;
mod http_error;
mod login_throttle;
mod mail;
mod mfa;
mod passkey;
mod projector;
mod publisher_trust_mirror;
mod scheduler;
mod shutdown;
mod support_unlock_config;
mod web;

#[cfg(target_os = "windows")]
mod service;

/// The name the backend registers with the Windows Service Control Manager
/// (`service.rs`) and that `scripts/deploy/backend.ps1` installs it under.
/// Outside `service.rs` because operator hints on every platform name it too.
pub(crate) const WINDOWS_SERVICE_NAME: &str = "KanadeBackend";

use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use clap::Parser;
use kanade_shared::config::{LogSection, load_backend_config};
use kanade_shared::default_paths;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::net::TcpListener;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Spawn a background projector task that retries with capped
/// exponential backoff on failure instead of permanently exiting.
///
/// Issue #1442: every projector previously did `if let Err(e) =
/// X::run(...).await { error!(...); }` inside a bare `tokio::spawn` —
/// a single startup failure (e.g. a JetStream consumer that can't be
/// created because the broker's own consumer metadata is corrupted)
/// permanently killed that projector for the rest of the process's
/// lifetime, with no retry and no restart. For the results projector
/// specifically this meant zero ExecResults were ever ingested again
/// until the next binary restart — silently, since the only symptom
/// was a slow buildup of reaped executions elsewhere.
///
/// `%e` (anyhow's `Display`) also only prints the top-level `.context()`
/// message, not the underlying cause — logging `{e:#}` instead surfaces
/// the full chain (e.g. the actual JetStream/NATS error), which is what
/// made this failure mode take manual JetStream API probing to diagnose
/// instead of being visible from the log alone.
///
/// `make` is called again on every retry so each attempt gets fresh
/// clones of whatever handles the projector needs (JetStream context,
/// pool, caches, ...) — a projector's `run` future is not reusable.
///
/// PR #1443 review: `run` returning `Ok(())` is NOT treated as a clean
/// shutdown — every supervised projector's `run` is a `while let
/// Some(msg) = messages.next().await { ... }` loop with no other
/// return path, so `Ok(())` only happens when the underlying
/// subscription/consumer stream itself ends (e.g. broker restart,
/// consumer deleted out from under it). Breaking out of the retry
/// loop there would silently reproduce this issue's exact failure
/// mode, just triggered by a stream end instead of a create error.
/// So both arms retry; only the log level and backoff-reset
/// eligibility differ.
fn spawn_retrying_projector<F, Fut>(
    tasks: &mut shutdown::BackendResources,
    name: &'static str,
    mut make: F,
) where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    const INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);
    const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);
    // A run that stays up at least this long before failing again is
    // treated as a fresh problem rather than continued instability —
    // otherwise a projector that flakes for a few minutes at broker
    // boot (ratcheting backoff up towards MAX_BACKOFF) and then runs
    // cleanly for weeks would inherit that elevated backoff on its
    // next, unrelated failure instead of retrying quickly.
    const STABLE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
    tasks.spawn(async move {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let started = std::time::Instant::now();
            match make().await {
                Ok(()) => warn!(
                    projector = name,
                    retry_in_secs = backoff.as_secs(),
                    "projector stream ended — reconnecting",
                ),
                Err(e) => error!(
                    error = %format!("{e:#}"),
                    projector = name,
                    retry_in_secs = backoff.as_secs(),
                    "projector exited — retrying",
                ),
            }
            if started.elapsed() >= STABLE_AFTER {
                backoff = INITIAL_BACKOFF;
            }
            tokio::time::sleep(backoff).await;
            backoff = next_backoff(backoff, MAX_BACKOFF);
        }
    });
}

/// Doubling backoff with a hard cap. Mirrors
/// `kanade_agent::nats_retry::next_backoff`'s shape (same doubling +
/// cap contract, no jitter here since this backs off a single
/// long-lived background task rather than a fleet of agents that
/// could otherwise hit the broker in lockstep).
fn next_backoff(current: std::time::Duration, cap: std::time::Duration) -> std::time::Duration {
    current.saturating_mul(2).min(cap)
}

#[cfg(test)]
mod spawn_retrying_projector_tests {
    use super::next_backoff;
    use std::time::Duration;

    #[test]
    fn next_backoff_doubles_then_caps() {
        let cap = Duration::from_secs(60);
        let mut backoff = Duration::from_secs(1);
        let mut seen = Vec::new();
        for _ in 0..8 {
            backoff = next_backoff(backoff, cap);
            seen.push(backoff.as_secs());
        }
        assert_eq!(seen, vec![2, 4, 8, 16, 32, 60, 60, 60]);
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "kanade-backend",
    about = "kanade backend (axum + SQLite projector)",
    version
)]
struct Cli {
    /// Path to backend.toml. When unset, the backend looks at
    /// $KANADE_BACKEND_CONFIG, then `<config_dir>/backend.toml` (see
    /// kanade_shared::default_paths::config_dir).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

/// Operator subcommands. Absent = run the backend service (the default,
/// and what the Windows SCM invokes via the installed binPath).
#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Print the fully-resolved `[db] sqlite_path` (after teravars
    /// rendering — `env()`, `is_windows()`, `vars.*` self-reference) to
    /// stdout and exit. `deploy-backend.ps1 -WipeDb` calls this so the
    /// wipe targets the exact file the backend opens, instead of
    /// re-deriving the path with a divergent default that silently
    /// misses a templated / non-default (e.g. `E:\…`) location.
    ResolveDbPath,
    /// Initialize the publisher trust current value in a pristine, admin-created stream.
    /// On Windows, run it from an elevated administrator prompt.
    PublisherTrustInit,
    /// #582 Phase 4: exit non-zero if `version` is quarantined by the
    /// boot sentinel (it crash-looped on a prior boot and was rolled
    /// back). The backend deploy script calls this BEFORE swapping a
    /// new binary in, so a known-bad version is refused at deploy time
    /// instead of crash-looping the service again. Exit 0 = safe to
    /// deploy, exit 3 = quarantined.
    CheckQuarantine {
        /// The version about to be deployed.
        version: String,
    },
    /// #582 Phase 4: arm the boot sentinel right before a deploy swaps
    /// the binary in. Snapshots the CURRENTLY-INSTALLED (outgoing,
    /// known-good) exe to `<exe>.last-good` and writes a sentinel for
    /// `new_version`, so if the new binary crash-loops on boot the
    /// service auto-rolls-back to the snapshot. Without this the deploy
    /// path never arms the sentinel and `check_on_boot` is a no-op
    /// (nothing gets counted or quarantined). The deploy script runs the
    /// STAGED (new) binary — which always carries this subcommand — and
    /// points it at the installed exe path that is about to be
    /// overwritten.
    ArmForSwap {
        /// The version about to be deployed (the staged/new binary).
        new_version: String,
        /// The installed exe path the service runs from. Its current
        /// (outgoing) contents are snapshotted to `<exe>.last-good`
        /// before the deploy overwrites it; `<exe>.last-good` also fixes
        /// where `check_on_boot` looks for the rollback target.
        installed_exe: PathBuf,
    },
    /// Rebuild the projector SQLite DB from JetStream replay on next boot,
    /// preserving accounts, permission groups, passkeys and permanent job
    /// completions and typed deployment state. Rebuilds and restores in one
    /// transaction. Resolves the DB using the service's --config.
    /// `deploy-backend.ps1 -WipeDb` delegates here; raw DB deletion loses
    /// durable data that stream replay cannot reconstruct.
    WipeProjector,
    /// #1165: mint this backend's command-signing keypair.
    ///
    /// Runs **here**, on the backend host, rather than in the `kanade` CLI:
    /// the private key is born where it will live and never crosses a wire or
    /// an operator's shell history. The CLI deliberately holds no signing key
    /// — that is the property the whole design rests on.
    ///
    /// Writes the private key to `HKLM\SOFTWARE\kanade\backend` on Windows
    /// (the key `deploy-backend.ps1` already hardens to SYSTEM +
    /// Administrators) or to `/etc/kanade/kanade.env` on Linux (the service's
    /// mode-0600 environment file), and prints only the public half, plus the
    /// ready-to-distribute keyring entry for agents.
    #[command(name = "command-key-generate")]
    KeyGenerate {
        /// Prepare a replacement for an existing signing key. It is stored as
        /// the *next* key beside the current one, which stays the key the
        /// backend signs with across any number of restarts until
        /// `command-key-activate`. Without this, an existing key is left
        /// alone — silently replacing the fleet's signer would make every
        /// agent report an unknown key at once.
        #[arg(long)]
        rotate: bool,
        /// With --rotate: replace the current key at once instead of preparing
        /// a next key. Only for a leaked or lost key — agents that require
        /// signed commands refuse everything until they hold the new key.
        #[arg(long, requires = "rotate")]
        now: bool,
        /// Key id agents will match against. Defaults to a date-stamped one,
        /// because a rotation needs the old and new to coexist on one ring.
        #[arg(long)]
        kid: Option<String>,
    },
    /// #1721: back the command-signing key up into a passphrase-encrypted
    /// file. The passphrase is read from a hidden prompt (asked twice) or
    /// from stdin. Records the key's fingerprint as backed up.
    #[command(name = "command-key-export")]
    KeyExport {
        /// File to create. An existing file is never overwritten.
        #[arg(long)]
        out: PathBuf,
    },
    /// #1721: make the next key prepared by `command-key-generate --rotate`
    /// the current one and remove the old private key. Takes effect at the
    /// next backend restart. Shows how many PCs report the next key first and
    /// asks for confirmation. Resolves the DB using the service's --config.
    #[command(name = "command-key-activate")]
    KeyActivate {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// #1721: discard the next key prepared by `command-key-generate
    /// --rotate`. The current key is untouched.
    #[command(name = "command-key-discard")]
    KeyDiscard,
    /// #1721: restore the command-signing key from a `command-key-export`
    /// file onto this backend.
    #[command(name = "command-key-import")]
    KeyImport {
        file: PathBuf,
        /// Overwrite a different key already present on this host.
        #[arg(long)]
        replace: bool,
    },
}

/// Top-level entry point.
///
/// Mirrors kanade-agent's main: on Windows we probe the Service
/// Control Manager first and run as a real service if SCM is
/// driving us; otherwise we fall through to console mode. Non-
/// Windows targets always run in console mode.
fn main() -> Result<()> {
    // Operator subcommands short-circuit BEFORE the Windows service
    // probe — they're console-invoked (e.g. by deploy-backend.ps1) and
    // must print + exit, not try to dispatch as a service. SCM starts
    // the service with no subcommand, so the default path is unchanged.
    let cli = Cli::parse();
    if let Some(cmd) = &cli.command {
        return match cmd {
            Command::ResolveDbPath => print_resolved_db_path(cli.config.as_deref()),
            Command::PublisherTrustInit => {
                publisher_trust_mirror::initialize(cli.config.as_deref())
            }
            Command::CheckQuarantine { version } => check_quarantine(version),
            Command::ArmForSwap {
                new_version,
                installed_exe,
            } => arm_for_swap(new_version, installed_exe),
            Command::WipeProjector => wipe_projector(cli.config.as_deref()),
            Command::KeyGenerate { rotate, now, kid } => {
                command_key_generate(*rotate, *now, kid.as_deref())
            }
            Command::KeyActivate { yes } => command_key_activate(cli.config.as_deref(), *yes),
            Command::KeyDiscard => command_key_discard(),
            Command::KeyExport { out } => command_key_export(out),
            Command::KeyImport { file, replace } => command_key_import(file, *replace),
        };
    }

    // #582 Phase 4: boot sentinel on the SERVICE path only (subcommands
    // short-circuited above) — before the service dispatcher, config,
    // DB, or JetStream bootstrap, so a binary that crash-loops on boot
    // (exactly the #573 regression that caused the 2026-06-11 outage)
    // is rolled back to last-good instead of looping forever.
    //
    // CAVEAT: the backend, unlike the agent, has a SQLite DB. If the
    // failed release also ran forward migrations, rolling back to an
    // older binary can hit "migration applied but missing in source"
    // (the 0.43.48 rollback block during the incident) — last-good then
    // also fails to boot. The sentinel is still strictly better than a
    // crash loop (it tries, quarantines, and logs CRITICAL for the
    // operator); pairing it with a deploy-time DB snapshot is tracked
    // as a follow-up in #582.
    // Resolve the exe once. A failure here must NOT silently skip the
    // rollback decision (that would let a crash-looping binary boot
    // unchecked) — surface it. Tracing isn't up yet on this path, so the
    // note goes to stderr like the rollback message below.
    match std::env::current_exe() {
        Ok(exe) => {
            use kanade_shared::boot_sentinel::{BootDecision, BootSentinel, DEFAULT_MAX_ATTEMPTS};
            let sentinel =
                BootSentinel::new(&default_paths::data_dir(), exe, env!("CARGO_PKG_VERSION"));
            if let BootDecision::RolledBack { from } = sentinel.check_on_boot(DEFAULT_MAX_ATTEMPTS)
            {
                eprintln!(
                    "boot sentinel: {from} crash-looped on boot — rolled back to last-good; \
                     exiting (1) for restart"
                );
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!(
                "boot sentinel: current_exe() failed ({e}) — skipping crash-loop rollback \
                 check this boot; proceeding unguarded"
            );
        }
    }

    #[cfg(target_os = "windows")]
    {
        match service::try_run_as_service() {
            Ok(()) => return Ok(()),
            Err(e) if service::is_not_under_scm(&e) => {
                // Not started by SCM — fall through to console mode.
            }
            Err(e) => return Err(anyhow::anyhow!("service dispatcher failed: {e}")),
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    let result = runtime.block_on(run_backend(shutdown::console_signal()));
    #[cfg(windows)]
    shutdown::drop_runtime(runtime);
    result
}

/// `resolve-db-path` subcommand: load the config exactly as the running
/// backend does and print the rendered `[db] sqlite_path` to stdout.
/// Synchronous + deliberately NO tracing init — stdout must carry only
/// the path so callers (deploy-backend.ps1 -WipeDb) can consume it
/// verbatim; any failure returns `Err`, which Rust prints to stderr and
/// exits non-zero, and the caller refuses to wipe rather than guessing.
fn print_resolved_db_path(config: Option<&Path>) -> Result<()> {
    let cfg_path = default_paths::find_config(config, "KANADE_BACKEND_CONFIG", "backend.toml")?;
    let cfg =
        load_backend_config(&cfg_path).with_context(|| format!("load config from {cfg_path:?}"))?;
    println!("{}", cfg.db.sqlite_path);
    Ok(())
}

/// One row of the durable `users` table, captured verbatim so a wipe can
/// restore accounts (incl. their original timestamps) byte-for-byte.
/// Timestamps are read as TEXT to round-trip them unchanged.
#[derive(sqlx::FromRow)]
struct UserRow {
    username: String,
    password_hash: String,
    role: String,
    disabled: i64,
    must_change_pw: i64,
    /// #770 contact email. `None` for accounts captured from a pre-email
    /// DB (the column didn't exist yet) — preserved across the wipe so a
    /// migration-driven wipe doesn't drop everyone's address.
    email: Option<String>,
    /// #1008 page allow-list (raw JSON TEXT). `None` = unrestricted, or an
    /// account captured from a pre-`allowed_features` DB — preserved across
    /// the wipe so a migration-driven wipe doesn't silently reset everyone's
    /// page restriction back to unrestricted.
    allowed_features: Option<String>,
    /// #1008 Phase 3 permission-group membership. `None` = no group (or an
    /// account captured from a pre-`permission_group` DB) — preserved so a
    /// wipe doesn't drop everyone's group assignment.
    permission_group: Option<String>,
    /// #1192 TOTP secret (base32). `None` = MFA off, or an account captured
    /// from a pre-`totp_secret` DB — preserved across the wipe so a
    /// migration-driven wipe doesn't silently disable MFA for everyone.
    totp_secret: Option<String>,
    /// Enrollment generation belongs to this account incarnation, not the projector.
    passkey_enrollment_epoch: String,
    created_at: String,
    updated_at: String,
}

/// One row of the durable `permission_groups` table (#1008 Phase 3), captured
/// so a wipe can restore the groups accounts reference. Like `users`, this
/// table is SQLite-only (not projector-derived from NATS), so a blind wipe
/// would lose it.
struct PermGroupRow {
    name: String,
    features: String,
    created_at: String,
    updated_at: String,
}

/// Credentials are durable account state, including counters and user handles.
#[derive(sqlx::FromRow)]
struct PasskeyRow {
    id: i64,
    username: String,
    user_uuid: String,
    credential_id: String,
    passkey: String,
    name: String,
    created_at: String,
    last_used_at: Option<String>,
}

#[derive(sqlx::FromRow)]
struct JobCompletionRow {
    job_id: String,
    pc_id: String,
    version: Option<String>,
    last_success_at: String,
}

#[derive(Default)]
struct DurableSnapshot {
    users: Vec<UserRow>,
    groups: Vec<PermGroupRow>,
    passkeys: Vec<PasskeyRow>,
    completions: Vec<JobCompletionRow>,
    deployments: deploy_preservation::Snapshot,
}

/// Decide the `kid` for a generate run, and refuse the two ways it can wreck
/// a fleet.
///
/// Pure, and separate from the registry, because `read_hklm_value` returns
/// `None` on non-Windows — a test that reached through the registry would
/// assert nothing at all on CI, which is where these guards most need to be
/// held. Same lesson as extracting the transition rule in #1171: the decision
/// and the I/O have to come apart before the decision can be tested.
fn resolve_kid(
    key_exists: bool,
    existing_kid: Option<&str>,
    rotate: bool,
    requested: Option<&str>,
    today: &str,
    location: &str,
) -> Result<String, String> {
    if key_exists && !rotate {
        return Err(format!(
            "a command-signing key already exists at {location}. Pass --rotate to prepare a \
             replacement beside it: the backend keeps signing with the current key until \
             `command-key-activate`, and agents keep accepting the old key until you retire it \
             from their keyring, which is what makes a rotation safe."
        ));
    }

    let kid = requested
        .map(str::to_owned)
        // Date-stamped so a rotation produces a distinguishable second entry:
        // two keys must coexist on one ring for the window in which some
        // agents have the new one and some do not.
        .unwrap_or_else(|| format!("backend-{today}"));

    // Rotating twice in a day would otherwise mint a second, different key
    // under an id agents already trust — every agent would then hold one
    // public key under that id and receive signatures from another, reporting
    // a bad signature fleet-wide and looking exactly like a forgery.
    if rotate && existing_kid == Some(kid.as_str()) {
        return Err(format!(
            "the new key would reuse the id {kid}, which already names the current key. Two \
             different keys must never share an id — agents match signatures to a key by it. \
             Pass an explicit --kid."
        ));
    }

    Ok(kid)
}

/// #1155/#1165: registry value a genuinely fresh install's deploy script
/// writes — and ONLY that script writes — to say "mint a signing key on
/// first boot." See [`decide_signing_bootstrap`] for why this, and not mere
/// key-absence, is the signal that gates auto-generation.
const REG_FRESH_INSTALL_MARKER: &str = "FreshInstallMarker";

/// What backend startup should do about the command-signing key, decided
/// from registry state alone — pure, and separate from the registry I/O for
/// the same reason [`resolve_kid`] is: `read_hklm_value` returns `None` on
/// non-Windows, so a test that reached through it would assert nothing on
/// CI, which is exactly where this decision most needs to be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigningBootstrapDecision {
    /// Mint a new keypair. Only reachable when NEITHER half of an existing
    /// pair is present AND the fresh-install marker is.
    Generate,
    /// A key already exists; the marker is stale (left over from a
    /// provisioning run whose backend then crashed before consuming it, or a
    /// marker copied onto an already-keyed host by mistake). Clear it
    /// without touching the key.
    ConsumeMarkerOnly,
    /// Nothing to do: no marker, and either both halves of a key are present
    /// (ordinary restart) or neither is (a host that has never been
    /// provisioned, or — the case this whole design exists to protect —
    /// one that lost its registry).
    Nothing,
    /// The key and its kid disagree on presence. `command_key_generate`
    /// writes the key first and the kid second (see its body), so this is
    /// the exact partial-write window: a previous run was interrupted
    /// between the two writes. Minting a new pair on top of that would
    /// either strand the orphaned half or silently replace a key some
    /// agents may already hold — refuse instead and let an operator
    /// resolve it by hand (`--rotate --now`, or restoring the missing half).
    Inconsistent,
}

/// Decide whether an unattended backend startup may mint a brand-new
/// command-signing keypair.
///
/// This is deliberately NOT "generate whenever the key is missing." Compare
/// the two hosts this function must tell apart:
///
///   * a box `deploy-backend.ps1` is provisioning for the very first time —
///     no key exists yet, and nothing should have to remember to run
///     `command-key-generate` by hand before the service can enforce
///     anything (day-1 hardening is the whole point of this feature);
///   * a box that HAD a key and lost it — reimaged, migrated, or the
///     registry hive got wiped by accident. No key exists here either.
///
/// Both present as `key_present = false` to a check that only looks at the
/// key. Minting fresh on the second host is the failure this function
/// exists to prevent: under `RequireSignedCommands=1` it mints a new `kid`
/// that not one agent in the fleet has been given yet, and every one of
/// them starts refusing every command, silently, with no operator action to
/// point at.
///
/// The signal that tells the two apart is `marker_present`
/// ([`REG_FRESH_INSTALL_MARKER`]) — written by `deploy-backend.ps1` ONLY
/// when the operator explicitly passes `-FreshInstall`, and by nothing else
/// ever. That is deliberate, not merely convenient: the marker is NOT
/// derived from local host state (e.g. "no backend.toml installed yet" —
/// an earlier version of this feature tried exactly that and was wrong).
/// The marker lives in the same registry hive as the signing key
/// (`HKLM\SOFTWARE\kanade\backend`), and a full OS reimage wipes the
/// ENTIRE system volume — the registry hive, `%ProgramData%`, everything
/// local — together. A reimaged fleet member therefore looks, from local
/// state alone, EXACTLY like a host that has never been provisioned:
/// no config file, no registry key, no marker. Any signal this function
/// could derive by inspecting the reimaged host itself is unable to tell
/// the two apart, which is exactly why the marker instead comes from a
/// human decision at deploy time — an operator who knows this host's
/// history passes `-FreshInstall` only for a box that has genuinely never
/// held a signing key the fleet trusts, and `deploy-backend.ps1` itself
/// refuses `-FreshInstall` outright when it finds an already-installed
/// `backend.toml` (see its `.PARAMETER FreshInstall`), which catches the
/// case of running it against a live, merely-upgrading host by mistake.
/// A host that lost its key without that explicit flag therefore presents
/// as `(marker_present=false, key_present=false)`, indistinguishable in
/// this function from an ordinary unprovisioned restart, and gets
/// `Nothing`, not `Generate`.
///
/// (A NATS/JetStream rebuild happening at the same time as a reimage — the
/// scenario that would matter if the signal instead lived in `agents_state`
/// or some other broker-side store — cannot produce a false positive here:
/// this function never looks at NATS at all. The registry is the only
/// input, and the registry is what a reimage actually destroys.)
///
/// The marker is consumed (cleared) by the caller on every branch except
/// `Inconsistent` — even `Nothing`, where a marker left over from some
/// other cause should not linger forever — so a startup only ever acts on
/// it once.
fn decide_signing_bootstrap(
    marker_present: bool,
    key_present: bool,
    kid_present: bool,
) -> SigningBootstrapDecision {
    match (key_present, kid_present) {
        (true, false) | (false, true) => SigningBootstrapDecision::Inconsistent,
        (true, true) => {
            if marker_present {
                SigningBootstrapDecision::ConsumeMarkerOnly
            } else {
                SigningBootstrapDecision::Nothing
            }
        }
        (false, false) => {
            if marker_present {
                SigningBootstrapDecision::Generate
            } else {
                SigningBootstrapDecision::Nothing
            }
        }
    }
}

/// The part of `command_key_generate` that actually mints and stores a
/// keypair, split out so both the operator subcommand and the unattended
/// startup auto-generate path share one write sequence rather than two that
/// could drift.
struct GeneratedSigningKey {
    public_key: String,
    fingerprint: String,
    entry: serde_json::Value,
}

/// Which slot of the store a generated key goes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySlot {
    /// Signed with from the next start: first key, `--rotate --now`.
    Current,
    /// Prepared beside the current key: `--rotate`.
    Next,
}

fn generate_and_store_signing_key(
    store: &command_key::Store,
    kid: &str,
    slot: KeySlot,
) -> Result<GeneratedSigningKey> {
    use kanade_shared::signing;

    let key = signing::generate_keypair().map_err(|e| anyhow::anyhow!(e))?;
    let secret = signing::encode_secret(&key);
    match slot {
        KeySlot::Current => store.save(&secret, kid)?,
        KeySlot::Next => store.save_next(&secret, kid)?,
    }
    let entry = signing::keyring_entry(kid, &key.verifying_key(), "backend");
    Ok(GeneratedSigningKey {
        public_key: signing::encode_public(&key.verifying_key()),
        fingerprint: signing::fingerprint(&key.verifying_key()),
        entry,
    })
}

/// Read the registry, apply [`decide_signing_bootstrap`], and act on it —
/// called once early in [`run_backend_inner`], before NATS, since this is
/// registry-only. Errors are logged and swallowed rather than propagated:
/// a failure here must never stop the backend from starting (an operator
/// can always fall back to `command-key-generate` by hand), but it must be
/// LOUD, because a fleet running `RequireSignedCommands=1` with no key at
/// all fails closed on every agent at once.
fn auto_generate_signing_key_on_fresh_install() {
    use kanade_shared::signing;

    let marker_present = matches!(
        kanade_shared::secrets::read_hklm_value(
            signing::REG_BACKEND_SUBKEY,
            REG_FRESH_INSTALL_MARKER
        )
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref(),
        Some("1" | "true" | "yes")
    );
    let key_present = kanade_shared::secrets::read_hklm_value(
        signing::REG_BACKEND_SUBKEY,
        signing::REG_SIGNING_KEY,
    )
    .is_some();
    let kid_present = kanade_shared::secrets::read_hklm_value(
        signing::REG_BACKEND_SUBKEY,
        signing::REG_SIGNING_KID,
    )
    .is_some();

    let clear_marker = || {
        if let Err(e) = kanade_shared::secrets::write_hklm_value(
            signing::REG_BACKEND_SUBKEY,
            REG_FRESH_INSTALL_MARKER,
            "0",
        ) {
            warn!(error = %e, "failed to clear FreshInstallMarker");
        }
    };

    match decide_signing_bootstrap(marker_present, key_present, kid_present) {
        SigningBootstrapDecision::Nothing => {}
        SigningBootstrapDecision::Inconsistent => {
            error!(
                key_present,
                kid_present,
                "command-signing registry state is inconsistent (the signing key and its kid \
                 disagree on presence) — refusing to auto-generate a new keypair on top of a \
                 half-written one; resolve by hand with `kanade-backend command-key-generate \
                 --rotate --now` (or restore the missing value) before enabling \
                 RequireSignedCommands"
            );
        }
        SigningBootstrapDecision::ConsumeMarkerOnly => {
            info!(
                "FreshInstallMarker is set but a command-signing key already exists — clearing \
                 the marker without touching the key"
            );
            clear_marker();
        }
        SigningBootstrapDecision::Generate => {
            // Not beside an operator's command-key operation. Without the lock
            // this start generates nothing and keeps the marker, so the next
            // start tries again.
            let _lock = match command_key::Store::Registry.lock() {
                Ok(lock) => lock,
                Err(e) => {
                    error!(error = %e, "cannot take the command-key lock; not generating a key this start");
                    return;
                }
            };
            let kid = format!("backend-{}", chrono::Utc::now().format("%Y%m%d"));
            match generate_and_store_signing_key(
                &command_key::Store::Registry,
                &kid,
                KeySlot::Current,
            ) {
                Ok(generated) => {
                    info!(
                        %kid,
                        fingerprint = %generated.fingerprint,
                        public_key = %generated.public_key,
                        keyring_entry = %generated.entry,
                        "auto-generated command-signing keypair on fresh install (#1155/#1165) — \
                         distribute the keyring_entry above to every agent's CommandKeys before \
                         turning on RequireSignedCommands fleet-wide"
                    );
                }
                Err(e) => {
                    error!(
                        error = %e,
                        "auto-generate command-signing keypair failed on fresh install — no key \
                         exists; run `kanade-backend command-key-generate` by hand"
                    );
                    // Do not consume the marker on failure: the next restart
                    // should retry rather than silently give up forever.
                    return;
                }
            }
            clear_marker();
        }
    }
}

/// Mint the backend's command-signing keypair (#1165).
///
/// The private key goes straight into the registry and is never printed —
/// stdout here is expected to be pasted into a terminal, a ticket, or a chat
/// window, and a secret that reaches any of those is no longer a secret.
/// What is printed is the public key and the exact keyring entry agents need,
/// so the operator distributes something correct by construction rather than
/// assembling JSON by hand that `parse_keyring` may reject — a malformed entry
/// takes the whole ring with it.
fn command_key_generate(rotate: bool, now: bool, kid: Option<&str>) -> Result<()> {
    let store = command_key::Store::platform();
    let (kid, generated, slot) = generate_into(
        &store,
        rotate,
        now,
        kid,
        &chrono::Utc::now().format("%Y%m%d").to_string(),
    )?;

    match slot {
        KeySlot::Next => {
            println!(
                "Wrote the new private key to {} as the NEXT key ({}). The current key is \
                 untouched: the backend keeps signing with it across any restart until you run \
                 {}.",
                store.describe(),
                store.protection(),
                command_key::ACTIVATE_COMMAND
            );
            println!(
                "Back both keys up now, so a restore after activation still works, and keep the \
                 file and passphrase offline: {}",
                command_key::EXPORT_COMMAND
            );
            println!(
                "Changed your mind? Discard the next key with: {}",
                command_key::DISCARD_COMMAND
            );
        }
        KeySlot::Current => {
            println!(
                "Wrote the private key to {} ({}).",
                store.describe(),
                store.protection()
            );
            println!("{}", store.restart_hint());
            println!(
                "It is not backed up yet. Back it up now and keep the file and passphrase \
                 offline: {}",
                command_key::EXPORT_COMMAND
            );
        }
    }
    println!();
    println!("kid:        {kid}");
    println!("public key: {}", generated.public_key);
    // Printed because it is the value an operator matches against, not one they
    // transcribe: it is what a correctly provisioned agent reports in
    // `command_keys`, so a host listing this kid with any other fingerprint
    // holds the wrong key and will refuse every command once enforcement is on
    // (#1229). Deriving it here rather than by hand keeps the fleet check
    // honest — a fingerprint computed from the same mistyped paste that wrote
    // the ring would agree with itself.
    println!("fingerprint: {}", generated.fingerprint);
    println!("identity:   {kid}:{}", generated.fingerprint);
    println!();
    println!("Add this entry to every agent's HKLM\\SOFTWARE\\kanade\\agent\\CommandKeys array:");
    println!("{}", serde_json::to_string_pretty(&generated.entry)?);
    println!();
    match (slot, now) {
        (KeySlot::Next, _) => println!(
            "Distribute it beside the current key (kanade-manifests: rotate-command-keys.ps1, \
             then the provision-command-keys job) and keep both on every ring. Activate only \
             once {} shows the PCs that matter report it; an agent holding only the previous \
             key reports command_signature_unknown_key after the switch.",
            command_key::ACTIVATE_COMMAND
        ),
        (KeySlot::Current, true) => println!(
            "The previous key is gone and the backend signs with this one from its next \
             restart. Agents that require signed commands and do not hold this key yet will \
             refuse EVERY command from then on — including the job that would deliver it. \
             Reach them with a job signed by the offline break-glass key, or by hand. Agents \
             that do not require signed commands keep working and report \
             command_signature_unknown_key until they hold it."
        ),
        // Names both outcomes because this path serves both cases: a
        // first-time mint leaves agents holding nothing (`unprovisioned`), a
        // host that lost its key leaves them holding another one
        // (`unknown_key`).
        _ => println!(
            "Distribute it to the whole fleet BEFORE the backend starts signing. An agent \
             holding no keys yet reports command_signature_unprovisioned; one holding another \
             key but not this one reports command_signature_unknown_key. Signing first would \
             raise one of those on every machine at once and teach everyone to ignore it."
        ),
    }
    Ok(())
}

/// The store-facing half of `command-key-generate`: refuse or pick the kid,
/// then mint and store into the slot the flags ask for. Split from the
/// printing so the refusals and the rotation are testable against a scratch
/// store.
fn generate_into(
    store: &command_key::Store,
    rotate: bool,
    now: bool,
    kid: Option<&str>,
    today: &str,
) -> Result<(String, GeneratedSigningKey, KeySlot)> {
    let _lock = store.lock()?;
    let existing = store.load()?;
    anyhow::ensure!(
        !existing.activation_pending,
        "an earlier command-key-activate was interrupted. Finish it first by running it again: \
         {}",
        command_key::ACTIVATE_COMMAND
    );
    if !existing.next.is_empty() {
        let which = existing
            .next
            .identity()
            .unwrap_or_else(|| "an incomplete one".to_string());
        anyhow::bail!(
            "a next command-signing key is already prepared ({which}). Activate it with {} or \
             discard it with {} first.",
            command_key::ACTIVATE_COMMAND,
            command_key::DISCARD_COMMAND
        );
    }
    let kid = resolve_kid(
        existing.current.secret.is_some(),
        existing.current.kid.as_deref(),
        rotate,
        kid,
        today,
        &store.describe(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    // Something in the current slot that this reader cannot use may still be
    // what the service signs with (systemd and this parser can disagree), so
    // a plain --rotate never writes over it; replacing it is --now's job.
    if rotate && !now && !existing.current.is_empty() && existing.current.identity().is_none() {
        anyhow::bail!(
            "the current command-signing key in {} is incomplete or unreadable here, so no \
             next key can be prepared beside it. The backend may still be signing with it \
             (compare GET /api/command-signing). To replace it deliberately, pass --rotate --now.",
            store.describe()
        );
    }
    // Preparing a key beside none has nothing to be next to: the first key is
    // simply the current one.
    let slot = if rotate && !now && existing.current.identity().is_some() {
        KeySlot::Next
    } else {
        KeySlot::Current
    };
    let generated = generate_and_store_signing_key(store, &kid, slot)?;
    Ok((kid, generated, slot))
}

/// `command-key-activate [--yes]` (#1721).
fn command_key_activate(config: Option<&Path>, yes: bool) -> Result<()> {
    let store = command_key::Store::platform();
    let keys = store.load()?;
    let mut confirmed = None;
    if !keys.activation_pending {
        let Some(identity) = keys.next.identity() else {
            anyhow::bail!(
                "no usable next command-signing key is prepared in {}. Prepare one with \
                 `kanade-backend command-key-generate --rotate`{}",
                store.describe(),
                if keys.next.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", after discarding the incomplete one with {}",
                        command_key::DISCARD_COMMAND
                    )
                }
            );
        };
        println!("next key:   {identity}");
        match read_next_key_coverage(config, &identity) {
            Ok(c) => println!(
                "{} PC(s) report the next key; {} do not ({} report a ring without it, {} \
                 never reported one). Counts are each PC's last heartbeat, so a PC offline since \
                 before the key was distributed counts as not holding it.",
                c.holding,
                c.not_holding(),
                c.lacking,
                c.unreported
            ),
            Err(e) => println!(
                "Could not read the backend database to count the PCs that hold the next key \
                 ({e:#}). How many do is UNKNOWN — check it before you go on."
            ),
        }
        println!(
            "After activation the old private key is removed. PCs that require signed commands \
             and do not hold the next key will refuse every command once the backend restarts."
        );
        confirm_activation(yes)?;
        confirmed = Some(identity);
    } else {
        println!("An earlier activation was interrupted; finishing it.");
    }
    // Bound to the key just shown: another administrator may have replaced
    // the next key while this one was waiting for an answer.
    let done = store.activate(confirmed.as_deref())?;
    println!(
        "{} is now the current command-signing key in {}; the old private key is removed.",
        done.identity,
        store.describe()
    );
    println!(
        "The running backend still signs with the old key. It switches at the next restart. {}",
        store.restart_hint()
    );
    println!(
        "Export a fresh backup now: {}. Retire the old public key from agents' rings once \
         every PC reports the new one.",
        command_key::EXPORT_COMMAND
    );
    Ok(())
}

/// Ask before activating. `--yes` skips only the question; without it a
/// non-interactive stdin is refused rather than read as a yes.
fn confirm_activation(yes: bool) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    if yes {
        return Ok(());
    }
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "refusing to activate without confirmation: stdin is not a terminal. Pass --yes to \
         confirm non-interactively."
    );
    print!("Activate the next key? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    anyhow::ensure!(
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        "not activated; nothing changed"
    );
    Ok(())
}

/// Count the PCs whose last reported ring holds `identity`, from the
/// backend's own DB, opened read-only.
fn read_next_key_coverage(config: Option<&Path>, identity: &str) -> Result<command_key::Coverage> {
    let cfg_path = default_paths::find_config(config, "KANADE_BACKEND_CONFIG", "backend.toml")?;
    let cfg =
        load_backend_config(&cfg_path).with_context(|| format!("load config from {cfg_path:?}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build current-thread runtime")?;
    let rows = runtime.block_on(read_command_keys(&cfg.db.sqlite_path))?;
    Ok(command_key::coverage(
        rows.iter().map(Option::as_deref),
        identity,
    ))
}

async fn read_command_keys(db_path: &str) -> Result<Vec<Option<String>>> {
    use std::str::FromStr;
    let options = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{db_path}"))
        .with_context(|| format!("parse sqlite path {db_path}"))?
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("open {db_path}"))?;
    let rows = sqlx::query_scalar::<_, Option<String>>("SELECT command_keys FROM agents")
        .fetch_all(&pool)
        .await
        .context("read agents.command_keys");
    pool.close().await;
    rows
}

/// `command-key-discard` (#1721).
fn command_key_discard() -> Result<()> {
    let store = command_key::Store::platform();
    let gone = store.discard_next()?;
    println!(
        "Discarded the next command-signing key{} from {}. The current key is unchanged.",
        gone.identity()
            .map(|id| format!(" ({id})"))
            .unwrap_or_default(),
        store.describe()
    );
    println!(
        "If its public key was already distributed, remove it from agents' rings; until then \
         it is trusted for a key nobody holds. Export again so the backup matches: {}",
        command_key::EXPORT_COMMAND
    );
    Ok(())
}

/// `command-key-export --out <file>` (#1721).
fn command_key_export(out: &Path) -> Result<()> {
    let store = command_key::Store::platform();
    let exported = command_key::export(&store, out, || command_key::read_passphrase(true), None)?;
    println!(
        "Wrote an encrypted backup of the command-signing key to {}.",
        out.display()
    );
    println!("identity:   {}", exported.current.identity());
    if let Some(next) = &exported.next {
        println!(
            "next key:   {} (prepared, not yet activated)",
            next.identity()
        );
    }
    println!(
        "Keep the file and its passphrase apart and offline. Restore on a new backend with: \
         kanade-backend command-key-import <file>"
    );
    Ok(())
}

/// `command-key-import <file> [--replace]` (#1721).
fn command_key_import(file: &Path, replace: bool) -> Result<()> {
    let store = command_key::Store::platform();
    let (restored, outcome) = command_key::import(
        &store,
        file,
        || command_key::read_passphrase(false),
        replace,
    )?;
    match outcome {
        command_key::ImportOutcome::AlreadyPresent => println!(
            "{} already holds these keys; nothing changed.",
            store.describe()
        ),
        command_key::ImportOutcome::Installed | command_key::ImportOutcome::Replaced => {
            println!(
                "Restored the command-signing key into {}.",
                store.describe()
            );
            println!("{}", store.restart_hint());
        }
    }
    println!("identity:   {}", restored.current.identity());
    if let Some(next) = &restored.next {
        println!(
            "next key:   {} (prepared, not yet activated)",
            next.identity()
        );
        println!(
            "The backup was taken before this next key was activated. If it had been activated \
             since, activate it here too before restarting: {}",
            command_key::ACTIVATE_COMMAND
        );
    }
    Ok(())
}

/// `wipe-projector` rebuilds projections from JetStream while preserving
/// accounts, permission groups, passkeys and permanent job completions.
/// Completion ledgers outlive both execution-history and stream retention;
/// replay alone cannot recover them. Pre-ledger databases salvage whatever
/// successful history remains, without guessing unknown manifest versions.
///
/// `executions` is deliberately NOT preserved: the results projector bumps
/// counters incrementally, so retaining it across replay would double-count.
/// Deploy approvals are also dropped and must be re-approved (SPEC §2.13).
fn wipe_projector(config: Option<&Path>) -> Result<()> {
    let cfg_path = default_paths::find_config(config, "KANADE_BACKEND_CONFIG", "backend.toml")?;
    let cfg =
        load_backend_config(&cfg_path).with_context(|| format!("load config from {cfg_path:?}"))?;
    let db_path = cfg.db.sqlite_path.clone();

    // A current-thread runtime is enough — the work is one short, serial
    // sequence of sqlite calls, no concurrency. The default service path
    // builds a multi-thread runtime; this subcommand must not.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("build current-thread runtime")?;
    let (users, groups) = runtime.block_on(wipe_projector_at(&db_path))?;
    eprintln!(
        "wipe-projector: rebuilt projector DB at {db_path}; preserved {users} user account(s), {groups} permission group(s), passkeys, permanent job completions and typed deployment state"
    );
    Ok(())
}

/// Rebuild atomically so a migration or restore failure cannot discard the
/// original projection and its non-replayable authorization state.
async fn wipe_projector_at(db_path: &str) -> Result<(usize, usize)> {
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(shutdown::sqlite_options(db_path)?.foreign_keys(false))
        .await
        .context("open projector DB")?;
    // The reservation stabilizes all durable reads, including those using
    // the second connection, until schema replacement and restore commit.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let DurableSnapshot {
        users,
        groups,
        passkeys,
        completions,
        deployments,
    } = snapshot_durable(&pool)
        .await
        .context("snapshot durable tables")?;

    let objects: Vec<(String, String)> = sqlx::query_as(
        "SELECT type, name FROM main.sqlite_schema
         WHERE type IN ('view', 'trigger', 'table') AND name NOT GLOB 'sqlite_*'
         ORDER BY CASE type WHEN 'trigger' THEN 0 WHEN 'view' THEN 1 ELSE 2 END",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (kind, name) in objects {
        let quoted = name.replace('"', "\"\"");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP {kind} main.\"{quoted}\""
        )))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::migrate!("./migrations")
        .run(&mut *tx)
        .await
        .context("rebuild projector schema")?;

    let groups_restored = restore_permission_groups(&mut tx, &groups)
        .await
        .context("restore permission groups")?;
    let users_restored = restore_users(&mut tx, &users)
        .await
        .context("restore users")?;
    restore_passkeys(&mut tx, &passkeys)
        .await
        .context("restore passkeys")?;
    restore_job_completions(&mut tx, &completions)
        .await
        .context("restore permanent job completions")?;
    deployments
        .restore(&mut tx)
        .await
        .context("restore deployment authorization and dispatches")?;
    anyhow::ensure!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&mut *tx)
            .await?
            .is_none(),
        "restored database has dangling foreign keys; refusing to wipe"
    );
    tx.commit().await.context("commit projector rebuild")?;
    pool.close().await;
    Ok((users_restored, groups_restored))
}

/// Read SQLite-only state; older databases may not have every table yet.
async fn snapshot_durable(pool: &sqlx::SqlitePool) -> Result<DurableSnapshot> {
    let completions = snapshot_job_completions(pool)
        .await
        .context("snapshot permanent job completions")?;
    let deployments = deploy_preservation::Snapshot::read(pool)
        .await
        .context("snapshot deployment authorization and dispatches")?;
    let has_users: Option<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' AND name='users'")
            .fetch_optional(pool)
            .await
            .context("probe for users table")?;
    if has_users.is_none() {
        return Ok(DurableSnapshot {
            completions,
            deployments,
            ..Default::default()
        });
    }

    // The `email` (#770) and `allowed_features` (#1008) columns may be
    // absent in a pre-migration DB being wiped to upgrade. Probe for each and
    // `CAST(NULL AS TEXT)` when missing, so a single row shape works for both
    // old and new schemas.
    let column_exists = |col: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT name FROM pragma_table_info('users') WHERE name = ?",
            )
            .bind(col)
            .fetch_optional(&pool)
            .await
            .with_context(|| format!("probe for users.{col} column"))
            .map(|o| o.is_some())
        }
    };
    let has_email = column_exists("email").await?;
    let has_allowed = column_exists("allowed_features").await?;
    let has_group = column_exists("permission_group").await?;
    let has_totp = column_exists("totp_secret").await?;
    let has_epoch = column_exists("passkey_enrollment_epoch").await?;
    let email_expr = if has_email {
        "email"
    } else {
        "CAST(NULL AS TEXT) AS email"
    };
    let allowed_expr = if has_allowed {
        "allowed_features"
    } else {
        "CAST(NULL AS TEXT) AS allowed_features"
    };
    let group_expr = if has_group {
        "permission_group"
    } else {
        "CAST(NULL AS TEXT) AS permission_group"
    };
    let totp_expr = if has_totp {
        "totp_secret"
    } else {
        "CAST(NULL AS TEXT) AS totp_secret"
    };
    let epoch_expr = if has_epoch {
        "passkey_enrollment_epoch"
    } else {
        "'' AS passkey_enrollment_epoch"
    };
    // Composed only from hardcoded column literals above (the `*_expr`
    // branches are static strings, no user input), so it's injection-safe;
    // `AssertSqlSafe` is required because the composed string isn't `'static`.
    let select = format!(
        "SELECT username, password_hash, role, disabled, must_change_pw, created_at, updated_at, {email_expr}, {allowed_expr}, {group_expr}, {totp_expr}, {epoch_expr} FROM users"
    );

    let users = sqlx::query_as::<_, UserRow>(sqlx::AssertSqlSafe(select))
        .fetch_all(pool)
        .await
        .context("select users")?;

    let groups = snapshot_permission_groups(pool).await?;
    let passkeys = snapshot_passkeys(pool).await?;
    Ok(DurableSnapshot {
        users,
        groups,
        passkeys,
        completions,
        deployments,
    })
}

/// Preserve permanent successes even when history and stream replay have expired.
/// On a pre-ledger DB, salvage retained history before rebuilding.
async fn snapshot_job_completions(pool: &sqlx::SqlitePool) -> Result<Vec<JobCompletionRow>> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='job_completions')",
    )
    .fetch_one(pool)
    .await?;
    if exists {
        return Ok(sqlx::query_as("SELECT job_id, pc_id, CAST(NULL AS TEXT) AS version, CAST(last_success_at AS TEXT) AS last_success_at FROM job_completions UNION ALL SELECT job_id, pc_id, version, CAST(last_success_at AS TEXT) AS last_success_at FROM job_version_completions")
            .fetch_all(pool).await?);
    }
    let history: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='execution_results')")
        .fetch_one(pool).await?;
    if !history {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as("SELECT job_id, pc_id, NULL AS version, CAST(MAX(finished_at) AS TEXT) AS last_success_at FROM execution_results WHERE job_id IS NOT NULL AND exit_code = 0 AND finished_at IS NOT NULL GROUP BY job_id, pc_id UNION ALL SELECT job_id, pc_id, version, CAST(MAX(finished_at) AS TEXT) AS last_success_at FROM execution_results WHERE job_id IS NOT NULL AND version IS NOT NULL AND exit_code = 0 AND finished_at IS NOT NULL GROUP BY job_id, pc_id, version")
        .fetch_all(pool).await?)
}

/// Merge snapshots with backfilled or restored rows without regressing success times.
async fn restore_job_completions(
    conn: &mut sqlx::SqliteConnection,
    rows: &[JobCompletionRow],
) -> Result<()> {
    for row in rows {
        if let Some(version) = &row.version {
            sqlx::query("INSERT INTO job_version_completions (job_id, pc_id, version, last_success_at) VALUES (?, ?, ?, ?) ON CONFLICT (job_id, version, pc_id) DO UPDATE SET last_success_at = MAX(last_success_at, excluded.last_success_at)")
                .bind(&row.job_id).bind(&row.pc_id).bind(version).bind(&row.last_success_at)
                .execute(&mut *conn).await?;
        } else {
            sqlx::query(
                "INSERT INTO job_completions (job_id, pc_id, last_success_at) VALUES (?, ?, ?) ON CONFLICT (job_id, pc_id) DO UPDATE SET last_success_at = MAX(last_success_at, excluded.last_success_at)",
            )
            .bind(&row.job_id)
            .bind(&row.pc_id)
            .bind(&row.last_success_at)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// Older databases have no passkey table. Any other read error aborts the
/// wipe before removing the source database, rather than dropping credentials.
async fn snapshot_passkeys(pool: &sqlx::SqlitePool) -> Result<Vec<PasskeyRow>> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'user_passkeys')")
        .fetch_one(pool).await.context("probe for user_passkeys table")?;
    if !exists {
        return Ok(Vec::new());
    }
    sqlx::query_as("SELECT id, username, user_uuid, credential_id, passkey, name, created_at, last_used_at FROM user_passkeys")
        .fetch_all(pool).await.context("select user_passkeys")
}

/// Restore after users: the insert-time account cleanup trigger must never
/// run after keys have been restored. Preserve IDs, counters and timestamps.
async fn restore_passkeys(
    conn: &mut sqlx::SqliteConnection,
    passkeys: &[PasskeyRow],
) -> Result<()> {
    for key in passkeys {
        sqlx::query("INSERT INTO user_passkeys (id, username, user_uuid, credential_id, passkey, name, created_at, last_used_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(key.id).bind(&key.username).bind(&key.user_uuid)
            .bind(&key.credential_id).bind(&key.passkey).bind(&key.name)
            .bind(&key.created_at).bind(&key.last_used_at)
            .execute(&mut *conn).await.context("restore user passkey")?;
    }
    Ok(())
}

/// Read every `permission_groups` row (#1008 Phase 3) from an existing
/// projector DB. Tolerates a missing table (older DB) by returning an empty
/// snapshot. `pool` is an already-open read-only handle to the DB.
async fn snapshot_permission_groups(pool: &sqlx::SqlitePool) -> Result<Vec<PermGroupRow>> {
    let has_table: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='permission_groups'",
    )
    .fetch_optional(pool)
    .await
    .context("probe for permission_groups table")?;
    if has_table.is_none() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT name, features, created_at, updated_at FROM permission_groups",
    )
    .fetch_all(pool)
    .await
    .context("select permission_groups")?;
    Ok(rows
        .into_iter()
        .map(|(name, features, created_at, updated_at)| PermGroupRow {
            name,
            features,
            created_at,
            updated_at,
        })
        .collect())
}

/// Re-insert snapshotted permission groups into a freshly-migrated DB,
/// preserving their original timestamps. Same single-transaction discipline
/// as [`restore_users`].
async fn restore_permission_groups(
    conn: &mut sqlx::SqliteConnection,
    groups: &[PermGroupRow],
) -> Result<usize> {
    for g in groups {
        sqlx::query(
            "INSERT INTO permission_groups (name, features, created_at, updated_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&g.name)
        .bind(&g.features)
        .bind(&g.created_at)
        .bind(&g.updated_at)
        .execute(&mut *conn)
        .await
        .with_context(|| format!("restore group {}", g.name))?;
    }
    Ok(groups.len())
}

/// Re-insert the snapshotted accounts into a freshly-migrated DB,
/// preserving their original timestamps. Returns how many were restored.
async fn restore_users(conn: &mut sqlx::SqliteConnection, users: &[UserRow]) -> Result<usize> {
    for u in users {
        sqlx::query(
            "INSERT INTO users \
             (username, password_hash, role, disabled, must_change_pw, created_at, updated_at, email, allowed_features, permission_group, totp_secret, passkey_enrollment_epoch) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&u.username)
        .bind(&u.password_hash)
        .bind(&u.role)
        .bind(u.disabled)
        .bind(u.must_change_pw)
        .bind(&u.created_at)
        .bind(&u.updated_at)
        .bind(&u.email)
        .bind(&u.allowed_features)
        .bind(&u.permission_group)
        .bind(&u.totp_secret)
        .bind(&u.passkey_enrollment_epoch)
        .execute(&mut *conn)
        .await
        .with_context(|| format!("restore user {}", u.username))?;
    }
    Ok(users.len())
}

/// Remove a disposable test database after its connections close.
#[cfg(test)]
fn remove_db_files(db_path: &str) -> Result<()> {
    for path in [
        format!("{db_path}-wal"),
        format!("{db_path}-shm"),
        db_path.to_string(),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "failed to delete '{path}': {e}. Something is holding the projector DB open \
                     (a running backend, a SQLite client, an antivirus scan) — stop the service \
                     and close any client, then re-run."
                ));
            }
        }
    }
    Ok(())
}

/// `check-quarantine <version>` subcommand (#582 Phase 4): the deploy
/// script calls this before swapping a new binary in. Exit 3 if the
/// version is quarantined (crash-looped on a prior boot and was rolled
/// back) so the deploy aborts instead of re-deploying a known-bad
/// binary; exit 0 (safe) otherwise. No config / tracing — the result
/// is the exit code, and a one-line note goes to stderr.
fn check_quarantine(version: &str) -> Result<()> {
    let exe = std::env::current_exe().context("current_exe")?;
    let sentinel = kanade_shared::boot_sentinel::BootSentinel::new(
        &default_paths::data_dir(),
        exe,
        env!("CARGO_PKG_VERSION"),
    );
    if sentinel.is_quarantined(version) {
        eprintln!(
            "check-quarantine: {version} is QUARANTINED (it crash-looped on a prior boot and was \
             rolled back). Refusing — republish a fixed binary under a new version, or clear the \
             quarantine."
        );
        std::process::exit(3);
    }
    eprintln!("check-quarantine: {version} is not quarantined (safe to deploy)");
    Ok(())
}

/// `arm-for-swap <new_version> <installed_exe>` subcommand (#582 Phase
/// 4): the deploy script calls this with the STAGED (new) binary right
/// before it overwrites the installed exe. We snapshot the still-present
/// outgoing binary at `installed_exe` to `<installed_exe>.last-good` and
/// write a sentinel for `new_version`. The next boot of the new binary
/// then runs `check_on_boot`, which counts attempts and — if it
/// crash-loops — restores the snapshot and quarantines `new_version`.
///
/// `installed_exe` (not `current_exe()`) anchors the last-good sibling
/// path: we're running the staged binary from the release/staging dir,
/// but the rollback target must sit next to where the service actually
/// runs from. A failure returns `Err` (non-zero exit); the deploy script
/// treats arming as best-effort and proceeds with a warning, so a single
/// un-armed swap only loses rollback protection for that one deploy.
fn arm_for_swap(new_version: &str, installed_exe: &Path) -> Result<()> {
    let sentinel = kanade_shared::boot_sentinel::BootSentinel::new(
        &default_paths::data_dir(),
        installed_exe.to_path_buf(),
        env!("CARGO_PKG_VERSION"),
    );
    sentinel
        .arm_for_swap(installed_exe, new_version)
        .with_context(|| format!("arm boot sentinel for {new_version}"))?;
    eprintln!(
        "arm-for-swap: snapshotted {} -> last-good and armed boot sentinel for {new_version}",
        installed_exe.display()
    );
    Ok(())
}

/// Run until a stop signal or startup/serve error, then close SQLite resources.
pub(crate) async fn run_backend(shutdown: impl Future<Output = ()>) -> Result<()> {
    // Config first so the tracing init can honor [log] path / level
    // / keep_days. v0.24: prior to this the backend's tracing layer
    // was stdout-only, which meant the Windows service (no console)
    // wrote zero log lines anywhere on disk — invisible crashes.
    let cli = Cli::parse();
    let cfg_path = default_paths::find_config(
        cli.config.as_deref(),
        "KANADE_BACKEND_CONFIG",
        "backend.toml",
    )?;
    let cfg =
        load_backend_config(&cfg_path).with_context(|| format!("load config from {cfg_path:?}"))?;

    // _log_guard must outlive the program — tracing_appender's
    // non_blocking writer flushes its pending buffer on Drop.
    let _log_guard = init_tracing(&cfg.log)
        .with_context(|| format!("init tracing from [log] in {cfg_path:?}"))?;

    let mut resources = shutdown::BackendResources::default();
    let result = tokio::select! {
        biased;
        _ = shutdown => {
            info!("backend shutdown requested");
            Ok(())
        }
        result = run_backend_inner(&cfg, &mut resources) => result,
    };
    // Also close on startup/serve errors, while tracing is still alive.
    resources.close().await;
    result
}

/// Cancellable startup/server work; pool and task ownership stays with the caller.
async fn run_backend_inner(
    cfg: &kanade_shared::config::BackendConfig,
    resources: &mut shutdown::BackendResources,
) -> Result<()> {
    // Route panics through tracing so they land in the log file. The
    // default hook only writes to stderr, which a Windows service
    // discards — a panic in a request handler (e.g. jsonwebtoken's
    // CryptoProvider panic on the first JWT mint) would otherwise vanish
    // without a trace, leaving an "endpoint stopped responding" report
    // undiagnosable from the box. hyper still catches per-request panics,
    // so this changes only their visibility, not the crash behaviour.
    let default_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // `force_capture` (not `capture`) so the backtrace is collected
        // even without RUST_BACKTRACE set — a Windows service has no
        // environment to flip, and the default hook prints the backtrace
        // to the same discarded stderr. line-tables-only debug info (see
        // [profile] in Cargo.toml) keeps the frames meaningful.
        let backtrace = std::backtrace::Backtrace::force_capture();
        error!(panic = %info, %backtrace, "panic");
        default_panic_hook(info);
    }));

    info!(
        bind = %cfg.server.bind,
        nats = %cfg.nats.url,
        db = %cfg.db.sqlite_path,
        log_path = %cfg.log.path,
        log_keep_days = cfg.log.keep_days,
        "starting kanade-backend",
    );

    let artifact_trust_dir = api::app_artifacts::publisher_trust_dir();
    resources.publisher_trust_mirror =
        publisher_trust_mirror::start(cfg, artifact_trust_dir.as_deref());

    // SQLite open + migrate. Ensure the parent directory exists so
    // `create_if_missing(true)` actually has a folder to drop the file
    // into when `db.sqlite_path` points at a fresh install-layout
    // location like `C:\ProgramData\Kanade\data\backend.db`.
    let sqlite_path = PathBuf::from(&cfg.db.sqlite_path);
    if let Some(parent) = sqlite_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create sqlite parent {parent:?}"))?;
    }
    // #411: concurrency pragmas. sqlx leaves journal_mode untouched
    // (so a fresh DB runs in `delete` mode — every write takes an
    // exclusive lock that blocks all readers) and defaults to
    // synchronous=FULL + a 5 s busy_timeout. Measured on minipc with a
    // single PC: multi-second single-row INSERTs (up to 7.2 s — past
    // the 5 s busy_timeout, surfacing as `database is locked` to the
    // projectors, which skip the ack and trigger JetStream redelivery
    // storms).
    //   * WAL — readers and the writer no longer block each other,
    //     which is the actual shape of this workload (8-conn pool:
    //     projectors writing while the API/scheduler read).
    //   * synchronous=NORMAL — safe with WAL (power loss can drop the
    //     last commit(s) but never corrupts). Ordinary projections can
    //     be rebuilt from JetStream (#389 WipeDb replay), so they do not
    //     pay FULL's per-commit fsync cost. Deployment consumption and
    //     result writes use a separate FULL connection.
    //   * busy_timeout 30 s — headroom over the worst observed stall
    //     so residual writer-writer contention waits instead of
    //     erroring into the redelivery path.
    let sqlite_opts = shutdown::sqlite_options(&cfg.db.sqlite_path)?;
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(sqlite_opts)
        .await
        .context("open sqlite pool")?;
    resources.writer = Some(pool.clone());
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .context("run migrations")?;
    info!("sqlite migrations applied");

    // Dedicated read-only pool over the SAME db file (opened after
    // migrations so the file exists — `read_only(true)` can't create it).
    // Only the admin `POST /api/query` endpoint uses it, so any write in
    // operator-supplied SQL fails at the SQLite layer (SQLITE_OPEN_READONLY)
    // rather than relying on statement validation alone. WAL lets it read
    // concurrently with the writer pool above. Fewer connections — this is
    // an occasional operator tool, not a hot path.
    let query_pool_opts =
        SqliteConnectOptions::from_str(&format!("sqlite://{}", cfg.db.sqlite_path))
            .with_context(|| format!("parse sqlite read-only path {}", cfg.db.sqlite_path))?
            .read_only(true)
            .busy_timeout(std::time::Duration::from_secs(30));
    let query_pool = SqlitePoolOptions::new()
        .max_connections(4)
        .after_connect(|conn, _| Box::pin(api::query::protect_dispatch_outbox(conn)))
        .connect_with(query_pool_opts)
        .await
        .context("open sqlite read-only pool")?;
    resources.reader = Some(query_pool.clone());

    // RBAC bootstrap: seed the first admin account if the users table
    // is empty (chicken-and-egg). Reads the password registry-first
    // (HKLM\SOFTWARE\kanade\backend\BootstrapAdminPassword) /
    // env-second ($KANADE_BOOTSTRAP_ADMIN_PASSWORD); a loud warning is
    // logged either way. Without it, the only entry is the static
    // service token / KANADE_AUTH_DISABLE.
    if let Err(e) = api::accounts::seed_bootstrap_admin(&pool).await {
        warn!(error = %e, "bootstrap admin seed failed");
    }

    // #1155/#1165 day-1 hardening: mint the command-signing keypair
    // automatically when (and only when) startup can prove this host was
    // JUST provisioned fresh — see decide_signing_bootstrap. Registry-only,
    // so it runs before NATS is anywhere in the picture.
    auto_generate_signing_key_on_fresh_install();

    // NATS connect + JetStream context. The role decides which credential
    // the helper looks for (#1155): `HKLM\SOFTWARE\kanade\backend\NatsToken`
    // when provisioned, otherwise the fleet-wide token every role shared
    // before roles existed, otherwise $KANADE_NATS_TOKEN.
    let nats = kanade_shared::nats_client::connect(
        kanade_shared::nats_client::NatsRole::Backend,
        &cfg.nats.url,
    )
    .await?;
    info!("connected to NATS");
    kanade_shared::nats_client::exit_on_dead(kanade_shared::nats_client::NatsRole::Backend, &nats);
    let jetstream = async_nats::jetstream::new(nats.clone());
    let commands =
        std::sync::Arc::new(command_publisher::CommandPublisher::from_host(nats.clone()));
    let delivery = deployment_artifacts::settings_from_env();
    let typed_dispatch =
        deploy_dispatch::Settings::from_env(commands.identity(), matches!(&delivery, Ok(Some(_))))
            .context("typed deployment dispatch configuration")?;

    // Self-bootstrap every JetStream resource the fleet expects.
    // Idempotent — re-running just re-acks existing resources —
    // so a fresh NATS server, a partial setup, or a server restart
    // all converge to the same state without operator action.
    kanade_shared::bootstrap::ensure_jetstream_resources(&jetstream)
        .await
        .context("ensure_jetstream_resources")?;
    info!("jetstream resources ready");

    // Publish the agent-readable support-code projection now, so a deployment
    // that configured codes before the projection existed (or whose settings
    // document was edited by hand) is correct before agents ask. Non-fatal:
    // agents fall back to the legacy document while the key is absent, and
    // the periodic task below retries.
    support_unlock_config::sync_or_warn(&jetstream).await;

    // Reconcile the collect-bundle Object Store retention to the
    // operator-configured window (`ServerSettings::collect_retention_days`).
    // bootstrap just created the bucket with the built-in default; this
    // applies any SPA override to the live bucket (max_age is broker-side, so
    // a changed value only takes hold once something updates the stream).
    // Non-fatal — a failure leaves the previous max_age in place and the next
    // save / restart retries.
    match api::server_settings::load_from_js(&jetstream).await {
        Ok(settings) => {
            let days = settings.effective_collect_retention_days();
            match kanade_shared::bootstrap::reconcile_collect_retention(&jetstream, days).await {
                Ok(true) => info!(
                    collect_retention_days = days,
                    "collect retention reconciled at boot"
                ),
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %format!("{e:#}"), "collect retention reconcile at boot failed")
                }
            }
            // Same for `result_output`. Unlike collect's, this window is a
            // RECOVERY window, not a data lifetime: the results projector
            // derefs each blob into SQLite before the INSERT, so the text is
            // already safe — what the window bounds is how long a `-WipeDb`
            // replay can still rebuild it. Reconciled here because a fresh
            // bucket gets the shorter default at create time but an EXISTING
            // one keeps whatever it was born with (`create_object_store` does
            // not reconcile, #506), and every production bucket was born at
            // thirty days.
            let days = settings.effective_result_output_retention_days();
            match kanade_shared::bootstrap::reconcile_object_store_max_age(
                &jetstream,
                kanade_shared::kv::OBJECT_RESULT_OUTPUT,
                days,
            )
            .await
            {
                Ok(true) => info!(
                    result_output_retention_days = days,
                    "result_output retention reconciled at boot"
                ),
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        error = %format!("{e:#}"),
                        "result_output retention reconcile at boot failed"
                    )
                }
            }
            // #1247: reconcile every object store's max_bytes cap onto its
            // backing stream. This is also the fix for pre-existing buckets
            // that never received their cap (create-drift tolerated by
            // ensure_object_store) — e.g. OBJ_result_output at 6.76 GB
            // against a nominal 1 GiB. Non-fatal per bucket: a failure
            // leaves the previous cap and the next save / restart retries.
            for (bucket, cap_mib) in settings.effective_object_store_caps().effective_all() {
                match kanade_shared::bootstrap::reconcile_object_store_max_bytes(
                    &jetstream, bucket, cap_mib,
                )
                .await
                {
                    Ok(true) => info!(bucket, cap_mib, "object store cap reconciled at boot"),
                    Ok(false) => {}
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), bucket, "object store cap reconcile at boot failed")
                    }
                }
            }
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "collect retention: read server_settings failed; skipping boot reconcile")
        }
    }

    // #389: a wiped projection DB (deploy -WipeDb, manual recovery)
    // leaves the projectors' durable consumers parked at the end of
    // their streams, so the spawn block below would silently resume
    // from there and never re-derive history. Detect the wipe (empty
    // projection tables) and drop the stale durables first; the
    // projectors then recreate them with deliver-all. Must run before
    // any projector spawns. Failures are non-fatal — worst case is
    // the pre-#389 behaviour.
    if let Err(e) = projector::consumer_reset::reset_if_wiped(&jetstream, &pool).await {
        warn!(error = %e, "projector consumer reset check failed");
    }

    // v0.31 / #40: walk every registered inventory manifest and
    // CREATE TABLE IF NOT EXISTS for any `explode` specs. Idempotent
    // — re-running is a no-op. Done at startup (vs lazily in the
    // results projector) so cross-PC search queries can hit the
    // derived tables immediately, even before any new result lands.
    // CodeRabbit #85 fix: visibility on prewarm failures. Pre-fix
    // every failure branch (KV unreachable, keys() error, per-key
    // get() / deserialize) was silently dropped, so a busted
    // prewarm + a later search request would 500 with "no such
    // table" and zero startup log to explain why. Each branch
    // now logs at warn-level. The search path's
    // `ensure_table_cached` fallback (CR #3) covers the actual
    // table-creation gap, but logs help diagnose root cause.
    match jetstream
        .get_key_value(kanade_shared::kv::BUCKET_JOBS)
        .await
    {
        Ok(jobs_kv) => {
            let mut manifests = Vec::new();
            match jobs_kv.keys().await {
                Ok(keys_stream) => {
                    match futures::TryStreamExt::try_collect::<Vec<String>>(keys_stream).await {
                        Ok(keys) => {
                            for k in keys {
                                match jobs_kv.get(&k).await {
                                    Ok(Some(bytes)) => {
                                        match serde_json::from_slice::<
                                            kanade_shared::manifest::Manifest,
                                        >(&bytes)
                                        {
                                            Ok(m) => manifests.push(m),
                                            Err(e) => tracing::warn!(
                                                error = %e,
                                                job_key = %k,
                                                "explode prewarm: manifest deserialize failed",
                                            ),
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => tracing::warn!(
                                        error = %e,
                                        job_key = %k,
                                        "explode prewarm: KV get failed",
                                    ),
                                }
                            }
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "explode prewarm: collect keys failed",
                        ),
                    }
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "explode prewarm: keys() failed",
                ),
            }
            if let Err(e) = projector::explode::ensure_tables_for_jobs(&pool, manifests).await {
                error!(error = %e, "explode: startup table-ensure pass failed (will retry per-result)");
            }
        }
        Err(e) => tracing::warn!(
            error = %e,
            bucket = %kanade_shared::kv::BUCKET_JOBS,
            "explode prewarm: BUCKET_JOBS KV unreachable (ok if fresh install)",
        ),
    }

    // v0.35 / #88 + #488: explode-spec / manifest lookup cache.
    // Constructed BEFORE the projector spawns so the results
    // projector resolves inventory/check hints from memory instead
    // of two jobs_kv round-trips per ExecResult; prewarm + the
    // BUCKET_JOBS watcher are wired up further down.
    let explode_spec_cache = projector::spec_cache::ExplodeSpecCache::new();

    // Optional outbound SMTP relay (compliance-alert + generic email).
    // Built once here (no live rebuild), then shared (Arc) with the results
    // projector and AppState. `None` when no mail config is present or the
    // build fails — email becomes a no-op, the in-app/NATS path is
    // unaffected, and the backend still starts (a mail misconfig must not
    // gate boot).
    //
    // #884: the non-secret SMTP settings live in the `server_settings` KV
    // (SPA-editable), not `backend.toml`. The SMTP password is NOT in the KV:
    // it's always the `MailPassword` registry secret / `$KANADE_MAIL_PASSWORD`.
    // Editing the KV takes effect on the next backend restart (this build runs
    // the mailer once). A missing / unreadable config ⇒ email off this boot.
    let mail_cfg: Option<kanade_shared::config::MailSection> = api::server_settings::load_from_js(
        &jetstream,
    )
    .await
    .unwrap_or_else(|e| {
        warn!(error = %format!("{e:#}"), "read server_settings at startup — email off this boot");
        kanade_shared::wire::ServerSettings::default()
    })
    .mail;
    let mailer: Option<std::sync::Arc<mail::Mailer>> = mail_cfg.as_ref().and_then(|m| {
        let password = kanade_shared::secrets::read_hklm_value(r"SOFTWARE\kanade\backend", "MailPassword")
            .or_else(|| std::env::var("KANADE_MAIL_PASSWORD").ok().filter(|s| !s.is_empty()));
        match mail::Mailer::from_config(m, password) {
            Ok(mx) => {
                info!(host = %m.host, port = m.port, "SMTP mailer configured");
                Some(std::sync::Arc::new(mx))
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "mail config present but Mailer build failed — email disabled");
                None
            }
        }
    });

    // Projectors run in the background; if either exits the backend keeps
    // serving HTTP (read-only API stays useful even if a stream is missing).
    //
    // v0.14: the inventory projector is gone — inventory facts now
    // arrive through the results projector (via Manifest.inventory
    // hint + ExecResult.manifest_id). HwInventory wire is retired.
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        let cache = explode_spec_cache.clone();
        let mailer = mailer.clone();
        spawn_retrying_projector(resources, "results", move || {
            projector::results::run(js.clone(), pool.clone(), cache.clone(), mailer.clone())
        });
    }
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        spawn_retrying_projector(resources, "audit", move || {
            projector::audit::run(js.clone(), pool.clone())
        });
    }
    {
        let pool = pool.clone();
        let nats_client = nats.clone();
        let settings = typed_dispatch.clone();
        spawn_retrying_projector(resources, "heartbeat", move || {
            projector::heartbeat::run(nats_client.clone(), pool.clone(), settings.clone())
        });
    }
    // v0.40 Part 1: host-wide perf time-series projector. Same core-
    // NATS direct-subscribe shape as heartbeat (gaps acceptable, no
    // JetStream durability cost); writes to host_perf_samples
    // (append-only) instead of UPSERTing into agents.
    {
        let pool = pool.clone();
        let nats_client = nats.clone();
        spawn_retrying_projector(resources, "host_perf", move || {
            projector::host_perf::run(nats_client.clone(), pool.clone())
        });
    }
    // v0.41 / Phase 2: per-process perf time-series projector. Only
    // sees traffic while an operator has opted a PC into investigation
    // mode (process_perf_enabled=true + expires_at in the future); on
    // a quiet fleet this projector wakes up and immediately blocks
    // back on the subscription with no DB writes.
    {
        let pool = pool.clone();
        let nats_client = nats.clone();
        spawn_retrying_projector(resources, "process_perf", move || {
            projector::process_perf::run(nats_client.clone(), pool.clone())
        });
    }
    // v0.30 / PR α' unified: project agent `events.started.*.*` into
    // execution_results as in-flight rows. Pairs with results
    // projector — both UPSERT against execution_results.result_id
    // so the SPA Activity table sees one row per run that
    // transitions from running to finished.
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        // #682: the events projector stamps each in-flight row's
        // per-run reap deadline from the cached manifest's timeout, so
        // it shares the same ExplodeSpecCache as the results projector.
        let cache = explode_spec_cache.clone();
        spawn_retrying_projector(resources, "events", move || {
            projector::events::run(js.clone(), pool.clone(), cache.clone())
        });
    }
    // Issue #246: per-PC observability timeline. Distinct from the
    // events.started projector above (lifecycle pairing) — this
    // one consumes the `obs.<pc_id>` stream into the dedicated
    // `obs_events` table that powers the SPA Timeline page.
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        spawn_retrying_projector(resources, "obs_events", move || {
            projector::obs_events::run(js.clone(), pool.clone())
        });
    }
    // Phase E (KLP notifications): project
    // `events.notifications.acked.>` (off the shared EVENTS stream)
    // into `notification_acks` so the SPA can show who confirmed each
    // notification and when.
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        spawn_retrying_projector(resources, "notification-acks", move || {
            projector::notifications::run(js.clone(), pool.clone())
        });
    }
    // v0.30 follow-up: periodic housekeeping that flips long-stale
    // `pending` executions to `expired`. Without this, fires whose
    // ExecResult never lands (offline targets, `run_as: user` with
    // no console session, agent died mid-script) pile up in the
    // Jobs page live chip indefinitely. 5 min cadence; the function
    // body details the policy.
    resources.track(cleanup::spawn(pool.clone(), jetstream.clone()));
    resources.track(support_unlock_config::spawn(jetstream.clone()));

    // v0.35 / #88: prewarm + watcher for the explode-spec / manifest
    // cache constructed above (before the projector spawns). Prewarm
    // walks every registered manifest at startup so the first batch
    // of search requests doesn't pay the cold-miss latency.
    match projector::spec_cache::prewarm(&explode_spec_cache, &jetstream).await {
        Ok(n) => info!(cached = n, "explode spec cache prewarm done"),
        Err(e) => warn!(
            error = %format!("{e:#}"),
            "explode spec cache prewarm failed (watcher + miss-path fallback will recover)",
        ),
    }
    {
        let cache = explode_spec_cache.clone();
        let js = jetstream.clone();
        spawn_retrying_projector(resources, "spec_cache", move || {
            projector::spec_cache::run(cache.clone(), js.clone())
        });
    }

    // #1051: keep the `agent_meta` query-side table in sync with the KV
    // bucket. The supervised watcher reconciles the full snapshot after
    // each (re)attach (async-nats `watch_all` has no initial delivery,
    // #911) and reopens on stream end, so the projection self-heals
    // without a backend restart. The list endpoint reads this table for
    // metadata columns + the `?meta_key=&meta_value=` filter; KV stays the
    // source of truth (SPA PUT / `kanade meta` write it).
    {
        let pool = pool.clone();
        let js = jetstream.clone();
        spawn_retrying_projector(resources, "agent_meta", move || {
            projector::agent_meta::run(pool.clone(), js.clone())
        });
    }

    // #1270: which NATS credential each agent's live connection
    // authenticated with, asked of the BROKER rather than of the agent.
    // Polls the monitoring endpoint; a broker with monitoring off or bound
    // elsewhere leaves `agents.nats_user` NULL, which reads as "never
    // correlated" — the honest answer, and the projector says so once
    // rather than once a minute.
    {
        let pool = pool.clone();
        let monitor_url = cfg.nats.resolved_monitor_url();
        // The broker connection rides along so the projector can tell a
        // credential it merely *resolved* from one the broker actually
        // *accepted* — only the latter proves which auth mode is in force.
        let nats_client = nats.clone();
        let js = jetstream.clone();
        resources.spawn(async move {
            if let Err(e) = projector::nats_conns::run(pool, monitor_url, nats_client, js).await {
                error!(error = %format!("{e:#}"), "nats connections projector exited");
            }
        });
    }

    // #1216: object-store metadata index — one supervised watcher per
    // bucket keeps `object_store_meta` in sync (including direct-NATS
    // writers the API never sees), and the four list endpoints read
    // the index instead of full-scanning the stream per request.
    for bucket in projector::object_meta::BUCKETS {
        let pool = pool.clone();
        let js = jetstream.clone();
        resources.spawn(async move {
            projector::object_meta::run(pool, js, bucket).await;
        });
    }

    // #1725: copy approved deployment artifacts into the Agent-readable
    // delivery store. Off unless explicitly enabled. Invalid settings leave
    // delivery off and say why; an unavailable broker or an unsafe store is
    // retried in the background until the worker can start.
    match delivery {
        Ok(None) => {}
        Ok(Some(settings)) => resources.spawn(deployment_artifacts::start_and_run(
            jetstream.clone(),
            cfg.nats.url.clone(),
            pool.clone(),
            settings,
        )),
        Err(e) => error!(
            error = %format!("{e:#}"),
            "deployment artifact delivery not started"
        ),
    }

    let passkeys = Default::default();
    let app_state = api::AppState {
        passkeys,
        pool: pool.clone(),
        // #1165 stage 2: every command the backend puts on the wire goes
        // through this, signed when the host holds a key. Built before the
        // bare `nats` handle moves into the state so the two share one
        // connection.
        commands,
        typed_dispatch,
        query_pool,
        nats,
        jetstream,
        explode_spec_cache,
        sql_view_cache: api::view_sql::new_cache(),
        group_cache: api::group_sql::new_cache(),
        mailer,
        public_url: cfg.server.public_url.clone(),
        nats_url: cfg.nats.url.clone(),
        login_throttle: std::sync::Arc::new(login_throttle::LoginThrottle::default()),
        app_artifact_publisher_trust: artifact_trust_dir.map(|dir| {
            std::sync::Arc::new(
                kanade_shared::publisher_trust::PublisherTrustStore::open_system(dir),
            )
        }),
    };

    resources.spawn(deploy_dispatch::run(app_state.clone()));

    // Scheduler runs alongside the projectors. It retries broker calls
    // (opening the schedules KV included) until they succeed, so it only
    // returns when the in-process JobScheduler cannot start; the backend
    // keeps serving HTTP either way.
    {
        let s = app_state.clone();
        resources.spawn(async move {
            if let Err(e) = scheduler::run(s).await {
                error!(error = %format!("{e:#}"), "scheduler exited");
            }
        });
    }

    // #1032①: the group materializer reflects declared-group membership
    // (GroupDefs) into `agent_groups_derived` so dynamic groups reach the
    // agent-side consumers (exec --groups / group notifications / visible_to).
    // `run` loops forever and self-recovers from transient errors; it shares
    // the AppState (query pool + group cache + jetstream).
    {
        let s = app_state.clone();
        resources.spawn(async move {
            projector::group_materializer::run(s).await;
        });
    }

    let app = api::router(app_state)
        // RBAC middleware needs the SQLite pool to re-read the caller's
        // authoritative role / disabled flag on every request.
        .layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            auth::verify,
        ))
        .layer(TraceLayer::new_for_http())
        // #1215①: outermost layer so every response — API JSON and the
        // embedded SPA alike — is gzip/br/deflate-compressed when the
        // client advertises it. The 1.5 MB JS bundle and the ~500 KB
        // /api/jobs payload both compress ~10×. Upgrade requests (the
        // /api/remote WebSocket) carry no body and pass through
        // untouched.
        .layer(CompressionLayer::new());

    let listener = TcpListener::bind(&cfg.server.bind)
        .await
        .with_context(|| format!("bind {}", cfg.server.bind))?;
    info!(bind = %cfg.server.bind, "axum serving");

    // #582 Phase 4: we've bound the port and are about to serve — past
    // config, DB migrations, and JetStream bootstrap (where #573
    // crashed). After a short healthy-uptime grace, confirm to the boot
    // sentinel so this version is promoted to last-good and any pending
    // swap sentinel clears. A crash before the grace leaves the sentinel
    // armed, so the next boot re-counts toward rollback.
    resources.spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        // A failed current_exe() here means we can't promote this version
        // to last-good — surface it instead of silently leaving the
        // sentinel armed (which would re-count this healthy boot toward
        // rollback on the next restart).
        match std::env::current_exe() {
            Ok(exe) => {
                let sentinel = kanade_shared::boot_sentinel::BootSentinel::new(
                    &default_paths::data_dir(),
                    exe,
                    env!("CARGO_PKG_VERSION"),
                );
                if let Err(e) = sentinel.confirm_healthy() {
                    tracing::warn!(error = %e, "boot sentinel: confirm_healthy failed");
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "boot sentinel: current_exe() failed — healthy version not promoted to last-good"
                );
            }
        }
    });

    axum::serve(listener, app).await.context("axum serve")?;
    Ok(())
}

/// Build the tracing subscriber: stdout (useful in foreground /
/// `cargo run` mode) + a daily-rotated file appender pointed at
/// `[log] path`. `RUST_LOG`, if set, overrides `[log] level`.
/// Returns the appender's `WorkerGuard`, which the caller must
/// keep alive — its Drop flushes the non-blocking writer's
/// pending buffer. v0.24: previously the backend used a stdout-
/// only `tracing_subscriber::fmt()` init, which meant the Windows
/// service (no console) wrote zero log lines anywhere on disk.
fn init_tracing(log: &LogSection) -> Result<Option<tracing_appender::non_blocking::WorkerGuard>> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| log.level.clone().into());

    // keep_days = 0 → opt out of file logging entirely (stdout only).
    if log.keep_days == 0 {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stdout))
            .try_init();
        return Ok(None);
    }

    let path = Path::new(&log.path);
    let dir = path
        .parent()
        .with_context(|| format!("[log] path '{}' has no parent dir", log.path))?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("backend");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("log");

    std::fs::create_dir_all(dir).with_context(|| format!("create log dir {dir:?}"))?;

    let appender = tracing_appender::rolling::Builder::new()
        .filename_prefix(stem)
        .filename_suffix(ext)
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .max_log_files(log.keep_days)
        .build(dir)
        .with_context(|| format!("build rolling appender at {dir:?}"))?;
    let (non_blocking, guard) = tracing_appender::non_blocking(appender);

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stdout))
        // #413: `fmt::layer()` defaults to ansi(true) regardless of
        // whether the writer is a terminal, so without this the file
        // log fills with color escapes (~22k ESC bytes/day measured).
        // The agent's file layer has carried `.with_ansi(false)` since
        // v0.7.1; this mirrors it. Stdout keeps its colors.
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false),
        )
        .try_init();

    Ok(Some(guard))
}

#[cfg(test)]
mod compression_tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, header};
    use axum::routing::get;
    use tower::ServiceExt;
    use tower_http::compression::CompressionLayer;

    /// Big enough that compression is worth doing and repetitive enough to
    /// compress hard — the SPA bundle and the `/api/jobs` JSON are both like
    /// this in the ways that matter.
    fn payload() -> String {
        "the quick brown fox jumps over the lazy dog. ".repeat(400)
    }

    /// Drive the layer the router mounts (`main`, "#1215①") and assert it
    /// actually encodes.
    ///
    /// The failure this exists for is a PARTIAL feature drop, and it is
    /// silent. Measured, not assumed:
    ///
    /// - dropping **both** `compression-gzip` and `compression-br` from
    ///   tower-http is a compile error (`tower_http::compression` stops
    ///   existing), so that case was never able to slip through;
    /// - dropping **one** is not. The module still exists,
    ///   `CompressionLayer::new()` still compiles and still runs, and the
    ///   dropped encoding simply stops being negotiated. Removing `br` while
    ///   keeping `gzip` fails only `brotli_is_negotiated_too` here and
    ///   nothing else in the workspace.
    ///
    /// A Cargo feature edit reads as dependency housekeeping and would pass
    /// review on that basis, which is exactly why the encodings are asserted
    /// one by one rather than as "compression works".
    ///
    /// Deliberately built here rather than against the real router: the
    /// thing at risk is the negotiation, and reaching the real router needs
    /// an `AppState` (pool, mailer, NATS) whose setup would dominate the
    /// test and give it other reasons to break.
    async fn encoding_for(accept: &str) -> (Option<String>, usize) {
        let body = payload();
        let plain = body.len();
        let app = Router::new()
            .route("/x", get(move || async move { body }))
            .layer(CompressionLayer::new());
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/x")
                    .header(header::ACCEPT_ENCODING, accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let enc = res
            .headers()
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(plain > 4096, "payload must be worth compressing");
        (enc, bytes.len())
    }

    #[tokio::test]
    async fn gzip_is_negotiated_and_actually_shrinks_the_body() {
        let (enc, len) = encoding_for("gzip").await;
        assert_eq!(enc.as_deref(), Some("gzip"));
        // Not just the header: a layer that labels without encoding would
        // pass a header-only assertion.
        assert!(len < payload().len() / 4, "gzip body was {len} bytes");
    }

    #[tokio::test]
    async fn brotli_is_negotiated_too() {
        let (enc, len) = encoding_for("br").await;
        assert_eq!(enc.as_deref(), Some("br"));
        assert!(len < payload().len() / 4, "br body was {len} bytes");
    }

    #[tokio::test]
    async fn a_client_that_advertises_nothing_gets_the_bytes_unchanged() {
        let (enc, len) = encoding_for("identity").await;
        assert_eq!(enc, None);
        assert_eq!(len, payload().len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;
    use sqlx::sqlite::SqliteJournalMode;

    /// A throwaway DB path under the temp dir, unique to this process so
    /// parallel test runs don't collide. Sidecars (-wal/-shm) sit next
    /// to it and are cleaned by the wipe itself.
    fn temp_db_path(tag: &str) -> String {
        let p = std::env::temp_dir().join(format!(
            "kanade-wipe-test-{}-{}.db",
            std::process::id(),
            tag
        ));
        // Start from a clean slate even if a prior run left a file.
        let _ = remove_db_files(p.to_str().unwrap());
        p.to_string_lossy().into_owned()
    }

    async fn open(db_path: &str) -> SqlitePool {
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{db_path}"))
            .unwrap()
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn wipe_preserves_permanent_completions_after_history_cleanup() {
        let db_path = temp_db_path("completions");
        let pool = open(&db_path).await;
        sqlx::raw_sql("INSERT INTO execution_results (result_id, request_id, pc_id, job_id, version, exit_code, started_at, finished_at, recorded_at) VALUES ('r1', 'r1', 'pc', 'job', 'v1', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'), ('r2', 'r2', 'pc', 'job', 'v2', 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')")
            .execute(&pool).await.unwrap();
        cleanup::prune_execution_results(&pool, chrono::Utc::now() - chrono::Duration::days(90))
            .await
            .unwrap();
        let before = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(before.len(), 3);
        pool.close().await;
        wipe_projector_at(&db_path).await.unwrap();
        let pool = open(&db_path).await;
        let after = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(after.len(), 3);
        for row in before {
            assert!(after.iter().any(|r| r.job_id == row.job_id
                && r.pc_id == row.pc_id
                && r.version == row.version
                && r.last_success_at == row.last_success_at));
        }
        pool.close().await;
        remove_db_files(&db_path).unwrap();
    }

    #[tokio::test]
    async fn completion_snapshots_cast_timestamps_and_merge_duplicate_rows() {
        let db_path = temp_db_path("completion-merge");
        let pool = open(&db_path).await;
        // Result triggers populate both ledgers, as retained-history backfill does.
        sqlx::raw_sql("INSERT INTO execution_results (result_id, request_id, pc_id, job_id, version, exit_code, started_at, finished_at) VALUES ('r', 'r', 'pc', 'job', 'v1', 0, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z')")
            .execute(&pool).await.unwrap();
        let latest = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(latest.len(), 2);
        // SQLite's TIMESTAMP affinity also accepts numeric values. Snapshot
        // decoding must return text for those values as well as ISO timestamps.
        sqlx::raw_sql("UPDATE job_completions SET last_success_at=1234; UPDATE job_version_completions SET last_success_at=1234;")
            .execute(&pool).await.unwrap();
        let older = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(older.len(), 2);
        assert!(older.iter().all(|row| row.last_success_at == "1234"));
        let mut tx = pool.begin().await.unwrap();
        restore_job_completions(&mut tx, &latest).await.unwrap();
        // Repeated snapshots and a stale restore may overlap backfilled rows.
        restore_job_completions(&mut tx, &latest).await.unwrap();
        restore_job_completions(&mut tx, &older).await.unwrap();
        tx.commit().await.unwrap();
        let after = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(after.len(), latest.len());
        for row in latest {
            assert!(after.iter().any(|r| r.job_id == row.job_id
                && r.pc_id == row.pc_id
                && r.version == row.version
                && r.last_success_at == row.last_success_at));
        }
        pool.close().await;
        remove_db_files(&db_path).unwrap();
    }

    #[tokio::test]
    async fn wipe_salvages_pre_ledger_history() {
        let db_path = temp_db_path("pre-ledger");
        let pool = open(&db_path).await;
        // Simulate the schema immediately before the new ledger migration.
        sqlx::raw_sql("DROP TRIGGER execution_results_completion_insert; DROP TRIGGER execution_results_completion_update; DROP TABLE job_completions; DROP TABLE job_version_completions; DELETE FROM _sqlx_migrations WHERE version=20261029000000; INSERT INTO execution_results (result_id, request_id, pc_id, job_id, exit_code, started_at, finished_at) VALUES ('r', 'r', 'pc', 'job', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool).await.unwrap();
        pool.close().await;
        wipe_projector_at(&db_path).await.unwrap();
        let pool = open(&db_path).await;
        let rows = snapshot_job_completions(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].job_id, "job");
        assert_eq!(rows[0].version, None);
        pool.close().await;
        remove_db_files(&db_path).unwrap();
    }

    #[tokio::test]
    async fn wipe_preserves_users_and_drops_projector_rows() {
        let db_path = temp_db_path("preserve");

        // Seed a durable account + a permission group it belongs to + a
        // projector-derived row.
        let pool = open(&db_path).await;
        sqlx::query(
            "INSERT INTO permission_groups (name, features, created_at, updated_at) \
             VALUES ('sec', '[\"compliance\",\"inventory\"]', '2026-01-02 03:04:05', '2026-01-02 03:04:05')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO users \
             (username, password_hash, role, disabled, must_change_pw, created_at, updated_at, email, allowed_features, permission_group) \
             VALUES ('admin', 'argon2hash', 'admin', 0, 1, '2026-01-02 03:04:05', '2026-01-02 03:04:05', 'a@b.com', '[\"compliance\",\"inventory\"]', 'sec')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO check_status (pc_id, check_name, status, detail, recorded_at, label) \
             VALUES ('pc1', 'c', 'ok', 'd', '2026-01-02 03:04:05', 'L')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let (users, groups) = wipe_projector_at(&db_path).await.unwrap();
        assert_eq!(users, 1, "the one admin account is restored");
        assert_eq!(groups, 1, "the one permission group is restored");

        // Reopen WITHOUT migrating (open() migrates, but the wipe already
        // left a migrated DB) and assert the split: users kept verbatim,
        // projector table emptied.
        let pool = open(&db_path).await;
        // A FromRow struct (rather than a wide tuple) keeps the row shape
        // readable and out of clippy's type-complexity lint.
        #[derive(sqlx::FromRow)]
        struct Preserved {
            username: String,
            password_hash: String,
            role: String,
            disabled: i64,
            must_change_pw: i64,
            created_at: String,
            email: Option<String>,
            allowed_features: Option<String>,
            permission_group: Option<String>,
        }
        let u: Preserved = sqlx::query_as(
            "SELECT username, password_hash, role, disabled, must_change_pw, created_at, email, allowed_features, permission_group \
                 FROM users",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(u.username, "admin");
        assert_eq!(u.password_hash, "argon2hash");
        assert_eq!(u.role, "admin");
        assert_eq!(u.disabled, 0);
        assert_eq!(u.must_change_pw, 1);
        assert_eq!(u.created_at, "2026-01-02 03:04:05", "timestamps round-trip");
        // #770 email + #1008 page allow-list + #1008 Phase 3 group membership
        // survive the wipe verbatim — a migration-driven wipe must not silently
        // drop a contact address, reset a page restriction to unrestricted, or
        // detach an account from its permission group.
        assert_eq!(u.email.as_deref(), Some("a@b.com"), "email round-trips");
        assert_eq!(
            u.allowed_features.as_deref(),
            Some(r#"["compliance","inventory"]"#),
            "allowed_features round-trips (not reset to NULL/unrestricted)"
        );
        assert_eq!(
            u.permission_group.as_deref(),
            Some("sec"),
            "permission_group membership round-trips"
        );

        // The referenced group's own row survives (it's SQLite-only, not
        // projector-derived, so a blind wipe would lose it).
        let (gname, gfeatures): (String, String) =
            sqlx::query_as("SELECT name, features FROM permission_groups")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(gname, "sec");
        assert_eq!(
            gfeatures, r#"["compliance","inventory"]"#,
            "group features round-trip"
        );

        let checks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM check_status")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            checks, 0,
            "projector-derived rows are dropped (replay refills)"
        );
        pool.close().await;

        let _ = remove_db_files(&db_path);
    }

    #[tokio::test]
    async fn wipe_preserves_passkey_credentials_and_they_still_sign_in() {
        use crate::passkey::{
            ReauthProof,
            tests::{ORIGIN, create, handle_of, sign, svc},
        };
        use webauthn_authenticator_rs::softpasskey::SoftPasskey;
        let db_path = temp_db_path("passkeys");
        let pool = open(&db_path).await;
        sqlx::query("INSERT INTO users (username, password_hash, role) VALUES ('alice', 'hash', 'operator')")
            .execute(&pool).await.unwrap();
        let epoch: String = sqlx::query_scalar(
            "SELECT passkey_enrollment_epoch FROM users WHERE username = 'alice'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let service = svc();
        let mut authenticator = SoftPasskey::new(true);
        let proof = ReauthProof {
            must_change_pw: false,
            enrollment_epoch: epoch.clone(),
        };
        let (id, options) = service
            .start_register(&pool, "alice", "laptop", &proof)
            .await
            .unwrap();
        let credential = create(&mut authenticator, ORIGIN, options, |_| {});
        let info = service
            .finish_register(&pool, "alice", &id, &credential)
            .await
            .unwrap();
        let handle = handle_of(&pool, "alice").await;
        // Advance the counter so restoring only the initial public key is
        // insufficient; the current credential blob must survive verbatim.
        let (id, options) = service.start_login("wipe-test").unwrap();
        let assertion = sign(
            &mut authenticator,
            ORIGIN,
            serde_json::to_value(options).unwrap(),
            &handle,
            |_| {},
        );
        service
            .finish_login(&pool, &Default::default(), "wipe-test", &id, &assertion)
            .await
            .unwrap();
        sqlx::query("UPDATE user_passkeys SET created_at = '2026-01-02 03:04:05', last_used_at = '2026-02-03 04:05:06'")
            .execute(&pool).await.unwrap();
        type StoredKey = (
            i64,
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
        );
        const SELECT_KEYS: &str = "SELECT id, username, user_uuid, credential_id, passkey, name, created_at, last_used_at FROM user_passkeys ORDER BY id";
        let before: Vec<StoredKey> = sqlx::query_as(SELECT_KEYS).fetch_all(&pool).await.unwrap();
        assert_eq!(before.len(), 1);
        pool.close().await;
        assert_eq!(wipe_projector_at(&db_path).await.unwrap(), (1, 0));
        let pool = open(&db_path).await;
        let after: Vec<StoredKey> = sqlx::query_as(SELECT_KEYS).fetch_all(&pool).await.unwrap();
        assert_eq!(
            before, after,
            "all credential fields, including counters and IDs, survive"
        );
        let restored_epoch: String = sqlx::query_scalar(
            "SELECT passkey_enrollment_epoch FROM users WHERE username = 'alice'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(epoch, restored_epoch);
        assert_eq!(
            crate::passkey::list(&pool, "alice").await.unwrap()[0].id,
            info.id
        );
        // Simulate service restart: no pre-wipe in-memory state can mask a
        // missing credential or changed discoverable user handle.
        let service = svc();
        let (id, options) = service.start_login("wipe-test").unwrap();
        let assertion = sign(
            &mut authenticator,
            ORIGIN,
            serde_json::to_value(options).unwrap(),
            &handle,
            |_| {},
        );
        let login = service
            .finish_login(&pool, &Default::default(), "wipe-test", &id, &assertion)
            .await
            .unwrap();
        assert_eq!(login.username, "alice");
        assert_eq!(login.role, crate::auth::Role::Operator);
        pool.close().await;
        remove_db_files(&db_path).unwrap();
    }

    #[tokio::test]
    async fn wipe_upgrades_legacy_accounts_without_passkey_schema() {
        let db_path = temp_db_path("legacy-passkeys");
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{db_path}"))
            .unwrap()
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE users (username TEXT PRIMARY KEY, password_hash TEXT, role TEXT, disabled INTEGER, must_change_pw INTEGER, created_at TEXT, updated_at TEXT); INSERT INTO users VALUES ('alice', 'hash', 'operator', 0, 0, '2026-01-02 03:04:05', '2026-01-02 03:04:05');")
            .execute(&pool).await.unwrap();
        pool.close().await;
        assert_eq!(wipe_projector_at(&db_path).await.unwrap(), (1, 0));
        let pool = open(&db_path).await;
        let epoch: String = sqlx::query_scalar(
            "SELECT passkey_enrollment_epoch FROM users WHERE username = 'alice'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(epoch.len(), 64);
        assert!(
            crate::passkey::list(&pool, "alice")
                .await
                .unwrap()
                .is_empty()
        );
        pool.close().await;
        remove_db_files(&db_path).unwrap();
    }

    #[tokio::test]
    async fn wipe_restore_failure_preserves_original_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("projector.db");
        let db_path = db_path.to_str().unwrap();
        let pool = open(db_path).await;
        sqlx::raw_sql(
            "INSERT INTO deploy_plans (
                plan_id, record_version, plan_digest, content, job_manifest, job_id, role,
                not_before, expires_at, state, revision, created_by, created_at, approved_by, approved_at
             ) VALUES ('plan', 1, lower(hex(zeroblob(32))), '{}', '{}', 'job', 'cli',
                       10, 90, 'approved', 1, 'author', 8, 'reviewer', 9);
             INSERT INTO deploy_plan_applications VALUES ('plan', 'pc', 'exec', 12);
             ALTER TABLE deploy_plan_applications ADD COLUMN future_proof TEXT DEFAULT 'retained';",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let err = wipe_projector_at(db_path).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("restore deploy_plan_applications"),
            "{err:#}"
        );
        let pool = open(db_path).await;
        let row: (String, String, String) = sqlx::query_as(
            "SELECT state, exec_id, future_proof
             FROM deploy_plans JOIN deploy_plan_applications USING(plan_id)
             WHERE plan_id = 'plan' AND pc_id = 'pc'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, ("approved".into(), "exec".into(), "retained".into()));
        pool.close().await;
    }

    #[tokio::test]
    async fn wipe_on_missing_db_is_a_noop() {
        // A fresh box (no DB yet): snapshot finds nothing, the wipe still
        // creates a migrated DB, and zero accounts are restored.
        let db_path = temp_db_path("missing");
        assert!(!Path::new(&db_path).exists());
        let (users, groups) = wipe_projector_at(&db_path).await.unwrap();
        assert_eq!(users, 0);
        assert_eq!(groups, 0);
        assert!(Path::new(&db_path).exists(), "schema is (re)created");

        let pool = open(&db_path).await;
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(users, 0);
        pool.close().await;
        let _ = remove_db_files(&db_path);
    }
}

#[cfg(test)]
mod key_generate_tests {
    use super::resolve_kid;

    const TODAY: &str = "20260728";

    #[test]
    fn a_fresh_host_gets_a_date_stamped_id() {
        assert_eq!(
            resolve_kid(false, None, false, None, TODAY, "HKLM").unwrap(),
            "backend-20260728"
        );
    }

    #[test]
    fn an_explicit_id_wins() {
        assert_eq!(
            resolve_kid(false, None, false, Some("prod-signer"), TODAY, "HKLM").unwrap(),
            "prod-signer"
        );
    }

    #[test]
    fn an_existing_key_is_not_replaced_without_rotate() {
        // The guard the PR body calls a fleet-safety property. It could not be
        // tested while it lived behind `read_hklm_value`, which returns None
        // on the CI runners.
        let err =
            resolve_kid(true, Some("backend-20260101"), false, None, TODAY, "HKLM").unwrap_err();
        assert!(err.contains("--rotate"), "{err}");
    }

    #[test]
    fn rotate_mints_a_new_id_alongside_the_old() {
        assert_eq!(
            resolve_kid(true, Some("backend-20260101"), true, None, TODAY, "HKLM").unwrap(),
            "backend-20260728"
        );
    }

    #[test]
    fn rotating_twice_in_a_day_refuses_to_reuse_the_id() {
        // Two different keys sharing an id is the worst outcome available
        // here: agents hold one public key under that id and receive
        // signatures made by another, so every command reports a bad
        // signature — fleet-wide, and looking exactly like a forgery.
        let err =
            resolve_kid(true, Some("backend-20260728"), true, None, TODAY, "HKLM").unwrap_err();
        assert!(err.contains("--kid"), "{err}");

        // An explicit distinct id is the way through.
        assert_eq!(
            resolve_kid(
                true,
                Some("backend-20260728"),
                true,
                Some("backend-20260728b"),
                TODAY,
                "HKLM"
            )
            .unwrap(),
            "backend-20260728b"
        );
    }

    fn env_store() -> (tempfile::TempDir, crate::command_key::Store) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kanade.env"), "KANADE_JWT_SECRET=j\n").unwrap();
        let store = crate::command_key::Store::EnvFile(dir.path().to_path_buf());
        (dir, store)
    }

    #[test]
    fn generate_writes_a_usable_key_into_the_env_file() {
        let (dir, store) = env_store();
        let (kid, generated, _) = super::generate_into(&store, false, false, None, TODAY).unwrap();
        assert_eq!(kid, "backend-20260728");
        let stored = store.load().unwrap().current;
        let signer = kanade_shared::signing::Signer::from_secret(
            stored.secret.as_deref().unwrap(),
            stored.kid.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            kanade_shared::signing::fingerprint(&signer.verifying_key()),
            generated.fingerprint
        );
        let text = std::fs::read_to_string(dir.path().join("kanade.env")).unwrap();
        assert!(text.starts_with("KANADE_JWT_SECRET=j\n"), "{text}");
    }

    #[test]
    fn generate_refuses_to_overwrite_and_rotates_only_when_asked() {
        let (_dir, store) = env_store();
        let (_, first, _) = super::generate_into(&store, false, false, None, TODAY).unwrap();
        let before = store.load().unwrap();

        let err = super::generate_into(&store, false, false, None, "20260729")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("--rotate"), "{err}");
        assert_eq!(store.load().unwrap(), before);

        let (kid, second, slot) =
            super::generate_into(&store, true, false, None, "20260729").unwrap();
        assert_eq!(kid, "backend-20260729");
        assert_eq!(slot, super::KeySlot::Next);
        assert_ne!(first.fingerprint, second.fingerprint);
        // The new key is prepared beside the current one, which a restart
        // still signs with.
        let keys = store.load().unwrap();
        assert_eq!(keys.current, before.current);
        assert_eq!(keys.current.fingerprint(), Some(first.fingerprint));
        assert_eq!(keys.next.kid.as_deref(), Some("backend-20260729"));
        assert_eq!(keys.next.fingerprint(), Some(second.fingerprint));
    }

    #[test]
    fn rotate_is_refused_while_a_next_key_is_prepared() {
        let (_dir, store) = env_store();
        super::generate_into(&store, false, false, None, TODAY).unwrap();
        super::generate_into(&store, true, false, None, "20260729").unwrap();
        let before = store.load().unwrap();
        for now in [false, true] {
            let err = super::generate_into(&store, true, now, Some("third"), "20260730")
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("command-key-discard"), "{err}");
            assert_eq!(store.load().unwrap(), before);
        }
        // Discarding makes room for another.
        store.discard_next().unwrap();
        super::generate_into(&store, true, false, Some("third"), "20260730").unwrap();
        assert_eq!(store.load().unwrap().next.kid.as_deref(), Some("third"));
    }

    #[test]
    fn rotate_never_writes_over_a_current_key_it_cannot_read() {
        // Whatever the service makes of it, a plain --rotate must not replace
        // it; --now is the deliberate way.
        let (dir, store) = env_store();
        let path = dir.path().join("kanade.env");
        let text = "KANADE_JWT_SECRET=j\nKANADE_COMMAND_SIGNING_KEY=not-a-seed\n\
                    KANADE_COMMAND_SIGNING_KID=k-old\n";
        std::fs::write(&path, text).unwrap();
        let err = super::generate_into(&store, true, false, None, TODAY)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("--rotate --now"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let (kid, _, slot) = super::generate_into(&store, true, true, None, TODAY).unwrap();
        assert_eq!(slot, super::KeySlot::Current);
        assert_eq!(
            store.load().unwrap().current.kid.as_deref(),
            Some(kid.as_str())
        );
    }

    #[test]
    fn rotate_now_replaces_the_current_key_at_once() {
        let (_dir, store) = env_store();
        let (_, first, _) = super::generate_into(&store, false, false, None, TODAY).unwrap();
        let (kid, second, slot) =
            super::generate_into(&store, true, true, None, "20260729").unwrap();
        assert_eq!(slot, super::KeySlot::Current);
        let keys = store.load().unwrap();
        assert_eq!(keys.current.kid.as_deref(), Some(kid.as_str()));
        assert_eq!(keys.current.fingerprint(), Some(second.fingerprint.clone()));
        assert_ne!(keys.current.fingerprint(), Some(first.fingerprint));
        assert!(keys.next.is_empty());
        // Still never under the id the old key had.
        let err = super::generate_into(&store, true, true, None, "20260729")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("--kid"), "{err}");
    }

    #[tokio::test]
    async fn next_key_coverage_reads_the_agents_table_and_a_missing_db_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("kanade.db");
        let db_path = db.to_str().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(crate::shutdown::sqlite_options(db_path).unwrap())
            .await
            .unwrap();
        sqlx::query("CREATE TABLE agents (pc_id TEXT PRIMARY KEY, command_keys TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        for (pc, keys) in [
            (
                "PC1",
                Some(r#"["old:1111111111111111","new:2222222222222222"]"#),
            ),
            ("PC2", Some(r#"["old:1111111111111111"]"#)),
            ("PC3", None),
        ] {
            sqlx::query("INSERT INTO agents (pc_id, command_keys) VALUES (?, ?)")
                .bind(pc)
                .bind(keys)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;

        let rows = super::read_command_keys(db_path).await.unwrap();
        let c =
            crate::command_key::coverage(rows.iter().map(Option::as_deref), "new:2222222222222222");
        assert_eq!((c.holding, c.lacking, c.unreported), (1, 1, 1));

        // Read-only: a missing DB is reported, never created empty and
        // counted as zero PCs.
        let missing = dir.path().join("missing.db");
        assert!(
            super::read_command_keys(missing.to_str().unwrap())
                .await
                .is_err()
        );
        assert!(!missing.exists());
    }

    #[test]
    fn generate_needs_the_env_file_setup_sh_creates() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::command_key::Store::EnvFile(dir.path().to_path_buf());
        assert!(super::generate_into(&store, false, false, None, TODAY).is_err());
        assert!(!dir.path().join("kanade.env").exists());
    }
}

#[cfg(test)]
mod signing_bootstrap_tests {
    use super::{SigningBootstrapDecision, decide_signing_bootstrap};

    #[test]
    fn a_fresh_install_marker_with_no_key_generates() {
        assert_eq!(
            decide_signing_bootstrap(true, false, false),
            SigningBootstrapDecision::Generate
        );
    }

    #[test]
    fn no_marker_and_no_key_does_nothing_not_generate() {
        // The reimage/registry-loss scenario this whole design exists to
        // protect: a host that lost its key looks identical to one that was
        // never provisioned, and must never be treated as fresh.
        assert_eq!(
            decide_signing_bootstrap(false, false, false),
            SigningBootstrapDecision::Nothing
        );
    }

    #[test]
    fn an_ordinary_restart_with_an_existing_key_and_no_marker_does_nothing() {
        assert_eq!(
            decide_signing_bootstrap(false, true, true),
            SigningBootstrapDecision::Nothing
        );
    }

    #[test]
    fn a_stale_marker_next_to_an_existing_key_only_clears_the_marker() {
        assert_eq!(
            decide_signing_bootstrap(true, true, true),
            SigningBootstrapDecision::ConsumeMarkerOnly
        );
    }

    #[test]
    fn a_key_without_its_kid_is_inconsistent() {
        assert_eq!(
            decide_signing_bootstrap(false, true, false),
            SigningBootstrapDecision::Inconsistent
        );
        assert_eq!(
            decide_signing_bootstrap(true, true, false),
            SigningBootstrapDecision::Inconsistent
        );
    }

    #[test]
    fn a_kid_without_its_key_is_inconsistent() {
        assert_eq!(
            decide_signing_bootstrap(false, false, true),
            SigningBootstrapDecision::Inconsistent
        );
    }
}
