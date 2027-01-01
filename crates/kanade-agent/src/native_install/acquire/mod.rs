//! Acquisition of an approved admin CLI package. A `PackageSource` supplies
//! untrusted bytes, not authority. The running Agent reaches this path only
//! through `typed_deploy` behind its local opt-in.

pub(crate) mod binding;
pub(crate) mod source;

use std::path::Path;

use chrono::{DateTime, Utc};

use super::model::{CliTarget, InstallReport};
use binding::SignedDeployment;
use source::PackageSource;

pub(crate) struct Local<'a> {
    pub stage_dir: &'a Path,
    #[cfg(unix)]
    pub store: &'a kanade_shared::publisher_trust::PublisherTrustStore,
    #[cfg(unix)]
    pub installer: &'a super::txn::Installer,
    #[cfg(unix)]
    pub host: &'a super::model::HostInfo,
    /// Runs once, after the package is fetched and immediately before the
    /// installer is entered: the caller's durable "launching" record. An
    /// error stops the run before anything on the install path is touched.
    #[cfg(unix)]
    pub launch: &'a (dyn Fn() -> Result<(), &'static str> + Sync),
}

pub(crate) fn host_target() -> Option<CliTarget> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(CliTarget::LinuxX64),
        ("linux", "aarch64") => Some(CliTarget::LinuxArm64),
        ("macos", "aarch64") => Some(CliTarget::MacosArm64),
        _ => None,
    }
}

pub(crate) async fn acquire(
    signed: &SignedDeployment<'_>,
    source: &impl PackageSource,
    local: Local<'_>,
    cancel: impl Future<Output = ()>,
) -> Result<InstallReport, &'static str> {
    run(signed, source, local, cancel, Utc::now).await
}

pub(crate) async fn run(
    signed: &SignedDeployment<'_>,
    source: &impl PackageSource,
    local: Local<'_>,
    cancel: impl Future<Output = ()>,
    now: impl Fn() -> DateTime<Utc>,
) -> Result<InstallReport, &'static str> {
    let target = host_target().ok_or("unsupported_platform")?;
    #[cfg(unix)]
    let started = tokio::time::Instant::now();
    let checked_at = now();
    let bound = signed.verify(checked_at).map_err(|e| e.code())?;
    if !target.matches(&bound.spec().artifact_identity) {
        return Err("target_mismatch");
    }
    #[cfg(unix)]
    {
        use std::task::{Context, Waker};

        use super::model::InstallError;
        use super::txn::HandoffCheck;

        let trust = local
            .store
            .begin_acquisition()
            .map_err(|e| InstallError::ManagedTrust(e.into()).code())?;

        // Anchor the start window and acquisition budget to the first check.
        let start_window = (bound.start_deadline() - checked_at)
            .to_std()
            .map_err(|_| InstallError::StartDeadline.code())?;
        // The signed job timeout bounds the run, within the transport's own cap.
        let end = started + source::TOTAL.min(bound.timeout());
        let mut cancel = std::pin::pin!(cancel);
        let (manifest, archive) = tokio::select! {
            biased;
            () = &mut cancel => return Err("cancelled"),
            result = source::fetch(source, bound.spec(), local.stage_dir, end) => result.map_err(|e| e.code())?,
        };
        let inputs = super::admit::InstallInputs {
            operation: bound.operation(),
            manifest_bytes: &manifest,
            artifact_bytes: &archive,
            host: local.host,
        };
        let guard = |check| {
            let current = now();
            let verified = (check == HandoffCheck::BeforeTrust).then(|| signed.verify(current));
            // Poll once without waiting, including after the final trust read.
            if cancel
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
            {
                return Err(InstallError::AcquisitionCancelled);
            }
            let monotonic = tokio::time::Instant::now();
            if monotonic >= end {
                return Err(InstallError::AcquisitionTimeout);
            }
            let elapsed = monotonic - started;
            if elapsed > start_window
                || kanade_shared::wire::start_deadline_passed(bound.start_deadline(), current)
            {
                return Err(InstallError::StartDeadline);
            }
            if bound.plan_expired(current, elapsed) {
                return Err(InstallError::Approval(
                    binding::BindingError::Expired.code().into(),
                ));
            }
            if let Some(result) = verified {
                result.map_err(|e| InstallError::Approval(e.code().into()))?;
            }
            Ok(())
        };
        let handoff = || {
            (local.launch)()?;
            local
                .installer
                .install_acquired(&trust, &inputs, signed.approval(), signed.exec(), guard)
                .map_err(|e| {
                    // The reported reason is the code; the log keeps the
                    // detail (which directory, and why) for the operator.
                    tracing::warn!(code = e.code(), error = %e, "admin CLI install stopped");
                    e.code()
                })
        };

        // The daemon uses a multithreaded runtime. Hand its worker back while
        // waiting on the installer, but keep the install scoped to this poll:
        // dropping the caller cannot detach a running transaction.
        #[cfg(test)]
        if tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::CurrentThread
        {
            // Paused-time fixtures require a current-thread runtime.
            return handoff();
        }
        tokio::task::block_in_place(handoff)
    }
    #[cfg(not(unix))]
    {
        let _ = (source, local, cancel);
        Err("unsupported_platform")
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use binding::test_support::{Evidence, cli_operation};
    use kanade_shared::artifact::ArtifactIdentity;
    use source::{Body, FetchError, Part};

    struct NoReads;
    impl PackageSource for NoReads {
        async fn open(&self, _: &ArtifactIdentity, _: Part) -> Result<Body, FetchError> {
            panic!("Windows attempted package acquisition")
        }
    }

    #[tokio::test]
    async fn windows_refuses_without_fetching_or_writing() {
        let root = tempfile::tempdir().unwrap();
        let evidence = Evidence::new(cli_operation(), Utc::now());
        let result = acquire(
            &evidence.signed(),
            &NoReads,
            Local {
                stage_dir: root.path(),
            },
            std::future::pending(),
        )
        .await;
        assert_eq!(result.unwrap_err(), "unsupported_platform");
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }
}
