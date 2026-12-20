use super::*;
use kanade_shared::{
    package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest},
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

struct TrustFixture {
    dir: tempfile::TempDir,
    store: Arc<PublisherTrustStore>,
    clock: Arc<Clock>,
    root: PublisherSigningKey,
    publisher: PublisherSigningKey,
}

impl TrustFixture {
    fn new() -> Self {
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

    fn pin(&self) {
        let root = TrustRoot::from_signing_key(&self.root);
        self.store.provision_root(&root.to_root_json()).unwrap();
    }

    fn apply(&self, seq: u64, revoked: bool) {
        let key = self.publisher.trusted_key();
        let (publishers, revoked) = if revoked {
            (vec![], vec![key.key_id().as_str().to_owned()])
        } else {
            (
                vec![PublisherEntry::new(key, NOW, NOW + TTL).unwrap()],
                vec![],
            )
        };
        let claims =
            TrustStateClaims::new("test".into(), seq, NOW, NOW + TTL, publishers, revoked).unwrap();
        self.store
            .apply(&sign_trust_state(&claims, &self.root))
            .unwrap();
    }

    fn manifest(&self, p: &Publication) -> Vec<u8> {
        self.sign(p, &self.publisher)
    }

    fn sign(&self, p: &Publication, key: &PublisherSigningKey) -> Vec<u8> {
        let claims = ManifestClaims::new(
            p.identity.clone(),
            "cli.test".into(),
            "14".into(),
            vec![],
            p.integrity.clone(),
        )
        .unwrap();
        sign_manifest(claims, key).to_canonical_bytes()
    }

    async fn attach(&self, mut p: Publication, manifest: Vec<u8>) -> Publication {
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

async fn post(
    app: &fixture::App,
    trust: Option<&Arc<PublisherTrustStore>>,
    p: &Publication,
    manifest: &[u8],
    bytes: &[u8],
) -> Response {
    let metadata = serde_json::to_vec(&p.public_metadata()).unwrap();
    post_fields(
        app,
        trust,
        &[
            ("metadata", None, &metadata),
            ("manifest", Some("package.manifest.json"), manifest),
            ("file", Some("package"), bytes),
        ],
    )
    .await
}

async fn post_fields(
    app: &fixture::App,
    trust: Option<&Arc<PublisherTrustStore>>,
    fields: &[(&str, Option<&str>, &[u8])],
) -> Response {
    let (ct, body) = fixture::multipart(fields);
    let mut request = Request::post("/api/app-artifacts")
        .header(header::CONTENT_TYPE, ct)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", fixture::mint("op")),
        );
    if let Some(trust) = trust {
        request = request.extension(Arc::clone(trust));
    }
    app.router
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn get(app: &fixture::App, p: &Publication, suffix: &str) -> Response {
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

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_readback_exact_replay_and_legacy_no_promotion() {
    let app = fixture::app().await;
    let trust = TrustFixture::new();
    trust.pin();
    trust.apply(1, false);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    let result = post(&app, Some(&trust.store), &p, &manifest, PAYLOAD).await;
    let accepted: serde_json::Value = serde_json::from_slice(&body(result).await).unwrap();
    assert_eq!(accepted, assert_readback(&app, &p, &manifest).await);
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

    let key = p.identity.app_package_key().unwrap();
    let store = store(&app.js).await.unwrap();
    let committed = store.info(&key).await.unwrap();
    let mut stream = app
        .js
        .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
        .await
        .unwrap();
    let before = stream.info().await.unwrap().state.last_sequence;
    trust.apply(2, false);
    assert_eq!(
        post(&app, Some(&trust.store), &p, &manifest, PAYLOAD)
            .await
            .status(),
        StatusCode::OK
    );
    let without_newline = manifest.strip_suffix(b"\n").unwrap();
    assert_eq!(
        post(&app, Some(&trust.store), &p, without_newline, PAYLOAD)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        http_publish(&app, &p, PAYLOAD).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&app, Some(&trust.store), &p, &manifest, b"package evil!")
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(stream.info().await.unwrap().state.last_sequence, before);
    assert_eq!(store.info(&key).await.unwrap(), committed);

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
        post(
            &app,
            Some(&trust.store),
            &legacy,
            &trust.manifest(&legacy),
            PAYLOAD
        )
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
    let app = fixture::app().await;
    let trust = TrustFixture::new();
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
            post(&app, Some(&trust.store), &p, &candidate, bytes)
                .await
                .status(),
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
            post_fields(&app, Some(&trust.store), &fields)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        get(&app, &p, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&app, &p, "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_trust_fails_closed_but_readback_is_historical() {
    let app = fixture::app().await;
    let trust = TrustFixture::new();
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let other = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    assert_eq!(
        post(&app, None, &p, &manifest, PAYLOAD).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    for pin in [false, true] {
        if pin {
            trust.pin();
        }
        assert_eq!(
            post(&app, Some(&trust.store), &p, &manifest, PAYLOAD)
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    #[cfg(windows)]
    {
        let unsupported = Arc::new(PublisherTrustStore::open_system(
            trust.dir.path().join("trust"),
        ));
        assert_eq!(
            post(&app, Some(&unsupported), &p, &manifest, PAYLOAD)
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    trust.apply(1, false);
    let unknown = trust.sign(&p, &PublisherSigningKey::from_seed([9; 32]));
    assert_eq!(
        post(&app, Some(&trust.store), &p, &unknown, PAYLOAD)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, Some(&trust.store), &p, &manifest, PAYLOAD)
            .await
            .status(),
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
        post(&app, Some(&trust.store), &other, &other_manifest, PAYLOAD)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, Some(&trust.store), &p, &manifest, PAYLOAD)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_readback(&app, &p, &manifest).await;

    trust.clock.0.store(TTL, Ordering::Relaxed);
    assert_eq!(
        post(&app, Some(&trust.store), &other, &other_manifest, PAYLOAD)
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::write(trust.dir.path().join("trust/state.json"), b"broken").unwrap();
    assert_eq!(
        post(&app, Some(&trust.store), &other, &other_manifest, PAYLOAD)
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(&app, &other, "/metadata").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_readback(&app, &p, &manifest).await;
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn signed_publication_compare_and_set_races_keep_first_winner() {
    let app = fixture::app().await;
    let trust = TrustFixture::new();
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
                assert_eq!(result.unwrap(), winner);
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
    let app = fixture::app().await;
    let trust = TrustFixture::new();
    trust.pin();
    trust.apply(1, false);
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = trust.manifest(&p);
    assert_eq!(
        post(&app, Some(&trust.store), &p, &manifest, PAYLOAD)
            .await
            .status(),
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
