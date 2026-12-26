//! `GET /api/agents/installer` — generate an agent installer archive on the
//! fly, for Windows (ZIP), Linux or macOS (tar.gz). Sibling endpoints
//! `GET /api/agents/installer.ps1` / `GET /api/agents/installer.sh` return
//! generated one-liner scripts that download + extract + run that archive
//! in a single pasted command (each embeds the caller's own Bearer token
//! so the inner download is authenticated). `installer.sh` serves both
//! Linux and macOS, picking the archive by `uname -s` (plus `uname -m` on
//! Linux; macOS is Apple Silicon only, probed via `sysctl`).
//!
//! Self-service: the route sits in the viewer+ base router, gated by the
//! `agent-install` page feature, so a restricted "download user" account
//! (viewer + ONLY that feature) can kit a fresh machine: extract, run the
//! bootstrap as admin/root, done. There is no request body and no version
//! parameter — the caller picks only the platform
//! (`?os=windows|linux|macos`, default `windows`; `?arch=x86_64|aarch64`,
//! default `x86_64`, except macOS where the only — and default — arch is
//! `aarch64`: Intel Macs are unsupported and `?os=macos&arch=x86_64` is a
//! 400). The archive always bundles the latest release FOR
//! THAT PLATFORM (by Object Store `modified`, over the platform's keys —
//! bare keys for Windows, `<version>-linux-<arch>` for Linux,
//! `<version>-macos-aarch64` for macOS; see kanade_shared::bin_platform),
//! and the NATS url/token it bakes in come from the `agent_install`
//! section of the server-settings document (falling back to this
//! backend's own `[nats] url`, no token).
//!
//! Windows ZIP contents:
//!
//!   * `kanade-agent.exe` — the bytes of the latest release from the
//!     `agent_releases` Object Store.
//!   * `agent.toml` — the repo's `configs/agent.toml` with the single
//!     `nats_url` line rewritten to the settings (or backend) NATS URL.
//!   * `deploy-agent.ps1` — the canonical `scripts/deploy/agent.ps1`,
//!     verbatim. All install logic lives there; this module only wraps it.
//!   * `install-agent.ps1` — a generated wrapper that invokes
//!     `deploy-agent.ps1` with the configured `-NatsToken`, the agent role's
//!     `-NatsUser` / `-NatsPassword` when both are configured, and, when this
//!     backend signs commands, a `-CommandKeys` ring holding the backend's
//!     own PUBLIC key (never a break-glass key — those are distributed
//!     separately, by hand).
//!   * `install.cmd` — a generated CRLF bootstrap for double-click
//!     installs (PowerShell with a bypass policy, pause-on-failure).
//!   * `README.txt` — the two-step instructions.
//!
//! Linux tar.gz contents (the `deploy/linux/bundle-agent.sh` layout,
//! relative to the extraction root):
//!
//!   * `bin/kanade-agent` (0755) — the latest `<version>-linux-<arch>`
//!     release.
//!   * `etc/agent.toml` — same rewritten config as the Windows ZIP.
//!   * `systemd/kanade-agent.service` — the repo unit, verbatim.
//!   * `setup-agent.sh` (0755) — the canonical Linux installer, verbatim.
//!     It resolves the token from `KANADE_NATS_TOKEN` → co-located
//!     `nats.env` → existing `agent.env` → hard fail, and overrides
//!     `nats_url` only when `KANADE_NATS_URL` is set.
//!   * `install.sh` (0755) — a generated wrapper: exports
//!     `KANADE_NATS_TOKEN` when (and only when) the settings carry one,
//!     `KANADE_NATS_USER` / `KANADE_NATS_PASSWORD` when both are configured,
//!     `KANADE_COMMAND_KEYS` when this backend signs commands and
//!     `KANADE_REQUIRE_SIGNED_COMMANDS=1` when the require-signed-commands
//!     setting is on and there is a key to back it, then
//!     `exec ./setup-agent.sh --repair-broker`. Caller overrides, including
//!     `KANADE_NATS_URL`, are passed separately for fresh installs only.
//!   * `README.txt` — extract + `sudo ./install.sh` instructions, with
//!     the same command-signing / enforcement note the Windows ZIP carries.
//!
//! macOS tar.gz contents (same shape, launchd instead of systemd):
//!
//!   * `bin/kanade-agent` (0755) — the latest `<version>-macos-aarch64`
//!     release (a thin Apple Silicon Mach-O).
//!   * `etc/agent.toml` — same rewritten config as the Windows ZIP.
//!   * `launchd/com.kanade.agent.plist` — the repo LaunchDaemon, verbatim.
//!   * `setup-agent-macos.sh` (0755) — the canonical macOS installer
//!     (`deploy/macos/setup-agent.sh`), verbatim. Token from
//!     `KANADE_NATS_TOKEN` → existing `agent.env` → hard fail; `nats_url`
//!     overridden only when `KANADE_NATS_URL` is set.
//!   * `install.sh` (0755) — the same generated wrapper as Linux, handing
//!     over to `setup-agent-macos.sh`.
//!   * `README.txt` — extract + `sudo ./install.sh`, the Gatekeeper note,
//!     and the same command-signing / enforcement note.

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use kanade_shared::bin_platform::{
    LINUX_SUFFIX_AARCH64, LINUX_SUFFIX_X86_64, MACOS_SUFFIX_AARCH64, platform_of_key,
};
use kanade_shared::kv::OBJECT_AGENT_RELEASES;
use kanade_shared::wire::ServerSettings;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tracing::{info, warn};

use super::AppState;
use crate::audit;
use crate::audit::Caller;

// The installer ships six files verbatim: the stock agent config, the
// three canonical install scripts, and the systemd unit + launchd plist.
// They are `include_str!`d from `crates/kanade-backend/assets/`, which is
// a COPY of the canonical originals at the workspace root.
//
// The copy exists for one reason: `cargo package` only puts the crate
// directory into the tarball, so an `include_str!` reaching outside it
// compiles everywhere EXCEPT the verification build `cargo publish` runs on
// the packaged copy. That failed every release from v0.45.5 to v0.45.9 — and
// only crates.io, never CI or a local build, because both of those compile in
// the workspace where the originals are right there (#1364). The publish job
// runs the members in topological order and stops on the first failure, so
// one unpackageable crate also held back `kanade` (the CLI, which
// `cargo install` and `self-update` read) at 0.45.4 for five releases.
//
// Duplication is the cost, and it is guarded rather than trusted:
// `assets_match_the_workspace_originals` below fails if a copy drifts. The
// test compiles only in the workspace (`cargo package` builds lib and bins,
// not tests — which is why kanade-shared's test-only `include_str!`s of the
// same kind have always published fine), so it runs exactly where drift can
// be introduced.

/// The stock agent config every fresh install starts from. The single
/// `nats_url` line ([`NATS_URL_LINE`]) is rewritten per request.
const AGENT_TOML_TEMPLATE: &str = include_str!("../../assets/agent.toml");

/// The canonical deploy script, shipped unmodified so the installer can
/// never drift from what `scripts/deploy/agent.ps1` documents.
const DEPLOY_AGENT_PS1: &str = include_str!("../../assets/deploy-agent.ps1");

/// The canonical Linux install script + systemd unit, shipped verbatim for
/// the same reason — all Linux install logic lives in `setup-agent.sh`.
const SETUP_AGENT_SH: &str = include_str!("../../assets/setup-agent.sh");
const AGENT_SERVICE: &str = include_str!("../../assets/kanade-agent.service");

/// The canonical macOS install script + LaunchDaemon plist, verbatim —
/// all macOS install logic lives in `deploy/macos/setup-agent.sh`.
const SETUP_AGENT_MACOS_SH: &str = include_str!("../../assets/setup-agent-macos.sh");
const AGENT_PLIST: &str = include_str!("../../assets/com.kanade.agent.plist");

/// The exact `[agent]` line in `configs/agent.toml` that carries the
/// loopback default. Matched verbatim (and replaced exactly once) so a
/// template edit that moves or rewords the line fails loudly at request
/// time instead of silently shipping an unrewritten loopback config.
const NATS_URL_LINE: &str = "nats_url = 'nats://127.0.0.1:4222'";

/// Which OS the generated installer targets. Default Windows (the
/// pre-Linux behavior, so existing links keep working).
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum InstallerOs {
    #[default]
    Windows,
    Linux,
    Macos,
}

impl InstallerOs {
    fn as_str(&self) -> &'static str {
        match self {
            InstallerOs::Windows => "windows",
            InstallerOs::Linux => "linux",
            InstallerOs::Macos => "macos",
        }
    }
}

/// Which CPU architecture a Linux/macOS installer targets. Default x86_64
/// (aarch64 on macOS, its only supported arch).
/// (Windows releases sit at the bare `<version>` key regardless of arch —
/// the key scheme's backward-compat decision — so this only filters Linux
/// and macOS.)
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
enum InstallerArch {
    #[default]
    X86_64,
    Aarch64,
}

impl InstallerArch {
    fn as_str(&self) -> &'static str {
        match self {
            InstallerArch::X86_64 => "x86_64",
            InstallerArch::Aarch64 => "aarch64",
        }
    }

    /// The Object Store key suffix for this arch's Linux releases.
    fn linux_suffix(&self) -> &'static str {
        match self {
            InstallerArch::X86_64 => LINUX_SUFFIX_X86_64,
            InstallerArch::Aarch64 => LINUX_SUFFIX_AARCH64,
        }
    }
}

/// `?os=windows|linux|macos&arch=x86_64|aarch64` — both optional, unknown
/// values rejected 400 by the Query extractor's serde failure.
#[derive(Deserialize, Debug, Default)]
pub struct InstallerParams {
    #[serde(default)]
    os: InstallerOs,
    #[serde(default)]
    arch: Option<InstallerArch>,
    attempt: Option<String>,
}

impl InstallerParams {
    /// The effective arch for this request: the explicit `?arch=`, else
    /// the OS default (x86_64; aarch64 on macOS). Intel Macs are
    /// unsupported — `?os=macos&arch=x86_64` is a 400, decided here before
    /// any store lookup.
    fn resolve_arch(&self) -> Result<InstallerArch, (StatusCode, String)> {
        match (self.os, self.arch) {
            (InstallerOs::Macos, Some(InstallerArch::X86_64)) => Err((
                StatusCode::BAD_REQUEST,
                "Intel (x86_64) Macs are not supported — kanade supports Apple Silicon (arm64) \
                 Macs only; use arch=aarch64"
                    .to_string(),
            )),
            (InstallerOs::Macos, None) => Ok(InstallerArch::Aarch64),
            (_, arch) => Ok(arch.unwrap_or_default()),
        }
    }
}

pub async fn installer(
    State(state): State<AppState>,
    caller: Caller,
    Query(params): Query<InstallerParams>,
) -> Result<Response, (StatusCode, String)> {
    let arch = params.resolve_arch()?;
    if let Some(id) = &params.attempt {
        super::install_attempts::check_download(&state.pool, id, &caller).await?;
        audit::record(
            &state.nats,
            "operator",
            "agent_installer_download_started",
            Some(id),
            Some(&caller),
            serde_json::json!({"attempt_id": id, "os": params.os.as_str()}),
        )
        .await;
    }
    let store = state
        .jetstream
        .get_object_store(OBJECT_AGENT_RELEASES)
        .await
        .map_err(|e| {
            warn!(error = %e, "get_object_store agent_releases");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "Object Store '{OBJECT_AGENT_RELEASES}' not found — the backend creates it at startup, so it was removed since or this broker is not the one expected; check `GET /api/jetstream/status` (restarting the backend recreates it)"
                ),
            )
        })?;

    // Always the latest release FOR THE REQUESTED PLATFORM by `modified`
    // (mirrors `agent_releases::list_releases` ordering) — a self-service
    // download offers no version choice, only os/arch.
    let key = {
        let metas = crate::projector::object_meta::list_bucket(&state.pool, OBJECT_AGENT_RELEASES)
            .await
            .map_err(|e| {
                warn!(error = %e, "object_store_meta list agent_releases");
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            })?;
        let rows: Vec<(String, Option<String>)> =
            metas.into_iter().map(|m| (m.key, m.modified)).collect();
        match latest_key_for_platform(&rows, params.os, arch) {
            Some(k) => k,
            None => {
                let label = match params.os {
                    InstallerOs::Windows => "windows".to_string(),
                    InstallerOs::Linux => format!("linux-{}", arch.as_str()),
                    InstallerOs::Macos => format!("macos-{}", arch.as_str()),
                };
                return Err((
                    StatusCode::NOT_FOUND,
                    format!(
                        "no {label} agent releases in {OBJECT_AGENT_RELEASES} — publish one first \
                         (`kanade agent publish`)"
                    ),
                ));
            }
        }
    };
    check_version(&key)?;

    // The NATS coordinates baked into the archive come from the
    // server-settings document, NOT from the caller — a self-service
    // download user must never choose (or see) them.
    let settings = super::server_settings::load(&state).await.map_err(|e| {
        warn!(error = %format!("{e:#}"), "read server_settings for installer");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read server_settings: {e:#}"),
        )
    })?;
    let (nats_url, nats_token, user_pair) = resolve_nats(&settings, &state.nats_url)?;
    let agent_toml = render_agent_toml(&nats_url)?;

    // Read the release binary. ~20 MB in memory is acceptable — the
    // publish path already buffers 64 MB multipart bodies.
    let mut obj = store.get(&key).await.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("not found") || msg.contains("no objects") {
            return (
                StatusCode::NOT_FOUND,
                format!("release '{key}' not in Object Store"),
            );
        }
        warn!(error = %e, %key, "object_store.get");
        (StatusCode::INTERNAL_SERVER_ERROR, msg)
    })?;
    let mut exe = Vec::with_capacity(obj.info().size);
    obj.read_to_end(&mut exe).await.map_err(|e| {
        warn!(error = %e, %key, "read agent binary");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read agent binary '{key}': {e}"),
        )
    })?;

    // Archive assembly is CPU-bound (deflate/gzip over ~20 MB) — built in
    // a spawn_blocking closure below.
    //
    // When this backend signs commands, provision the fresh agent's ring with
    // THIS backend's own public key — nothing else — on every OS. Break-glass
    // keys are never bundled; an operator distributes those separately.
    let keyring = state.commands.keyring_entry();
    let command_keys = match &keyring {
        Some(entry) => Some(serde_json::to_string(&vec![entry]).map_err(|e| {
            warn!(error = %e, "serialize command keyring");
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        })?),
        None => None,
    };
    let enforcement_requested = settings
        .agent_install
        .as_ref()
        .and_then(|ai| ai.require_signed_commands)
        .unwrap_or(false);
    let enforcement = resolve_enforcement(enforcement_requested, keyring.is_some());
    if enforcement == EnforcementPlan::RequestedButNoKey {
        warn!(
            %key,
            "installer: require_signed_commands is set but this backend has no command-signing \
             key — the generated installer will not enable enforcement"
        );
    }
    let (content_type, filename, payload, command_keys_embedded) = match params.os {
        InstallerOs::Windows => {
            let install_ps1 = render_install_ps1(
                &key,
                nats_token.as_deref(),
                user_pair.as_ref(),
                command_keys.as_deref(),
                enforcement == EnforcementPlan::Embedded,
                has_broker_editor(&exe),
            );
            let install_cmd = render_install_cmd(&key);
            let mut readme = render_readme(&key, command_keys.is_some(), enforcement);
            if user_pair.is_some() {
                readme.push_str(&user_pair_note("\r\n"));
            }
            let entries: Vec<(&str, Vec<u8>)> = vec![
                ("kanade-agent.exe", exe),
                ("agent.toml", agent_toml.into_bytes()),
                ("deploy-agent.ps1", DEPLOY_AGENT_PS1.as_bytes().to_vec()),
                ("install-agent.ps1", install_ps1.into_bytes()),
                ("install.cmd", install_cmd.into_bytes()),
                ("README.txt", readme.into_bytes()),
            ];
            let zip_bytes = tokio::task::spawn_blocking(move || build_zip(entries))
                .await
                .map_err(|e| {
                    warn!(error = %e, "installer zip task join");
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("zip task: {e}"))
                })?
                .map_err(|e| {
                    warn!(error = %e, "build installer zip");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("build installer zip: {e}"),
                    )
                })?;
            (
                "application/zip",
                format!("kanade-agent-installer-{key}.zip"),
                zip_bytes,
                command_keys.is_some(),
            )
        }
        InstallerOs::Linux | InstallerOs::Macos => {
            let entries = unix_tar_entries(
                params.os,
                &key,
                exe,
                agent_toml,
                nats_token.as_deref(),
                user_pair.as_ref(),
                command_keys.as_deref(),
                enforcement,
            );
            let tgz_bytes = tokio::task::spawn_blocking(move || build_tar_gz(entries))
                .await
                .map_err(|e| {
                    warn!(error = %e, "installer tar task join");
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("tar task: {e}"))
                })?
                .map_err(|e| {
                    warn!(error = %e, "build installer tarball");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("build installer tarball: {e}"),
                    )
                })?;
            info!(%key, arch = arch.as_str(), "installer: tar.gz generated");
            (
                "application/gzip",
                format!("kanade-agent-installer-{key}.tar.gz"),
                tgz_bytes,
                command_keys.is_some(),
            )
        }
    };

    if let Some(id) = &params.attempt {
        super::install_attempts::claim_download(&state.pool, id, &caller, params.os.as_str())
            .await?;
    }

    info!(%key, os = params.os.as_str(), nats_url = %nats_url, "installer: archive generated");

    audit::record(
        &state.nats,
        "operator",
        "agent_installer_download",
        Some(&key),
        Some(&caller),
        // NEVER the token or the user pair themselves — only that they
        // were embedded.
        serde_json::json!({
            "version": key,
            "attempt_id": params.attempt,
            "os": params.os.as_str(),
            "arch": arch.as_str(),
            "nats_url": nats_url,
            "token_embedded": nats_token.is_some(),
            "user_pair_embedded": user_pair.is_some(),
            "command_keys_embedded": command_keys_embedded,
        }),
    )
    .await;

    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        Body::from(payload),
    )
        .into_response())
}

// ─── GET /api/agents/installer.ps1 + installer.sh — one-liner scripts ───

/// `GET /api/agents/installer.ps1` — a generated PowerShell one-liner
/// installer: download the Windows ZIP (authenticated as the caller) into
/// a temp dir, extract, run `install-agent.ps1` — elevated via UAC for
/// just the install step when the caller isn't already admin. On failure
/// the temp dir is kept and safe progress events identify the failing stage.
/// The reporting capability stays in the unelevated parent.
pub async fn installer_ps1(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (base, token) = script_context(&state, &headers)?;

    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        one_liner(&state.pool, &caller, &base, &token, true).await,
    )
        .into_response())
}

/// `GET /api/agents/installer.sh` — a generated POSIX sh one-liner
/// installer for Linux AND macOS: map `uname -s` to a release OS and the
/// CPU to a release arch (`uname -m` on Linux; `sysctl hw.optional.arm64`
/// on macOS, Apple Silicon only), download that tar.gz (authenticated as
/// the caller), extract, run `install.sh`. The copyable command checks the
/// final marker before piping the script to `sudo bash`.
pub async fn installer_sh(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (base, token) = script_context(&state, &headers)?;

    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        one_liner(&state.pool, &caller, &base, &token, false).await,
    )
        .into_response())
}

async fn one_liner(
    pool: &sqlx::SqlitePool,
    caller: &Caller,
    base: &str,
    token: &str,
    windows: bool,
) -> String {
    let (id, key) = match super::install_attempts::issue(
        pool,
        caller,
        if windows { "windows" } else { "unix" },
    )
    .await
    {
        Ok(attempt) => attempt,
        Err(_) => {
            warn!(
                "installation telemetry unavailable; serving installer with local diagnostics only"
            );
            (uuid::Uuid::new_v4().to_string(), String::new())
        }
    };
    let script = if windows {
        track_installer_ps1(base, &id, &key, render_installer_ps1(base, token))
    } else {
        track_installer_sh(base, &id, &key, render_installer_sh(base, token))
    };
    if key.is_empty() {
        script
            .replace(&format!("?attempt={id}"), "")
            .replace(&format!("&attempt={id}"), "")
    } else {
        script
    }
}

/// The two values baked into a one-liner script: this backend's absolute
/// base URL and the caller's own Bearer token (so the script's inner
/// archive download authenticates as the same account that generated it —
/// the token expires with that session, which the script header says).
///
/// The base URL rule is exactly the account-email one
/// (`password_setup::link_base`): configured `[server] public_url` when
/// set, else derived from the request `Host` (+ `X-Forwarded-Proto`)
/// header. The `Host` fallback is acceptable here for the same reason it
/// is there: the caller is authenticated, so a spoofed Host only poisons
/// their own script.
fn script_context(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(String, String), (StatusCode, String)> {
    let base = super::password_setup::link_base(state.public_url.as_deref(), headers).ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "cannot derive the backend's base URL (no [server] public_url configured and no Host \
         header on the request) — set public_url in backend.toml"
            .to_string(),
    ))?;
    let token = bearer_token(headers).ok_or((
        StatusCode::BAD_REQUEST,
        "script generation requires a Bearer Authorization header".to_string(),
    ))?;
    Ok((base, token.to_string()))
}

/// The raw token out of an `Authorization: Bearer <token>` header, or
/// `None` when the header is missing, malformed, or empty. (The header
/// always exists on authenticated calls — `auth::verify` required it —
/// but a service-token or auth-disabled caller may present something
/// else, hence the graceful 400 path.)
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
}

/// The generated `installer.ps1` one-liner (CRLF line endings). `base`
/// and `token` are embedded as PowerShell single-quoted literals
/// ([`ps_quote`]), so a `'` in either can't break out.
fn render_installer_ps1(base: &str, token: &str) -> String {
    let zip_url = ps_quote(&format!("{base}/api/agents/installer"));
    let auth = ps_quote(&format!("Bearer {token}"));
    let mut s = String::new();
    s.push_str(
        "# kanade-agent one-liner installer (generated by kanade-backend — do not edit)\r\n",
    );
    s.push_str("# Installs the latest agent as a Windows service. The embedded token expires\r\n");
    s.push_str("# with the issuer's session.\r\n");
    s.push_str("param([hashtable]$KanadeResult)\r\n");
    s.push_str("$ErrorActionPreference = 'Stop'\r\n");
    s.push_str("$tmp = Join-Path $env:TEMP ('kanade-agent-install-' + [guid]::NewGuid())\r\n");
    s.push_str("New-Item -ItemType Directory -Path $tmp | Out-Null\r\n");
    s.push_str("$zip = Join-Path $tmp 'installer.zip'\r\n");
    s.push_str("try {\r\n");
    s.push_str(&format!(
        "    Invoke-WebRequest -Uri {zip_url} -Headers @{{ Authorization = {auth} }} -OutFile $zip\r\n"
    ));
    s.push_str("    Expand-Archive -Path $zip -DestinationPath $tmp\r\n");
    s.push_str("    $installScript = Join-Path $tmp 'install-agent.ps1'\r\n");
    s.push_str("    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)\r\n");
    s.push_str("    if ($isAdmin) {\r\n");
    s.push_str("        & $installScript\r\n");
    s.push_str("        $code = $LASTEXITCODE\r\n");
    s.push_str("    } else {\r\n");
    s.push_str("        # Elevate ONLY the install step (UAC prompt); the download above\r\n");
    s.push_str(
        "        # already ran unelevated, so the token never reaches an admin process.\r\n",
    );
    s.push_str("        $proc = Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',\"`\"$installScript`\"\" -Wait -PassThru\r\n");
    s.push_str("        $code = $proc.ExitCode\r\n");
    s.push_str("    }\r\n");
    s.push_str("    if ($code -ne 0) { throw \"install failed (exit $code)\" }\r\n");
    s.push_str("    Write-Host \"kanade-agent installed.\"\r\n");
    s.push_str("    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue\r\n");
    s.push_str("} catch {\r\n");
    s.push_str("    # Covers every failure path (download, extract, admin-direct throw,\r\n");
    s.push_str("    # and the exit-code check above): $tmp survives so there's something\r\n");
    s.push_str("    # to inspect, and install.log is named only once it actually exists.\r\n");
    s.push_str("    $log = Join-Path $tmp 'install.log'\r\n");
    s.push_str(
        "    $hint = if ($log -and (Test-Path -LiteralPath $log -PathType Leaf -ErrorAction SilentlyContinue)) { \" See $log for details.\" } elseif ($tmp -and (Test-Path -LiteralPath $tmp -PathType Container -ErrorAction SilentlyContinue)) { \" Installer files kept at $tmp.\" } else { ' No local progress log was written.' }\r\n",
    );
    s.push_str("    throw \"$($_.Exception.Message)$hint\"\r\n");
    s.push_str("}\r\n");
    // Keep the result protocol marker last and in sync with AgentInstall.tsx.
    s.push_str("# kanade-installer-result-v1\r\n");
    s
}

/// The generated `installer.sh` one-liner (LF line endings). `base` and
/// `token` are embedded as POSIX single-quoted literals ([`sh_quote`]).
/// One script for both unix platforms: `uname -s` picks the archive
/// (Linux → `os=linux`, Darwin → `os=macos`). On Linux `uname -m` picks
/// the arch. On macOS only Apple Silicon is supported, and `uname -m` is
/// NOT trusted there — a Rosetta-translated shell reports `x86_64` on an
/// Apple Silicon Mac — so the script asks `sysctl -n hw.optional.arm64`
/// (`1` on Apple Silicon even under Rosetta, absent/`0` on Intel) and
/// refuses Intel Macs outright. Everything it runs exists on a stock
/// macOS too (`mktemp -d`, `sysctl`, bsdtar's `tar xzf`, curl).
fn render_installer_sh(base: &str, token: &str) -> String {
    let url_os = sh_quote(&format!("{base}/api/agents/installer?os="));
    let url_arch = sh_quote("&arch=");
    // The token rides a curl config heredoc (`-K -`), NOT a `-H` flag: a
    // process's argv is readable by every local user (/proc/<pid>/cmdline
    // on Linux, `ps` on macOS), so a header on the command line would
    // expose the session token to all of them. Escape the two bytes that
    // could break out of the double-quoted config value.
    let token_cfg = token.replace('\\', "\\\\").replace('"', "\\\"");
    let mut s = String::new();
    s.push_str("#!/bin/sh\n");
    s.push_str("# kanade-agent one-liner installer (generated by kanade-backend — do not edit)\n");
    s.push_str("# Meant to be run via the one-liner on the Agent Install page\n");
    s.push_str(&format!(
        "#   ({base}/agent-install — piped through `sudo bash`).\n"
    ));
    s.push_str("# Linux (systemd) and macOS (launchd) alike.\n");
    s.push_str("# install.sh needs root; without the sudo pipe it fails there by design.\n");
    s.push_str("# The embedded token expires with the issuer's session.\n");
    s.push_str("set -eu\n");
    s.push_str("case \"$(uname -s)\" in\n");
    s.push_str("    Linux)\n");
    s.push_str("        OS=linux\n");
    s.push_str("        case \"$(uname -m)\" in\n");
    s.push_str("            x86_64) ARCH=x86_64 ;;\n");
    s.push_str("            aarch64|arm64) ARCH=aarch64 ;;\n");
    s.push_str("            *) echo \"unsupported architecture: $(uname -m)\" >&2; exit 1 ;;\n");
    s.push_str("        esac\n");
    s.push_str("        ;;\n");
    s.push_str("    Darwin)\n");
    s.push_str("        OS=macos\n");
    // `uname -m` lies under Rosetta (x86_64 on Apple Silicon); the sysctl
    // reports the hardware.
    s.push_str(
        "        if [ \"$(sysctl -n hw.optional.arm64 2>/dev/null || true)\" = \"1\" ]; then\n",
    );
    s.push_str("            ARCH=aarch64\n");
    s.push_str("        else\n");
    s.push_str("            echo \"Intel Macs are not supported — kanade supports Apple Silicon Macs only\" >&2\n");
    s.push_str("            exit 1\n");
    s.push_str("        fi\n");
    s.push_str("        ;;\n");
    s.push_str("    *) echo \"unsupported OS: $(uname -s)\" >&2; exit 1 ;;\n");
    s.push_str("esac\n");
    s.push_str("TMP=\"$(mktemp -d)\"\n");
    s.push_str("trap 'rm -rf \"$TMP\"' EXIT\n");
    // The os/arch vars sit OUTSIDE the single-quoted URL pieces so the
    // shell expands them; the base half stays literal-safe.
    s.push_str(&format!(
        "curl -fsSL -K - -o \"$TMP/installer.tar.gz\" {url_os}\"$OS\"{url_arch}\"$ARCH\" <<'KANADE_CURL_CONFIG'\n"
    ));
    s.push_str(&format!("header = \"Authorization: Bearer {token_cfg}\"\n"));
    s.push_str("KANADE_CURL_CONFIG\n");
    s.push_str("tar xzf \"$TMP/installer.tar.gz\" -C \"$TMP\"\n");
    s.push_str("sh \"$TMP/install.sh\"\n");
    s.push_str("echo \"kanade-agent installed.\"\n");
    // Keep this last, and in sync with the pre-sudo check in AgentInstall.tsx.
    s.push_str("# kanade-installer-complete\n");
    s
}

fn track_installer_sh(base: &str, id: &str, key: &str, script: String) -> String {
    let prelude = include_str!("../../assets/install-report.sh")
        .replace(
            "@@URL@@",
            &sh_quote(&format!("{base}/api/install-reports/{id}")),
        )
        .replace("@@KEY@@", key)
        .replace("@@ID@@", id);
    script.replace("set -eu\n", &format!("set -eu\n{prelude}\n"))
        .replace("TMP=\"$(mktemp -d)\"", "stage=temporary_directory\nTMP=\"$(mktemp -d)\"\nlocal_log=\"$TMP/progress.jsonl\"\nreport progress 0\n")
        .replace("trap 'rm -rf \"$TMP\"' EXIT", "stage=download\nreport progress 0")
        .replace("'&arch='\"$ARCH\"", &format!("'&arch='\"$ARCH\"'&attempt={id}'"))
        .replace("tar xzf", "stage=extract\nreport progress 0\ntar xzf")
        .replace("sh \"$TMP/install.sh\"", "stage=install\nreport progress 0\nbash \"$TMP/install.sh\" &\nchild=$!\nwhile kill -0 \"$child\" 2>/dev/null; do collect_stage; sleep 1; done\nrc=0\nwait \"$child\" || rc=$?\ncollect_stage\n[ \"$rc\" -eq 0 ] || exit \"$rc\"")
        .replace("echo \"kanade-agent installed.\"", "stage=complete\nreport succeeded 0\ntrap - EXIT\nif [ \"$upload_failed\" -eq 0 ]; then\n    rm -rf \"$TMP\"\nelif [ \"$local_logged\" -eq 1 ]; then\n    echo \"Safe local events: $local_log\"\nelse\n    printf 'Safe final event:\\n%s\\nInstaller files kept at %s.\\n' \"$body\" \"$TMP\"\nfi\necho 'SUCCESS: Kanade agent installed and the NATS connection check passed. Confirm this host appears in Inventory.'")
}

fn track_installer_ps1(base: &str, id: &str, key: &str, script: String) -> String {
    let prelude = format!(
        "{}\n{}",
        include_str!("../../assets/install-diagnostics.ps1"),
        include_str!("../../assets/install-report.ps1")
    )
    .replace(
        "@@URL@@",
        &ps_quote(&format!("{base}/api/install-reports/{id}")),
    )
    .replace("@@KEY@@", key)
    .replace("@@ID@@", id)
    .replace("\n", "\r\n");
    script.replace("$tmp = Join-Path", &format!("{prelude}\r\ntry {{\r\n$installReport.stage = 'temporary_directory'\r\n$tmp = Join-Path"))
        .replace("try {\r\n    Invoke-WebRequest", "$installReport.stage = 'download'\r\nReport-Install progress 0\r\n    Invoke-WebRequest")
        .replace("/api/agents/installer'", &format!("/api/agents/installer?attempt={id}'"))
        .replace("    Expand-Archive", "    $installReport.stage = 'extract'\r\n    Report-Install progress 0\r\n    Expand-Archive")
        .replace("    $isAdmin =", "    $installReport.stage = 'elevate'\r\n    Report-Install progress 0\r\n    $isAdmin =")
        .replace("        & $installScript", "        $installReport.stage = 'install'\r\n        Report-Install progress 0\r\n        & $installScript")
        .replace("    Write-Host \"kanade-agent installed.\"", "    $installReport.stage = 'complete'\r\n    Report-Install succeeded 0\r\n    Write-Host 'SUCCESS: Kanade agent installed and the NATS connection check passed. Confirm this PC appears in Inventory.' -ForegroundColor Green")
        .replace("} catch {\r\n    # Covers", "} catch {\r\n    $installReport.errorKind = Get-InstallErrorKind $_ $installReport.stage\r\n    Read-InstallErrorKind\r\n    if (!$code -or $code -eq 0) { $code = 1 }\r\n    Report-Install failed $code\r\n    Write-Host \"FAILED: Kanade agent installation failed at $($installReport.stage) ($($installReport.errorKind); exit code $code).\" -ForegroundColor Red\r\n    Write-Host \"Installation attempt @@ID@@\"\r\n    # Covers".replace("@@ID@@", id).as_str())
        .replace("    throw \"$($_.Exception.Message)$hint\"", "    Write-Host $hint\r\n    if ($KanadeResult) { $KanadeResult.ExitCode = $code; return }\r\n    exit $code")
        .replace("        & $installScript\r\n        $code = $LASTEXITCODE", "        $proc = Start-Process powershell -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',\"`\"$installScript`\"\" -PassThru\r\n        Wait-Install $proc\r\n        $code = $proc.ExitCode")
        .replace(" -Wait -PassThru\r\n        $code = $proc.ExitCode", " -PassThru\r\n        $installReport.stage = 'install'\r\n        Report-Install progress 0\r\n        Wait-Install $proc\r\n        $code = $proc.ExitCode")
        .replace("    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue", "    if (!$installReport.uploadFailed) { Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue } else {\r\n        if ($installReport.localLogged) { Write-Host \"Safe local events: $(Join-Path $tmp 'progress.jsonl')\" } else { Write-Host \"Installer files kept at $tmp.\" }\r\n    }\r\n    if ($KanadeResult) { $KanadeResult.ExitCode = 0 }")
        .replace("$log = Join-Path $tmp 'install.log'", "$log = if ($installReport.localLogged) { Join-Path $tmp 'progress.jsonl' } else { $null }")
}

/// The latest key (by `modified`, desc) belonging to the requested
/// platform. `rows` are `(key, modified)` pairs from the object_meta
/// index. Pure so the per-platform filtering is testable without a DB.
fn latest_key_for_platform(
    rows: &[(String, Option<String>)],
    os: InstallerOs,
    arch: InstallerArch,
) -> Option<String> {
    let mut matches: Vec<&(String, Option<String>)> = rows
        .iter()
        .filter(|(key, _)| key_matches_platform(key, os, arch))
        .collect();
    matches.sort_by(|a, b| b.1.cmp(&a.1));
    matches.first().map(|(k, _)| k.clone())
}

/// Whether a store key belongs to the requested platform, by SUFFIX only
/// (semver prerelease dashes mid-version are never parsed — see
/// kanade_shared::bin_platform). macOS keys exist for aarch64 only, so
/// macOS + x86_64 matches nothing (the handler rejects it earlier anyway).
fn key_matches_platform(key: &str, os: InstallerOs, arch: InstallerArch) -> bool {
    match os {
        InstallerOs::Windows => platform_of_key(key) == "windows",
        InstallerOs::Linux => key.ends_with(arch.linux_suffix()),
        InstallerOs::Macos => arch == InstallerArch::Aarch64 && key.ends_with(MACOS_SUFFIX_AARCH64),
    }
}

/// What the ZIP bakes in for NATS: the `agent_install` section of the
/// server-settings document where set, else this backend's own `[nats] url`
/// and no token. Split out pure so the fallback/validation rules are
/// testable without a broker.
///
/// A stored `nats_url` that fails the TOML literal-string rules (validated
/// at PUT, but a hand-written KV value can bypass that) is a 500 naming the
/// Settings page — NOT a silent fallback, which would ship installers that
/// dial a different broker than the operator configured.
/// The URL, token and (complete) user pair an installer embeds.
type ResolvedNats = (String, Option<String>, Option<NatsUserPair>);

fn resolve_nats(
    settings: &ServerSettings,
    backend_url: &str,
) -> Result<ResolvedNats, (StatusCode, String)> {
    let Some(ai) = settings.agent_install.as_ref() else {
        return Ok((backend_url.to_string(), None, None));
    };
    let url = match ai.nats_url.as_deref() {
        Some(u) if u.is_empty() || u.contains('\'') || u.contains('\n') || u.contains('\r') => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_settings agent_install.nats_url is invalid (must be non-empty, with no \
                 single quote or newline) — fix it on the Settings page"
                    .into(),
            ));
        }
        Some(u) => u.to_string(),
        None => backend_url.to_string(),
    };
    // An empty stored token (a hand-written KV value bypassing PUT
    // validation) is no token: embedding `-NatsToken ''` would hand
    // deploy-agent.ps1 an empty-string argument, and the audit record
    // would claim a token was embedded when none was.
    let token = ai.nats_token.clone().filter(|t| !t.is_empty());
    // The user pair is embedded only when BOTH halves are usable. PUT
    // refuses a half pair, but a hand-written KV value can hold one; handing
    // the client a lone `-NatsUser` would be a configuration error on the
    // installed host, so it is dropped here (loudly, without the values).
    let pair = match (
        ai.nats_user.as_deref().filter(|v| !v.is_empty()),
        ai.nats_password.as_deref().filter(|v| !v.is_empty()),
    ) {
        (Some(user), Some(password)) => Some(NatsUserPair {
            user: user.to_string(),
            password: password.to_string(),
        }),
        (None, None) => None,
        _ => {
            warn!(
                "installer: server_settings agent_install holds only one of nats_user / \
                 nats_password — the user pair is NOT embedded; set both on the Settings page"
            );
            None
        }
    };
    Ok((url, token, pair))
}

/// The agent role's NATS user and password, embedded together or not at all.
/// `Debug` hides the password (and the user) so a stray `{:?}` cannot log it.
#[derive(Clone, PartialEq, Eq)]
struct NatsUserPair {
    user: String,
    password: String,
}

impl std::fmt::Debug for NatsUserPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NatsUserPair(<redacted>)")
    }
}

/// README paragraph telling the operator the archive carries a user pair,
/// without revealing it. Appended only when a pair is embedded, so an
/// archive without one keeps exactly the README it always had.
fn user_pair_note(nl: &str) -> String {
    [
        "",
        "This installer also embeds the agent role's NATS user and password (shared by",
        "every agent by design) next to the token, so this host holds the credential",
        "the broker may later require. Treat this archive as a secret.",
        "",
    ]
    .join(nl)
}

/// The store key reaches several sinks that tolerate no hostile bytes: a
/// quoted `Content-Disposition` filename, a PowerShell `#` comment, batch
/// `REM`/`echo` lines, and shell scripts. Keys can also be written
/// directly over NATS, while the PE VERSIONINFO extraction only trims
/// whitespace — so the charset is restricted (semver-ish) rather than
/// escaping four different formats. The rule itself lives in
/// kanade_shared::bin_platform, shared with the publish endpoints.
fn check_version(version: &str) -> Result<(), (StatusCode, String)> {
    kanade_shared::bin_platform::check_release_key(version)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}

fn has_broker_editor(exe: &[u8]) -> bool {
    let flag = kanade_shared::agent_metadata::INSTALL_BROKER_FROM_FLAG.as_bytes();
    exe.windows(flag.len()).any(|window| window == flag)
}

/// `agent.toml` with the loopback `nats_url` line rewritten to `nats_url`.
///
/// The value goes into a TOML literal string (single quotes, no escape
/// sequences), so a `'` or newline in the URL would either corrupt the
/// document or inject extra config lines — reject both (400) rather than
/// trying to escape a format that has no escapes.
fn render_agent_toml(nats_url: &str) -> Result<String, (StatusCode, String)> {
    if nats_url.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "nats_url must not be empty".into()));
    }
    if nats_url.contains('\'') || nats_url.contains('\n') || nats_url.contains('\r') {
        return Err((
            StatusCode::BAD_REQUEST,
            "nats_url must not contain a single quote or newline (TOML literal-string safety)"
                .into(),
        ));
    }
    if !AGENT_TOML_TEMPLATE.contains(NATS_URL_LINE) {
        warn!("configs/agent.toml no longer contains the expected nats_url line");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "configs/agent.toml template changed — expected line `{NATS_URL_LINE}` not found; \
                 update the installer rewrite to match"
            ),
        ));
    }
    Ok(AGENT_TOML_TEMPLATE.replacen(NATS_URL_LINE, &format!("nats_url = '{nats_url}'"), 1))
}

/// A PowerShell single-quoted literal: escape `'` by doubling it.
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// What the installer should do about `-RequireSignedCommands`, decided
/// from the two inputs that matter and nothing else — kept pure and
/// separate from the request handler for the same reason `resolve_kid` in
/// `kanade-backend`'s `main.rs` is: a decision worth getting right deserves
/// a test that doesn't need a running server.
///
/// `RequestedButNoKey` is its own outcome, not folded into `Off`, because
/// those two cases must be told apart downstream. Settings asking for
/// enforcement while this backend has no signing key configured is a
/// misconfiguration, not a "nothing to do" — silently generating an
/// installer that behaves like `Off` would let an operator believe a fresh
/// fleet is protected when not one machine actually is. The empty-keyring
/// handling in `command_verify.rs` (an enforcing agent with no keys
/// refuses every command) is the fail-closed backstop for hosts that
/// already got such an installer; it is not a reason to keep handing
/// out more of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnforcementPlan {
    /// Not requested — `-RequireSignedCommands` is omitted, same as today.
    Off,
    /// Requested, and this backend has a signing key to back it: embed
    /// `-RequireSignedCommands` alongside the `-CommandKeys` ring.
    Embedded,
    /// Requested, but this backend has no signing key — embedding the
    /// switch here would ask a fresh agent to enforce against an empty
    /// ring, which the agent declines to do (see `command_verify.rs`), so
    /// the request would be silently inert. Surfaced in README.txt instead
    /// of being dropped without a trace.
    RequestedButNoKey,
}

fn resolve_enforcement(requested: bool, key_present: bool) -> EnforcementPlan {
    match (requested, key_present) {
        (false, _) => EnforcementPlan::Off,
        (true, true) => EnforcementPlan::Embedded,
        (true, false) => EnforcementPlan::RequestedButNoKey,
    }
}

/// The generated `install-agent.ps1` wrapper. All real work stays in
/// `deploy-agent.ps1`; this only pins the version banner, the provisioned
/// knobs (`-NatsToken`, `-CommandKeys`, `-RequireSignedCommands`, each
/// omitted from the invocation entirely when not provided/requested), and a
/// safe outcome labels in `install.log` next to the script. Raw transcripts
/// can include credential-bearing source lines and are deliberately disabled.
/// CRLF line endings like every other Windows-facing file in the ZIP.
fn render_install_ps1(
    version: &str,
    nats_token: Option<&str>,
    user_pair: Option<&NatsUserPair>,
    command_keys: Option<&str>,
    require_signed_commands: bool,
    broker_editor_available: bool,
) -> String {
    let mut args = String::from(" -RepairBroker");
    if !broker_editor_available {
        args.push_str(" -BrokerEditorUnavailable");
    }
    if let Some(token) = nats_token {
        args.push_str(&format!(" -NatsToken {}", ps_quote(token)));
    }
    if let Some(pair) = user_pair {
        args.push_str(&format!(
            " -NatsUser {} -NatsPassword {}",
            ps_quote(&pair.user),
            ps_quote(&pair.password)
        ));
    }
    if let Some(keys) = command_keys {
        args.push_str(&format!(" -CommandKeys {}", ps_quote(keys)));
    }
    if require_signed_commands {
        args.push_str(" -RequireSignedCommands");
    }
    let diagnostics = include_str!("../../assets/install-diagnostics.ps1").replace('\n', "\r\n");
    format!(
        "# Generated by kanade-backend — do not edit.\r\n\
         # Installs kanade-agent {version} as a Windows service. Run as Administrator.\r\n\
         $ErrorActionPreference = 'Stop'\r\n\
         {diagnostics}\r\n\
         Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install.log') -Value 'install started'\r\n\
         try {{\r\n\
         \x20   & (Join-Path $PSScriptRoot 'deploy-agent.ps1'){args}\r\n\
         \x20   exit $LASTEXITCODE\r\n\
         }} catch {{\r\n\
         \x20   $failure = $_\r\n\
         \x20   $phase = 'install'\r\n\
         \x20   try {{ $lastPhase = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Tail 1 -ErrorAction Stop; if ($lastPhase -in @('placement','service_start','connection_check')) {{ $phase = $lastPhase }} }} catch {{ }}\r\n\
         \x20   $kind = Get-InstallErrorKind $failure $phase\r\n\
         \x20   try {{ Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install-error-kind') -Value $kind; Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install.log') -Value (\"install failed: \" + $kind) }} catch {{ }}\r\n\
         \x20   Write-Host (\"Installation failed: \" + $kind)\r\n\
         \x20   exit 1\r\n\
         }}\r\n"
    )
}

/// The generated `install.cmd` double-click bootstrap. MUST be CRLF
/// throughout — cmd.exe's parser misparses LF-only batch files inside
/// parenthesized blocks. Echo lines deliberately avoid `&` (a command
/// separator even inside most quoting) and parentheses outside the
/// `if errorlevel` block.
fn render_install_cmd(version: &str) -> String {
    let mut s = String::new();
    s.push_str("@echo off\r\n");
    s.push_str(&format!(
        "REM kanade-agent installer (generated by kanade-backend). Installs kanade-agent {version}.\r\n"
    ));
    s.push_str(
        "powershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0install-agent.ps1\"\r\n",
    );
    s.push_str("if errorlevel 1 (\r\n");
    s.push_str("  echo.\r\n");
    s.push_str("  echo INSTALL FAILED - see the output above.\r\n");
    s.push_str("  pause\r\n");
    s.push_str("  exit /b 1\r\n");
    s.push_str(")\r\n");
    s.push_str("echo.\r\n");
    s.push_str(&format!("echo kanade-agent {version} installed.\r\n"));
    s.push_str("pause\r\n");
    s
}

/// `README.txt` — the contents list plus the two-step install. Mentions
/// the embedded command-signing PUBLIC key when the backend signs, so the
/// operator knows what the ZIP carries (and what it deliberately does
/// not: break-glass keys). `enforcement` additionally calls out
/// `-RequireSignedCommands` when embedded, and — when settings asked for it
/// but no signing key exists — surfaces that loudly rather than shipping an
/// installer that silently omits the protection the operator thinks they
/// turned on.
fn render_readme(version: &str, signing: bool, enforcement: EnforcementPlan) -> String {
    let signing_note = if signing {
        "This ZIP embeds the backend's command-signing PUBLIC key (provisioned\r\n\
         into the agent's keyring by the installer, so signed commands verify\r\n\
         from first boot). Public keys are not secrets. Break-glass keys are\r\n\
         NEVER included in this ZIP — distribute those separately.\r\n"
    } else {
        "The backend that generated this ZIP is not signing commands, so no\r\n\
         command-signing keyring is provisioned by the installer.\r\n"
    };
    let enforcement_note = match enforcement {
        EnforcementPlan::Off => "",
        EnforcementPlan::Embedded => {
            "\r\nThis installer passes -RequireSignedCommands: the agent will REFUSE any\r\n\
             command it cannot verify against the embedded keyring, starting from\r\n\
             first boot.\r\n"
        }
        EnforcementPlan::RequestedButNoKey => {
            "\r\n*** WARNING: RequireSignedCommands was requested in server settings, but\r\n\
             *** this backend has no command-signing key configured, so this installer\r\n\
             *** does NOT enable enforcement — an agent enforcing against an empty\r\n\
             *** keyring would refuse every command, which is not what was asked for.\r\n\
             *** Run `kanade-backend command-key-generate` on the backend host, then\r\n\
             *** re-download this installer.\r\n"
        }
    };
    let mut s = String::new();
    s.push_str(&format!("kanade-agent installer (version {version})\r\n"));
    s.push_str("==========================================\r\n");
    s.push_str("\r\n");
    s.push_str("Contents:\r\n");
    s.push_str("\r\n");
    s.push_str(&format!(
        "  kanade-agent.exe   the agent binary (release {version})\r\n"
    ));
    s.push_str("  agent.toml         agent configuration (NATS URL baked in)\r\n");
    s.push_str("  deploy-agent.ps1   the canonical install/update script\r\n");
    s.push_str("  install-agent.ps1  generated wrapper (tokens and keys baked in)\r\n");
    s.push_str("  install.cmd        double-click bootstrap\r\n");
    s.push_str("  README.txt         this file\r\n");
    s.push_str("\r\n");
    s.push_str("Install:\r\n");
    s.push_str("\r\n");
    s.push_str("  1. Extract this ZIP to a folder on the target PC.\r\n");
    s.push_str("  2. Right-click install.cmd and choose \"Run as administrator\".\r\n");
    s.push_str("\r\n");
    s.push_str("Re-running the installer upgrades the agent in place.\r\n");
    s.push_str("\r\n");
    s.push_str(signing_note);
    s.push_str(enforcement_note);
    s
}

/// Assemble the installer ZIP in memory. Pure/blocking — the handler runs
/// it under `spawn_blocking` (deflate over ~20 MB of exe is CPU-bound).
fn build_zip(entries: Vec<(&str, Vec<u8>)>) -> Result<Vec<u8>, zip::result::ZipError> {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::<u8>::new()));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        zw.start_file(name, opts)?;
        zw.write_all(&data)?;
    }
    Ok(zw.finish()?.into_inner())
}

/// One entry of a Linux/macOS installer tarball: path (relative to the
/// extraction root, matching the layout the setup script expects around
/// itself), permission bits, and bytes.
struct TarEntry {
    name: &'static str,
    mode: u32,
    data: Vec<u8>,
}

impl TarEntry {
    fn new(name: &'static str, mode: u32, data: Vec<u8>) -> Self {
        Self { name, mode, data }
    }
}

/// The Linux/macOS tarball's entries. Same shape on both — the binary +
/// config, the OS's service definition, its canonical setup script, and
/// the generated `install.sh` that hands over to it — only the service
/// definition, the setup script's name, and the README differ. `os` is
/// Linux or macOS; the handler never calls this for Windows (and a
/// Windows value falls through to the Linux shape).
#[allow(clippy::too_many_arguments)]
fn unix_tar_entries(
    os: InstallerOs,
    key: &str,
    exe: Vec<u8>,
    agent_toml: String,
    nats_token: Option<&str>,
    user_pair: Option<&NatsUserPair>,
    command_keys: Option<&str>,
    enforcement: EnforcementPlan,
) -> Vec<TarEntry> {
    let (service_entry, setup_name, setup_script, service_kind, mut readme) =
        if os == InstallerOs::Macos {
            (
                TarEntry::new(
                    "launchd/com.kanade.agent.plist",
                    0o644,
                    AGENT_PLIST.as_bytes().to_vec(),
                ),
                "setup-agent-macos.sh",
                SETUP_AGENT_MACOS_SH,
                "a launchd daemon",
                render_readme_macos(key, command_keys.is_some(), enforcement),
            )
        } else {
            (
                TarEntry::new(
                    "systemd/kanade-agent.service",
                    0o644,
                    AGENT_SERVICE.as_bytes().to_vec(),
                ),
                "setup-agent.sh",
                SETUP_AGENT_SH,
                "a systemd service",
                render_readme_linux(key, command_keys.is_some(), enforcement),
            )
        };
    if user_pair.is_some() {
        readme.push_str(&user_pair_note("\n"));
    }
    let install_sh = render_install_sh(
        nats_token,
        user_pair,
        command_keys,
        enforcement == EnforcementPlan::Embedded,
        setup_name,
        service_kind,
        has_broker_editor(&exe),
    );
    vec![
        TarEntry::new("bin/kanade-agent", 0o755, exe),
        TarEntry::new("etc/agent.toml", 0o644, agent_toml.into_bytes()),
        service_entry,
        TarEntry::new(setup_name, 0o755, setup_script.as_bytes().to_vec()),
        TarEntry::new("install.sh", 0o755, install_sh.into_bytes()),
        TarEntry::new("README.txt", 0o644, readme.into_bytes()),
    ]
}

/// Assemble a Linux/macOS installer tar.gz in memory. Pure/blocking — the
/// handler runs it under `spawn_blocking` (gzip over ~20 MB of binary is
/// CPU-bound). Modes are set explicitly per entry: the exec bit on
/// `bin/kanade-agent`, `setup-agent.sh` and `install.sh` is what lets the
/// README say `sudo ./install.sh` instead of `sudo bash install.sh` (a
/// Windows-built tar without it is exactly why setup-agent.sh documents
/// `bash ./setup-agent.sh`).
fn build_tar_gz(entries: Vec<TarEntry>) -> std::io::Result<Vec<u8>> {
    let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(enc);
    for entry in &entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(entry.data.len() as u64);
        header.set_mode(entry.mode);
        // Reproducible output: no build-machine mtime baked in.
        header.set_mtime(0);
        header.set_cksum();
        builder.append_data(&mut header, entry.name, entry.data.as_slice())?;
    }
    let enc = builder.into_inner()?;
    enc.finish()
}

/// A POSIX shell single-quoted literal: `'` → `'\''` (close, escaped
/// quote, reopen). Newlines never reach here — the settings PUT rejects
/// them in `nats_token`.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The generated `install.sh` wrapper (LF endings, 0755). All real work
/// stays in the canonical setup script (`setup_script`: `setup-agent.sh`
/// on Linux, `setup-agent-macos.sh` on macOS; `service` names what it
/// installs, for the header comment); this only provisions the token from
/// the backend's settings — plus, when this backend signs commands, its
/// command-signing public key as `KANADE_COMMAND_KEYS` and (when the
/// require-signed-commands setting is on) `KANADE_REQUIRE_SIGNED_COMMANDS=1` —
/// and hands over. Caller credentials and signing settings are fallbacks
/// only for fresh installs and only when not provisioned by the wrapper.
/// An explicit caller broker URL may override the baked config on a fresh
/// install; managed repair always uses the baked URL.
fn render_install_sh(
    nats_token: Option<&str>,
    user_pair: Option<&NatsUserPair>,
    command_keys: Option<&str>,
    require_signed_commands: bool,
    setup_script: &str,
    service: &str,
    broker_editor_available: bool,
) -> String {
    let mut s = String::new();
    s.push_str("#!/bin/sh\n");
    s.push_str("# Generated by kanade-backend — do not edit.\n");
    s.push_str(&format!(
        "# Installs kanade-agent as {service}. Run as root (sudo).\n"
    ));
    s.push_str("set -eu\n");
    s.push_str("cd \"$(dirname \"$0\")\"\n");
    if nats_token.is_none() {
        s.push_str("export KANADE_INSTALL_FRESH_TOKEN=\"${KANADE_NATS_TOKEN:-}\"\n");
    } else {
        s.push_str("unset KANADE_INSTALL_FRESH_TOKEN\n");
    }
    if user_pair.is_none() {
        s.push_str("export KANADE_INSTALL_FRESH_USER=\"${KANADE_NATS_USER:-}\"\n");
        s.push_str("export KANADE_INSTALL_FRESH_PASSWORD=\"${KANADE_NATS_PASSWORD:-}\"\n");
    } else {
        s.push_str("unset KANADE_INSTALL_FRESH_USER KANADE_INSTALL_FRESH_PASSWORD\n");
    }
    s.push_str("export KANADE_INSTALL_FRESH_URL=\"${KANADE_NATS_URL:-}\"\n");
    if command_keys.is_none() {
        s.push_str("export KANADE_INSTALL_FRESH_COMMAND_KEYS=\"${KANADE_COMMAND_KEYS:-}\"\n");
    } else {
        s.push_str("unset KANADE_INSTALL_FRESH_COMMAND_KEYS\n");
    }
    if !require_signed_commands {
        s.push_str(
            "export KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=\"${KANADE_REQUIRE_SIGNED_COMMANDS:-}\"\n",
        );
    } else {
        s.push_str("unset KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS\n");
    }
    s.push_str("unset KANADE_NATS_TOKEN KANADE_NATS_USER KANADE_NATS_PASSWORD\n");
    s.push_str("unset KANADE_NATS_URL KANADE_COMMAND_KEYS KANADE_REQUIRE_SIGNED_COMMANDS\n");
    if let Some(token) = nats_token {
        s.push_str(&format!("export KANADE_NATS_TOKEN={}\n", sh_quote(token)));
    }
    if let Some(pair) = user_pair {
        s.push_str(&format!(
            "export KANADE_NATS_USER={}\n",
            sh_quote(&pair.user)
        ));
        s.push_str(&format!(
            "export KANADE_NATS_PASSWORD={}\n",
            sh_quote(&pair.password)
        ));
    }
    if let Some(keys) = command_keys {
        s.push_str(&format!("export KANADE_COMMAND_KEYS={}\n", sh_quote(keys)));
    }
    if require_signed_commands {
        s.push_str("export KANADE_REQUIRE_SIGNED_COMMANDS=1\n");
    }
    let mode = if broker_editor_available {
        "--repair-broker"
    } else {
        "--repair-broker-unavailable"
    };
    s.push_str(&format!("exec ./{setup_script} {mode}\n"));
    s
}

/// The command-signing / enforcement paragraph of the Linux and macOS
/// READMEs, the LF counterpart of the notes in [`render_readme`]. `keyring` is
fn unix_signing_note(signing: bool, enforcement: EnforcementPlan) -> String {
    let mut s = String::new();
    if signing {
        s.push_str(
            "This tarball embeds the backend's command-signing PUBLIC key (provisioned\n\
             into the agent's keyring by the installer, so signed commands verify\n\
             from first boot). Public keys are not secrets. Break-glass keys are\n\
             NEVER included in this tarball — distribute those separately.\n",
        );
    } else {
        s.push_str(
            "The backend that generated this tarball is not signing commands, so no\n\
             command-signing keyring is provisioned by the installer.\n",
        );
    }
    match enforcement {
        EnforcementPlan::Off => {}
        EnforcementPlan::Embedded => s.push_str(
            "\nThis installer sets KANADE_REQUIRE_SIGNED_COMMANDS=1: the agent will REFUSE\n\
             any command it cannot verify against the embedded keyring, starting from\n\
             first boot.\n",
        ),
        EnforcementPlan::RequestedButNoKey => s.push_str(
            "\n*** WARNING: RequireSignedCommands was requested in server settings, but\n\
             *** this backend has no command-signing key configured, so this installer\n\
             *** does NOT enable enforcement — an agent enforcing against an empty\n\
             *** keyring would refuse every command, which is not what was asked for.\n\
             *** Run `kanade-backend command-key-generate` on the backend host, then\n\
             *** re-download this installer.\n",
        ),
    }
    s
}

/// Linux `README.txt` — the contents list plus extract/install steps and the
/// command-signing state (see [`unix_signing_note`]).
fn render_readme_linux(key: &str, signing: bool, enforcement: EnforcementPlan) -> String {
    let mut s = String::new();
    s.push_str(&format!("kanade-agent installer (release {key})\n"));
    s.push_str("=================================================\n");
    s.push('\n');
    s.push_str("Contents:\n");
    s.push('\n');
    s.push_str("  bin/kanade-agent              the agent binary\n");
    s.push_str("  etc/agent.toml                agent configuration (NATS URL baked in)\n");
    s.push_str("  systemd/kanade-agent.service  the systemd unit\n");
    s.push_str("  setup-agent.sh                the canonical install/update script\n");
    s.push_str("  install.sh                    generated wrapper (token baked in, if any)\n");
    s.push_str("  README.txt                    this file\n");
    s.push('\n');
    s.push_str("Install:\n");
    s.push('\n');
    s.push_str("  1. Extract this tarball on the target machine and enter the\n");
    s.push_str("     directory, e.g.:\n");
    s.push_str("       mkdir kanade-agent-installer && cd kanade-agent-installer\n");
    s.push_str(&format!(
        "       tar xzf ../kanade-agent-installer-{key}.tar.gz\n"
    ));
    s.push_str("  2. Run the installer as root:\n");
    s.push_str("       sudo ./install.sh\n");
    s.push('\n');
    s.push_str("Re-running the installer upgrades the agent in place (an existing\n");
    s.push_str("/etc/kanade/agent.env token and broker URL are preserved).\n");
    s.push('\n');
    s.push_str(&unix_signing_note(signing, enforcement));
    s
}

/// macOS `README.txt` — the Linux README's shape, plus the Gatekeeper /
/// code-signing facts an operator hits on a Mac.
fn render_readme_macos(key: &str, signing: bool, enforcement: EnforcementPlan) -> String {
    let mut s = String::new();
    s.push_str(&format!("kanade-agent installer (release {key})\n"));
    s.push_str("=================================================\n");
    s.push('\n');
    s.push_str("Contents:\n");
    s.push('\n');
    s.push_str("  bin/kanade-agent                the agent binary\n");
    s.push_str("  etc/agent.toml                  agent configuration (NATS URL baked in)\n");
    s.push_str("  launchd/com.kanade.agent.plist  the LaunchDaemon definition\n");
    s.push_str("  setup-agent-macos.sh            the canonical install/update script\n");
    s.push_str("  install.sh                      generated wrapper (token baked in, if any)\n");
    s.push_str("  README.txt                      this file\n");
    s.push('\n');
    s.push_str("Install:\n");
    s.push('\n');
    s.push_str("  1. Extract this tarball on the target Mac and enter the directory,\n");
    s.push_str("     e.g. in Terminal:\n");
    s.push_str("       mkdir kanade-agent-installer && cd kanade-agent-installer\n");
    s.push_str(&format!(
        "       tar xzf ../kanade-agent-installer-{key}.tar.gz\n"
    ));
    s.push_str("  2. Run the installer as root:\n");
    s.push_str("       sudo ./install.sh\n");
    s.push('\n');
    s.push_str("The agent runs as the LaunchDaemon com.kanade.agent\n");
    s.push_str("(/Library/LaunchDaemons/com.kanade.agent.plist), binary at\n");
    s.push_str("/usr/local/bin/kanade-agent, config + token under /etc/kanade, logs\n");
    s.push_str("under /var/log/kanade. Check it with:\n");
    s.push_str("       sudo launchctl print system/com.kanade.agent\n");
    s.push('\n');
    s.push_str("Re-running the installer upgrades the agent in place (an existing\n");
    s.push_str("/etc/kanade/agent.env token and broker URL are preserved).\n");
    s.push('\n');
    s.push_str("Gatekeeper: the agent binary is not notarized. A tarball downloaded\n");
    s.push_str("with a browser carries the com.apple.quarantine attribute; the\n");
    s.push_str("installer clears it from the installed binary, and launchd runs the\n");
    s.push_str("unsigned command-line binary without a Gatekeeper prompt. Apple\n");
    s.push_str("Silicon still requires at least an ad-hoc code signature, which the\n");
    s.push_str("Rust toolchain's linker applies; a binary modified after the build\n");
    s.push_str("must be re-signed (codesign --force --sign - <binary>).\n");
    s.push('\n');
    s.push_str(&unix_signing_note(signing, enforcement));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_report_assets_match_originals() {
        assert_eq!(
            include_str!("../../assets/install-diagnostics.ps1"),
            include_str!("../../../../scripts/install/install-diagnostics.ps1")
        );
        assert_eq!(
            include_str!("../../assets/install-report.sh"),
            include_str!("../../../../scripts/install/install-report.sh")
        );
        assert_eq!(
            include_str!("../../assets/install-report.ps1"),
            include_str!("../../../../scripts/install/install-report.ps1")
        );
    }

    #[test]
    #[cfg(unix)]
    fn tracked_unix_install_reports_success_and_failures_without_secrets() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        for (download, extract, install, upload, expected, stage) in [
            (0, 0, 0, 0, 0, "complete"),
            (0, 0, 0, 7, 0, "complete"),
            (0, 0, 98, 7, 0, "complete"),
            (22, 0, 0, 0, 22, "download"),
            (0, 2, 0, 0, 2, "extract"),
            (0, 0, 5, 0, 5, "connection_check"),
            (0, 0, 6, 0, 5, "connection_check"),
            (0, 0, 37, 0, 37, "install"),
            (0, 0, 37, 7, 37, "install"),
            (0, 0, 38, 7, 38, "install"),
            (22, 0, 0, 7, 22, "download"),
            (99, 0, 0, 7, 1, "platform"),
            (98, 0, 0, 7, 31, "temporary_directory"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            fs::create_dir(&bin).unwrap();
            let tmp = dir.path().join("work");
            fs::create_dir(&tmp).unwrap();
            let reports = dir.path().join("reports");
            for (name, body) in [
                (
                    "uname",
                    "#!/bin/sh\ncase \"$1\" in -s) if [ \"$DOWNLOAD_RC\" -eq 99 ]; then echo Unsupported; else echo Linux; fi;; -m) echo x86_64;; esac\n",
                ),
                (
                    "mktemp",
                    "#!/bin/sh\n[ \"$DOWNLOAD_RC\" -ne 98 ] || exit 31\necho \"$TEST_TMP\"\n",
                ),
                (
                    "curl",
                    "#!/bin/sh\ncase \" $* \" in *' -o '*) cat >/dev/null; exit \"$DOWNLOAD_RC\";; *) cat >>\"$REPORTS\"; exit \"$UPLOAD_RC\";; esac\n",
                ),
                (
                    "tar",
                    "#!/bin/sh\n[ \"$EXTRACT_RC\" -eq 0 ] || exit \"$EXTRACT_RC\"\ncode=$INSTALL_RC\ncase \"$code\" in\n  5|6) printf 'connection_check\\n' > \"$TEST_TMP/install-stage\"\n       if [ \"$code\" -eq 5 ]; then printf 'broker_timeout\\n'; else printf 'do-not-upload-secret\\n'; fi > \"$TEST_TMP/install-diagnostic\"\n       code=5 ;;\nesac\nif [ \"$code\" -eq 38 ] || [ \"$code\" -eq 98 ]; then\n  mv \"$TEST_TMP/progress.jsonl\" \"$TEST_TMP/earlier.jsonl\"\n  mkdir \"$TEST_TMP/progress.jsonl\"\n  [ \"$code\" -ne 98 ] || code=0\nfi\nprintf 'exit %s\\n' \"$code\" > \"$TEST_TMP/install.sh\"\n",
                ),
            ] {
                let p = bin.join(name);
                fs::write(&p, body).unwrap();
                fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let script = track_installer_sh(
                "https://backend.invalid",
                "test-attempt",
                "report-secret",
                render_installer_sh("https://backend.invalid", "session-secret"),
            );
            let p = dir.path().join("script.sh");
            fs::write(&p, script).unwrap();
            let output = Command::new("bash")
                .arg(&p)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("TEST_TMP", &tmp)
                .env("REPORTS", &reports)
                .env("DOWNLOAD_RC", download.to_string())
                .env("EXTRACT_RC", extract.to_string())
                .env("INSTALL_RC", install.to_string())
                .env("UPLOAD_RC", upload.to_string())
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let sent = fs::read_to_string(reports).unwrap();
            assert!(
                sent.contains(&format!("\\\"stage\\\":\\\"{stage}\\\"")),
                "{sent}"
            );
            assert!(!sent.contains("session-secret"));
            assert!(!sent.contains("do-not-upload-secret"));
            for data in sent.lines().filter_map(|line| line.strip_prefix("data = ")) {
                let json: String = serde_json::from_str(data).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert!(parsed["stage"].is_string());
                assert_eq!(
                    parsed.as_object().unwrap().len(),
                    if parsed["outcome"] == "failed" {
                        if install == 5 {
                            assert_eq!(parsed["diagnostic"], "broker_timeout");
                            6
                        } else {
                            5
                        }
                    } else {
                        4
                    }
                );
            }

            if expected == 0 {
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    stdout.contains("SUCCESS: Kanade agent installed"),
                    "{stdout}"
                );
                assert!(
                    stdout.contains("Confirm this host appears in Inventory."),
                    "{stdout}"
                );
                if install == 98 {
                    let event = stdout
                        .lines()
                        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                        .expect("success without a durable final event falls back to stdout");
                    assert_eq!(event["outcome"], "succeeded");
                    assert_eq!(event["stage"], stage);
                    assert_eq!(event["exit_code"], 0);
                    assert!(!stdout.contains("Safe local events:"), "{stdout}");
                    assert!(
                        stdout.contains(&format!("Installer files kept at {}.", tmp.display())),
                        "{stdout}"
                    );
                }
            } else {
                let error = String::from_utf8_lossy(&output.stderr);
                assert!(
                    error.contains("Installation attempt test-attempt"),
                    "{error}"
                );
                assert!(
                    error.contains(&format!("Failure stage: {stage} (")),
                    "{error}"
                );
                assert!(error.contains(&format!("exit code {expected}.")), "{error}");
                assert!(!error.contains("secret"), "{error}");
                if matches!(stage, "platform" | "temporary_directory") || install == 38 {
                    let event = error
                        .lines()
                        .find_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                        .expect("failures without a durable final event fall back to stderr");
                    assert_eq!(event["stage"], stage);
                    assert_eq!(event["exit_code"], expected);
                    assert!(!error.contains("safe local events:"), "{error}");
                }
            }
            if stage != "platform"
                && stage != "temporary_directory"
                && !matches!(install, 38 | 98)
                && (expected != 0 || upload != 0)
            {
                let local = fs::read_to_string(tmp.join("progress.jsonl")).unwrap();
                assert!(
                    local.contains(&format!("\"exit_code\":{expected}")),
                    "{local}"
                );
                assert!(!local.contains("secret"));
            }
        }
    }

    #[tokio::test]
    async fn installer_storage_failure_degrades_to_local_diagnostics() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        for windows in [false, true] {
            let script = one_liner(
                &pool,
                &Caller::default(),
                "https://backend.invalid",
                "session-token",
                windows,
            )
            .await;
            assert!(script.contains("session-token"));
            assert!(script.contains("Backend installation logging unavailable"));
            assert!(script.contains("progress.jsonl"));
            assert!(!script.contains("?attempt="));
            assert!(!script.contains("&attempt="));
            assert!(!script.contains("@@"));
            if windows {
                assert!(script.contains("if ('' -eq '')"));
            } else {
                assert!(script.contains("if [ -z '' ]"));
            }
        }
    }

    #[test]
    fn installer_child_preserves_distinct_safe_exception_causes() {
        use std::{fs, process::Command};
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "pwsh"
        };
        if Command::new(shell).arg("-Version").output().is_err() {
            return;
        }
        for (exception, phase, expected) in [
            (
                "[System.IO.FileNotFoundException]::new('credential-secret')",
                "placement",
                "file_not_found",
            ),
            (
                "[System.UnauthorizedAccessException]::new('credential-secret')",
                "placement",
                "permission_denied",
            ),
            (
                "[System.IO.IOException]::new('credential-secret')",
                "placement",
                "io_error",
            ),
            (
                "[System.InvalidOperationException]::new('credential-secret')",
                "service_start",
                "service_error",
            ),
            (
                "[System.ComponentModel.Win32Exception]::new(1223,'credential-secret')",
                "install",
                "elevation_cancelled",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("install-agent.ps1");
            fs::write(
                &path,
                render_install_ps1(
                    "1.0.0",
                    Some("provisioning-secret"),
                    None,
                    None,
                    false,
                    true,
                ),
            )
            .unwrap();
            fs::write(dir.path().join("deploy-agent.ps1"),format!("Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Value '{phase}'\nthrow {exception}\n")).unwrap();
            let out = Command::new(shell)
                .args(["-NoProfile", "-File"])
                .arg(path)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(1),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("install-error-kind"))
                    .unwrap()
                    .trim(),
                expected
            );
            let log = fs::read_to_string(dir.path().join("install.log")).unwrap();
            assert!(log.contains(expected), "{log}");
            assert!(!log.contains("secret"));
            assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
        }
    }

    #[test]
    fn install_error_kinds_do_not_retain_powershell_file_metadata() {
        use std::{fs, process::Command};
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "pwsh"
        };
        if Command::new(shell).arg("-Version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let reporter = include_str!("../../assets/install-report.ps1")
            .replace("@@KEY@@", "")
            .replace("@@URL@@", "'https://backend.invalid'")
            .replace("@@ID@@", "local-test");
        let verify = r#"
$tmp = $PSScriptRoot
foreach ($expected in @('permission_denied','file_not_found','invalid_archive','io_error','service_error','elevation_cancelled','http_error','command_failed')) {
    Set-Content -LiteralPath (Join-Path $tmp 'install-error-kind') -Value $expected
    Read-InstallErrorKind
    if ($installReport.errorKind -ne $expected) { throw 'Diagnostic classification changed' }
    if ($installReport.errorKind.PSObject.Properties['PSPath'] -or $installReport.errorKind.PSObject.Properties['ReadCount']) {
        throw 'Diagnostic classification retained file metadata'
    }
    Report-Install failed 1
}
$installReport.errorKind = 'command_failed'
Set-Content -LiteralPath (Join-Path $tmp 'install-error-kind') -Value 'credential-secret'
Read-InstallErrorKind
if ($installReport.errorKind -ne 'command_failed') { throw 'Unexpected classification accepted' }
"#;
        let path = dir.path().join("verify.ps1");
        fs::write(
            &path,
            format!("$ErrorActionPreference = 'Stop'\n{reporter}\n{verify}"),
        )
        .unwrap();
        let out = Command::new(shell)
            .args(["-NoProfile", "-File"])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let records = fs::read_to_string(dir.path().join("progress.jsonl")).unwrap();
        for line in records.lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(event["error_kind"].is_string());
        }
        assert!(!records.contains("PSPath"));
        assert!(!records.contains("ReadCount"));
        assert!(!records.contains("secret"));
    }

    #[test]
    fn tracked_powershell_reports_download_extract_uac_and_child_failures() {
        use std::process::Command;
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "pwsh"
        };
        if Command::new(shell).arg("-Version").output().is_err() {
            return;
        }
        for (mode, expected, stage) in [
            ("download", 1, "download"),
            ("extract", 1, "extract"),
            ("uac", 1, "elevate"),
            ("child", 37, "service_start"),
            ("connection", 5, "connection_check"),
            ("invalid-diagnostic", 5, "connection_check"),
            ("no-log", 37, "service_start"),
            ("final-no-log", 37, "service_start"),
            ("success", 0, "complete"),
            ("success-no-log", 0, "complete"),
            ("upload", 37, "service_start"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let script = track_installer_ps1(
                "https://backend.invalid",
                "attempt",
                "report-secret",
                render_installer_ps1("https://backend.invalid", "session-secret"),
            );
            // The process stub exposes the same polling/exit surface without starting
            // services. Both elevated and already-admin branches are exercised.
            let script=script.replace("([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)", if mode=="success" {"$true"} else {"$false"});
            let prefix = r#"
$env:TEMP=$PSScriptRoot
function Add-Content {
    [CmdletBinding()] param($LiteralPath,$Value)
    if ([IO.Path]::GetFileName($LiteralPath) -eq 'progress.jsonl') {
        if ($env:TEST_MODE -in 'no-log','success-no-log' -or ($env:TEST_MODE -eq 'final-no-log' -and ($Value | ConvertFrom-Json).outcome -eq 'failed')) { throw 'local-write-secret' }
    }
    Microsoft.PowerShell.Management\Add-Content -LiteralPath $LiteralPath -Value $Value
}
function Invoke-WebRequest {
    param($Uri,$Method,$Headers,$Body,$OutFile,$ContentType,$TimeoutSec,[switch]$UseBasicParsing)
    if ($Method -eq 'Post') {
        Add-Content -LiteralPath (Join-Path $PSScriptRoot 'sent.jsonl') -Value $Body
        if ($env:TEST_MODE -in 'upload','success-no-log','final-no-log') { throw 'report-token-secret' }
    } elseif ($env:TEST_MODE -eq 'download') { throw 'session-token-secret' }
}
function Expand-Archive { if ($env:TEST_MODE -eq 'extract') { throw 'extract-secret' } }
function Start-Process {
    param($FilePath,$ArgumentList,$Verb,[switch]$PassThru)
    if ($env:TEST_MODE -eq 'uac') { throw 'uac-secret' }
    Set-Content -LiteralPath (Join-Path $tmp 'install-stage') -Value @('placement','service_start')
    if ($env:TEST_MODE -in 'connection','invalid-diagnostic') {
        Add-Content -LiteralPath (Join-Path $tmp 'install-stage') -Value 'connection_check'
        Set-Content -LiteralPath (Join-Path $tmp 'install-error-kind') -Value 'connection_failed'
        Set-Content -LiteralPath (Join-Path $tmp 'install-diagnostic') -Value $(if ($env:TEST_MODE -eq 'connection') {'broker_connection_refused'} else {'do-not-upload-secret'})
        $exitCode = 5
    } else {
        Set-Content -LiteralPath (Join-Path $tmp 'install-error-kind') -Value 'permission_denied'
        $exitCode = if ($env:TEST_MODE -in 'success','success-no-log') {0} else {37}
    }
    $p=[pscustomobject]@{HasExited=$true; ExitCode=$exitCode}
    $p | Add-Member -MemberType ScriptMethod -Name WaitForExit -Value {}
    return $p
}
"#;
            let served = dir.path().join("served.ps1");
            std::fs::write(&served, script).unwrap();
            let path = dir.path().join("script.ps1");
            std::fs::write(&path, format!(
                "{prefix}\n$result = @{{ExitCode=99}}\n& ([ScriptBlock]::Create([IO.File]::ReadAllText({}))) -KanadeResult $result\nWrite-Host 'Caller still running'\nexit $result.ExitCode\n",
                ps_quote(&served.to_string_lossy()),
            )).unwrap();
            let out = Command::new(shell)
                .args(["-NoProfile", "-File"])
                .arg(path)
                .env("TEST_MODE", mode)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(expected),
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let sent = std::fs::read_to_string(dir.path().join("sent.jsonl")).unwrap();
            let events = sent
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            let last = events.last().unwrap();
            assert_eq!(last["stage"], stage, "{sent}");
            assert_eq!(last["exit_code"], expected, "{sent}");
            if mode == "connection" {
                assert_eq!(last["diagnostic"], "broker_connection_refused");
                assert_eq!(last["error_kind"], "connection_failed");
            } else {
                assert!(last.get("diagnostic").is_none(), "{sent}");
            }
            assert_eq!(
                last["outcome"],
                if expected == 0 { "succeeded" } else { "failed" }
            );
            if matches!(mode, "child" | "no-log" | "upload") {
                assert_eq!(last["error_kind"], "permission_denied");
            }
            if mode == "extract" {
                assert_eq!(last["error_kind"], "invalid_archive");
            }
            if matches!(mode, "child" | "success" | "upload") {
                assert!(events.iter().any(|event| event["stage"] == "placement"));
                assert!(events.iter().any(|event| event["stage"] == "service_start"));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("Caller still running"), "{stdout}");
            if expected == 0 {
                assert!(
                    stdout.contains("SUCCESS: Kanade agent installed"),
                    "{stdout}"
                );
                assert!(
                    stdout.contains("Confirm this PC appears in Inventory."),
                    "{stdout}"
                );
            } else {
                let kind = last["error_kind"].as_str().unwrap();
                assert!(
                    stdout.contains(&format!("FAILED: Kanade agent installation failed at {stage} ({kind}; exit code {expected}).")),
                    "{mode}: {stdout}"
                );
            }
            if matches!(mode, "no-log" | "success-no-log" | "final-no-log") {
                let kept = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(Result::unwrap)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("kanade-agent-install-")
                    })
                    .unwrap()
                    .path();
                assert_eq!(
                    kept.join("progress.jsonl").is_file(),
                    mode == "final-no-log"
                );
                let event: serde_json::Value = serde_json::from_str(
                    stdout
                        .lines()
                        .find_map(|line| line.strip_prefix("Safe final event: "))
                        .expect("terminal event printed when appending fails"),
                )
                .unwrap();
                assert_eq!(event["exit_code"], expected);
                let kept_path = stdout
                    .lines()
                    .find_map(|line| {
                        line.trim()
                            .strip_prefix("Installer files kept at ")?
                            .strip_suffix('.')
                    })
                    .expect("the terminal reports the retained installer directory");
                assert_eq!(
                    std::fs::canonicalize(kept_path).unwrap(),
                    kept.canonicalize().unwrap()
                );
                assert!(!stdout.contains("progress.jsonl"), "{stdout}");
            } else if expected != 0 {
                assert!(stdout.contains("progress.jsonl"), "{stdout}");
            }
            assert!(!sent.contains("secret"));
            assert!(!stdout.contains("secret"));
            assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
        }
    }

    #[test]
    fn tracked_powershell_parses_and_handles_failure_before_temp_creation() {
        use std::process::Command;
        let shell = if cfg!(windows) {
            "powershell.exe"
        } else {
            "pwsh"
        };
        if Command::new(shell).arg("-Version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = track_installer_ps1(
            "https://backend.invalid",
            "attempt",
            "report-secret",
            render_installer_ps1("https://backend.invalid", "session-secret"),
        );
        // Exercise the direct script exit without the one-liner result handoff.
        let served = dir.path().join("served.ps1");
        std::fs::write(&served, script).unwrap();
        let path = dir.path().join("script.ps1");
        std::fs::write(&path, format!(
            "function Invoke-WebRequest {{ throw 'upload-secret' }}\nfunction New-Item {{ throw 'temporary-secret' }}\n$env:TEMP='.'\n& {}\nexit $LASTEXITCODE\n",
            ps_quote(&served.to_string_lossy()),
        )).unwrap();
        let out = Command::new(shell)
            .args(["-NoProfile", "-File"])
            .arg(path)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("Installation attempt attempt"), "{text}");
        assert!(
            text.contains("FAILED: Kanade agent installation failed at temporary_directory"),
            "{text}"
        );
        assert!(
            text.contains("No local progress log was written."),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
    }

    /// The six `assets/` files are copies; this is what keeps them honest.
    ///
    /// Editing `configs/agent.toml` or one of the install scripts and not the
    /// copy would ship an installer that disagrees with the script an
    /// operator runs by hand — the exact drift the old out-of-crate
    /// `include_str!` made impossible, and the only thing it bought. Pairing
    /// them here restores that guarantee at the cost of a failing test
    /// instead of a silent divergence.
    ///
    /// This compiles only in the workspace. `cargo package` builds the lib
    /// and bins, not tests, so the originals being absent from the published
    /// tarball cannot break the verification build (#1364) — kanade-shared
    /// has carried test-only `include_str!`s of workspace files for as long
    /// and has always published cleanly.
    #[test]
    fn assets_match_the_workspace_originals() {
        for (copy, original, path) in [
            (
                AGENT_TOML_TEMPLATE,
                include_str!("../../../../configs/agent.toml"),
                "configs/agent.toml",
            ),
            (
                DEPLOY_AGENT_PS1,
                include_str!("../../../../scripts/deploy/agent.ps1"),
                "scripts/deploy/agent.ps1",
            ),
            (
                SETUP_AGENT_SH,
                include_str!("../../../../deploy/linux/setup-agent.sh"),
                "deploy/linux/setup-agent.sh",
            ),
            (
                AGENT_SERVICE,
                include_str!("../../../../deploy/linux/systemd/kanade-agent.service"),
                "deploy/linux/systemd/kanade-agent.service",
            ),
            (
                SETUP_AGENT_MACOS_SH,
                include_str!("../../../../deploy/macos/setup-agent.sh"),
                "deploy/macos/setup-agent.sh",
            ),
            (
                AGENT_PLIST,
                include_str!("../../../../deploy/macos/launchd/com.kanade.agent.plist"),
                "deploy/macos/launchd/com.kanade.agent.plist",
            ),
        ] {
            assert_eq!(
                copy, original,
                "crates/kanade-backend/assets/ has drifted from {path} — copy it across",
            );
        }
    }

    #[test]
    fn agent_toml_url_line_is_rewritten() {
        let out = render_agent_toml("nats://broker.corp:4222").unwrap();
        assert!(out.contains("nats_url = 'nats://broker.corp:4222'"));
        assert!(!out.contains(NATS_URL_LINE));
        // Everything else is byte-identical to the template: one line
        // differs, nothing more.
        let template_lines: Vec<&str> = AGENT_TOML_TEMPLATE.lines().collect();
        let out_lines: Vec<&str> = out.lines().collect();
        assert_eq!(template_lines.len(), out_lines.len());
        let differing = template_lines
            .iter()
            .zip(&out_lines)
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(differing, 1);
    }

    #[test]
    fn version_charset_is_restricted() {
        // Mirrors agent_toml_rejects_literal_string_injection: the version
        // is spliced into a ps1 `#` comment, batch REM/echo lines, and a
        // quoted Content-Disposition filename — a newline or quote in an
        // Object Store key must be a 400, not code execution on install.
        for bad in [
            "",
            "0.43.99\n evil",
            "0.43.99\revil",
            "0.43.99\"x",
            "0.43.99'x",
            "0.43.99&del",
            "0.43.99%PATH%",
        ] {
            let (code, _) = check_version(bad).unwrap_err();
            assert_eq!(code, StatusCode::BAD_REQUEST, "{bad:?}");
        }
        for good in ["0.43.99", "0.43.99-rc.1+build.5", "1.0.0_alpha"] {
            check_version(good).unwrap();
        }
    }

    #[test]
    fn agent_toml_rejects_literal_string_injection() {
        // A quote would terminate the TOML literal string early and let the
        // rest of the value rewrite the document; a newline would inject
        // whole extra lines. Both are 400s, not escapes — TOML literal
        // strings have no escape sequences.
        for bad in [
            "nats://evil'\n[agent]\nid='x'",
            "nats://a\nb",
            "nats://a\rb",
        ] {
            let (code, _) = render_agent_toml(bad).unwrap_err();
            assert_eq!(code, StatusCode::BAD_REQUEST, "{bad:?}");
        }
        let (code, _) = render_agent_toml("").unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn installer_ps1_embeds_base_and_token_crlf_only() {
        let out = render_installer_ps1("https://kanade.example.com", "tok-123");
        assert!(
            out.contains(
                "Invoke-WebRequest -Uri 'https://kanade.example.com/api/agents/installer'"
            )
        );
        assert!(out.contains("-Headers @{ Authorization = 'Bearer tok-123' }"));
        assert!(out.contains("Expand-Archive"));
        assert!(out.contains("-Verb RunAs"));
        assert!(out.contains("$LASTEXITCODE"));
        assert!(out.contains("token expires"));
        // CRLF throughout — no bare LF (PowerShell tolerates LF, but the
        // file is Windows-facing like every other ps1 we generate).
        for (i, b) in out.bytes().enumerate() {
            if b == b'\n' {
                assert!(
                    i > 0 && out.as_bytes()[i - 1] == b'\r',
                    "bare LF at byte {i}"
                );
            }
        }
    }

    #[test]
    fn installer_ps1_doubles_single_quotes_in_embeds() {
        // An unescaped quote in the token would terminate the literal and
        // let the rest run as script.
        let out = render_installer_ps1("https://k", "it's");
        assert!(out.contains("Authorization = 'Bearer it''s'"));
    }

    #[test]
    fn installer_ps1_keeps_tmp_and_points_at_log_on_failure() {
        // The elevated UAC console closes the instant install-agent.ps1
        // exits, so on failure nothing on-screen survives -- the error
        // must name install.log, and cleanup must be skipped so it's
        // still there to read (only the success path removes $tmp).
        let out = render_installer_ps1("https://kanade.example.com", "tok-123");
        assert!(out.contains("install.log"));
        assert!(out.contains("throw \"install failed (exit $code)"));
        assert!(out.contains("} catch {"));
        assert!(out.contains("Installer files kept at $tmp"));
        // Remove-Item only appears once, in the success path (no `finally`
        // wiping $tmp unconditionally like the old behavior did).
        assert_eq!(out.matches("Remove-Item").count(), 1);
    }

    #[test]
    fn installer_sh_embeds_base_token_and_os_arch_map_lf_only() {
        let out = render_installer_sh("https://kanade.example.com", "tok-123");
        assert!(out.starts_with("#!/bin/sh\n"));
        assert!(out.contains("set -eu\n"));
        // The token rides a stdin curl config (-K -), never a -H flag or
        // anywhere else on a command line — argv is readable by every local
        // user (/proc/<pid>/cmdline on Linux, `ps` on macOS).
        assert!(!out.contains("-H 'Authorization:"));
        let curl_line = out.lines().find(|l| l.starts_with("curl ")).unwrap();
        assert!(!curl_line.contains("tok-123"), "{curl_line}");
        assert!(out.contains("curl -fsSL -K - -o \"$TMP/installer.tar.gz\""));
        assert!(out.contains("header = \"Authorization: Bearer tok-123\""));
        assert!(out.contains("<<'KANADE_CURL_CONFIG'"));
        // os and arch are shell vars, outside the quoted literals.
        assert!(out.contains(
            "'https://kanade.example.com/api/agents/installer?os='\"$OS\"'&arch='\"$ARCH\""
        ));
        assert!(out.contains("case \"$(uname -s)\" in"));
        assert!(out.contains("unsupported OS"));
        // Linux: arch from `uname -m`.
        assert!(out.contains("OS=linux\n"));
        assert!(out.contains("case \"$(uname -m)\" in"));
        assert!(out.contains("x86_64) ARCH=x86_64 ;;"));
        assert!(out.contains("aarch64|arm64) ARCH=aarch64 ;;"));
        assert!(out.contains("unsupported architecture"));
        // macOS: Apple Silicon only, detected via sysctl (uname -m lies
        // under Rosetta), Intel refused with a clear error.
        let darwin = &out[out.find("    Darwin)\n").expect("Darwin branch")..];
        let darwin = &darwin[..darwin.find(";;").unwrap()];
        assert!(darwin.contains("OS=macos\n"), "{darwin}");
        assert!(
            darwin.contains("\"$(sysctl -n hw.optional.arm64 2>/dev/null || true)\" = \"1\""),
            "{darwin}"
        );
        assert!(darwin.contains("ARCH=aarch64\n"), "{darwin}");
        assert!(!darwin.contains("uname -m"), "{darwin}");
        assert!(!darwin.contains("ARCH=x86_64"), "{darwin}");
        assert!(
            darwin.contains(
                "echo \"Intel Macs are not supported — kanade supports Apple Silicon Macs only\" >&2\n            exit 1\n"
            ),
            "{darwin}"
        );
        assert!(out.contains("tar xzf \"$TMP/installer.tar.gz\" -C \"$TMP\""));
        assert!(out.contains("sh \"$TMP/install.sh\""));
        assert!(out.contains("sudo bash"));
        // LF only.
        assert!(!out.contains('\r'));
        let served = track_installer_sh("https://kanade.example.com", "attempt", "key", out);
        assert!(served.ends_with("\n# kanade-installer-complete\n"));
    }

    #[test]
    fn installer_sh_escapes_the_token_for_the_curl_config() {
        // A `"` or `\` in the token would break out of the double-quoted
        // config value.
        let out = render_installer_sh("https://k", "we\"ird\\tok");
        assert!(out.contains("header = \"Authorization: Bearer we\\\"ird\\\\tok\""));
    }

    #[test]
    fn bearer_token_parsing() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer tok-123".parse().unwrap());
        assert_eq!(bearer_token(&h), Some("tok-123"));
        // Wrong scheme / empty token → None (the handler 400s).
        h.insert(header::AUTHORIZATION, "Basic dXNlcg==".parse().unwrap());
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(bearer_token(&h), None);
    }

    #[test]
    fn install_ps1_embeds_token_and_keys_when_given() {
        let out = render_install_ps1(
            "0.43.99",
            Some("s3cret"),
            None,
            Some(r#"[{"kid":"backend-1","public_key":"AAAA","label":"backend"}]"#),
            false,
            true,
        );
        assert!(out.contains("# Installs kanade-agent 0.43.99 as a Windows service."));
        assert!(out.contains("-NatsToken 's3cret'"));
        assert!(out.contains(
            "-CommandKeys '[{\"kid\":\"backend-1\",\"public_key\":\"AAAA\",\"label\":\"backend\"}]'"
        ));
        assert!(!out.contains("-RequireSignedCommands"));
        assert!(out.contains("exit $LASTEXITCODE"));
        assert!(out.contains("Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install.log')"));
        assert!(!out.contains("Start-Transcript"));
    }

    #[test]
    fn install_ps1_embeds_require_signed_commands_when_enforcement_is_embedded() {
        let out = render_install_ps1(
            "0.43.99",
            Some("s3cret"),
            None,
            Some(r#"[{"kid":"backend-1","public_key":"AAAA"}]"#),
            true,
            true,
        );
        assert!(out.contains("-CommandKeys"));
        assert!(out.contains("-RequireSignedCommands"));
        // Comes after the other args, on the same invocation line.
        let line = out
            .lines()
            .find(|l| l.contains("deploy-agent.ps1"))
            .unwrap();
        assert!(line.trim_end().ends_with("-RequireSignedCommands"));
    }

    #[test]
    fn resolve_enforcement_off_when_not_requested() {
        assert_eq!(resolve_enforcement(false, true), EnforcementPlan::Off);
        assert_eq!(resolve_enforcement(false, false), EnforcementPlan::Off);
    }

    #[test]
    fn resolve_enforcement_embeds_only_when_a_key_is_present() {
        assert_eq!(resolve_enforcement(true, true), EnforcementPlan::Embedded);
    }

    #[test]
    fn resolve_enforcement_flags_a_request_with_no_key_rather_than_silently_dropping_it() {
        assert_eq!(
            resolve_enforcement(true, false),
            EnforcementPlan::RequestedButNoKey
        );
    }

    #[test]
    fn install_ps1_is_crlf_throughout() {
        // Windows-facing like every other ps1 we generate — a bare LF
        // inside the try/finally block would still run under PowerShell,
        // but stay consistent with the rest of the ZIP.
        let out = render_install_ps1("0.43.99", Some("tok"), None, None, false, true);
        for (i, b) in out.bytes().enumerate() {
            if b == b'\n' {
                assert!(
                    i > 0 && out.as_bytes()[i - 1] == b'\r',
                    "bare LF at byte {i}"
                );
            }
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn install_agent_ps1_logs_safe_outcome_when_deploy_agent_throws() {
        // A child exception must leave a safe outcome label, never its source
        // or potentially credential-bearing exception text.
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "kanade-install-agent-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("install-agent.ps1"),
            render_install_ps1("9.9.9", None, None, None, false, true),
        )
        .unwrap();
        std::fs::write(
            dir.join("deploy-agent.ps1"),
            "throw \"simulated deploy failure: file in use\"\r\n",
        )
        .unwrap();

        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(dir.join("install-agent.ps1"))
            .status()
            .expect("failed to spawn powershell.exe");
        assert!(
            !status.success(),
            "the stub throw should propagate as a nonzero exit"
        );

        let log = std::fs::read_to_string(dir.join("install.log"))
            .expect("install.log should exist even though the script failed");
        assert!(
            log.contains("install failed") && !log.contains("simulated deploy failure"),
            "install.log should contain only the safe failure label: {log}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_ps1_omits_unprovisioned_args() {
        let out = render_install_ps1("0.43.99", None, None, None, false, true);
        assert!(!out.contains("-NatsToken"));
        assert!(!out.contains("-CommandKeys"));
        assert!(!out.contains("-RequireSignedCommands"));
        assert!(out.contains("& (Join-Path $PSScriptRoot 'deploy-agent.ps1') -RepairBroker\r\n"));
    }

    #[test]
    fn install_ps1_doubles_single_quotes() {
        // PowerShell single-quoted literal escaping: `'` becomes `''`. An
        // unescaped quote would terminate the literal and let the rest of
        // the token run as script.
        let out = render_install_ps1("0.43.99", Some("it's"), None, None, false, true);
        assert!(out.contains("-NatsToken 'it''s'"));
    }

    #[test]
    fn install_cmd_is_crlf_throughout() {
        let out = render_install_cmd("0.43.99");
        assert!(!out.is_empty());
        // No bare LF anywhere: every line ends CRLF. cmd.exe's batch
        // parser misparses LF-only files inside parenthesized blocks.
        for (i, b) in out.bytes().enumerate() {
            if b == b'\n' {
                assert!(
                    i > 0 && out.as_bytes()[i - 1] == b'\r',
                    "bare LF at byte {i}"
                );
            }
        }
        assert!(out.contains("%~dp0install-agent.ps1"));
        assert!(out.contains("REM kanade-agent installer (generated by kanade-backend). Installs kanade-agent 0.43.99."));
        // Echo lines must not carry cmd metacharacters that break out of
        // the echo (`&` separates commands even where quoting is fuzzy).
        for line in out.lines().filter(|l| l.trim_start().starts_with("echo ")) {
            assert!(!line.contains('&'), "echo line with '&': {line}");
        }
    }

    #[test]
    fn zip_round_trips_all_entries() {
        let agent_toml = render_agent_toml("nats://broker.corp:4222").unwrap();
        let install_ps1 = render_install_ps1(
            "0.43.99",
            Some("tok"),
            None,
            Some("[{\"kid\":\"k\"}]"),
            true,
            true,
        );
        let entries: Vec<(&str, Vec<u8>)> = vec![
            ("kanade-agent.exe", b"MZ-fake-exe".to_vec()),
            ("agent.toml", agent_toml.clone().into_bytes()),
            ("deploy-agent.ps1", DEPLOY_AGENT_PS1.as_bytes().to_vec()),
            ("install-agent.ps1", install_ps1.clone().into_bytes()),
            ("install.cmd", render_install_cmd("0.43.99").into_bytes()),
            (
                "README.txt",
                render_readme("0.43.99", true, EnforcementPlan::Embedded).into_bytes(),
            ),
        ];
        let bytes = build_zip(entries).unwrap();

        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("zip reads back");
        let names: std::collections::HashSet<String> =
            archive.file_names().map(str::to_owned).collect();
        for expected in [
            "kanade-agent.exe",
            "agent.toml",
            "deploy-agent.ps1",
            "install-agent.ps1",
            "install.cmd",
            "README.txt",
        ] {
            assert!(names.contains(expected), "missing {expected}");
        }
        assert_eq!(names.len(), 6);

        // The generated files round-trip byte-for-byte, and the deploy
        // script ships unmodified.
        use std::io::Read as _;
        let mut buf = String::new();
        archive
            .by_name("agent.toml")
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, agent_toml);
        buf.clear();
        archive
            .by_name("install-agent.ps1")
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, install_ps1);
        buf.clear();
        archive
            .by_name("deploy-agent.ps1")
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, DEPLOY_AGENT_PS1);
    }

    #[test]
    fn readme_names_the_signing_state() {
        let signed = render_readme("0.43.99", true, EnforcementPlan::Off);
        assert!(signed.contains("command-signing PUBLIC key"));
        assert!(signed.contains("Break-glass keys are\r\nNEVER included"));
        let unsigned = render_readme("0.43.99", false, EnforcementPlan::Off);
        assert!(unsigned.contains("not signing commands"));
        assert!(!unsigned.contains("PUBLIC key (provisioned"));
    }

    #[test]
    fn readme_names_embedded_enforcement() {
        let out = render_readme("0.43.99", true, EnforcementPlan::Embedded);
        assert!(out.contains("-RequireSignedCommands"));
        assert!(out.contains("REFUSE"));
    }

    #[test]
    fn readme_warns_loudly_when_enforcement_was_requested_but_no_key_exists() {
        let out = render_readme("0.43.99", false, EnforcementPlan::RequestedButNoKey);
        assert!(out.contains("WARNING"));
        assert!(out.contains("command-key-generate"));
        assert!(out.contains("does NOT enable enforcement"));
    }

    #[test]
    fn resolve_nats_falls_back_to_the_backend_url() {
        // No section at all, and a section without a url, both mean "dial
        // the same broker this backend does"; neither embeds a token.
        for settings in [
            ServerSettings::default(),
            ServerSettings {
                agent_install: Some(kanade_shared::wire::AgentInstallSection {
                    nats_token: Some("tok".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ] {
            let (url, _, _) = resolve_nats(&settings, "nats://backend:4222").unwrap();
            assert_eq!(url, "nats://backend:4222");
        }
        let (_, token, _) =
            resolve_nats(&ServerSettings::default(), "nats://backend:4222").unwrap();
        assert_eq!(token, None);
    }

    #[test]
    fn resolve_nats_prefers_the_settings_values() {
        let settings = ServerSettings {
            agent_install: Some(kanade_shared::wire::AgentInstallSection {
                nats_url: Some("nats://broker.corp:4222".into()),
                nats_token: Some("s3cret".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (url, token, _) = resolve_nats(&settings, "nats://backend:4222").unwrap();
        assert_eq!(url, "nats://broker.corp:4222");
        assert_eq!(token.as_deref(), Some("s3cret"));
    }

    #[test]
    fn resolve_nats_treats_an_empty_token_as_no_token() {
        // A hand-written KV value with `nats_token = Some("")` bypasses PUT
        // validation — embedding `-NatsToken ''` would hand deploy-agent.ps1
        // an empty argument and the audit would claim a token was embedded.
        let settings = ServerSettings {
            agent_install: Some(kanade_shared::wire::AgentInstallSection {
                nats_token: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, token, _) = resolve_nats(&settings, "nats://backend:4222").unwrap();
        assert_eq!(token, None);
    }

    #[test]
    fn resolve_nats_rejects_a_hostile_stored_url() {
        // PUT validates, but a hand-written KV value can bypass it — a bad
        // stored url is a 500 naming the Settings page, never a ZIP with
        // injected agent.toml lines.
        for bad in ["", "nats://evil'\nx='y'", "nats://a\nb", "nats://a\rb"] {
            let settings = ServerSettings {
                agent_install: Some(kanade_shared::wire::AgentInstallSection {
                    nats_url: Some(bad.into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let (code, msg) = resolve_nats(&settings, "nats://backend:4222").unwrap_err();
            assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{bad:?}");
            assert!(msg.contains("Settings"), "{msg}");
        }
    }

    #[test]
    fn params_default_to_windows_x86_64_and_reject_unknowns() {
        let p: InstallerParams = serde_urlencoded_defaults();
        assert_eq!(p.os, InstallerOs::Windows);
        assert_eq!(p.resolve_arch().unwrap(), InstallerArch::X86_64);
        // Unknown values are a deserialize error — axum's Query extractor
        // turns that into a 400 before the handler runs.
        assert!(serde_json::from_str::<InstallerOs>(r#""freebsd""#).is_err());
        assert!(serde_json::from_str::<InstallerArch>(r#""armv7""#).is_err());
        assert_eq!(
            serde_json::from_str::<InstallerOs>(r#""linux""#).unwrap(),
            InstallerOs::Linux
        );
        assert_eq!(
            serde_json::from_str::<InstallerOs>(r#""macos""#).unwrap(),
            InstallerOs::Macos
        );
        assert_eq!(
            serde_json::from_str::<InstallerArch>(r#""aarch64""#).unwrap(),
            InstallerArch::Aarch64
        );
    }

    fn serde_urlencoded_defaults() -> InstallerParams {
        InstallerParams::default()
    }

    fn params_from(query: &str) -> InstallerParams {
        let uri: axum::http::Uri = format!("/api/agents/installer?{query}").parse().unwrap();
        Query::<InstallerParams>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn macos_is_apple_silicon_only() {
        // Intel Macs are unsupported: an explicit x86_64 macOS request is a
        // 400 with a clear message (decided before any store lookup).
        let (code, msg) = params_from("os=macos&arch=x86_64")
            .resolve_arch()
            .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(
            msg.contains("Intel (x86_64) Macs are not supported"),
            "{msg}"
        );
        assert!(msg.contains("Apple Silicon"), "{msg}");
        // aarch64 is macOS's only — and default — arch.
        for q in ["os=macos&arch=aarch64", "os=macos"] {
            assert_eq!(
                params_from(q).resolve_arch().unwrap(),
                InstallerArch::Aarch64,
                "{q}"
            );
        }
        // Linux keeps both arches, defaulting to x86_64.
        assert_eq!(
            params_from("os=linux").resolve_arch().unwrap(),
            InstallerArch::X86_64
        );
        assert_eq!(
            params_from("os=linux&arch=aarch64").resolve_arch().unwrap(),
            InstallerArch::Aarch64
        );
        // Even if a stray x86_64 macOS key were in the store, macOS never
        // matches it.
        let rows: Vec<(String, Option<String>)> = vec![(
            "0.45.3-macos-x86_64".into(),
            Some("2026-07-04T00:00:00Z".into()),
        )];
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Macos, InstallerArch::Aarch64),
            None
        );
    }

    #[test]
    fn latest_key_filters_by_platform() {
        let rows: Vec<(String, Option<String>)> = vec![
            ("0.44.0".into(), Some("2026-07-01T00:00:00Z".into())),
            ("0.45.4".into(), Some("2026-07-03T00:00:00Z".into())),
            (
                "0.45.4-linux-x86_64".into(),
                Some("2026-07-02T00:00:00Z".into()),
            ),
            (
                "0.45.3-linux-x86_64".into(),
                Some("2026-07-04T00:00:00Z".into()),
            ),
            (
                "0.45.4-linux-aarch64".into(),
                Some("2026-07-05T00:00:00Z".into()),
            ),
        ];
        // Windows sees only bare keys, newest by modified — never a
        // linux-suffixed key, even when that's newer overall.
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Windows, InstallerArch::X86_64),
            Some("0.45.4".into())
        );
        // Linux x86_64 sees only its own suffix: 0.45.3-linux-x86_64 is
        // newer than 0.45.4-linux-x86_64 (timestamps, not semver, order).
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Linux, InstallerArch::X86_64),
            Some("0.45.3-linux-x86_64".into())
        );
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Linux, InstallerArch::Aarch64),
            Some("0.45.4-linux-aarch64".into())
        );
        // arch is ignored for Windows (bare keys carry no arch).
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Windows, InstallerArch::Aarch64),
            Some("0.45.4".into())
        );
        // No key for the platform → None (the handler 404s).
        let bare_only: Vec<(String, Option<String>)> =
            vec![("0.44.0".into(), Some("2026-07-01T00:00:00Z".into()))];
        assert_eq!(
            latest_key_for_platform(&bare_only, InstallerOs::Linux, InstallerArch::X86_64),
            None
        );
        // Semver prerelease dashes are never misparsed: the prerelease
        // WINDOWS key must not look like a linux key, and the linux
        // prerelease key still matches its suffix.
        let rc: Vec<(String, Option<String>)> = vec![
            (
                "0.46.0-rc-linux".into(),
                Some("2026-07-01T00:00:00Z".into()),
            ),
            (
                "0.46.0-rc.1-linux-x86_64".into(),
                Some("2026-07-02T00:00:00Z".into()),
            ),
        ];
        assert_eq!(
            latest_key_for_platform(&rc, InstallerOs::Windows, InstallerArch::X86_64),
            Some("0.46.0-rc-linux".into())
        );
        assert_eq!(
            latest_key_for_platform(&rc, InstallerOs::Linux, InstallerArch::X86_64),
            Some("0.46.0-rc.1-linux-x86_64".into())
        );
    }

    #[test]
    fn latest_key_keeps_macos_and_linux_apart() {
        let rows: Vec<(String, Option<String>)> = vec![
            ("0.45.4".into(), Some("2026-07-01T00:00:00Z".into())),
            (
                "0.45.4-linux-aarch64".into(),
                Some("2026-07-02T00:00:00Z".into()),
            ),
            (
                "0.45.4-macos-aarch64".into(),
                Some("2026-07-03T00:00:00Z".into()),
            ),
            (
                "0.46.0-rc.1-macos-aarch64".into(),
                Some("2026-07-05T00:00:00Z".into()),
            ),
        ];
        // macOS sees only its own arch's suffix, newest by modified
        // (a prerelease dash mid-version doesn't confuse the suffix match).
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Macos, InstallerArch::Aarch64),
            Some("0.46.0-rc.1-macos-aarch64".into())
        );
        // Newer macOS keys never leak into Linux or Windows.
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Linux, InstallerArch::Aarch64),
            Some("0.45.4-linux-aarch64".into())
        );
        assert_eq!(
            latest_key_for_platform(&rows, InstallerOs::Windows, InstallerArch::X86_64),
            Some("0.45.4".into())
        );
        // Linux-only store → no macOS release (the handler 404s).
        let linux_only: Vec<(String, Option<String>)> = vec![(
            "0.45.4-linux-x86_64".into(),
            Some("2026-07-01T00:00:00Z".into()),
        )];
        assert_eq!(
            latest_key_for_platform(&linux_only, InstallerOs::Macos, InstallerArch::Aarch64),
            None
        );
    }

    #[test]
    fn older_release_wrappers_still_check_for_an_existing_service() {
        let old = b"\x7fELF\0check-connection\0";
        let windows =
            render_install_ps1("0.43.99", None, None, None, false, has_broker_editor(old));
        assert!(windows.contains(" -RepairBroker -BrokerEditorUnavailable\r\n"));

        for (os, setup) in [
            (InstallerOs::Linux, "setup-agent.sh"),
            (InstallerOs::Macos, "setup-agent-macos.sh"),
        ] {
            let entries = unix_tar_entries(
                os,
                "0.43.99",
                old.to_vec(),
                "toml".into(),
                None,
                None,
                None,
                EnforcementPlan::Off,
            );
            let archive = tar_round_trip(entries);
            assert_eq!(archive["bin/kanade-agent"].1, old);
            let wrapper = str::from_utf8(&archive["install.sh"].1).unwrap();
            assert!(wrapper.ends_with(&format!("exec ./{setup} --repair-broker-unavailable\n")));
        }
    }

    #[test]
    fn install_sh_exports_the_token_only_when_given() {
        let with = render_install_sh(
            Some("s3cret"),
            None,
            None,
            false,
            "setup-agent.sh",
            "a systemd service",
            true,
        );
        assert!(with.starts_with("#!/bin/sh\n"));
        assert!(with.contains("set -eu\n"));
        assert!(with.contains("export KANADE_NATS_TOKEN='s3cret'\n"));
        assert!(with.contains(
            "export KANADE_INSTALL_FRESH_COMMAND_KEYS=\"${KANADE_COMMAND_KEYS:-}\"\n\
             export KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS=\"${KANADE_REQUIRE_SIGNED_COMMANDS:-}\"\n\
             unset KANADE_NATS_TOKEN KANADE_NATS_USER KANADE_NATS_PASSWORD\n\
             unset KANADE_NATS_URL KANADE_COMMAND_KEYS KANADE_REQUIRE_SIGNED_COMMANDS\n"
        ));
        assert!(with.ends_with("exec ./setup-agent.sh --repair-broker\n"));
        // The direct broker override stays unset until setup confirms a fresh install.
        assert!(!with.contains("export KANADE_NATS_URL="));
        // LF only.
        assert!(!with.contains('\r'));

        let without = render_install_sh(
            None,
            None,
            None,
            false,
            "setup-agent.sh",
            "a systemd service",
            true,
        );
        assert!(without.contains("export KANADE_INSTALL_FRESH_TOKEN=\"${KANADE_NATS_TOKEN:-}\"\n"));
        assert!(without.contains("unset KANADE_NATS_TOKEN KANADE_NATS_USER KANADE_NATS_PASSWORD"));
        assert!(!without.contains("export KANADE_NATS_TOKEN="));
        assert!(without.ends_with("exec ./setup-agent.sh --repair-broker\n"));
    }

    #[test]
    fn install_sh_shell_escapes_single_quotes() {
        // POSIX single-quote escaping: `'` → `'\''`. An unescaped quote
        // would terminate the literal and let the rest of the token run
        // as shell.
        let out = render_install_sh(
            Some("it's"),
            None,
            None,
            false,
            "setup-agent.sh",
            "a systemd service",
            true,
        );
        assert!(out.contains("export KANADE_NATS_TOKEN='it'\\''s'\n"));
    }

    /// Build the tarball and read it back as `name → (mode, bytes)`.
    fn tar_round_trip(entries: Vec<TarEntry>) -> std::collections::HashMap<String, (u32, Vec<u8>)> {
        let bytes = build_tar_gz(entries).unwrap();
        let dec = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut archive = tar::Archive::new(dec);
        let mut seen = std::collections::HashMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mode = entry.header().mode().unwrap();
            let mut data = Vec::new();
            use std::io::Read as _;
            entry.read_to_end(&mut data).unwrap();
            seen.insert(name, (mode, data));
        }
        seen
    }

    #[test]
    fn linux_tar_gz_round_trips_all_entries_with_modes() {
        let agent_toml = render_agent_toml("nats://broker.corp:4222").unwrap();
        let seen = tar_round_trip(unix_tar_entries(
            InstallerOs::Linux,
            "0.45.4-linux-x86_64",
            b"\x7fELF-fake".to_vec(),
            agent_toml.clone(),
            Some("tok"),
            None,
            None,
            EnforcementPlan::Off,
        ));
        for expected in [
            "bin/kanade-agent",
            "etc/agent.toml",
            "systemd/kanade-agent.service",
            "setup-agent.sh",
            "install.sh",
            "README.txt",
        ] {
            assert!(seen.contains_key(expected), "missing {expected}");
        }
        assert_eq!(seen.len(), 6);
        // Executables carry the exec bit; data files don't.
        for exe_name in ["bin/kanade-agent", "setup-agent.sh", "install.sh"] {
            assert_eq!(seen[exe_name].0, 0o755, "{exe_name} mode");
        }
        for data_name in [
            "etc/agent.toml",
            "systemd/kanade-agent.service",
            "README.txt",
        ] {
            assert_eq!(seen[data_name].0, 0o644, "{data_name} mode");
        }
        // The generated files round-trip byte-for-byte, and the canonical
        // scripts ship unmodified.
        assert_eq!(seen["bin/kanade-agent"].1, b"\x7fELF-fake");
        assert_eq!(seen["etc/agent.toml"].1, agent_toml.as_bytes());
        assert_eq!(
            seen["install.sh"].1,
            render_install_sh(
                Some("tok"),
                None,
                None,
                false,
                "setup-agent.sh",
                "a systemd service",
                false,
            )
            .as_bytes()
        );
        assert_eq!(seen["setup-agent.sh"].1, SETUP_AGENT_SH.as_bytes());
        assert_eq!(
            seen["systemd/kanade-agent.service"].1,
            AGENT_SERVICE.as_bytes()
        );
    }

    #[test]
    fn macos_tar_gz_carries_the_launchd_layout() {
        let agent_toml = render_agent_toml("nats://broker.corp:4222").unwrap();
        let seen = tar_round_trip(unix_tar_entries(
            InstallerOs::Macos,
            "0.45.4-macos-aarch64",
            b"\xcf\xfa\xed\xfe-fake\0install-broker-from\0".to_vec(),
            agent_toml.clone(),
            Some("tok"),
            None,
            None,
            EnforcementPlan::Off,
        ));
        let mut names: Vec<&str> = seen.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "README.txt",
                "bin/kanade-agent",
                "etc/agent.toml",
                "install.sh",
                "launchd/com.kanade.agent.plist",
                "setup-agent-macos.sh",
            ]
        );
        for exe_name in ["bin/kanade-agent", "setup-agent-macos.sh", "install.sh"] {
            assert_eq!(seen[exe_name].0, 0o755, "{exe_name} mode");
        }
        for data_name in [
            "etc/agent.toml",
            "launchd/com.kanade.agent.plist",
            "README.txt",
        ] {
            assert_eq!(seen[data_name].0, 0o644, "{data_name} mode");
        }
        assert_eq!(seen["etc/agent.toml"].1, agent_toml.as_bytes());
        assert_eq!(
            seen["setup-agent-macos.sh"].1,
            SETUP_AGENT_MACOS_SH.as_bytes()
        );
        assert_eq!(
            seen["launchd/com.kanade.agent.plist"].1,
            AGENT_PLIST.as_bytes()
        );
        // The wrapper hands over to the macOS script, not the Linux one.
        let install_sh = String::from_utf8(seen["install.sh"].1.clone()).unwrap();
        assert!(install_sh.contains("# Installs kanade-agent as a launchd daemon."));
        assert!(install_sh.contains("export KANADE_NATS_TOKEN='tok'\n"));
        assert!(install_sh.ends_with("exec ./setup-agent-macos.sh --repair-broker\n"));
        assert!(!install_sh.contains("export KANADE_NATS_URL="));
        let readme = String::from_utf8(seen["README.txt"].1.clone()).unwrap();
        assert!(readme.contains("release 0.45.4-macos-aarch64"));
    }

    #[test]
    fn readme_linux_documents_the_flow_and_the_signing_state() {
        let out = render_readme_linux("0.45.4-linux-x86_64", true, EnforcementPlan::Off);
        assert!(out.contains("release 0.45.4-linux-x86_64"));
        assert!(out.contains("tar xzf"));
        assert!(out.contains("sudo ./install.sh"));
        assert!(!out.contains("Windows-only"));
        assert!(!out.contains("INACTIVE"));
        assert!(out.contains("command-signing PUBLIC key"));
        assert!(out.contains("Break-glass keys are"));
        // LF only.
        assert!(!out.contains('\r'));
    }

    #[test]
    fn readme_macos_documents_the_flow_gatekeeper_and_the_signing_state() {
        let out = render_readme_macos("0.45.4-macos-aarch64", false, EnforcementPlan::Off);
        assert!(out.contains("release 0.45.4-macos-aarch64"));
        assert!(out.contains("tar xzf ../kanade-agent-installer-0.45.4-macos-aarch64.tar.gz"));
        assert!(out.contains("sudo ./install.sh"));
        assert!(out.contains("launchctl print system/com.kanade.agent"));
        assert!(out.contains("com.apple.quarantine"));
        assert!(!out.contains("Windows-only"));
        assert!(out.contains("is not signing commands"));
        assert!(!out.contains('\r'));
    }

    const KEYS_JSON: &str = r#"[{"kid":"backend-1","public_key":"AAAA","label":"it's"}]"#;

    fn install_sh_of(os: InstallerOs, keys: Option<&str>, enforcement: EnforcementPlan) -> String {
        let seen = tar_round_trip(unix_tar_entries(
            os,
            "0.45.4-x",
            b"bin".to_vec(),
            "toml".into(),
            Some("tok"),
            None,
            keys,
            enforcement,
        ));
        String::from_utf8(seen["install.sh"].1.clone()).unwrap()
    }

    #[test]
    fn unix_install_sh_embeds_the_backend_key_and_enforcement() {
        for os in [InstallerOs::Linux, InstallerOs::Macos] {
            let sh = install_sh_of(os, Some(KEYS_JSON), EnforcementPlan::Embedded);
            // Quoted as data: the embedded quote must not end the literal.
            assert!(sh.contains(&format!(
                "export KANADE_COMMAND_KEYS={}\n",
                sh_quote(KEYS_JSON)
            )));
            assert!(sh.contains("export KANADE_REQUIRE_SIGNED_COMMANDS=1\n"));
            assert!(sh.find("export KANADE_COMMAND_KEYS").unwrap() < sh.find("exec ./").unwrap());
            assert!(!sh.contains('\r'));

            let keys_only = install_sh_of(os, Some(KEYS_JSON), EnforcementPlan::Off);
            assert!(keys_only.contains("KANADE_COMMAND_KEYS="));
            assert!(!keys_only.contains("export KANADE_REQUIRE_SIGNED_COMMANDS="));

            // Requested but no key: never export the switch without a ring.
            let none = install_sh_of(os, None, EnforcementPlan::RequestedButNoKey);
            assert!(!none.contains("export KANADE_COMMAND_KEYS="));
            assert!(!none.contains("export KANADE_REQUIRE_SIGNED_COMMANDS="));
        }
    }

    #[test]
    fn unix_readmes_name_the_signing_and_enforcement_state() {
        let embedded = render_readme_linux("k", true, EnforcementPlan::Embedded);
        assert!(embedded.contains("KANADE_REQUIRE_SIGNED_COMMANDS=1"));
        let warned = render_readme_macos("k", false, EnforcementPlan::RequestedButNoKey);
        assert!(warned.contains("*** WARNING"));
        assert!(warned.contains("does NOT enable enforcement"));
        assert!(!warned.contains('\r'));
    }

    fn awkward_pair() -> NatsUserPair {
        NatsUserPair {
            user: "svc agent".into(),
            password: r#"it's a "$pw" \ `x`"#.into(),
        }
    }

    fn pair_settings(user: Option<&str>, password: Option<&str>) -> ServerSettings {
        ServerSettings {
            agent_install: Some(kanade_shared::wire::AgentInstallSection {
                nats_token: Some("tok".into()),
                nats_user: user.map(Into::into),
                nats_password: password.map(Into::into),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn install_ps1_embeds_the_user_pair_after_the_token_with_quoting() {
        let pair = awkward_pair();
        let out = render_install_ps1("0.43.99", Some("tok"), Some(&pair), None, false, true);
        assert!(
            out.contains(
                " -NatsToken 'tok' -NatsUser 'svc agent' \
                 -NatsPassword 'it''s a \"$pw\" \\ `x`'"
            ),
            "{out}"
        );
        // Without a token the pair still embeds; the token never depends on it.
        let out = render_install_ps1("0.43.99", None, Some(&pair), None, false, true);
        assert!(out.contains(" -NatsUser 'svc agent' -NatsPassword "));
        assert!(!out.contains("-NatsToken"));
    }

    #[test]
    fn install_ps1_without_a_pair_uses_safe_logging() {
        let out = render_install_ps1("0.43.99", Some("tok"), None, Some("[1]"), true, true);
        assert!(!out.contains("Transcript"));
        assert!(out.contains(" -NatsToken 'tok' -CommandKeys '[1]' -RequireSignedCommands"));
        assert!(out.contains("install failed: "));
    }

    #[test]
    fn install_sh_embeds_the_user_pair_with_sh_quoting() {
        let pair = awkward_pair();
        let out = render_install_sh(
            Some("tok"),
            Some(&pair),
            None,
            false,
            "setup-agent.sh",
            "a systemd service",
            true,
        );
        assert!(out.contains("unset KANADE_INSTALL_FRESH_USER KANADE_INSTALL_FRESH_PASSWORD\n"));
        assert!(out.contains(
            "export KANADE_NATS_TOKEN='tok'\n\
             export KANADE_NATS_USER='svc agent'\n\
             export KANADE_NATS_PASSWORD='it'\\''s a \"$pw\" \\ `x`'\n\
             exec ./setup-agent.sh --repair-broker\n"
        ));
    }

    #[test]
    fn install_sh_without_a_pair_clears_ambient_credentials() {
        let out = render_install_sh(
            Some("tok"),
            None,
            Some("[1]"),
            true,
            "setup-agent.sh",
            "a systemd service",
            true,
        );
        assert_eq!(
            out,
            "#!/bin/sh\n\
             # Generated by kanade-backend — do not edit.\n\
             # Installs kanade-agent as a systemd service. Run as root (sudo).\n\
             set -eu\n\
             cd \"$(dirname \"$0\")\"\n\
             unset KANADE_INSTALL_FRESH_TOKEN\n\
             export KANADE_INSTALL_FRESH_USER=\"${KANADE_NATS_USER:-}\"\n\
             export KANADE_INSTALL_FRESH_PASSWORD=\"${KANADE_NATS_PASSWORD:-}\"\n\
             export KANADE_INSTALL_FRESH_URL=\"${KANADE_NATS_URL:-}\"\n\
             unset KANADE_INSTALL_FRESH_COMMAND_KEYS\n\
             unset KANADE_INSTALL_FRESH_REQUIRE_SIGNED_COMMANDS\n\
             unset KANADE_NATS_TOKEN KANADE_NATS_USER KANADE_NATS_PASSWORD\n\
             unset KANADE_NATS_URL KANADE_COMMAND_KEYS KANADE_REQUIRE_SIGNED_COMMANDS\n\
             export KANADE_NATS_TOKEN='tok'\n\
             export KANADE_COMMAND_KEYS='[1]'\n\
             export KANADE_REQUIRE_SIGNED_COMMANDS=1\n\
             exec ./setup-agent.sh --repair-broker\n"
        );
    }

    #[test]
    fn tarballs_embed_the_pair_and_say_so_in_the_readme_without_revealing_it() {
        let pair = awkward_pair();
        for (os, setup) in [
            (InstallerOs::Linux, "setup-agent.sh"),
            (InstallerOs::Macos, "setup-agent-macos.sh"),
        ] {
            let build = |p: Option<&NatsUserPair>| {
                tar_round_trip(unix_tar_entries(
                    os,
                    "0.45.4-x",
                    b"bin\0install-broker-from\0".to_vec(),
                    "toml".into(),
                    Some("tok"),
                    p,
                    None,
                    EnforcementPlan::Off,
                ))
            };
            let with = build(Some(&pair));
            let sh = String::from_utf8(with["install.sh"].1.clone()).unwrap();
            assert!(sh.contains("export KANADE_NATS_TOKEN='tok'\n"));
            assert!(sh.contains("export KANADE_NATS_USER='svc agent'\n"));
            assert!(sh.contains(&format!("exec ./{setup} --repair-broker\n")));
            let readme = String::from_utf8(with["README.txt"].1.clone()).unwrap();
            assert!(readme.contains("NATS user and password"));
            assert!(!readme.contains("svc agent") && !readme.contains("$pw"));
            assert!(!readme.contains('\r'));

            // No pair → README and install.sh carry no trace of one.
            let without = build(None);
            let sh = String::from_utf8(without["install.sh"].1.clone()).unwrap();
            assert!(!sh.contains("export KANADE_NATS_USER="));
            assert!(!sh.contains("export KANADE_NATS_PASSWORD="));
            let readme = String::from_utf8(without["README.txt"].1.clone()).unwrap();
            assert!(!readme.contains("NATS user"));
            assert!(
                String::from_utf8(with["README.txt"].1.clone())
                    .unwrap()
                    .starts_with(&readme)
            );
        }
    }

    #[test]
    fn windows_readme_note_is_crlf_and_value_free() {
        let note = user_pair_note("\r\n");
        assert!(note.contains("NATS user and password"));
        assert!(note.lines().all(|l| !l.contains('$')));
        assert_eq!(note.matches('\n').count(), note.matches("\r\n").count());
    }

    #[test]
    fn resolve_nats_returns_the_pair_only_when_both_halves_are_usable() {
        let url = "nats://backend:4222";
        let (_, token, pair) = resolve_nats(&pair_settings(Some("u"), Some("p")), url).unwrap();
        assert_eq!(token.as_deref(), Some("tok"));
        assert_eq!(
            pair,
            Some(NatsUserPair {
                user: "u".into(),
                password: "p".into()
            })
        );
        // Half pairs (only reachable via a hand-written KV value) and empty
        // halves embed nothing — never a lone -NatsUser.
        for (u, p) in [
            (Some("u"), None),
            (None, Some("p")),
            (Some(""), Some("p")),
            (Some("u"), Some("")),
            (None, None),
        ] {
            let (_, _, pair) = resolve_nats(&pair_settings(u, p), url).unwrap();
            assert_eq!(pair, None, "{u:?}/{p:?}");
        }
    }

    #[test]
    fn user_pair_debug_hides_the_values() {
        let dbg = format!("{:?}", awkward_pair());
        assert!(!dbg.contains("svc agent") && !dbg.contains("pw"), "{dbg}");
    }
}
