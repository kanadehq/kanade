//! Read-only delivery of approved deployment artifacts (SPEC §2.13).
//!
//! The Backend copies the committed, signed record and bytes of an artifact
//! that an approved, unexpired plan references from `OBJ_app_packages` into
//! this dedicated Object Store. One canonical ObjectInfo per artifact is the
//! only completion point: chunks are written under a fresh nuid first, and
//! the ObjectInfo naming them is published once.
//!
//! Agents read with exact direct GET requests on the stream API subject
//! alone, so their broker role needs no consumer, stream-info or write
//! grant. The copy is transport, never authority: the Agent still verifies
//! the signed envelope, the plan, current local publisher trust, the
//! manifest, the digest and the size before installing. Every Agent shares
//! one broker role, so every Agent can read every artifact delivered here;
//! plan targeting decides who installs it.

use async_nats::jetstream::object_store::ObjectInfo;
use async_nats::{Client, Message, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use serde::Deserialize;

use crate::artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactRole, ArtifactSha256};

pub const BUCKET: &str = crate::kv::OBJECT_DEPLOYMENT_ARTIFACTS;
pub const STREAM: &str = "OBJ_deployment_artifacts";
/// The single Agent grant. The request body selects the message; the broker
/// confines it to this stream.
pub const DIRECT_GET: &str = "$JS.API.DIRECT.GET.OBJ_deployment_artifacts";
/// The committed publication record, copied verbatim from `OBJ_app_packages`.
pub const RECORD: &str = "kanade.artifact.v1";
/// Roles whose approved artifacts are delivered. Client and Backend packages
/// use the same layout once their install paths exist.
pub const ROLES: &[ArtifactRole] = &[ArtifactRole::Cli];
/// Every chunk is this size except the last. The Backend writes it and
/// `async-nats` uses it by default; [`delivered`] requires the count it implies.
pub const CHUNK_SIZE: usize = 128 * 1024;

pub fn meta_subject(key: &str) -> String {
    format!("$O.{BUCKET}.M.{}", URL_SAFE.encode(key))
}

pub fn chunk_subject(nuid: &str) -> String {
    format!("$O.{BUCKET}.C.{nuid}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    #[error("deployment artifact request failed")]
    Request,
    #[error("deployment artifact request was rejected")]
    Rejected,
    #[error("deployment artifact response is malformed")]
    Malformed,
}

/// The committed record of a signed publication. Unsigned (legacy)
/// publications are never delivered.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveredRecord {
    pub identity: ArtifactIdentity,
    pub integrity: ArtifactIntegrity,
    pub signed: DeliveredSignature,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveredSignature {
    pub manifest: String,
    pub manifest_sha256: ArtifactSha256,
    pub publisher_key_id: String,
    pub publisher_key: String,
}

/// Check that `info` is a live, self-consistent delivery of `key` and decode
/// its record. Says nothing about trust: that stays with the installer.
pub fn delivered(info: &ObjectInfo, key: &str) -> Result<DeliveredRecord, ReadError> {
    let record: DeliveredRecord = info
        .metadata
        .get(RECORD)
        .and_then(|record| serde_json::from_str(record).ok())
        .ok_or(ReadError::Malformed)?;
    let size = record.integrity.size_bytes;
    // The nuid is spliced into a subject: anything but letters and digits
    // could address other chunks or act as a wildcard.
    let consistent = !info.deleted
        && !info.nuid.is_empty()
        && info.nuid.bytes().all(|b| b.is_ascii_alphanumeric())
        && info.bucket == BUCKET
        && info.name == key
        && info.options.as_ref().is_none_or(|o| {
            o.link.is_none() && o.max_chunk_size.is_none_or(|max| max == CHUNK_SIZE)
        })
        && record.identity.app_package_key().ok().as_deref() == Some(key)
        && size > 0
        && info.size as u64 == size
        && info.chunks as u64 == size.div_ceil(CHUNK_SIZE as u64)
        && info.digest.as_deref() == Some(&record.integrity.sha256.to_object_store_digest())
        && ArtifactSha256::of(record.signed.manifest.as_bytes()) == record.signed.manifest_sha256;
    consistent.then_some(record).ok_or(ReadError::Malformed)
}

async fn direct_get(
    client: &Client,
    body: serde_json::Value,
    subject: &str,
) -> Result<Option<(u64, Message)>, ReadError> {
    let body = serde_json::to_vec(&body).map_err(|_| ReadError::Malformed)?;
    let reply = client
        .request(DIRECT_GET, body.into())
        .await
        .map_err(|_| ReadError::Request)?;
    if reply.status == Some(StatusCode::NOT_FOUND) {
        return Ok(None);
    }
    if reply.status.is_some() {
        return Err(ReadError::Rejected);
    }
    let headers = reply.headers.as_ref().ok_or(ReadError::Malformed)?;
    let header = |name: &str| headers.get(name).map(|value| value.as_str());
    let sequence = header("Nats-Sequence")
        .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seq| *seq != 0);
    match sequence {
        Some(seq)
            if header("Nats-Stream") == Some(STREAM) && header("Nats-Subject") == Some(subject) =>
        {
            Ok(Some((seq, reply)))
        }
        _ => Err(ReadError::Malformed),
    }
}

/// The current ObjectInfo for `key`, including a deletion marker if one is
/// stored. `None` when nothing is delivered under that key.
pub async fn read_info(client: &Client, key: &str) -> Result<Option<ObjectInfo>, ReadError> {
    let subject = meta_subject(key);
    let Some((_, message)) = direct_get(
        client,
        serde_json::json!({ "last_by_subj": subject }),
        &subject,
    )
    .await?
    else {
        return Ok(None);
    };
    serde_json::from_slice(&message.payload)
        .map(Some)
        .map_err(|_| ReadError::Malformed)
}

/// The first chunk of `nuid` at or after stream sequence `from`. The caller
/// bounds each chunk by [`CHUNK_SIZE`].
pub async fn read_chunk(
    client: &Client,
    nuid: &str,
    from: u64,
) -> Result<Option<(u64, Message)>, ReadError> {
    let subject = chunk_subject(nuid);
    direct_get(
        client,
        serde_json::json!({ "seq": from, "next_by_subj": subject }),
        &subject,
    )
    .await
}

#[cfg(test)]
mod tests {
    use async_nats::jetstream::object_store::ObjectOptions;

    use super::*;

    const KEY: &str = "cli/1.0.0/linux-x86_64-musl.tar_gz";

    fn valid(len: usize) -> ObjectInfo {
        let bytes = vec![7u8; len];
        let integrity = ArtifactIntegrity::of(&bytes);
        let manifest = "signed manifest";
        let record = serde_json::json!({
            "identity": ArtifactIdentity::from_app_package_key(KEY).unwrap(),
            "integrity": integrity,
            "signed": {
                "manifest": manifest,
                "manifest_sha256": ArtifactSha256::of(manifest.as_bytes()),
                "publisher_key_id": "k",
                "publisher_key": "{}",
            },
        });
        serde_json::from_value(serde_json::json!({
            "name": KEY,
            "bucket": BUCKET,
            "nuid": "0123456789abcdefABCDEF",
            "size": len,
            "chunks": len.div_ceil(CHUNK_SIZE),
            "digest": integrity.sha256.to_object_store_digest(),
            "options": { "max_chunk_size": CHUNK_SIZE },
            "metadata": { RECORD: record.to_string() },
        }))
        .unwrap()
    }

    #[test]
    fn only_a_live_self_consistent_delivery_is_accepted() {
        let len = 2 * CHUNK_SIZE + 1;
        assert!(delivered(&valid(len), KEY).is_ok());
        let mut no_options = valid(len);
        no_options.options = None;
        assert!(delivered(&no_options, KEY).is_ok());
        assert!(delivered(&valid(CHUNK_SIZE), KEY).is_ok());

        type Tamper = fn(&mut ObjectInfo);
        let rejected: [(&str, Tamper); 21] = [
            ("deleted", |i| i.deleted = true),
            ("empty nuid", |i| i.nuid.clear()),
            ("wildcard nuid", |i| i.nuid = ">".into()),
            ("token wildcard nuid", |i| i.nuid = "*".into()),
            ("nuid with a subject separator", |i| i.nuid = "a.b".into()),
            ("committed bucket", |i| i.bucket = "app_packages".into()),
            ("other bucket", |i| i.bucket = String::new()),
            ("other name", |i| {
                i.name = "cli/1.0.1/linux-x86_64-musl.tar_gz".into()
            }),
            ("link", |i| {
                i.options = Some(ObjectOptions {
                    link: Some(Default::default()),
                    max_chunk_size: None,
                })
            }),
            ("other chunk size", |i| {
                i.options = Some(ObjectOptions {
                    link: None,
                    max_chunk_size: Some(CHUNK_SIZE / 2),
                })
            }),
            ("size above the record", |i| i.size += 1),
            ("size below the record", |i| i.size -= 1),
            ("no chunks", |i| i.chunks = 0),
            ("one chunk short", |i| i.chunks -= 1),
            ("one chunk extra", |i| i.chunks += 1),
            ("no digest", |i| i.digest = None),
            ("other digest", |i| {
                i.digest = Some(ArtifactSha256::of(b"other").to_object_store_digest())
            }),
            ("no record", |i| i.metadata.clear()),
            ("unparseable record", |i| {
                i.metadata.insert(RECORD.into(), "{".into());
            }),
            ("unknown record field", |i| {
                edit_record(i, |r| r["extra"] = 1.into())
            }),
            ("manifest digest mismatch", |i| {
                edit_record(i, |r| r["signed"]["manifest"] = "other manifest".into())
            }),
        ];
        for (name, tamper) in rejected {
            let mut info = valid(len);
            tamper(&mut info);
            assert_eq!(delivered(&info, KEY), Err(ReadError::Malformed), "{name}");
        }
        type Edit = fn(&mut serde_json::Value);
        let records: [(&str, Edit); 2] = [
            ("unsigned record", |r| {
                r.as_object_mut().unwrap().remove("signed");
            }),
            ("record for another key", |r| {
                r["identity"] = serde_json::to_value(
                    ArtifactIdentity::from_app_package_key("cli/9.9.9/linux-x86_64-musl.tar_gz")
                        .unwrap(),
                )
                .unwrap()
            }),
        ];
        for (name, record) in records {
            let mut info = valid(len);
            edit_record(&mut info, record);
            assert_eq!(delivered(&info, KEY), Err(ReadError::Malformed), "{name}");
        }
        // The object must also be the one asked for.
        assert_eq!(
            delivered(&valid(len), "cli/1.0.1/linux-x86_64-musl.tar_gz"),
            Err(ReadError::Malformed)
        );
        // An empty artifact has no chunk to read and is never delivered.
        let mut empty = valid(0);
        empty.chunks = 1;
        assert_eq!(delivered(&empty, KEY), Err(ReadError::Malformed));
    }

    fn edit_record(info: &mut ObjectInfo, edit: impl FnOnce(&mut serde_json::Value)) {
        let mut record: serde_json::Value = serde_json::from_str(&info.metadata[RECORD]).unwrap();
        edit(&mut record);
        info.metadata.insert(RECORD.into(), record.to_string());
    }
}
