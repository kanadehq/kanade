//! Read-only publisher trust delivery over exact JetStream INFO and direct GET subjects.

use anyhow::{Context, Result, bail, ensure};
use async_nats::jetstream::ErrorCode;
use async_nats::jetstream::response::Response;
use async_nats::jetstream::stream::{
    DiscardPolicy, Info, PersistenceMode, RetentionPolicy, StorageType,
};
use async_nats::{Client, HeaderMap, Message, StatusCode};

use crate::publisher_trust::{
    MAX_DELIVERY_STATE_BYTES, TrustRoot, VerifiedTrustState, verify_trust_state,
};

pub const STREAM: &str = "KV_publisher_trust";
pub const CURRENT: &str = "$KV.publisher_trust.current";
const STREAM_INFO: &str = "$JS.API.STREAM.INFO.KV_publisher_trust";
const DIRECT_GET: &str = "$JS.API.DIRECT.GET.KV_publisher_trust.$KV.publisher_trust.current";
// JetStream counts the persisted header block against max_msg_size. Reserve
// room for both sequence expectations (up to 20 digits) and the stream name.
pub const MIN_MESSAGE_BYTES: i32 = MAX_DELIVERY_STATE_BYTES as i32 + 164;
pub const MAX_MESSAGE_BYTES: i32 = MAX_DELIVERY_STATE_BYTES as i32 + 256;

/// Keep this for the life of the normal worker, including across reconnects.
#[derive(Default)]
pub struct StreamEpoch {
    created_nanos: Option<i128>,
}

impl StreamEpoch {
    fn observe(&mut self, info: &Info) -> Result<()> {
        let created = info.created.unix_timestamp_nanos();
        ensure!(
            *self.created_nanos.get_or_insert(created) == created,
            "publisher trust stream was replaced; stop delivery, review broker state, and restart"
        );
        Ok(())
    }
}

/// Transport-checked current value; its signature still needs verification.
pub struct Current {
    pub revision: u64,
    message: Message,
}

impl Current {
    pub fn payload(&self) -> &[u8] {
        &self.message.payload
    }

    pub fn verify(&self, root: &TrustRoot) -> Result<VerifiedTrustState> {
        // Do not surface parse diagnostics: they can include unsigned input.
        verify_trust_state(self.payload(), root)
            .map_err(|_| anyhow::anyhow!("publisher trust current has invalid signed state"))
    }
}

pub async fn read_stream_info(client: &Client, epoch: &mut StreamEpoch) -> Result<Info> {
    let reply = client
        .request(STREAM_INFO, Default::default())
        .await
        .map_err(|err| {
            anyhow::anyhow!("publisher trust stream info request failed: {}", err.kind())
        })?;
    ensure!(
        reply.status.is_none(),
        "publisher trust stream info returned an invalid status"
    );
    let info = match serde_json::from_slice::<Response<Info>>(&reply.payload) {
        Ok(Response::Ok(info)) => info,
        Ok(Response::Err { error }) if error.error_code() == ErrorCode::STREAM_NOT_FOUND => {
            bail!("publisher trust stream is missing")
        }
        Ok(Response::Err { .. }) => bail!("publisher trust stream info was rejected"),
        Err(_) => bail!("publisher trust stream info is malformed"),
    };
    validate_stream(&info)?;
    // Pin verified metadata even if GET or the rest of the cycle fails.
    epoch.observe(&info)?;
    Ok(info)
}

/// Read current with checked stream configuration, incarnation and message metadata.
/// Callers should bound the entire operation: a concurrent write can require a retry.
pub async fn read_current(
    client: &Client,
    epoch: &mut StreamEpoch,
) -> Result<(Info, Option<Current>)> {
    loop {
        let info = read_stream_info(client, epoch).await?;
        let reply = client
            .request(DIRECT_GET, Default::default())
            .await
            .map_err(|err| anyhow::anyhow!("publisher trust direct GET failed: {}", err.kind()))?;
        let current = parse_current(reply)?;
        match &current {
            Some(value) if value.revision > info.state.last_sequence => continue,
            Some(value) => ensure!(
                info.state.messages == 1
                    && info.state.first_sequence == value.revision
                    && info.state.last_sequence == value.revision,
                "publisher trust direct GET did not return the current stream revision"
            ),
            None if info.state.messages != 0 || info.state.bytes != 0 => {
                bail!("publisher trust direct GET did not return the stored current")
            }
            None => {}
        }
        return Ok((info, current));
    }
}

fn validate_stream(info: &Info) -> Result<()> {
    let c = &info.config;
    ensure!(
        c.name == STREAM && c.subjects == [CURRENT] && c.allow_direct && !c.mirror_direct,
        "publisher trust stream configuration: expected exact current subject and direct GET"
    );
    ensure!(
        c.storage == StorageType::File
            && c.persist_mode != Some(PersistenceMode::Async)
            && c.retention == RetentionPolicy::Limits
            && c.discard == DiscardPolicy::New
            && c.max_messages_per_subject == 1
            && !c.discard_new_per_subject,
        "publisher trust stream configuration: expected file storage, history one and discard new"
    );
    // With DiscardNew the file store may need room for both messages when
    // replacing current with a larger value. Include the subject and record
    // metadata (34 bytes with headers) in each message's storage allowance.
    let replacement_bytes = 2 * (i64::from(c.max_message_size) + CURRENT.len() as i64 + 34);
    ensure!(
        (MIN_MESSAGE_BYTES..=MAX_MESSAGE_BYTES).contains(&c.max_message_size)
            && (c.max_bytes == -1 || c.max_bytes >= replacement_bytes)
            && (c.max_messages == -1 || c.max_messages > 0),
        "publisher trust stream configuration: invalid message or stream capacity"
    );
    ensure!(
        c.max_age.is_zero()
            && !c.allow_message_ttl
            && c.subject_delete_marker_ttl.is_none_or(|ttl| ttl.is_zero())
            && !c.allow_message_schedules
            && c.pause_until.is_none(),
        "publisher trust stream configuration: expiry or scheduling enabled"
    );
    ensure!(
        c.sources.as_ref().is_none_or(Vec::is_empty)
            && c.mirror.is_none()
            && c.republish.is_none()
            && c.subject_transform.is_none()
            && info.mirror.is_none()
            && info.sources.is_empty(),
        "publisher trust stream configuration: forwarding or subject transform enabled"
    );
    ensure!(
        !c.no_ack
            && !c.sealed
            && !c.allow_rollup
            && !c.allow_message_counter
            && !c.allow_atomic_publish
            && !c.allow_batch_publish
            && c.first_sequence.is_none_or(|seq| seq <= 1),
        "publisher trust stream configuration: unsupported write settings"
    );
    ensure!(
        info.state.messages <= 1,
        "publisher trust stream has more than one current value"
    );
    Ok(())
}

fn parse_current(mut reply: Message) -> Result<Option<Current>> {
    if reply.status == Some(StatusCode::NOT_FOUND) {
        ensure!(
            reply.description.as_deref() == Some("Message Not Found")
                && reply.payload.is_empty()
                && reply.headers.as_ref().is_none_or(HeaderMap::is_empty),
            "publisher trust direct GET returned an invalid missing-value response"
        );
        return Ok(None);
    }
    ensure!(
        reply.status.is_none(),
        "publisher trust direct GET returned an error status"
    );
    let headers = reply
        .headers
        .take()
        .context("publisher trust direct GET has no metadata")?;
    if let Some(operation) = headers.get("KV-Operation") {
        ensure!(
            headers.get_all("KV-Operation").count() == 1,
            "publisher trust direct GET has repeated headers"
        );
        match operation.as_str() {
            "PUT" => {}
            "DEL" | "PURGE" => bail!("publisher trust current is a tombstone"),
            _ => bail!("publisher trust direct GET has an unexpected KV operation"),
        }
    }
    ensure!(
        headers.get("Nats-Marker-Reason").is_none(),
        "publisher trust current is a delete marker"
    );
    let (mut stream, mut subject, mut revision, mut timestamp) = (None, None, None, None);
    for (name, values) in headers.iter() {
        let [value] = values.as_slice() else {
            bail!("publisher trust direct GET has repeated headers")
        };
        let value = value.as_str();
        let name: &str = name.as_ref();
        match name {
            "Nats-Stream" => stream = Some(value),
            "Nats-Subject" => subject = Some(value),
            "Nats-Sequence" => revision = parse_sequence(value).filter(|seq| *seq != 0),
            "Nats-Time-Stamp" => timestamp = chrono::DateTime::parse_from_rfc3339(value).ok(),
            "KV-Operation" => {}
            "Nats-Expected-Stream" if value == STREAM => {}
            "Nats-Expected-Last-Sequence" | "Nats-Expected-Last-Subject-Sequence"
                if parse_sequence(value).is_some() => {}
            _ => bail!("publisher trust direct GET has an unexpected header or operation"),
        }
    }
    ensure!(
        stream == Some(STREAM) && subject == Some(CURRENT) && timestamp.is_some(),
        "publisher trust direct GET has invalid stream, subject or timestamp metadata"
    );
    let revision = revision.context("publisher trust direct GET has invalid revision metadata")?;
    ensure!(
        !reply.payload.is_empty() && reply.payload.len() <= MAX_DELIVERY_STATE_BYTES,
        "publisher trust current has invalid payload size"
    );
    Ok(Some(Current {
        revision,
        message: reply,
    }))
}

fn parse_sequence(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}
