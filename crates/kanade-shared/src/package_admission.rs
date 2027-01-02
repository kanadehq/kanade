//! Agent-side admission of a package against its manifest (SPEC §2.13.4.3).
//!
//! [`admit_package`] answers one question — "is this exact artifact the one
//! the request names, described by the manifest the request names, and is it
//! compatible with this host?" — and nothing more. All of these must hold:
//!
//! 1. the artifact bytes equal the externally expected size and SHA-256 (the
//!    expectation comes from the request being served, never from the
//!    manifest or the package);
//! 2. the manifest parses strictly and [`verify`] succeeds against the
//!    externally expected full [`ArtifactIdentity`] and the observed
//!    integrity;
//! 3. the manifest's `package_id` is the expected one;
//! 4. the host satisfies the manifest's compatibility claims: platform,
//!    numeric minimum OS version, and required agent capabilities.
//!
//! The result, [`AdmittedPackage`], is evidence bound to that identity and
//! the artifact and manifest digests. It is **not** an install
//! authorisation: the authority to install comes only from a verified
//! Backend command naming those digests, and typed handlers still need their
//! own privilege checks.

use sha2::{Digest, Sha256};

use crate::artifact::{ArtifactIdentity, ArtifactIntegrity, TargetArch, TargetOs};
use crate::package_manifest::{ManifestClaims, ManifestError, validate_min_os_version, verify};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionError {
    #[error("manifest verification failed: {0}")]
    Manifest(#[from] ManifestError),
    #[error("manifest package_id differs from the expected package_id")]
    PackageIdMismatch,
    #[error("package targets a different platform than this host")]
    PlatformMismatch,
    #[error("host OS version is below the package's min_os_version")]
    OsVersionTooLow,
    #[error("host lacks required agent capability {0:?}")]
    MissingCapability(String),
    #[error("invalid compatibility policy: {0}")]
    Policy(String),
}

/// What this host offers. Required for every admission: there is no way to
/// skip compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityPolicy {
    os: TargetOs,
    arch: TargetArch,
    os_version: String,
    capabilities: Vec<String>,
}

impl CompatibilityPolicy {
    /// `os_version` uses the manifest's `min_os_version` syntax.
    pub fn new(
        os: TargetOs,
        arch: TargetArch,
        os_version: String,
        capabilities: Vec<String>,
    ) -> Result<Self, AdmissionError> {
        validate_min_os_version(&os_version)
            .map_err(|_| AdmissionError::Policy("os_version syntax".into()))?;
        Ok(Self {
            os,
            arch,
            os_version,
            capabilities,
        })
    }

    fn check(&self, claims: &ManifestClaims) -> Result<(), AdmissionError> {
        let id = claims.identity();
        if id.os() != self.os || id.arch() != self.arch {
            return Err(AdmissionError::PlatformMismatch);
        }
        if version_parts(&self.os_version) < version_parts(claims.min_os_version()) {
            return Err(AdmissionError::OsVersionTooLow);
        }
        if let Some(missing) = claims
            .required_agent_capabilities()
            .iter()
            .find(|c| !self.capabilities.contains(c))
        {
            return Err(AdmissionError::MissingCapability(missing.clone()));
        }
        Ok(())
    }
}

/// Numeric dotted version padded to 4 groups (so `14` == `14.0.0.0`).
fn version_parts(v: &str) -> [u64; 4] {
    let mut out = [0u64; 4];
    for (slot, part) in out.iter_mut().zip(v.split('.')) {
        *slot = part.parse().unwrap_or(0);
    }
    out
}

/// Everything the caller must supply from outside the package.
pub struct AdmissionRequest<'a> {
    pub manifest_bytes: &'a [u8],
    pub artifact_bytes: &'a [u8],
    pub expected_identity: &'a ArtifactIdentity,
    pub expected_integrity: &'a ArtifactIntegrity,
    pub expected_package_id: &'a str,
    pub policy: &'a CompatibilityPolicy,
}

/// Evidence binding one exact artifact and manifest. No public constructor;
/// not an install authorisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedPackage {
    claims: ManifestClaims,
    manifest_sha256: [u8; 32],
}

impl AdmittedPackage {
    /// SHA-256 of the exact manifest bytes checked during admission.
    pub fn manifest_sha256(&self) -> &[u8; 32] {
        &self.manifest_sha256
    }
    pub fn claims(&self) -> &ManifestClaims {
        &self.claims
    }
    pub fn identity(&self) -> &ArtifactIdentity {
        self.claims.identity()
    }
    pub fn integrity(&self) -> &ArtifactIntegrity {
        self.claims.integrity()
    }
}

/// Fails closed: any error means "do not admit this package". Unrelated
/// agent operation never calls this and is unaffected.
pub fn admit_package(req: &AdmissionRequest<'_>) -> Result<AdmittedPackage, AdmissionError> {
    let observed = ArtifactIntegrity::of(req.artifact_bytes);
    if observed.size_bytes != req.expected_integrity.size_bytes {
        return Err(ManifestError::SizeMismatch.into());
    }
    if observed.sha256 != req.expected_integrity.sha256 {
        return Err(ManifestError::DigestMismatch.into());
    }
    let claims = verify(req.manifest_bytes, req.expected_identity, &observed)?;
    if claims.package_id() != req.expected_package_id {
        return Err(AdmissionError::PackageIdMismatch);
    }
    req.policy.check(&claims)?;
    Ok(AdmittedPackage {
        manifest_sha256: Sha256::digest(req.manifest_bytes).into(),
        claims,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{ArtifactRole, ArtifactSha256, DistroAbi, PackageFormat};
    use crate::typed_operation::{DeployCliSpec, TypedOperation};

    const BYTES: &[u8] = b"package bytes";
    const PACKAGE_ID: &str = "com.kanade.cli";

    fn identity(version: &str) -> ArtifactIdentity {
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

    fn policy(os_version: &str, caps: &[&str]) -> CompatibilityPolicy {
        CompatibilityPolicy::new(
            TargetOs::Macos,
            TargetArch::Aarch64,
            os_version.into(),
            caps.iter().map(|s| (*s).to_owned()).collect(),
        )
        .unwrap()
    }

    fn manifest(id: ArtifactIdentity, bytes: &[u8]) -> Vec<u8> {
        ManifestClaims::new(
            id,
            PACKAGE_ID.into(),
            "14.0".into(),
            vec!["a_cap".into()],
            ArtifactIntegrity::of(bytes),
        )
        .unwrap()
        .to_canonical_bytes()
    }

    fn admit(
        manifest: &[u8],
        artifact: &[u8],
        id: &ArtifactIdentity,
        policy: &CompatibilityPolicy,
    ) -> Result<AdmittedPackage, AdmissionError> {
        admit_package(&AdmissionRequest {
            manifest_bytes: manifest,
            artifact_bytes: artifact,
            expected_identity: id,
            expected_integrity: &ArtifactIntegrity::of(BYTES),
            expected_package_id: PACKAGE_ID,
            policy,
        })
    }

    #[test]
    fn matching_package_is_admitted_and_bound_to_the_exact_manifest_bytes() {
        let id = identity("1.2.3");
        let m = manifest(id.clone(), BYTES);
        let pol = policy("14.2.1", &["a_cap", "z"]);
        let a = admit(&m, BYTES, &id, &pol).unwrap();
        assert_eq!(a.manifest_sha256(), &<[u8; 32]>::from(Sha256::digest(&m)));
        let other = admit(m.strip_suffix(b"\n").unwrap(), BYTES, &id, &pol).unwrap();
        assert_eq!(a.claims(), other.claims());
        assert_ne!(a.manifest_sha256(), other.manifest_sha256());
        assert_eq!(a.identity(), &id);
    }

    #[test]
    fn typed_binding_checks_real_admission_and_every_external_reference() {
        let id = identity("1.2.3");
        let bytes = manifest(id.clone(), BYTES);
        let admitted = admit(&bytes, BYTES, &id, &policy("14.0", &["a_cap"])).unwrap();
        let spec = DeployCliSpec {
            package_object_key: id.app_package_key().unwrap(),
            artifact_identity: id,
            artifact_sha256: admitted.integrity().sha256,
            artifact_size_bytes: admitted.integrity().size_bytes,
            package_id: PACKAGE_ID.into(),
            manifest_sha256: ArtifactSha256::of(&bytes),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        };
        TypedOperation::DeployCli(spec.clone())
            .check_admission(&admitted)
            .unwrap();
        for field in ["size", "sha", "package_id", "manifest", "identity", "key"] {
            let mut bad = spec.clone();
            match field {
                "size" => bad.artifact_size_bytes += 1,
                "sha" => bad.artifact_sha256 = ArtifactSha256::of(b"different"),
                "package_id" => bad.package_id = "com.other.cli".into(),
                "manifest" => bad.manifest_sha256 = ArtifactSha256::of(b"different"),
                "identity" => {
                    bad.artifact_identity = identity("1.2.4");
                    bad.package_object_key = bad.artifact_identity.app_package_key().unwrap();
                }
                "key" => bad.package_object_key = "wrong/key".into(),
                _ => unreachable!(),
            }
            assert!(
                TypedOperation::DeployCli(bad)
                    .check_admission(&admitted)
                    .is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn tampered_identity_content_package_and_expectations_are_rejected() {
        let id = identity("1.2.3");
        let m = manifest(id.clone(), BYTES);
        let pol = policy("14.0", &["a_cap"]);
        // Different expected identity (version downgrade/replay).
        assert_eq!(
            admit(&m, BYTES, &identity("1.2.2"), &pol).unwrap_err(),
            AdmissionError::Manifest(ManifestError::IdentityMismatch)
        );
        // Artifact bytes differ from the externally expected digest.
        assert_eq!(
            admit(&m, b"package bytez", &id, &pol).unwrap_err(),
            AdmissionError::Manifest(ManifestError::DigestMismatch)
        );
        assert_eq!(
            admit(&m, b"short", &id, &pol).unwrap_err(),
            AdmissionError::Manifest(ManifestError::SizeMismatch)
        );
        // Manifest for other bytes, but the artifact matches the external
        // expectation: the manifest's size and digest disagree.
        let other = manifest(id.clone(), b"other bytes!");
        assert_eq!(
            admit(&other, BYTES, &id, &pol).unwrap_err(),
            AdmissionError::Manifest(ManifestError::SizeMismatch)
        );
        // Wrong expected package id.
        let r = admit_package(&AdmissionRequest {
            manifest_bytes: &m,
            artifact_bytes: BYTES,
            expected_identity: &id,
            expected_integrity: &ArtifactIntegrity::of(BYTES),
            expected_package_id: "com.kanade.other",
            policy: &pol,
        });
        assert_eq!(r.unwrap_err(), AdmissionError::PackageIdMismatch);
    }

    #[test]
    fn compatibility_policy_is_enforced() {
        let id = identity("1.2.3");
        let m = manifest(id.clone(), BYTES);
        assert_eq!(
            admit(&m, BYTES, &id, &policy("13.6", &["a_cap"])).unwrap_err(),
            AdmissionError::OsVersionTooLow
        );
        // Numeric, not lexicographic: 9 < 14 although "9" > "14" as text.
        assert_eq!(
            admit(&m, BYTES, &id, &policy("9.0", &["a_cap"])).unwrap_err(),
            AdmissionError::OsVersionTooLow
        );
        admit(&m, BYTES, &id, &policy("14", &["a_cap"])).unwrap();
        assert_eq!(
            admit(&m, BYTES, &id, &policy("15.0", &[])).unwrap_err(),
            AdmissionError::MissingCapability("a_cap".into())
        );
        let linux = CompatibilityPolicy::new(
            TargetOs::Linux,
            TargetArch::Aarch64,
            "99.0".into(),
            vec!["a_cap".into()],
        )
        .unwrap();
        assert_eq!(
            admit(&m, BYTES, &id, &linux).unwrap_err(),
            AdmissionError::PlatformMismatch
        );
        assert!(
            CompatibilityPolicy::new(TargetOs::Macos, TargetArch::Aarch64, "x".into(), vec![])
                .is_err()
        );
    }
    #[test]
    fn compatibility_arch_and_four_component_version_boundaries() {
        let claims = ManifestClaims::new(
            identity("1.2.3"),
            "com.kanade.cli".into(),
            "14.2.3.4".into(),
            vec!["a_cap".into()],
            ArtifactIntegrity::of(BYTES),
        )
        .unwrap();
        let wrong_arch = CompatibilityPolicy::new(
            TargetOs::Macos,
            TargetArch::X86_64,
            "14.2.3.4".into(),
            vec!["a_cap".into()],
        )
        .unwrap();
        assert_eq!(
            wrong_arch.check(&claims),
            Err(AdmissionError::PlatformMismatch)
        );
        for version in ["14.2.3", "14.2.3.3"] {
            assert_eq!(
                policy(version, &["a_cap"]).check(&claims),
                Err(AdmissionError::OsVersionTooLow)
            );
        }
        for version in ["14.2.3.4", "14.2.3.5", "14.2.4"] {
            policy(version, &["a_cap"]).check(&claims).unwrap();
        }
    }
}
