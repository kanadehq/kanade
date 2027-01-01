//! Windows Backend publisher trust mirror: the real worker against a
//! protected local NTFS delivery store and the pinned broker in users mode.
//! Stores live under `%ProgramData%\kanade-backend-mirror-test-<uuid>` and are
//! provisioned through the same library calls as the administrative CLI.
//! Clock cases use an injected clock; the system clock is never changed.

use std::{
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_nats::{Client, HeaderMap};
use kanade_shared::{
    config::load_backend_config,
    nats_client::{NatsCredentials, NatsRole, connect_role_user_once_for_test},
    package_manifest::PublisherSigningKey,
    publisher_trust::{
        ApplyOutcome, CLOCK_TOLERANCE_SECS, HIGH_WATER_PERSIST_SECS, PublisherEntry,
        PublisherTrustStore, TrustRoot, TrustStateClaims, WallClock,
        hold_trust_store_lock_for_test, sign_trust_state, windows_process_is_elevated,
    },
    publisher_trust_broker::{STREAM, StreamEpoch, read_current},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;

use super::broker::tests::{confirmed, intercept_publish_acks, put, stream};
use super::{
    NETWORK_BUDGET, Source, Worker, broker, disconnect_callback, initialize, reconcile, run, start,
};
use crate::api::test_broker::TestBroker;
use crate::shutdown::{BackendResources, MIRROR_DRAIN_BUDGET};

const NOW: u64 = 1_800_000_000;
const TTL: u64 = 7200;
const PASSWORD: &str = "mirror-test-password";
const VERIFIED: &str = "publisher trust broker current verified";
const FILE_SHARE_READ: u32 = 0x1;

// ------------------------------------------------------------ fixtures

/// Wall time `NOW + offset` with a monotonic clock that moved by the same
/// amount, so only a store opened at a rolled-back offset sees a rollback.
struct Clock(AtomicU64);

impl Clock {
    fn at(offset: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(offset)))
    }

    fn set(&self, offset: u64) {
        self.0.store(offset, Ordering::SeqCst);
    }
}

impl WallClock for Clock {
    fn unix_now(&self) -> u64 {
        NOW + self.0.load(Ordering::SeqCst)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.0.load(Ordering::SeqCst))
    }
}

fn root_key() -> PublisherSigningKey {
    PublisherSigningKey::from_seed([61; 32])
}

fn root() -> TrustRoot {
    TrustRoot::from_signing_key(&root_key())
}

fn publisher() -> PublisherSigningKey {
    PublisherSigningKey::from_seed([62; 32])
}

fn publisher_id() -> String {
    publisher().trusted_key().key_id().as_str().to_owned()
}

fn signed_state(sequence: u64, issued_at: u64, not_after: u64, revoked: bool) -> Vec<u8> {
    let (active, revoked) = if revoked {
        (vec![], vec![publisher_id()])
    } else {
        (
            vec![PublisherEntry::new(publisher().trusted_key(), issued_at, not_after).unwrap()],
            vec![],
        )
    };
    let claims = TrustStateClaims::new(
        "fleet".into(),
        sequence,
        issued_at,
        not_after,
        active,
        revoked,
    )
    .unwrap();
    sign_trust_state(&claims, &root_key())
}

fn signed(sequence: u64) -> Vec<u8> {
    signed_state(sequence, NOW, NOW + TTL, false)
}

/// The administrative CLI's store (`kanade app trust-store-* --dir`).
fn admin(store: &Path, offset: u64) -> PublisherTrustStore {
    PublisherTrustStore::open_windows_delivery(Some(store.to_owned()), Clock::at(offset)).unwrap()
}

fn icacls(path: &Path, args: &[&str]) {
    let out = Command::new("icacls.exe")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "icacls {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An ancestor the protected store accepts regardless of the token's default
/// owner: owned by Administrators, SYSTEM and Administrators full control,
/// Users read and execute only.
fn protect(dir: &Path) {
    icacls(dir, &["/setowner", "*S-1-5-32-544"]);
    icacls(
        dir,
        &[
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            "*S-1-5-32-545:(OI)(CI)RX",
        ],
    );
}

/// `base\artifact` (a separate protected directory) and a provisioned
/// delivery store `base\delivery`, or `base\ancestor\delivery` when nested.
/// The baseline is `signed(1)` with high-water mark `NOW`.
struct Fixture {
    base: PathBuf,
    ancestor: PathBuf,
    store: PathBuf,
    artifact: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::build(false)
    }

    fn nested() -> Self {
        Self::build(true)
    }

    fn build(nested: bool) -> Self {
        let program_data =
            PathBuf::from(std::env::var_os("ProgramData").expect("fixture needs ProgramData"));
        let base = program_data.join(format!(
            "kanade-backend-mirror-test-{}",
            uuid::Uuid::new_v4()
        ));
        let ancestor = if nested {
            base.join("ancestor")
        } else {
            base.clone()
        };
        // Constructed first so a failed setup is still removed on drop.
        let fixture = Self {
            store: ancestor.join("delivery"),
            artifact: base.join("artifact"),
            ancestor,
            base,
        };
        for dir in [&fixture.base, &fixture.artifact, &fixture.ancestor] {
            if !dir.exists() {
                std::fs::create_dir(dir).unwrap();
                protect(dir);
            }
        }
        let store = admin(&fixture.store, 0);
        store.provision_root(&root().to_root_json()).unwrap();
        assert_eq!(store.apply(&signed(1)).unwrap(), ApplyOutcome::Advanced);
        fixture
    }

    fn source(&self, clock: Arc<Clock>) -> Source {
        Source::new(self.store.clone(), Some(self.artifact.clone()), clock)
    }

    async fn apply(&self, offset: u64, state: Vec<u8>) -> ApplyOutcome {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || admin(&store, offset).apply(&state).unwrap())
            .await
            .unwrap()
    }

    fn record(&self) -> Vec<u8> {
        std::fs::read(self.store.join("state.json")).unwrap()
    }

    fn high_water(&self) -> u64 {
        let record: serde_json::Value = serde_json::from_slice(&self.record()).unwrap();
        record["high_water"].as_u64().unwrap()
    }

    /// Every entry of the store and the contents of each record. The writer
    /// lock is compared by presence only: its byte may be locked.
    fn files(&self) -> Vec<(String, Option<Vec<u8>>)> {
        let mut files: Vec<_> = std::fs::read_dir(&self.store)
            .unwrap()
            .map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let bytes =
                    (name != "write.lock").then(|| std::fs::read(self.store.join(&name)).unwrap());
                (name, bytes)
            })
            .collect();
        files.sort();
        files
    }

    fn staging(&self) -> Vec<String> {
        std::fs::read_dir(&self.store)
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(".state.json.") && name.ends_with(".tmp"))
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.base)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not clean test store {}: {e}", self.base.display());
        }
    }
}

/// Prints a measured value and, when `KANADE_TRUST_MEASUREMENTS` names a file
/// (`magi-e2e.py --windows-publisher-trust`), appends it as one JSON line.
fn measure(case: &str, what: &str, value: u64) {
    let line = serde_json::json!({ "case": case, "what": what, "value": value }).to_string();
    eprintln!("measurement {line}");
    if let Some(path) = std::env::var_os("KANADE_TRUST_MEASUREMENTS") {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()).unwrap();
    }
}

fn credentials() -> NatsCredentials {
    NatsCredentials::new(
        None,
        Some((NatsRole::Backend.as_str().into(), PASSWORD.into())),
    )
}

/// The pinned broker in users mode; the test client is the Backend user.
struct Nats {
    client: Client,
    url: String,
    _broker: TestBroker,
    _config: tempfile::TempDir,
}

impl Nats {
    async fn start() -> Self {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("nats.conf");
        std::fs::write(
            &path,
            format!("authorization {{ users: [{{user: backend, password: {PASSWORD}}}] }}"),
        )
        .unwrap();
        let mut command = Command::new("nats-server");
        command.arg("-c").arg(&path);
        let (client, broker, url) = TestBroker::start_with_connector(command, async |url| {
            connect_role_user_once_for_test(NatsRole::Backend, url, credentials(), |_| {
                std::future::ready(())
            })
            .await
        })
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(client.server_info().version, "2.14.3");
        Self {
            client,
            url,
            _broker: broker,
            _config: config,
        }
    }

    /// A conforming stream whose current is the baseline at revision 1.
    async fn with_baseline() -> Self {
        let nats = Self::start().await;
        stream(&nats.client).await;
        assert_eq!(put(&nats.client, signed(1), HeaderMap::new()).await, 1);
        nats
    }

    async fn last_sequence(&self) -> u64 {
        read_current(&self.client, &mut StreamEpoch::default())
            .await
            .unwrap()
            .0
            .state
            .last_sequence
    }
}

/// The shared worker loop with the 20 ms test cadence, exposing the store
/// instance it opened so its volume flushes can be counted.
struct Mirror {
    worker: Worker,
    store: Arc<Mutex<Option<PublisherTrustStore>>>,
}

impl Mirror {
    fn start(fixture: &Fixture, clock: Arc<Clock>, url: &str) -> Self {
        let source = fixture.source(clock);
        let store = source.store.clone();
        let stop = source.stop.clone();
        let url = url.to_owned();
        let task = tokio::spawn(run(
            source,
            move || {
                let url = url.clone();
                async move {
                    let disconnected = CancellationToken::new();
                    let client = connect_role_user_once_for_test(
                        NatsRole::Backend,
                        &url,
                        credentials(),
                        disconnect_callback(disconnected.clone()),
                    )
                    .await?;
                    Ok((client, disconnected))
                }
            },
            || Duration::from_millis(20),
        ));
        Self {
            worker: Worker { stop, task },
            store,
        }
    }

    fn flushes(&self) -> u64 {
        self.store
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, PublisherTrustStore::delivery_volume_flushes)
    }

    async fn stop(self) {
        self.worker.stop().await.unwrap();
    }

    /// Stop through the Backend's shutdown path and time it.
    async fn close(self) -> Duration {
        let mut resources = BackendResources::default();
        resources.publisher_trust_mirror = Some(self.worker);
        let started = std::time::Instant::now();
        resources.close().await;
        started.elapsed()
    }
}

/// The worker as the shared test entry point starts it.
fn offline_worker(fixture: &Fixture, clock: Arc<Clock>, url: &str) -> Worker {
    super::start_offline_for_test(
        fixture.store.clone(),
        fixture.artifact.clone(),
        clock,
        url.to_owned(),
        credentials(),
    )
    .0
}

/// Collects the worker's "current verified" events (revision, sequence).
/// Installed as the test thread's default; the current-thread runtime polls
/// the worker on that thread.
#[derive(Clone, Default)]
struct Verified(Arc<Mutex<Vec<(u64, u64)>>>);

impl Verified {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));
        (log, guard)
    }

    fn count(&self, revision: u64, sequence: u64) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| **seen == (revision, sequence))
            .count()
    }

    async fn wait(&self, revision: u64, sequence: u64, count: usize) {
        let reached = tokio::time::timeout(Duration::from_secs(20), async {
            while self.count(revision, sequence) < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "expected {count} verifications of revision {revision} sequence {sequence}, saw {:?}",
            self.0.lock().unwrap()
        );
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Verified {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        #[derive(Default)]
        struct Fields {
            message: String,
            revision: Option<u64>,
            sequence: Option<u64>,
        }

        impl tracing::field::Visit for Fields {
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                match field.name() {
                    "revision" => self.revision = Some(value),
                    "sequence" => self.sequence = Some(value),
                    _ => {}
                }
            }

            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                }
            }
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        if fields.message == VERIFIED
            && let (Some(revision), Some(sequence)) = (fields.revision, fields.sequence)
        {
            self.0.lock().unwrap().push((revision, sequence));
        }
    }
}

/// A TCP proxy to the broker that can sever every live connection and
/// refuse new ones until restored.
struct Proxy {
    url: String,
    up: Arc<AtomicBool>,
    cut: Arc<Mutex<CancellationToken>>,
    refused: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn start(port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        let up = Arc::new(AtomicBool::new(true));
        let cut = Arc::new(Mutex::new(CancellationToken::new()));
        let refused = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn({
            let (up, cut, refused) = (up.clone(), cut.clone(), refused.clone());
            async move {
                while let Ok((mut downstream, _)) = listener.accept().await {
                    if !up.load(Ordering::SeqCst) {
                        refused.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    let cut = cut.lock().unwrap().clone();
                    tokio::spawn(async move {
                        let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", port)).await else {
                            return;
                        };
                        tokio::select! {
                            () = cut.cancelled() => {}
                            _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {}
                        }
                    });
                }
            }
        });
        Self {
            url,
            up,
            cut,
            refused,
            task,
        }
    }

    fn sever(&self) {
        self.up.store(false, Ordering::SeqCst);
        std::mem::take(&mut *self.cut.lock().unwrap()).cancel();
    }

    fn restore(&self) {
        self.up.store(true, Ordering::SeqCst);
    }

    fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
        self.cut.lock().unwrap().cancel();
    }
}

async fn reconcile_once(
    client: &Client,
    initialize: bool,
    source: &Source,
) -> anyhow::Result<broker::Observation> {
    let result = tokio::time::timeout(
        NETWORK_BUDGET,
        reconcile(
            client,
            &CancellationToken::new(),
            initialize,
            &mut StreamEpoch::default(),
            source,
        ),
    )
    .await
    .expect("reconciliation exceeded the worker's network budget");
    source.finish_local_io().await;
    result
}

fn refused<T>(result: anyhow::Result<T>, reason: &str) {
    let Err(error) = result else {
        panic!("unexpectedly succeeded; expected {reason:?}");
    };
    let error = format!("{error:#}");
    assert!(error.contains(reason), "expected {reason:?}: {error}");
}

fn toml_path(path: &Path) -> String {
    format!("'{}'", path.display())
}

fn backend_toml(dir: &Path, url: &str, section: &str) -> PathBuf {
    let path = dir.join("backend.toml");
    std::fs::write(
        &path,
        format!(
            "[server]\nbind = '127.0.0.1:0'\n[nats]\nurl = '{url}'\n[db]\n\
             sqlite_path = 'backend.db'\n[log]\npath = 'logs'\nlevel = 'info'\n{section}\n"
        ),
    )
    .unwrap();
    path
}

// --------------------------------------------------------------- tests

#[tokio::test]
async fn disabled_mirror_starts_nothing_and_touches_no_store() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("delivery");
    let artifact = temp.path().join("artifact");
    let dir = toml_path(&store);
    for (section, valid) in [
        (String::new(), true),
        (
            format!("[publisher_trust_mirror]\nenabled = false\nstore_dir = {dir}"),
            true,
        ),
        (
            format!("[publisher_trust_mirror]\nenabled = true\nstore_dir = {dir}\nunexpected = 1"),
            false,
        ),
    ] {
        let cfg = load_backend_config(&backend_toml(temp.path(), &url, &section)).unwrap();
        assert_eq!(cfg.publisher_trust_mirror.is_ok(), valid, "{section}");
        assert!(start(&cfg, Some(&artifact)).is_none(), "{section}");
    }
    assert!(!store.exists(), "a disabled mirror created its store");
    assert!(!artifact.exists());
    assert!(
        tokio::time::timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err(),
        "a disabled mirror connected to the broker"
    );
}

#[test]
fn init_refuses_without_elevation_before_any_io() {
    // Elevated hosts (CI runners) pass the check; the refusal is observable
    // only from a filtered token.
    if windows_process_is_elevated().unwrap() {
        return;
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("delivery");
    let config = backend_toml(
        temp.path(),
        &url,
        &format!(
            "[publisher_trust_mirror]\nenabled = true\nstore_dir = {}",
            toml_path(&store)
        ),
    );
    let error = format!("{:#}", initialize(Some(&config)).unwrap_err());
    assert!(error.contains("elevated administrator prompt"), "{error}");
    assert!(!store.exists(), "initialization touched the store");
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "initialization connected to the broker"
    );
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn explicit_initialization_needs_a_pristine_stream() {
    let nats = Nats::start().await;
    let f = Fixture::new();
    let record = f.record();
    let source = f.source(Clock::at(0));
    let js = async_nats::jetstream::new(nats.client.clone());
    stream(&nats.client).await;

    let first = reconcile_once(&nats.client, true, &source).await.unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(first.snapshot.canonical_bytes, signed(1));
    let current = confirmed(&nats.client).await;
    assert_eq!(current.revision, 1);
    assert_eq!(current.payload(), signed(1));
    refused(
        reconcile_once(&nats.client, true, &source).await,
        "not pristine",
    );
    assert_eq!(nats.last_sequence().await, 1);
    assert_eq!(confirmed(&nats.client).await.payload(), signed(1));

    for purge in [false, true] {
        js.delete_stream(STREAM).await.unwrap();
        let stream = stream(&nats.client).await;
        assert_eq!(put(&nats.client, signed(1), HeaderMap::new()).await, 1);
        if purge {
            stream.purge().await.unwrap();
        } else {
            assert!(stream.delete_message(1).await.unwrap());
        }
        refused(
            reconcile_once(&nats.client, true, &source).await,
            "not pristine",
        );
        let (info, current) = read_current(&nats.client, &mut StreamEpoch::default())
            .await
            .unwrap();
        assert!(current.is_none(), "purge={purge}: initialization wrote");
        assert_eq!(info.state.last_sequence, 1);
    }
    assert_eq!(f.record(), record);
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn successor_unchanged_and_revocation_flush_only_new_records() {
    let (log, _guard) = Verified::capture();
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    let mirror = Mirror::start(&f, Clock::at(0), &nats.url);
    log.wait(1, 1, 4).await;
    assert_eq!(mirror.flushes(), 1, "only the first confirmation flushes");
    assert_eq!(nats.last_sequence().await, 1);

    let revoked = signed_state(3, NOW, NOW + TTL, true);
    for (sequence, state) in [(2, signed(2)), (3, revoked)] {
        // The CLI path: a separate store instance replaces the record.
        assert_eq!(f.apply(0, state.clone()).await, ApplyOutcome::Advanced);
        log.wait(sequence, sequence, 1).await;
        let current = confirmed(&nats.client).await;
        assert_eq!(current.revision, sequence, "CAS advances one revision");
        assert_eq!(current.payload(), state);
        log.wait(sequence, sequence, log.count(sequence, sequence) + 3)
            .await;
        assert_eq!(nats.last_sequence().await, sequence, "unchanged rewrite");
        assert_eq!(mirror.flushes(), sequence, "one flush per new record");
    }
    measure(
        "successor_unchanged_and_revocation_flush_only_new_records",
        "backend_volume_flushes_after_baseline_successor_and_revocation",
        mirror.flushes(),
    );
    let current = confirmed(&nats.client).await.verify(&root()).unwrap();
    assert_eq!(current.claims().revoked(), [publisher_id()]);
    mirror.stop().await;
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn expiry_while_running_or_stopped_and_clock_rollback_are_never_published() {
    let (log, _guard) = Verified::capture();
    let nats = Nats::with_baseline().await;

    // Expiry reached while the worker is stopped.
    let stopped = Fixture::new();
    let worker = offline_worker(&stopped, Clock::at(0), &nats.url);
    log.wait(1, 1, 1).await;
    worker.stop().await.unwrap();
    assert_eq!(stopped.high_water(), NOW);
    let late = TTL + 10;
    refused(
        reconcile_once(&nats.client, false, &stopped.source(Clock::at(late))).await,
        "local state expired",
    );
    assert_eq!(stopped.high_water(), NOW + late, "expiry checkpoint");
    assert_eq!(nats.last_sequence().await, 1);

    // Expiry crossed while the worker runs.
    let running = Fixture::new();
    let clock = Clock::at(0);
    let worker = offline_worker(&running, clock.clone(), &nats.url);
    log.wait(1, 1, log.count(1, 1) + 1).await;
    clock.set(TTL);
    let checkpointed = tokio::time::timeout(Duration::from_secs(10), async {
        while running.high_water() < NOW + TTL {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        checkpointed.is_ok(),
        "the running worker did not checkpoint"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let verified = log.count(1, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(log.count(1, 1), verified, "an expired state was verified");
    assert_eq!(running.high_water(), NOW + TTL);
    assert_eq!(nats.last_sequence().await, 1);
    worker.stop().await.unwrap();

    // A clock behind the checkpoint never republishes.
    for (offset, reason) in [
        (TTL - CLOCK_TOLERANCE_SECS - 300, "local clock uncertain"),
        (TTL - CLOCK_TOLERANCE_SECS + 60, "local state expired"),
    ] {
        refused(
            reconcile_once(&nats.client, false, &running.source(Clock::at(offset))).await,
            reason,
        );
        assert_eq!(running.high_water(), NOW + TTL);
        assert_eq!(nats.last_sequence().await, 1);
    }

    // A valid successor resumes publication.
    let successor = signed_state(2, NOW + TTL, NOW + 2 * TTL, false);
    assert_eq!(
        running.apply(TTL, successor.clone()).await,
        ApplyOutcome::Advanced
    );
    let seen = reconcile_once(&nats.client, false, &running.source(Clock::at(TTL)))
        .await
        .unwrap();
    assert_eq!(seen.revision, 2);
    assert_eq!(confirmed(&nats.client).await.payload(), successor);
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn lost_ack_is_confirmed_by_reading_back_current() {
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    assert_eq!(f.apply(0, signed(2)).await, ApplyOutcome::Advanced);
    let source = f.source(Clock::at(0));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy = format!("nats://{}", listener.local_addr().unwrap());
    let port = nats.client.server_info().port;
    let dropped = AtomicUsize::new(0);
    tokio::select! {
        () = async {
            let disconnected = CancellationToken::new();
            let proxied = connect_role_user_once_for_test(
                NatsRole::Backend,
                &proxy,
                credentials(),
                disconnect_callback(disconnected.clone()),
            )
            .await
            .unwrap();
            let seen = tokio::time::timeout(
                NETWORK_BUDGET,
                reconcile(&proxied, &disconnected, false, &mut StreamEpoch::default(), &source),
            )
            .await
            .expect("reconciliation exceeded the worker's network budget")
            .unwrap();
            assert_eq!(seen.revision, 2);
            assert_eq!(seen.snapshot.canonical_bytes, signed(2));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        } => {}
        result = intercept_publish_acks(&listener, port, async |_| {
            dropped.fetch_add(1, Ordering::SeqCst);
            false
        }) => panic!("proxy ended early: {result:?}"),
    }
    source.finish_local_io().await;
    let current = confirmed(&nats.client).await;
    assert_eq!(current.revision, 2);
    assert_eq!(current.payload(), signed(2));
    assert_eq!(nats.last_sequence().await, 2, "the update was sent twice");
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn broker_disconnect_reconnect_and_backend_restart_keep_the_value() {
    let (log, _guard) = Verified::capture();
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    let record = f.record();
    let proxy = Proxy::start(nats.client.server_info().port).await;
    let mirror = Mirror::start(&f, Clock::at(0), &proxy.url);
    log.wait(1, 1, 2).await;
    assert_eq!(mirror.flushes(), 1);

    proxy.sever();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let verified = log.count(1, 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(log.count(1, 1), verified, "verified without a broker");
    assert!(proxy.refused() > 0, "the mirror did not try to reconnect");
    assert_eq!(f.record(), record);
    assert_eq!(mirror.flushes(), 1, "an unchanged poll flushed");

    proxy.restore();
    log.wait(1, 1, verified + 2).await;
    assert_eq!(mirror.flushes(), 1);
    assert_eq!(nats.last_sequence().await, 1);
    mirror.stop().await;

    // A Backend restart opens a new store instance.
    let restarted = Mirror::start(&f, Clock::at(0), &nats.url);
    log.wait(1, 1, log.count(1, 1) + 4).await;
    assert_eq!(restarted.flushes(), 1, "the restart confirms exactly once");
    measure(
        "broker_disconnect_reconnect_and_backend_restart_keep_the_value",
        "backend_volume_flushes_after_restart",
        restarted.flushes(),
    );
    restarted.stop().await;
    assert_eq!(nats.last_sequence().await, 1, "current was rewritten");
    assert_eq!(confirmed(&nats.client).await.payload(), signed(1));
    assert_eq!(f.record(), record);
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn concurrent_cli_apply_wins_and_is_mirrored() {
    let (log, _guard) = Verified::capture();
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    let worker = offline_worker(&f, Clock::at(0), &nats.url);
    log.wait(1, 1, 1).await;

    let lock = hold_trust_store_lock_for_test(&f.store).unwrap();
    // The worker's next snapshot now waits for the lock.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = log.count(1, 1);
    let store = f.store.clone();
    let cli = std::thread::spawn(move || admin(&store, 0).apply(&signed(2)).unwrap());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !cli.is_finished(),
        "the CLI apply did not wait for the lock"
    );
    assert_eq!(
        log.count(1, 1),
        held,
        "verified while the CLI held the lock"
    );
    drop(lock);
    let outcome = tokio::task::spawn_blocking(move || cli.join().unwrap())
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Advanced);

    log.wait(2, 2, 3).await;
    worker.stop().await.unwrap();
    let current = confirmed(&nats.client).await;
    assert_eq!(current.revision, 2);
    assert_eq!(current.payload(), signed(2));
    assert_eq!(nats.last_sequence().await, 2);
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn missing_or_unsafe_store_lock_and_ancestors_stop_only_the_mirror() {
    let nats = Nats::with_baseline().await;

    let f = Fixture::new();
    let missing = f.base.join("missing");
    let source = Source::new(missing.clone(), Some(f.artifact.clone()), Clock::at(0));
    refused(
        reconcile_once(&nats.client, false, &source).await,
        "missing local pin",
    );
    assert!(!missing.exists(), "the mirror created its store");
    assert_eq!(nats.last_sequence().await, 1);
    drop(f);

    type MakeUnsafe = fn(&Fixture);
    let cases: [(&str, bool, MakeUnsafe); 4] = [
        ("missing write.lock", false, |f| {
            std::fs::remove_file(f.store.join("write.lock")).unwrap()
        }),
        ("write.lock grants Users", false, |f| {
            icacls(
                &f.store.join("write.lock"),
                &["/grant", "*S-1-5-32-545:(R)"],
            )
        }),
        ("ancestor grants Users modify", true, |f| {
            icacls(&f.ancestor, &["/grant", "*S-1-5-32-545:(M)"])
        }),
        ("state.json grants Users", false, |f| {
            icacls(
                &f.store.join("state.json"),
                &["/grant", "*S-1-5-32-545:(W)"],
            )
        }),
    ];
    for (case, nested, make_unsafe) in cases {
        let f = if nested {
            Fixture::nested()
        } else {
            Fixture::new()
        };
        // A successful snapshot would publish this successor.
        assert_eq!(f.apply(0, signed(2)).await, ApplyOutcome::Advanced);
        let control = f.source(Clock::at(0));
        control.snapshot().await.unwrap();
        control.finish_local_io().await;
        make_unsafe(&f);
        let files = f.files();
        let result = reconcile_once(&nats.client, false, &f.source(Clock::at(0))).await;
        let Err(error) = result else {
            panic!("{case}: the mirror published");
        };
        let error = format!("{error:#}");
        assert!(error.contains("local store invalid"), "{case}: {error}");
        assert_eq!(f.files(), files, "{case}: the store changed");
        assert_eq!(nats.last_sequence().await, 1, "{case}: current was written");
    }
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn shared_or_aliased_stores_stop_only_the_mirror() {
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    assert_eq!(f.apply(0, signed(2)).await, ApplyOutcome::Advanced);
    let junction = f.base.join("junction");
    let out = Command::new("cmd.exe")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&f.store)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let symlink = f.base.join("symlink");
    std::os::windows::fs::symlink_dir(&f.store, &symlink).unwrap();
    let missing = f.base.join("missing");
    let record = f.record();
    let separation = "local store invalid or separation no longer verified";
    for (case, artifact, reason) in [
        ("same directory", f.store.clone(), separation),
        (
            "other letter case",
            f.store.with_file_name("DELIVERY"),
            separation,
        ),
        ("junction", junction.clone(), "publisher trust snapshot"),
        ("symlink", symlink.clone(), "publisher trust snapshot"),
        ("store parent", f.base.clone(), separation),
        ("missing", missing.clone(), separation),
    ] {
        let source = Source::new(f.store.clone(), Some(artifact), Clock::at(0));
        let result = reconcile_once(&nats.client, false, &source).await;
        let Err(error) = result else {
            panic!("{case}: the mirror published");
        };
        let error = format!("{error:#}");
        assert!(error.contains(reason), "{case}: {error}");
        assert_eq!(f.record(), record, "{case}: the record changed");
        assert_eq!(nats.last_sequence().await, 1, "{case}: current was written");
    }
    assert!(!missing.exists());
    std::fs::remove_dir(&junction).unwrap();
    std::fs::remove_dir(&symlink).unwrap();

    // Control: a separate protected artifact directory.
    let seen = reconcile_once(&nats.client, false, &f.source(Clock::at(0)))
        .await
        .unwrap();
    assert_eq!(seen.revision, 2);
    assert_eq!(confirmed(&nats.client).await.payload(), signed(2));
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn stop_is_prompt_when_idle_and_during_a_lock_wait_or_commit() {
    let (log, _guard) = Verified::capture();
    let nats = Nats::with_baseline().await;
    let f = Fixture::new();
    let files = f.files();
    let budget = MIRROR_DRAIN_BUDGET + Duration::from_millis(500);

    let mirror = Mirror::start(&f, Clock::at(0), &nats.url);
    log.wait(1, 1, 2).await;
    let elapsed = mirror.close().await;
    assert!(
        elapsed < Duration::from_secs(1),
        "idle stop took {elapsed:?}"
    );

    let lock = hold_trust_store_lock_for_test(&f.store).unwrap();
    let verified = log.count(1, 1);
    let mirror = Mirror::start(&f, Clock::at(0), &nats.url);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        log.count(1, 1),
        verified,
        "snapshot taken under a held lock"
    );
    let elapsed = mirror.close().await;
    assert!(elapsed < budget, "stop during a lock wait took {elapsed:?}");
    drop(lock);
    assert_eq!(f.files(), files);

    // Without FILE_SHARE_DELETE the checkpoint replacement keeps retrying.
    let blocker = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(f.store.join("state.json"))
        .unwrap();
    let mirror = Mirror::start(&f, Clock::at(HIGH_WATER_PERSIST_SECS), &nats.url);
    let staged = tokio::time::timeout(Duration::from_secs(10), async {
        while f.staging().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(staged.is_ok(), "the checkpoint commit never staged");
    let elapsed = mirror.close().await;
    assert!(elapsed < budget, "stop during a commit took {elapsed:?}");
    assert_eq!(
        f.staging(),
        Vec::<String>::new(),
        "staging file left behind"
    );
    drop(blocker);
    assert_eq!(f.files(), files, "the old record is not the only record");
    assert_eq!(f.high_water(), NOW);
}
