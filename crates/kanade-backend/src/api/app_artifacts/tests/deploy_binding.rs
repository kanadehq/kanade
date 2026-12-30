use super::*;
use crate::api::deploy_plans::{ArtifactCatalog, test_support as plans};
use crate::deploy_gate::{refuse_typed, status_of, tests as gate};
use kanade_shared::deploy_plan::{DeployRefusal, canonical_json, job_manifest_digest};
use serde_json::{Value, json};

fn plan(id: &str, manifest: &[u8], now: i64) -> Value {
    let targets = &["PC-a", "pc-A"];
    let mut content = plans::content(id, targets, now);
    let mut req = plans::request(id, targets, now);
    content.artifact.manifest_sha256 = ArtifactSha256::of(manifest);
    req["job"]["execute"]["operation"]["spec"]["package_id"] = json!("cli.test");
    req["job"]["execute"]["operation"]["spec"]["manifest_sha256"] =
        json!(content.artifact.manifest_sha256);
    let job = plans::manifest_of(&req["job"]);
    content.operation = job.execute.typed().unwrap().operation.clone();
    content.job_manifest_digest = job_manifest_digest(&job).unwrap();
    let digest = content.digest();
    req["artifact"] = json!(content.artifact);
    req["plan_digest"] = json!(digest);
    req["job"]["deploy_authorization"]["plan_digest"] = json!(digest);
    req
}

async fn api(
    app: &fixture::App,
    path: &str,
    body: Option<&Value>,
    expected: StatusCode,
) -> bytes::Bytes {
    let response = request(
        app,
        if body.is_some() {
            Method::POST
        } else {
            Method::GET
        },
        &format!("/api/deploy-plans{path}"),
        Some("op"),
        "application/json",
        body.map(|v| serde_json::to_vec(v).unwrap())
            .unwrap_or_default(),
    )
    .await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    body
}

async fn replace_info(app: &fixture::App, info: &ObjectInfo) {
    // Out-of-band writes simulate a compromised/misconfigured store; the
    // immutable publication API itself does not allow replacement.
    app.js
        .publish(
            subject(&info.name),
            serde_json::to_vec(info).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable nats-server and backend-exclusive opt-in"]
async fn deployment_decisions_reread_exact_historical_signed_publication() {
    let trust = signed::TrustFixture::new();
    trust.pin();
    trust.apply(1, false);
    let app = trust.app().await;
    plans::seed_agents(&app.pool).await;
    gate::all_report(&app.pool, gate::supporting()).await;
    let artifact = plans::artifact();
    let p = Publication {
        identity: artifact.identity,
        integrity: artifact.integrity,
        signed: None,
    };
    let manifest = trust.manifest(&p);
    let response = signed::post(&app, &p, &manifest, plans::ARTIFACT_BYTES).await;
    assert_eq!(response.status(), StatusCode::OK);
    let store = store(&app.js).await.unwrap();
    let original = store
        .info(&p.identity.app_package_key().unwrap())
        .await
        .unwrap();
    // Both serializations verify offline but have different byte digests.
    let alternate = manifest.strip_suffix(b"\n").unwrap();
    let other = trust.attach(p.clone(), alternate.to_vec()).await;
    let mut changed = original.clone();
    changed
        .metadata
        .insert(RECORD.into(), serde_json::to_string(&other).unwrap());
    trust.apply(2, true); // Subsequent decisions use historical evidence only.

    let now = || chrono::Utc::now().timestamp();
    let pending = plan("pending", &manifest, now());
    let approved = plan("approved", &manifest, now());
    let probe = plan("probe", &manifest, now());
    let approve = |p: &Value| json!({"plan_digest": p["plan_digest"], "revision": 0});
    api(&app, "", Some(&pending), StatusCode::CREATED).await;
    api(&app, "", Some(&approved), StatusCode::CREATED).await;
    api(
        &app,
        "/approved/approve",
        Some(&approve(&approved)),
        StatusCode::OK,
    )
    .await;
    let catalog = ArtifactCatalog::Store(Box::new(app.js.clone()));
    let job = plans::manifest_of(&approved["job"]);
    let fan = gate::fan(&["PC-a", "pc-A"]);
    let actor = gate::operator_actor();
    let dispatch = || {
        refuse_typed(
            &app.pool,
            &catalog,
            Some(gate::SIGNER),
            &job,
            &fan,
            &actor,
            now,
        )
    };
    assert_eq!(dispatch().await, DeployRefusal::HandlerUnavailable);

    let mut unsigned = original.clone();
    unsigned
        .metadata
        .insert(RECORD.into(), serde_json::to_string(&p).unwrap());
    let mut corrupt = original.clone();
    let mut bad_record: Value = serde_json::from_str(&original.metadata[RECORD]).unwrap();
    bad_record["signed"]["manifest_sha256"] = json!(ArtifactSha256::of(b"corrupt"));
    corrupt
        .metadata
        .insert(RECORD.into(), bad_record.to_string());
    for (info, reason) in [
        (&changed, PlanArtifactAdmissionError::ManifestMismatch),
        (
            &corrupt,
            PlanArtifactAdmissionError::InconsistentSignedRecord,
        ),
        (&unsigned, PlanArtifactAdmissionError::Unsigned),
    ] {
        replace_info(&app, info).await;
        let registration = api(&app, "", Some(&probe), StatusCode::UNPROCESSABLE_ENTITY).await;
        let approval = api(
            &app,
            "/pending/approve",
            Some(&approve(&pending)),
            StatusCode::CONFLICT,
        )
        .await;
        let reason = reason.to_string();
        for body in [registration, approval] {
            assert!(std::str::from_utf8(&body).unwrap().contains(&reason));
        }
        assert!(
            matches!(dispatch().await, DeployRefusal::ArtifactBinding(message) if message.contains(&reason))
        );
    }
    // The changed evidence was a valid publication, not merely junk.
    replace_info(&app, &changed).await;
    api(
        &app,
        "",
        Some(&plan("alternate", alternate, now())),
        StatusCode::CREATED,
    )
    .await;
    replace_info(&app, &unsigned).await;
    let response = signed::get(&app, &p, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .as_ref(),
        plans::ARTIFACT_BYTES
    );
    let historical: Value =
        serde_json::from_slice(&api(&app, "/approved", None, StatusCode::OK).await).unwrap();
    assert_eq!(historical["state"], "approved");
    assert_eq!(historical["revision"], 1);
    assert_eq!(historical["plan_digest"], approved["plan_digest"]);
    let listed: Vec<Value> =
        serde_json::from_slice(&api(&app, "", None, StatusCode::OK).await).unwrap();
    assert!(listed.contains(&historical));

    app.js
        .delete_object_store(OBJECT_APP_PACKAGES)
        .await
        .unwrap();
    api(&app, "", Some(&probe), StatusCode::SERVICE_UNAVAILABLE).await;
    api(
        &app,
        "/pending/approve",
        Some(&approve(&pending)),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert!(matches!(
        dispatch().await,
        DeployRefusal::ArtifactStoreUnavailable(_)
    ));
    let revoked: Value = serde_json::from_slice(
        &api(&app, "/approved/revoke", Some(&json!({})), StatusCode::OK).await,
    )
    .unwrap();
    assert_eq!(revoked["state"], "revoked");
    assert_eq!(revoked["content"], historical["content"]);
    let applications: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy_plan_applications")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(applications, 0);
    let pending: Value =
        serde_json::from_slice(&api(&app, "/pending", None, StatusCode::OK).await).unwrap();
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["revision"], 0);
}

#[tokio::test]
#[ignore = "requires disposable nats-server"]
async fn legacy_unsigned_plans_remain_readable_and_revocable() {
    let app = fixture::app().await;
    plans::seed_agents(&app.pool).await;
    gate::all_report(&app.pool, gate::supporting()).await;
    let artifact = plans::artifact();
    publish_bytes(
        &app.js,
        &Publication {
            identity: artifact.identity,
            integrity: artifact.integrity,
            signed: None,
        },
        plans::ARTIFACT_BYTES,
    )
    .await
    .unwrap();

    let catalog = ArtifactCatalog::Store(Box::new(app.js.clone()));
    let now = chrono::Utc::now().timestamp();
    let fan = gate::fan(&["PC-a", "pc-A"]);
    let actor = gate::operator_actor();
    let unsigned = PlanArtifactAdmissionError::Unsigned.to_string();
    for (state, approver) in [("pending", None), ("approved", Some("bob"))] {
        let id = format!("legacy-{state}");
        let content = plans::content(&id, &["PC-a", "pc-A"], now);
        let digest = content.digest();
        let job = plans::job_json(Some((&id, &digest)));
        let expected_content = serde_json::to_value(&content).unwrap();
        let revision = i64::from(approver.is_some());

        // The previous API allowed these rows without signed publication evidence.
        sqlx::query(
            "INSERT INTO deploy_plans (plan_id, record_version, plan_digest, content, job_manifest, \
             job_id, role, not_before, expires_at, state, revision, created_by, created_at, approved_by, approved_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'alice', ?, ?, ?)",
        )
        .bind(&id)
        .bind(i64::from(content.record_version))
        .bind(String::from(digest))
        .bind(String::from_utf8(canonical_json(&expected_content)).unwrap())
        .bind(job.to_string())
        .bind(&content.job_id)
        .bind(content.role.as_str())
        .bind(content.not_before)
        .bind(content.expires_at)
        .bind(state)
        .bind(revision)
        .bind(now)
        .bind(approver)
        .bind(approver.map(|_| now))
        .execute(&app.pool)
        .await
        .unwrap();

        let path = format!("/{id}");
        let view: Value =
            serde_json::from_slice(&api(&app, &path, None, StatusCode::OK).await).unwrap();
        assert_eq!(view["state"], state);
        assert_eq!(view["revision"], revision);
        assert_eq!(view["content"], expected_content);
        assert_eq!(view["plan_digest"], json!(digest));
        let listed: Vec<Value> =
            serde_json::from_slice(&api(&app, "", None, StatusCode::OK).await).unwrap();
        assert!(listed.contains(&view));

        let approval = api(
            &app,
            &format!("{path}/approve"),
            Some(&json!({"plan_digest": digest, "revision": revision})),
            StatusCode::CONFLICT,
        )
        .await;
        let approval = std::str::from_utf8(&approval).unwrap();
        let refusal = refuse_typed(
            &app.pool,
            &catalog,
            Some(gate::SIGNER),
            &plans::manifest_of(&job),
            &fan,
            &actor,
            || now,
        )
        .await;
        assert_eq!(status_of(&refusal), StatusCode::UNPROCESSABLE_ENTITY);
        if approver.is_some() {
            assert!(approval.contains("already approved"), "{approval}");
            assert!(
                matches!(refusal, DeployRefusal::ArtifactBinding(message) if message.contains(&unsigned))
            );
        } else {
            assert!(approval.contains(&unsigned), "{approval}");
            assert_eq!(refusal, DeployRefusal::NotApproved);
        }
        let unchanged: Value =
            serde_json::from_slice(&api(&app, &path, None, StatusCode::OK).await).unwrap();
        assert_eq!(unchanged, view);

        let revoked: Value = serde_json::from_slice(
            &api(
                &app,
                &format!("{path}/revoke"),
                Some(&json!({})),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        assert_eq!(revoked["state"], "revoked");
        assert_eq!(revoked["revision"], revision + 1);
        assert_eq!(revoked["content"], view["content"]);
        assert_eq!(revoked["plan_digest"], view["plan_digest"]);
        let listed: Vec<Value> =
            serde_json::from_slice(&api(&app, "", None, StatusCode::OK).await).unwrap();
        assert!(listed.contains(&revoked));
    }
}
