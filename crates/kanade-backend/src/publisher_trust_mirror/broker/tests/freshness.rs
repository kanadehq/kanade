use std::sync::atomic::AtomicU64;

use kanade_shared::publisher_trust::{PublisherTrustStore, WallClock};
use tokio::sync::Notify;

use super::*;

const START: u64 = 1_800_000_000;

#[derive(Default)]
struct Clock(AtomicU64);

impl WallClock for Clock {
    fn unix_now(&self) -> u64 {
        START + self.0.load(Ordering::Relaxed)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.0.load(Ordering::Relaxed))
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn delayed_stream_info_cannot_publish_an_expired_or_changed_snapshot() {
    let (client, _broker) = broker().await;
    let js = async_nats::jetstream::new(client.clone());
    for initialize in [false, true] {
        for changed in [false, true] {
            let _stream = stream(&client).await;
            let (old, root) = snapshot_with(1, 1, START, START + 600, vec![]);
            if !initialize {
                assert_eq!(
                    put(&client, old.canonical_bytes.clone(), HeaderMap::new()).await,
                    1
                );
            }

            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().canonicalize().unwrap().join("delivery");
            let clock = std::sync::Arc::new(Clock::default());
            let admin = PublisherTrustStore::open(&dir, clock.clone());
            admin.provision_root(&root.to_root_json()).unwrap();
            let (candidate, _) = snapshot_with(1, 2, START, START + 1, vec![]);
            admin.apply(&candidate.canonical_bytes).unwrap();
            let mirror =
                PublisherTrustStore::open_for_publication(dir.clone(), None, clock.clone())
                    .unwrap();

            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let waiting = Notify::new();
            let release = Notify::new();
            let infos = AtomicUsize::new(0);
            let snapshots = AtomicUsize::new(0);
            tokio::select! {
                () = async {
                    let proxied = async_nats::connect(format!("nats://{}", listener.local_addr().unwrap())).await.unwrap();
                    let (result, ()) = tokio::join!(
                        run(&proxied, initialize, async || {
                            snapshots.fetch_add(1, Ordering::Relaxed);
                            Ok(mirror.publication_snapshot_with_pin()?)
                        }),
                        async {
                            tokio::time::timeout(Duration::from_secs(2), waiting.notified()).await.unwrap();
                            assert_eq!(snapshots.load(Ordering::Relaxed), 1);
                            if changed {
                                let (new, _) = snapshot_with(1, 3, START, START + 600, vec![]);
                                admin.apply(&new.canonical_bytes).unwrap();
                            } else {
                                clock.0.store(1, Ordering::Relaxed);
                            }
                            release.notify_one();
                        },
                    );
                    reject(result, if changed { "candidate changed before CAS" } else { "trust state is expired" });
                } => {}
                result = intercept_replies(&listener, client.server_info().port, async |payload: &[u8]| {
                    if matches!(serde_json::from_slice::<Response<Info>>(payload), Ok(Response::Ok(_)))
                        && infos.fetch_add(1, Ordering::Relaxed) == 1
                    {
                        waiting.notify_one();
                        release.notified().await;
                    }
                    true
                }) => panic!("proxy ended early: {result:?}"),
            }
            assert_eq!(snapshots.load(Ordering::Relaxed), 2);
            let (info, current) = read_current(&client, &mut StreamEpoch::default())
                .await
                .unwrap();
            assert_eq!(info.state.last_sequence, u64::from(!initialize));
            if initialize {
                assert!(current.is_none());
            } else {
                assert_eq!(
                    current.unwrap().verify(&root).unwrap().digest_hex(),
                    old.digest
                );
            }
            if !changed {
                let record: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap())
                        .unwrap();
                assert_eq!(record["high_water"].as_u64(), Some(START + 1));
            }
            js.delete_stream(STREAM).await.unwrap();
        }
    }
}
