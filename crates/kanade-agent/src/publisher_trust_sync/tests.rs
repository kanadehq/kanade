use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Stdio,
};

use async_nats::jetstream::{self, stream};
use kanade_shared::{
    nats_client::{NatsCredentials, connect_role_user_once_for_test},
    package_manifest::PublisherSigningKey,
    publisher_trust::{
        MAX_DELIVERY_STATE_BYTES, TrustRoot, TrustStateClaims, WallClock, sign_trust_state,
        verify_trust_state,
    },
    publisher_trust_broker::{CURRENT, MAX_MESSAGE_BYTES, STREAM},
};
use tempfile::TempDir;
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

use super::*;

const USERS: &str = r#"authorization { users: [
    { user: backend, password: fixture },
    { user: agent, password: fixture, permissions: {
        publish: ["$JS.API.STREAM.INFO.KV_publisher_trust", "$JS.API.DIRECT.GET.KV_publisher_trust.$KV.publisher_trust.current"],
        subscribe: ["_INBOX.>"]
    } }
] }"#;

// Keep the configuration and JetStream storage across a broker restart.
struct Broker {
    dir: TempDir,
    url: String,
}

impl Broker {
    async fn new(auth: &str) -> (Self, Child) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("nats.conf"), auth).unwrap();
        let (child, url) = Self::launch(dir.path(), "-1").await;
        (Self { dir, url }, child)
    }

    async fn restart(&self) -> Child {
        let port = self.url.rsplit_once(':').unwrap().1;
        let (child, url) = Self::launch(self.dir.path(), port).await;
        assert_eq!(url, self.url);
        child
    }

    async fn launch(dir: &Path, port: &str) -> (Child, String) {
        let mut child = Command::new("nats-server")
            .args(["-a", "127.0.0.1", "-js", "-p", port, "--ports_file_dir"])
            .arg(dir)
            .arg("-sd")
            .arg(dir.join("js"))
            .arg("-c")
            .arg(dir.join("nats.conf"))
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let suffix = format!("_{}.ports", child.id().unwrap());
        let url = timeout(Duration::from_secs(5), async {
            loop {
                assert!(child.try_wait().unwrap().is_none(), "broker exited");
                for entry in fs::read_dir(dir).unwrap().flatten() {
                    if entry.file_name().to_string_lossy().ends_with(&suffix)
                        && let Ok(bytes) = fs::read(entry.path())
                        && let Ok(ports) = serde_json::from_slice::<serde_json::Value>(&bytes)
                        && let Some(url) = ports["nats"][0].as_str()
                    {
                        return url.to_owned();
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        (child, url)
    }

    async fn writer(&self) -> jetstream::Context {
        let client =
            async_nats::ConnectOptions::with_user_and_password("backend".into(), "fixture".into())
                .connect(&self.url)
                .await
                .unwrap();
        assert_eq!(client.server_info().version, "2.14.3");
        let js = jetstream::new(client);
        js.create_stream(stream::Config {
            name: STREAM.into(),
            subjects: vec![CURRENT.into()],
            max_messages_per_subject: 1,
            max_message_size: MAX_MESSAGE_BYTES,
            max_bytes: 256 * 1024,
            discard: stream::DiscardPolicy::New,
            storage: stream::StorageType::File,
            num_replicas: 1,
            allow_direct: true,
            ..Default::default()
        })
        .await
        .unwrap();
        js
    }

    async fn agent(&self) -> anyhow::Result<Client> {
        connect_role_user_once_for_test(
            NatsRole::Agent,
            &self.url,
            NatsCredentials::new(None, Some(("agent".into(), "fixture".into()))),
            |_| std::future::ready(()),
        )
        .await
    }
}

async fn put_current(js: &jetstream::Context, value: Vec<u8>) {
    js.publish(CURRENT, value.into())
        .await
        .unwrap()
        .await
        .unwrap();
}

struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    store: Arc<PublisherTrustStore>,
    signer: PublisherSigningKey,
    now: u64,
}

impl Fixture {
    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().canonicalize().unwrap().join("trust");
        Self {
            store: Arc::new(PublisherTrustStore::open_system(path.clone())),
            _dir: dir,
            path,
            signer: PublisherSigningKey::from_seed([7; 32]),
            now: chrono::Utc::now().timestamp() as u64,
        }
    }

    fn state(&self, sequence: u64) -> Vec<u8> {
        self.signed("fleet", sequence, self.now - 1200, self.now + 600)
    }

    fn signed(&self, set: &str, seq: u64, issued: u64, expires: u64) -> Vec<u8> {
        let claims =
            TrustStateClaims::new(set.into(), seq, issued, expires, vec![], vec![]).unwrap();
        sign_trust_state(&claims, &self.signer)
    }

    fn pin(&self) {
        self.store
            .provision_root(&TrustRoot::from_signing_key(&self.signer).to_root_json())
            .unwrap();
    }

    fn provisioned() -> Self {
        let f = Self::empty();
        f.pin();
        f.store.apply(&f.state(1)).unwrap();
        f
    }

    fn assert_readback(&self, sequence: u64) {
        let status = PublisherTrustStore::open_system(&self.path).status();
        let root = TrustRoot::from_signing_key(&self.signer);
        let digest = verify_trust_state(&self.state(sequence), &root)
            .unwrap()
            .digest_hex();
        assert_eq!(status.health, "ok");
        assert_eq!(status.root_key_id.as_deref(), Some(root.key_id().as_str()));
        let state = status.state.unwrap();
        assert_eq!(state.trust_set_id, "fleet");
        assert_eq!(state.sequence, sequence);
        assert_eq!(state.digest, digest);
        assert_eq!(state.not_after, self.now + 600);
    }
}

#[tokio::test]
async fn unprovisioned_or_damaged_store_never_connects_or_repairs() {
    let f = Fixture::empty();
    let (_tx, mut stop) = watch::channel(false);
    let mut session = Session::default();
    let never_connect = || async { panic!("unready worker attempted a connection") };
    assert!(
        cycle(&f.store, &mut stop, &mut session, &never_connect)
            .await
            .is_err()
    );
    assert!(!f.path.exists());
    f.pin();
    assert_eq!(
        cycle(&f.store, &mut stop, &mut session, &never_connect).await,
        Err("no_baseline")
    );
    assert!(!f.path.join("state.json").exists());
    f.store.apply(&f.state(1)).unwrap();
    for name in ["root.json", "state.json"] {
        let path = f.path.join(name);
        let valid = fs::read(&path).unwrap();
        fs::write(&path, b"broken").unwrap();
        assert!(
            cycle(&f.store, &mut stop, &mut session, &never_connect)
                .await
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"broken");
        fs::write(&path, valid).unwrap();
    }
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn token_only_connection_cannot_fetch_even_when_token_is_accepted() {
    let (broker, _server) = Broker::new("authorization { token: fixture }\n").await;
    let normal = async_nats::ConnectOptions::with_token("fixture".into())
        .connect(&broker.url)
        .await
        .unwrap();
    assert_eq!(normal.server_info().version, "2.14.3");
    normal.flush().await.unwrap();
    let f = Fixture::provisioned();
    let (_tx, mut stop) = watch::channel(false);
    let connect = || {
        connect_role_user_once_for_test(
            NatsRole::Agent,
            &broker.url,
            NatsCredentials::new(Some("fixture".into()), None),
            |_| std::future::ready(()),
        )
    };
    assert_eq!(
        cycle(&f.store, &mut stop, &mut Session::default(), &connect).await,
        Err("role_connection_failed")
    );
    f.assert_readback(1);
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn exact_reads_commit_only_healthy_successors_and_do_not_rewrite_repeats() {
    let (broker, _server) = Broker::new(USERS).await;
    let writer = broker.writer().await;
    let f = Fixture::provisioned();
    let (_tx, mut stop) = watch::channel(false);
    let mut session = Session::default();
    let connect = || broker.agent();
    assert_eq!(
        cycle(&f.store, &mut stop, &mut session, &connect).await,
        Err("no_current")
    );
    f.assert_readback(1);
    put_current(&writer, f.state(2)).await;
    let commit = cycle(&f.store, &mut stop, &mut session, &connect)
        .await
        .unwrap();
    assert_eq!(commit.outcome, ApplyOutcome::Advanced);
    f.assert_readback(2);
    let path = f.path.join("state.json");
    let record = fs::read(&path).unwrap();
    // Keep the inode live: a rewrite cannot accidentally reuse its number.
    let file = fs::File::open(&path).unwrap();
    let commit = cycle(&f.store, &mut stop, &mut session, &connect)
        .await
        .unwrap();
    assert_eq!(commit.outcome, ApplyOutcome::Unchanged);
    let valid = String::from_utf8(f.state(3)).unwrap();
    let forged = valid.replace("\"sequence\":3", "\"sequence\":4");
    assert_ne!(forged, valid);
    let other_root = PublisherSigningKey::from_seed([8; 32]);
    let other =
        TrustStateClaims::new("fleet".into(), 3, f.now, f.now + 600, vec![], vec![]).unwrap();
    for (bytes, reason) in [
        (f.state(1), "rollback"),
        (forged.into_bytes(), "invalid_signature"),
        (sign_trust_state(&other, &other_root), "root_mismatch"),
        (f.signed("other", 3, f.now, f.now + 600), "conflict"),
        (f.signed("fleet", 2, f.now, f.now + 600), "conflict"),
        (
            f.signed("fleet", 3, f.now + 1000, f.now + 2000),
            "not_yet_valid",
        ),
        (f.signed("fleet", 3, f.now - 1000, f.now - 600), "expired"),
        (
            vec![b'x'; MAX_DELIVERY_STATE_BYTES + 1],
            "broker_read_rejected",
        ),
    ] {
        put_current(&writer, bytes).await;
        assert_eq!(
            cycle(&f.store, &mut stop, &mut session, &connect).await,
            Err(reason)
        );
        assert_eq!(fs::read(&path).unwrap(), record);
        assert_eq!(
            file.metadata().unwrap().ino(),
            fs::metadata(&path).unwrap().ino()
        );
    }
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("KV-Operation", "DEL");
    writer
        .publish_with_headers(CURRENT, headers, Default::default())
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(
        cycle(&f.store, &mut stop, &mut session, &connect).await,
        Err("broker_read_rejected")
    );
    assert_eq!(fs::read(&path).unwrap(), record);
    f.assert_readback(2);
}

async fn await_sequence(path: &Path, sequence: u64) {
    // Shorter than even the minimum healthy poll: the second success must
    // follow the actual normal-client reconnect callback rather than its timer.
    timeout(Duration::from_secs(10), async {
        let reader = PublisherTrustStore::open_system(path);
        while !reader
            .status()
            .state
            .is_some_and(|s| s.sequence == sequence)
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires nats-server 2.14.3 in PATH"]
async fn normal_reconnect_reads_persisted_current_with_writer_stopped() {
    let (broker, mut server) = Broker::new(USERS).await;
    let broker = Arc::new(broker);
    let writer = broker.writer().await;
    let f = Fixture::provisioned();
    let tracker = Tracker::new();
    let normal =
        async_nats::ConnectOptions::with_user_and_password("agent".into(), "fixture".into())
            .name("kanade-agent/test-host")
            .event_callback(tracker.on_event())
            .connect(&broker.url)
            .await
            .unwrap();
    normal.flush().await.unwrap();
    put_current(&writer, f.state(2)).await;
    let (stop, rx) = watch::channel(false);
    let worker = Worker {
        stop,
        task: tokio::spawn({
            let broker = broker.clone();
            let store = f.store.clone();
            let reconnect = tracker.connection_generation();
            async move { run(store, reconnect, rx, || broker.agent()).await }
        }),
    };
    await_sequence(&f.path, 2).await;
    put_current(&writer, f.state(3)).await;
    drop(writer);
    // A graceful broker restart retains the verified stream epoch and the
    // published value. No writer connection or Backend runs after restart.
    let pid = server.id().unwrap() as libc::pid_t;
    // SAFETY: pid is our still-running child, and SIGTERM carries no pointer.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    timeout(Duration::from_secs(5), server.wait())
        .await
        .unwrap()
        .unwrap();
    f.assert_readback(2);
    let _restarted = broker.restart().await;
    await_sequence(&f.path, 3).await;
    worker.shutdown().await;
    f.assert_readback(3);
}

struct TestCycle<F>(F);

impl<F, Fut> SyncCycle for TestCycle<F>
where
    F: FnMut(watch::Receiver<bool>) -> Fut,
    Fut: Future<Output = Result<(), &'static str>> + Send,
{
    fn sync(
        &mut self,
        stop: &mut watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(), &'static str>> + Send {
        (self.0)(stop.clone())
    }
}

async fn signal_reconnect(tracker: &Tracker) {
    tracker.on_event()(async_nats::Event::Connected).await;
    tracker.on_event()(async_nats::Event::Connected).await;
}

#[tokio::test(start_paused = true)]
async fn reconnect_during_fetch_coalesces_after_it_completes() {
    let tracker = Tracker::new();
    let (stop, stop_rx) = watch::channel(false);
    let (release, fetch) = tokio::sync::oneshot::channel();
    let mut fetch = Some(fetch);
    let (starts, mut cycles) = tokio::sync::mpsc::unbounded_channel();
    let cycle = TestCycle(|_| {
        starts.send(()).unwrap();
        let fetch = fetch.take();
        async move {
            if let Some(fetch) = fetch {
                fetch.await.unwrap();
            }
            Ok(())
        }
    });
    let worker = run_cycles(tracker.connection_generation(), stop_rx, cycle);
    tokio::pin!(worker);

    assert!(futures::poll!(&mut worker).is_pending());
    cycles.try_recv().unwrap();
    signal_reconnect(&tracker).await;
    assert!(futures::poll!(&mut worker).is_pending());
    assert!(cycles.try_recv().is_err(), "must not interrupt the fetch");

    release.send(()).unwrap();
    assert!(futures::poll!(&mut worker).is_pending());
    signal_reconnect(&tracker).await; // During the jitter, still one follow-up.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(futures::poll!(&mut worker).is_pending());
    cycles
        .try_recv()
        .expect("retry before the healthy poll interval");
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(futures::poll!(&mut worker).is_pending());
    assert!(cycles.try_recv().is_err(), "reconnects must coalesce");

    stop.send_replace(true);
    worker.await;
}

// apply_synchronized calls the clock under its store lock. Block the first
// observation there instead of holding the store lock before commit starts.
struct CommitGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

struct CommitClock {
    now: u64,
    gate: std::sync::Mutex<Option<CommitGate>>,
}

impl WallClock for CommitClock {
    fn unix_now(&self) -> u64 {
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.entered.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        self.now
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

async fn reconnect_during_commit(shutdown: bool) {
    let f = Fixture::provisioned();
    let tracker = Tracker::new();
    let (stop, stop_rx) = watch::channel(false);
    let (inside, entered) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let clock = Arc::new(CommitClock {
        now: f.now,
        gate: std::sync::Mutex::new(None),
    });
    let store = Arc::new(PublisherTrustStore::open(&f.path, clock.clone()));
    *clock.gate.lock().unwrap() = Some(CommitGate {
        entered: inside,
        release: gate,
    });
    let mut bytes = Some(f.state(2));
    let (starts, mut cycles) = tokio::sync::mpsc::unbounded_channel();
    let cycle = TestCycle(|stop_rx| {
        starts.send(()).unwrap();
        let bytes = bytes.take();
        let store = &store;
        async move {
            if let Some(bytes) = bytes {
                let commit = local(store, &stop_rx, move |s| s.apply_synchronized(&bytes)).await?;
                assert_eq!(commit.outcome, ApplyOutcome::Advanced);
            }
            Ok(())
        }
    });
    let worker = run_cycles(tracker.connection_generation(), stop_rx, cycle);
    tokio::pin!(worker);

    assert!(futures::poll!(&mut worker).is_pending());
    cycles.try_recv().unwrap();
    entered.await.unwrap();
    signal_reconnect(&tracker).await;
    if shutdown {
        stop.send_replace(true);
    }
    assert!(futures::poll!(&mut worker).is_pending());
    assert!(
        cycles.try_recv().is_err(),
        "must neither overlap nor cancel a commit"
    );

    release.send(()).unwrap();
    if shutdown {
        worker.await;
    } else {
        tokio::select! {
            _ = &mut worker => panic!("worker stopped before the reconnect cycle"),
            next = timeout(Duration::from_secs(5), cycles.recv()) => {
                next.expect("reconnect must not wait for the healthy poll interval").unwrap();
            }
        }
        tokio::select! {
            _ = &mut worker => panic!("worker stopped after the reconnect cycle"),
            next = timeout(Duration::from_secs(2), cycles.recv()) => assert!(next.is_err()),
        }
        stop.send_replace(true);
        worker.await;
    }
    assert!(cycles.try_recv().is_err());
    f.assert_readback(2);
}

#[tokio::test(start_paused = true)]
async fn reconnect_during_local_commit_runs_once_after_durability() {
    reconnect_during_commit(false).await;
}

#[tokio::test]
async fn shutdown_beats_pending_reconnect_and_joins_local_commit() {
    reconnect_during_commit(true).await;
}

#[tokio::test(start_paused = true)]
async fn reconnect_resets_retry_and_closed_sender_keeps_timer() {
    let (reconnect, rx) = watch::channel(0_u64);
    let (stop, stop_rx) = watch::channel(false);
    let (starts, mut cycles) = tokio::sync::mpsc::unbounded_channel();
    let worker = run_cycles(
        rx,
        stop_rx,
        TestCycle(|_| {
            starts.send(()).unwrap();
            std::future::ready(Err("network_timeout"))
        }),
    );
    tokio::pin!(worker);
    for delay in [0, 4, 8] {
        if delay > 0 {
            tokio::time::advance(Duration::from_secs(delay)).await;
        }
        assert!(futures::poll!(&mut worker).is_pending());
        cycles
            .try_recv()
            .expect("retry due within its backoff ceiling");
    }
    reconnect.send_replace(1);
    assert!(futures::poll!(&mut worker).is_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(futures::poll!(&mut worker).is_pending());
    cycles
        .try_recv()
        .expect("reconnect bypasses growing backoff");

    drop(reconnect);
    assert!(futures::poll!(&mut worker).is_pending());
    assert!(
        cycles.try_recv().is_err(),
        "closing the sender must not wake a cycle"
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert!(futures::poll!(&mut worker).is_pending());
    cycles
        .try_recv()
        .expect("timer still works with the reset ceiling");
    stop.send_replace(true);
    worker.await;
}
