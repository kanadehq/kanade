//! The typed deployment worker's run (`typed_deploy::execute`) and its
//! restart read-back (`typed_deploy::resolve`) against the real installer in
//! temporary roots, with a fake package source. Every crash point keeps the
//! rule: re-run only what never reached the installer, and report an
//! installation only when the journal, the receipt and the executable agree.

use super::acquisition::{Hook as SourceHook, Publication, now, package};
use super::*;
use crate::admission_ledger::tests_support::Fixture as LedgerFx;
use crate::admission_ledger::{AdmitOutcome, Ledger, NewTypedAdmission, RecoveredTyped};
use crate::native_install::acquire;
use crate::native_install::acquire::binding::test_support::{backend_signer, command, sign};
use crate::native_install::acquire::source::{Body, FetchError, PackageSource, Part};
use crate::typed_deploy::{Ctx, Job, Outcome, Status, execute, resolve, reverify_recorded};
use kanade_shared::artifact::ArtifactIdentity;
use kanade_shared::signing::{KeyRing, Signer};
use std::future::{pending, ready};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

/// The pc_id the ledger fixture opens for.
const PC: &str = "PC1";

struct Run {
    fx: Fx,
    lfx: LedgerFx,
    ledger: Arc<Ledger>,
    signer: Signer,
    ring: KeyRing,
    stage: PathBuf,
}

fn setup() -> Run {
    let fx = Fx::new();
    let stage = fx.base.join("incoming");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
    let lfx = LedgerFx::new();
    let ledger = lfx.open();
    let (signer, ring) = backend_signer();
    Run {
        fx,
        lfx,
        ledger,
        signer,
        ring,
        stage,
    }
}

impl Run {
    /// Admit a signed command for `pkg` the way the intake does.
    fn job(&self, pkg: &Pkg, request_id: &str, plan_id: &str, plan_expires_at: i64) -> Job {
        let c = command(
            pkg.op.clone(),
            now(),
            plan_expires_at,
            request_id,
            "exec-1",
            plan_id,
            &[PC],
        );
        let plan_digest = String::from(c.command.deploy_authorization.plan_digest);
        let (payload, headers) = sign(&self.signer, PC, c, now());
        let AdmitOutcome::Admitted(ticket) = self
            .ledger
            .admit_typed(NewTypedAdmission {
                request_id: request_id.into(),
                job_id: "job-1".into(),
                exec_id: "exec-1".into(),
                plan_id: plan_id.into(),
                plan_digest: plan_digest.clone(),
                envelope_deadline: None,
                subject: "commands.pc.PC1".into(),
                payload: payload.clone(),
                headers: headers.clone(),
            })
            .unwrap()
        else {
            panic!("not admitted")
        };
        Job {
            ticket,
            payload,
            headers,
            job_id: "job-1".into(),
            exec_id: "exec-1".into(),
            plan_digest,
            launched: false,
            cancel: None,
        }
    }

    fn installer(&self) -> Installer {
        Installer::for_target(
            self.fx.roots.clone(),
            Box::new(Shared(self.fx.probe.clone())),
            acquire::host_target().unwrap(),
        )
        .with_clock(Box::new(Clock))
    }

    async fn execute(
        &self,
        job: &Job,
        installer: &Installer,
        source: &Publication,
        cancel: impl Future<Output = ()>,
        clock: impl Fn() -> chrono::DateTime<chrono::Utc>,
    ) -> Outcome {
        execute(
            &self.ctx(installer),
            job,
            source,
            ready(false),
            cancel,
            clock,
        )
        .await
    }

    fn ctx<'a>(&'a self, installer: &'a Installer) -> Ctx<'a> {
        Ctx {
            pc_id: PC,
            keys: &self.ring,
            installer,
            host: &self.fx.host,
            stage_dir: &self.stage,
        }
    }

    /// The restart's re-verification of `job`'s recorded command.
    fn reverify<'a>(&'a self, job: &'a Job) -> impl FnOnce() -> Result<(), InstallError> + 'a {
        move || {
            reverify_recorded(
                &self.ring,
                PC,
                &job.payload,
                &job.headers,
                &exec(),
                &job.plan_digest,
            )
        }
    }

    /// What a restart hands back for this ledger.
    fn restart(&self) -> Vec<RecoveredTyped> {
        self.lfx.open().recover().typed
    }
}

fn exec() -> ExecContext {
    ExecContext {
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
    }
}

fn crash_at(point: Point) -> impl Fn(Point) -> Fault + Send + Sync + 'static {
    move |p| {
        if p == point {
            Fault::Crash
        } else {
            Fault::Pass
        }
    }
}

#[tokio::test]
async fn a_verified_install_is_the_only_success_and_never_runs_twice() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let inst = r.installer();
    let outcome = r
        .execute(&job, &inst, &Publication::new(&pkg), pending(), now)
        .await;
    assert_eq!(outcome.status, Status::InstalledVerified, "{outcome:?}");
    assert_eq!(outcome.version.as_deref(), Some("1.0.0"));
    assert_eq!(
        outcome.artifact_sha256,
        Some(ArtifactSha256::of(&pkg.archive))
    );
    assert_eq!(r.fx.exe().unwrap(), pkg.binary);
    // The record went to `Launching` before the installer was entered.
    let recovered = r.restart();
    assert!(recovered[0].launched);

    // Handed to the worker a second time (redelivery after a crash, say):
    // the ledger refuses a second launch before anything is touched.
    let live = r.fx.snapshot();
    let again = r
        .execute(&job, &inst, &Publication::new(&pkg), pending(), now)
        .await;
    assert_eq!(again.code, "ledger_unavailable");
    assert_eq!(again.status, Status::Failed);
    assert_eq!(r.fx.snapshot(), live);
}

#[tokio::test]
async fn a_command_signed_by_an_unknown_key_is_refused_and_the_install_path_is_untouched() {
    let mut r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    // Same key id, a key this Agent does not hold.
    r.signer = backend_signer().0;
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let outcome = r
        .execute(
            &job,
            &r.installer(),
            &Publication::new(&pkg),
            pending(),
            now,
        )
        .await;
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Refused, "invalid_envelope")
    );
    assert!(r.fx.exe().is_none());
    assert!(r.fx.receipt_raw().is_none());
}

#[tokio::test]
async fn a_plan_that_expires_during_the_download_is_refused() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 10);
    let offset = Arc::new(AtomicI64::new(0));
    let source = Publication::new(&pkg);
    let later = offset.clone();
    let hook: SourceHook = Box::new(move || later.store(20, Ordering::SeqCst));
    *source.hook.lock().unwrap() = Some(hook);
    let clock = || now() + chrono::TimeDelta::seconds(offset.load(Ordering::SeqCst));
    let outcome = r
        .execute(&job, &r.installer(), &source, pending(), clock)
        .await;
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Refused, "approval_refused")
    );
    assert!(r.fx.exe().is_none());
}

#[tokio::test]
async fn cancellation_during_the_download_leaves_a_rerunnable_record() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let mut source = Publication::new(&pkg);
    source.stall = true;
    let outcome = r
        .execute(&job, &r.installer(), &source, async {}, now)
        .await;
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Cancelled, "cancelled")
    );
    assert!(!r.restart()[0].launched);
    assert!(r.fx.exe().is_none());
}

#[tokio::test]
async fn the_signed_job_timeout_bounds_the_acquisition() {
    use crate::native_install::acquire::binding::test_support::timed_command;
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let c = timed_command(
        pkg.op.clone(),
        now(),
        now().timestamp() + 240,
        "req-1",
        "exec-1",
        "plan-1",
        &[PC],
        "1s",
    );
    let plan_digest = String::from(c.command.deploy_authorization.plan_digest);
    let (payload, headers) = sign(&r.signer, PC, c, now());
    let AdmitOutcome::Admitted(ticket) = r
        .ledger
        .admit_typed(NewTypedAdmission {
            request_id: "req-1".into(),
            job_id: "job-1".into(),
            exec_id: "exec-1".into(),
            plan_id: "plan-1".into(),
            plan_digest: plan_digest.clone(),
            envelope_deadline: None,
            subject: "commands.pc.PC1".into(),
            payload: payload.clone(),
            headers: headers.clone(),
        })
        .unwrap()
    else {
        panic!("not admitted")
    };
    let job = Job {
        ticket,
        payload,
        headers,
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
        plan_digest,
        launched: false,
        cancel: None,
    };
    let mut slow = Publication::new(&pkg);
    slow.stall = true;
    let started = std::time::Instant::now();
    let outcome = r.execute(&job, &r.installer(), &slow, pending(), now).await;
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Timeout, "package_timeout")
    );
    // Long before the transport's own 300 s budget.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(r.fx.exe().is_none());
}

#[tokio::test]
async fn a_crash_during_the_download_reruns_from_the_recorded_bytes() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let mut stalled = Publication::new(&pkg);
    stalled.stall = true;
    // The process "dies" mid-transfer: the future is simply dropped.
    let inst = r.installer();
    let run = r.execute(&job, &inst, &stalled, pending(), now);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), run)
            .await
            .is_err()
    );
    drop(job);
    let recovered = r.restart();
    assert_eq!(recovered.len(), 1);
    assert!(!recovered[0].launched);
    let job = Job::from(recovered.into_iter().next().unwrap());
    let outcome = r
        .execute(
            &job,
            &r.installer(),
            &Publication::new(&pkg),
            pending(),
            now,
        )
        .await;
    assert_eq!(outcome.status, Status::InstalledVerified, "{outcome:?}");
    assert_eq!(r.fx.exe().unwrap(), pkg.binary);
}

#[tokio::test]
async fn a_crash_inside_the_installer_is_settled_from_its_journal() {
    for (point, expected) in [
        // Nothing of this run reached the journal.
        (Point::BeforePhase(Phase::Prepared), Status::Interrupted),
        // Journalled, install path untouched.
        (Point::AfterPhase(Phase::Staged), Status::Interrupted),
        // New executable in place, receipt not: Linux restores the previous
        // state; macOS completes the swap only after re-verifying it.
        (
            Point::AfterPhase(Phase::Swapped),
            if acquire::host_target().unwrap().is_linux() {
                Status::RolledBack
            } else {
                Status::InstalledVerified
            },
        ),
        // Committed before the outcome was recorded: read back, verified.
        (
            Point::AfterPhase(Phase::Committed),
            Status::InstalledVerified,
        ),
    ] {
        let r = setup();
        let pkg = package(acquire::host_target().unwrap(), "1.0.0");
        let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
        let crashing = r
            .installer()
            .with_faults(Box::new(Hook(Box::new(crash_at(point)))));
        let outcome = r
            .execute(&job, &crashing, &Publication::new(&pkg), pending(), now)
            .await;
        assert_eq!(outcome.code, "interrupted", "{point:?}");
        drop(job);

        let recovered = r.restart();
        assert!(recovered[0].launched, "{point:?}");
        let job = Job::from(recovered.into_iter().next().unwrap());
        let settled = resolve(&r.installer(), &exec(), &job.plan_digest, r.reverify(&job));
        assert_eq!(settled.status, expected, "{point:?}: {settled:?}");
        assert!(settled.recovered);
        if expected == Status::InstalledVerified {
            assert_eq!(settled.version.as_deref(), Some("1.0.0"));
            assert_eq!(
                settled.artifact_sha256,
                Some(ArtifactSha256::of(&pkg.archive))
            );
            assert_eq!(r.fx.exe().unwrap(), pkg.binary, "{point:?}");
        } else {
            assert!(r.fx.exe().is_none(), "{point:?}");
        }
        // Settled once; a second read-back never upgrades it to success.
        if expected != Status::InstalledVerified {
            let again = resolve(&r.installer(), &exec(), &job.plan_digest, r.reverify(&job));
            assert_ne!(again.status, Status::InstalledVerified, "{point:?}");
        }
    }
}

/// A source that must never be read.
struct NoFetch;

impl PackageSource for NoFetch {
    async fn open(&self, _: &ArtifactIdentity, _: Part) -> Result<Body, FetchError> {
        panic!("a revoked job opened the deployment store")
    }
}

#[tokio::test]
async fn a_job_revoked_in_script_status_is_cancelled_before_any_fetch() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let inst = r.installer();
    let outcome = execute(&r.ctx(&inst), &job, &NoFetch, ready(true), pending(), now).await;
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Cancelled, "revoked")
    );
    // Never reached the installer: the record stays rerunnable, the install
    // path untouched.
    assert!(!r.restart()[0].launched);
    assert!(r.fx.exe().is_none());
    assert!(r.fx.receipt_raw().is_none());
}

#[tokio::test]
async fn a_second_plan_for_the_installed_version_is_unverified_not_a_success() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let inst = r.installer();
    let first = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let outcome = r
        .execute(&first, &inst, &Publication::new(&pkg), pending(), now)
        .await;
    assert_eq!(outcome.status, Status::InstalledVerified, "{outcome:?}");
    let live = r.fx.snapshot();

    let second = r.job(&pkg, "req-2", "plan-2", now().timestamp() + 240);
    let outcome = r
        .execute(&second, &inst, &Publication::new(&pkg), pending(), now)
        .await;
    // The CLI was not executed, so the version was not observed.
    assert_eq!(
        (outcome.status, outcome.code),
        (Status::Unverified, "no_op_not_observed")
    );
    assert_eq!(outcome.execution, None);
    assert_eq!(r.fx.snapshot(), live);
}

// One worker thread, as tight as the daemon's runtime can get: the run is
// spawned onto it like the real worker, so an install that held the thread
// would starve the ticker.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn installing_does_not_stall_heartbeats_or_other_tasks() {
    let r = Arc::new(setup());
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    // A heartbeat-like ticker on the same runtime as the worker.
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticker = {
        let ticks = ticks.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    // The installer blocks inside its transaction for a while.
    let during = Arc::new(AtomicUsize::new(0));
    let slow = {
        let (ticks, during) = (ticks.clone(), during.clone());
        r.installer().with_faults(Box::new(Hook(Box::new(move |p| {
            if p == Point::AfterPhase(Phase::Staged) {
                let before = ticks.load(Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(800));
                during.store(ticks.load(Ordering::SeqCst) - before, Ordering::SeqCst);
            }
            Fault::Pass
        }))))
    };
    let outcome = tokio::spawn({
        let r = r.clone();
        async move {
            r.execute(&job, &slow, &Publication::new(&pkg), pending(), now)
                .await
        }
    })
    .await
    .unwrap();
    ticker.abort();
    assert_eq!(outcome.status, Status::InstalledVerified, "{outcome:?}");
    let during = during.load(Ordering::SeqCst);
    assert!(
        during >= 10,
        "the ticker stalled during the install: {during} ticks"
    );
}

#[tokio::test]
async fn a_committed_journal_without_its_receipt_is_never_a_success() {
    let r = setup();
    let pkg = package(acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let crashing =
        r.installer()
            .with_faults(Box::new(Hook(Box::new(crash_at(Point::AfterPhase(
                Phase::Committed,
            ))))));
    let outcome = r
        .execute(&job, &crashing, &Publication::new(&pkg), pending(), now)
        .await;
    assert_eq!(outcome.code, "interrupted");
    drop(job);
    // The journal says committed, but the receipt it names is gone: the
    // journal and the ledger alone cannot vouch for the installation.
    std::fs::remove_file(r.fx.roots.deploy_dir.join(RECEIPT_NAME)).unwrap();

    let recovered = r.restart();
    assert!(recovered[0].launched);
    let job = Job::from(recovered.into_iter().next().unwrap());
    for _ in 0..2 {
        let settled = resolve(&r.installer(), &exec(), &job.plan_digest, r.reverify(&job));
        assert_eq!(settled.status, Status::RecoveryRequired, "{settled:?}");
        assert!(settled.recovered);
        assert_eq!(settled.version, None);
    }
}

#[test]
fn another_transactions_journal_is_never_read_as_this_ones() {
    let fx = Fx::new();
    let pkg = Pkg::new("1.0.0");
    fx.ok(&pkg);
    let inst = Installer::for_target(
        fx.roots.clone(),
        Box::new(Shared(fx.probe.clone())),
        CliTarget::MacosArm64,
    );
    let settled = resolve(
        &inst,
        &ExecContext {
            job_id: "job-1".into(),
            exec_id: "another-exec".into(),
        },
        &String::from(*pkg.approval().plan_digest()),
        || Ok(()),
    );
    assert_eq!(settled.status, Status::Interrupted);
}
