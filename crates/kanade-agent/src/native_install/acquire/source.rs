//! Transport supplies raw committed objects, never locations or authorization.
//! The daemon connects only `nats::NatsSource`, and only through
//! `typed_deploy`. Dropping `fetch` cancels the active read and closes the
//! unlinked scratch file and admission lock.
//! The NATS implementation (`nats`) reads the dedicated deployment artifact
//! store; the Agent holds no HTTP client, Backend URL or download credential.
use std::time::Duration;
#[cfg(any(unix, test))]
use std::{fs::File, path::Path};

use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactSha256};
#[cfg(any(unix, test))]
use kanade_shared::{
    artifact::{ArtifactRole, TargetOs},
    package_manifest::claimed_key_id,
    typed_operation::DeployCliSpec,
};
use serde::Deserialize;
#[cfg(any(unix, test))]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{Instant, timeout_at};

#[cfg(any(unix, test))]
use crate::native_install::archive::MAX_ARCHIVE_BYTES;

const RECORD_LIMIT: usize = 8192;
const IDLE: Duration = Duration::from_secs(10);
pub(super) const TOTAL: Duration = Duration::from_secs(300);
const BLOCK: usize = 32 * 1024;
const LOCK: &str = "acquire.lock";

pub(crate) type Body = Box<dyn AsyncRead + Unpin + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Metadata,
    Manifest,
    Archive,
}

pub(crate) trait PackageSource {
    /// Request only the canonical object derived from the identity. An adapter
    /// must return a full, unencoded success body, never follow a redirect or
    /// accept a partial response. Dropping the reader cancels the transfer.
    async fn open(&self, identity: &ArtifactIdentity, part: Part) -> Result<Body, FetchError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchError {
    Transport,
    Identity,
    Manifest,
    Digest,
    Size,
    Timeout,
    Busy,
    Stage,
}

impl FetchError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Transport => "package_transport",
            Self::Identity => "package_identity_mismatch",
            Self::Manifest => "package_manifest_mismatch",
            Self::Digest => "package_digest_mismatch",
            Self::Size => "package_size_mismatch",
            Self::Timeout => "package_timeout",
            Self::Busy => "package_fetch_busy",
            Self::Stage => "package_staging",
        }
    }
}

// The exact public_metadata shape returned by api::app_artifacts. The signed
// section is mandatory here even though the backend also serves legacy data.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Committed {
    identity: ArtifactIdentity,
    integrity: ArtifactIntegrity,
    signed: Signature,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signature {
    manifest_sha256: ArtifactSha256,
    publisher_key_id: String,
}

fn next_deadline(end: Instant) -> Result<Instant, FetchError> {
    let now = Instant::now();
    if now >= end {
        return Err(FetchError::Timeout);
    }
    Ok(end.min(now + IDLE))
}

async fn open(
    source: &impl PackageSource,
    id: &ArtifactIdentity,
    part: Part,
    end: Instant,
) -> Result<Body, FetchError> {
    timeout_at(next_deadline(end)?, source.open(id, part))
        .await
        .map_err(|_| FetchError::Timeout)?
}

async fn read_block(reader: &mut Body, buf: &mut [u8], end: Instant) -> Result<usize, FetchError> {
    timeout_at(next_deadline(end)?, reader.read(buf))
        .await
        .map_err(|_| FetchError::Timeout)?
        .map_err(|_| FetchError::Transport)
}

async fn record(
    source: &impl PackageSource,
    id: &ArtifactIdentity,
    part: Part,
    end: Instant,
) -> Result<Vec<u8>, FetchError> {
    let mut reader = open(source, id, part, end).await?;
    let mut bytes = Vec::new();
    let mut block = [0; 2048];
    loop {
        let n = read_block(&mut reader, &mut block, end).await?;
        if n == 0 {
            return Ok(bytes);
        }
        if n > RECORD_LIMIT - bytes.len() {
            return Err(FetchError::Size);
        }
        bytes.extend_from_slice(&block[..n]);
    }
}

#[cfg(unix)]
fn scratch(path: &Path) -> Result<(crate::native_install::fs::FileLock, File), FetchError> {
    use crate::native_install::fs::{Dir, FileLock, Owner};
    // The reported reason is the code; the log keeps which step failed.
    let failed = |step: &'static str, error: &dyn std::fmt::Display| {
        tracing::warn!(
            code = "package_staging",
            step,
            path = %path.display(),
            %error,
            "package staging failed"
        );
        FetchError::Stage
    };
    let owner = Owner::current();
    let dir = Dir::open_absolute(path, None, owner).map_err(|e| failed("open", &e))?;
    let st = dir.stat_self().map_err(|e| failed("stat", &e))?;
    if st.mode != 0o700 || st.uid != owner.uid {
        return Err(failed(
            "mode_or_owner",
            &format_args!(
                "mode {:o} uid {}, want 700 uid {}",
                st.mode, st.uid, owner.uid
            ),
        ));
    }
    let lock = FileLock::acquire(&dir, LOCK, owner, Duration::ZERO)
        .map_err(|e| failed("lock", &e))?
        .ok_or(FetchError::Busy)?;
    let file = dir
        .anonymous_scratch()
        .map_err(|e| failed("scratch_file", &e))?;
    Ok((lock, file))
}

// Exercise the same protocol and byte pump on Windows tests. The real entry
// refuses Windows before reaching a source, lock, or scratch directory.
#[cfg(all(test, windows))]
fn scratch(path: &Path) -> Result<(File, File), FetchError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;

    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path.join(LOCK))
        .map_err(|err| {
            if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) {
                FetchError::Busy
            } else {
                FetchError::Stage
            }
        })?;
    let file = tempfile::tempfile_in(path).map_err(|_| FetchError::Stage)?;
    Ok((lock, file))
}

#[cfg(any(unix, test))]
async fn stage_io<T: Send + 'static>(
    end: Instant,
    operation: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, FetchError> {
    timeout_at(end, tokio::task::spawn_blocking(operation))
        .await
        .map_err(|_| FetchError::Timeout)?
        .map_err(|_| FetchError::Stage)?
        .map_err(|_| FetchError::Stage)
}

#[cfg(any(unix, test))]
pub(super) async fn fetch(
    source: &impl PackageSource,
    spec: &DeployCliSpec,
    stage_dir: &Path,
    end: Instant,
) -> Result<(Vec<u8>, Vec<u8>), FetchError> {
    let id = &spec.artifact_identity;
    if id.role() != ArtifactRole::Cli
        || !matches!(id.os(), TargetOs::Linux | TargetOs::Macos)
        || id.app_package_key().ok().as_ref() != Some(&spec.package_object_key)
    {
        return Err(FetchError::Identity);
    }
    if spec.artifact_size_bytes == 0 || spec.artifact_size_bytes > MAX_ARCHIVE_BYTES {
        return Err(FetchError::Size);
    }
    use std::io::{Read, Seek, Write};

    let (lock, file) = scratch(stage_dir)?;
    // Move both handles into each blocking operation. If its await is cancelled,
    // the scratch file still closes before releasing the acquisition lock.
    let mut stage = (file, lock);
    let bytes = record(source, id, Part::Metadata, end).await?;
    let committed: Committed = serde_json::from_slice(&bytes).map_err(|_| FetchError::Identity)?;
    if &committed.identity != id {
        return Err(FetchError::Identity);
    }
    if committed.integrity.size_bytes != spec.artifact_size_bytes {
        return Err(FetchError::Size);
    }
    if committed.integrity.sha256 != spec.artifact_sha256 {
        return Err(FetchError::Digest);
    }
    if committed.signed.manifest_sha256 != spec.manifest_sha256 {
        return Err(FetchError::Manifest);
    }
    let manifest = record(source, id, Part::Manifest, end).await?;
    if ArtifactSha256::of(&manifest) != spec.manifest_sha256
        || claimed_key_id(&manifest).map_err(|_| FetchError::Manifest)?
            != committed.signed.publisher_key_id
    {
        return Err(FetchError::Manifest);
    }
    let mut body = open(source, id, Part::Archive, end).await?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut block = vec![0; BLOCK];
    loop {
        let n = read_block(&mut body, &mut block, end).await?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > spec.artifact_size_bytes {
            return Err(FetchError::Size);
        }
        hash.update(&block[..n]);
        (stage, block) = stage_io(end, move || {
            stage.0.write_all(&block[..n])?;
            Ok((stage, block))
        })
        .await?;
        // Custom readers can stay ready forever. Keep cancellation responsive.
        tokio::task::yield_now().await;
    }
    if size != spec.artifact_size_bytes {
        return Err(FetchError::Size);
    }
    if ArtifactSha256::from_bytes(hash.finalize().into()) != spec.artifact_sha256 {
        return Err(FetchError::Digest);
    }
    let archive = stage_io(end, move || {
        stage.0.rewind()?;
        let mut archive = Vec::with_capacity(size as usize);
        (&mut stage.0).take(size).read_to_end(&mut archive)?;
        // Keep the lock in this operation even if the caller drops its await.
        drop(stage);
        Ok(archive)
    })
    .await?;
    if archive.len() as u64 != size {
        return Err(FetchError::Stage);
    }
    next_deadline(end)?;
    Ok((manifest, archive))
}

#[cfg(test)]
pub(crate) fn fixture_metadata(spec: &DeployCliSpec, manifest: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "identity": spec.artifact_identity,
        "integrity": {"sha256": spec.artifact_sha256, "size_bytes": spec.artifact_size_bytes},
        "signed": {"manifest_sha256": spec.manifest_sha256, "publisher_key_id": claimed_key_id(manifest).unwrap()}
    })).unwrap()
}

#[cfg(any(unix, test))]
pub(crate) mod nats;

#[cfg(test)]
mod tests;
