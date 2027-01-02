//! Package manifest contract (`package.manifest.json`, SPEC §2.13.4.3): a
//! plain canonical JSON document describing one artifact.
//!
//! The manifest carries no signature. Its authority is the SHA-256 of its
//! exact bytes, which a signed deployment command from this organization's
//! Backend names together with the artifact's SHA-256 and size. What a
//! successful [`verify`] proves is only that the manifest is well formed,
//! names the identity the caller expected, and describes the artifact bytes
//! the caller observed.
//!
//! # Canonical form (v2)
//!
//! Compact UTF-8 JSON, fields in the fixed order of [`WireManifest`],
//! optionally followed by one `\n`. Any other spelling (whitespace, order,
//! escapes) is rejected so a single byte string, and therefore a single
//! digest, corresponds to each manifest. Changing any of this requires a new
//! `manifest_version`.

use serde::{Deserialize, Serialize};

use crate::artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactSha256};

pub const MANIFEST_VERSION: &str = "2.0";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("malformed manifest: {0}")]
    Malformed(String),
    #[error("unsupported manifest_version {0:?} (supported: \"2.0\")")]
    UnsupportedVersion(String),
    #[error("manifest is not in canonical v2 form (compact JSON, fixed field order)")]
    NonCanonical,
    #[error("invalid manifest field: {0}")]
    Invalid(String),
    #[error("manifest identity differs from the expected identity")]
    IdentityMismatch,
    #[error("artifact size differs from the manifest size_bytes")]
    SizeMismatch,
    #[error("artifact SHA-256 differs from the manifest sha256")]
    DigestMismatch,
}

fn invalid(m: impl Into<String>) -> ManifestError {
    ManifestError::Invalid(m.into())
}

// ---------------------------------------------------------------- claims

/// Everything a manifest states about its artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestClaims {
    identity: ArtifactIdentity,
    package_id: String,
    min_os_version: String,
    required_agent_capabilities: Vec<String>,
    integrity: ArtifactIntegrity,
}

impl ManifestClaims {
    /// `min_os_version` は必須の非 null 文字列。capabilities は厳密昇順。
    pub fn new(
        identity: ArtifactIdentity,
        package_id: String,
        min_os_version: String,
        required_agent_capabilities: Vec<String>,
        integrity: ArtifactIntegrity,
    ) -> Result<Self, ManifestError> {
        validate_package_id(&package_id)?;
        validate_min_os_version(&min_os_version)?;
        validate_capabilities(&required_agent_capabilities)?;
        if integrity.size_bytes == 0 {
            return Err(invalid("size_bytes must be greater than zero"));
        }
        Ok(Self {
            identity,
            package_id,
            min_os_version,
            required_agent_capabilities,
            integrity,
        })
    }
    pub fn identity(&self) -> &ArtifactIdentity {
        &self.identity
    }
    pub fn package_id(&self) -> &str {
        &self.package_id
    }
    pub fn min_os_version(&self) -> &str {
        &self.min_os_version
    }
    pub fn required_agent_capabilities(&self) -> &[String] {
        &self.required_agent_capabilities
    }
    pub fn integrity(&self) -> &ArtifactIntegrity {
        &self.integrity
    }

    /// Canonical file bytes: compact JSON plus one trailing newline.
    pub fn to_canonical_bytes(&self) -> Vec<u8> {
        let wire = WireManifest {
            manifest_version: MANIFEST_VERSION.to_owned(),
            identity: self.identity.clone(),
            package_id: self.package_id.clone(),
            min_os_version: self.min_os_version.clone(),
            required_agent_capabilities: self.required_agent_capabilities.clone(),
            sha256: self.integrity.sha256,
            size_bytes: self.integrity.size_bytes,
        };
        let mut out = serde_json::to_vec(&wire).expect("manifest serializes");
        out.push(b'\n');
        out
    }
}

/// 1..=128 bytes of `[a-z0-9._-]`, starting with `[a-z0-9]`.
pub(crate) fn validate_package_id(s: &str) -> Result<(), ManifestError> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        });
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "package_id must be 1-128 bytes of [a-z0-9._-] starting with [a-z0-9]",
        ))
    }
}

/// 1-4 dot-separated groups of 1-9 ASCII digits (e.g. `14.0`, `24.04`).
pub(crate) fn validate_min_os_version(s: &str) -> Result<(), ManifestError> {
    let parts: Vec<&str> = s.split('.').collect();
    let ok = (1..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "min_os_version must be 1-4 dot-separated groups of 1-9 digits",
        ))
    }
}

/// At most 32 entries of 1..=64 bytes `[a-z0-9_]`, strictly ascending
/// (so sorted and duplicate-free; ordering is part of the canonical bytes).
fn validate_capabilities(caps: &[String]) -> Result<(), ManifestError> {
    if caps.len() > 32 {
        return Err(invalid("at most 32 required_agent_capabilities"));
    }
    for c in caps {
        let ok = !c.is_empty()
            && c.len() <= 64
            && c.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !ok {
            return Err(invalid("capability must be 1-64 bytes of [a-z0-9_]"));
        }
    }
    if !caps.windows(2).all(|w| w[0] < w[1]) {
        return Err(invalid(
            "required_agent_capabilities must be strictly ascending (sorted, no duplicates)",
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ wire

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireManifest {
    manifest_version: String,
    identity: ArtifactIdentity,
    package_id: String,
    min_os_version: String,
    required_agent_capabilities: Vec<String>,
    sha256: ArtifactSha256,
    size_bytes: u64,
}

/// Only used to produce a distinct error for a newer/older format before the
/// strict struct (which would call every other version's fields "unknown")
/// runs.
#[derive(Deserialize)]
struct VersionProbe {
    manifest_version: String,
}

/// Strict parse: the exact canonical spelling of a valid v2 manifest.
pub fn parse(bytes: &[u8]) -> Result<ManifestClaims, ManifestError> {
    let probe: VersionProbe =
        serde_json::from_slice(bytes).map_err(|e| ManifestError::Malformed(e.to_string()))?;
    if probe.manifest_version != MANIFEST_VERSION {
        return Err(ManifestError::UnsupportedVersion(probe.manifest_version));
    }
    let wire: WireManifest =
        serde_json::from_slice(bytes).map_err(|e| ManifestError::Malformed(e.to_string()))?;
    let claims = ManifestClaims::new(
        wire.identity,
        wire.package_id,
        wire.min_os_version,
        wire.required_agent_capabilities,
        ArtifactIntegrity {
            sha256: wire.sha256,
            size_bytes: wire.size_bytes,
        },
    )?;
    let canonical = claims.to_canonical_bytes();
    if canonical != bytes && canonical.strip_suffix(b"\n") != Some(bytes) {
        return Err(ManifestError::NonCanonical);
    }
    Ok(claims)
}

/// Parse `manifest_bytes` and check it against the identity the caller
/// expects and the artifact integrity the caller observed.
pub fn verify(
    manifest_bytes: &[u8],
    expected_identity: &ArtifactIdentity,
    observed: &ArtifactIntegrity,
) -> Result<ManifestClaims, ManifestError> {
    let claims = parse(manifest_bytes)?;
    if &claims.identity != expected_identity {
        return Err(ManifestError::IdentityMismatch);
    }
    if claims.integrity.size_bytes != observed.size_bytes {
        return Err(ManifestError::SizeMismatch);
    }
    if claims.integrity.sha256 != observed.sha256 {
        return Err(ManifestError::DigestMismatch);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{ArtifactRole, DistroAbi, PackageFormat, TargetArch, TargetOs};

    const BYTES: &[u8] = b"package bytes";

    fn identity_for(role: ArtifactRole, version: &str) -> ArtifactIdentity {
        ArtifactIdentity::new(
            role,
            version.parse().unwrap(),
            TargetOs::Macos,
            TargetArch::Aarch64,
            DistroAbi::Darwin,
            PackageFormat::TarGz,
        )
        .unwrap()
    }

    fn claims_with(id: ArtifactIdentity) -> ManifestClaims {
        ManifestClaims::new(
            id,
            "com.kanade.cli".into(),
            "14.0".into(),
            vec!["a_cap".into(), "b_cap".into()],
            ArtifactIntegrity::of(BYTES),
        )
        .unwrap()
    }

    fn id() -> ArtifactIdentity {
        identity_for(ArtifactRole::Cli, "1.2.3")
    }

    fn canonical() -> Vec<u8> {
        claims_with(id()).to_canonical_bytes()
    }

    fn check(bytes: &[u8]) -> Result<ManifestClaims, ManifestError> {
        verify(bytes, &id(), &ArtifactIntegrity::of(BYTES))
    }

    fn swap(from: &str, to: &str) -> Vec<u8> {
        let s = String::from_utf8(canonical()).unwrap();
        assert_eq!(s.matches(from).count(), 1, "{from}");
        s.replace(from, to).into_bytes()
    }

    /// Structural edit through `Value` (key order is not preserved, so only
    /// for inputs that must be rejected for any reason).
    fn edit(f: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut v: serde_json::Value = serde_json::from_slice(&canonical()).unwrap();
        f(&mut v);
        let mut out = serde_json::to_vec(&v).unwrap();
        out.push(b'\n');
        out
    }

    #[test]
    fn round_trip_and_optional_trailing_newline() {
        let ok = check(&canonical()).unwrap();
        assert_eq!(ok, claims_with(id()));
        let bytes = canonical();
        check(bytes.strip_suffix(b"\n").unwrap()).unwrap();
    }

    #[test]
    fn canonical_bytes_are_pinned() {
        let expect = concat!(
            r#"{"manifest_version":"2.0","identity":{"role":"cli","version":"1.2.3","os":"macos","arch":"aarch64","distro_abi":"darwin","format":"tar_gz"},"package_id":"com.kanade.cli","min_os_version":"14.0","required_agent_capabilities":["a_cap","b_cap"],"sha256":"2e547448dcd0f2fcd9dbc386d33f1553369883451898177559bcf3e3b1083d16","size_bytes":13}"#,
            "\n"
        );
        assert_eq!(canonical(), expect.as_bytes());
    }

    #[test]
    fn cross_role_version_platform_substitution_is_rejected() {
        let other_plat = ArtifactIdentity::new(
            ArtifactRole::Cli,
            "1.2.3".parse().unwrap(),
            TargetOs::Linux,
            TargetArch::Aarch64,
            DistroAbi::Musl,
            PackageFormat::TarGz,
        )
        .unwrap();
        for other in [
            identity_for(ArtifactRole::Agent, "1.2.3"),
            identity_for(ArtifactRole::Cli, "1.2.4"),
            other_plat,
        ] {
            assert_eq!(
                check(&claims_with(other).to_canonical_bytes()).unwrap_err(),
                ManifestError::IdentityMismatch
            );
        }
    }

    #[test]
    fn artifact_size_and_digest_tampering_is_rejected() {
        let m = canonical();
        let mut flipped = BYTES.to_vec();
        flipped[0] ^= 1;
        assert_eq!(
            verify(&m, &id(), &ArtifactIntegrity::of(&flipped)).unwrap_err(),
            ManifestError::DigestMismatch
        );
        assert_eq!(
            verify(&m, &id(), &ArtifactIntegrity::of(&BYTES[..5])).unwrap_err(),
            ManifestError::SizeMismatch
        );
    }

    #[test]
    fn malformed_truncated_duplicate_and_trailing_input_is_rejected() {
        let good = String::from_utf8(canonical()).unwrap();
        let trimmed = good.trim_end();
        for bad in [
            String::new(),
            "{}".into(),
            "null".into(),
            trimmed[..trimmed.len() / 2].to_owned(),
            trimmed[..trimmed.len() - 1].to_owned(),
            format!("{trimmed}x"),
            format!("{trimmed}{trimmed}"),
            format!("{trimmed}\n\n"),
            format!(" {trimmed}"),
            // duplicate top-level field
            trimmed.replacen("{", "{\"package_id\":\"x\",", 1),
            // unknown field
            trimmed.replacen("{", "{\"extra\":1,", 1),
            // a publisher block is not part of v2
            trimmed.replacen("}", "},\"publisher\":{}", 1),
            // duplicate nested identity field
            trimmed.replacen("\"identity\":{", "\"identity\":{\"role\":\"cli\",", 1),
        ] {
            assert!(check(bad.as_bytes()).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn non_canonical_spelling_is_rejected_even_when_semantically_equal() {
        let v: serde_json::Value = serde_json::from_slice(&canonical()).unwrap();
        let pretty = serde_json::to_vec_pretty(&v).unwrap();
        assert_eq!(check(&pretty).unwrap_err(), ManifestError::NonCanonical);
        let spaced = String::from_utf8(canonical())
            .unwrap()
            .replacen(":", ": ", 1);
        assert_eq!(
            check(spaced.as_bytes()).unwrap_err(),
            ManifestError::NonCanonical
        );
        let crlf = String::from_utf8(canonical())
            .unwrap()
            .replace('\n', "\r\n");
        assert_eq!(
            check(crlf.as_bytes()).unwrap_err(),
            ManifestError::NonCanonical
        );
        let escaped = swap("com.kanade.cli", "com\\u002ekanade.cli");
        assert_eq!(check(&escaped).unwrap_err(), ManifestError::NonCanonical);
    }

    #[test]
    fn missing_fields_and_null_min_os_are_rejected() {
        for field in [
            "manifest_version",
            "identity",
            "package_id",
            "min_os_version",
            "required_agent_capabilities",
            "sha256",
            "size_bytes",
        ] {
            let b = edit(|v| {
                v.as_object_mut().unwrap().remove(field);
            });
            assert!(check(&b).is_err(), "missing {field} accepted");
        }
        assert!(matches!(
            check(&swap(
                "\"min_os_version\":\"14.0\"",
                "\"min_os_version\":null"
            )),
            Err(ManifestError::Malformed(_))
        ));
    }

    #[test]
    fn unsupported_version_is_a_distinct_error() {
        for version in ["1.0", "3.0"] {
            let b = swap("\"2.0\"", &format!("\"{version}\""));
            assert_eq!(
                check(&b).unwrap_err(),
                ManifestError::UnsupportedVersion(version.into())
            );
        }
        // Another version with other fields is still "unsupported version".
        let b = edit(|v| {
            v["manifest_version"] = "1.0".into();
            v["publisher"] = serde_json::json!({"algorithm": "ed25519"});
        });
        assert!(matches!(
            check(&b).unwrap_err(),
            ManifestError::UnsupportedVersion(_)
        ));
    }

    #[test]
    fn compatibility_fields_are_validated() {
        let mk = |pid: &str, os: &str, caps: &[&str]| {
            ManifestClaims::new(
                id(),
                pid.into(),
                os.into(),
                caps.iter().map(|s| s.to_string()).collect(),
                ArtifactIntegrity::of(BYTES),
            )
        };
        assert!(mk("com.kanade.client", "24.04", &["a", "b"]).is_ok());
        assert!(mk("com.kanade.client", "", &[]).is_err());
        for pid in ["", "Com.x", ".x", "a b", "a/b", &"a".repeat(129)] {
            assert!(mk(pid, "14.0", &[]).is_err(), "{pid:?}");
        }
        for os in ["", "14.", ".14", "14.x", "1.2.3.4.5", "1234567890", "v14"] {
            assert!(mk("x", os, &[]).is_err(), "{os:?}");
        }
        assert!(mk("x", "14.0", &["b", "a"]).is_err());
        assert!(mk("x", "14.0", &["a", "a"]).is_err());
        assert!(mk("x", "14.0", &["A"]).is_err());
        assert!(mk("x", "14.0", &[""]).is_err());
        let empty = ManifestClaims::new(
            id(),
            "x".into(),
            "14.0".into(),
            vec![],
            ArtifactIntegrity::of(b""),
        );
        assert!(empty.is_err());
        // Claims that fail validation are also refused when parsed.
        assert!(matches!(
            check(&swap("[\"a_cap\",\"b_cap\"]", "[\"b_cap\",\"a_cap\"]")).unwrap_err(),
            ManifestError::Invalid(_)
        ));
    }
}
