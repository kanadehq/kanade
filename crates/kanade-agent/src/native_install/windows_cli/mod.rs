//! Isolated Windows admin CLI installer. No agent dispatch path calls this module.

mod archive;
mod fs;
mod probe;
mod transaction;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::Result;
use kanade_shared::artifact::{
    ArtifactIntegrity, ArtifactRole, DistroAbi, PackageFormat, TargetArch, TargetOs,
};
use kanade_shared::package_admission::{
    AdmissionRequest, AdmittedPackage, CompatibilityPolicy, admit_package,
};
use kanade_shared::typed_operation::TypedOperation;
use uuid::Uuid;

use super::model::{
    Approval, ExecContext, HostInfo, InstallError, ResultRecord, SystemClock, WallClock,
};
use super::probe::VersionProbe;
use archive::MAX_ARCHIVE_BYTES;
use fs::{Dir, FileId, Layout};

const LOCK: &str = "deploy.lock";

pub(super) struct Installer {
    layout: Arc<Layout>,
    clock: Arc<dyn WallClock>,
    target: String,
    policy: CompatibilityPolicy,
    probe: Box<dyn VersionProbe>,
    #[cfg(test)]
    interrupt: Option<(transaction::Phase, bool)>,
}

pub(super) struct Request<'a> {
    pub operation: &'a TypedOperation,
    pub manifest: &'a [u8],
    pub artifact: &'a [u8],
    pub exec: &'a ExecContext,
}

impl Installer {
    /// `target` and `host` are trusted local agent observations, not supplied by
    /// the deployment request. Only known folders may supply production paths.
    pub(super) fn system(target: String, host: HostInfo) -> Result<Self> {
        use windows::Win32::System::SystemInformation::{
            IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

        let mut native = IMAGE_FILE_MACHINE::default();
        let mut process = IMAGE_FILE_MACHINE::default();
        // SAFETY: current-process pseudo-handle and two writable machine codes.
        unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native))? };
        anyhow::ensure!(
            native == IMAGE_FILE_MACHINE_AMD64,
            "native AMD64 Windows is required"
        );
        Self::open(
            Layout::system()?,
            target,
            host,
            Arc::new(SystemClock),
            Box::new(probe::WindowsProbe),
        )
    }

    fn open(
        layout: Layout,
        target: String,
        host: HostInfo,
        clock: Arc<dyn WallClock>,
        probe: Box<dyn VersionProbe>,
    ) -> Result<Self> {
        let policy = CompatibilityPolicy::new(
            TargetOs::Windows,
            TargetArch::X86_64,
            host.os_version,
            host.capabilities,
        )?;
        Ok(Self {
            layout: Arc::new(layout),
            clock,
            target,
            policy,
            probe,
            #[cfg(test)]
            interrupt: None,
        })
    }

    /// Obtain current approval evidence under the same local lease as admission
    /// and mutation. Callers must not try to reenter this installer from `approval`.
    pub(super) fn apply(
        &self,
        req: &Request<'_>,
        approval: impl Fn() -> Result<Approval, InstallError>,
    ) -> ResultRecord {
        transaction::result_record(self.apply_inner(req, &approval))
    }

    /// Restore an interrupted transaction without depending on deployment
    /// approval. Never promotes an interrupted new installation.
    pub(super) fn recover(&self) -> Result<Option<String>, InstallError> {
        let _lock = self.lease()?;
        self.recover_locked()
    }

    fn lease(&self) -> Result<std::fs::File, InstallError> {
        let lock = self.layout.locks.lock(LOCK).map_err(|e| {
            if fs::contention(&e) {
                InstallError::LockTimeout
            } else {
                InstallError::io("deploy lock", e)
            }
        })?;
        self.layout.retry_aborted_writes();
        Ok(lock)
    }

    fn approve(
        &self,
        req: &Request<'_>,
        approval: &impl Fn() -> Result<Approval, InstallError>,
    ) -> Result<Approval, InstallError> {
        let current = approval()?;
        if current.target() != self.target || current.adoption().is_some() {
            return Err(InstallError::Approval(
                "target differs or Windows CLI adoption was requested".into(),
            ));
        }
        let now = i64::try_from(self.clock.unix_now())
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| InstallError::Approval("wall clock unavailable".into()))?;
        current.validate(req.operation, req.exec, now)?;
        Ok(current)
    }

    fn admit(&self, req: &Request<'_>) -> Result<AdmittedPackage, InstallError> {
        let TypedOperation::DeployCli(spec) = req.operation else {
            return Err(InstallError::Unsupported(
                "only deploy_cli is supported".into(),
            ));
        };
        req.operation.validate().map_err(InstallError::Admission)?;
        let id = &spec.artifact_identity;
        if (id.role(), id.os(), id.arch(), id.distro_abi(), id.format())
            != (
                ArtifactRole::Cli,
                TargetOs::Windows,
                TargetArch::X86_64,
                DistroAbi::Msvc,
                PackageFormat::Zip,
            )
            || spec.adopt_existing_cli
        {
            return Err(InstallError::Unsupported(
                "expected a Windows x86_64/MSVC CLI ZIP without adoption".into(),
            ));
        }
        if spec.artifact_size_bytes > MAX_ARCHIVE_BYTES
            || req.artifact.len() as u64 > MAX_ARCHIVE_BYTES
        {
            return Err(InstallError::Admission("ZIP exceeds the size limit".into()));
        }
        let admitted = admit_package(&AdmissionRequest {
            manifest_bytes: req.manifest,
            artifact_bytes: req.artifact,
            expected_identity: id,
            expected_integrity: &ArtifactIntegrity {
                sha256: spec.artifact_sha256,
                size_bytes: spec.artifact_size_bytes,
            },
            expected_package_id: &spec.package_id,
            policy: &self.policy,
        })
        .map_err(|e| InstallError::Admission(e.to_string()))?;
        req.operation
            .check_admission(&admitted)
            .map_err(InstallError::Admission)?;
        Ok(admitted)
    }

    fn reauthorize(
        &self,
        req: &Request<'_>,
        approval: &impl Fn() -> Result<Approval, InstallError>,
        original: &Approval,
    ) -> Result<(), InstallError> {
        let current = self.approve(req, approval)?;
        if current.plan_digest() != original.plan_digest() {
            return Err(InstallError::Approval("approved plan changed".into()));
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("replacement was not published")]
struct NotPublished;

/// A synced private file is published with a same-volume rename. Never remove
/// any name other than the exact temporary file created by this call.
fn persist(dir: &Dir, name: &str, bytes: &[u8], previous: Option<FileId>) -> Result<FileId> {
    let tmp = format!("{}.tmp", Uuid::new_v4());
    let id = dir
        .write_new(&tmp, bytes)
        .map_err(|e| e.context(NotPublished))?;
    if let Err(e) = dir.rename(&tmp, id, dir, name, previous) {
        // If the exact source still exists, the move did not publish it,
        // even when an exclusive reader prevents inspecting the destination.
        if let fs::OpenDelete::Ready(candidate) = dir.open_delete(&tmp)
            && candidate.id() == id
        {
            dir.discard(&tmp, candidate);
            return Err(e.context(NotPublished));
        }
        return Err(e);
    }
    Ok(id)
}
