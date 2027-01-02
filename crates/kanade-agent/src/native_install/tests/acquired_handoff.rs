use std::cell::{Cell, RefCell};

use super::*;

#[test]
fn handoff_rechecks_before_and_after_the_lock_and_before_journal_recovery() {
    for refuse_at in [HandoffCheck::BeforeLock, HandoffCheck::AfterLock] {
        let fx = Fx::new();
        fx.ok(&Pkg::new("1.0.0"));
        let upgrade = Pkg::new("2.0.0");
        let before = fx.snapshot();
        let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let interrupted: &[u8] = b"journal must not be read or recovered on refusal";
        std::fs::write(&journal, interrupted).unwrap();
        let seen = RefCell::new(Vec::new());
        let error = fx
            .installer()
            .install_acquired(
                &upgrade.inputs(&fx.host),
                &upgrade.approval(),
                &upgrade.exec(),
                |check| {
                    seen.borrow_mut().push(check);
                    if check == refuse_at {
                        Err(InstallError::Approval("key_unknown".into()))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
        assert_eq!(error, InstallError::Approval("key_unknown".into()));
        let expected: &[HandoffCheck] = match refuse_at {
            HandoffCheck::BeforeLock => &[HandoffCheck::BeforeLock],
            HandoffCheck::AfterLock => &[HandoffCheck::BeforeLock, HandoffCheck::AfterLock],
        };
        assert!(*seen.borrow() == expected);
        assert_eq!(fx.snapshot(), before);
        assert_eq!(std::fs::read(journal).unwrap(), interrupted);
    }
}

#[test]
fn command_deadline_passing_at_lock_acquisition_preserves_the_installed_pair() {
    let fx = Fx::new();
    fx.ok(&Pkg::new("1.0.0"));
    let upgrade = Pkg::new("2.0.0");
    let before = fx.snapshot();
    let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let interrupted: &[u8] = b"do not recover after deadline";
    std::fs::write(&journal, interrupted).unwrap();
    let checked = Cell::new(false);
    let error = fx
        .installer()
        .install_acquired(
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
