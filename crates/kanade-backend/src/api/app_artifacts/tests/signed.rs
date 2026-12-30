use super::*;
use kanade_shared::{
    package_manifest::{ManifestClaims, PublisherSigningKey, claimed_key_id, sign_manifest},
    publisher_trust::{PublisherEntry, TrustRoot, TrustStateClaims, WallClock, sign_trust_state},
};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

const PAYLOAD: &[u8] = b"package bytes";
const NOW: u64 = 1_800_000_000;
const TTL: u64 = 900;

#[derive(Default)]
struct Clock(AtomicU64);

impl WallClock for Clock {
    fn unix_now(&self) -> u64 {
        NOW + self.0.load(Ordering::Relaxed)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.0.load(Ordering::Relaxed))
    }
}

// The backend's path-based storage intentionally fails closed on Windows.
// Use the existing isolated storage interface only in this test fixture so
// root signatures, state transitions and authorization still run on Windows.
#[cfg(windows)]
struct TestStorage(std::path::PathBuf);

#[cfg(windows)]
impl kanade_shared::publisher_trust::WindowsCliTrustStorage for TestStorage {
    fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, TrustError> {
        match std::fs::read(self.0.join(name)) {
            Ok(bytes) if bytes.len() as u64 <= limit => Ok(Some(bytes)),
            Ok(_) => Err(TrustError::Broken("test file too large".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(TrustError::Storage(e.to_string())),
        }
    }

    fn persist(&self, name: &str, bytes: &[u8], _replace: bool) -> Result<(), TrustError> {
        std::fs::write(self.0.join(name), bytes).map_err(|e| TrustError::Storage(e.to_string()))
    }
}

pub(super) struct TrustFixture {
    dir: tempfile::TempDir,
    store: Arc<PublisherTrustStore>,
    clock: Arc<Clock>,
    root: PublisherSigningKey,
    publisher: PublisherSigningKey,
}

impl TrustFixture {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("trust");
        let clock = Arc::new(Clock::default());
        #[cfg(unix)]
        let store = PublisherTrustStore::open(path, clock.clone());
        #[cfg(windows)]
        let store = {
            std::fs::create_dir(&path).unwrap();
            PublisherTrustStore::for_windows_cli(Box::new(TestStorage(path)), clock.clone())
        };
        Self {
            dir,
            store: Arc::new(store),
            clock,
            root: PublisherSigningKey::from_seed([7; 32]),
            publisher: PublisherSigningKey::from_seed([8; 32]),
        }
    }

    pub(super) fn pin(&self) {
        let root = TrustRoot::from_signing_key(&self.root);
        self.store.provision_root(&root.to_root_json()).unwrap();
    }

    pub(super) fn apply(&self, seq: u64, revoked: bool) {
        let key = self.publisher.trusted_key();
        let (publishers, revoked) = if revoked {
            (vec![], vec![key.key_id().as_str().to_owned()])
        } else {
            (
                vec![PublisherEntry::new(key, NOW, NOW + TTL).unwrap()],
                vec![],
            )
        };
        self.apply_entries(seq, publishers, revoked);
    }

    fn apply_entries(&self, seq: u64, mut publishers: Vec<PublisherEntry>, revoked: Vec<String>) {
        publishers.sort_by(|a, b| a.key().key_id().as_str().cmp(b.key().key_id().as_str()));
        let claims =
            TrustStateClaims::new("test".into(), seq, NOW, NOW + TTL, publishers, revoked).unwrap();
        self.store
            .apply(&sign_trust_state(&claims, &self.root))
            .unwrap();
    }

    pub(super) fn manifest(&self, p: &Publication) -> Vec<u8> {
        self.sign(p, &self.publisher)
    }

    fn sign(&self, p: &Publication, key: &PublisherSigningKey) -> Vec<u8> {
        self.sign_package(p, key, "cli.test")
    }

    fn sign_package(&self, p: &Publication, key: &PublisherSigningKey, package: &str) -> Vec<u8> {
        let claims = ManifestClaims::new(
            p.identity.clone(),
            package.into(),
            "14".into(),
            vec![],
            p.integrity.clone(),
        )
        .unwrap();
        sign_manifest(claims, key).to_canonical_bytes()
    }

    pub(super) async fn app(&self) -> fixture::App {
        fixture::app_with_publisher_trust(Some(Arc::clone(&self.store))).await
    }

    pub(super) async fn attach(&self, mut p: Publication, manifest: Vec<u8>) -> Publication {
        let metadata = UploadMetadata {
            identity: p.identity.clone(),
            integrity: p.integrity.clone(),
        };
        p.signed = Some(
            signed_publication(Some(&self.store), &metadata, manifest)
                .await
                .unwrap(),
        );
        p
    }
}

pub(super) async fn post(
    app: &fixture::App,
    p: &Publication,
    manifest: &[u8],
    bytes: &[u8],
) -> Response {
    let metadata = serde_json::to_vec(&p.public_metadata()).unwrap();
    post_fields(
        app,
        &[
            ("metadata", None, &metadata),
            ("manifest", Some("package.manifest.json"), manifest),
            ("file", Some("package"), bytes),
        ],
    )
    .await
}

async fn post_fields(app: &fixture::App, fields: &[(&str, Option<&str>, &[u8])]) -> Response {
    let (ct, body) = fixture::multipart(fields);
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

pub(super) async fn get(app: &fixture::App, p: &Publication, suffix: &str) -> Response {
    request(
        app,
        Method::GET,
        &format!(
            "/api/app-artifacts/{}{suffix}",
            p.identity.app_package_key().unwrap()
        ),
        Some("op"),
        "",
        vec![],
    )
    .await
}

async fn body(response: Response) -> bytes::Bytes {
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 16384)
        .await
        .unwrap()
}

async fn assert_readback(
    app: &fixture::App,
    p: &Publication,
    manifest: &[u8],
) -> serde_json::Value {
    let response = get(app, p, "/manifest").await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(&body(response).await[..], manifest);
    assert_eq!(&body(get(app, p, "").await).await[..], PAYLOAD);
    let metadata: serde_json::Value =
        serde_json::from_slice(&body(get(app, p, "/metadata").await).await).unwrap();
    assert_eq!(
        metadata["identity"],
        serde_json::to_value(&p.identity).unwrap()
    );
    assert_eq!(
        metadata["integrity"],
        serde_json::to_value(&p.integrity).unwrap()
    );
    assert_eq!(
        metadata["signed"]["manifest_sha256"],
        serde_json::json!(ArtifactSha256::of(manifest))
    );
    assert_eq!(
        metadata["signed"]["publisher_key_id"],
        claimed_key_id(manifest).unwrap()
    );
    metadata
}

async fn assert_audit(subscriber: &mut async_nats::Subscriber, expected_sequence: u64) {
    use futures::StreamExt;

    let event = tokio::time::timeout(Duration::from_secs(3), subscriber.next())
        .await
        .unwrap()
        .unwrap();
    let event: serde_json::Value = serde_json::from_slice(&event.payload).unwrap();
    assert_eq!(event["payload"]["trust_set_id"], "test");
    assert_eq!(event["payload"]["trust_sequence"], expected_sequence);
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_readback_exact_replay_and_legacy_no_promotion() {
    let trust = TrustFixture::new();
    let app = trust.app().await;
    trust.pin();
    let second_publisher = PublisherSigningKey::from_seed([9; 32]);
    let publishers = [&trust.publisher, &second_publisher]
        .map(|p| PublisherEntry::new(p.trusted_key(), NOW, NOW + TTL).unwrap());
    trust.apply_entries(1, publishers.to_vec(), vec![]);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    let key = p.identity.app_package_key().unwrap();
    let mut audit = app
        .nats
        .subscribe(format!("audit.operator.app_artifact_publish.{key}"))
        .await
        .unwrap();
    app.nats.flush().await.unwrap();
    let result = post(&app, &p, &manifest, PAYLOAD).await;
    let accepted: serde_json::Value = serde_json::from_slice(&body(result).await).unwrap();
    assert_eq!(accepted, assert_readback(&app, &p, &manifest).await);
    assert_audit(&mut audit, 1).await;
    sqlx::query("INSERT INTO users (username, password_hash, role, allowed_features) VALUES ('apps', 'x', 'viewer', '[\"apps\"]'), ('restricted', 'x', 'viewer', '[]')")
        .execute(&app.pool).await.unwrap();
    let path = format!(
        "/api/app-artifacts/{}/manifest",
        p.identity.app_package_key().unwrap()
    );
    for (user, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("restricted"), StatusCode::FORBIDDEN),
        (Some("apps"), StatusCode::OK),
    ] {
        assert_eq!(
            request(&app, Method::GET, &path, user, "", vec![])
                .await
                .status(),
            expected
        );
    }

    for method in [Method::POST, Method::PUT, Method::DELETE] {
        assert_eq!(
            request(&app, method, &path, Some("op"), "", vec![])
                .await
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    let store = store(&app.js).await.unwrap();
    let committed = store.info(&key).await.unwrap();
    let mut stream = app
        .js
        .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
        .await
        .unwrap();
    let before = stream.info().await.unwrap().state.last_sequence;
    trust.apply_entries(2, publishers.into(), vec![]);
    let replay: serde_json::Value =
        serde_json::from_slice(&body(post(&app, &p, &manifest, PAYLOAD).await).await).unwrap();
    assert_eq!(replay, accepted);
    assert_audit(&mut audit, 2).await;

    let other_signer = trust.sign(&p, &second_publisher);
    let other_claims = trust.sign_package(&p, &trust.publisher, "cli.other");
    for candidate in [
        manifest.strip_suffix(b"\n").unwrap(),
        other_signer.as_slice(),
        other_claims.as_slice(),
    ] {
        assert_eq!(
            post(&app, &p, candidate, PAYLOAD).await.status(),
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        http_publish(&app, &p, PAYLOAD).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&app, &p, &manifest, b"package evil!").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(stream.info().await.unwrap().state.last_sequence, before);
    assert_eq!(store.info(&key).await.unwrap(), committed);
    assert_eq!(assert_readback(&app, &p, &manifest).await, accepted);

    let legacy = publication("windows-x86_64-msvc.zip", PAYLOAD);
    assert_eq!(
        http_publish(&app, &legacy, PAYLOAD).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(&app, &legacy, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        &body(get(&app, &legacy, "/metadata").await).await[..],
        serde_json::to_vec(&legacy).unwrap()
    );
    assert_eq!(&body(get(&app, &legacy, "").await).await[..], PAYLOAD);
    assert_eq!(
        post(&app, &legacy, &trust.manifest(&legacy), PAYLOAD)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        get(&app, &legacy, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_rejects_cross_artifact_multipart_and_body_mismatch() {
    let trust = TrustFixture::new();
    let app = trust.app().await;
    trust.pin();
    trust.apply(1, false);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let other = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let different_bytes = publication("linux-x86_64-musl.tar_gz", b"package evil!");
    let manifest = trust.manifest(&p);
    for (candidate, bytes) in [
        (trust.manifest(&other), PAYLOAD),
        (trust.manifest(&different_bytes), PAYLOAD),
        (
            String::from_utf8(manifest.clone())
                .unwrap()
                .replace("cli.test", "cli.other")
                .into_bytes(),
            PAYLOAD,
        ),
        (manifest.clone(), b"package evil!"),
        (manifest.clone(), b"short"),
        (manifest.clone(), b"package bytes!"),
    ] {
        assert_eq!(
            post(&app, &p, &candidate, bytes).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let meta = serde_json::to_vec(&p).unwrap();
    let inline_signed = serde_json::to_vec(
        &serde_json::json!({"identity": p.identity, "integrity": p.integrity, "signed": null}),
    )
    .unwrap();
    let oversized = vec![b' '; MANIFEST_LIMIT + 1];
    let file = ("file", None, PAYLOAD);
    let metadata = ("metadata", None, meta.as_slice());
    let signed = ("manifest", None, manifest.as_slice());
    for fields in [
        vec![metadata, ("manifest", None, &oversized), file],
        vec![metadata, file, signed],
        vec![metadata, signed, signed, file],
        vec![("metadata", None, &inline_signed), file],
    ] {
        assert_eq!(
            post_fields(&app, &fields).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        get(&app, &p, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&app, &p, "").await.status(), StatusCode::NOT_FOUND);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn publisher_trust_mirror_offline_expiry_does_not_change_signed_upload_or_readback() {
    use crate::{api::test_broker::TestBroker, publisher_trust_mirror};
    use kanade_shared::nats_client::{NatsCredentials, NatsRole, connect_role_user_once_for_test};

    let scenario = async {
        let artifact = TrustFixture::new();
        artifact.pin();
        artifact.apply(1, false);
        let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
        let manifest = artifact.manifest(&p);
        let app = artifact.app().await;
        assert!(
            post(&app, &p, &manifest, PAYLOAD)
                .await
                .status()
                .is_success()
        );
        let original = assert_readback(&app, &p, &manifest).await;

        let delivery = TrustFixture::new();
        delivery.pin();
        // A stale local state would advance the broker if the worker sent it.
        let state = |sequence, issued_at| {
            let claims = TrustStateClaims::new(
                "test".into(),
                sequence,
                issued_at,
                issued_at + TTL,
                vec![],
                vec![],
            )
            .unwrap();
            sign_trust_state(&claims, &delivery.root)
        };
        delivery.store.apply(&state(2, NOW)).unwrap();

        let dir = |f: &TrustFixture| f.dir.path().canonicalize().unwrap().join("trust");
        let artifact_state = dir(&artifact).join("state.json");
        let untouched = std::fs::read(&artifact_state).unwrap();
        let delivery_state = dir(&delivery).join("state.json");
        let credentials = NatsCredentials::new(
            None,
            Some((
                NatsRole::Backend.as_str().into(),
                "mirror-test-password".into(),
            )),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_url = format!("nats://{}", listener.local_addr().unwrap());
        let (worker, mut checkpoints) = publisher_trust_mirror::start_offline_for_test(
            dir(&delivery),
            dir(&artifact),
            delivery.clock.clone(),
            stalled_url,
            credentials.clone(),
        );

        // Let the real Backend connector reach TCP, but withhold NATS INFO
        // until after the worker has persisted the offline expiry checkpoint.
        let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("mirror did not make a real connection attempt")
            .unwrap();
        checkpoints.mark_unchanged();
        delivery.clock.0.store(TTL, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                checkpoints.changed().await.unwrap();
                let record: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&delivery_state).unwrap()).unwrap();
                if record["high_water"].as_u64() == Some(NOW + TTL) {
                    break;
                }
            }
        })
        .await
        .expect("worker did not persist expiry with the broker unavailable");
        worker.stop().await.unwrap();
        drop(socket);
        drop(listener);
        assert_eq!(std::fs::read(&artifact_state).unwrap(), untouched);

        // Probe a reopened store at rolled-back times.
        let reopen = |offset| {
            PublisherTrustStore::open_for_publication(
                dir(&delivery),
                Some(dir(&artifact)),
                Arc::new(Clock(AtomicU64::new(offset))),
            )
            .unwrap()
            .publication_snapshot_with_pin()
        };
        assert!(matches!(
            reopen(TTL - 600),
            Err(TrustError::ClockUncertain(_))
        ));
        assert!(matches!(reopen(TTL - 240), Err(TrustError::Expired)));

        let config = delivery.dir.path().join("nats.conf");
        std::fs::write(
            &config,
            "authorization { users: [{user: backend, password: mirror-test-password}] }",
        )
        .unwrap();
        let mut command = std::process::Command::new("nats-server");
        command.arg("-c").arg(config);
        let (client, _broker, url) = TestBroker::start_with_connector(command, async |url| {
            connect_role_user_once_for_test(NatsRole::Backend, url, credentials.clone(), |_| {
                std::future::ready(())
            })
            .await
        })
        .await
        .unwrap();
        assert_eq!(client.server_info().version, "2.14.3");
        let stream = publisher_trust_mirror::create_stream_for_test(&client).await;
        let subject = stream.cached_info().config.subjects[0].clone();
        let js = async_nats::jetstream::new(client.clone());
        let baseline = bytes::Bytes::from(state(1, NOW));
        let revision = js
            .publish(subject.clone(), baseline.clone())
            .await
            .unwrap()
            .await
            .unwrap()
            .sequence;

        // The worker's checkpoint normally gates network work. Exercise
        // reconciliation on the recovered authenticated connection after
        // restarting the store with a rolled-back wall clock.
        let expired = publisher_trust_mirror::reconcile_for_test(
            &client,
            dir(&delivery),
            dir(&artifact),
            Arc::new(Clock(AtomicU64::new(TTL - 240))),
        )
        .await
        .expect_err("an expired local successor must not be published");
        let diagnostic = format!("{expired:#}");
        assert!(diagnostic.contains("local state expired"), "{diagnostic}");
        let current = stream
            .get_last_raw_message_by_subject(&subject)
            .await
            .unwrap();
        assert_eq!(current.sequence, revision);
        assert_eq!(current.payload, baseline);

        let successor = state(3, NOW + TTL);
        delivery.store.apply(&successor).unwrap();
        let (worker, _) = publisher_trust_mirror::start_offline_for_test(
            dir(&delivery),
            dir(&artifact),
            delivery.clock.clone(),
            url,
            credentials,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if stream.get_info().await.unwrap().state.last_sequence != revision {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("worker did not deliver the valid successor to the recovered broker");
        worker.stop().await.unwrap();
        let current = stream
            .get_last_raw_message_by_subject(&subject)
            .await
            .unwrap();
        assert_eq!(current.sequence, revision + 1);
        assert_eq!(&current.payload[..], successor.as_slice());
        assert_eq!(std::fs::read(&artifact_state).unwrap(), untouched);

        artifact.clock.0.store(TTL - 600, Ordering::Relaxed);
        let next = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
        let next_manifest = artifact.manifest(&next);
        assert!(
            post(&app, &next, &next_manifest, PAYLOAD)
                .await
                .status()
                .is_success()
        );
        assert_readback(&app, &next, &next_manifest).await;
        assert_eq!(assert_readback(&app, &p, &manifest).await, original);
    };
    tokio::time::timeout(Duration::from_secs(25), scenario)
        .await
        .expect("offline expiry and authenticated broker recovery deadline");
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_trust_fails_closed_but_readback_is_historical() {
    let trust = TrustFixture::new();
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let other = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    {
        let app = fixture::app().await;
        assert_eq!(
            post(&app, &p, &manifest, PAYLOAD).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let app = trust.app().await;
    for pin in [false, true] {
        if pin {
            trust.pin();
        }
        assert_eq!(
            post(&app, &p, &manifest, PAYLOAD).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    #[cfg(windows)]
    {
        let unsupported = Arc::new(PublisherTrustStore::open_system(
            trust.dir.path().join("trust"),
        ));
        let app = fixture::app_with_publisher_trust(Some(unsupported)).await;
        assert_eq!(
            post(&app, &p, &manifest, PAYLOAD).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    trust.apply_entries(
        1,
        vec![PublisherEntry::new(trust.publisher.trusted_key(), NOW + 1, NOW + TTL).unwrap()],
        vec![],
    );
    let response = post(&app, &p, &manifest, PAYLOAD).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap(),
        TrustError::PublisherOutsideWindow.to_string()
    );
    assert_eq!(
        get(&app, &p, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );

    trust.clock.0.store(1, Ordering::Relaxed);
    let unknown = trust.sign(&p, &PublisherSigningKey::from_seed([9; 32]));
    assert_eq!(
        post(&app, &p, &unknown, PAYLOAD).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, &p, &manifest, PAYLOAD).await.status(),
        StatusCode::OK
    );
    let other_manifest = trust.manifest(&other);
    let staged = trust.attach(other.clone(), other_manifest.clone()).await;
    let (name, info) = stage(&app.js, &other, PAYLOAD).await;
    let store = store(&app.js).await.unwrap();
    let backing = NatsBacking {
        js: &app.js,
        store: &store,
    };

    trust.apply(2, true);
    assert_eq!(
        commit_backed(&backing, &name, info, &staged, Some(&trust.store))
            .await
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(store.info(&name).await.unwrap().deleted);
    assert_eq!(
        post(&app, &other, &other_manifest, PAYLOAD).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, &p, &manifest, PAYLOAD).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_readback(&app, &p, &manifest).await;

    trust.clock.0.store(TTL, Ordering::Relaxed);
    assert_eq!(
        post(&app, &other, &other_manifest, PAYLOAD).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::write(trust.dir.path().join("trust/state.json"), b"broken").unwrap();
    assert_eq!(
        post(&app, &other, &other_manifest, PAYLOAD).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(&app, &other, "/metadata").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_readback(&app, &p, &manifest).await;
}

#[tokio::test]
async fn signed_admission_rejects_publisher_outside_window() {
    let trust = TrustFixture::new();
    trust.pin();
    trust.apply_entries(
        1,
        vec![PublisherEntry::new(trust.publisher.trusted_key(), NOW + 1, NOW + 2).unwrap()],
        vec![],
    );
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let metadata = UploadMetadata {
        identity: p.identity.clone(),
        integrity: p.integrity.clone(),
    };
    let admit = || signed_publication(Some(&trust.store), &metadata, trust.manifest(&p));
    let expected = (
        StatusCode::FORBIDDEN,
        TrustError::PublisherOutsideWindow.to_string(),
    );
    assert_eq!(admit().await.unwrap_err(), expected);
    trust.clock.0.store(1, Ordering::Relaxed);
    let admitted = admit().await.unwrap();
    assert_eq!(
        admitted.publisher_key_id,
        trust.publisher.trusted_key().key_id().as_str()
    );
    trust.clock.0.store(2, Ordering::Relaxed);
    assert_eq!(admit().await.unwrap_err(), expected);
}

#[tokio::test]
async fn signed_lost_ack_reconciliation_distinguishes_own_commit_from_replay() {
    struct RevokeAfterSend<'a> {
        inner: FakeBacking,
        trust: &'a TrustFixture,
        hide_commit: bool,
    }

    impl Backing for RevokeAfterSend<'_> {
        async fn create(&self, info: &ObjectInfo) -> Result<(), CreateError> {
            let result = self.inner.create(info).await;
            self.trust.apply(2, true);
            result
        }

        async fn read_info(&self, key: &str) -> Result<Option<ObjectInfo>, Error> {
            if self.hide_commit {
                // The lookup cannot see the CAS yet, but it can still take effect.
                return Ok(None);
            }
            self.inner.read_info(key).await
        }

        async fn discard(&self, stage: &str) {
            self.inner.discard(stage).await;
        }

        async fn forget(&self, stage: &str) {
            self.inner.forget(stage).await;
        }
    }

    for (hide_commit, competing, too_large_at) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (false, true, Some(1)),
    ] {
        let trust = TrustFixture::new();
        trust.pin();
        trust.apply(1, false);
        let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
        let manifest = trust.manifest(&p);
        let p = trust.attach(p, manifest).await;
        let backing = RevokeAfterSend {
            inner: FakeBacking::new(0, true),
            trust: &trust,
            hide_commit,
        };
        let winner = if competing { "theirs" } else { "ours" };
        if competing {
            let mut state = backing.inner.0.lock().unwrap();
            state.committed = Some(fake_info(&p, winner));
            state.too_large_at = too_large_at;
        }
        let result = commit_backed(
            &backing,
            "stage",
            fake_info(&p, "ours"),
            &p,
            Some(&trust.store),
        )
        .await;
        if !hide_commit && !competing {
            let (accepted, original_publisher) = result.unwrap();
            assert_eq!(accepted, p);
            let original_publisher = original_publisher.unwrap();
            assert_eq!(original_publisher.trust_set_id(), "test");
            assert_eq!(original_publisher.trust_sequence(), 1);
        } else {
            assert_eq!(
                result.unwrap_err(),
                (
                    StatusCode::FORBIDDEN,
                    TrustError::PublisherRevoked.to_string()
                )
            );
        }

        let state = backing.inner.0.lock().unwrap();
        assert_eq!(state.creates, 1);
        assert_eq!(state.committed.as_ref().unwrap().nuid, winner);
        assert_eq!(state.stage_metadata, hide_commit);
        assert_eq!(state.chunks, !competing);
    }
}

#[tokio::test]
async fn signed_retry_reports_the_authorization_of_the_winning_send() {
    struct AdvanceTrustOnMiss<'a> {
        inner: FakeBacking,
        trust: &'a TrustFixture,
        first_wins: bool,
        delayed: std::sync::Mutex<Option<ObjectInfo>>,
    }

    impl Backing for AdvanceTrustOnMiss<'_> {
        async fn create(&self, info: &ObjectInfo) -> Result<(), CreateError> {
            {
                let mut state = self.inner.0.lock().unwrap();
                if self.first_wins {
                    let mut delayed = self.delayed.lock().unwrap();
                    if state.creates == 0 {
                        *delayed = Some(info.clone());
                    } else {
                        state.committed = delayed.take();
                    }
                }
            }
            self.inner.create(info).await
        }

        async fn read_info(&self, key: &str) -> Result<Option<ObjectInfo>, Error> {
            let info = self.inner.read_info(key).await?;
            if info.is_none() {
                self.trust.apply(2, false);
            }
            Ok(info)
        }

        async fn discard(&self, stage: &str) {
            self.inner.discard(stage).await;
        }

        async fn forget(&self, stage: &str) {
            self.inner.forget(stage).await;
        }
    }

    for (first_wins, lose_retry_ack, reject_retry, expected_sequence) in [
        (true, false, false, 1),
        (false, false, false, 2),
        (false, true, false, 2),
        (true, false, true, 1),
    ] {
        let trust = TrustFixture::new();
        trust.pin();
        trust.apply(1, false);
        let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
        let manifest = trust.manifest(&p);
        let p = trust.attach(p, manifest).await;
        let backing = AdvanceTrustOnMiss {
            inner: FakeBacking::new(1, lose_retry_ack),
            trust: &trust,
            first_wins,
            delayed: Default::default(),
        };
        if reject_retry {
            backing.inner.0.lock().unwrap().too_large_at = Some(2);
        }
        let (accepted, publisher) = commit_backed(
            &backing,
            "stage",
            fake_info(&p, "ours"),
            &p,
            Some(&trust.store),
        )
        .await
        .unwrap();
        assert_eq!(accepted, p);
        let publisher = publisher.unwrap();
        assert_eq!(publisher.trust_set_id(), "test");
        assert_eq!(publisher.trust_sequence(), expected_sequence);
        let state = backing.inner.0.lock().unwrap();
        assert_eq!(state.creates, 2);
        assert!(!state.stage_metadata && state.chunks);
    }
}

#[tokio::test]
async fn signed_reconciliation_fails_closed_without_a_known_winning_send() {
    let trust = TrustFixture::new();
    trust.pin();
    trust.apply(1, false);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    let p = trust.attach(p, manifest).await;
    for marker in [None, Some("invalid"), Some("2")] {
        let backing = FakeBacking::new(0, false);
        let mut existing = fake_info(&p, "ours");
        if let Some(marker) = marker {
            existing
                .metadata
                .insert(COMMIT_ATTEMPT.into(), marker.into());
        }
        backing.0.lock().unwrap().committed = Some(existing);
        let error = commit_backed(
            &backing,
            "stage",
            fake_info(&p, "ours"),
            &p,
            Some(&trust.store),
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        let state = backing.0.lock().unwrap();
        assert_eq!(state.creates, 1);
        assert!(state.stage_metadata && state.chunks);
    }
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_http_commit_size_rejection_reclaims_staged_chunks() {
    let trust = TrustFixture::new();
    let app = trust.app().await;
    trust.pin();
    trust.apply(1, false);
    let mut stream = app
        .js
        .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
        .await
        .unwrap();
    let mut config = stream.info().await.unwrap().config.clone();
    // A tiny payload and the unsigned staging record fit; the signed
    // canonical record, which contains the manifest and key, does not.
    config.max_message_size = 512;
    app.js.update_stream(config).await.unwrap();

    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    let response = post(&app, &p, &manifest, PAYLOAD).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let message = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(
        message.as_ref(),
        b"artifact commit metadata exceeds the broker message size limit"
    );
    assert_eq!(
        get(&app, &p, "/metadata").await.status(),
        StatusCode::NOT_FOUND
    );
    let state = &stream.info().await.unwrap().state;
    // Only the staging tombstone remains; neither the chunks nor a
    // canonical record are present in this fresh bucket.
    assert_eq!(state.messages, 1);
    let sequence = state.last_sequence;
    let tombstone = stream.get_raw_message(sequence).await.unwrap();
    let info: ObjectInfo = serde_json::from_slice(&tombstone.payload).unwrap();
    assert!(info.name.starts_with("__uploads/app/"));
    assert!(info.deleted);
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_compare_and_set_races_keep_first_winner() {
    let trust = TrustFixture::new();
    let app = trust.app().await;
    trust.pin();
    trust.apply(1, false);
    let store = store(&app.js).await.unwrap();
    let backing = NatsBacking {
        js: &app.js,
        store: &store,
    };
    for (index, platform) in [
        "linux-x86_64-musl.tar_gz",
        "linux-aarch64-musl.tar_gz",
        "windows-x86_64-msvc.zip",
    ]
    .into_iter()
    .enumerate()
    {
        let unsigned = publication(platform, PAYLOAD);
        let manifest = trust.manifest(&unsigned);
        let first = trust.attach(unsigned.clone(), manifest.clone()).await;
        let second = match index {
            0 => first.clone(),
            1 => {
                trust
                    .attach(unsigned, manifest.strip_suffix(b"\n").unwrap().to_vec())
                    .await
            }
            _ => unsigned,
        };
        let (left, right) = tokio::join!(
            stage(&app.js, &first, PAYLOAD),
            stage(&app.js, &second, PAYLOAD)
        );
        let key = first.identity.app_package_key().unwrap();
        assert!(backing.read_info(&key).await.unwrap().is_none());
        let (a, b) = tokio::join!(
            commit_backed(
                &backing,
                &left.0,
                left.1.clone(),
                &first,
                Some(&trust.store)
            ),
            commit_backed(
                &backing,
                &right.0,
                right.1.clone(),
                &second,
                Some(&trust.store)
            ),
        );
        let info = store.info(&key).await.unwrap();
        let winner = committed_publication(&info).unwrap();
        for (candidate, (stage, upload), result) in [(&first, left, a), (&second, right, b)] {
            if &winner == candidate {
                assert_eq!(result.unwrap().0, winner);
            } else {
                assert_eq!(result.unwrap_err().0, StatusCode::CONFLICT);
                assert_ne!(info.nuid, upload.nuid);
            }
            if info.nuid == upload.nuid {
                assert!(backing.read_info(&stage).await.unwrap().is_none());
            } else {
                assert!(store.info(&stage).await.unwrap().deleted);
            }
        }
        if let Some(signed) = &winner.signed {
            assert_readback(&app, &winner, signed.manifest.as_bytes()).await;
        } else {
            assert_eq!(
                get(&app, &winner, "/manifest").await.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(&body(get(&app, &winner, "").await).await[..], PAYLOAD);
        }
        assert_eq!(store.info(&key).await.unwrap(), info);
    }
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_readback_rejects_inconsistent_committed_records() {
    let trust = TrustFixture::new();
    let app = trust.app().await;
    trust.pin();
    trust.apply(1, false);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    assert_eq!(
        post(&app, &p, &manifest, PAYLOAD).await.status(),
        StatusCode::OK
    );
    let key = p.identity.app_package_key().unwrap();
    let info = store(&app.js).await.unwrap().info(&key).await.unwrap();
    let good: serde_json::Value = serde_json::from_str(&info.metadata[RECORD]).unwrap();
    let other = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let mut changed = info.clone();
    for (field, value, digest_matches) in [
        ("signed", serde_json::Value::Null, false),
        (
            "manifest_sha256",
            serde_json::json!(ArtifactSha256::of(b"wrong")),
            false,
        ),
        ("publisher_key_id", serde_json::json!("wrong"), false),
        (
            "manifest",
            serde_json::json!(String::from_utf8(trust.manifest(&other)).unwrap()),
            true,
        ),
        (
            "manifest",
            serde_json::json!(
                String::from_utf8(manifest.clone())
                    .unwrap()
                    .replace("cli.test", "cli.other")
            ),
            true,
        ),
    ] {
        let mut record = good.clone();
        if field == "signed" {
            record[field] = value;
        } else {
            record["signed"][field] = value;
        }
        if digest_matches {
            let digest =
                ArtifactSha256::of(record["signed"]["manifest"].as_str().unwrap().as_bytes());
            record["signed"]["manifest_sha256"] = serde_json::json!(digest);
        }
        changed.metadata.insert(RECORD.into(), record.to_string());
        app.js
            .publish(subject(&key), serde_json::to_vec(&changed).unwrap().into())
            .await
            .unwrap()
            .await
            .unwrap();
        for suffix in ["/metadata", "/manifest", ""] {
            assert_eq!(
                get(&app, &p, suffix).await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
