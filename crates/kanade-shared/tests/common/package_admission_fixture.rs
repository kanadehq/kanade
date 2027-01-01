use super::shared::artifact::{
    ArtifactIdentity, ArtifactIntegrity, ArtifactRole, DistroAbi, PackageFormat, TargetArch,
    TargetOs,
};
use super::shared::package_admission::CompatibilityPolicy;
use super::shared::package_admission::{
    AdmissionError, AdmissionRequest, AdmittedPackage, admit_package,
};
use super::shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
use super::shared::publisher_trust::PublisherTrustStore;

pub(super) const BYTES: &[u8] = b"package bytes";
const PACKAGE_ID: &str = "com.kanade.cli";

pub(super) fn identity(version: &str) -> ArtifactIdentity {
    ArtifactIdentity::new(
        ArtifactRole::Cli,
        version.parse().unwrap(),
        TargetOs::Macos,
        TargetArch::Aarch64,
        DistroAbi::Darwin,
        PackageFormat::TarGz,
    )
    .unwrap()
}

pub(super) fn policy(os_version: &str, caps: &[&str]) -> CompatibilityPolicy {
    CompatibilityPolicy::new(
        TargetOs::Macos,
        TargetArch::Aarch64,
        os_version.into(),
        caps.iter().map(|s| (*s).to_owned()).collect(),
    )
    .unwrap()
}

pub(super) fn manifest(k: &PublisherSigningKey, id: ArtifactIdentity, bytes: &[u8]) -> Vec<u8> {
    let claims = ManifestClaims::new(
        id,
        PACKAGE_ID.into(),
        "14.0".into(),
        vec!["a_cap".into()],
        ArtifactIntegrity::of(bytes),
    )
    .unwrap();
    sign_manifest(claims, k).to_canonical_bytes()
}

#[cfg_attr(
    windows,
    allow(dead_code, reason = "used by the elevated Gate 4 harness")
)]
pub(super) fn admit(
    store: &PublisherTrustStore,
    manifest: &[u8],
    artifact: &[u8],
    id: &ArtifactIdentity,
    policy: &CompatibilityPolicy,
) -> Result<AdmittedPackage, AdmissionError> {
    admit_package(
        store,
        &AdmissionRequest {
            manifest_bytes: manifest,
            artifact_bytes: artifact,
            expected_identity: id,
            expected_integrity: &ArtifactIntegrity::of(BYTES),
            expected_package_id: PACKAGE_ID,
            policy,
        },
    )
}
