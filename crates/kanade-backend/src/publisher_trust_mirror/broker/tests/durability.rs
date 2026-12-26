#![cfg(unix)]

use std::{fs, sync::Arc};

use kanade_shared::publisher_trust::{
    PublisherTrustStore, TrustError, WallClock, with_trust_directory_sync_failure_for_test,
};

use super::super::super::Source;
use super::*;

const NOW: u64 = 1_800_000_000;

struct FixedClock;

impl WallClock for FixedClock {
    fn unix_now(&self) -> u64 {
        NOW
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn does_not_publish_visible_state_until_directory_sync_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("delivery");
    let clock = Arc::new(FixedClock);
    let admin = PublisherTrustStore::open(&dir, clock.clone());
    let (first, root) = snapshot_with(1, 1, NOW - 60, NOW + 600, vec![]);
    let (second, _) = snapshot_with(1, 2, NOW - 60, NOW + 600, vec![]);
    admin.provision_root(&root.to_root_json()).unwrap();
    admin.apply(&first.canonical_bytes).unwrap();

    let (client, _broker) = broker().await;
    stream(&client).await;
    let source = Source::new(dir.clone(), None, clock.clone());
    let initialized = run(&client, true, async || source.snapshot().await)
        .await
        .unwrap();
    assert_eq!(initialized.revision, 1);
    assert_eq!(initialized.snapshot.sequence, 1);

    let state_path = dir.join("state.json");
    let previous_path = dir.join("previous-state.json");
    fs::copy(&state_path, &previous_path).unwrap();
    let interrupted_apply = || {
        let error =
            with_trust_directory_sync_failure_for_test(|| admin.apply(&second.canonical_bytes))
                .unwrap_err();
        assert!(matches!(error, TrustError::Storage(_)));
        assert_eq!(admin.status().state.unwrap().sequence, 2);
    };
    interrupted_apply();

    // Run the real protected-store snapshot inline in the broker callback so
    // the thread-local injection covers its directory fsync, not another task.
    let store =
        PublisherTrustStore::open_for_publication(dir.clone(), None, clock.clone()).unwrap();
    reject(
        run(&client, false, async || {
            with_trust_directory_sync_failure_for_test(|| store.publication_snapshot_with_pin())
                .map_err(anyhow::Error::from)
        })
        .await,
        "simulated storage interruption at stage 2",
    );
    let current = confirmed(&client).await;
    assert_eq!(current.revision, 1);
    assert_eq!(&current.payload[..], first.canonical_bytes.as_slice());

    // Simulate reopening after a crash that loses the unsynced rename. This
    // only models the old-record outcome; it is not a physical power-loss test.
    drop(store);
    drop(source);
    fs::rename(&previous_path, &state_path).unwrap();
    let reopened = Source::new(dir.clone(), None, clock.clone());
    let unchanged = run(&client, false, async || reopened.snapshot().await)
        .await
        .unwrap();
    assert_eq!(unchanged.snapshot.sequence, 1);
    assert_eq!(unchanged.revision, 1);

    interrupted_apply();
    // The first snapshot can succeed and still not authorize an update if
    // durability cannot be confirmed again after the preflight response.
    let store = PublisherTrustStore::open_for_publication(dir, None, clock).unwrap();
    let calls = AtomicUsize::new(0);
    reject(
        run(&client, false, async || {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(store.publication_snapshot_with_pin()?)
            } else {
                with_trust_directory_sync_failure_for_test(|| store.publication_snapshot_with_pin())
                    .map_err(anyhow::Error::from)
            }
        })
        .await,
        "simulated storage interruption at stage 2",
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let current = confirmed(&client).await;
    assert_eq!(current.revision, 1);
    assert_eq!(current.payload.as_ref(), first.canonical_bytes);
    let advanced = run(&client, false, async || reopened.snapshot().await)
        .await
        .unwrap();
    assert_eq!(advanced.snapshot.sequence, 2);
    assert_eq!(advanced.revision, 2);
    let current = confirmed(&client).await;
    assert_eq!(current.revision, advanced.revision);
    assert_eq!(&current.payload[..], second.canonical_bytes.as_slice());
}
