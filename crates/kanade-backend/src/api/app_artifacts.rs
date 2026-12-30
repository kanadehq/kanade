//! Immutable app artifacts. One conditional ObjectInfo publication commits
//! the bytes, identity and optional verified manifest together.
use async_nats::jetstream::{
    Context, ErrorCode,
    context::PublishErrorKind,
    object_store::{ObjectInfo, ObjectStore},
};
use axum::{
    Json,
    body::Body,
    extract::{Multipart, Path, State, multipart::Field},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use futures::TryStreamExt;
use kanade_shared::{
    artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactSha256},
    deploy_plan::PlanArtifact,
    kv::OBJECT_APP_PACKAGES,
    package_admission::{AdmissionError, authorize_manifest},
    package_manifest::{TrustedPublisherKey, verify_offline},
    publisher_trust::{AuthorizedPublisher, PublisherTrustStore, TrustError},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::StreamReader;

use super::AppState;
use crate::audit::{self, Caller};

type Error = (StatusCode, String);
const RECORD: &str = "kanade.artifact.v1";
const COMMIT_ATTEMPT: &str = "kanade.artifact.commit-attempt";
const ATTEMPTS: [&str; 2] = ["1", "2"];
const ENABLE: &str = "KANADE_APP_ARTIFACT_PUBLICATION";
pub(crate) const TRUST_DIR: &str = "KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR";

pub(crate) fn publisher_trust_dir() -> Option<std::path::PathBuf> {
    std::env::var_os(TRUST_DIR)
        .filter(|dir| !dir.is_empty())
        .map(Into::into)
}
const MANIFEST_LIMIT: usize = 8192;

mod inventory;
pub(crate) use inventory::observe;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub identity: ArtifactIdentity,
    pub integrity: ArtifactIntegrity,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "SignedPublication::deserialize_present"
    )]
    signed: Option<SignedPublication>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadMetadata {
    identity: ArtifactIdentity,
    integrity: ArtifactIntegrity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedPublication {
    manifest: String,
    manifest_sha256: ArtifactSha256,
    publisher_key_id: String,
    publisher_key: String,
}

impl SignedPublication {
    fn deserialize_present<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Self>, D::Error> {
        // Omission is the legacy format; an explicit null is not a publication.
        Self::deserialize(deserializer).map(Some)
    }

    fn verify_record(&self, publication: &Publication) -> Result<(), Error> {
        let manifest = self.manifest.as_bytes();
        if manifest.len() > MANIFEST_LIMIT || ArtifactSha256::of(manifest) != self.manifest_sha256 {
            return Err(internal("artifact manifest digest mismatch"));
        }
        let key = TrustedPublisherKey::from_trust_json(self.publisher_key.as_bytes())
            .map_err(internal)?;
        if key.key_id().as_str() != self.publisher_key_id {
            return Err(internal("artifact publisher key mismatch"));
        }
        verify_offline(
            manifest,
            &key,
            &publication.identity,
            &publication.integrity,
        )
        .map_err(internal)?;
        Ok(())
    }
}

impl Publication {
    fn public_metadata(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Metadata<'a> {
            identity: &'a ArtifactIdentity,
            integrity: &'a ArtifactIntegrity,
            #[serde(skip_serializing_if = "Option::is_none")]
            signed: Option<SignatureMetadata<'a>>,
        }
        #[derive(Serialize)]
        struct SignatureMetadata<'a> {
            manifest_sha256: ArtifactSha256,
            publisher_key_id: &'a str,
        }
        Metadata {
            identity: &self.identity,
            integrity: &self.integrity,
            signed: self.signed.as_ref().map(|signed| SignatureMetadata {
                manifest_sha256: signed.manifest_sha256,
                publisher_key_id: &signed.publisher_key_id,
            }),
        }
    }

    async fn reauthorize(
        &self,
        trust: Option<&Arc<PublisherTrustStore>>,
    ) -> Result<Option<AuthorizedPublisher>, Error> {
        let Some(signed) = &self.signed else {
            return Ok(None);
        };
        authorize_upload(
            trust,
            signed.manifest.as_bytes().to_vec(),
            &self.identity,
            &self.integrity,
        )
        .await
        .map(|(_, publisher)| Some(publisher))
    }
}

async fn authorize_upload(
    trust: Option<&Arc<PublisherTrustStore>>,
    manifest: Vec<u8>,
    identity: &ArtifactIdentity,
    integrity: &ArtifactIntegrity,
) -> Result<(Vec<u8>, AuthorizedPublisher), Error> {
    let trust =
        Arc::clone(trust.ok_or_else(|| internal("artifact publisher trust is not configured"))?);
    let (identity, integrity) = (identity.clone(), integrity.clone());
    tokio::task::spawn_blocking(move || {
        let (_, publisher) = authorize_manifest(&trust, &manifest, &identity, &integrity)?;
        Ok((manifest, publisher))
    })
    .await
    .map_err(internal)?
    .map_err(|error| match error {
        AdmissionError::Trust(
            error @ (TrustError::UnknownPublisher
            | TrustError::PublisherRevoked
            | TrustError::PublisherOutsideWindow),
        ) => (StatusCode::FORBIDDEN, error.to_string()),
        AdmissionError::Trust(error) => {
            tracing::warn!(%error, "artifact publisher trust unavailable");
            internal("artifact publisher trust unavailable")
        }
        error => invalid(error),
    })
}

async fn signed_publication(
    trust: Option<&Arc<PublisherTrustStore>>,
    metadata: &UploadMetadata,
    manifest: Vec<u8>,
) -> Result<SignedPublication, Error> {
    let (manifest, publisher) =
        authorize_upload(trust, manifest, &metadata.identity, &metadata.integrity).await?;
    let key = publisher.key();
    Ok(SignedPublication {
        manifest_sha256: ArtifactSha256::of(&manifest),
        manifest: String::from_utf8(manifest).map_err(invalid)?,
        publisher_key_id: key.key_id().as_str().to_owned(),
        publisher_key: String::from_utf8(key.to_trust_json()).map_err(internal)?,
    })
}

fn internal(e: impl std::fmt::Display) -> Error {
    (StatusCode::SERVICE_UNAVAILABLE, e.to_string())
}
fn invalid(e: impl std::fmt::Display) -> Error {
    (StatusCode::BAD_REQUEST, e.to_string())
}
fn subject(key: &str) -> String {
    format!("$O.{OBJECT_APP_PACKAGES}.M.{}", URL_SAFE.encode(key))
}
/// Validate that an Object Store metadata entry is a committed, self-consistent
/// immutable app artifact publication (non-empty `nuid`, not deleted, not a
/// link, canonical key, matching bucket/size/digest, valid `RECORD` JSON).
///
/// Shared by publication lookup/commit, passive inventory classification, and
/// deployment plan admission so the committed predicate cannot drift.
pub(crate) fn committed_publication(info: &ObjectInfo) -> Result<Publication, Error> {
    check_publication(info).map_err(|e| match e {
        RecordError::Metadata(error) | RecordError::Signed(error) => error,
    })
}

enum RecordError {
    Metadata(Error),
    Signed(Error),
}

fn check_publication(info: &ObjectInfo) -> Result<Publication, RecordError> {
    let record = info
        .metadata
        .get(RECORD)
        .ok_or_else(|| RecordError::Metadata(internal("artifact record missing")))?;
    let publication: Publication = serde_json::from_str(record).map_err(|error| {
        // Only on decode failure: distinguish a malformed signed field (including
        // explicit null) from a malformed outer publication, without exposing it.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope {
            #[serde(rename = "identity")]
            _identity: ArtifactIdentity,
            #[serde(rename = "integrity")]
            _integrity: ArtifactIntegrity,
            #[serde(rename = "signed")]
            _signed: serde::de::IgnoredAny,
        }
        if serde_json::from_str::<Envelope>(record).is_ok() {
            RecordError::Signed(internal(error))
        } else {
            RecordError::Metadata(internal(error))
        }
    })?;
    if info.deleted
        || info.nuid.is_empty()
        || info.bucket != OBJECT_APP_PACKAGES
        || publication
            .identity
            .app_package_key()
            .map_err(|e| RecordError::Metadata(internal(e)))?
            != info.name
        || info.size as u64 != publication.integrity.size_bytes
        || info.digest.as_deref()
            != Some(
                publication
                    .integrity
                    .sha256
                    .to_object_store_digest()
                    .as_str(),
            )
        || info.options.as_ref().is_some_and(|o| o.link.is_some())
    {
        return Err(RecordError::Metadata(internal(
            "artifact metadata integrity mismatch",
        )));
    }
    if let Some(signed) = &publication.signed {
        signed
            .verify_record(&publication)
            .map_err(RecordError::Signed)?;
    }
    Ok(publication)
}

/// Why a deployment plan's referenced artifact could not be admitted against
/// a committed publication in `OBJECT_APP_PACKAGES`.
///
/// A verified committed signature is historical evidence, not current trust.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PlanArtifactAdmissionError {
    #[error("referenced artifact is not published in the artifact store")]
    Missing,
    #[error("referenced artifact publication metadata is inconsistent")]
    Inconsistent,
    #[error("referenced artifact identity does not match the committed publication")]
    IdentityMismatch,
    #[error(
        "referenced artifact integrity (sha256 or size) does not match the committed publication"
    )]
    IntegrityMismatch,
    #[error("referenced artifact publication has no signed manifest")]
    Unsigned,
    #[error("referenced artifact manifest digest does not match the committed signed manifest")]
    ManifestMismatch,
    #[error("referenced artifact signed publication record is inconsistent")]
    InconsistentSignedRecord,
}

/// Pure admission check binding a [`PlanArtifact`] to an observed
/// [`ObjectInfo`] from `OBJECT_APP_PACKAGES`.
///
/// Verifies committed publication presence, metadata consistency, `identity`,
/// `integrity` (`sha256` and `size_bytes`), and the exact signed manifest
/// digest. Grants no execution or delivery authority.
pub(crate) fn admit_plan_artifact(
    expected: &PlanArtifact,
    observed: Option<&ObjectInfo>,
) -> Result<Publication, PlanArtifactAdmissionError> {
    let expected_key = expected
        .identity
        .app_package_key()
        .map_err(|_| PlanArtifactAdmissionError::IdentityMismatch)?;
    let info = observed.ok_or(PlanArtifactAdmissionError::Missing)?;
    let publication = check_publication(info).map_err(|error| match error {
        RecordError::Metadata(_) => PlanArtifactAdmissionError::Inconsistent,
        RecordError::Signed(_) => PlanArtifactAdmissionError::InconsistentSignedRecord,
    })?;
    if publication.identity != expected.identity || info.name != expected_key {
        return Err(PlanArtifactAdmissionError::IdentityMismatch);
    }
    if publication.integrity != expected.integrity {
        return Err(PlanArtifactAdmissionError::IntegrityMismatch);
    }
    let signed = publication
        .signed
        .as_ref()
        .ok_or(PlanArtifactAdmissionError::Unsigned)?;
    // verify_record already hashed the stored manifest bytes from this ObjectInfo.
    if signed.manifest_sha256 != expected.manifest_sha256 {
        return Err(PlanArtifactAdmissionError::ManifestMismatch);
    }
    Ok(publication)
}

/// Read raw [`ObjectInfo`] for `key` from `OBJECT_APP_PACKAGES`.
/// `NotFound` maps to `Ok(None)`; any other store/broker failure fails closed
/// with `503 Service Unavailable`.
pub(crate) async fn read_object_info(js: &Context, key: &str) -> Result<Option<ObjectInfo>, Error> {
    let store = js
        .get_object_store(OBJECT_APP_PACKAGES)
        .await
        .map_err(internal)?;
    match store.info(key).await {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.kind() == async_nats::jetstream::object_store::InfoErrorKind::NotFound => {
            Ok(None)
        }
        Err(e) => Err(internal(e)),
    }
}
async fn verify(
    reader: &mut (impl AsyncRead + Unpin),
    expected: &ArtifactIntegrity,
) -> Result<(), Error> {
    let mut hash = Sha256::new();
    let mut size = 0u64;
    // The buffer survives reads across await points. Keep its bytes out of
    // the future itself: nested publication calls and concurrent verification
    // otherwise multiply the inline buffer until the thread stack overflows.
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = read_chunk(reader, &mut buf).await.map_err(internal)?;
        if n == 0 {
            break;
        }
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| invalid("size overflow"))?;
        if size > expected.size_bytes {
            return Err(invalid("artifact size mismatch"));
        }
        hash.update(&buf[..n]);
    }
    if size != expected.size_bytes
        || ArtifactSha256::from_bytes(hash.finalize().into()) != expected.sha256
    {
        return Err(invalid("artifact size or SHA-256 mismatch"));
    }
    Ok(())
}

// Missing chunk subjects otherwise leave an ordered Object Store consumer
// waiting forever. Bound inactivity, rather than total multi-GB transfer time.
async fn read_chunk(
    reader: &mut (impl AsyncRead + Unpin),
    buf: &mut [u8],
) -> std::io::Result<usize> {
    tokio::time::timeout(std::time::Duration::from_secs(30), reader.read(buf))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "artifact chunk read timed out",
            )
        })?
}
fn checked_stream(
    reader: impl AsyncRead + Unpin + Send + 'static,
    expected: ArtifactIntegrity,
) -> impl futures::Stream<Item = std::io::Result<Vec<u8>>> {
    futures::stream::try_unfold(
        (reader, Sha256::new(), 0u64, expected),
        |(mut reader, mut hash, size, expected)| async move {
            let mut buf = vec![0; 128 * 1024];
            let n = read_chunk(&mut reader, &mut buf).await?;
            let size = size
                .checked_add(n as u64)
                .ok_or_else(|| std::io::Error::other("artifact size overflow"))?;
            if size > expected.size_bytes {
                return Err(std::io::Error::other("artifact size mismatch"));
            }
            if n == 0 {
                if size != expected.size_bytes
                    || ArtifactSha256::from_bytes(hash.finalize().into()) != expected.sha256
                {
                    return Err(std::io::Error::other("artifact integrity mismatch"));
                }
                return Ok(None);
            }
            buf.truncate(n);
            hash.update(&buf);
            Ok(Some((buf, (reader, hash, size, expected))))
        },
    )
}

/// Check the retention guarantees we can observe. Broker authorization is a
/// deployment prerequisite, explicitly attested by the opt-in, not inferred
/// from a successful hash check or the operator's HTTP role.
async fn store(js: &Context) -> Result<ObjectStore, Error> {
    let mut stream = js
        .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
        .await
        .map_err(internal)?;
    let config = &stream.info().await.map_err(internal)?.config;
    if !config.max_age.is_zero()
        || config.discard != async_nats::jetstream::stream::DiscardPolicy::New
        || config.max_messages > 0
        || config.max_messages_per_subject > 0
    {
        return Err(internal(
            "artifact storage requires no expiry/eviction and discard-new",
        ));
    }
    js.get_object_store(OBJECT_APP_PACKAGES)
        .await
        .map_err(internal)
}

// Before CAS, staging chunks are private to this upload. After CAS starts an
// uncertain acknowledgement MUST retain them: the server may still commit.
// No online age-based sweeper is safe. See docs/app-artifacts.md.
async fn discard_stage(store: &ObjectStore, stage: &str) {
    if let Err(error) = store.delete(stage).await {
        tracing::warn!(%error, "artifact staging cleanup failed; offline reclamation required");
    }
}
async fn forget_stage(js: &Context, stage: &str) {
    // Purge only the staging metadata, never the chunks now referenced by the
    // canonical ObjectInfo. ObjectStore::delete would delete those chunks.
    let result = async {
        js.get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
            .await?
            .purge()
            .filter(subject(stage))
            .await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "artifact staging metadata cleanup failed");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CreateError {
    TooLarge,
    Uncertain,
}

// 保存の条件付き確定と照会を分離し、不明な応答を障害注入できるようにする。
trait Backing: Sync {
    fn create(&self, info: &ObjectInfo) -> impl Future<Output = Result<(), CreateError>> + Send;
    fn read_info(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<ObjectInfo>, Error>> + Send;
    fn discard(&self, stage: &str) -> impl Future<Output = ()> + Send;
    fn forget(&self, stage: &str) -> impl Future<Output = ()> + Send;
}

struct NatsBacking<'a> {
    js: &'a Context,
    store: &'a ObjectStore,
}

impl Backing for NatsBacking<'_> {
    async fn create(&self, info: &ObjectInfo) -> Result<(), CreateError> {
        use std::error::Error as _;

        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Expected-Last-Subject-Sequence", "0");
        let payload = serde_json::to_vec(info).map_err(|_| CreateError::Uncertain)?;
        let ack = self
            .js
            .publish_with_headers(subject(&info.name), headers, payload.into())
            .await
            .map_err(|error| match error.kind() {
                PublishErrorKind::MaxPayloadExceeded => CreateError::TooLarge,
                _ => CreateError::Uncertain,
            })?;
        ack.await.map(|_| ()).map_err(|error| {
            match error
                .source()
                .and_then(|source| source.downcast_ref::<async_nats::jetstream::Error>())
            {
                Some(error) if error.error_code() == ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM => {
                    CreateError::TooLarge
                }
                _ => CreateError::Uncertain,
            }
        })
    }

    async fn read_info(&self, key: &str) -> Result<Option<ObjectInfo>, Error> {
        match self.store.info(key).await {
            Ok(info) => Ok(Some(info)),
            Err(e) if e.kind() == async_nats::jetstream::object_store::InfoErrorKind::NotFound => {
                Ok(None)
            }
            Err(e) => Err(internal(e)),
        }
    }

    async fn discard(&self, stage: &str) {
        discard_stage(self.store, stage).await;
    }
    async fn forget(&self, stage: &str) {
        forget_stage(self.js, stage).await;
    }
}

fn matching_publication(
    accepted: Publication,
    publication: &Publication,
) -> Result<Publication, Error> {
    if accepted != *publication {
        return Err((
            StatusCode::CONFLICT,
            "identity already has different bytes or metadata".into(),
        ));
    }
    Ok(accepted)
}

async fn verify_existing(
    backing: &impl Backing,
    publication: &Publication,
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Publication>, Error> {
    let key = publication.identity.app_package_key().map_err(invalid)?;
    let Some(info) = backing.read_info(&key).await? else {
        return Ok(None);
    };
    let accepted = matching_publication(committed_publication(&info)?, publication)?;
    verify(reader, &publication.integrity).await?;
    Ok(Some(accepted))
}

async fn commit_backed(
    backing: &impl Backing,
    stage: &str,
    mut info: ObjectInfo,
    publication: &Publication,
    trust: Option<&Arc<PublisherTrustStore>>,
) -> Result<(Publication, Option<AuthorizedPublisher>), Error> {
    info.name = publication.identity.app_package_key().map_err(invalid)?;
    info.metadata.insert(
        RECORD.into(),
        serde_json::to_string(publication).map_err(internal)?,
    );
    // Signed authorizations for sends that could have committed without an ACK.
    let mut pending = [None, None];
    for (attempt, marker) in ATTEMPTS.into_iter().enumerate() {
        if publication.signed.is_some() {
            info.metadata.insert(COMMIT_ATTEMPT.into(), marker.into());
        }
        let publisher = match publication.reauthorize(trust).await {
            Ok(publisher) => publisher,
            Err(error) => {
                // After sending a CAS, even an empty lookup cannot rule out
                // a delayed commit. Never delete possibly committed chunks.
                if attempt == 0 {
                    backing.discard(stage).await;
                }
                return Err(error);
            }
        };
        let rejected_without_pending_send = match backing.create(&info).await {
            Ok(()) => {
                backing.forget(stage).await;
                return Ok((publication.clone(), publisher));
            }
            Err(CreateError::TooLarge) => attempt == 0,
            Err(CreateError::Uncertain) => {
                pending[attempt] = publisher;
                false
            }
        };
        // A size rejection can precede the CAS check. Look for a concurrent
        // winner before deciding the response, even on the first send.
        let existing = match backing.read_info(&info.name).await {
            // A failed lookup cannot make a definitively rejected first send
            // reference our staging. Fall through to cleanup and 413.
            Err(_) if rejected_without_pending_send => None,
            result => result?,
        };
        if let Some(existing) = existing {
            if existing.name != info.name {
                return Err(internal(
                    "artifact metadata does not match the requested key",
                ));
            }
            let accepted = committed_publication(&existing)?;
            if existing.nuid == info.nuid {
                let accepted = matching_publication(accepted, publication)?;
                let publisher = if publication.signed.is_some() {
                    let winner = existing
                        .metadata
                        .get(COMMIT_ATTEMPT)
                        .and_then(|marker| ATTEMPTS.iter().position(|&attempt| attempt == marker))
                        .and_then(|index| pending[index].take())
                        .ok_or_else(|| {
                            internal("artifact commit authorization unknown; staging retained")
                        })?;
                    Some(winner)
                } else {
                    None
                };
                backing.forget(stage).await;
                return Ok((accepted, publisher));
            }
            backing.discard(stage).await;
            let accepted = matching_publication(accepted, publication)?;
            return Ok((accepted, publication.reauthorize(trust).await?));
        }
        // An empty lookup does not rule out a prior uncertain send.
        if rejected_without_pending_send {
            backing.discard(stage).await;
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "artifact commit metadata exceeds the broker message size limit".into(),
            ));
        }
    }
    Err(internal(
        "publication outcome unknown; staging retained; retry the same publication",
    ))
}

#[cfg(test)]
async fn commit(
    js: &Context,
    store: &ObjectStore,
    stage: &str,
    info: ObjectInfo,
    publication: &Publication,
) -> Result<Publication, Error> {
    commit_backed(&NatsBacking { js, store }, stage, info, publication, None)
        .await
        .map(|(accepted, _)| accepted)
}

// The parser permits only one live field at a time. Returning from this
// function releases the metadata field before publication asks for the file.
async fn read_metadata(multipart: &mut Multipart) -> Result<UploadMetadata, Error> {
    let metadata = multipart
        .next_field()
        .await
        .map_err(invalid)?
        .ok_or_else(|| invalid("metadata must precede file"))?;
    if metadata.name() != Some("metadata") {
        return Err(invalid("metadata must precede file"));
    }
    let bytes = read_field(metadata, "metadata", 4096).await?;
    serde_json::from_slice(&bytes).map_err(invalid)
}

async fn read_field(mut field: Field<'_>, name: &str, limit: usize) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(invalid)? {
        if chunk.len() > limit - bytes.len() {
            return Err(invalid(format!("{name} exceeds {limit} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub async fn publish(
    State(state): State<AppState>,
    caller: Caller,
    mut multipart: Multipart,
) -> Result<Response, Error> {
    if std::env::var(ENABLE).as_deref() != Ok("backend-exclusive") {
        return Err(internal(
            "identity publication disabled; backend-exclusive broker authorization must be provisioned first",
        ));
    }
    let store = store(&state.jetstream).await?;
    let metadata = read_metadata(&mut multipart).await?;
    let key = metadata.identity.app_package_key().map_err(invalid)?;
    if metadata.integrity.size_bytes == 0
        || metadata.integrity.size_bytes > super::APP_PACKAGE_BODY_LIMIT as u64
    {
        return Err(invalid("artifact size outside upload limit"));
    }
    let trust = state.app_artifact_publisher_trust.as_ref();
    let mut field = multipart
        .next_field()
        .await
        .map_err(invalid)?
        .ok_or_else(|| invalid("missing file"))?;
    let signed = if field.name() == Some("manifest") {
        let bytes = read_field(field, "manifest", MANIFEST_LIMIT).await?;
        let signed = signed_publication(trust, &metadata, bytes).await?;
        field = multipart
            .next_field()
            .await
            .map_err(invalid)?
            .ok_or_else(|| invalid("missing file"))?;
        Some(signed)
    } else {
        None
    };
    if field.name() != Some("file") {
        return Err(invalid("expected metadata, optional manifest, then file"));
    }
    let publication = Publication {
        identity: metadata.identity,
        integrity: metadata.integrity,
        signed,
    };
    let backing = NatsBacking {
        js: &state.jetstream,
        store: &store,
    };
    let mut reader = StreamReader::new(field.map_err(std::io::Error::other))
        .take(publication.integrity.size_bytes + 1);
    let existing = verify_existing(&backing, &publication, &mut reader).await?;
    // Four segments cannot be addressed by the two-segment legacy API.
    let stage = format!("__uploads/app/{}/bytes", uuid::Uuid::new_v4());
    let staged = if existing.is_some() {
        None
    } else {
        let uploaded = async {
            let info = store
                .put(stage.as_str(), &mut reader)
                .await
                .map_err(internal)?;
            if info.size as u64 != publication.integrity.size_bytes
                || info.digest != Some(publication.integrity.sha256.to_object_store_digest())
            {
                return Err(invalid("artifact size or SHA-256 mismatch"));
            }
            let mut readback = store.get(&stage).await.map_err(internal)?;
            verify(&mut readback, &publication.integrity).await?;
            Ok(info)
        }
        .await;
        match uploaded {
            Ok(info) => Some(info),
            Err(e) => {
                discard_stage(&store, &stage).await;
                return Err(e);
            }
        }
    };
    drop(reader);
    let trailing = multipart
        .next_field()
        .await
        .map(|field| field.is_some())
        .map_err(invalid);
    if trailing != Ok(false) {
        if staged.is_some() {
            discard_stage(&store, &stage).await;
        }
        return Err(trailing
            .err()
            .unwrap_or_else(|| invalid("unexpected extra multipart field")));
    }
    let (accepted, publisher) = match staged {
        Some(info) => commit_backed(&backing, &stage, info, &publication, trust).await?,
        None => (
            existing.expect("既存成果物の本文検証済み"),
            publication.reauthorize(trust).await?,
        ),
    };
    let mut metadata = serde_json::to_value(accepted.public_metadata()).map_err(internal)?;
    if let Some(publisher) = publisher {
        metadata["trust_set_id"] = publisher.trust_set_id().into();
        metadata["trust_sequence"] = publisher.trust_sequence().into();
    }
    audit::record(
        &state.nats,
        "operator",
        "app_artifact_publish",
        Some(&key),
        Some(&caller),
        metadata,
    )
    .await;
    Ok(Json(accepted.public_metadata()).into_response())
}
fn key(path: (String, String, String)) -> Result<String, Error> {
    let raw = format!("{}/{}/{}", path.0, path.1, path.2);
    ArtifactIdentity::from_app_package_key(&raw)
        .map_err(invalid)?
        .app_package_key()
        .map_err(invalid)
}
async fn lookup(
    state: &AppState,
    key: &str,
) -> Result<(ObjectStore, ObjectInfo, Publication), Error> {
    let store = state
        .jetstream
        .get_object_store(OBJECT_APP_PACKAGES)
        .await
        .map_err(internal)?;
    let info = store.info(key).await.map_err(|e| {
        if e.kind() == async_nats::jetstream::object_store::InfoErrorKind::NotFound {
            (StatusCode::NOT_FOUND, "artifact not found".into())
        } else {
            internal(e)
        }
    })?;
    if info.name != key {
        return Err(internal(
            "artifact metadata does not match the requested key",
        ));
    }
    let publication = committed_publication(&info)?;
    Ok((store, info, publication))
}
pub async fn metadata(
    State(state): State<AppState>,
    Path(path): Path<(String, String, String)>,
) -> Result<Response, Error> {
    let (_, _, publication) = lookup(&state, &key(path)?).await?;
    Ok(Json(publication.public_metadata()).into_response())
}

pub async fn manifest(
    State(state): State<AppState>,
    Path(path): Path<(String, String, String)>,
) -> Result<Response, Error> {
    let (_, _, publication) = lookup(&state, &key(path)?).await?;
    let signed = publication.signed.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            "artifact has no signed manifest".into(),
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        signed.manifest,
    )
        .into_response())
}

pub async fn download(
    State(state): State<AppState>,
    Path(path): Path<(String, String, String)>,
) -> Result<Response, Error> {
    let key = key(path)?;
    let (store, info, publication) = lookup(&state, &key).await?;
    // Fail before sending HTTP success on corruption. Re-open for bounded-memory
    // streaming; async-nats also verifies the digest while consuming that read.
    let mut check = store.get(&key).await.map_err(internal)?;
    if check.info() != &info {
        return Err(internal("artifact metadata changed"));
    }
    verify(&mut check, &publication.integrity)
        .await
        .map_err(|e| internal(e.1))?;
    let object = store.get(&key).await.map_err(internal)?;
    if object.info() != &info {
        return Err(internal("artifact metadata changed"));
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(checked_stream(object, publication.integrity)),
    )
        .into_response())
}

#[cfg(test)]
pub(crate) fn signed_plan_fixture(
    identity: ArtifactIdentity,
    integrity: ArtifactIntegrity,
    nuid: &str,
) -> (PlanArtifact, ObjectInfo) {
    use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};

    let signer = PublisherSigningKey::from_seed([8; 32]);
    let key = signer.trusted_key();
    let claims = ManifestClaims::new(
        identity.clone(),
        "com.kanade.package".into(),
        "14".into(),
        vec![],
        integrity.clone(),
    )
    .unwrap();
    let manifest = sign_manifest(claims, &signer).to_canonical_bytes();
    let manifest_sha256 = ArtifactSha256::of(&manifest);
    let publication = Publication {
        identity,
        integrity,
        signed: Some(SignedPublication {
            manifest: String::from_utf8(manifest).unwrap(),
            manifest_sha256,
            publisher_key_id: key.key_id().as_str().into(),
            publisher_key: String::from_utf8(key.to_trust_json()).unwrap(),
        }),
    };
    let info = tests::fake_info(&publication, nuid);
    (
        PlanArtifact {
            identity: publication.identity,
            integrity: publication.integrity,
            manifest_sha256,
        },
        info,
    )
}

#[cfg(test)]
mod tests {
    use super::super::agent_releases::tests as fixture;
    use super::*;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    mod deploy_binding;
    mod signed;

    fn publication(package: &str, bytes: &[u8]) -> Publication {
        Publication {
            identity: ArtifactIdentity::from_app_package_key(&format!("cli/1.2.3/{package}"))
                .unwrap(),
            integrity: ArtifactIntegrity::of(bytes),
            signed: None,
        }
    }
    async fn stage(js: &Context, publication: &Publication, bytes: &[u8]) -> (String, ObjectInfo) {
        let store = store(js).await.unwrap();
        let name = format!("__uploads/app/{}/bytes", uuid::Uuid::new_v4());
        let info = store.put(name.as_str(), &mut &bytes[..]).await.unwrap();
        let mut object = store.get(&name).await.unwrap();
        verify(&mut object, &publication.integrity).await.unwrap();
        (name, info)
    }
    async fn publish_bytes(
        js: &Context,
        publication: &Publication,
        bytes: &[u8],
    ) -> Result<Publication, Error> {
        let store = store(js).await?;
        let (name, info) = stage(js, publication, bytes).await;
        commit(js, &store, &name, info, publication).await
    }
    async fn request(
        app: &fixture::App,
        method: Method,
        path: &str,
        user: Option<&str>,
        content_type: &str,
        body: Vec<u8>,
    ) -> Response {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, content_type);
        if let Some(user) = user {
            req = req.header(
                header::AUTHORIZATION,
                format!("Bearer {}", fixture::mint(user)),
            );
        }
        app.router
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap()
    }
    async fn http_publish(app: &fixture::App, publication: &Publication, bytes: &[u8]) -> Response {
        let json = serde_json::to_vec(publication).unwrap();
        let (ct, body) = fixture::multipart(&[
            ("metadata", None, &json),
            ("file", Some("irrelevant"), bytes),
        ]);
        request(
            app,
            Method::POST,
            "/api/app-artifacts",
            Some("op"),
            &ct,
            body,
        )
        .await
    }

    struct FakeBacking(std::sync::Mutex<FakeState>);

    struct FakeState {
        committed: Option<ObjectInfo>,
        unapplied: usize,
        too_large_at: Option<usize>,
        lose_ack: bool,
        fail_lookup: bool,
        creates: usize,
        stage_metadata: bool,
        chunks: bool,
    }

    impl FakeBacking {
        fn new(unapplied: usize, lose_ack: bool) -> Self {
            Self(std::sync::Mutex::new(FakeState {
                committed: None,
                unapplied,
                too_large_at: None,
                lose_ack,
                fail_lookup: false,
                creates: 0,
                stage_metadata: true,
                chunks: true,
            }))
        }
    }

    impl Backing for FakeBacking {
        async fn create(&self, info: &ObjectInfo) -> Result<(), CreateError> {
            let mut state = self.0.lock().unwrap();
            state.creates += 1;
            if state.too_large_at == Some(state.creates) {
                return Err(CreateError::TooLarge);
            }
            if state.unapplied > 0 {
                state.unapplied -= 1;
                return Err(CreateError::Uncertain);
            }
            if state.committed.is_some() {
                return Err(CreateError::Uncertain);
            }
            state.committed = Some(info.clone());
            if state.lose_ack {
                return Err(CreateError::Uncertain);
            }
            Ok(())
        }
        async fn read_info(&self, _: &str) -> Result<Option<ObjectInfo>, Error> {
            let state = self.0.lock().unwrap();
            if state.fail_lookup {
                return Err(internal("injected lookup failure"));
            }
            Ok(state.committed.clone())
        }
        async fn discard(&self, _: &str) {
            let mut state = self.0.lock().unwrap();
            state.stage_metadata = false;
            state.chunks = false;
        }
        async fn forget(&self, _: &str) {
            self.0.lock().unwrap().stage_metadata = false;
        }
    }

    pub(super) fn fake_info(p: &Publication, nuid: &str) -> ObjectInfo {
        serde_json::from_value(serde_json::json!({
            "name": p.identity.app_package_key().unwrap(),
            "bucket": OBJECT_APP_PACKAGES,
            "nuid": nuid,
            "size": p.integrity.size_bytes,
            "chunks": 1,
            "digest": p.integrity.sha256.to_object_store_digest(),
            "metadata": { RECORD: serde_json::to_string(p).unwrap() }
        }))
        .unwrap()
    }

    #[test]
    fn plan_admission_requires_the_exact_consistent_signed_manifest() {
        use PlanArtifactAdmissionError::{InconsistentSignedRecord, ManifestMismatch, Unsigned};

        let unsigned = publication("linux-x86_64-musl.tar_gz", b"package");
        let (mut plan, mut info) = signed_plan_fixture(
            unsigned.identity.clone(),
            unsigned.integrity.clone(),
            "test",
        );
        let admitted = admit_plan_artifact(&plan, Some(&info)).unwrap();
        plan.manifest_sha256 = ArtifactSha256::of(b"different manifest");
        assert_eq!(
            admit_plan_artifact(&plan, Some(&info)),
            Err(ManifestMismatch)
        );
        let unsigned_info = fake_info(&unsigned, "legacy");
        assert_eq!(committed_publication(&unsigned_info).unwrap(), unsigned);
        assert_eq!(
            admit_plan_artifact(&plan, Some(&unsigned_info)),
            Err(Unsigned)
        );

        let mut record = serde_json::to_value(admitted).unwrap();
        record["signed"]["manifest_sha256"] = serde_json::to_value(plan.manifest_sha256).unwrap();
        for signed in [record["signed"].clone(), serde_json::Value::Null] {
            record["signed"] = signed;
            info.metadata.insert(RECORD.into(), record.to_string());
            assert_eq!(
                admit_plan_artifact(&plan, Some(&info)),
                Err(InconsistentSignedRecord)
            );
        }

        // A malformed outer record must not be mistaken for a signed-only fault.
        record["integrity"] = serde_json::Value::Null;
        info.metadata.insert(RECORD.into(), record.to_string());
        assert_eq!(
            admit_plan_artifact(&plan, Some(&info)),
            Err(PlanArtifactAdmissionError::Inconsistent)
        );
    }

    #[tokio::test]
    async fn lost_ack_applied_reconciles_without_deleting_committed_chunks() {
        let backing = FakeBacking::new(0, true);
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        assert_eq!(
            commit_backed(&backing, "stage", fake_info(&p, "ours"), &p, None)
                .await
                .unwrap()
                .0,
            p
        );
        let state = backing.0.lock().unwrap();
        assert_eq!(state.creates, 1);
        assert_eq!(
            committed_publication(state.committed.as_ref().unwrap()).unwrap(),
            p
        );
        assert!(!state.stage_metadata);
        assert!(state.chunks);
    }

    #[tokio::test]
    async fn lost_ack_unapplied_retries_the_same_conditional_record() {
        let backing = FakeBacking::new(1, false);
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        assert_eq!(
            commit_backed(&backing, "stage", fake_info(&p, "ours"), &p, None)
                .await
                .unwrap()
                .0,
            p
        );
        let state = backing.0.lock().unwrap();
        assert_eq!(state.creates, 2);
        assert_eq!(state.committed.as_ref().unwrap().nuid, "ours");
        assert!(!state.stage_metadata);
        assert!(state.chunks);
    }

    #[tokio::test]
    async fn persistently_unknown_commit_preserves_staging_and_allows_retry() {
        let backing = FakeBacking::new(2, false);
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let info = fake_info(&p, "ours");
        assert_eq!(
            commit_backed(&backing, "stage", info.clone(), &p, None)
                .await
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        {
            let state = backing.0.lock().unwrap();
            assert_eq!(state.creates, 2);
            assert!(state.committed.is_none());
            assert!(state.stage_metadata && state.chunks);
        }
        assert_eq!(
            commit_backed(&backing, "stage", info, &p, None)
                .await
                .unwrap()
                .0,
            p
        );
    }

    #[tokio::test]
    async fn size_rejection_reclaims_staging_only_without_an_uncertain_send() {
        for (unapplied, fail_lookup, expected) in [
            (0, false, StatusCode::PAYLOAD_TOO_LARGE),
            (0, true, StatusCode::PAYLOAD_TOO_LARGE),
            (1, false, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let backing = FakeBacking::new(unapplied, false);
            {
                let mut state = backing.0.lock().unwrap();
                state.too_large_at = Some(unapplied + 1);
                state.fail_lookup = fail_lookup;
            }
            let p = publication("linux-x86_64-musl.tar_gz", b"payload");
            let error = commit_backed(&backing, "stage", fake_info(&p, "ours"), &p, None)
                .await
                .unwrap_err();
            assert_eq!(error.0, expected);
            assert_eq!(error.1.contains("retry"), unapplied > 0);
            let state = backing.0.lock().unwrap();
            assert_eq!(state.creates, unapplied + 1);
            assert!(state.committed.is_none());
            assert_eq!(state.stage_metadata, unapplied > 0);
            assert_eq!(state.chunks, unapplied > 0);
        }
    }

    #[tokio::test]
    async fn lost_ack_and_failed_lookup_keep_potentially_committed_bytes() {
        let backing = FakeBacking::new(0, true);
        backing.0.lock().unwrap().fail_lookup = true;
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let info = fake_info(&p, "ours");
        assert!(
            commit_backed(&backing, "stage", info.clone(), &p, None)
                .await
                .is_err()
        );
        {
            let mut state = backing.0.lock().unwrap();
            assert!(state.stage_metadata && state.chunks);
            assert!(state.committed.is_some());
            state.fail_lookup = false;
        }
        assert_eq!(
            commit_backed(&backing, "stage", info, &p, None)
                .await
                .unwrap()
                .0,
            p
        );
        assert!(backing.0.lock().unwrap().chunks);
    }

    #[tokio::test]
    async fn competing_record_cleans_only_loser_for_identical_and_conflicting_publications() {
        let ours = publication("linux-x86_64-musl.tar_gz", b"ours");
        for (bytes, too_large_at) in [
            (b"ours".as_slice(), None),
            (b"theirs".as_slice(), None),
            (b"ours".as_slice(), Some(1)),
            (b"theirs".as_slice(), Some(1)),
        ] {
            let theirs = publication("linux-x86_64-musl.tar_gz", bytes);
            let backing = FakeBacking::new(0, false);
            let winner = fake_info(&theirs, "theirs");
            {
                let mut state = backing.0.lock().unwrap();
                state.committed = Some(winner.clone());
                state.too_large_at = too_large_at;
            }
            let result =
                commit_backed(&backing, "stage", fake_info(&ours, "ours"), &ours, None).await;
            if theirs == ours {
                assert_eq!(result.unwrap().0, ours);
            } else {
                assert_eq!(result.unwrap_err().0, StatusCode::CONFLICT);
            }
            let state = backing.0.lock().unwrap();
            assert!(!state.stage_metadata && !state.chunks);
            assert_eq!(state.committed.as_ref().unwrap(), &winner);
        }
    }

    #[tokio::test]
    async fn reconciliation_retains_staging_if_lookup_returns_a_different_key() {
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let other = publication("linux-aarch64-musl.tar_gz", b"payload");
        let backing = FakeBacking::new(0, false);
        backing.0.lock().unwrap().committed = Some(fake_info(&other, "theirs"));

        let error = commit_backed(&backing, "stage", fake_info(&p, "ours"), &p, None)
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        let state = backing.0.lock().unwrap();
        assert!(state.stage_metadata && state.chunks);
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH"]
    async fn client_max_payload_rejection_reclaims_staged_chunks() {
        let app = fixture::app().await;
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let (name, mut info) = stage(&app.js, &p, b"payload").await;
        let store = store(&app.js).await.unwrap();
        // Exceed the negotiated limit only in the canonical message, after staging.
        info.description = Some("x".repeat(app.nats.max_payload()));

        let error = commit(&app.js, &store, &name, info, &p).await.unwrap_err();
        assert_eq!(error.0, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(store.info(&name).await.unwrap().deleted);
        let key = p.identity.app_package_key().unwrap();
        assert!(read_object_info(&app.js, &key).await.unwrap().is_none());
        let mut stream = app
            .js
            .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
            .await
            .unwrap();
        // Only the staging tombstone remains.
        assert_eq!(stream.info().await.unwrap().state.messages, 1);
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH"]
    async fn client_ack_backpressure_retains_staged_chunks_for_retry() {
        let app = fixture::app().await;
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let (name, info) = stage(&app.js, &p, b"payload").await;
        let store = store(&app.js).await.unwrap();
        let js = async_nats::jetstream::ContextBuilder::new()
            .max_ack_inflight(1)
            .backpressure_on_inflight(false)
            .build(app.nats.clone());
        // The unconsumed ack owns the sole publish permit, regardless of
        // when the broker replies.
        let ack = js
            .publish(
                format!("$O.{OBJECT_APP_PACKAGES}.C.backpressure-probe"),
                b"probe".as_slice().into(),
            )
            .await
            .unwrap();
        let error = commit(&js, &store, &name, info.clone(), &p)
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        verify(&mut store.get(&name).await.unwrap(), &p.integrity)
            .await
            .unwrap();
        let key = p.identity.app_package_key().unwrap();
        assert!(read_object_info(&app.js, &key).await.unwrap().is_none());

        ack.await.unwrap();
        commit(&js, &store, &name, info, &p).await.unwrap();
        let mut object = store.get(&key).await.unwrap();
        verify(&mut object, &p.integrity).await.unwrap();
    }

    #[tokio::test]
    async fn existing_publication_checks_body_without_creating_or_cleaning_objects() {
        let backing = FakeBacking::new(0, false);
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let info = fake_info(&p, "existing");
        backing.0.lock().unwrap().committed = Some(info.clone());
        assert_eq!(
            verify_existing(&backing, &p, &mut &b"payload"[..])
                .await
                .unwrap(),
            Some(p.clone())
        );
        for bytes in [b"payloa".as_slice(), b"payload!", b"corrupt"] {
            assert_eq!(
                verify_existing(&backing, &p, &mut &bytes[..])
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
        let different = Publication {
            integrity: ArtifactIntegrity::of(b"different"),
            ..p
        };
        assert_eq!(
            verify_existing(&backing, &different, &mut &b"different"[..])
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        let state = backing.0.lock().unwrap();
        assert_eq!(state.creates, 0);
        assert!(state.stage_metadata && state.chunks);
        assert_eq!(state.committed.as_ref().unwrap(), &info);
    }

    #[tokio::test]
    #[ignore = "requires nats-server and KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive"]
    async fn identical_http_republication_does_not_write_to_object_store() {
        let app = fixture::app().await;
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        assert_eq!(
            http_publish(&app, &p, b"payload").await.status(),
            StatusCode::OK
        );
        let mut stream = app
            .js
            .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
            .await
            .unwrap();
        let before = stream.info().await.unwrap().state.clone();
        assert_eq!(
            http_publish(&app, &p, b"payload").await.status(),
            StatusCode::OK
        );
        for bytes in [b"payloa".as_slice(), b"payload!", b"corrupt"] {
            assert_eq!(
                http_publish(&app, &p, bytes).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
        let json = serde_json::to_vec(&p).unwrap();
        let (ct, body) = fixture::multipart(&[
            ("metadata", None, &json),
            ("file", Some("bytes"), b"payload"),
            ("extra", None, b"unexpected"),
        ]);
        assert_eq!(
            request(
                &app,
                Method::POST,
                "/api/app-artifacts",
                Some("op"),
                &ct,
                body
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        let after = &stream.info().await.unwrap().state;
        assert_eq!(after.last_sequence, before.last_sequence);
        assert_eq!(after.messages, before.messages);
        assert_eq!(after.bytes, before.bytes);
    }

    #[tokio::test]
    async fn metadata_parsing_releases_the_field_before_reading_the_file() {
        use axum::extract::FromRequest;

        let publication = publication("linux-x86_64-musl.tar_gz", b"payload");
        let json = serde_json::to_vec(&publication).unwrap();
        let (content_type, body) = fixture::multipart(&[
            ("metadata", None, &json),
            ("file", Some("package"), b"payload"),
        ]);
        let request = Request::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        let mut multipart = Multipart::from_request(request, &()).await.unwrap();
        let metadata = read_metadata(&mut multipart).await.unwrap();
        assert_eq!(metadata.identity, publication.identity);
        assert_eq!(metadata.integrity, publication.integrity);
        let file = multipart.next_field().await.unwrap().unwrap();
        assert_eq!(file.name(), Some("file"));
        assert_eq!(file.bytes().await.unwrap().as_ref(), b"payload");
        assert!(multipart.next_field().await.unwrap().is_none());
    }

    #[test]
    fn concurrent_verification_futures_do_not_embed_transfer_buffers() {
        let expected = ArtifactIntegrity::of(b"abc");
        let mut first = b"abc".as_slice();
        let mut second = b"abc".as_slice();
        let first = verify(&mut first, &expected);
        let second = verify(&mut second, &expected);
        assert!(std::mem::size_of_val(&first) < 32 * 1024);
        let concurrent = async { tokio::join!(first, second) };
        assert!(
            std::mem::size_of_val(&concurrent) < 64 * 1024,
            "concurrent verification must not embed per-transfer buffers (got {} bytes)",
            std::mem::size_of_val(&concurrent),
        );
    }

    #[tokio::test]
    async fn streamed_integrity_rejects_size_and_digest_mismatch() {
        let expected = ArtifactIntegrity::of(b"abc");
        for bytes in [b"ab".as_slice(), b"abcd", b"xyz"] {
            assert!(verify(&mut &bytes[..], &expected).await.is_err());
        }
        verify(&mut &b"abc"[..], &expected).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH"]
    async fn platforms_formats_and_standard_object_store_reads_are_isolated() {
        use futures::StreamExt;
        let app = fixture::app().await;
        let store = store(&app.js).await.unwrap();
        for platform in [
            "windows-x86_64-msvc.exe",
            "windows-x86_64-msvc.zip",
            "linux-x86_64-musl.tar_gz",
            "linux-aarch64-musl.tar_gz",
            "macos-aarch64-darwin.tar_gz",
        ] {
            let p = publication(platform, platform.as_bytes());
            publish_bytes(&app.js, &p, platform.as_bytes())
                .await
                .unwrap();
            let key = p.identity.app_package_key().unwrap();
            let mut object = store.get(&key).await.unwrap();
            assert_eq!(committed_publication(object.info()).unwrap(), p);
            verify(&mut object, &p.integrity).await.unwrap();
            crate::projector::object_meta::apply(&app.pool, OBJECT_APP_PACKAGES, object.info())
                .await
                .unwrap();
        }
        let mut list = store.list().await.unwrap();
        let mut count = 0;
        while let Some(info) = list.next().await {
            committed_publication(&info.unwrap()).unwrap();
            count += 1;
        }
        assert_eq!(count, 5);
        assert_eq!(
            crate::projector::object_meta::list_bucket(&app.pool, OBJECT_APP_PACKAGES)
                .await
                .unwrap()
                .len(),
            5
        );
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH"]
    async fn concurrent_publishers_idempotence_conflict_and_lost_ack_reconciliation() {
        let app = fixture::app().await;
        let a = publication("windows-x86_64-msvc.exe", b"a");
        let (x, y) = tokio::join!(
            publish_bytes(&app.js, &a, b"a"),
            publish_bytes(&app.js, &a, b"a")
        );
        assert_eq!(x.unwrap(), a);
        assert_eq!(y.unwrap(), a);
        let b = publication("windows-x86_64-msvc.zip", b"b");
        let c = publication("windows-x86_64-msvc.zip", b"c");
        let (x, y) = tokio::join!(
            publish_bytes(&app.js, &b, b"b"),
            publish_bytes(&app.js, &c, b"c")
        );
        assert!(matches!(
            (&x, &y),
            (Ok(_), Err((StatusCode::CONFLICT, _))) | (Err((StatusCode::CONFLICT, _)), Ok(_))
        ));
        let store = store(&app.js).await.unwrap();
        let p = publication("linux-x86_64-musl.tar_gz", b"payload");
        let (name, info) = stage(&app.js, &p, b"payload").await;
        commit(&app.js, &store, &name, info.clone(), &p)
            .await
            .unwrap();
        // Re-enter with the same upload nuid, as on an uncertain acknowledgement.
        assert_eq!(commit(&app.js, &store, &name, info, &p).await.unwrap(), p);
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH"]
    async fn interrupted_upload_is_not_discoverable_and_corruption_fails_closed() {
        let app = fixture::app().await;
        let p = publication("linux-x86_64-musl.tar_gz", b"data");
        // A reader failure after the first chunk must not publish any metadata.
        let partial = format!("__uploads/app/{}/bytes", uuid::Uuid::new_v4());
        let chunks = futures::stream::iter([
            Ok(bytes::Bytes::from_static(b"prefix")),
            Err(std::io::Error::other("interrupted upload")),
        ]);
        let mut reader = StreamReader::new(chunks);
        let store_before = store(&app.js).await.unwrap();
        assert!(
            store_before
                .put(partial.as_str(), &mut reader)
                .await
                .is_err()
        );
        assert!(store_before.info(&partial).await.is_err());
        let (stage_name, _) = stage(&app.js, &p, b"data").await;
        let store = store(&app.js).await.unwrap();
        let key = p.identity.app_package_key().unwrap();
        assert!(store.info(&key).await.is_err());
        discard_stage(&store, &stage_name).await;
        publish_bytes(&app.js, &p, b"data").await.unwrap();
        let info = store.info(&key).await.unwrap();
        for malformed in [
            ObjectInfo {
                size: info.size + 1,
                ..info.clone()
            },
            ObjectInfo {
                digest: Some(ArtifactSha256::of(b"wrong").to_object_store_digest()),
                ..info.clone()
            },
            ObjectInfo {
                name: "cli/1.2.3/windows-x86_64-msvc.zip".into(),
                ..info.clone()
            },
            ObjectInfo {
                deleted: true,
                ..info.clone()
            },
        ] {
            assert!(committed_publication(&malformed).is_err());
        }
        let mut stream = app
            .js
            .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
            .await
            .unwrap();
        stream
            .purge()
            .filter(format!("$O.{OBJECT_APP_PACKAGES}.C.{}", info.nuid))
            .await
            .unwrap();
        app.js
            .publish(
                format!("$O.{OBJECT_APP_PACKAGES}.C.{}", info.nuid),
                b"evil".as_slice().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        let response = request(
            &app,
            Method::GET,
            &format!("/api/app-artifacts/{key}"),
            Some("op"),
            "",
            vec![],
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        // Metadata alone still exists, but never yields a successful download.
        assert_eq!(
            committed_publication(&store.info(&key).await.unwrap()).unwrap(),
            p
        );
        let _ = stream.info().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires nats-server and KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive"]
    async fn authenticated_api_integrity_immutability_and_legacy_regression() {
        assert_eq!(std::env::var(ENABLE).as_deref(), Ok("backend-exclusive"));
        let app = fixture::app().await;
        sqlx::query("INSERT INTO users (username, password_hash, role, allowed_features) VALUES ('viewer', 'x', 'viewer', NULL), ('restricted', 'x', 'operator', '[]')").execute(&app.pool).await.unwrap();
        let p = publication("windows-x86_64-msvc.exe", b"data");
        let json = serde_json::to_vec(&p).unwrap();
        let (ct, body) =
            fixture::multipart(&[("metadata", None, &json), ("file", Some("bytes"), b"data")]);
        for user in ["viewer", "restricted"] {
            assert_eq!(
                request(
                    &app,
                    Method::POST,
                    "/api/app-artifacts",
                    Some(user),
                    &ct,
                    body.clone()
                )
                .await
                .status(),
                StatusCode::FORBIDDEN
            );
        }
        for method in [Method::POST, Method::GET] {
            let path = if method == Method::POST {
                "/api/app-artifacts".into()
            } else {
                format!(
                    "/api/app-artifacts/{}",
                    p.identity.app_package_key().unwrap()
                )
            };
            assert_eq!(
                request(&app, method, &path, None, "", vec![])
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            http_publish(&app, &p, b"wrong").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert!(
            store(&app.js)
                .await
                .unwrap()
                .info(p.identity.app_package_key().unwrap())
                .await
                .is_err()
        );
        assert_eq!(
            http_publish(&app, &p, b"data").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            http_publish(&app, &p, b"data").await.status(),
            StatusCode::OK
        );
        let conflict = Publication {
            integrity: ArtifactIntegrity::of(b"other"),
            ..p.clone()
        };
        assert_eq!(
            http_publish(&app, &conflict, b"other").await.status(),
            StatusCode::CONFLICT
        );
        let key = p.identity.app_package_key().unwrap();
        assert_eq!(
            request(
                &app,
                Method::GET,
                &format!("/api/app-artifacts/{key}/metadata"),
                Some("viewer"),
                "",
                vec![]
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            request(
                &app,
                Method::GET,
                &format!("/api/app-artifacts/{key}"),
                Some("restricted"),
                "",
                vec![]
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        for method in [Method::DELETE, Method::POST, Method::PUT] {
            assert_eq!(
                request(
                    &app,
                    method,
                    &format!("/api/app-artifacts/{key}"),
                    Some("op"),
                    "",
                    vec![]
                )
                .await
                .status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        for method in [Method::POST, Method::DELETE] {
            let response = request(
                &app,
                method,
                "/api/app-packages/cli%2F1.2.3/windows-x86_64-msvc.exe",
                Some("op"),
                "",
                vec![],
            )
            .await;
            assert!(!response.status().is_success());
        }
        let metadata_bytes = serde_json::to_vec(&p).unwrap();
        for (suffix, expected) in [
            ("", b"data".as_slice()),
            ("/metadata", metadata_bytes.as_slice()),
        ] {
            let response = request(
                &app,
                Method::GET,
                &format!("/api/app-artifacts/{key}{suffix}"),
                Some("op"),
                "",
                vec![],
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                &axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap()[..],
                expected
            );
        }
        for bytes in [b"old".as_slice(), b"replacement"] {
            let (ct, body) = fixture::multipart(&[("file", Some("legacy.exe"), bytes)]);
            assert_eq!(
                request(
                    &app,
                    Method::POST,
                    "/api/app-packages/tool/1",
                    Some("op"),
                    &ct,
                    body
                )
                .await
                .status(),
                StatusCode::OK
            );
            let response = request(
                &app,
                Method::GET,
                "/api/app-packages/tool/1",
                Some("op"),
                "",
                vec![],
            )
            .await;
            assert_eq!(
                &axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap()[..],
                bytes
            );
        }
        let indexed_store = store(&app.js).await.unwrap();
        let canonical = indexed_store.info(&key).await.unwrap();
        crate::projector::object_meta::apply(&app.pool, OBJECT_APP_PACKAGES, &canonical)
            .await
            .unwrap();
        let (staging_name, staging_info) = stage(&app.js, &p, b"data").await;
        crate::projector::object_meta::apply(&app.pool, OBJECT_APP_PACKAGES, &staging_info)
            .await
            .unwrap();
        discard_stage(&indexed_store, &staging_name).await;
        let response = request(
            &app,
            Method::GET,
            "/api/app-packages",
            Some("op"),
            "",
            vec![],
        )
        .await;
        let rows: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["name"], "tool");
        assert_eq!(
            request(
                &app,
                Method::DELETE,
                "/api/app-packages/tool/1",
                Some("op"),
                "",
                vec![]
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        for path in [
            format!("/api/app-packages/{key}"),
            format!("/api/app-packages/{}", key.replacen('/', "%2F", 1)),
            format!(
                "/api/app-packages/{}",
                key.rsplit_once('/')
                    .map(|(prefix, suffix)| format!("{}/{}", prefix.replace('/', "%2F"), suffix))
                    .unwrap()
            ),
        ] {
            // An unmatched route can fall through to the SPA; the invariant
            // is that none of these requests can delete the publication.
            let response = request(&app, Method::DELETE, &path, Some("op"), "", vec![]).await;
            assert_ne!(response.status(), StatusCode::NO_CONTENT, "{path}");
            assert!(!indexed_store.info(&key).await.unwrap().deleted, "{path}");
        }
        assert!(store(&app.js).await.unwrap().info(key).await.is_ok());
    }
}
