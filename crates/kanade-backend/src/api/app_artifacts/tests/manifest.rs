use super::*;
use kanade_shared::package_manifest::ManifestClaims;

const PAYLOAD: &[u8] = b"package bytes";

pub(super) fn document(p: &Publication) -> Vec<u8> {
    document_for_package(p, "cli.test")
}

fn document_for_package(p: &Publication, package: &str) -> Vec<u8> {
    ManifestClaims::new(
        p.identity.clone(),
        package.into(),
        "14".into(),
        vec![],
        p.integrity.clone(),
    )
    .unwrap()
    .to_canonical_bytes()
}

pub(super) fn attach(mut p: Publication, manifest: Vec<u8>) -> Publication {
    p.manifest = Some(ManifestPublication::new(manifest, &p.identity, &p.integrity).unwrap());
    p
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
        metadata,
        serde_json::json!({
            "identity": p.identity,
            "integrity": p.integrity,
            "manifest_sha256": ArtifactSha256::of(manifest),
        })
    );
    metadata
}

#[test]
fn registration_checks_manifest_against_the_uploaded_bytes() {
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = document(&p);
    let accepted = ManifestPublication::new(manifest.clone(), &p.identity, &p.integrity).unwrap();
    assert_eq!(accepted.sha256, ArtifactSha256::of(&manifest));
    assert_eq!(accepted.document.as_bytes(), manifest.as_slice());

    let other_identity = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let other_bytes = publication("linux-x86_64-musl.tar_gz", b"package evil!");
    let same_size = publication("linux-x86_64-musl.tar_gz", b"package bytez");
    let non_canonical = String::from_utf8(manifest.clone())
        .unwrap()
        .replace("\"", "\" ")
        .into_bytes();
    for candidate in [
        document(&other_identity),
        document(&other_bytes),
        document(&same_size),
        non_canonical,
        b"not a manifest".to_vec(),
    ] {
        assert_eq!(
            ManifestPublication::new(candidate, &p.identity, &p.integrity)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn manifest_lost_ack_reconciles_own_commit_and_rejects_a_different_winner() {
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = document(&p);
    let ours = attach(p.clone(), manifest.clone());
    let trimmed = attach(p.clone(), manifest.strip_suffix(b"\n").unwrap().to_vec());
    for (winner, expected) in [
        (None, Ok(ours.clone())),
        (Some(fake_info(&ours, "theirs")), Ok(ours.clone())),
        (
            Some(fake_info(&trimmed, "theirs")),
            Err(StatusCode::CONFLICT),
        ),
        (Some(fake_info(&p, "theirs")), Err(StatusCode::CONFLICT)),
    ] {
        let competing = winner.is_some();
        let backing = FakeBacking::new(0, true);
        backing.0.lock().unwrap().committed = winner;
        let result = commit_backed(&backing, "stage", fake_info(&ours, "ours"), &ours).await;
        assert_eq!(result.map_err(|error| error.0), expected);
        let state = backing.0.lock().unwrap();
        assert!(!state.stage_metadata);
        assert_eq!(state.chunks, !competing);
        if !competing {
            assert_eq!(
                committed_publication(state.committed.as_ref().unwrap()).unwrap(),
                ours
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn manifest_publication_readback_exact_replay_and_no_promotion() {
    let app = fixture::app().await;
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = document(&p);
    let key = p.identity.app_package_key().unwrap();
    let result = post(&app, &p, &manifest, PAYLOAD).await;
    let accepted: serde_json::Value = serde_json::from_slice(&body(result).await).unwrap();
    assert_eq!(accepted, assert_readback(&app, &p, &manifest).await);
    sqlx::query("INSERT INTO users (username, password_hash, role, allowed_features) VALUES ('apps', 'x', 'viewer', '[\"apps\"]'), ('restricted', 'x', 'viewer', '[]')")
        .execute(&app.pool).await.unwrap();
    let path = format!("/api/app-artifacts/{key}/manifest");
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
    let replay: serde_json::Value =
        serde_json::from_slice(&body(post(&app, &p, &manifest, PAYLOAD).await).await).unwrap();
    assert_eq!(replay, accepted);

    let other_claims = document_for_package(&p, "cli.other");
    for candidate in [
        manifest.strip_suffix(b"\n").unwrap(),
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

    let bare = publication("windows-x86_64-msvc.zip", PAYLOAD);
    assert_eq!(
        http_publish(&app, &bare, PAYLOAD).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(&app, &bare, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        &body(get(&app, &bare, "/metadata").await).await[..],
        serde_json::to_vec(&bare).unwrap()
    );
    assert_eq!(&body(get(&app, &bare, "").await).await[..], PAYLOAD);
    assert_eq!(
        post(&app, &bare, &document(&bare), PAYLOAD).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        get(&app, &bare, "/manifest").await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn manifest_publication_rejects_cross_artifact_multipart_and_body_mismatch() {
    let app = fixture::app().await;
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let other = publication("linux-aarch64-musl.tar_gz", PAYLOAD);
    let different_bytes = publication("linux-x86_64-musl.tar_gz", b"package evil!");
    let manifest = document(&p);
    for (candidate, bytes) in [
        (document(&other), PAYLOAD),
        (document(&different_bytes), PAYLOAD),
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
    let inline_manifest = serde_json::to_vec(
        &serde_json::json!({"identity": p.identity, "integrity": p.integrity, "manifest": null}),
    )
    .unwrap();
    let oversized = vec![b' '; MANIFEST_LIMIT + 1];
    let file = ("file", None, PAYLOAD);
    let metadata = ("metadata", None, meta.as_slice());
    let manifest_field = ("manifest", None, manifest.as_slice());
    for fields in [
        vec![metadata, ("manifest", None, &oversized), file],
        vec![metadata, file, manifest_field],
        vec![metadata, manifest_field, manifest_field, file],
        vec![("metadata", None, &inline_manifest), file],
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

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn manifest_http_commit_size_rejection_reclaims_staged_chunks() {
    let app = fixture::app().await;
    let mut stream = app
        .js
        .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
        .await
        .unwrap();
    let mut config = stream.info().await.unwrap().config.clone();
    // A tiny payload and the staging record fit; the canonical record, which
    // contains the manifest, does not.
    config.max_message_size = 512;
    app.js.update_stream(config).await.unwrap();

    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = document(&p);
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
async fn manifest_publication_compare_and_set_races_keep_first_winner() {
    let app = fixture::app().await;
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
        let bare = publication(platform, PAYLOAD);
        let manifest = document(&bare);
        let first = attach(bare.clone(), manifest.clone());
        let second = match index {
            0 => first.clone(),
            1 => attach(bare, manifest.strip_suffix(b"\n").unwrap().to_vec()),
            _ => bare,
        };
        let (left, right) = tokio::join!(
            stage(&app.js, &first, PAYLOAD),
            stage(&app.js, &second, PAYLOAD)
        );
        let key = first.identity.app_package_key().unwrap();
        assert!(backing.read_info(&key).await.unwrap().is_none());
        let (a, b) = tokio::join!(
            commit_backed(&backing, &left.0, left.1.clone(), &first),
            commit_backed(&backing, &right.0, right.1.clone(), &second),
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
        if let Some(manifest) = &winner.manifest {
            assert_readback(&app, &winner, manifest.document.as_bytes()).await;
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
async fn manifest_readback_rejects_inconsistent_committed_records() {
    let app = fixture::app().await;
    let p = publication("linux-x86_64-musl.tar_gz", PAYLOAD);
    let manifest = document(&p);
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
        ("manifest", serde_json::Value::Null, false),
        (
            "sha256",
            serde_json::json!(ArtifactSha256::of(b"wrong")),
            false,
        ),
        (
            "document",
            serde_json::json!(String::from_utf8(document(&other)).unwrap()),
            true,
        ),
        (
            "document",
            serde_json::json!(
                String::from_utf8(manifest.clone())
                    .unwrap()
                    .replace("\"cli.test\"", "\"cli.test\" ")
            ),
            true,
        ),
    ] {
        let mut record = good.clone();
        if field == "manifest" {
            record[field] = value;
        } else {
            record["manifest"][field] = value;
        }
        if digest_matches {
            let digest =
                ArtifactSha256::of(record["manifest"]["document"].as_str().unwrap().as_bytes());
            record["manifest"]["sha256"] = serde_json::json!(digest);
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
