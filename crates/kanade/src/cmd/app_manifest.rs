//! Offline `package.manifest.json` operations for `kanade app`
//! (SPEC §2.13.4.3): create the canonical manifest for a local artifact and
//! verify a manifest against an artifact and an expected identity.
//!
//! Everything here is local: no backend, no NATS, no Object Store, no
//! auto-update check. A manifest carries no signature; its authority is the
//! SHA-256 of its exact bytes, named by a signed deployment command from the
//! Backend. Both commands print that SHA-256.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactSha256};
use kanade_shared::package_manifest::{self, ManifestClaims};
use sha2::{Digest, Sha256};

/// Identity / manifest files are small JSON documents.
const MAX_INPUT_BYTES: u64 = 64 * 1024;

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// Explicit artifact identity JSON (same file format as `publish-artifact`).
    #[arg(long)]
    pub identity: PathBuf,
    /// Reverse-DNS style package id, e.g. `com.kanade.client`.
    #[arg(long)]
    pub package_id: String,
    /// Minimum OS version the package requires, e.g. `14.0`.
    #[arg(long)]
    pub min_os_version: String,
    /// Required agent capability; repeatable. Sorted by the CLI; duplicates rejected.
    #[arg(long = "capability")]
    pub capabilities: Vec<String>,
    /// Where to write the manifest. Never overwrites an existing file.
    #[arg(long)]
    pub out: PathBuf,
    /// Local artifact file to describe.
    pub artifact: PathBuf,
}

#[derive(Args, Debug)]
pub struct VerifyArgs {
    /// Identity you expect the manifest to bind (same file format as `publish-artifact`).
    #[arg(long)]
    pub identity: PathBuf,
    pub manifest: PathBuf,
    pub artifact: PathBuf,
}

fn read_small(path: &Path) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("open {}", path.display()))?
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read {}", path.display()))?;
    if buf.len() as u64 > MAX_INPUT_BYTES {
        bail!("{} exceeds {MAX_INPUT_BYTES} bytes", path.display());
    }
    Ok(buf)
}

fn read_identity(path: &Path) -> Result<ArtifactIdentity> {
    serde_json::from_slice(&read_small(path)?).context("parse explicit artifact identity")
}

/// Stream the artifact once; the empty file is rejected like `publish-artifact`.
fn measure(path: &Path) -> Result<ArtifactIntegrity> {
    let mut file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buffer).context("read artifact")?;
        if n == 0 {
            break;
        }
        size = size
            .checked_add(n as u64)
            .context("artifact size overflow")?;
        hash.update(&buffer[..n]);
    }
    if size == 0 {
        bail!("artifact file is empty");
    }
    Ok(ArtifactIntegrity {
        sha256: ArtifactSha256::from_bytes(hash.finalize().into()),
        size_bytes: size,
    })
}

pub fn create(args: CreateArgs) -> Result<()> {
    let identity = read_identity(&args.identity)?;
    let mut caps = args.capabilities;
    caps.sort();
    let integrity = measure(&args.artifact)?;
    let claims = ManifestClaims::new(
        identity,
        args.package_id,
        args.min_os_version,
        caps,
        integrity,
    )?;
    let bytes = claims.to_canonical_bytes();

    let out_path = &args.out;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out_path)
        .with_context(|| format!("create {} (refusing to overwrite)", out_path.display()))?;
    if let Err(e) = out.write_all(&bytes).and_then(|()| out.sync_all()) {
        drop(out);
        let _ = std::fs::remove_file(out_path);
        return Err(e).with_context(|| format!("write {}", out_path.display()));
    }
    println!("Wrote manifest {}", out_path.display());
    println!(
        "manifest sha256: {}",
        String::from(ArtifactSha256::of(&bytes))
    );
    Ok(())
}

pub fn verify(args: VerifyArgs) -> Result<()> {
    let expected = read_identity(&args.identity)?;
    let manifest = read_small(&args.manifest)?;
    let observed = measure(&args.artifact)?;
    let claims = package_manifest::verify(&manifest, &expected, &observed)
        .context("manifest verification FAILED")?;
    println!("VERIFIED (manifest describes this artifact and identity)");
    println!(
        "manifest sha256: {}",
        String::from(ArtifactSha256::of(&manifest))
    );
    println!("package_id:      {}", claims.package_id());
    println!("min_os_version:  {}", claims.min_os_version());
    println!(
        "capabilities:    {}",
        claims.required_agent_capabilities().join(", ")
    );
    println!("size_bytes:      {}", claims.integrity().size_bytes);
    Ok(())
}
