use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use async_nats::header::{
    NATS_EXPECTED_LAST_SEQUENCE, NATS_EXPECTED_LAST_SUBJECT_SEQUENCE, NATS_EXPECTED_STREAM,
};
use async_nats::jetstream::ErrorCode;
use async_nats::jetstream::publish::PublishAck;
use async_nats::jetstream::response::Response;
use async_nats::jetstream::stream::{
    DiscardPolicy, Info, PersistenceMode, RetentionPolicy, StorageType,
};
use async_nats::{Client, HeaderMap, Message, Request, RequestErrorKind, StatusCode};
use bytes::Bytes;
use kanade_shared::publisher_trust::{
    ApplyOutcome, MAX_DELIVERY_STATE_BYTES, TrustPublicationSnapshot, TrustRoot,
    VerifiedTrustState, verify_trust_state,
};

const STREAM: &str = "KV_publisher_trust";
const CURRENT: &str = "$KV.publisher_trust.current";
const STREAM_INFO: &str = "$JS.API.STREAM.INFO.KV_publisher_trust";
const DIRECT_GET: &str = "$JS.API.DIRECT.GET.KV_publisher_trust.$KV.publisher_trust.current";
const ACK_TIMEOUT: Duration = Duration::from_secs(1);
// JetStream counts the persisted header block against max_msg_size. Reserve
// room for both sequence expectations (up to 20 digits) and the stream name.
const MIN_MESSAGE_BYTES: i32 = MAX_DELIVERY_STATE_BYTES as i32 + 164;
const MAX_MESSAGE_BYTES: i32 = MAX_DELIVERY_STATE_BYTES as i32 + 256;

pub(super) struct Observation {
    pub(super) snapshot: TrustPublicationSnapshot,
    pub(super) revision: u64,
}

/// Keep this for the life of the normal worker, including across reconnects.
#[derive(Default)]
pub(super) struct StreamEpoch {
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

struct Current {
    revision: u64,
    payload: Bytes,
}

impl Current {
    fn verify(&self, root: &TrustRoot) -> Result<VerifiedTrustState> {
        // Do not surface parse diagnostics: they can include unsigned input.
        verify_trust_state(&self.payload, root)
            .map_err(|_| anyhow::anyhow!("publisher trust current has invalid signed state"))
    }
}

pub(super) async fn reconcile<Fut>(
    client: &Client,
    initialize: bool,
    epoch: &mut StreamEpoch,
    snapshot: impl Fn() -> Fut,
) -> Result<Observation>
where
    Fut: Future<Output = Result<(TrustPublicationSnapshot, TrustRoot)>>,
{
    ensure!(
        client.max_payload() >= MIN_MESSAGE_BYTES as usize,
        "publisher trust broker max_payload is too small for CAS"
    );
    let (info, mut current) = read_current(client, epoch).await?;
    if initialize {
        ensure!(
            current.is_none() && info.state.last_sequence == 0,
            "publisher trust stream is not pristine; initialization refused"
        );
        let (candidate, root) = snapshot().await.context("take publication snapshot")?;
        let candidate_state = verify_candidate(&candidate, &root)?;
        revalidate_before_write(client, epoch, &candidate, &root, &snapshot).await?;
        let acknowledged = compare_and_swap(client, 0, candidate_state.canonical_bytes()).await?;
        let (_, confirmed) = read_current(client, epoch).await?;
        let confirmed =
            confirmed.context("publisher trust initialization could not confirm current")?;
        ensure!(
            acknowledged.is_none_or(|revision| revision == confirmed.revision)
                && confirmed.verify(&root)?.canonical_bytes() == candidate_state.canonical_bytes(),
            "publisher trust initialization winner differs from the local baseline"
        );
        return Ok(Observation {
            snapshot: candidate,
            revision: confirmed.revision,
        });
    }

    loop {
        let current_value = current
            .context("publisher trust current is missing; initialization is not automatic")?;
        let (candidate, root) = snapshot().await.context("take publication snapshot")?;
        let current_state = current_value.verify(&root)?;
        let candidate_state = verify_candidate(&candidate, &root)?;
        let outcome = current_state
            .check_successor(&candidate_state)
            .context("publisher trust candidate cannot succeed current")?;
        if outcome == ApplyOutcome::Unchanged {
            return Ok(Observation {
                snapshot: candidate,
                revision: current_value.revision,
            });
        }
        revalidate_before_write(client, epoch, &candidate, &root, &snapshot).await?;
        let min_revision = compare_and_swap(
            client,
            current_value.revision,
            candidate_state.canonical_bytes(),
        )
        .await?
        .unwrap_or(current_value.revision);

        // Even a valid ACK identifies a committed write, not today's current.
        // Verify the reread winner and take a fresh local snapshot before any
        // retry. A deletion never turns an update into a create.
        let (fresh_info, fresh_current) = read_current(client, epoch).await?;
        ensure!(
            fresh_info.state.last_sequence >= min_revision,
            "publisher trust stream revision moved backwards"
        );
        current = fresh_current;
    }
}

fn verify_candidate(
    candidate: &TrustPublicationSnapshot,
    root: &TrustRoot,
) -> Result<VerifiedTrustState> {
    ensure!(
        !candidate.canonical_bytes.is_empty()
            && candidate.canonical_bytes.len() <= MAX_DELIVERY_STATE_BYTES,
        "publisher trust publication snapshot has invalid size"
    );
    verify_trust_state(&candidate.canonical_bytes, root)
        .map_err(|_| anyhow::anyhow!("local publication snapshot has invalid signed state"))
}

async fn read_stream_info(client: &Client, epoch: &mut StreamEpoch) -> Result<Info> {
    let reply = client
        .request(STREAM_INFO, Bytes::new())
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

async fn read_current(client: &Client, epoch: &mut StreamEpoch) -> Result<(Info, Option<Current>)> {
    loop {
        let info = read_stream_info(client, epoch).await?;
        let reply = client
            .request(DIRECT_GET, Bytes::new())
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

fn parse_current(reply: Message) -> Result<Option<Current>> {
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
        payload: reply.payload,
    }))
}

fn parse_sequence(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

async fn revalidate_before_write<Fut>(
    client: &Client,
    epoch: &mut StreamEpoch,
    candidate: &TrustPublicationSnapshot,
    root: &TrustRoot,
    snapshot: &impl Fn() -> Fut,
) -> Result<()>
where
    Fut: Future<Output = Result<(TrustPublicationSnapshot, TrustRoot)>>,
{
    // Check the incarnation after the initial snapshot, but do not use
    // that snapshot's freshness across a broker round trip.
    read_stream_info(client, epoch).await?;
    let (fresh, fresh_root) = snapshot()
        .await
        .context("revalidate publication snapshot")?;
    ensure!(
        &fresh_root == root && &fresh == candidate,
        "publisher trust publication candidate changed before CAS"
    );
    Ok(())
}

/// Return no revision when current must be verified again before drawing any
/// conclusion about this send. The ACK deadline leaves room for that reread.
async fn compare_and_swap(client: &Client, expected: u64, payload: &[u8]) -> Result<Option<u64>> {
    let mut headers = HeaderMap::new();
    let expected_header = expected.to_string();
    headers.insert(NATS_EXPECTED_STREAM, STREAM);
    headers.insert(
        NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
        expected_header.as_str(),
    );
    // In this single-subject stream the stream and subject sequences must
    // agree. In particular a deletion can reset the subject but not the stream.
    headers.insert(NATS_EXPECTED_LAST_SEQUENCE, expected_header.as_str());
    let request = Request::new()
        .headers(headers)
        .payload(Bytes::copy_from_slice(payload))
        .timeout(Some(ACK_TIMEOUT));
    let reply = match client.send_request(CURRENT, request).await {
        Ok(reply) => reply,
        Err(err) if err.kind() == RequestErrorKind::MaxPayloadExceeded => {
            bail!("publisher trust compare-and-swap exceeds broker payload limit")
        }
        Err(_) => return Ok(None),
    };
    if reply.status.is_some() || reply.headers.as_ref().is_some_and(|h| !h.is_empty()) {
        return Ok(None);
    }
    match serde_json::from_slice::<Response<PublishAck>>(&reply.payload) {
        Ok(Response::Ok(ack))
            if ack.stream == STREAM
                && !ack.duplicate
                && ack.sequence > expected
                && ack.value.is_none()
                && ack.batch_id.is_none()
                && ack.batch_size.is_none() =>
        {
            Ok(Some(ack.sequence))
        }
        Ok(Response::Err { error })
            if error.error_code() != ErrorCode::STREAM_WRONG_LAST_SEQUENCE
                && error.error_code().0 != 0 =>
        {
            bail!(
                "publisher trust compare-and-swap rejected (JetStream code {})",
                error.error_code().0
            )
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
pub(super) mod tests;
