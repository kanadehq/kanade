use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

#[derive(Default)]
struct MovingClock {
    wall_offset: AtomicU64,
    elapsed: AtomicU64,
}

impl WallClock for MovingClock {
    fn unix_now(&self) -> u64 {
        T0 + self.wall_offset.load(Ordering::SeqCst)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.elapsed.load(Ordering::SeqCst))
    }
}

#[test]
fn handoff_rechecks_revocation_expiry_and_clock_before_journal_recovery() {
    for (reason, change_at) in [
        ("trust_revoked", 1),
        ("trust_revoked", 2),
        ("trust_expired", 1),
        ("trust_clock_uncertain", 1),
    ] {
        let fx = Fx::new();
        fx.ok(&Pkg::new(&fx, "1.0.0"));
        let upgrade = Pkg::new(&fx, "2.0.0");
        let before = fx.snapshot();
        let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let interrupted: &[u8] = b"journal must not be read or recovered on refusal";
        std::fs::write(&journal, interrupted).unwrap();
        let clock = Arc::new(MovingClock::default());
        let store = PublisherTrustStore::open(fx.base.join("trust"), clock.clone());
        let checks = Cell::new(0);
        let error = fx
            .installer()
            .install_acquired(
                &store.begin_acquisition().unwrap(),
                &upgrade.inputs(&fx.host),
                &upgrade.approval(),
                &upgrade.exec(),
                |check| {
                    if check == HandoffCheck::AfterTrust {
                        return Ok(());
                    }
                    checks.set(checks.get() + 1);
                    if checks.get() != change_at {
                        return Ok(());
                    }
                    match reason {
                        "trust_revoked" => fx.trust(&[&key(3)], &[&fx.publisher], 2),
                        "trust_expired" => {
                            clock.wall_offset.store(30 * DAY, Ordering::SeqCst);
                            clock.elapsed.store(30 * DAY, Ordering::SeqCst);
                        }
                        _ => clock.elapsed.store(DAY, Ordering::SeqCst),
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.code(), reason, "guard call {change_at}");
        assert_eq!(checks.get(), change_at);
        assert_eq!(fx.snapshot(), before);
        assert_eq!(std::fs::read(journal).unwrap(), interrupted);
    }
}

#[test]
fn command_deadline_passing_at_lock_acquisition_preserves_the_installed_pair() {
    let fx = Fx::new();
    fx.ok(&Pkg::new(&fx, "1.0.0"));
    let upgrade = Pkg::new(&fx, "2.0.0");
    let before = fx.snapshot();
    let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let interrupted: &[u8] = b"do not recover after deadline";
    std::fs::write(&journal, interrupted).unwrap();
    let checked = Cell::new(false);
    let error = fx
        .installer()
        .install_acquired(
            &fx.store.begin_acquisition().unwrap(),
            &upgrade.inputs(&fx.host),
            &upgrade.approval(),
            &upgrade.exec(),
            |_| {
                if checked.replace(true) {
                    Err(InstallError::StartDeadline)
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
    assert_eq!(error, InstallError::StartDeadline);
    assert_eq!(fx.snapshot(), before);
    assert_eq!(std::fs::read(journal).unwrap(), interrupted);
}

#[test]
fn missing_and_corrupt_local_trust_are_distinct_and_never_create_install_state() {
    let fx = Fx::new();
    let pkg = Pkg::new(&fx, "1.0.0");
    let missing = fx.base.join("absent");
    let empty_store = PublisherTrustStore::open_system(&missing);
    std::fs::write(fx.base.join("trust/state.json"), b"damaged").unwrap();
    for (store, code) in [
        (&empty_store, "trust_missing"),
        (&fx.store, "trust_corrupt"),
    ] {
        let err = fx
            .installer()
            .install_acquired(
                &store.begin_acquisition().unwrap(),
                &pkg.inputs(&fx.host),
                &pkg.approval(),
                &pkg.exec(),
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(err.code(), code);
        assert_untouched(&fx);
        assert!(!missing.exists());
    }
}
