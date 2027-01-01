//! Runtime readiness for authenticated native deployment.

use kanade_shared::wire::{
    DeployCapabilities, DeployHandler, OPERATION_DEPLOY_CLI, TYPED_DEPLOY_CONTRACT_V1,
};
use tokio::sync::watch;

#[derive(Default)]
pub(crate) struct State {
    worker: bool,
    receiver: bool,
}

impl State {
    pub(crate) fn ready(&self) -> bool {
        self.worker && self.receiver
    }
}

pub(crate) type Readiness = watch::Sender<State>;

#[derive(Clone, Copy)]
pub(crate) enum Part {
    #[cfg(any(unix, test))]
    Worker,
    Receiver,
}

impl Part {
    pub(crate) fn activate(self, state: Readiness) -> Active {
        self.set(&state, true);
        Active { part: self, state }
    }

    fn set(self, state: &Readiness, active: bool) {
        state.send_if_modified(|state| {
            let was_ready = state.ready();
            match self {
                #[cfg(any(unix, test))]
                Self::Worker => state.worker = active,
                Self::Receiver => state.receiver = active,
            }
            state.ready() != was_ready
        });
    }
}

/// Losing either task (including cancellation or panic) withdraws readiness.
pub(crate) struct Active {
    part: Part,
    state: Readiness,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.part.set(&self.state, false);
    }
}

pub(crate) fn capabilities(ready: bool) -> DeployCapabilities {
    let mut report = DeployCapabilities::from_handlers(&[]);
    if ready && let Some(target) = crate::native_install::acquire::host_target() {
        let (os, arch, _) = target.platform();
        report.handlers.push(DeployHandler::new(
            TYPED_DEPLOY_CONTRACT_V1,
            OPERATION_DEPLOY_CLI,
            os,
            arch,
        ));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_appears_only_with_both_live_tasks_and_is_withdrawn_on_drop() {
        let (tx, mut rx) = watch::channel(State::default());
        let worker = Part::Worker.activate(tx.clone());
        assert!(!rx.borrow().ready());
        assert!(!rx.has_changed().unwrap());

        let receiver = Part::Receiver.activate(tx.clone());
        assert!(rx.has_changed().unwrap());
        let report = capabilities(rx.borrow_and_update().ready());
        if let Some(host) = crate::native_install::acquire::host_target() {
            let (os, arch, _) = host.platform();
            assert_eq!(report.handlers.len(), 1);
            assert!(report.supports(OPERATION_DEPLOY_CLI, os, arch));
        } else {
            assert!(report.handlers.is_empty());
        }

        drop(worker);
        assert!(rx.has_changed().unwrap());
        assert!(
            capabilities(rx.borrow_and_update().ready())
                .handlers
                .is_empty()
        );
        let _worker = Part::Worker.activate(tx);
        assert!(rx.borrow_and_update().ready());
        drop(receiver);
        assert!(rx.has_changed().unwrap());
        assert!(!rx.borrow_and_update().ready());
    }
}
