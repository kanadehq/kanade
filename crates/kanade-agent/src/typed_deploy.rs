//! Receiving an approved admin CLI deployment (#1724 / #1725, SPEC
//! §2.13.5.6–7 and §2.13.6). On for a supported root host unless
//! `[typed_deploy] enabled = false`.
//!
//! When it is off — `enabled = false`, a malformed section, an unsupported
//! platform (always on Windows) or a non-root Agent — no [`Gate`] exists and
//! every typed envelope takes the existing path, which refuses it as before:
//! nothing is fetched, written, reported or advertised.
//!
//! When it is on, a payload that names a typed operation inside a
//! `kanade.command.v2` envelope goes through [`crate::command_intake`]:
//!
//! 1. the signature, recipient, expiry and key age are verified with the
//!    command keys held at that moment, whatever this host's enforcement
//!    setting for ordinary commands is. An Agent holding no command key that
//!    verifies typed commands refuses every one of them and records nothing;
//! 2. the carried plan, job and approval (`DeployEvidence`) are re-digested and
//!    bound to `deploy_authorization`; only `deploy_cli` for this host's own
//!    platform (Linux x86_64 / aarch64, macOS arm64) passes, and only while the
//!    plan is valid and names this exact pc_id;
//! 3. the admission ledger records it and claims the plan (one install per
//!    plan per host), queues the **Accepted** report and only then
//!    acknowledges the delivery;
//! 4. one worker runs it, off the command and heartbeat paths: revocation and
//!    kill are watched, the signed command is re-verified at every installer
//!    handoff under the command keys in force then, the package comes from
//!    the deployment artifact store through the Agent's own connection, and
//!    the fixed platform installer is marked `Launching` in the ledger before
//!    it is entered;
//! 5. the terminal result goes through the result outbox, as JSON with a fixed
//!    status and reason code. Only `installed_verified` exits 0.
//!
//! What this host does **not** verify, and the command signature asserts
//! instead: that the plan is approved and not revoked, that the operator was
//! authorized, the per-target preflight and the Backend's single-use ledger.
//! A plan revoked after its command was signed stays executable until the
//! envelope or the plan expires, unless this Agent receives the existing kill
//! signal for the exec or the job's `script_status` revocation first.
//!
//! Only a live production worker and PC-specific receiver advertise support,
//! and only while the current command ring holds a key for typed commands.
//! The installer works in the fixed production roots of the platform
//! (`/usr/local/bin/kanade`, SPEC §2.13.6.4) and only for a root Agent; no
//! path comes from a command, an environment variable, a config key or the
//! plan. A debug build may instead be pointed at a disposable root
//! ([`TEST_ROOT_ENV`]); a release build cannot. Anything else the host does
//! not satisfy keeps it off, with a fixed reason in the log.

// The worker is Unix-only; Windows keeps only the refusal path.
#![cfg_attr(not(unix), allow(dead_code))]

use std::path::PathBuf;
use std::sync::OnceLock;

use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::config::{AgentConfig, TypedDeploySection};
use kanade_shared::wire::{ExecResult, TypedCommand};
use serde_json::json;
use tracing::{error, info, warn};

use crate::admission_ledger::{RecoveredTyped, Ticket};
use crate::native_install::acquire::binding::check_command;

/// `schema` of every typed deployment report (Accepted and terminal).
pub const RESULT_SCHEMA: &str = "kanade.typed_deploy.v1";

/// Debug builds only: run the installer against this disposable root
/// (`<root>/bin` and `<root>/deploy`), which must be a temporary directory.
/// Release builds compile [`test_root`] to `None`.
pub(crate) const TEST_ROOT_ENV: &str = "KANADE_TEST_TYPED_DEPLOY_ROOT";

/// Exit code of every terminal result that is not a verified installation.
pub(crate) const EXIT_NOT_INSTALLED: i32 = 1;

/// Debug builds only: [`finish`] waits for this path to exist before it makes
/// an outcome durable, so a test can hold the terminal report back until a
/// broker outage has begun. Release builds compile [`test_hold`] to `None`.
pub(crate) const TEST_HOLD_ENV: &str = "KANADE_TEST_TYPED_DEPLOY_HOLD";

/// Longest [`finish`] waits for [`TEST_HOLD_ENV`]'s path.
const TEST_HOLD_MAX: std::time::Duration = std::time::Duration::from_secs(120);

fn test_hold() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os(TEST_HOLD_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    } else {
        None
    }
}

fn test_root() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os(TEST_ROOT_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    } else {
        None
    }
}

/// Where the installer works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Root {
    /// A disposable root (see [`TEST_ROOT_ENV`]). Only a debug build can
    /// select one: [`test_root`] is `None` in a release build.
    Disposable(PathBuf),
    /// The fixed production roots of this platform. Nothing configures them.
    Production,
}

/// What typed deployment resolved to at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    pub root: Root,
}

/// Whether this process runs as root, the principal that owns the production
/// roots.
fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Pure startup eligibility. `Ok(None)`: turned off with `enabled = false`.
/// `Err(reason)`: refused, with a fixed reason. Every doubt keeps it off.
/// Without a `disposable` root the fixed production roots are meant, which
/// need a root process. Whether a command key is held is not decided here:
/// the command ring can change while the Agent runs, so acceptance and
/// advertisement each read the current one.
pub(crate) fn eligibility(
    section: &Result<TypedDeploySection, impl std::fmt::Debug>,
    platform_supported: bool,
    disposable: Option<PathBuf>,
    is_root: bool,
) -> Result<Option<Settings>, &'static str> {
    let Ok(section) = section else {
        return Err("invalid_settings");
    };
    if !section.enabled {
        return Ok(None);
    }
    if !platform_supported {
        return Err("unsupported_platform");
    }
    let root = match disposable {
        Some(root) if root.is_absolute() => Root::Disposable(root),
        Some(_) => return Err("absolute_root_required"),
        None if is_root => Root::Production,
        None => return Err("root_required"),
    };
    Ok(Some(Settings { root }))
}

/// The settings for this process, logging why typed deployment stays off.
pub(crate) fn settings(cfg: &AgentConfig) -> Option<Settings> {
    let supported = crate::native_install::acquire::host_target().is_some() && cfg!(unix);
    match eligibility(&cfg.typed_deploy, supported, test_root(), running_as_root()) {
        Ok(Some(settings)) => Some(settings),
        Ok(None) => {
            info!("typed deployment disabled by configuration");
            None
        }
        Err(reason) => {
            warn!(reason, "typed deployment disabled");
            None
        }
    }
}

/// The process-wide intake handle, present only when typed deployment is on.
pub(crate) struct Gate {
    tx: tokio::sync::mpsc::UnboundedSender<Job>,
    /// For arming the existing kill listener at admission (`None` in tests:
    /// local kill only).
    client: Option<async_nats::Client>,
}

static GATE: OnceLock<Gate> = OnceLock::new();

/// `None` means typed deployment is off: callers keep today's refusal.
pub(crate) fn gate() -> Option<&'static Gate> {
    GATE.get().filter(|gate| !gate.tx.is_closed())
}

impl Gate {
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, tokio::sync::mpsc::UnboundedReceiver<Job>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self { tx, client: None }, rx)
    }

    /// Arm the existing kill listener for an admitted deployment now, so a
    /// kill sent while it waits behind another one is latched, not missed.
    pub(crate) async fn arm(&self, exec_id: &str) -> crate::kill::KillSwitch {
        crate::kill::KillSwitch::arm(self.client.as_ref(), Some(exec_id)).await
    }

    pub(crate) fn submit(&self, job: Job) {
        if self.tx.send(job).is_err() {
            // The worker only ends with the process; the ledger still holds
            // the record, so the next start recovers it.
            error!("typed deploy worker is gone; the admitted command waits for the next start");
        }
    }
}

/// One admitted typed deployment, as the ledger holds it.
pub(crate) struct Job {
    pub ticket: Ticket,
    pub payload: Vec<u8>,
    pub headers: kanade_shared::signing::SigHeaders,
    pub job_id: String,
    pub exec_id: String,
    pub plan_digest: String,
    /// Recovered in `Launching`: settle from the installer journal only.
    pub launched: bool,
    /// The kill watch started when the job was queued; started at run time
    /// when absent.
    pub cancel: Option<Cancel>,
}

/// A kill for one admitted deployment, taken only once it is durable.
///
/// While the record is `Pending` the kill is first recorded as its outcome
/// ([`Ticket::cancel_pending`], retried until the ledger takes it), so a
/// restart settles it as cancelled and never runs it. Once the record is
/// `Launching` — the installer may have been entered — nothing is written:
/// the kill reaches the installer's handoff checks as before and the outcome
/// is read from its journal. Dropping it stops the watch.
pub(crate) struct Cancel {
    taken: tokio::sync::watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
    ticket: Ticket,
}

impl Drop for Cancel {
    fn drop(&mut self) {
        self.task.abort();
        self.ticket.forget_kill();
    }
}

impl Cancel {
    pub(crate) fn watch(kill: crate::kill::KillSwitch, job: &Job) -> Self {
        let (tx, taken) = tokio::sync::watch::channel(false);
        let ticket = job.ticket.clone();
        let now = chrono::Utc::now();
        let cancelled = render(job, &Outcome::code("cancelled"), now, now);
        let held = ticket.clone();
        let task = tokio::spawn(async move {
            kill.killed().await;
            // Until the kill is durable, the record may not be launched: a
            // ledger that heals between two attempts here cannot let the
            // worker enter the installer first.
            ticket.note_kill();
            let request_id = ticket.request_id().to_owned();
            let mut pause = std::time::Duration::from_secs(1);
            loop {
                let (t, mut result) = (ticket.clone(), cancelled.clone());
                result.finished_at = chrono::Utc::now();
                match tokio::task::spawn_blocking(move || t.cancel_pending(result)).await {
                    Ok(Ok(true)) => {
                        info!(request_id, "typed deployment cancelled before launch");
                        break;
                    }
                    Ok(Ok(false)) => break,
                    Ok(Err(e)) => {
                        warn!(request_id, error = %e, "kill for a typed deployment not durable yet; retrying")
                    }
                    Err(e) => {
                        warn!(request_id, error = %e, "typed deployment cancel task failed; retrying")
                    }
                }
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(DURABLE_RETRY_MAX);
            }
            tx.send_replace(true);
        });
        Self {
            taken,
            task,
            ticket: held,
        }
    }

    /// Whether a kill has been taken.
    pub(crate) fn is_taken(&self) -> bool {
        *self.taken.borrow()
    }

    /// Resolves once a kill has been taken; never otherwise.
    pub(crate) async fn taken(&self) {
        let mut rx = self.taken.clone();
        if rx.wait_for(|t| *t).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl From<RecoveredTyped> for Job {
    fn from(r: RecoveredTyped) -> Self {
        Self {
            ticket: r.ticket,
            payload: r.payload,
            headers: r.headers,
            job_id: r.job_id,
            exec_id: r.exec_id,
            plan_digest: r.plan_digest,
            launched: r.launched,
            cancel: None,
        }
    }
}

/// The checks the intake runs on a signature-verified typed command before
/// anything is recorded: a `deploy_cli` for this very host's platform, with
/// evidence that binds it and names this pc_id inside the plan's window.
pub(crate) fn precheck(
    command: &TypedCommand,
    pc_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), &'static str> {
    check_command(command, pc_id, now).map_err(|e| e.code())?;
    let host = crate::native_install::acquire::host_target().ok_or("unsupported_platform")?;
    if !host.matches(command.operation.artifact_identity()) {
        return Err("target_mismatch");
    }
    Ok(())
}

/// Terminal classes. Only `InstalledVerified` is a success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    InstalledVerified,
    /// The package was already installed and the CLI was not executed
    /// (`no_op_not_observed`): reported, never counted as a success.
    Unverified,
    Refused,
    Deferred,
    Failed,
    Timeout,
    Cancelled,
    RolledBack,
    Interrupted,
    RecoveryRequired,
}

impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InstalledVerified => "installed_verified",
            Self::Unverified => "unverified",
            Self::Refused => "refused",
            Self::Deferred => "deferred",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::RolledBack => "rolled_back",
            Self::Interrupted => "interrupted",
            Self::RecoveryRequired => "recovery_required",
        }
    }

    /// The one class of a fixed reason code. Every outcome takes its status
    /// from here, so a code never stands for two statuses.
    pub(crate) fn of_code(code: &str) -> Self {
        match code {
            "installed" | "updated" | "adopted" => Self::InstalledVerified,
            "no_op_not_observed" => Self::Unverified,
            "rolled_back" => Self::RolledBack,
            "recovery_required"
            | "staging_cleanup_pending"
            | "staging_conflict"
            | "receipt_corrupt"
            | "journal_corrupt"
            | "inconsistent_state"
            | "disabled_after_launch" => Self::RecoveryRequired,
            "lock_timeout" | "package_fetch_busy" => Self::Deferred,
            "package_timeout" | "start_deadline_passed" => Self::Timeout,
            "cancelled" | "revoked" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            "package_transport"
            | "package_staging"
            | "io_error"
            | "probe_failed"
            | "version_mismatch"
            | "concurrent_modification"
            | "ledger_unavailable" => Self::Failed,
            _ => Self::Refused,
        }
    }
}

/// What one run came to. Carries fixed codes and verified facts only: no
/// error text, paths or signed evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub status: Status,
    pub code: &'static str,
    pub version: Option<String>,
    pub artifact_sha256: Option<ArtifactSha256>,
    pub binary_sha256: Option<String>,
    pub execution: Option<String>,
    pub recovered: bool,
}

impl Outcome {
    pub(crate) fn code(code: &'static str) -> Self {
        Self {
            status: Status::of_code(code),
            code,
            version: None,
            artifact_sha256: None,
            binary_sha256: None,
            execution: None,
            recovered: false,
        }
    }
}

/// The terminal result for `job`, published under the ticket's result id.
pub(crate) fn render(
    job: &Job,
    outcome: &Outcome,
    started_at: chrono::DateTime<chrono::Utc>,
    finished_at: chrono::DateTime<chrono::Utc>,
) -> ExecResult {
    let verified = outcome.status == Status::InstalledVerified;
    ExecResult {
        result_id: job.ticket.result_id().to_owned(),
        request_id: job.ticket.request_id().to_owned(),
        exec_id: Some(job.exec_id.clone()),
        parent_result_id: None,
        pc_id: job.ticket.pc_id().to_owned(),
        exit_code: if verified { 0 } else { EXIT_NOT_INSTALLED },
        skipped: Some(false),
        stdout: json!({
            "schema": RESULT_SCHEMA,
            "status": outcome.status.as_str(),
            "code": outcome.code,
            "installed_verified": verified,
            "plan_digest": job.plan_digest,
            "version": outcome.version,
            "artifact_sha256": outcome.artifact_sha256,
            "binary_sha256": outcome.binary_sha256,
            "execution": outcome.execution,
            "recovered": outcome.recovered,
        })
        .to_string(),
        stderr: if verified {
            String::new()
        } else {
            outcome.code.to_owned()
        },
        started_at,
        finished_at,
        stdout_object: None,
        stderr_object: None,
        manifest_id: Some(job.job_id.clone()),
        collect_object: None,
    }
}

/// Longest pause between attempts to make an outcome durable.
const DURABLE_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Record the outcome durably in the ledger, then report it through the
/// result outbox. Does not return until the ledger holds it: the worker takes
/// no other deployment meanwhile, so the single installer journal is never
/// overwritten before the outcome it proves is durable, and no outcome is
/// reported while the record could still be run again after a restart.
async fn finish(job: &Job, outcome: &Outcome, started_at: chrono::DateTime<chrono::Utc>) {
    if let Some(hold) = test_hold() {
        info!(
            request_id = job.ticket.request_id(),
            "typed deployment outcome held"
        );
        let deadline = std::time::Instant::now() + TEST_HOLD_MAX;
        while !hold.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    let result = render(job, outcome, started_at, chrono::Utc::now());
    let request_id = job.ticket.request_id().to_owned();
    let mut pause = std::time::Duration::from_secs(1);
    loop {
        let ticket = job.ticket.clone();
        let attempt = result.clone();
        match tokio::task::spawn_blocking(move || ticket.finish_durable(attempt)).await {
            Ok(Ok(())) => {
                info!(
                    request_id,
                    status = outcome.status.as_str(),
                    code = outcome.code,
                    "typed deployment finished"
                );
                return;
            }
            Ok(Err(e)) => {
                warn!(request_id, error = %e, "typed deployment outcome not durable yet; retrying")
            }
            Err(e) => {
                warn!(request_id, error = %e, "typed deployment finish task failed; retrying")
            }
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(DURABLE_RETRY_MAX);
    }
}

/// With typed deployment off, settle typed records a previous run left without an
/// outcome. A pending one never ran (`typed_deploy_disabled`, refused); a
/// launching one may have been entered and cannot be read back without the
/// installer, so it needs an operator (`disabled_after_launch`).
pub(crate) fn settle_disabled(recovered: Vec<RecoveredTyped>) {
    for r in recovered {
        let job = Job::from(r);
        let outcome = Outcome::code(if job.launched {
            "disabled_after_launch"
        } else {
            "typed_deploy_disabled"
        });
        let now = chrono::Utc::now();
        if let Err(e) = job.ticket.finish_durable(render(&job, &outcome, now, now)) {
            warn!(error = %e, "typed deployment record not settled; retried at the next start");
        }
    }
}

#[cfg(unix)]
pub(crate) use worker::{ProductionGrant, start};

#[cfg(unix)]
mod worker {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::Utc;
    use tracing::{info, warn};

    use super::*;
    use crate::admission_ledger::LedgerError;
    use crate::command_verify::Verifier;
    use crate::deploy_handlers::{Part, Readiness};
    use crate::native_install::acquire::binding::{
        BindingError, CommandKeys, SignedDeployment, verify_command,
    };
    use crate::native_install::acquire::source::PackageSource;
    use crate::native_install::acquire::source::nats::NatsSource;
    use crate::native_install::acquire::{self, Local};
    use crate::native_install::fs::Owner;
    use crate::native_install::model::{
        ExecContext, HostInfo, InstallError, InstallOutcome, Roots,
    };
    use crate::native_install::txn::{Installer, Resolved};

    /// Permission to work in the fixed production roots. Its field is private
    /// to this module, so only the worker can make one; the installer's
    /// offline and test entry points never accept production roots.
    pub(crate) struct ProductionGrant(());

    /// How often a running deployment re-reads the job's revocation flag.
    const REVOCATION_POLL: Duration = Duration::from_secs(2);

    /// Everything one run needs from this host.
    pub(crate) struct Ctx<'a> {
        pub pc_id: &'a str,
        pub keys: &'a dyn CommandKeys,
        pub installer: &'a Installer,
        pub host: &'a HostInfo,
        pub stage_dir: &'a Path,
    }

    struct Env {
        pc_id: String,
        client: async_nats::Client,
        verifier: Arc<Verifier>,
        installer: Installer,
        host: HostInfo,
        stage_dir: PathBuf,
    }

    /// Start the worker and hand it the deployments a previous run left
    /// without an outcome. Installs the [`Gate`] only once the worker exists.
    pub(crate) fn start(
        settings: Settings,
        client: async_nats::Client,
        pc_id: String,
        verifier: Arc<Verifier>,
        data_dir: &Path,
        recovered: Vec<RecoveredTyped>,
        readiness: Readiness,
    ) {
        let readiness = match &settings.root {
            Root::Disposable(_) => None,
            Root::Production => Some(readiness),
        };
        let stage_dir = match prepare_stage_dir(data_dir) {
            Ok(dir) => dir,
            Err(StageDirError { step, path, error }) => {
                warn!(
                    reason = "stage_dir",
                    step,
                    path = %path.display(),
                    %error,
                    "typed deployment disabled"
                );
                settle_disabled(recovered);
                return;
            }
        };
        let (installer, scope) = match &settings.root {
            Root::Disposable(root) => (
                Installer::for_host(Roots {
                    install_dir: root.join("bin"),
                    deploy_dir: root.join("deploy"),
                    owner: Owner::current(),
                }),
                "disposable root",
            ),
            Root::Production => (
                Installer::for_production(&ProductionGrant(())),
                "production roots",
            ),
        };
        let Some(installer) = installer else {
            warn!(reason = "unsupported_platform", "typed deployment disabled");
            settle_disabled(recovered);
            return;
        };
        let env = Arc::new(Env {
            pc_id,
            client,
            verifier,
            installer,
            host: HostInfo {
                os_version: host_os_version(),
                capabilities: vec![],
            },
            stage_dir,
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let installed = Gate {
            tx,
            client: Some(env.client.clone()),
        };
        if GATE.set(installed).is_err() {
            warn!("typed deployment gate already installed");
            return;
        }
        info!("typed deployment enabled (admin CLI, {scope})");
        tokio::spawn(async move {
            let _working = readiness.map(|state| Part::Worker.activate(state));
            // Recovered work first (settled `Launching` before any `Pending`,
            // as the ledger orders it), each with its kill listener armed
            // before the first one runs. One deployment at a time: the
            // installer journal is single.
            let gate = gate().expect("installed above");
            let mut queued = Vec::with_capacity(recovered.len());
            for r in recovered {
                let mut job = Job::from(r);
                if !job.launched {
                    let kill = gate.arm(&job.exec_id).await;
                    job.cancel = Some(Cancel::watch(kill, &job));
                }
                queued.push(job);
            }
            for job in queued {
                run_one(&env, job).await;
            }
            while let Some(job) = rx.recv().await {
                run_one(&env, job).await;
            }
        });
    }

    /// The host version a package's `min_os_version` is compared with: the
    /// macOS product version, or the Linux kernel release, reduced to the
    /// manifest's dotted-digits syntax (`6.8.0-45-generic` → `6.8.0`).
    /// Unknown reads as `0`.
    fn host_os_version() -> String {
        let raw = if cfg!(target_os = "macos") {
            sysinfo::System::os_version()
        } else {
            sysinfo::System::kernel_version()
        };
        numeric_version(raw.as_deref().unwrap_or_default())
    }

    pub(crate) fn numeric_version(raw: &str) -> String {
        let prefix: String = raw
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let parts: Vec<&str> = prefix
            .split('.')
            .take_while(|p| (1..=9).contains(&p.len()))
            .take(4)
            .collect();
        if parts.is_empty() {
            "0".into()
        } else {
            parts.join(".")
        }
    }

    /// Which step of preparing the staging directory failed, on which path.
    #[derive(Debug)]
    pub(crate) struct StageDirError {
        pub step: &'static str,
        pub path: PathBuf,
        pub error: std::io::Error,
    }

    /// Create the Agent's own download staging directory (`0700`) below
    /// `data_dir` and return its real path. The package source opens it
    /// without following a link in any component, and the documented macOS
    /// data dir `/var/lib/kanade-agent` is reached through the
    /// `/var -> private/var` link. Resolving it once here, after the last
    /// component is confirmed to be a real directory, keeps every later
    /// no-follow check whole.
    pub(crate) fn prepare_stage_dir(data_dir: &Path) -> Result<PathBuf, StageDirError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let path = data_dir.join("typed-deploy");
        let failed = |step, error| StageDirError {
            step,
            path: path.clone(),
            error,
        };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .map_err(|e| failed("create", e))?;
        let md = std::fs::symlink_metadata(&path).map_err(|e| failed("stat", e))?;
        if !md.is_dir() {
            return Err(failed(
                "stat",
                std::io::Error::other("not a directory (a symbolic link or another file type)"),
            ));
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| failed("chmod", e))?;
        std::fs::canonicalize(&path).map_err(|e| failed("resolve", e))
    }

    async fn run_one(env: &Arc<Env>, mut job: Job) {
        let started = Utc::now();
        let outcome = if job.launched {
            let env = env.clone();
            let (exec, digest) = (exec_of(&job), job.plan_digest.clone());
            let (payload, headers) = (job.payload.clone(), job.headers.clone());
            tokio::task::spawn_blocking(move || {
                let reverify = || {
                    reverify_recorded(
                        env.verifier.as_ref(),
                        &env.pc_id,
                        &payload,
                        &headers,
                        &exec,
                        &digest,
                    )
                };
                resolve(&env.installer, &exec, &digest, reverify)
            })
            .await
            .unwrap_or_else(|_| Outcome::code("recovery_required"))
        } else {
            let cancel = match job.cancel.take() {
                Some(cancel) => cancel,
                None => {
                    let kill =
                        crate::kill::KillSwitch::arm(Some(&env.client), Some(&job.exec_id)).await;
                    Cancel::watch(kill, &job)
                }
            };
            run_live(env, &job, cancel).await
        };
        finish(&job, &outcome, started).await;
    }

    fn exec_of(job: &Job) -> ExecContext {
        ExecContext {
            job_id: job.job_id.clone(),
            exec_id: job.exec_id.clone(),
        }
    }

    async fn revoked(store: Option<&async_nats::jetstream::kv::Store>, job_id: &str) -> bool {
        match store {
            Some(s) => matches!(
                s.get(job_id).await,
                Ok(Some(v)) if v.as_ref() == kanade_shared::kv::SCRIPT_STATUS_REVOKED.as_bytes()
            ),
            None => false,
        }
    }

    async fn run_live(env: &Arc<Env>, job: &Job, cancel: Cancel) -> Outcome {
        // A kill taken while the job waited in the queue ends it here; its
        // outcome is already durable.
        if cancel.is_taken() {
            return Outcome::code("cancelled");
        }
        let status = async_nats::jetstream::new(env.client.clone())
            .get_key_value(kanade_shared::kv::BUCKET_SCRIPT_STATUS)
            .await
            .ok();
        // Kill and revocation both end the run before the installer is
        // entered; once inside, the installer's own handoff checks apply.
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(None::<&'static str>);
        let watcher = {
            let stop_tx = stop_tx.clone();
            let job_id = job.job_id.clone();
            let status = status.clone();
            tokio::spawn(async move {
                let poll = async {
                    loop {
                        tokio::time::sleep(REVOCATION_POLL).await;
                        if revoked(status.as_ref(), &job_id).await {
                            return "revoked";
                        }
                    }
                };
                let why = tokio::select! {
                    () = cancel.taken() => "cancelled",
                    why = poll => why,
                };
                stop_tx.send_replace(Some(why));
            })
        };
        let cancel = async move {
            let _ = stop_rx.wait_for(Option::is_some).await;
        };
        let source = NatsSource::new(env.client.clone());
        let ctx = Ctx {
            pc_id: &env.pc_id,
            keys: env.verifier.as_ref(),
            installer: &env.installer,
            host: &env.host,
            stage_dir: &env.stage_dir,
        };
        let revoked_now = revoked(status.as_ref(), &job.job_id);
        let mut outcome = execute(&ctx, job, &source, revoked_now, cancel, Utc::now).await;
        watcher.abort();
        if outcome.code == "cancelled"
            && let Some(why) = *stop_tx.borrow()
        {
            outcome = Outcome::code(why);
        }
        outcome
    }

    /// One live run against `source`, with the wall clock injected. A job
    /// whose `script_status` reads revoked ends `revoked` (cancelled) before
    /// anything is opened or fetched. The ledger moves to `Launching` only
    /// once the package is fetched, right before the installer is entered: a
    /// crash before that re-runs the deployment from the recorded bytes, one
    /// after it never does.
    pub(crate) async fn execute(
        ctx: &Ctx<'_>,
        job: &Job,
        source: &impl PackageSource,
        revoked: impl Future<Output = bool>,
        cancel: impl Future<Output = ()>,
        now: impl Fn() -> chrono::DateTime<Utc>,
    ) -> Outcome {
        if revoked.await {
            return Outcome::code("revoked");
        }
        if let Err(e) = ctx.installer.check_roots() {
            warn!(code = e.code(), error = %e, "typed deployment refused");
            return Outcome::code(e.code());
        }
        let signed =
            match SignedDeployment::open(ctx.keys, ctx.pc_id, &job.payload, &job.headers, now()) {
                Ok(signed) => signed,
                Err(e) => return Outcome::code(e.code()),
            };
        let launch = || {
            job.ticket.mark_launching().map_err(|e| match e {
                LedgerError::KillPending => "cancelled",
                _ => "ledger_unavailable",
            })
        };
        let result = acquire::run(
            &signed,
            source,
            Local {
                stage_dir: ctx.stage_dir,
                installer: ctx.installer,
                host: ctx.host,
                launch: &launch,
            },
            cancel,
            now,
        )
        .await;
        match result {
            Ok(report) => {
                // A no-op never executes the installed CLI, so its version is
                // not observed: it is reported apart and is not a success.
                let mut outcome = Outcome::code(match report.outcome {
                    InstallOutcome::Installed => "installed",
                    InstallOutcome::Updated => "updated",
                    InstallOutcome::Adopted => "adopted",
                    InstallOutcome::NoOp => "no_op_not_observed",
                });
                outcome.version = Some(report.receipt.body.identity.version().as_str().to_owned());
                outcome.artifact_sha256 = Some(report.receipt.body.artifact_sha256);
                outcome.binary_sha256 = Some(report.receipt.body.binary_sha256.into());
                outcome.execution = match &report.execution {
                    crate::native_install::model::ExecutionObservation::VersionObserved {
                        line,
                    } => Some(line.clone()),
                    crate::native_install::model::ExecutionObservation::NotObserved => None,
                };
                outcome.recovered = report.recovered.is_some();
                outcome
            }
            Err(code) => Outcome::code(code),
        }
    }

    /// Re-verify the command a `Launching` record holds with the command keys
    /// held now, before recovery may complete its interrupted transaction. It
    /// is checked as of its own signing time: the transaction began inside
    /// the envelope's and the plan's windows, so only the signature, the key
    /// that made it, the recipient, the bound evidence and the recorded ids
    /// can have stopped holding since.
    pub(crate) fn reverify_recorded(
        keys: &dyn CommandKeys,
        pc_id: &str,
        payload: &[u8],
        headers: &kanade_shared::signing::SigHeaders,
        exec: &ExecContext,
        digest: &str,
    ) -> Result<(), InstallError> {
        let refused = |e: BindingError| InstallError::Approval(e.code().into());
        let signed_at = headers
            .at_ms
            .as_deref()
            .and_then(|at| at.parse::<i64>().ok())
            .and_then(chrono::DateTime::from_timestamp_millis)
            .ok_or_else(|| refused(BindingError::Envelope))?;
        let (command, _) =
            verify_command(keys, pc_id, payload, headers, signed_at).map_err(refused)?;
        if command.id != exec.job_id
            || command.exec_id.as_deref() != Some(exec.exec_id.as_str())
            || String::from(command.deploy_authorization.plan_digest) != digest
        {
            return Err(refused(BindingError::Authorization));
        }
        Ok(())
    }

    /// Settle a deployment that was `Launching` when the Agent stopped. It is
    /// never run again: the installer restores or reads back its journal, and
    /// `reverify` must pass before recovery may complete the transaction.
    pub(crate) fn resolve(
        installer: &Installer,
        exec: &ExecContext,
        digest: &str,
        reverify: impl FnOnce() -> Result<(), InstallError>,
    ) -> Outcome {
        let Ok(digest) = ArtifactSha256::try_from(digest.to_owned()) else {
            return Outcome::code("journal_corrupt");
        };
        let mut outcome = match installer.resolve(exec, &digest, reverify) {
            Ok(Resolved::Committed(receipt)) => {
                let mut o = Outcome::code("installed");
                o.version = Some(receipt.body.identity.version().as_str().to_owned());
                o.artifact_sha256 = Some(receipt.body.artifact_sha256);
                o.binary_sha256 = Some(receipt.body.binary_sha256.into());
                o
            }
            Ok(Resolved::RolledBack) => Outcome::code("rolled_back"),
            Ok(Resolved::NotStarted) => Outcome::code("interrupted"),
            // Whatever stopped the read-back, the outcome is not known. The
            // error's own code is kept only where it already means that.
            Err(e) => {
                let code = e.code();
                warn!(code, error = %e, "typed deployment journal not read back");
                Outcome::code(if Status::of_code(code) == Status::RecoveryRequired {
                    code
                } else {
                    "recovery_required"
                })
            }
        };
        outcome.recovered = true;
        outcome
    }
}

#[cfg(all(test, unix))]
pub(crate) use worker::{
    Ctx, execute, numeric_version, prepare_stage_dir, resolve, reverify_recorded,
};

#[cfg(test)]
mod tests;
