use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use async_nats::header::{
    NATS_EXPECTED_LAST_SEQUENCE, NATS_EXPECTED_LAST_SUBJECT_SEQUENCE, NATS_EXPECTED_STREAM,
};
use async_nats::jetstream::ErrorCode;
use async_nats::jetstream::publish::PublishAck;
use async_nats::jetstream::response::Response;
use async_nats::{Client, HeaderMap, Request, RequestErrorKind};
use bytes::Bytes;
use kanade_shared::publisher_trust::{
    ApplyOutcome, MAX_DELIVERY_STATE_BYTES, TrustPublicationSnapshot, TrustRoot,
    VerifiedTrustState, verify_trust_state,
};

pub(super) use kanade_shared::publisher_trust_broker::StreamEpoch;
use kanade_shared::publisher_trust_broker::{
    CURRENT, MIN_MESSAGE_BYTES, STREAM, read_current, read_stream_info,
};

const ACK_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Observation {
    pub(super) snapshot: TrustPublicationSnapshot,
    pub(super) revision: u64,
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
