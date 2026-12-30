//! Internal boundary only. A `PackageSource` supplies untrusted bytes, not
//! authority. Nothing in the running agent constructs or calls this path.

pub(super) mod binding;
pub(super) mod source;

use std::path::Path;

use chrono::{DateTime, Utc};

use super::model::{CliTarget, InstallReport};
use binding::SignedDeployment;
use source::PackageSource;

pub(super) struct Local<'a> {
    pub stage_dir: &'a Path,
    #[cfg(unix)]
    pub store: &'a kanade_shared::publisher_trust::PublisherTrustStore,
    #[cfg(unix)]
    pub installer: &'a super::txn::Installer,
    #[cfg(unix)]
    pub host: &'a super::model::HostInfo,
}

pub(super) fn host_target() -> Option<CliTarget> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(CliTarget::LinuxX64),
        ("linux", "aarch64") => Some(CliTarget::LinuxArm64),
        ("macos", "aarch64") => Some(CliTarget::MacosArm64),
        _ => None,
    }
}

pub(super) async fn acquire(
    signed: &SignedDeployment<'_>,
    source: &impl PackageSource,
    local: Local<'_>,
    cancel: impl Future<Output = ()>,
) -> Result<InstallReport, &'static str> {
    run(signed, source, local, cancel, Utc::now).await
}

pub(super) async fn run(
    signed: &SignedDeployment<'_>,
    source: &impl PackageSource,
    local: Local<'_>,
    cancel: impl Future<Output = ()>,
    now: impl Fn() -> DateTime<Utc>,
) -> Result<InstallReport, &'static str> {
    let target = host_target().ok_or("unsupported_platform")?;
    let bound = signed.verify(now()).map_err(|e| e.code())?;
    if !target.matches(&bound.spec().artifact_identity) {
        return Err("target_mismatch");
    }
    #[cfg(unix)]
    {
        let (manifest, archive) = tokio::select! {
            biased;
            () = cancel => return Err("cancelled"),
            result = source::fetch(source, bound.spec(), local.stage_dir) => result.map_err(|e| e.code())?,
        };
        let inputs = super::admit::InstallInputs {
            operation: bound.operation(),
            manifest_bytes: &manifest,
            artifact_bytes: &archive,
            host: local.host,
        };
        local
            .installer
            .install_acquired(local.store, &inputs, signed.approval, signed.exec, || {
                let current = now();
                if kanade_shared::wire::start_deadline_passed(bound.start_deadline(), current) {
                    return Err(super::model::InstallError::StartDeadline);
                }
                signed
                    .verify(current)
                    .map(|_| ())
                    .map_err(|e| super::model::InstallError::Approval(e.code().into()))
            })
            .map_err(|e| e.code())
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
