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
use crate::typed_deploy::{Ctx, Job, Outcome, Status, execute, resolve};
use kanade_shared::signing::{KeyRing, Signer};
use std::future::pending;
use std::sync::atomic::{AtomicI64, Ordering};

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
        let ctx = Ctx {
            pc_id: PC,
            keys: &self.ring,
            store: &self.fx.store,
            installer,
            host: &self.fx.host,
            stage_dir: &self.stage,
        };
        execute(&ctx, job, source, cancel, clock).await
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
    let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
    let job = r.job(&pkg, "req-1", "plan-1", now().timestamp() + 240);
    let inst = r.installer();
    let outcome = r
        .execute(&job, &inst, &Publication::new(&pkg), pending(), now)
        .await;
    assert_eq!(outcome.status, Status::InstalledVerified, "{outcome:?}");
    assert_eq!(outcome.version.as_deref(), Some("1.0.0"));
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
async fn a_revoked_publisher_is_refused_and_the_install_path_is_untouched() {
    let r = setup();
    let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
    r.fx.trust(&[], &[&r.fx.publisher], 2);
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
        (Status::Refused, "trust_revoked")
    );
    assert!(r.fx.exe().is_none());
}

#[tokio::test]
async fn a_plan_that_expires_during_the_download_is_refused() {
    let r = setup();
    let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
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
    let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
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
async fn a_crash_during_the_download_reruns_from_the_recorded_bytes() {
    let r = setup();
    let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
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
        let pkg = package(&r.fx, acquire::host_target().unwrap(), "1.0.0");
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
        let settled = resolve(&r.installer(), &exec(), &job.plan_digest);
        assert_eq!(settled.status, expected, "{point:?}: {settled:?}");
        assert!(settled.recovered);
        if expected == Status::InstalledVerified {
            assert_eq!(settled.version.as_deref(), Some("1.0.0"));
            assert_eq!(r.fx.exe().unwrap(), pkg.binary, "{point:?}");
        } else {
            assert!(r.fx.exe().is_none(), "{point:?}");
        }
        // Settled once; a second read-back never upgrades it to success.
        if expected != Status::InstalledVerified {
            let again = resolve(&r.installer(), &exec(), &job.plan_digest);
            assert_ne!(again.status, Status::InstalledVerified, "{point:?}");
        }
    }
}

#[test]
fn another_transactions_journal_is_never_read_as_this_ones() {
    let fx = Fx::new();
    let pkg = Pkg::new(&fx, "1.0.0");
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
    );
    assert_eq!(settled.status, Status::Interrupted);
}
