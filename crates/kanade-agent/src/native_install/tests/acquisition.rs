use super::*;
use crate::native_install::acquire::{
    self, Local,
    binding::test_support::Evidence,
    source::{Body, FetchError, PackageSource, Part, fixture_metadata},
};
use chrono::{DateTime, Utc};
use std::cell::Cell;
use std::future::pending;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

pub(super) fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(T0 as i64, 0).unwrap()
}

pub(super) fn package(fx: &Fx, target: CliTarget, version: &str) -> Pkg {
    let mut builder = B::new(fx, version);
    builder.target = target;
    if target.is_linux() {
        // A single file-backed executable PT_LOAD. The temporary-root probe
        // reads the version marker instead of running synthetic machine code.
        let mut elf = vec![0; 120];
        elf.extend_from_slice(format!("VERSION={version};").as_bytes());
        let size = elf.len() as u64;
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16] = 2;
        elf[18] = if target == CliTarget::LinuxX64 {
            62
        } else {
            183
        };
        elf[20] = 1;
        elf[24] = 120;
        elf[32] = 64;
        elf[52] = 64;
        elf[54] = 56;
        elf[56] = 1;
        elf[64] = 1;
        elf[68] = 5;
        elf[96..104].copy_from_slice(&size.to_le_bytes());
        elf[104..112].copy_from_slice(&size.to_le_bytes());
        builder.payload = Some(elf);
    }
    builder.build()
}

pub(super) type Hook = Box<dyn FnOnce() + Send>;

struct Tail {
    hook: Option<Hook>,
    bytes: Cursor<Vec<u8>>,
    stall: bool,
}

impl AsyncRead for Tail {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(hook) = self.hook.take() {
            hook();
        }
        if self.stall {
            Poll::Pending
        } else {
            Pin::new(&mut self.bytes).poll_read(cx, buf)
        }
    }
}

pub(super) struct Publication {
    metadata: Vec<u8>,
    manifest: Vec<u8>,
    archive: Vec<u8>,
    pub(super) hook: Mutex<Option<Hook>>,
    pub(super) stall: bool,
}

impl Publication {
    pub(super) fn new(pkg: &Pkg) -> Self {
        let TypedOperation::DeployCli(spec) = &pkg.op else {
            unreachable!()
        };
        Self {
            metadata: fixture_metadata(spec, &pkg.manifest),
            manifest: pkg.manifest.clone(),
            archive: pkg.archive.clone(),
            hook: Mutex::default(),
            stall: false,
        }
    }
}

impl PackageSource for Publication {
    async fn open(&self, _: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        match part {
            Part::Metadata => Ok(Box::new(Cursor::new(self.metadata.clone()))),
            Part::Manifest => Ok(Box::new(Cursor::new(self.manifest.clone()))),
            Part::Archive => {
                let (head, rest) = self.archive.split_at(self.archive.len() / 2);
                Ok(Box::new(Cursor::new(head.to_vec()).chain(Tail {
                    hook: self.hook.lock().unwrap().take(),
                    bytes: Cursor::new(rest.to_vec()),
                    stall: self.stall,
                })))
            }
        }
    }
}

async fn drive(
    fx: &Fx,
    pkg: &Pkg,
    source: &impl PackageSource,
    store: &PublisherTrustStore,
    cancel: impl Future<Output = ()>,
) -> Result<InstallReport, &'static str> {
    let stage = fx.base.join("incoming");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
    let evidence = Evidence::new(pkg.op.clone(), now());
    let inst = Installer::for_target(
        fx.roots.clone(),
        Box::new(Shared(fx.probe.clone())),
        acquire::host_target().unwrap(),
    )
    .with_clock(Box::new(Clock));
    acquire::run(
        &evidence.signed(),
        source,
        Local {
            stage_dir: &stage,
            store,
            installer: &inst,
            host: &fx.host,
            launch: &|| Ok(()),
        },
        cancel,
        now,
    )
    .await
}

/// The whole path an Agent takes: a real broker started from the
/// installer-rendered users configuration, the store laid out as the
/// Backend delivers it, the Agent role's exact grant, and an install into
/// temporary roots.
#[tokio::test]
#[ignore = "requires pinned nats-server in PATH; cargo test -- --ignored"]
async fn the_agent_installs_from_the_deployment_artifact_store() {
    use crate::native_install::acquire::source::nats::{
        NatsSource,
        test_support::{Broker, deliver, record},
    };

    let fx = Fx::new();
    let pkg = package(&fx, acquire::host_target().unwrap(), "1.0.0");
    let TypedOperation::DeployCli(spec) = &pkg.op else {
        unreachable!()
    };
    let broker = Broker::start().await;
    let store = broker.store().await;
    let publisher = String::from_utf8(fx.publisher.trusted_key().to_trust_json()).unwrap();
    deliver(
        &store,
        &spec.package_object_key,
        record(spec, &pkg.manifest, &publisher),
        &pkg.archive,
    )
    .await;
    let agent = broker.connect("agent").await;
    let report = drive(
        &fx,
        &pkg,
        &NatsSource::new(agent.clone()),
        &fx.store,
        pending(),
    )
    .await
    .unwrap();
    assert_eq!(report.outcome, InstallOutcome::Installed);
    assert_eq!(fx.exe().unwrap(), pkg.binary);
    assert_eq!(fx.receipt().unwrap(), report.receipt);

    // The copy carries no authority: a revoked publisher still refuses.
    let next = package(&fx, acquire::host_target().unwrap(), "2.0.0");
    let TypedOperation::DeployCli(spec) = &next.op else {
        unreachable!()
    };
    deliver(
        &store,
        &spec.package_object_key,
        record(spec, &next.manifest, &publisher),
        &next.archive,
    )
    .await;
    fx.trust(&[], &[&fx.publisher], 2);
    let live = (fx.exe().unwrap(), fx.receipt_raw().unwrap());
    assert_eq!(
        drive(&fx, &next, &NatsSource::new(agent), &fx.store, pending())
            .await
            .unwrap_err(),
        "trust_revoked"
    );
    assert_eq!((fx.exe().unwrap(), fx.receipt_raw().unwrap()), live);
}

#[derive(Default)]
struct TransferClock {
    wall_offset: AtomicU64,
    elapsed: AtomicU64,
    on_wall_read: Mutex<Option<Hook>>,
}

impl WallClock for TransferClock {
    fn unix_now(&self) -> u64 {
        if let Some(hook) = self.on_wall_read.lock().unwrap().take() {
            hook();
        }
        T0 + self.wall_offset.load(Ordering::SeqCst)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.elapsed.load(Ordering::SeqCst))
    }
}

#[tokio::test(start_paused = true)]
async fn acquired_update_requires_current_trust_and_preserves_the_live_pair_on_refusal() {
    let fx = Arc::new(Fx::new());
    let target = acquire::host_target().unwrap();
    let old = package(&fx, target, "1.0.0");
    let installed = drive(&fx, &old, &Publication::new(&old), &fx.store, pending())
        .await
        .unwrap();
    assert_eq!(installed.outcome, InstallOutcome::Installed);
    assert_eq!(fx.exe().unwrap(), old.binary);
    assert_eq!(fx.receipt().unwrap(), installed.receipt);
    let unchanged = || (fx.exe().unwrap(), fx.receipt_raw().unwrap());
    let live = unchanged();
    let pkg = package(&fx, target, "2.0.0");
    for (fault, reason) in [
        ("identity", "package_identity_mismatch"),
        ("size", "package_size_mismatch"),
        ("manifest", "package_manifest_mismatch"),
        ("digest", "package_digest_mismatch"),
        ("truncated", "package_size_mismatch"),
        ("oversize", "package_size_mismatch"),
        ("stall", "package_timeout"),
    ] {
        let mut source = Publication::new(&pkg);
        match fault {
            "identity" => source.metadata = Publication::new(&old).metadata,
            "size" => {
                let mut meta: serde_json::Value = serde_json::from_slice(&source.metadata).unwrap();
                meta["integrity"]["size_bytes"] = 1.into();
                source.metadata = serde_json::to_vec(&meta).unwrap();
            }
            "stall" => source.stall = true,
            "manifest" => source.manifest.push(b'\n'),
            "digest" => source.archive[0] ^= 1,
            "truncated" => {
                source.archive.pop();
            }
            "oversize" => source.archive.push(0),
            _ => unreachable!(),
        }
        assert_eq!(
            drive(&fx, &pkg, &source, &fx.store, pending())
                .await
                .unwrap_err(),
            reason,
            "{fault}"
        );
        assert_eq!(unchanged(), live, "{fault}");
    }
    let absent = PublisherTrustStore::open(fx.base.join("absent"), Arc::new(Clock));
    assert_eq!(
        drive(&fx, &pkg, &Publication::new(&pkg), &absent, pending())
            .await
            .unwrap_err(),
        "trust_missing"
    );
    assert_eq!(unchanged(), live);

    let (cancel, stopped) = tokio::sync::oneshot::channel();
    let mut partial = Publication::new(&pkg);
    partial.stall = true;
    partial.hook = Mutex::new(Some(Box::new(|| cancel.send(()).unwrap())));
    assert_eq!(
        drive(&fx, &pkg, &partial, &fx.store, async {
            stopped.await.unwrap()
        })
        .await
        .unwrap_err(),
        "cancelled"
    );
    assert_eq!(unchanged(), live);
    let updated = drive(&fx, &pkg, &Publication::new(&pkg), &fx.store, pending())
        .await
        .unwrap();
    assert_eq!(updated.outcome, InstallOutcome::Updated);
    assert_eq!(fx.exe().unwrap(), pkg.binary);
    assert_eq!(fx.receipt().unwrap(), updated.receipt);
    let live = unchanged();

    // Change only the store's view of time in the middle of the transfer.
    let source = Publication::new(&old);
    let claims = TrustStateClaims::new(
        "fleet".into(),
        2,
        T0,
        T0 + 10,
        vec![PublisherEntry::new(fx.publisher.trusted_key(), T0, T0 + 10).unwrap()],
        vec![],
    )
    .unwrap();
    fx.store
        .apply(&sign_trust_state(&claims, &fx.root))
        .unwrap();
    // The last case has accumulated drift before acquisition starts.
    // At handoff, wall time and the store-open projection are both still
    // below expiry; only the acquisition-start projection reaches it.
    for (start_wall, start_mono, end_wall, end_mono) in [(0, 0, 11, 11), (9, 0, 8, 2), (9, 6, 8, 9)]
    {
        let clock = Arc::new(TransferClock::default());
        let store = PublisherTrustStore::open(fx.base.join("trust"), clock.clone());
        clock.wall_offset.store(start_wall, Ordering::SeqCst);
        clock.elapsed.store(start_mono, Ordering::SeqCst);
        *source.hook.lock().unwrap() = Some(Box::new(move || {
            clock.wall_offset.store(end_wall, Ordering::SeqCst);
            clock.elapsed.store(end_mono, Ordering::SeqCst);
        }));
        assert_eq!(
            drive(&fx, &old, &source, &store, pending())
                .await
                .unwrap_err(),
            "trust_expired",
            "start ({start_wall}, {start_mono}), end ({end_wall}, {end_mono})"
        );
        assert_eq!(unchanged(), live);
    }

    let revoke = Arc::clone(&fx);
    *source.hook.lock().unwrap() =
        Some(Box::new(move || revoke.trust(&[], &[&revoke.publisher], 3)));
    assert_eq!(
        drive(&fx, &old, &source, &fx.store, pending())
            .await
            .unwrap_err(),
        "trust_revoked"
    );
    assert_eq!(unchanged(), live);
}

#[tokio::test(start_paused = true)]
async fn acquisition_checks_cancellation_and_monotonic_deadlines_before_recovery() {
    let fx = Fx::new();
    let target = acquire::host_target().unwrap();
    let old = package(&fx, target, "1.0.0");
    drive(&fx, &old, &Publication::new(&old), &fx.store, pending())
        .await
        .unwrap();
    let pkg = package(&fx, target, "2.0.0");
    let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let interrupted: &[u8] = b"journal must not be read on refusal";
    std::fs::write(&journal, interrupted).unwrap();
    let before = fx.snapshot();
    let owner = Owner::current();
    let deploy = Dir::open_absolute(&fx.roots.deploy_dir, None, owner).unwrap();

    for (expected, during_trust, rewind) in [
        ("cancelled", false, false),
        ("start_deadline_passed", false, false),
        ("package_timeout", false, false),
        ("cancelled", true, false),
        ("start_deadline_passed", true, false),
        ("package_timeout", true, false),
        ("approval_refused", true, false),
        ("approval_refused", false, true),
    ] {
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let clock = Arc::new(TransferClock::default());
        let store = PublisherTrustStore::open(fx.base.join("trust"), clock.clone());
        let trigger_clock = clock.clone();
        let trigger: Hook = Box::new(move || {
            if expected == "cancelled" {
                stop.send(()).unwrap();
            } else if expected == "approval_refused" && !rewind {
                trigger_clock.wall_offset.store(10, Ordering::SeqCst);
            } else {
                let elapsed = Duration::from_secs(match expected {
                    "approval_refused" => {
                        trigger_clock.wall_offset.store(9, Ordering::SeqCst);
                        trigger_clock.elapsed.store(11, Ordering::SeqCst);
                        11
                    }
                    "start_deadline_passed" => 121,
                    _ => 300,
                });
                let advance = tokio::time::advance(elapsed);
                // The clock moves on the first poll, before advance yields.
                let _ = std::pin::pin!(advance)
                    .poll(&mut Context::from_waker(std::task::Waker::noop()));
            }
        });
        let trigger = Cell::new(Some(trigger));
        let source = Publication::new(&pkg);
        if rewind {
            *source.hook.lock().unwrap() = trigger.take();
        }
        let wall_reads = Cell::new(0);
        let plan_expiry = if expected == "approval_refused" {
            10
        } else {
            240
        };
        let evidence =
            Evidence::with_plan_expiry(pkg.op.clone(), now(), now().timestamp() + plan_expiry);
        let inst =
            Installer::for_target(fx.roots.clone(), Box::new(Shared(fx.probe.clone())), target)
                .with_clock(Box::new(Clock));
        let result = acquire::run(
            &evidence.signed(),
            &source,
            Local {
                stage_dir: &fx.base.join("incoming"),
                store: &store,
                installer: &inst,
                host: &fx.host,
                launch: &|| Ok(()),
            },
            async {
                if cancelled.await.is_err() {
                    // Dropping a sender that never requested cancellation
                    // must not make this future ready.
                    pending::<()>().await;
                }
            },
            || {
                let read = wall_reads.get();
                wall_reads.set(read + 1);
                if read == 2 && !rewind {
                    assert!(
                        FileLock::acquire(&deploy, LOCK_NAME, owner, Duration::ZERO)
                            .unwrap()
                            .is_none()
                    );
                    let trigger = trigger.take().unwrap();
                    if during_trust {
                        *clock.on_wall_read.lock().unwrap() = Some(trigger);
                    } else {
                        trigger();
                        if expected == "start_deadline_passed" {
                            return now() - chrono::TimeDelta::milliseconds(1);
                        }
                    }
                }
                now() + chrono::TimeDelta::seconds(clock.wall_offset.load(Ordering::SeqCst) as i64)
            },
        )
        .await;
        assert_eq!(
            result.unwrap_err(),
            expected,
            "during trust: {during_trust}, rewind: {rewind}"
        );
        assert_eq!(fx.snapshot(), before);
        assert_eq!(std::fs::read(&journal).unwrap(), interrupted);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn handoff_leaves_the_runtime_worker_available() {
    let install = tokio::spawn(async {
        let fx = Fx::new();
        let target = acquire::host_target().unwrap();
        let pkg = package(&fx, target, "1.0.0");
        let stage = fx.base.join("incoming");
        std::fs::create_dir(&stage).unwrap();
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o700)).unwrap();
        let evidence = Evidence::new(pkg.op.clone(), now());
        let inst =
            Installer::for_target(fx.roots.clone(), Box::new(Shared(fx.probe.clone())), target)
                .with_clock(Box::new(Clock));
        let reads = Cell::new(0);
        let result = acquire::run(
            &evidence.signed(),
            &Publication::new(&pkg),
            Local {
                stage_dir: &stage,
                store: &fx.store,
                installer: &inst,
                host: &fx.host,
                launch: &|| Ok(()),
            },
            pending(),
            move || {
                let read = reads.get();
                reads.set(read + 1);
                if read == 2 {
                    let (send, recv) = std::sync::mpsc::channel();
                    tokio::spawn(async move { send.send(()).unwrap() });
                    recv.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                now()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.outcome, InstallOutcome::Installed);
        assert_eq!(fx.exe().unwrap(), pkg.binary);
    });
    install.await.unwrap();
}
