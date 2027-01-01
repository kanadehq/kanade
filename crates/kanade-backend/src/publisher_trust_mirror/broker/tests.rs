use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
use async_nats::jetstream::stream::Info;
use async_nats::jetstream::stream::{Config, DiscardPolicy, StorageType, Stream};
use kanade_shared::package_manifest::PublisherSigningKey;
use kanade_shared::publisher_trust::{TrustStateClaims, sign_trust_state};
use kanade_shared::publisher_trust_broker::{Current, MAX_MESSAGE_BYTES};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::api::test_broker::TestBroker;

mod durability;
#[cfg(unix)]
mod freshness;

async fn broker() -> (Client, TestBroker) {
    let (client, broker) = TestBroker::start().await;
    assert_eq!(client.server_info().version, "2.14.3");
    (client, broker)
}

fn config() -> Config {
    Config {
        name: STREAM.into(),
        subjects: vec![CURRENT.into()],
        max_messages_per_subject: 1,
        max_message_size: MAX_MESSAGE_BYTES,
        max_bytes: 256 * 1024,
        discard: DiscardPolicy::New,
        storage: StorageType::File,
        num_replicas: 1,
        allow_direct: true,
        ..Default::default()
    }
}

pub(in crate::publisher_trust_mirror) async fn stream(client: &Client) -> Stream {
    async_nats::jetstream::new(client.clone())
        .create_stream(config())
        .await
        .unwrap()
}

fn snapshot_with(
    seed: u8,
    sequence: u64,
    issued_at: u64,
    not_after: u64,
    revoked: Vec<String>,
) -> (TrustPublicationSnapshot, TrustRoot) {
    let signer = PublisherSigningKey::from_seed([seed; 32]);
    let root = TrustRoot::from_signing_key(&signer);
    let trust_set_id = "fleet".to_owned();
    let claims = TrustStateClaims::new(
        trust_set_id.clone(),
        sequence,
        issued_at,
        not_after,
        vec![],
        revoked,
    )
    .unwrap();
    let canonical_bytes = sign_trust_state(&claims, &signer);
    let digest = verify_trust_state(&canonical_bytes, &root)
        .unwrap()
        .digest_hex();
    (
        TrustPublicationSnapshot {
            canonical_bytes,
            root_key_id: root.key_id().clone(),
            trust_set_id,
            sequence,
            not_after,
            digest,
        },
        root,
    )
}

fn baseline(sequence: u64) -> (TrustPublicationSnapshot, TrustRoot) {
    let now = chrono::Utc::now().timestamp() as u64;
    snapshot_with(1, sequence, now - 60, now + 600, vec![])
}

async fn run(
    client: &Client,
    initialize: bool,
    snapshot: impl AsyncFn() -> Result<(TrustPublicationSnapshot, TrustRoot)>,
) -> Result<Observation> {
    run_with_epoch(client, initialize, &mut StreamEpoch::default(), snapshot).await
}

async fn run_with_epoch(
    client: &Client,
    initialize: bool,
    epoch: &mut StreamEpoch,
    snapshot: impl AsyncFn() -> Result<(TrustPublicationSnapshot, TrustRoot)>,
) -> Result<Observation> {
    tokio::time::timeout(
        Duration::from_secs(5),
        reconcile(client, initialize, epoch, || snapshot()),
    )
    .await
    .expect("reconcile exceeded worker deadline")
}

pub(in crate::publisher_trust_mirror) async fn put(
    client: &Client,
    payload: Vec<u8>,
    headers: HeaderMap,
) -> u64 {
    let reply = client
        .request_with_headers(CURRENT, headers, payload.into())
        .await
        .unwrap();
    serde_json::from_slice::<PublishAck>(&reply.payload)
        .unwrap()
        .sequence
}

pub(in crate::publisher_trust_mirror) async fn confirmed(client: &Client) -> Current {
    read_current(client, &mut StreamEpoch::default())
        .await
        .unwrap()
        .1
        .expect("stored current")
}

fn reject(result: Result<Observation>, reason: &str) {
    let error = result.err().expect("reconciliation unexpectedly succeeded");
    assert!(format!("{error:#}").contains(reason), "{error:#}");
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn rejects_broker_payload_limit_before_reconciling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nats.conf");
    let limit = MIN_MESSAGE_BYTES - 1;
    std::fs::write(&path, format!("max_payload: {limit}\n")).unwrap();
    let mut command = std::process::Command::new("nats-server");
    command.arg("-c").arg(&path);
    let (client, _broker) = TestBroker::start_with(command).await.unwrap();
    assert_eq!(client.server_info().version, "2.14.3");
    assert_eq!(client.max_payload(), limit as usize);
    for initialize in [true, false] {
        reject(
            run(&client, initialize, async || {
                panic!("incompatible payload limit reached snapshot")
            })
            .await,
            "broker max_payload is too small for CAS",
        );
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn refuses_missing_bucket_and_incompatible_configuration_without_writing() {
    let (client, _broker) = broker().await;
    let js = async_nats::jetstream::new(client.clone());
    reject(
        run(&client, true, async || {
            panic!("invalid broker reached snapshot")
        })
        .await,
        "stream is missing",
    );
    let invalid = [
        Config {
            subjects: vec!["$KV.publisher_trust.*".into()],
            ..config()
        },
        Config {
            allow_direct: false,
            ..config()
        },
        Config {
            storage: StorageType::Memory,
            ..config()
        },
        Config {
            max_messages_per_subject: 2,
            ..config()
        },
        Config {
            discard: DiscardPolicy::Old,
            ..config()
        },
        Config {
            max_message_size: MAX_DELIVERY_STATE_BYTES as i32,
            ..config()
        },
        Config {
            max_bytes: i64::from(MAX_MESSAGE_BYTES),
            ..config()
        },
        Config {
            max_age: Duration::from_secs(60),
            ..config()
        },
        Config {
            allow_message_ttl: true,
            ..config()
        },
        Config {
            allow_atomic_publish: true,
            ..config()
        },
        Config {
            allow_batch_publish: true,
            ..config()
        },
        Config {
            republish: Some(async_nats::jetstream::stream::Republish {
                source: CURRENT.into(),
                destination: "outgoing.trust".into(),
                headers_only: false,
            }),
            ..config()
        },
    ];
    for cfg in invalid {
        let mut stream = js.create_stream(cfg).await.unwrap();
        reject(
            run(&client, true, async || {
                panic!("invalid broker reached snapshot")
            })
            .await,
            "stream configuration",
        );
        assert_eq!(stream.info().await.unwrap().state.last_sequence, 0);
        js.delete_stream(STREAM).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn explicit_initialization_and_equal_current_never_rewrite() {
    let (client, _broker) = broker().await;
    let _stream = stream(&client).await;
    reject(
        run(&client, false, async || Ok(baseline(2))).await,
        "current is missing",
    );
    let now = chrono::Utc::now().timestamp() as u64;
    let initial = run(&client, true, async || {
        Ok(snapshot_with(1, 1, now, now + 600, vec![]))
    })
    .await
    .unwrap();
    assert_eq!(initial.revision, 1);
    let equal = run(&client, false, async || {
        Ok(snapshot_with(1, 1, now, now + 600, vec![]))
    })
    .await
    .unwrap();
    assert_eq!(equal.revision, 1);
    reject(
        run(&client, true, async || Ok(baseline(2))).await,
        "not pristine",
    );
    let current = confirmed(&client).await;
    assert_eq!(current.revision, 1);
    assert_eq!(current.payload(), initial.snapshot.canonical_bytes);
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn init_race_only_accepts_equal_winner_and_zero_cas_cannot_resurrect() {
    let (client, _broker) = broker().await;
    let js = async_nats::jetstream::new(client.clone());
    let now = chrono::Utc::now().timestamp() as u64;
    let state = |seq| snapshot_with(1, seq, now - 60, now + 600, vec![]);
    for equal in [true, false] {
        let _stream = stream(&client).await;
        let calls = AtomicUsize::new(0);
        let result = run(&client, true, async || {
            let candidate = state(2);
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                let winner = if equal {
                    candidate.0.canonical_bytes.clone()
                } else {
                    state(1).0.canonical_bytes
                };
                assert_eq!(put(&client, winner, HeaderMap::new()).await, 1);
            }
            Ok(candidate)
        })
        .await;
        if equal {
            assert_eq!(result.unwrap().revision, 1);
        } else {
            reject(result, "initialization winner differs");
        }
        assert_eq!(confirmed(&client).await.revision, 1);
        js.delete_stream(STREAM).await.unwrap();
    }

    let mut stream = stream(&client).await;
    let calls = AtomicUsize::new(0);
    reject(
        run(&client, true, async || {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                assert_eq!(
                    put(&client, state(1).0.canonical_bytes, HeaderMap::new()).await,
                    1
                );
                assert!(stream.delete_message(1).await.unwrap());
            }
            Ok(state(2))
        })
        .await,
        "initialization could not confirm current",
    );
    assert_eq!(stream.info().await.unwrap().state.last_sequence, 1);
    assert!(
        read_current(&client, &mut StreamEpoch::default())
            .await
            .unwrap()
            .1
            .is_none()
    );
    reject(
        run(&client, true, async || Ok(baseline(2))).await,
        "not pristine",
    );
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn conflicts_recheck_fresh_candidate_and_keep_expired_lower_bound() {
    let (client, _broker) = broker().await;
    let _stream = stream(&client).await;
    let now = chrono::Utc::now().timestamp() as u64;
    let revoked = PublisherSigningKey::from_seed([2; 32])
        .trusted_key()
        .key_id()
        .as_str()
        .to_owned();
    let material = |seq, expired, revoked| {
        snapshot_with(
            1,
            seq,
            now - 600,
            if expired { now - 1 } else { now + 600 },
            revoked,
        )
    };
    let initial = material(1, false, vec![]).0.canonical_bytes;
    assert_eq!(put(&client, initial, HeaderMap::new()).await, 1);
    let calls = AtomicUsize::new(0);
    reject(
        run(&client, false, async || {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                let expired = material(3, true, vec![revoked.clone()]).0.canonical_bytes;
                assert_eq!(put(&client, expired, HeaderMap::new()).await, 2);
            }
            Ok(material(2, false, vec![revoked.clone()]))
        })
        .await,
        "lower than the stored 3",
    );
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    reject(
        run(&client, false, async || Ok(material(4, false, vec![]))).await,
        "would be undone",
    );
    assert_eq!(confirmed(&client).await.revision, 2);

    let calls = AtomicUsize::new(0);
    let equal = run(&client, false, async || {
        let candidate = material(4, false, vec![revoked.clone()]);
        if calls.fetch_add(1, Ordering::Relaxed) == 0 {
            assert_eq!(
                put(
                    &client,
                    candidate.0.canonical_bytes.clone(),
                    HeaderMap::new()
                )
                .await,
                3
            );
        }
        Ok(candidate)
    })
    .await
    .unwrap();
    assert_eq!(equal.revision, 3);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(confirmed(&client).await.revision, 3);

    let calls = AtomicUsize::new(0);
    let retried = run(&client, false, async || {
        let call = calls.fetch_add(1, Ordering::Relaxed);
        if call == 0 {
            let winner = material(5, false, vec![revoked.clone()]);
            assert_eq!(
                put(&client, winner.0.canonical_bytes, HeaderMap::new()).await,
                4
            );
        }
        let sequence = if call < 2 { 6 } else { 7 };
        Ok(material(sequence, false, vec![revoked.clone()]))
    })
    .await
    .unwrap();
    let current = confirmed(&client).await;
    assert_eq!(retried.revision, 5);
    assert_eq!(current.revision, retried.revision);
    assert_eq!(
        current.verify(&baseline(1).1).unwrap().claims().sequence(),
        7
    );
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn stream_recreation_is_refused_across_failed_cycles_and_reconnect() {
    let (client, _broker) = broker().await;
    let js = async_nats::jetstream::new(client.clone());
    let url = format!("nats://127.0.0.1:{}", client.server_info().port);
    let now = chrono::Utc::now().timestamp() as u64;
    let material = |sequence| snapshot_with(1, sequence, now - 60, now + 600, vec![]);
    for (operation, reason) in [("PUT", "lower than the stored 10"), ("DEL", "tombstone")] {
        let mut old = stream(&client).await;
        let mut headers = HeaderMap::new();
        headers.insert("KV-Operation", operation);
        assert_eq!(
            put(&client, material(10).0.canonical_bytes, headers).await,
            1
        );
        let mut epoch = StreamEpoch::default();
        reject(
            run_with_epoch(&client, false, &mut epoch, async || Ok(material(8))).await,
            reason,
        );
        assert_eq!(old.info().await.unwrap().state.last_sequence, 1);

        js.delete_stream(STREAM).await.unwrap();
        let _replacement = stream(&client).await;
        let lower = material(7).0.canonical_bytes;
        let revision = put(&client, lower.clone(), HeaderMap::new()).await;
        let reconnected = async_nats::connect(url.as_str()).await.unwrap();
        for client in [&client, &reconnected, &reconnected] {
            reject(
                run_with_epoch(client, false, &mut epoch, async || Ok(material(8))).await,
                "stream was replaced",
            );
            let current = confirmed(client).await;
            assert_eq!(current.revision, revision);
            assert_eq!(current.payload(), lower);
        }
        js.delete_stream(STREAM).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn replacement_during_snapshot_is_not_written_by_update_or_init() {
    let (client, _broker) = broker().await;
    let js = async_nats::jetstream::new(client.clone());
    for initialize in [false, true] {
        stream(&client).await;
        if !initialize {
            assert_eq!(
                put(&client, baseline(7).0.canonical_bytes, HeaderMap::new()).await,
                1
            );
        }

        let (replacement, root) = baseline(10);
        let result = run(&client, initialize, async || {
            // Reuse the exact stream name and expected revision, but not the
            // stream incarnation. Ordinary CAS headers alone accept this.
            js.delete_stream(STREAM).await.unwrap();
            stream(&client).await;
            if !initialize {
                assert_eq!(
                    put(
                        &client,
                        replacement.canonical_bytes.clone(),
                        HeaderMap::new()
                    )
                    .await,
                    1
                );
            }
            Ok(baseline(8))
        })
        .await;
        reject(result, "stream was replaced");

        let (info, current) = read_current(&client, &mut StreamEpoch::default())
            .await
            .unwrap();
        if initialize {
            assert!(current.is_none(), "initialization wrote to the replacement");
            assert_eq!(info.state.last_sequence, 0);
        } else {
            let current = current.unwrap();
            assert_eq!(current.revision, 1);
            assert_eq!(
                current.verify(&root).unwrap().digest_hex(),
                replacement.digest
            );
        }
        js.delete_stream(STREAM).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn never_repairs_malformed_oversize_tombstone_or_deleted_current() {
    let (client, _broker) = broker().await;
    let mut stream = stream(&client).await;
    let now = chrono::Utc::now().timestamp() as u64;
    let mut tombstone = HeaderMap::new();
    tombstone.insert("KV-Operation", "DEL");
    let mut duplicate = HeaderMap::new();
    duplicate.insert("KV-Operation", "PUT");
    duplicate.append("KV-Operation", "PUT");
    for (payload, headers, reason) in [
        (
            snapshot_with(2, 1, now - 60, now + 600, vec![])
                .0
                .canonical_bytes,
            HeaderMap::new(),
            "invalid signed state",
        ),
        (
            vec![b'x'; MAX_DELIVERY_STATE_BYTES + 1],
            HeaderMap::new(),
            "invalid payload size",
        ),
        (baseline(1).0.canonical_bytes, duplicate, "repeated headers"),
        (Vec::new(), tombstone, "tombstone"),
    ] {
        let revision = put(&client, payload, headers).await;
        reject(run(&client, false, async || Ok(baseline(2))).await, reason);
        assert_eq!(stream.info().await.unwrap().state.last_sequence, revision);
    }
    let last = stream.info().await.unwrap().state.last_sequence;
    assert!(stream.delete_message(last).await.unwrap());
    reject(
        run(&client, false, async || Ok(baseline(2))).await,
        "current is missing",
    );
    reject(
        run(&client, true, async || Ok(baseline(2))).await,
        "not pristine",
    );
    assert_eq!(stream.info().await.unwrap().state.last_sequence, last);
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn a_lost_ack_is_confirmed_by_reading_the_real_broker() {
    let (client, _broker) = broker().await;
    let _stream = stream(&client).await;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_address = listener.local_addr().unwrap();
    let server_port = client.server_info().port;
    let dropped = AtomicUsize::new(0);
    tokio::select! {
        () = async {
            let proxied = async_nats::connect(format!("nats://{proxy_address}")).await.unwrap();
            let now = chrono::Utc::now().timestamp() as u64;
            let initial = run(&proxied, true, async || Ok(snapshot_with(1, 1, now, now + 600, vec![]))).await.unwrap();
            assert_eq!(initial.revision, 1);
            let calls = AtomicUsize::new(0);
            let updated = run(&proxied, false, async || {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(snapshot_with(1, 2, now + 1, now + 600, vec![]))
            }).await.unwrap();
            assert_eq!(updated.revision, 2);
            assert_eq!(calls.load(Ordering::Relaxed), 3);
            assert_eq!(dropped.load(Ordering::Relaxed), 2);
            assert_eq!(confirmed(&client).await.payload(), updated.snapshot.canonical_bytes);
        } => {}
        result = intercept_publish_acks(&listener, server_port, async |_| {
            dropped.fetch_add(1, Ordering::Relaxed);
            false
        }) => panic!("proxy ended early: {result:?}"),
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn a_valid_ack_does_not_hide_a_malformed_new_current() {
    let (client, _broker) = broker().await;
    let mut stream = stream(&client).await;
    assert_eq!(
        put(&client, baseline(1).0.canonical_bytes, HeaderMap::new()).await,
        1
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_address = listener.local_addr().unwrap();
    let server_port = client.server_info().port;
    let now = chrono::Utc::now().timestamp() as u64;
    tokio::select! {
        () = async {
            let proxied = async_nats::connect(format!("nats://{proxy_address}")).await.unwrap();
            reject(run(&proxied, false, async || Ok(snapshot_with(1, 2, now, now + 600, vec![]))).await,
                "invalid signed state");
            assert_eq!(stream.info().await.unwrap().state.last_sequence, 3);
        } => {}
        result = intercept_publish_acks(&listener, server_port, async |ack| {
            assert_eq!(ack.sequence, 2);
            assert_eq!(put(&client, b"malformed".to_vec(), HeaderMap::new()).await, 3);
            true
        }) => panic!("proxy ended early: {result:?}"),
    }
}

pub(in crate::publisher_trust_mirror) async fn intercept_publish_acks(
    listener: &TcpListener,
    port: u16,
    forward_ack: impl AsyncFn(PublishAck) -> bool,
) -> io::Result<()> {
    intercept_replies(
        listener,
        port,
        async |payload: &[u8]| match serde_json::from_slice::<PublishAck>(payload) {
            Ok(ack) if ack.stream == STREAM => forward_ack(ack).await,
            _ => true,
        },
    )
    .await
}

async fn intercept_replies(
    listener: &TcpListener,
    port: u16,
    forward: impl AsyncFn(&[u8]) -> bool,
) -> io::Result<()> {
    let (mut downstream, _) = listener.accept().await?;
    let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut client_read, mut client_write) = downstream.split();
    let (server_read, mut server_write) = upstream.split();
    let to_client = async {
        let mut server_read = BufReader::new(server_read);
        let mut line = String::new();
        let mut payload = Vec::new();
        loop {
            line.clear();
            if server_read.read_line(&mut line).await? == 0 {
                return Ok::<(), io::Error>(());
            }
            if line.starts_with("MSG ") || line.starts_with("HMSG ") {
                let length: usize = line
                    .split_ascii_whitespace()
                    .last()
                    .unwrap()
                    .parse()
                    .unwrap();
                payload.resize(length + 2, 0);
                server_read.read_exact(&mut payload).await?;
                if line.starts_with("MSG ") && !forward(&payload[..length]).await {
                    continue;
                }
                client_write.write_all(line.as_bytes()).await?;
                client_write.write_all(&payload).await?;
            } else {
                client_write.write_all(line.as_bytes()).await?;
            }
        }
    };
    tokio::try_join!(
        tokio::io::copy(&mut client_read, &mut server_write),
        to_client
    )?;
    Ok(())
}
