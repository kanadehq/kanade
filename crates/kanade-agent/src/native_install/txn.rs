//! The install transaction: lock, evaluate, stage, back up, atomically swap,
//! verify, commit — with every intent persisted in a journal first and a
//! deterministic recovery for each phase a crash can leave behind.
//!
//! Layout (all private, owned by the installer principal):
//!
//! ```text
//! <install_dir>/kanade                      the CLI (0755)
//! <install_dir>/.kanade-deploy-staging/     0700, same filesystem as the CLI
//! <deploy_dir>/cli.receipt.json             receipt (0600)
//! <deploy_dir>/cli.journal.json             transaction journal (0600)
//! <deploy_dir>/cli.install.lock             cross-process lock (0600)
//! <deploy_dir>/backup/{kanade.prev,cli.receipt.prev.json}
//! ```
//!
//! A binary and a receipt in different directories cannot be replaced by one
//! atomic operation. The guarantee here is therefore: the binary replacement
//! is atomic and never leaves the install path empty; a verified copy of the
//! previous binary and receipt is on stable storage before it happens; and a
//! journal written before each step lets a restart tell exactly which of the
//! possible states it is looking at.

use std::path::PathBuf;
use std::time::Duration;

use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::publisher_trust::{
    AcquisitionTrust, PublisherTrustStore, SystemClock, WallClock,
};

use super::admit::{
    InstallInputs, VerifiedPackage, acquired_error, admit_inputs, offline_error, verify_for_target,
};
use super::archive::MAX_STREAM_BYTES;
use super::fs::{Dir, FileLock, Kind, Owner, RenameMode, Stat};
use super::macho;
use super::model::*;
use super::probe::{VersionProbe, expected_line};
use super::production::{self, Layout, Which};

mod linux;
use linux::CreatedStaging;

pub const LOCK_NAME: &str = "cli.install.lock";
pub const RECEIPT_NAME: &str = "cli.receipt.json";
pub const JOURNAL_NAME: &str = "cli.journal.json";
pub const STAGING_DIR: &str = ".kanade-deploy-staging";
pub const BACKUP_DIR: &str = "backup";
const RECEIPT_TMP: &str = "cli.receipt.json.tmp";
const JOURNAL_TMP: &str = "cli.journal.json.tmp";
const STAGED: &str = "kanade.new";
const RESTORE: &str = "kanade.restore";
const DISCARD: &str = "kanade.discard";
const BACKUP_BIN: &str = "kanade.prev";
const BACKUP_RECEIPT: &str = "cli.receipt.prev.json";
/// Default bounded wait for another installer.
pub const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(30);

/// Verify signed evidence before reading trust, then check the live deadlines
/// and cancellation once more at the journal boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandoffCheck {
    BeforeTrust,
    AfterTrust,
}

struct AcquiredHandoff<'a> {
    trust: &'a AcquisitionTrust<'a>,
    guard: &'a mut dyn FnMut(HandoffCheck) -> R<()>,
}

/// A point where a test harness may inject a failure or a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Point {
    /// Immediately before the journal is written for this phase.
    BeforePhase(Phase),
    /// Immediately after the journal for this phase is durable.
    AfterPhase(Phase),
    AfterJournalRename(Phase),
    AfterStageCreate(&'static str),
    PartialStageWrite(&'static str),
    UnlinkStaging(&'static str),
    SyncStagingCleanup(&'static str),
    StageWrite,
    BackupWrite,
    Swap,
    SwapBack,
    ReceiptWrite,
    AfterReceiptSwap,
    RestoreWrite,
    RestoreSwap,
    AfterRestoreSwap,
    RestoreReceipt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Pass,
    /// Fail the step with this OS error (e.g. `ENOSPC`).
    Errno(i32),
    /// Stop dead, as if the process had been killed: no cleanup, no rollback.
    Crash,
}

/// Fault-injection seam; production uses [`NoFaults`].
pub trait Faults: Send + Sync {
    fn at(&self, point: Point) -> Fault;
}

pub struct NoFaults;
impl Faults for NoFaults {
    fn at(&self, _: Point) -> Fault {
        Fault::Pass
    }
}

type R<T> = Result<T, InstallError>;

fn io_err(step: &str, e: std::io::Error) -> InstallError {
    InstallError::io(step, e)
}

fn digest(b: &[u8]) -> ArtifactSha256 {
    ArtifactSha256::of(b)
}

/// Which roots an installer may open.
enum Policy {
    /// Caller-supplied roots, refused unless they are temporary directories:
    /// the offline and test entry points.
    Offline,
    /// The fixed production roots. Only [`Installer::for_production`] makes
    /// one, and it needs a [`crate::typed_deploy::ProductionGrant`].
    Production(Layout),
}

/// The locks one transaction holds, released in the reverse of the order they
/// were taken: the legacy per-state lock first, then the runtime lock.
struct Locks {
    _legacy: FileLock,
    _runtime: Option<FileLock>,
}

pub struct Installer {
    target: CliTarget,
    policy: Policy,
    roots: Roots,
    probe: Box<dyn VersionProbe>,
    faults: Box<dyn Faults>,
    lock_wait: Duration,
    clock: Box<dyn WallClock>,
}

/// Open directories for one run.
struct Ctx<'a> {
    install: Dir,
    deploy: &'a Dir,
    staging: Dir,
    backup: Dir,
    owner: Owner,
}

/// What [`Installer::resolve`] read back for one earlier transaction.
#[derive(Debug)]
pub(crate) enum Resolved {
    /// Committed, and the live receipt and executable match the journal.
    Committed(Box<Receipt>),
    /// The install path was changed and has been restored.
    RolledBack,
    /// Nothing of this transaction reached the install path.
    NotStarted,
}

#[derive(Debug)]
enum Exe {
    Missing,
    Present {
        stat: Stat,
        bytes: Vec<u8>,
        sha: ArtifactSha256,
    },
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum RcptState {
    Missing,
    Valid { receipt: Receipt, raw: Vec<u8> },
    Corrupt(String),
}

#[allow(clippy::large_enum_variant)]
enum Plan {
    NoOp(Receipt),
    Go {
        kind: InstallKind,
        existing: Option<(Stat, Vec<u8>, ArtifactSha256)>,
        receipt_raw: Option<Vec<u8>>,
        adopted_from: Option<ExistingObservation>,
    },
}

impl Installer {
    pub fn new(roots: Roots, probe: Box<dyn VersionProbe>) -> Self {
        Self::for_target(roots, probe, CliTarget::MacosArm64)
    }

    pub(super) fn for_target(
        roots: Roots,
        probe: Box<dyn VersionProbe>,
        target: CliTarget,
    ) -> Self {
        Self {
            target,
            policy: Policy::Offline,
            roots,
            probe,
            faults: Box::new(NoFaults),
            lock_wait: DEFAULT_LOCK_WAIT,
            clock: Box::new(SystemClock::new()),
        }
    }

    /// The fixed installer for this host's CLI platform, executing the real
    /// bounded `--version` probe. `None` on any other platform.
    pub(crate) fn for_host(roots: Roots) -> Option<Self> {
        let target = super::acquire::host_target()?;
        Some(Self::for_target(
            roots,
            Box::new(super::probe::RealProbe::default()),
            target,
        ))
    }

    /// The fixed installer for this host, working in the fixed production
    /// roots. Only the typed deployment worker holds the grant it takes.
    pub(crate) fn for_production(_: &crate::typed_deploy::ProductionGrant) -> Option<Self> {
        let target = super::acquire::host_target()?;
        let layout = Layout::host();
        let roots = Roots {
            install_dir: PRODUCTION_INSTALL_DIR.into(),
            deploy_dir: if target.is_linux() {
                LINUX_DEPLOY_DIR
            } else {
                PRODUCTION_DEPLOY_DIR
            }
            .into(),
            owner: layout.owner(),
        };
        let mut installer =
            Self::for_target(roots, Box::new(super::probe::RealProbe::default()), target);
        installer.policy = Policy::Production(layout);
        Some(installer)
    }

    /// The production policy over a temporary layout, for tests.
    #[cfg(test)]
    pub(super) fn for_layout(
        layout: Layout,
        roots: Roots,
        probe: Box<dyn VersionProbe>,
        target: CliTarget,
    ) -> Self {
        let mut installer = Self::for_target(roots, probe, target);
        installer.policy = Policy::Production(layout);
        installer
    }

    pub fn with_clock(mut self, clock: Box<dyn WallClock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    pub fn with_faults(mut self, faults: Box<dyn Faults>) -> Self {
        self.faults = faults;
        self
    }

    fn hit(&self, p: Point) -> R<()> {
        match self.faults.at(p) {
            Fault::Pass => Ok(()),
            Fault::Errno(e) => Err(io_err(
                &format!("{p:?}"),
                std::io::Error::from_raw_os_error(e),
            )),
            Fault::Crash => Err(InstallError::Interrupted),
        }
    }

    fn install_path(&self) -> PathBuf {
        self.roots.install_dir.join(INSTALL_NAME)
    }

    fn staged_path(&self, name: &str) -> PathBuf {
        self.roots.install_dir.join(STAGING_DIR).join(name)
    }

    /// Install, update, adopt, or confirm the CLI. See the module docs for
    /// the guarantees; the returned error's [`InstallError::class`] says
    /// whether anything was changed and whether an operator is needed.
    pub fn install(
        &self,
        store: &PublisherTrustStore,
        inputs: &InstallInputs<'_>,
        approval: &Approval,
        exec: &ExecContext,
    ) -> R<InstallReport> {
        let pkg = self.prepare(store, inputs, exec, offline_error)?;
        self.install_verified(store, inputs, pkg, approval, exec, None)
    }

    /// Handoff of completed acquisition bytes. The guard checks cancellation
    /// and deadlines, including after lock wait and before journal recovery.
    pub(crate) fn install_acquired(
        &self,
        trust: &AcquisitionTrust<'_>,
        inputs: &InstallInputs<'_>,
        approval: &Approval,
        exec: &ExecContext,
        mut guard: impl FnMut(HandoffCheck) -> R<()>,
    ) -> R<InstallReport> {
        let store = trust.store();
        let pkg = self.prepare(store, inputs, exec, acquired_error)?;
        let handoff = AcquiredHandoff {
            trust,
            guard: &mut guard,
        };
        self.install_verified(store, inputs, pkg, approval, exec, Some(handoff))
    }

    fn prepare(
        &self,
        store: &PublisherTrustStore,
        inputs: &InstallInputs<'_>,
        exec: &ExecContext,
        admission_error: fn(kanade_shared::package_admission::AdmissionError) -> InstallError,
    ) -> R<VerifiedPackage> {
        self.validate_roots()?;
        exec.validate()?;
        verify_for_target(store, inputs, self.target, admission_error)
    }

    fn install_verified(
        &self,
        store: &PublisherTrustStore,
        inputs: &InstallInputs<'_>,
        mut pkg: VerifiedPackage,
        approval: &Approval,
        exec: &ExecContext,
        mut handoff: Option<AcquiredHandoff<'_>>,
    ) -> R<InstallReport> {
        let admission_error = if handoff.is_some() {
            acquired_error
        } else {
            offline_error
        };
        // Read current trust after verifying signed evidence, which can run
        // long enough for a trust update to land.
        let mut check_handoff = |pkg: &VerifiedPackage| -> R<()> {
            if let Some(handoff) = handoff.as_mut() {
                (handoff.guard)(HandoffCheck::BeforeTrust)?;
                handoff
                    .trust
                    .authorize(pkg.admitted.publisher().as_str())
                    .map_err(|e| InstallError::ManagedTrust(e.into()))?;
            }
            Ok(())
        };
        check_handoff(&pkg)?;
        approval.validate(inputs.operation, exec, self.clock.unix_now() as i64)?;
        check_adoption_flag(&pkg, approval)?;
        let deploy = self
            .open_deploy(Some(0o700))
            .map_err(|e| dir_error("deploy directory", e))?;
        let _lock = self.lock(&deploy)?;
        // Trust and admission are re-evaluated while holding the lock, so a
        // revocation that landed while we waited is honoured.
        // The authenticated input slices are immutable; there is no need to
        // decompress and parse the same archive a second time.
        pkg.admitted = admit_inputs(store, inputs, self.target, admission_error)?.1;
        approval.validate(inputs.operation, exec, self.clock.unix_now() as i64)?;
        check_handoff(&pkg)?;
        enum Dirs<'a> {
            Live(Dir),
            All(Ctx<'a>),
        }

        // Trust storage can block. Honour cancellation or a deadline that
        // passed there, without repeating signed-evidence verification.
        if let Some(handoff) = handoff.as_mut() {
            (handoff.guard)(HandoffCheck::AfterTrust)?;
        }
        let journal = self.read_journal(&deploy)?;
        let (recovered, cleanup, plan, dirs) = if self.target.is_linux() {
            let orphaned = journal.is_none();
            let (recovered, cleanup) = self.recover_linux_locked(&deploy, journal)?;
            let install = self.open_install(Some(0o755))?;
            let plan = self.plan(&install, &deploy, &pkg, approval)?;
            let cleanup = if orphaned {
                self.check_linux_orphans(&install, &deploy)
            } else {
                cleanup
            };
            (recovered, cleanup, plan, Dirs::Live(install))
        } else {
            let ctx = self.open_ctx(&deploy, true)?;
            let recovered = self.recover(&ctx, journal)?;
            self.clean_staging(&ctx)?;
            let plan = self.plan(&ctx.install, &deploy, &pkg, approval)?;
            (recovered, Ok(()), plan, Dirs::All(ctx))
        };
        match plan {
            Plan::NoOp(receipt) => Ok(InstallReport {
                outcome: InstallOutcome::NoOp,
                receipt,
                execution: ExecutionObservation::NotObserved,
                recovered,
                staging_cleanup: cleanup.err().map(|e| e.to_string()),
            }),
            Plan::Go {
                kind,
                existing,
                receipt_raw,
                adopted_from,
            } => {
                cleanup?;
                let ctx = match dirs {
                    Dirs::All(ctx) => ctx,
                    Dirs::Live(install) => self.open_work_dirs(install, &deploy, true)?,
                };
                let mut rep = self.run(
                    &ctx,
                    &pkg,
                    approval,
                    exec,
                    kind,
                    existing,
                    receipt_raw,
                    adopted_from,
                )?;
                rep.recovered = recovered;
                Ok(rep)
            }
        }
    }

    /// No journal is visible at all. A journal is written before the install
    /// path is touched and never removed, so an empty install path proves
    /// this run changed nothing. An executable there cannot be told apart
    /// from one this run installed before its state became invisible (a
    /// state volume not mounted after a restart, say): that is not provable,
    /// so it is not reported as never started.
    fn no_journal_at_all(&self) -> R<Resolved> {
        let install = match self.open_install_dir(None) {
            Ok(install) => install,
            // No install directory: nothing can have been installed in it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Resolved::NotStarted),
            Err(e) => return Err(install_dir_error(e)),
        };
        self.check_install_dir(&install)?;
        match install
            .stat(INSTALL_NAME)
            .map_err(|e| io_err("stat cli", e))?
        {
            None => Ok(Resolved::NotStarted),
            Some(_) => Err(InstallError::RecoveryRequired(
                "no installer journal is visible while the install path holds an executable; \
                 whether this run changed it cannot be proven"
                    .into(),
            )),
        }
    }

    /// Refuse roots this installer will not touch, before anything is fetched.
    pub(crate) fn check_roots(&self) -> R<()> {
        self.validate_roots()
    }

    /// After a restart, settle what became of the transaction a durable
    /// "launching" record names, without accepting new input or retrying it.
    /// Holds the installer lock. An interrupted transaction is first taken
    /// through the installer's own journal recovery (Linux only ever restores
    /// the previous pair; macOS completes or restores as at the next install),
    /// then the outcome is read back from the journal **and** the live
    /// receipt and executable. Only a committed journal whose receipt and
    /// executable still match it counts as installed.
    pub(crate) fn resolve(&self, exec: &ExecContext, plan_digest: &ArtifactSha256) -> R<Resolved> {
        self.validate_roots()?;
        let deploy = match self.open_deploy(None) {
            Ok(deploy) => deploy,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.no_journal_at_all(),
            Err(e) => return Err(dir_error("deploy directory", e)),
        };
        let _lock = self.lock(&deploy)?;
        let ours = |j: &JournalBody| {
            j.job_id == exec.job_id
                && j.exec_id == exec.exec_id
                && j.new_receipt.plan_digest == *plan_digest
        };
        let journal = self.read_journal(&deploy)?;
        // Another (earlier) transaction's journal: this run never wrote one,
        // so nothing it did reached the install path.
        let Some(journal) = journal else {
            return self.no_journal_at_all();
        };
        if !ours(&journal) {
            return Ok(Resolved::NotStarted);
        }
        let journal = Some(journal);
        if self.target.is_linux() {
            // Staging cleanup is reported by the next install, not here.
            let _ = self.recover_linux_locked(&deploy, journal)?;
        } else {
            let ctx = self
                .open_ctx(&deploy, false)
                .map_err(|e| InstallError::RecoveryRequired(e.to_string()))?;
            self.recover(&ctx, journal)?;
        }
        let j = self
            .read_journal(&deploy)?
            .filter(ours)
            .ok_or_else(|| InstallError::RecoveryRequired("journal changed".into()))?;
        match j.phase {
            Phase::Committed => {
                let install = self.open_install(None)?;
                let live = match (self.read_exe(&install)?, self.read_receipt(&deploy)?) {
                    (Exe::Present { sha, stat, .. }, RcptState::Valid { receipt, .. })
                        if receipt.body == j.new_receipt
                            && sha == receipt.body.binary_sha256
                            && stat.mode == receipt.body.mode =>
                    {
                        Some(Box::new(receipt))
                    }
                    _ => None,
                };
                live.map(Resolved::Committed).ok_or_else(|| {
                    InstallError::RecoveryRequired(
                        "the live pair no longer matches the committed journal".into(),
                    )
                })
            }
            Phase::RolledBack => Ok(Resolved::RolledBack),
            Phase::Abandoned => Ok(Resolved::NotStarted),
            _ => Err(InstallError::RecoveryRequired(
                "the transaction is not terminal after recovery".into(),
            )),
        }
    }

    fn validate_roots(&self) -> R<()> {
        if let Policy::Production(layout) = &self.policy {
            return layout.require_privilege().map_err(InstallError::from);
        }
        if [&self.roots.install_dir, &self.roots.deploy_dir]
            .into_iter()
            .any(|path| {
                [
                    PRODUCTION_INSTALL_DIR,
                    PRODUCTION_DEPLOY_DIR,
                    LINUX_DEPLOY_DIR,
                ]
                .iter()
                .any(|production| path.starts_with(production))
            })
        {
            return Err(InstallError::UnsafeRoot(
                "the offline installer does not accept production CLI roots".into(),
            ));
        }
        self.roots.validate_offline()
    }

    /// For production roots: every directory the transaction holds open is
    /// still what its path names. The staging and backup directories are
    /// checked too: the exchange works through the held handles, so a
    /// directory mounted over one of them would hide the displaced file from
    /// a later recovery, which opens the path afresh.
    fn confirm_roots(&self, ctx: &Ctx) -> R<()> {
        let Policy::Production(layout) = &self.policy else {
            return Ok(());
        };
        layout
            .confirm(Which::Install, &ctx.install)
            .and_then(|()| layout.confirm(Which::State, ctx.deploy))
            .map_err(|e| dir_error("production roots", e))?;
        for (parent, name, held, code) in [
            (
                &ctx.install,
                STAGING_DIR,
                &ctx.staging,
                "unsafe_staging_dir",
            ),
            (ctx.deploy, BACKUP_DIR, &ctx.backup, "unsafe_backup_dir"),
        ] {
            let same = parent
                .open_dir(name, None, ctx.owner)
                .and_then(|now| Ok(now.stat_self()?.same_file(&held.stat_self()?)));
            match same {
                Ok(true) => {}
                Ok(false) => {
                    return Err(InstallError::Refused {
                        code,
                        detail: format!(
                            "the {name} directory was replaced, moved or mounted over since it was opened"
                        ),
                    });
                }
                Err(e) => {
                    return Err(InstallError::Refused {
                        code,
                        detail: format!("the {name} directory cannot be confirmed: {e}"),
                    });
                }
            }
        }
        Ok(())
    }

    fn open_install_dir(&self, create: Option<u32>) -> std::io::Result<Dir> {
        match &self.policy {
            Policy::Production(layout) => layout.open(Which::Install, create.is_some()),
            Policy::Offline => {
                Dir::open_absolute(&self.roots.install_dir, create, self.roots.owner)
            }
        }
    }

    fn open_deploy(&self, create: Option<u32>) -> std::io::Result<Dir> {
        let owner = self.roots.owner;
        if let Policy::Production(layout) = &self.policy {
            return layout.open(Which::State, create.is_some());
        }
        if Owner::current().uid != owner.uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "installer must run as the owner of the install paths",
            ));
        }
        Dir::open_absolute(&self.roots.deploy_dir, create, owner)
    }

    /// Take every lock this transaction needs, always in the same order: the
    /// runtime `deploy.lock` (production only), then the `cli.install.lock`
    /// of the state directory. One deadline bounds the whole wait.
    fn lock(&self, deploy: &Dir) -> R<Locks> {
        let owner = self.roots.owner;
        require_private_dir(deploy, owner, "deploy directory")
            .map_err(|e| self.refine(e, "unsafe_state_dir"))?;
        let deadline = std::time::Instant::now() + self.lock_wait.min(production::MAX_LOCK_WAIT);
        let runtime = match &self.policy {
            Policy::Production(layout) => Some(
                layout
                    .open(Which::Lock, true)
                    .map_err(|e| dir_error("lock directory", e))?,
            ),
            Policy::Offline => None,
        };
        take_locks(runtime.as_ref(), deploy, owner, deadline)
    }

    /// In production an unsafe-root refusal carries its fixed reason.
    fn refine(&self, e: InstallError, code: &'static str) -> InstallError {
        match (&self.policy, e) {
            (Policy::Production(_), InstallError::UnsafeRoot(detail)) => {
                InstallError::Refused { code, detail }
            }
            (_, e) => e,
        }
    }

    fn open_install(&self, create: Option<u32>) -> R<Dir> {
        let install = self.open_install_dir(create).map_err(install_dir_error)?;
        self.check_install_dir(&install)?;
        Ok(install)
    }

    fn check_install_dir(&self, install: &Dir) -> R<()> {
        let st = install
            .stat_self()
            .map_err(|e| io_err("stat install dir", e))?;
        if st.uid != self.roots.owner.uid || st.mode & 0o022 != 0 {
            return Err(InstallError::UnsafeRoot(
                "install directory must be owned by the installer principal and not group/world-writable"
                    .into(),
            ));
        }
        Ok(())
    }

    fn open_ctx<'a>(&self, deploy: &'a Dir, create: bool) -> R<Ctx<'a>> {
        self.open_work_dirs(self.open_install(create.then_some(0o755))?, deploy, create)
    }

    fn open_work_dirs<'a>(&self, install: Dir, deploy: &'a Dir, create: bool) -> R<Ctx<'a>> {
        let owner = self.roots.owner;
        let staging = install
            .open_dir(STAGING_DIR, create.then_some(0o700), owner)
            .map_err(|e| InstallError::UnsafeRoot(format!("staging directory: {e}")))
            .and_then(|d| require_private_dir(&d, owner, "staging directory").map(|()| d))
            .and_then(|d| require_same_filesystem(&install, &d).map(|()| d))
            .map_err(|e| self.refine(e, "unsafe_staging_dir"))?;
        let backup = deploy
            .open_dir(BACKUP_DIR, create.then_some(0o700), owner)
            .map_err(|e| InstallError::UnsafeRoot(format!("backup directory: {e}")))
            .and_then(|d| require_private_dir(&d, owner, "backup directory").map(|()| d))
            .map_err(|e| self.refine(e, "unsafe_backup_dir"))?;
        Ok(Ctx {
            install,
            deploy,
            staging,
            backup,
            owner,
        })
    }

    // ----- observation -----------------------------------------------------

    fn read_exe(&self, install: &Dir) -> R<Exe> {
        let owner = self.roots.owner;
        match install
            .stat(INSTALL_NAME)
            .map_err(|e| io_err("stat cli", e))?
        {
            None => Ok(Exe::Missing),
            Some(s) if s.kind == Kind::Symlink => Err(InstallError::ForeignPath(
                "the install path is a symlink (possibly an externally managed install)".into(),
            )),
            Some(s) if s.kind != Kind::Regular => Err(InstallError::ForeignPath(
                "the install path is not a regular file".into(),
            )),
            Some(s) if s.size > MAX_STREAM_BYTES => Err(InstallError::ForeignPath(
                "the existing executable is larger than any packaged CLI (externally managed)"
                    .into(),
            )),
            Some(_) => {
                let (bytes, stat) = install
                    .read_file(INSTALL_NAME, MAX_STREAM_BYTES)
                    .map_err(|e| io_err("read cli", e))?;
                if stat.nlink != 1 {
                    return Err(InstallError::ForeignPath(
                        "the executable has other hard links".into(),
                    ));
                }
                if stat.uid != owner.uid || stat.gid != owner.gid {
                    return Err(InstallError::ForeignPath(format!(
                        "the executable is owned by {}:{}, not the installer principal",
                        stat.uid, stat.gid
                    )));
                }
                if stat.mode & 0o022 != 0 {
                    return Err(InstallError::ForeignPath(
                        "the executable is group- or world-writable".into(),
                    ));
                }
                let sha = digest(&bytes);
                Ok(Exe::Present { stat, bytes, sha })
            }
        }
    }

    fn read_receipt(&self, deploy: &Dir) -> R<RcptState> {
        let owner = self.roots.owner;
        match deploy
            .stat(RECEIPT_NAME)
            .map_err(|e| io_err("stat receipt", e))?
        {
            None => return Ok(RcptState::Missing),
            Some(s) if s.kind != Kind::Regular => {
                return Ok(RcptState::Corrupt("receipt is not a regular file".into()));
            }
            Some(_) => {}
        }
        let (raw, st) = match deploy.read_file(RECEIPT_NAME, MAX_STATE_FILE_BYTES) {
            Ok(v) => v,
            Err(e) => return Ok(RcptState::Corrupt(format!("unreadable: {e}"))),
        };
        if st.uid != owner.uid
            || st.mode & 0o077 != 0
            || st.nlink != 1
            || (self.target.is_linux() && (st.gid != owner.gid || st.mode != 0o600))
        {
            return Ok(RcptState::Corrupt(
                "receipt is not a private file of the installer principal".into(),
            ));
        }
        match Receipt::parse(&raw) {
            Ok(receipt) => Ok(RcptState::Valid { receipt, raw }),
            Err(m) => Ok(RcptState::Corrupt(m)),
        }
    }

    fn plan(
        &self,
        install: &Dir,
        deploy: &Dir,
        pkg: &VerifiedPackage,
        approval: &Approval,
    ) -> R<Plan> {
        let exe = self.read_exe(install)?;
        let receipt = self.read_receipt(deploy)?;
        match (exe, receipt) {
            (Exe::Missing, RcptState::Missing) => Ok(Plan::Go {
                kind: InstallKind::Fresh,
                existing: None,
                receipt_raw: None,
                adopted_from: None,
            }),
            (Exe::Missing, _) => Err(InstallError::Inconsistent(
                "a receipt exists but the executable is missing; an operator must resolve it"
                    .into(),
            )),
            (Exe::Present { .. }, RcptState::Corrupt(m)) => Err(InstallError::ReceiptCorrupt(m)),
            (Exe::Present { stat, bytes, sha }, RcptState::Missing) => {
                let adoption = match approval.adoption().filter(|_| !self.target.is_linux()) {
                    None => {
                        return Err(InstallError::UnmanagedExisting(Box::new(
                            ExistingObservation {
                                sha256: sha,
                                version: String::new(),
                                uid: stat.uid,
                                gid: stat.gid,
                                mode: stat.mode,
                            },
                        )));
                    }
                    Some(a) => a,
                };
                // Only a structurally valid arm64 CLI is ever executed to
                // learn its version.
                macho::check_arm64_executable(&bytes)
                    .map_err(|e| InstallError::AdoptionMismatch(e.to_string()))?;
                let line = self
                    .probe
                    .version_line(&self.install_path())
                    .map_err(|e| InstallError::AdoptionMismatch(format!("version probe: {e}")))?;
                let version = line.strip_prefix("kanade ").unwrap_or(&line).to_owned();
                let observed = ExistingObservation {
                    sha256: sha,
                    version,
                    uid: stat.uid,
                    gid: stat.gid,
                    mode: stat.mode,
                };
                if &observed != adoption {
                    return Err(InstallError::AdoptionMismatch(
                        "digest, version, ownership or mode differs from the approved observation"
                            .into(),
                    ));
                }
                Ok(Plan::Go {
                    kind: InstallKind::Adopt,
                    existing: Some((stat, bytes, sha)),
                    receipt_raw: None,
                    adopted_from: Some(observed),
                })
            }
            (Exe::Present { stat, bytes, sha }, RcptState::Valid { receipt, raw }) => {
                let b = &receipt.body;
                if b.binary_sha256 != sha
                    || b.mode != stat.mode
                    || b.uid != stat.uid
                    || b.gid != stat.gid
                    || b.install_path != self.install_path().to_string_lossy()
                    || (self.target.is_linux()
                        && (!self.target.matches(&b.identity)
                            || b.origin != Origin::Installed
                            || b.adopted_from.is_some()
                            || b.binary_size_bytes != bytes.len() as u64))
                {
                    return Err(InstallError::Drift(
                        "the installed executable no longer matches its receipt".into(),
                    ));
                }
                if stat.mode != INSTALL_MODE {
                    return Err(InstallError::Drift("the executable mode changed".into()));
                }
                if b.identity == pkg.spec.artifact_identity
                    && b.artifact_sha256 == pkg.spec.artifact_sha256
                    && sha == pkg.binary_sha256
                {
                    return Ok(Plan::NoOp(receipt));
                }
                Ok(Plan::Go {
                    kind: InstallKind::Update,
                    existing: Some((stat, bytes, sha)),
                    receipt_raw: Some(raw),
                    adopted_from: None,
                })
            }
        }
    }

    // ----- journal ---------------------------------------------------------

    fn write_journal(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        let bytes = JournalFile::new(j.clone()).to_bytes();
        ctx.deploy
            .remove_if_exists(JOURNAL_TMP)
            .map_err(|e| io_err("journal", e))?;
        ctx.deploy
            .write_new(JOURNAL_TMP, &bytes, 0o600, ctx.owner)
            .map_err(|e| io_err("journal write", e))?;
        ctx.deploy
            .rename_to(JOURNAL_TMP, ctx.deploy, JOURNAL_NAME, RenameMode::Replace)
            .map_err(|e| io_err("journal commit", e))?;
        if self.target.is_linux() {
            self.hit(Point::AfterJournalRename(j.phase))?;
        }
        ctx.deploy.fsync().map_err(|e| io_err("journal sync", e))
    }

    fn persist(&self, ctx: &Ctx, j: &mut JournalBody, phase: Phase) -> R<()> {
        self.hit(Point::BeforePhase(phase))?;
        j.phase = phase;
        self.write_journal(ctx, j)?;
        self.hit(Point::AfterPhase(phase))
    }

    fn read_journal(&self, deploy: &Dir) -> R<Option<JournalBody>> {
        match deploy
            .stat(JOURNAL_NAME)
            .map_err(|e| io_err("stat journal", e))?
        {
            None => Ok(None),
            Some(s) if s.kind != Kind::Regular => {
                Err(InstallError::JournalCorrupt("not a regular file".into()))
            }
            Some(_) => {
                let (raw, st) = deploy
                    .read_file(JOURNAL_NAME, MAX_STATE_FILE_BYTES)
                    .map_err(|e| InstallError::JournalCorrupt(e.to_string()))?;
                if st.uid != self.roots.owner.uid
                    || st.mode & 0o077 != 0
                    || st.nlink != 1
                    || (self.target.is_linux()
                        && (st.gid != self.roots.owner.gid || st.mode != 0o600))
                {
                    return Err(InstallError::JournalCorrupt(
                        "not a private file of the installer principal".into(),
                    ));
                }
                let j = JournalFile::parse(&raw)
                    .map_err(InstallError::JournalCorrupt)?
                    .body;
                if !self.target.matches(&j.new_receipt.identity)
                    || (self.target.is_linux()
                        && (j.new_receipt.install_path != self.install_path().to_string_lossy()
                            || j.new_receipt.uid != self.roots.owner.uid
                            || j.new_receipt.gid != self.roots.owner.gid
                            || j.kind == InstallKind::Adopt))
                {
                    return Err(InstallError::RecoveryRequired(
                        "journal belongs to a different CLI target or install root; retained"
                            .into(),
                    ));
                }
                Ok(Some(j))
            }
        }
    }

    // ----- the transaction -------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        ctx: &Ctx,
        pkg: &VerifiedPackage,
        approval: &Approval,
        exec: &ExecContext,
        kind: InstallKind,
        existing: Option<(Stat, Vec<u8>, ArtifactSha256)>,
        receipt_raw: Option<Vec<u8>>,
        adopted_from: Option<ExistingObservation>,
    ) -> R<InstallReport> {
        self.confirm_roots(ctx)?;
        if self.target.is_linux() {
            self.check_linux_staging_absent(Some(&ctx.staging), ctx.deploy)?;
        }
        let new_body = ReceiptBody {
            schema: RECEIPT_SCHEMA,
            identity: pkg.spec.artifact_identity.clone(),
            package_id: pkg.spec.package_id.clone(),
            artifact_sha256: pkg.spec.artifact_sha256,
            artifact_size_bytes: pkg.spec.artifact_size_bytes,
            manifest_sha256: pkg.spec.manifest_sha256,
            publisher_key_id: pkg.admitted.publisher().as_str().to_owned(),
            trust_set_id: pkg.admitted.trust_set_id().to_owned(),
            trust_sequence: pkg.admitted.trust_sequence(),
            binary_sha256: pkg.binary_sha256,
            binary_size_bytes: pkg.binary.len() as u64,
            mode: INSTALL_MODE,
            uid: ctx.owner.uid,
            gid: ctx.owner.gid,
            install_path: self.install_path().to_string_lossy().into_owned(),
            origin: if kind == InstallKind::Adopt {
                Origin::Adopted
            } else {
                Origin::Installed
            },
            adopted_from,
            plan_id: approval.plan_id().to_owned(),
            plan_digest: *approval.plan_digest(),
            job_id: exec.job_id.clone(),
            exec_id: exec.exec_id.clone(),
            installed_at_unix: chrono::Utc::now().timestamp(),
        };
        let prev = existing.as_ref().map(|(s, b, sha)| PrevState {
            file_id: Some([s.dev, s.ino]),
            binary_sha256: *sha,
            binary_size_bytes: b.len() as u64,
            mode: s.mode,
            had_receipt: receipt_raw.is_some(),
        });
        let mut j = JournalBody {
            schema: JOURNAL_SCHEMA,
            txn_id: uuid::Uuid::new_v4().to_string(),
            job_id: exec.job_id.clone(),
            exec_id: exec.exec_id.clone(),
            kind,
            phase: Phase::Prepared,
            recovery_attempts: 0,
            new_receipt: new_body.clone(),
            prev,
            linux_swap: None,
            note: None,
        };

        // Before anything on the install path changes, any failure just
        // abandons the attempt.
        let mut created = CreatedStaging::default();
        if let Err(e) = self.run_prepare(
            ctx,
            pkg,
            &mut j,
            existing.as_ref(),
            receipt_raw.as_deref(),
            &mut created,
        ) {
            return Err(self.abandon(ctx, &mut j, created, e));
        }

        // Past this point the install path may have changed.
        let swapped = self.run_swap_and_commit(ctx, pkg, &mut j, existing.as_ref(), &new_body);
        match swapped {
            Ok(rep) => Ok(rep),
            Err(Stop::Pre(e)) => Err(self.abandon(ctx, &mut j, created, e)),
            Err(Stop::Frozen(e)) => Err(e),
            Err(Stop::Crash) => Err(InstallError::Interrupted),
            Err(Stop::Failed(e)) if self.target.is_linux() => {
                match self.rollback_and_clean_linux(ctx, &mut j, false) {
                    Ok(cleanup) => {
                        let cause = match cleanup {
                            Ok(()) => e.to_string(),
                            Err(cleanup) => format!("{e}; {cleanup}"),
                        };
                        Err(InstallError::RolledBack { cause })
                    }
                    Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
                    Err(RollbackStop::Failed(why)) => Err(self.freeze(ctx, &mut j, &why, &e)),
                }
            }
            Err(Stop::Failed(e)) => match self.rollback(ctx, &mut j) {
                Ok(()) => Err(InstallError::RolledBack {
                    cause: e.to_string(),
                }),
                Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
                Err(RollbackStop::Failed(why)) => Err(self.freeze(ctx, &mut j, &why, &e)),
            },
        }
    }

    fn run_prepare(
        &self,
        ctx: &Ctx,
        pkg: &VerifiedPackage,
        j: &mut JournalBody,
        existing: Option<&(Stat, Vec<u8>, ArtifactSha256)>,
        receipt_raw: Option<&[u8]>,
        created: &mut CreatedStaging,
    ) -> R<()> {
        self.persist(ctx, j, Phase::Prepared)?;
        if !self.target.is_linux() {
            self.clean_staging(ctx)?;
        }

        // Stage: write, flush, read back, and ask the staged copy for its version.
        self.hit(Point::StageWrite)?;
        if self.target.is_linux() {
            self.write_linux_stage(
                &ctx.staging,
                STAGED,
                &pkg.binary,
                INSTALL_MODE,
                &mut created.binary,
            )?;
        } else {
            ctx.staging
                .write_new(STAGED, &pkg.binary, INSTALL_MODE, ctx.owner)
                .map_err(|e| io_err("stage executable", e))?;
        }
        ctx.staging.fsync().map_err(|e| io_err("stage sync", e))?;
        let (staged, st) = ctx
            .staging
            .read_file(STAGED, MAX_STREAM_BYTES)
            .map_err(|e| io_err("stage verify", e))?;
        if digest(&staged) != pkg.binary_sha256
            || st.mode != INSTALL_MODE
            || st.uid != ctx.owner.uid
            || st.nlink != 1
        {
            return Err(InstallError::Inconsistent(
                "the staged executable does not match the verified bytes".into(),
            ));
        }
        if self.target.is_linux() {
            self.prepare_linux_swap(ctx, j, st, receipt_raw, &mut created.receipt)?;
        } else {
            self.check_version(&self.staged_path(STAGED), pkg.version())?;
        }
        self.persist(ctx, j, Phase::Staged)?;

        // Back up the previous executable and receipt as a verified pair.
        if let Some((_, bytes, sha)) = existing {
            self.hit(Point::BackupWrite)?;
            self.put_backup(ctx, BACKUP_BIN, bytes)?;
            match receipt_raw {
                Some(raw) => self.put_backup(ctx, BACKUP_RECEIPT, raw)?,
                None => ctx
                    .backup
                    .remove_if_exists(BACKUP_RECEIPT)
                    .map_err(|e| io_err("clear stale receipt backup", e))?,
            }
            ctx.backup.fsync().map_err(|e| io_err("backup sync", e))?;
            let (back, _) = ctx
                .backup
                .read_file(BACKUP_BIN, MAX_STREAM_BYTES)
                .map_err(|e| io_err("backup verify", e))?;
            if digest(&back) != *sha {
                return Err(InstallError::Inconsistent(
                    "backup verification failed".into(),
                ));
            }
            self.persist(ctx, j, Phase::BackedUp)?;
        }
        Ok(())
    }

    fn put_backup(&self, ctx: &Ctx, name: &str, bytes: &[u8]) -> R<()> {
        let tmp = format!("{name}.tmp");
        ctx.backup
            .remove_if_exists(&tmp)
            .map_err(|e| io_err("backup", e))?;
        ctx.backup
            .write_new(&tmp, bytes, 0o600, ctx.owner)
            .map_err(|e| io_err("backup write", e))?;
        ctx.backup
            .rename_to(&tmp, &ctx.backup, name, RenameMode::Replace)
            .map_err(|e| io_err("backup commit", e))
    }

    fn clean_staging(&self, ctx: &Ctx) -> R<()> {
        for name in [STAGED, RESTORE, DISCARD] {
            ctx.staging
                .remove_if_exists(name)
                .map_err(|e| io_err("clean staging", e))?;
        }
        Ok(())
    }

    fn check_version(&self, path: &std::path::Path, version: &str) -> R<()> {
        let line = self.probe.version_line(path).map_err(InstallError::Probe)?;
        let want = expected_line(version);
        if line != want {
            return Err(InstallError::VersionMismatch {
                expected: want,
                found: line,
            });
        }
        Ok(())
    }

    fn run_swap_and_commit(
        &self,
        ctx: &Ctx,
        pkg: &VerifiedPackage,
        j: &mut JournalBody,
        existing: Option<&(Stat, Vec<u8>, ArtifactSha256)>,
        new_body: &ReceiptBody,
    ) -> Result<InstallReport, Stop> {
        let swap_mode = if existing.is_some() {
            RenameMode::Swap
        } else {
            RenameMode::NoReplace
        };
        self.persist(ctx, j, Phase::Swapping).map_err(Stop::pre)?;
        self.hit(Point::Swap).map_err(Stop::pre)?;
        self.confirm_roots(ctx).map_err(Stop::pre)?;
        if self.target.is_linux() {
            self.linux_before_swap(ctx, j)
                .map_err(|e| Stop::Frozen(self.freeze(ctx, j, "swap inputs changed", &e)))?;
        }
        // The rename is atomic: if it fails, nothing changed.
        if let Err(e) = ctx
            .staging
            .rename_to(STAGED, &ctx.install, INSTALL_NAME, swap_mode)
        {
            return Err(Stop::Pre(match e.kind() {
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound => {
                    InstallError::Concurrent(format!(
                        "the install path changed after it was inspected ({e}); left untouched"
                    ))
                }
                _ => io_err("swap executable", e),
            }));
        }

        // What we displaced must be exactly what we inspected; otherwise a
        // third party changed it, and their file goes straight back.
        if let Some((stat, _, sha)) = existing {
            let displaced = ctx.staging.read_file(STAGED, MAX_STREAM_BYTES);
            let ok = matches!(&displaced, Ok((b, s)) if s.same_file(stat) && digest(b) == *sha);
            if !ok {
                j.note = Some("foreign displaced path retained; swap-back required".into());
                for dir in [&ctx.staging, &ctx.install] {
                    dir.fsync().map_err(|e| {
                        Stop::Frozen(self.freeze(
                            ctx,
                            j,
                            "cannot flush foreign displaced path",
                            &io_err("sync swap", e),
                        ))
                    })?;
                }
                self.persist(ctx, j, Phase::SwapBackRequired).map_err(|e| {
                    if matches!(e, InstallError::Interrupted) {
                        Stop::Crash
                    } else {
                        Stop::Frozen(self.freeze(ctx, j, "cannot record swap-back intent", &e))
                    }
                })?;
                self.hit(Point::SwapBack).map_err(|e| {
                    if matches!(e, InstallError::Interrupted) {
                        Stop::Crash
                    } else {
                        Stop::Frozen(self.freeze(ctx, j, "swap-back interrupted", &e))
                    }
                })?;
                let back =
                    ctx.staging
                        .rename_to(STAGED, &ctx.install, INSTALL_NAME, RenameMode::Swap);
                return Err(match back {
                    Ok(()) => {
                        for dir in [&ctx.staging, &ctx.install] {
                            if let Err(e) = dir.fsync() {
                                return Err(Stop::Frozen(self.freeze(
                                    ctx,
                                    j,
                                    "cannot flush completed swap-back",
                                    &io_err("sync swap-back", e),
                                )));
                            }
                        }
                        Stop::Pre(InstallError::Concurrent(
                            "the install path was replaced between inspection and swap; the other party's file was put back".into(),
                        ))
                    }
                    Err(e) => Stop::Frozen(self.freeze(
                        ctx,
                        j,
                        "swap-back failed; foreign path retained",
                        &io_err("swap-back", e),
                    )),
                });
            }
        }
        ctx.install
            .fsync()
            .and_then(|_| ctx.staging.fsync())
            .map_err(|e| Stop::failed(io_err("sync executable swap", e)))?;
        self.persist(ctx, j, Phase::Swapped).map_err(Stop::failed)?;

        let staged_id = j.linux_swap.as_ref().map(|swap| swap.new_binary.id);
        let line = self
            .verify_installed(ctx, pkg, staged_id)
            .map_err(Stop::failed)?;

        self.hit(Point::ReceiptWrite).map_err(Stop::failed)?;
        let receipt = Receipt::new(new_body.clone());
        if self.target.is_linux() {
            self.linux_commit_receipt(ctx, j).map_err(Stop::failed)?;
        } else {
            self.write_receipt(ctx, &receipt).map_err(Stop::failed)?;
        }
        match self.read_receipt(ctx.deploy).map_err(Stop::failed)? {
            RcptState::Valid { receipt: back, .. } if back == receipt => {}
            _ => {
                return Err(Stop::Failed(InstallError::Inconsistent(
                    "receipt read-back differs from what was written".into(),
                )));
            }
        }
        self.persist(ctx, j, Phase::ReceiptWritten)
            .map_err(Stop::failed)?;
        self.persist(ctx, j, Phase::Committed)
            .map_err(Stop::failed)?;
        let staging_cleanup = if self.target.is_linux() {
            match self.clean_linux_terminal(Some(&ctx.staging), ctx.deploy, j) {
                Err(InstallError::Interrupted) => return Err(Stop::Crash),
                result => result.err().map(|e| e.to_string()),
            }
        } else {
            let _ = self.clean_staging(ctx);
            None
        };
        Ok(InstallReport {
            outcome: match j.kind {
                InstallKind::Fresh => InstallOutcome::Installed,
                InstallKind::Update => InstallOutcome::Updated,
                InstallKind::Adopt => InstallOutcome::Adopted,
            },
            receipt,
            execution: ExecutionObservation::VersionObserved { line },
            recovered: None,
            staging_cleanup,
        })
    }

    fn write_receipt(&self, ctx: &Ctx, r: &Receipt) -> R<()> {
        ctx.deploy
            .remove_if_exists(RECEIPT_TMP)
            .map_err(|e| io_err("receipt", e))?;
        ctx.deploy
            .write_new(RECEIPT_TMP, &r.to_bytes(), 0o600, ctx.owner)
            .map_err(|e| io_err("receipt write", e))?;
        ctx.deploy
            .rename_to(RECEIPT_TMP, ctx.deploy, RECEIPT_NAME, RenameMode::Replace)
            .map_err(|e| io_err("receipt commit", e))?;
        ctx.deploy.fsync().map_err(|e| io_err("receipt sync", e))
    }

    /// Files first (installed_verified), then a bounded `--version` run
    /// (execution observation). Returns the line the CLI printed.
    fn verify_installed(
        &self,
        ctx: &Ctx,
        pkg: &VerifiedPackage,
        staged_id: Option<[u64; 2]>,
    ) -> R<String> {
        let (bytes, st) = ctx
            .install
            .read_file(INSTALL_NAME, MAX_STREAM_BYTES)
            .map_err(|e| io_err("verify installed", e))?;
        if digest(&bytes) != pkg.binary_sha256
            || st.mode != INSTALL_MODE
            || st.uid != ctx.owner.uid
            || st.gid != ctx.owner.gid
            || st.nlink != 1
            || staged_id.is_some_and(|id| id != [st.dev, st.ino])
        {
            return Err(InstallError::Inconsistent(
                "the installed executable does not match the verified staged file".into(),
            ));
        }
        self.check_version(&self.install_path(), pkg.version())?;
        Ok(expected_line(pkg.version()))
    }

    // ----- failure handling ------------------------------------------------

    /// Mark a pre-change failure and return it unchanged.
    fn abandon(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        created: CreatedStaging,
        e: InstallError,
    ) -> InstallError {
        if matches!(e, InstallError::Interrupted) {
            return e;
        }
        j.note = Some(e.to_string());
        if self.target.is_linux() {
            let result = (|| {
                let Some(disk) = self
                    .read_journal(ctx.deploy)?
                    .filter(|disk| disk.txn_id == j.txn_id)
                else {
                    return Ok(());
                };
                // A failed Staged write may already have renamed the journal.
                j.linux_swap = disk.linux_swap;
                j.phase = disk.phase;
                self.abandon_linux(ctx, j, created)?
            })();
            if matches!(result, Err(InstallError::Interrupted)) {
                return InstallError::Interrupted;
            }
        } else {
            let _ = self.clean_staging(ctx);
            let _ = self.persist(ctx, j, Phase::Abandoned);
        }
        e
    }

    /// Record an unrecoverable state. The journal is frozen: later runs
    /// refuse to act until an operator inspects the retained backups.
    fn freeze(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        why: &str,
        cause: &InstallError,
    ) -> InstallError {
        j.note = Some(format!("{why} (after: {cause})"));
        j.phase = Phase::RecoveryRequired;
        let _ = self.write_journal(ctx, j);
        InstallError::RecoveryRequired(format!("{why} (after: {cause}); backups retained"))
    }

    fn rollback(&self, ctx: &Ctx, j: &mut JournalBody) -> Result<(), RollbackStop> {
        // Best effort: if the journal itself cannot be written we still restore.
        if let Err(InstallError::Interrupted) = self.persist(ctx, j, Phase::RollingBack) {
            return Err(RollbackStop::Crash);
        }
        let r = self.restore_state(ctx, j);
        match r {
            Ok(()) => {
                let _ = self.clean_staging(ctx);
                match self.persist(ctx, j, Phase::RolledBack) {
                    Err(InstallError::Interrupted) => Err(RollbackStop::Crash),
                    _ => Ok(()),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn restore_state(&self, ctx: &Ctx, j: &JournalBody) -> Result<(), RollbackStop> {
        let new_sha = j.new_receipt.binary_sha256;
        let cur = match self.read_exe_loose(ctx) {
            Ok(c) => c,
            Err(e) => {
                return Err(RollbackStop::Failed(format!(
                    "cannot inspect the executable: {e}"
                )));
            }
        };
        // Recovery may arrive after the restore exchange but before the
        // displaced executable was checked. Validate leftovers before either
        // treating the old CLI as restored or replacing/cleaning staging.
        let restored = matches!((&j.prev, &cur),
            (Some(p), Some((_, sha))) if *sha == p.binary_sha256);
        // What the exchange displaced: the new executable once the original
        // went back, or the original itself (by identity, not bytes alone:
        // a foreign file carrying the old version's bytes is not ours).
        let displaced = ctx.staging.stat(STAGED).map_err(|e| {
            RollbackStop::Failed(format!("cannot inspect rollback staging {STAGED}: {e}"))
        })?;
        if displaced.is_some() {
            let ours = ctx
                .staging
                .read_file(STAGED, MAX_STREAM_BYTES)
                .is_ok_and(|(bytes, st)| {
                    let sha = digest(&bytes);
                    sha == new_sha
                        || j.prev.as_ref().is_some_and(|p| {
                            p.file_id == Some([st.dev, st.ino]) && sha == p.binary_sha256
                        })
                });
            if !ours {
                return Err(RollbackStop::Failed(format!(
                    "unverified rollback file retained in staging: {STAGED}"
                )));
            }
        }
        for (name, expected) in [
            (
                RESTORE,
                if restored {
                    Some(new_sha)
                } else {
                    j.prev.as_ref().map(|p| p.binary_sha256)
                },
            ),
            (DISCARD, Some(new_sha)),
        ] {
            let present = ctx.staging.stat(name).map_err(|e| {
                RollbackStop::Failed(format!("cannot inspect rollback staging {name}: {e}"))
            })?;
            if present.is_some() {
                let verified = ctx
                    .staging
                    .read_file(name, MAX_STREAM_BYTES)
                    .is_ok_and(|(bytes, _)| Some(digest(&bytes)) == expected);
                if !verified {
                    return Err(RollbackStop::Failed(format!(
                        "unverified rollback file retained in staging: {name}"
                    )));
                }
            }
        }
        match (&j.prev, cur) {
            (None, None) => {}
            (None, Some((_, sha))) if sha == new_sha => {
                // Move ours aside, confirm it is ours, then remove it.
                ctx.install
                    .rename_to(INSTALL_NAME, &ctx.staging, DISCARD, RenameMode::NoReplace)
                    .map_err(|e| {
                        RollbackStop::Failed(format!("cannot remove the new executable: {e}"))
                    })?;
                let moved = ctx.staging.read_file(DISCARD, MAX_STREAM_BYTES);
                if !matches!(&moved, Ok((b, _)) if digest(b) == new_sha) {
                    let _ = ctx.staging.rename_to(
                        DISCARD,
                        &ctx.install,
                        INSTALL_NAME,
                        RenameMode::NoReplace,
                    );
                    return Err(RollbackStop::Failed(
                        "the install path changed during rollback; left as found".into(),
                    ));
                }
                ctx.staging.unlink(DISCARD).map_err(|e| {
                    RollbackStop::Failed(format!("cannot delete the new executable: {e}"))
                })?;
            }
            (None, Some(_)) => {
                return Err(RollbackStop::Failed(
                    "the install path holds a file that is not ours".into(),
                ));
            }
            (Some(p), Some((_, sha))) if sha == p.binary_sha256 => {}
            (Some(p), cur) => {
                let present = cur.as_ref().map(|(_, s)| *s);
                if present.is_some_and(|s| s != new_sha) {
                    return Err(RollbackStop::Failed(
                        "the executable is neither the previous nor the new version".into(),
                    ));
                }
                self.restore_binary(ctx, p, present.is_some(), new_sha)?;
            }
        }
        self.restore_receipt(ctx, j)?;
        ctx.install
            .fsync()
            .and_then(|_| ctx.deploy.fsync())
            .map_err(|e| RollbackStop::Failed(format!("cannot flush the restore: {e}")))?;
        // Prove the restored state, mode included, before declaring it.
        match (&j.prev, self.read_exe_loose(ctx)) {
            (None, Ok(None)) => Ok(()),
            (Some(p), Ok(Some((st, sha)))) if sha == p.binary_sha256 && st.mode == p.mode => Ok(()),
            _ => Err(RollbackStop::Failed(
                "restored state failed verification".into(),
            )),
        }
    }

    fn restore_binary(
        &self,
        ctx: &Ctx,
        p: &PrevState,
        exists: bool,
        new_sha: ArtifactSha256,
    ) -> Result<(), RollbackStop> {
        let fail = |m: String| RollbackStop::Failed(m);
        // The exchange left the original executable in staging. Exchanging
        // that inode straight back needs no free space, which a rollback after
        // ENOSPC lacks, and it never gives the original a name that a
        // recovery from an older journal phase would not look under: before
        // and after, the pair is either side of the one exchange `Swapping`
        // already describes. The copy from the backup is only for when the
        // original is gone or no longer what was journalled.
        let source = if self.displaced_original(ctx, p) {
            STAGED
        } else {
            let (bytes, _) = ctx
                .backup
                .read_file(BACKUP_BIN, MAX_STREAM_BYTES)
                .map_err(|e| fail(format!("the retained backup is unreadable: {e}")))?;
            if digest(&bytes) != p.binary_sha256 {
                return Err(fail(
                    "the retained backup does not match the journal".into(),
                ));
            }
            match self.hit(Point::RestoreWrite) {
                Err(InstallError::Interrupted) => return Err(RollbackStop::Crash),
                Err(e) => return Err(fail(e.to_string())),
                Ok(()) => {}
            }
            ctx.staging
                .remove_if_exists(RESTORE)
                .and_then(|_| ctx.staging.write_new(RESTORE, &bytes, p.mode, ctx.owner))
                .map_err(|e| fail(format!("cannot stage the restore: {e}")))?;
            RESTORE
        };
        match self.hit(Point::RestoreSwap) {
            Err(InstallError::Interrupted) => return Err(RollbackStop::Crash),
            Err(e) => return Err(fail(e.to_string())),
            Ok(()) => {}
        }
        if exists {
            ctx.staging
                .rename_to(source, &ctx.install, INSTALL_NAME, RenameMode::Swap)
                .map_err(|e| fail(format!("cannot swap the previous executable back: {e}")))?;
            match self.hit(Point::AfterRestoreSwap) {
                Err(InstallError::Interrupted) => return Err(RollbackStop::Crash),
                Err(e) => return Err(fail(e.to_string())),
                Ok(()) => {}
            }
            // What came out must be ours; if not, put the other party's file back.
            let out = ctx.staging.read_file(source, MAX_STREAM_BYTES);
            if !matches!(&out, Ok((b, _)) if digest(b) == new_sha) {
                let _ = ctx
                    .staging
                    .rename_to(source, &ctx.install, INSTALL_NAME, RenameMode::Swap);
                return Err(fail(
                    "the install path changed during rollback; left as found".into(),
                ));
            }
            ctx.staging
                .unlink(source)
                .map_err(|e| fail(format!("cannot clean the restore area: {e}")))
        } else {
            ctx.staging
                .rename_to(source, &ctx.install, INSTALL_NAME, RenameMode::NoReplace)
                .map_err(|e| fail(format!("cannot place the previous executable: {e}")))
        }
    }

    /// Whether the file the exchange displaced into staging is still the
    /// journalled original: the same device and inode, size and digest, a
    /// single link, the journalled mode and the installer principal as owner
    /// (which the backup copy would be given). Anything else is left to the
    /// backup copy.
    fn displaced_original(&self, ctx: &Ctx, p: &PrevState) -> bool {
        let Some(id) = p.file_id else {
            return false;
        };
        ctx.staging
            .read_file(STAGED, MAX_STREAM_BYTES)
            .is_ok_and(|(bytes, st)| {
                [st.dev, st.ino] == id
                    && st.nlink == 1
                    && st.size == p.binary_size_bytes
                    && st.mode == p.mode
                    && st.uid == ctx.owner.uid
                    && st.gid == ctx.owner.gid
                    && digest(&bytes) == p.binary_sha256
            })
    }

    fn restore_receipt(&self, ctx: &Ctx, j: &JournalBody) -> Result<(), RollbackStop> {
        let fail = |m: String| RollbackStop::Failed(m);
        let cur = self
            .read_receipt(ctx.deploy)
            .map_err(|e| fail(format!("cannot inspect the receipt: {e}")))?;
        let ours = |r: &Receipt| r.body == j.new_receipt;
        let had = j.prev.as_ref().is_some_and(|p| p.had_receipt);
        if !had {
            return match cur {
                RcptState::Missing => Ok(()),
                RcptState::Valid { receipt, .. } if ours(&receipt) => ctx
                    .deploy
                    .unlink(RECEIPT_NAME)
                    .map_err(|e| fail(format!("cannot remove the new receipt: {e}"))),
                _ => Err(fail("the receipt is not ours; left as found".into())),
            };
        }
        let (prev_raw, _) = ctx
            .backup
            .read_file(BACKUP_RECEIPT, MAX_STATE_FILE_BYTES)
            .map_err(|e| fail(format!("the retained receipt backup is unreadable: {e}")))?;
        let prev = Receipt::parse(&prev_raw)
            .map_err(|e| fail(format!("the retained receipt backup is corrupt: {e}")))?;
        match cur {
            RcptState::Valid { raw, .. } if raw == prev_raw => return Ok(()),
            RcptState::Valid { receipt, .. } if ours(&receipt) => {}
            RcptState::Missing => {}
            _ => return Err(fail("the receipt is not ours; left as found".into())),
        }
        let _ = prev;
        match self.hit(Point::RestoreReceipt) {
            Err(InstallError::Interrupted) => return Err(RollbackStop::Crash),
            Err(e) => return Err(fail(e.to_string())),
            Ok(()) => {}
        }
        ctx.deploy
            .remove_if_exists(RECEIPT_TMP)
            .and_then(|_| {
                ctx.deploy
                    .write_new(RECEIPT_TMP, &prev_raw, 0o600, ctx.owner)
            })
            .and_then(|_| {
                ctx.deploy
                    .rename_to(RECEIPT_TMP, ctx.deploy, RECEIPT_NAME, RenameMode::Replace)
            })
            .map_err(|e| fail(format!("cannot restore the receipt: {e}")))
    }

    /// Like [`Self::read_exe`] but only reports the content (rollback must
    /// work even when ownership has drifted).
    fn read_exe_loose(&self, ctx: &Ctx) -> R<Option<(Stat, ArtifactSha256)>> {
        match ctx
            .install
            .stat(INSTALL_NAME)
            .map_err(|e| io_err("stat cli", e))?
        {
            None => Ok(None),
            Some(s) if s.kind != Kind::Regular => Err(InstallError::ForeignPath(
                "the install path is not a regular file".into(),
            )),
            Some(_) => {
                let (b, st) = ctx
                    .install
                    .read_file(INSTALL_NAME, MAX_STREAM_BYTES)
                    .map_err(|e| io_err("read cli", e))?;
                Ok(Some((st, digest(&b))))
            }
        }
    }

    // ----- recovery --------------------------------------------------------

    /// Resolve whatever an earlier, interrupted run left behind. Returns a
    /// note when it acted. Never retries more than `MAX_RECOVERY_ATTEMPTS`
    /// times and never touches a frozen journal.
    fn recover(&self, ctx: &Ctx, journal: Option<JournalBody>) -> R<Option<String>> {
        let Some(mut j) = journal else {
            return Ok(None);
        };
        match j.phase {
            Phase::Committed | Phase::RolledBack | Phase::Abandoned => return Ok(None),
            Phase::RecoveryRequired => {
                return Err(InstallError::RecoveryRequired(format!(
                    "an earlier install is frozen: {}",
                    j.note.as_deref().unwrap_or("no detail")
                )));
            }
            _ => {}
        }
        let cause = InstallError::Interrupted;
        if j.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
            return Err(self.freeze(ctx, &mut j, "recovery attempts exhausted", &cause));
        }
        j.recovery_attempts += 1;
        self.write_journal(ctx, &j)?;

        if j.phase == Phase::SwapBackRequired {
            return Err(self.freeze(
                ctx,
                &mut j,
                "interrupted swap-back; foreign path retained in staging",
                &cause,
            ));
        }
        // Swapping is durable before the exchange, but a crash can precede
        // displaced-file validation. Never delete an unverified displaced path.
        if j.phase == Phase::Swapping {
            let staged = ctx.staging.read_file(STAGED, MAX_STREAM_BYTES);
            let current = ctx.install.stat(INSTALL_NAME);
            let known = match (&j.prev, &staged, &current) {
                (Some(prev), Ok((bytes, st)), Ok(cur)) => {
                    let original = |s: &Stat| prev.file_id == Some([s.dev, s.ino]);
                    (original(st) && digest(bytes) == prev.binary_sha256)
                        || (cur.as_ref().is_some_and(original)
                            && digest(bytes) == j.new_receipt.binary_sha256)
                }
                (None, Ok((bytes, _)), Ok(None)) => digest(bytes) == j.new_receipt.binary_sha256,
                (None, Err(_), _) => ctx.staging.stat(STAGED).is_ok_and(|s| s.is_none()),
                // A rollback exchanged the original back and removed what it
                // displaced: the install path holds the journalled original.
                (Some(prev), Err(_), Ok(Some(cur))) => {
                    prev.file_id == Some([cur.dev, cur.ino])
                        && ctx.staging.stat(STAGED).is_ok_and(|s| s.is_none())
                }
                _ => false,
            };
            if !known {
                return Err(self.freeze(
                    ctx,
                    &mut j,
                    "unverified displaced path retained in staging",
                    &cause,
                ));
            }
        }
        if !j.phase.may_have_changed_install() {
            self.clean_staging(ctx)?;
            j.note = Some("interrupted before the install path was touched".into());
            self.persist(ctx, &mut j, Phase::Abandoned)?;
            return Ok(Some(
                "an interrupted install that had not changed anything was abandoned".into(),
            ));
        }
        if j.phase == Phase::RollingBack {
            return match self.rollback(ctx, &mut j) {
                Ok(()) => Ok(Some("an interrupted rollback was completed".into())),
                Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
                Err(RollbackStop::Failed(why)) => Err(self.freeze(ctx, &mut j, &why, &cause)),
            };
        }

        let cur = match self.read_exe_loose(ctx) {
            Ok(c) => c,
            Err(e) => return Err(self.freeze(ctx, &mut j, &e.to_string(), &cause)),
        };
        let new_sha = j.new_receipt.binary_sha256;
        let is_prev = match (&j.prev, &cur) {
            (None, None) => true,
            (Some(p), Some((_, s))) => *s == p.binary_sha256,
            _ => false,
        };
        let is_new = matches!(&cur, Some((_, s)) if *s == new_sha);
        let rcpt = self.read_receipt(ctx.deploy)?;
        if is_prev && !is_new {
            // A new receipt over the old executable, or a journal that proves
            // the exchange happened (`Swapped` or later): only a rollback
            // stopped after putting the executable back leaves either,
            // possibly with its own journal write lost to a full disk. The
            // retained backups prove the old pair; finish that rollback, so
            // the outcome is reported as rolled back, not as an install that
            // never touched anything.
            let new_receipt =
                matches!(&rcpt, RcptState::Valid { receipt, .. } if receipt.body == j.new_receipt);
            if new_receipt || j.phase != Phase::Swapping {
                return match self.rollback(ctx, &mut j) {
                    Ok(()) => Ok(Some("an interrupted rollback was completed".into())),
                    Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
                    Err(RollbackStop::Failed(why)) => Err(self.freeze(ctx, &mut j, &why, &cause)),
                };
            }
            self.clean_staging(ctx)?;
            j.note = Some("the swap had not happened".into());
            self.persist(ctx, &mut j, Phase::Abandoned)?;
            return Ok(Some(
                "an interrupted install was abandoned; the swap had not happened".into(),
            ));
        }
        if !is_new {
            return Err(self.freeze(
                ctx,
                &mut j,
                "the executable matches neither the previous nor the new version",
                &cause,
            ));
        }
        // Roll forward: the new executable is in place. Re-verify it and
        // finish the receipt from the journalled body, or restore on failure.
        let forward = self.roll_forward(ctx, &j, &rcpt);
        match forward {
            Ok(()) => {
                self.persist(ctx, &mut j, Phase::Committed)?;
                let _ = self.clean_staging(ctx);
                Ok(Some("an interrupted install was completed".into()))
            }
            Err(InstallError::Interrupted) => Err(InstallError::Interrupted),
            Err(e) => match self.rollback(ctx, &mut j) {
                Ok(()) => Ok(Some(format!(
                    "an interrupted install could not be completed ({e}) and was rolled back"
                ))),
                Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
                Err(RollbackStop::Failed(why)) => Err(self.freeze(ctx, &mut j, &why, &e)),
            },
        }
    }

    fn roll_forward(&self, ctx: &Ctx, j: &JournalBody, rcpt: &RcptState) -> R<()> {
        let b = &j.new_receipt;
        let (bytes, st) = ctx
            .install
            .read_file(INSTALL_NAME, MAX_STREAM_BYTES)
            .map_err(|e| io_err("verify installed", e))?;
        if digest(&bytes) != b.binary_sha256
            || st.mode != INSTALL_MODE
            || st.uid != ctx.owner.uid
            || st.gid != ctx.owner.gid
            || st.nlink != 1
        {
            return Err(InstallError::Inconsistent(
                "the installed executable does not match the journal".into(),
            ));
        }
        self.check_version(&self.install_path(), b.identity.version().as_str())?;
        let receipt = Receipt::new(b.clone());
        match rcpt {
            RcptState::Valid { receipt: r, .. } if *r == receipt => Ok(()),
            RcptState::Valid { raw, .. } => {
                // Only the previous receipt may be replaced.
                let prev_ok = ctx
                    .backup
                    .read_file(BACKUP_RECEIPT, MAX_STATE_FILE_BYTES)
                    .is_ok_and(|(p, _)| &p == raw);
                if !prev_ok {
                    return Err(InstallError::Inconsistent(
                        "an unexpected receipt is present".into(),
                    ));
                }
                self.hit(Point::ReceiptWrite)?;
                self.write_receipt(ctx, &receipt)
            }
            RcptState::Missing => {
                self.hit(Point::ReceiptWrite)?;
                self.write_receipt(ctx, &receipt)
            }
            RcptState::Corrupt(m) => Err(InstallError::ReceiptCorrupt(m.clone())),
        }
    }
}

/// Why a mid-transaction step stopped.
enum Stop {
    /// Failed with the install path provably unchanged.
    Pre(InstallError),
    /// Failed after the install path may have changed: roll back.
    Failed(InstallError),
    Frozen(InstallError),
    Crash,
}

impl Stop {
    fn pre(e: InstallError) -> Stop {
        if matches!(e, InstallError::Interrupted) {
            Stop::Crash
        } else {
            Stop::Pre(e)
        }
    }
    fn failed(e: InstallError) -> Stop {
        if matches!(e, InstallError::Interrupted) {
            Stop::Crash
        } else {
            Stop::Failed(e)
        }
    }
}

enum RollbackStop {
    Crash,
    Failed(String),
}

fn install_dir_error(e: std::io::Error) -> InstallError {
    dir_error("install directory", e)
}

/// A directory could not be opened: a fixed production reason when it has
/// one, the generic unsafe-root refusal otherwise.
fn dir_error(what: &str, e: std::io::Error) -> InstallError {
    match production::refusal_of(&e) {
        Some(r) => InstallError::Refused {
            code: r.code,
            detail: format!("{what}: {}", r.detail),
        },
        None => InstallError::UnsafeRoot(format!("{what}: {e}")),
    }
}

impl From<production::Refusal> for InstallError {
    fn from(r: production::Refusal) -> Self {
        InstallError::Refused {
            code: r.code,
            detail: r.detail,
        }
    }
}

/// The swap is a rename inside the install directory's filesystem: staging
/// must be on that filesystem, not on a mount placed over it.
fn require_same_filesystem(install: &Dir, staging: &Dir) -> R<()> {
    let install = install
        .stat_self()
        .map_err(|e| io_err("stat install directory", e))?;
    let staging = staging
        .stat_self()
        .map_err(|e| io_err("stat staging directory", e))?;
    if install.dev == staging.dev {
        Ok(())
    } else {
        Err(InstallError::UnsafeRoot(
            "staging directory is on another filesystem than the install directory".into(),
        ))
    }
}

/// `deploy.lock` in `runtime` (the production lock directory, when given),
/// then `cli.install.lock` in `deploy`, both before one `deadline`. A failure
/// or timeout on the second releases the first: it drops with the error.
fn take_locks(
    runtime: Option<&Dir>,
    deploy: &Dir,
    owner: Owner,
    deadline: std::time::Instant,
) -> R<Locks> {
    let in_production = runtime.is_some();
    let lock_error = |e: std::io::Error, code: &'static str| {
        let detail = format!("lock file: {e}");
        if in_production {
            InstallError::Refused { code, detail }
        } else {
            InstallError::UnsafeRoot(detail)
        }
    };
    let runtime = runtime
        .map(|dir| {
            FileLock::acquire_until(dir, production::LOCK_NAME, owner, deadline)
                .map_err(|e| lock_error(e, "unsafe_lock_dir"))?
                .ok_or(InstallError::LockTimeout)
        })
        .transpose()?;
    let legacy = FileLock::acquire_until(deploy, LOCK_NAME, owner, deadline)
        .map_err(|e| lock_error(e, "unsafe_state_dir"))?
        .ok_or(InstallError::LockTimeout)?;
    Ok(Locks {
        _legacy: legacy,
        _runtime: runtime,
    })
}

fn require_private_dir(d: &Dir, owner: Owner, what: &str) -> R<()> {
    let st = d.stat_self().map_err(|e| io_err(what, e))?;
    if st.uid != owner.uid || st.mode & 0o077 != 0 {
        return Err(InstallError::UnsafeRoot(format!(
            "{what} must be private to the installer principal"
        )));
    }
    Ok(())
}

fn check_adoption_flag(pkg: &VerifiedPackage, approval: &Approval) -> R<()> {
    // Adoption must be asked for by the signed operation *and* approved with
    // a recorded observation; either alone is refused.
    if pkg.spec.adoption_observation_sha256 != approval.adoption().map(ExistingObservation::digest)
    {
        return Err(InstallError::Approval(
            "adoption observation digest differs from approved operation".into(),
        ));
    }
    match (pkg.spec.adopt_existing_cli, approval.adoption().is_some()) {
        (true, false) => Err(InstallError::Approval(
            "adopt_existing_cli requires an approved observation of the existing executable".into(),
        )),
        (false, true) => Err(InstallError::Approval(
            "an adoption observation was approved but the operation does not request adoption"
                .into(),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod lock_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use super::*;

    /// A runtime lock directory and a state directory, both private.
    fn dirs() -> (tempfile::TempDir, Dir, Dir) {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let open = |name: &str| {
            let path = base.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Dir::open_absolute(&path, None, Owner::current()).unwrap()
        };
        let (run, deploy) = (open("run"), open("deploy"));
        (t, run, deploy)
    }

    fn free(dir: &Dir, name: &str) -> bool {
        FileLock::acquire(dir, name, Owner::current(), Duration::ZERO)
            .unwrap()
            .is_some()
    }

    fn hold(dir: &Dir, name: &str) -> FileLock {
        FileLock::acquire(dir, name, Owner::current(), Duration::ZERO)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn both_locks_are_held_together_and_released_together() {
        let (_t, run, deploy) = dirs();
        let deadline = Instant::now() + Duration::from_millis(300);
        let held = take_locks(Some(&run), &deploy, Owner::current(), deadline).unwrap();
        assert!(!free(&run, production::LOCK_NAME));
        assert!(!free(&deploy, LOCK_NAME));
        drop(held);
        assert!(free(&run, production::LOCK_NAME));
        assert!(free(&deploy, LOCK_NAME));
    }

    /// An older installer that only knows `cli.install.lock` holds it: the
    /// wait for it shares the one deadline with the runtime lock, and the
    /// runtime lock taken first is given back with the timeout.
    #[test]
    fn a_timeout_on_the_inner_lock_releases_the_outer_one_within_the_shared_bound() {
        let (_t, run, deploy) = dirs();
        let older = hold(&deploy, LOCK_NAME);
        let started = Instant::now();
        let err = take_locks(
            Some(&run),
            &deploy,
            Owner::current(),
            started + Duration::from_millis(300),
        )
        .err()
        .unwrap();
        assert_eq!(err, InstallError::LockTimeout);
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "the two waits share one deadline"
        );
        assert!(
            free(&run, production::LOCK_NAME),
            "the outer lock is released with the timeout"
        );
        drop(older);
    }

    /// The runtime lock comes first: while another installer holds it, the
    /// state lock is never taken, so the two locks can never be held in the
    /// opposite order by two installers.
    #[test]
    fn the_outer_lock_is_taken_first() {
        let (_t, run, deploy) = dirs();
        let other = hold(&run, production::LOCK_NAME);
        let err = take_locks(
            Some(&run),
            &deploy,
            Owner::current(),
            Instant::now() + Duration::from_millis(100),
        )
        .err()
        .unwrap();
        assert_eq!(err, InstallError::LockTimeout);
        assert!(free(&deploy, LOCK_NAME), "the inner lock was never taken");
        // Offline installers take only the state lock.
        let offline = take_locks(
            None,
            &deploy,
            Owner::current(),
            Instant::now() + Duration::from_millis(100),
        );
        assert!(offline.is_ok());
        drop(other);
    }

    #[test]
    fn a_planted_runtime_lock_link_is_refused_with_its_fixed_reason() {
        let (t, run, deploy) = dirs();
        std::os::unix::fs::symlink(
            "/etc/passwd",
            t.path()
                .canonicalize()
                .unwrap()
                .join("run")
                .join(production::LOCK_NAME),
        )
        .unwrap();
        let err = take_locks(
            Some(&run),
            &deploy,
            Owner::current(),
            Instant::now() + Duration::from_millis(100),
        )
        .err()
        .unwrap();
        assert_eq!(err.code(), "unsafe_lock_dir", "{err:?}");
        assert!(free(&deploy, LOCK_NAME));
    }
}
