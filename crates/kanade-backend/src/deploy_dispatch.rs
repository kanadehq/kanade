//! Dedicated admin CLI deployment boundary and durable JetStream outbox.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use kanade_shared::{
    artifact::ArtifactSha256,
    deploy_evidence::{ApprovalFacts, DeployEvidence, ExistingObservation},
    deploy_identity::{self, Domain},
    deploy_plan::{
        self, CapabilityEvidence, DeployRefusal, DispatchActor, GateInput, PlanRecord,
        RequestedScope, TargetFacts,
    },
    deployment_artifacts::{BUCKET, delivered, read_info},
    manifest::Manifest,
    signing::{self, SigHeaders},
    subject,
    typed_operation::ExpectedArtifact,
    wire::{Heartbeat, TypedCommand, TypedCommandRequest},
};
use serde::Deserialize;
use sqlx::{Connection, Row, SqliteConnection, SqlitePool};
use tokio::sync::Notify;

use crate::{
    api::{
        AppState,
        deploy_plans::{self, ArtifactCatalog, ConsumeError},
    },
    audit::Caller,
    deploy_gate::status_of,
    deploy_results::DispatchView,
};

const ENABLE: &str = "KANADE_TYPED_DEPLOY_DISPATCH";
const AGENT_KEYS: &str = "KANADE_TYPED_DEPLOY_AGENT_KEYS";
static WAKE: Notify = Notify::const_new();

type ApiError = (StatusCode, String);
type PublicKey = [u8; 32];

#[derive(Deserialize)]
#[serde(transparent)]
struct Pins(BTreeMap<String, String>);

impl kanade_shared::strict::StrictSchema for Pins {}

pub(crate) struct Settings {
    keys: BTreeMap<String, PublicKey>,
    signer: String,
}

impl Settings {
    #[cfg(test)]
    pub(crate) fn for_test(pc: &str, key: PublicKey, signer: String) -> Self {
        Self {
            keys: BTreeMap::from([(pc.into(), key)]),
            signer,
        }
    }

    pub(crate) fn from_env(
        signer: Option<String>,
        delivery: bool,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        match std::env::var(ENABLE).as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("" | "disabled") => return Ok(None),
            Ok("enabled") => {}
            _ => bail!("{ENABLE} must be enabled or disabled"),
        }
        if std::env::var(crate::auth::ENV_DISABLE).is_ok() {
            bail!(
                "{ENABLE}=enabled requires HTTP authentication (unset {})",
                crate::auth::ENV_DISABLE
            );
        }
        let signer = signer
            .ok_or_else(|| anyhow!("{ENABLE}=enabled requires a usable Backend command signer"))?;
        if !delivery {
            bail!("{ENABLE}=enabled requires configured deployment artifact delivery");
        }
        let path = std::env::var_os(AGENT_KEYS)
            .ok_or_else(|| anyhow!("{ENABLE}=enabled requires {AGENT_KEYS}"))?;
        let bytes = std::fs::read(path).map_err(|_| anyhow!("cannot read {AGENT_KEYS}"))?;
        let Pins(raw) = kanade_shared::strict::from_json_slice(&bytes)
            .map_err(|_| anyhow!("{AGENT_KEYS} must be a JSON object of PC IDs to public keys"))?;
        let mut keys = BTreeMap::new();
        let mut distinct = BTreeSet::new();
        for (pc, value) in raw {
            let key = deploy_identity::decode_public_key(&value)
                .ok_or_else(|| anyhow!("{AGENT_KEYS} contains an invalid public key"))?;
            if subject::validate_pc_id(&pc).is_err() || !distinct.insert(key) {
                bail!("{AGENT_KEYS} requires valid PC IDs and distinct public keys");
            }
            keys.insert(pc, key);
        }
        if keys.is_empty() {
            bail!("{AGENT_KEYS} contains no PC public keys");
        }
        Ok(Some(Arc::new(Self { keys, signer })))
    }

    pub(crate) fn capability_report_key(
        &self,
        hb: &Heartbeat,
        msg: &async_nats::Message,
        now: i64,
    ) -> Option<PublicKey> {
        let key = self.keys.get(&hb.pc_id)?;
        let at = hb.at.timestamp();
        if msg.subject.as_str() != subject::heartbeat(&hb.pc_id)
            || at > now
            || now.saturating_sub(at) > deploy_plan::MAX_CAPABILITY_EVIDENCE_AGE_SECS
        {
            return None;
        }
        if let Some(signature) = msg
            .headers
            .as_ref()
            .and_then(|h| h.get(deploy_identity::HEADER))
        {
            return deploy_identity::verify(
                key,
                Domain::Heartbeat,
                &msg.payload,
                signature.as_str(),
            )
            .then_some(*key);
        }
        // An Agent that lost its identity can explicitly withdraw, but cannot
        // advertise (or refresh) a handler. Missing fields in pings aren't vetoes.
        hb.deploy_capabilities
            .as_ref()
            .filter(|c| c.handlers.is_empty())?;
        Some(*key)
    }
}

pub(crate) async fn record_capability(
    conn: &mut SqliteConnection,
    hb: &Heartbeat,
    key: &PublicKey,
    seen_at: i64,
) -> anyhow::Result<()> {
    // A withdrawal can arrive after a clock rollback. Accept the veto without
    // lowering the watermark, so replaying the prior advertisement cannot undo it.
    let withdrawn = capability_withdrawn(hb);
    sqlx::query("INSERT INTO deploy_capability_reports (pc_id, report_at, seen_at, public_key, heartbeat) VALUES (?, ?, ?, ?, ?) \
                 ON CONFLICT(pc_id) DO UPDATE SET report_at = CASE \
                     WHEN excluded.public_key = deploy_capability_reports.public_key \
                     THEN MAX(excluded.report_at, deploy_capability_reports.report_at) \
                     ELSE excluded.report_at END, \
                 seen_at = excluded.seen_at, public_key = excluded.public_key, heartbeat = excluded.heartbeat \
                 WHERE excluded.public_key <> deploy_capability_reports.public_key \
                 OR excluded.report_at > deploy_capability_reports.report_at \
                 OR (? AND json_array_length(deploy_capability_reports.heartbeat, '$.deploy_capabilities.handlers') > 0)")
        .bind(&hb.pc_id).bind(hb.at.timestamp_millis()).bind(seen_at).bind(key.as_slice())
        .bind(serde_json::to_string(hb)?).bind(withdrawn).execute(conn).await?;
    Ok(())
}

pub(crate) fn capability_withdrawn(hb: &Heartbeat) -> bool {
    hb.deploy_capabilities
        .as_ref()
        .is_none_or(|c| c.handlers.is_empty())
}

async fn facts(
    conn: &mut SqliteConnection,
    settings: &Settings,
    pcs: &[String],
) -> Result<Vec<TargetFacts>, ApiError> {
    let mut targets = Vec::with_capacity(pcs.len());
    for pc in pcs {
        let row = sqlx::query("SELECT a.agent_version, a.os_family, a.agent_arch, c.heartbeat, c.report_at, c.seen_at, c.public_key \
                   FROM agents a LEFT JOIN deploy_capability_reports c USING(pc_id) WHERE a.pc_id = ?")
            .bind(pc).fetch_optional(&mut *conn).await.map_err(deploy_plans::db_error)?;
        let Some(row) = row else { continue };
        let mut evidence = CapabilityEvidence::default();
        if let Some(key) = settings.keys.get(pc)
            && row.get::<Option<Vec<u8>>, _>("public_key").as_deref() == Some(key.as_slice())
            && let Some(raw) = row.get::<Option<String>, _>("heartbeat")
            && let Ok(mut hb) = serde_json::from_str::<Heartbeat>(&raw)
        {
            // Only the typed-key list from this authenticated heartbeat is
            // evidence for dispatch. Older agents reported shell trust only.
            let keys = hb
                .deploy_capabilities
                .as_mut()
                .and_then(|caps| caps.typed_command_keys.take());
            evidence = CapabilityEvidence {
                capabilities: hb.deploy_capabilities,
                agent_version: Some(hb.agent_version),
                protocols: hb.command_protocols,
                keys,
                os_family: hb.os_family,
                agent_arch: hb.agent_arch,
                reported_at_ms: row.get("report_at"),
                received_at: row.get("seen_at"),
            };
        }
        targets.push(TargetFacts {
            pc_id: pc.clone(),
            registered: true,
            current_agent_version: row.get("agent_version"),
            current_os_family: row.get("os_family"),
            current_agent_arch: row.get("agent_arch"),
            evidence,
        });
    }
    Ok(targets)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DispatchRequest {
    plan_digest: ArtifactSha256,
    revision: i64,
    targets: Vec<String>,
    // The approved job binds this by digest; it cannot change the plan.
    adoption: Option<ExistingObservation>,
}

fn refused(r: DeployRefusal) -> ApiError {
    (status_of(&r), r.to_string())
}

fn conflict() -> ApiError {
    (
        StatusCode::CONFLICT,
        "the request does not match the approved plan digest or revision".into(),
    )
}

fn unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "deployment artifact is not ready; retry with the same plan".into(),
    )
}

async fn generation(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>, ApiError> {
    sqlx::query_scalar(
        "SELECT nuid FROM deployment_artifacts WHERE object_key = ? AND state = 'ready'",
    )
    .bind(key)
    .fetch_optional(conn)
    .await
    .map_err(deploy_plans::db_error)
}

async fn prior(
    conn: &mut SqliteConnection,
    plan: &PlanRecord,
    req: &DispatchRequest,
    scope: &RequestedScope,
) -> Result<bool, ApiError> {
    let revision = sqlx::query_scalar::<_, i64>(
        "SELECT approval_revision FROM deploy_dispatches WHERE plan_id = ?",
    )
    .bind(&plan.content.plan_id)
    .fetch_optional(conn)
    .await
    .map_err(deploy_plans::db_error)?;
    if plan.stored_digest != req.plan_digest || revision.is_some_and(|r| r != req.revision) {
        return Err(conflict());
    }
    if revision.is_some() && plan.content.targets != scope.pcs {
        return Err(refused(DeployRefusal::TargetMismatch(
            "the requested PC set differs from the original dispatch".into(),
        )));
    }
    Ok(revision.is_some())
}

fn read_job(row: &deploy_plans::Row_) -> Result<Manifest, ApiError> {
    kanade_shared::strict::from_json_slice(row.job_manifest.as_bytes()).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored deploy job is unreadable".into(),
        )
    })
}

fn check_adoption(job: &Manifest, req: &DispatchRequest) -> Result<(), ApiError> {
    let expected = match job.execute.typed().map(|t| &t.operation) {
        Some(kanade_shared::typed_operation::TypedOperation::DeployCli(spec)) => {
            spec.adoption_observation_sha256
        }
        _ => None,
    };
    if req.adoption.as_ref().map(ExistingObservation::digest) != expected {
        return Err(refused(DeployRefusal::JobMismatch(
            "the adoption observation does not match the approved job".into(),
        )));
    }
    Ok(())
}

async fn view(
    pool: &SqlitePool,
    plan_id: &str,
) -> Result<(StatusCode, Json<DispatchView>), ApiError> {
    let view = crate::deploy_results::by_plan(pool, plan_id, Utc::now().timestamp())
        .await
        .map_err(deploy_plans::db_error)?
        .ok_or_else(conflict)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

pub(crate) async fn dispatch(
    State(state): State<AppState>,
    Path(plan_id): Path<String>,
    caller: Caller,
    Json(req): Json<DispatchRequest>,
) -> Result<(StatusCode, Json<DispatchView>), ApiError> {
    let catalog = ArtifactCatalog::Store(Box::new(state.jetstream.clone()));
    dispatch_with(&state, plan_id, caller, req, &catalog, Utc::now).await
}

pub(crate) async fn dispatch_with(
    state: &AppState,
    plan_id: String,
    caller: Caller,
    req: DispatchRequest,
    catalog: &ArtifactCatalog,
    clock: impl Fn() -> DateTime<Utc>,
) -> Result<(StatusCode, Json<DispatchView>), ApiError> {
    let principal = caller
        .principal()
        .filter(|p| p.operator && p.exec_feature)
        .ok_or_else(|| refused(DeployRefusal::NotAuthorized))?;
    let who = principal.subject.clone();
    let actor = DispatchActor::Operator(principal);
    let pcs = deploy_plan::PlanContent::normalize_targets(&req.targets)
        .map_err(|e| refused(DeployRefusal::TargetMismatch(e)))?;
    let scope = RequestedScope {
        pcs,
        ..Default::default()
    };
    let settings = state
        .typed_dispatch
        .as_deref()
        .ok_or_else(|| refused(DeployRefusal::HandlerUnavailable))?;
    let mut conn = state.pool.acquire().await.map_err(deploy_plans::db_error)?;
    let (plan, row) = deploy_plans::load_full_on(&mut conn, &plan_id)
        .await
        .map_err(deploy_plans::load_error)?;
    let job = read_job(&row)?;
    check_adoption(&job, &req)?;
    if prior(&mut conn, &plan, &req, &scope).await? {
        drop(conn);
        return view(&state.pool, &plan_id).await;
    }
    if row.revision != req.revision {
        return Err(conflict());
    }
    let now = clock().timestamp();
    let current = facts(&mut conn, settings, &scope.pcs).await?;
    let input = GateInput {
        manifest: &job,
        plan: Some(&plan),
        actor: &actor,
        scope: &scope,
        targets: &current,
        signer: Some(&settings.signer),
        now,
    };
    if let Err(error) = deploy_plan::dispatch_admin_cli(&input, Ok(()), true) {
        // A concurrent request can commit between the initial lookup and the
        // mutable preflight reads. Its dispatch takes precedence over refusal.
        if prior(&mut conn, &plan, &req, &scope).await? {
            drop(conn);
            return view(&state.pool, &plan_id).await;
        }
        return Err(refused(error));
    }
    let artifact = &plan.content.artifact;
    let key = artifact
        .identity
        .app_package_key()
        .map_err(|_| unavailable())?;
    let nuid = generation(&mut conn, &key).await?;
    drop(conn);

    // Admission and inspection can wait on JetStream; neither runs under a DB write lock.
    let remaining = plan.content.expires_at.saturating_sub(input.now);
    let readiness = async {
        deploy_plans::admit_within_validity(
            catalog,
            artifact,
            StatusCode::UNPROCESSABLE_ENTITY,
            remaining,
        )
        .await
        .map_err(|(status, message)| {
            if status == StatusCode::SERVICE_UNAVAILABLE {
                unavailable()
            } else {
                (status, message)
            }
        })?;
        let nuid = nuid.ok_or_else(unavailable)?;
        let info = tokio::time::timeout(Duration::from_secs(5), read_info(&state.nats, &key))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .ok_or_else(unavailable)?;
        let record = delivered(&info, &key).map_err(|_| unavailable())?;
        if info.nuid != nuid
            || record.identity != artifact.identity
            || record.integrity != artifact.integrity
            || record.signed.manifest_sha256 != artifact.manifest_sha256
        {
            return Err(unavailable());
        }
        // The committed admission verified the signature over these exact bytes;
        // the delivery digest above binds the manifest to that publication.
        #[derive(Deserialize)]
        struct PackageId<'a> {
            #[serde(borrow)]
            package_id: std::borrow::Cow<'a, str>,
        }
        let claims: PackageId<'_> =
            serde_json::from_str(&record.signed.manifest).map_err(|_| unavailable())?;
        if claims.package_id != plan.content.operation.package_id() {
            return Err(refused(DeployRefusal::JobMismatch(
                "the approved job package_id differs from the signed manifest".into(),
            )));
        }
        let remaining = plan.content.expires_at.saturating_sub(clock().timestamp());
        tokio::time::timeout(Duration::from_secs(remaining.max(0) as u64), async {
            let store = state
                .jetstream
                .get_object_store(BUCKET)
                .await
                .map_err(|_| unavailable())?;
            let mut object = store.get(&key).await.map_err(|_| unavailable())?;
            if object.info().nuid != nuid {
                return Err(unavailable());
            }
            crate::api::app_artifacts::verify(&mut object, &artifact.integrity)
                .await
                .map_err(|_| unavailable())
        })
        .await
        .map_err(|_| unavailable())??;
        Ok(nuid)
    }
    .await;

    let exec_id = uuid::Uuid::new_v4().to_string();
    let sign_at = clock();
    let expiry = DateTime::from_timestamp(plan.content.expires_at, 0).ok_or_else(conflict)?;
    let prepared = readiness
        .as_ref()
        .ok()
        .filter(|_| sign_at < expiry)
        .map(|_| {
            let approval_revision = u64::try_from(req.revision).map_err(|_| conflict())?;
            let evidence = DeployEvidence {
                plan: plan.content.clone(),
                job: serde_json::to_value(&job).map_err(|_| conflict())?,
                approval: ApprovalFacts {
                    approved_by: plan.approved_by.clone().ok_or_else(conflict)?,
                    revision: approval_revision,
                },
                adoption: req.adoption.clone(),
                result_key: None,
            };
            let mut rows = Vec::with_capacity(scope.pcs.len());
            for pc in &scope.pcs {
                let result_key = settings.keys[pc];
                let evidence = DeployEvidence {
                    result_key: Some(result_key),
                    ..evidence.clone()
                };
                let request_id = uuid::Uuid::new_v4().to_string();
                let command = TypedCommand::from_manifest(
                    &job,
                    TypedCommandRequest {
                        request_id: request_id.clone(),
                        exec_id: Some(exec_id.clone()),
                        deadline_at: Some(expiry),
                        job_manifest_digest: plan.content.job_manifest_digest,
                        expected: ExpectedArtifact {
                            identity: &artifact.identity,
                            integrity: &artifact.integrity,
                            manifest_sha256: &artifact.manifest_sha256,
                        },
                    },
                )
                .and_then(|cmd| cmd.with_evidence(evidence))
                .map_err(|_| {
                    refused(DeployRefusal::JobMismatch(
                        "cannot build the approved typed job".into(),
                    ))
                })?;
                let (body, headers) = state
                    .commands
                    .sign_deployment(pc, expiry, command, sign_at)
                    .map_err(|_| {
                        refused(DeployRefusal::JobMismatch(
                            "cannot sign the approved typed job".into(),
                        ))
                    })?;
                let headers = serde_json::to_string(&[
                    headers.sig_b64,
                    headers.kid,
                    headers.alg,
                    headers.at_ms,
                ])
                .map_err(|_| conflict())?;
                rows.push((pc, request_id, body, headers, result_key));
            }
            Ok::<_, ApiError>(rows)
        })
        .transpose();

    let mut writer = crate::shutdown::deployment_writer(&state.pool)
        .await
        .map_err(deploy_plans::db_error)?;
    let mut tx = writer
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(deploy_plans::db_error)?;
    let (latest, row) = deploy_plans::load_full_on(&mut tx, &plan_id)
        .await
        .map_err(deploy_plans::load_error)?;
    if prior(&mut tx, &latest, &req, &scope).await? {
        tx.rollback().await.map_err(deploy_plans::db_error)?;
        drop(writer);
        return view(&state.pool, &plan_id).await;
    }
    let current = facts(&mut tx, settings, &scope.pcs).await?;
    let now = clock().timestamp();
    let latest_input = GateInput {
        plan: Some(&latest),
        targets: &current,
        now,
        ..input
    };
    // Run the shared gate on current approval and authenticated evidence before propagating a store failure.
    deploy_plan::dispatch_admin_cli(&latest_input, Ok(()), true).map_err(refused)?;
    if row.revision != req.revision {
        return Err(conflict());
    }
    let nuid = readiness?;
    if generation(&mut tx, &key).await?.as_deref() != Some(&nuid) {
        return Err(unavailable());
    }
    let prepared = prepared?.ok_or_else(|| refused(DeployRefusal::Expired))?;
    deploy_plans::consume_plan_on(
        &mut tx,
        &plan_id,
        &req.plan_digest,
        req.revision,
        &exec_id,
        now,
    )
    .await
    .map_err(|e| match e {
        ConsumeError::NotConsumable | ConsumeError::Replay => conflict(),
        ConsumeError::Storage => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot consume deployment plan".into(),
        ),
    })?;
    sqlx::query("INSERT INTO deploy_dispatches (plan_id, exec_id, approval_revision, signer, initiated_by, created_at, deadline) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(&plan_id).bind(&exec_id).bind(req.revision).bind(&settings.signer).bind(&who).bind(now).bind(expiry.timestamp())
        .execute(&mut *tx).await.map_err(deploy_plans::db_error)?;
    for (pc, request_id, body, headers, result_key) in prepared {
        sqlx::query("INSERT INTO deploy_dispatch_targets (plan_id, pc_id, request_id, subject, body, headers, result_key) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(&plan_id).bind(pc).bind(request_id).bind(subject::commands_pc(pc)).bind(body).bind(headers)
            .bind(result_key.as_slice()).execute(&mut *tx).await.map_err(deploy_plans::db_error)?;
    }
    // The writer lock stabilizes the facts, but inserting the outbox can
    // take the plan or capability reports past their validity windows.
    deploy_plan::dispatch_admin_cli(
        &GateInput {
            now: clock().timestamp(),
            ..latest_input
        },
        Ok(()),
        true,
    )
    .map_err(refused)?;
    tx.commit().await.map_err(deploy_plans::db_error)?;
    drop(writer);
    wake();
    crate::audit::record(
        &state.nats, &who, "deploy_plan.dispatch", Some(&plan_id), Some(&caller),
        serde_json::json!({"exec_id": exec_id, "plan_digest": req.plan_digest, "targets": scope.pcs}),
    ).await;
    view(&state.pool, &plan_id).await
}

pub(crate) fn wake() {
    WAKE.notify_one();
}

pub(crate) async fn run(state: AppState) {
    let signer = state.typed_dispatch.as_ref().map(|s| s.signer.as_str());
    loop {
        if pump(&state.pool, &state.nats, &state.nats_url, signer)
            .await
            .is_err()
        {
            tracing::warn!("typed deployment outbox pass failed; retrying");
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            _ = WAKE.notified() => {},
        }
    }
}

async fn pump(
    pool: &SqlitePool,
    nats: &async_nats::Client,
    nats_url: &str,
    signer: Option<&str>,
) -> anyhow::Result<()> {
    let now = Utc::now().timestamp();
    const ENDED: &str = "published_at IS NULL AND delivery_ended IS NULL \
        AND plan_id IN (SELECT plan_id FROM deploy_dispatches \
        WHERE deadline <= ? OR (? IS NOT NULL AND signer <> ?))";
    let any_ended: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM deploy_dispatch_targets WHERE {ENDED})"
    )))
    .bind(now)
    .bind(signer)
    .bind(signer)
    .fetch_one(pool)
    .await?;
    if any_ended {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE deploy_dispatch_targets SET delivery_ended = 'delivery_unconfirmed' WHERE {ENDED}"
        )))
        .bind(now).bind(signer).bind(signer).execute(pool).await?;
    }

    // Core kill is deliberately best effort. Flushing means it reached the broker,
    // not that a subscriber saw it or that a running installer was interrupted.
    let kills: Vec<String> = sqlx::query_scalar("SELECT exec_id FROM deploy_dispatches WHERE revoked_at IS NOT NULL AND kill_sent_at IS NULL LIMIT 32")
        .fetch_all(pool).await?;
    for exec_id in kills {
        if tokio::time::timeout(Duration::from_secs(2), async {
            nats.publish(subject::kill(&exec_id), bytes::Bytes::new())
                .await?;
            nats.flush().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .is_ok_and(|res| res.is_ok())
        {
            sqlx::query("UPDATE deploy_dispatches SET kill_sent_at = ? WHERE exec_id = ?")
                .bind(Utc::now().timestamp())
                .bind(exec_id)
                .execute(pool)
                .await?;
        }
    }
    let Some(signer) = signer else { return Ok(()) };
    let candidates = pending_publications(pool, now, signer).await?;
    if candidates.is_empty() {
        return Ok(());
    }

    // Don't let an offline driver's reconnect buffer send a command after the
    // outbox has stopped trying. Connect outside any SQLite transaction.
    let link = tokio::time::timeout(
        Duration::from_secs(3),
        kanade_shared::nats_client::connect_once(
            kanade_shared::nats_client::NatsRole::Backend,
            nats_url,
        ),
    )
    .await??;
    let js = async_nats::jetstream::new(link);
    for request_id in candidates {
        publish_one(pool, &js, signer, &request_id).await?;
    }
    Ok(())
}

async fn pending_publications(
    pool: &SqlitePool,
    now: i64,
    signer: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // A report proves the Agent saw the command, not that the Backend got a PubAck.
    sqlx::query_scalar("SELECT t.request_id FROM deploy_dispatch_targets t JOIN deploy_dispatches d USING(plan_id) \
        WHERE t.published_at IS NULL AND t.delivery_ended IS NULL \
        AND d.revoked_at IS NULL AND d.deadline > ? AND d.signer = ? \
        AND (t.attempted_at IS NULL OR t.attempted_at <= ? - 2) ORDER BY t.attempted_at, t.request_id LIMIT 32")
        .bind(now).bind(signer).bind(now).fetch_all(pool).await
}

async fn publish_one(
    pool: &SqlitePool,
    js: &async_nats::jetstream::Context,
    signer: &str,
    request_id: &str,
) -> anyhow::Result<()> {
    // Committing the attempt orders it against revoke. The network call may
    // already be in flight when a subsequent revocation commits.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let now = Utc::now().timestamp();
    let row = sqlx::query("UPDATE deploy_dispatch_targets SET attempted_at = ? WHERE request_id = ? \
        AND published_at IS NULL AND delivery_ended IS NULL \
        AND plan_id IN (SELECT d.plan_id FROM deploy_dispatches d JOIN deploy_plans p USING(plan_id) \
        WHERE d.revoked_at IS NULL AND d.signer = ? AND d.deadline > ? \
        AND p.state = 'approved' AND p.expires_at > ? AND p.not_before <= ?) \
        RETURNING subject, body, headers, (SELECT deadline FROM deploy_dispatches d WHERE d.plan_id = deploy_dispatch_targets.plan_id) AS deadline")
        .bind(now).bind(request_id).bind(signer).bind(now).bind(now).bind(now).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    let Some(row) = row else { return Ok(()) };
    let [sig_b64, kid, alg, at_ms]: [Option<String>; 4] = serde_json::from_str(row.get("headers"))
        .map_err(|_| anyhow!("invalid stored deployment headers"))?;
    let h = SigHeaders {
        sig_b64,
        kid,
        alg,
        at_ms,
    };
    let mut headers = async_nats::HeaderMap::new();
    for (name, value) in [
        (signing::SIG, h.sig_b64),
        (signing::SIG_KID, h.kid),
        (signing::SIG_ALG, h.alg),
        (signing::SIG_AT, h.at_ms),
    ] {
        headers.insert(
            name,
            value.ok_or_else(|| anyhow!("missing stored deployment header"))?,
        );
    }
    headers.insert("Nats-Msg-Id", request_id);
    headers.insert("Nats-Expected-Stream", kanade_shared::kv::STREAM_EXEC);
    let subject: String = row.get("subject");
    let body: Vec<u8> = row.get("body");
    let deadline: i64 = row.get("deadline");
    let budget = deadline
        .saturating_mul(1000)
        .saturating_sub(Utc::now().timestamp_millis());
    if budget <= 0 {
        return Ok(());
    }
    let sent = tokio::time::timeout(Duration::from_millis(budget.min(3000) as u64), async {
        js.publish_with_headers(subject, headers, body.into())
            .await?
            .await
    })
    .await;
    if sent.is_ok_and(|result| result.is_ok_and(|ack| ack.stream == kanade_shared::kv::STREAM_EXEC))
    {
        sqlx::query("UPDATE deploy_dispatch_targets SET published_at = COALESCE(published_at, ?) WHERE request_id = ?")
            .bind(Utc::now().timestamp()).bind(request_id).execute(pool).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::deploy_plans::test_support as plans;

    #[tokio::test]
    async fn withdrawn_evidence_cannot_be_replaced_or_refreshed_by_replay() {
        let pool = plans::pool().await;
        let mut conn = pool.acquire().await.unwrap();
        let now = Utc::now();
        let key = kanade_shared::signing::generate_keypair().unwrap();
        let public = key.verifying_key().to_bytes();
        let settings = Settings {
            keys: BTreeMap::from([("PC-a".into(), public)]),
            signer: "backend:signer".into(),
        };
        let beat: Heartbeat = serde_json::from_value(serde_json::json!({
            "pc_id": "PC-a", "at": now - chrono::Duration::seconds(1), "agent_version": "1.0.0",
            "deploy_capabilities": crate::deploy_gate::tests::supporting()
        }))
        .unwrap();
        let body = serde_json::to_vec(&beat).unwrap();
        let mut hdr = async_nats::HeaderMap::new();
        hdr.insert(
            deploy_identity::HEADER,
            deploy_identity::sign(&key, Domain::Heartbeat, &body),
        );
        let mut msg = async_nats::Message {
            subject: subject::heartbeat("PC-a").into(),
            reply: None,
            payload: body.into(),
            headers: Some(hdr),
            status: None,
            description: None,
            length: 0,
        };
        assert_eq!(
            settings.capability_report_key(&beat, &msg, now.timestamp()),
            Some(public)
        );
        msg.subject = subject::heartbeat("pc-A").into();
        assert_eq!(
            settings.capability_report_key(&beat, &msg, now.timestamp()),
            None
        );
        msg.subject = subject::heartbeat("PC-a").into();
        msg.headers = None;
        assert_eq!(
            settings.capability_report_key(&beat, &msg, now.timestamp()),
            None
        );
        crate::projector::heartbeat::upsert_baseline(&mut *conn, &beat)
            .await
            .unwrap();
        record_capability(&mut conn, &beat, &public, now.timestamp() - 1)
            .await
            .unwrap();
        let mut advertised = beat.clone();
        advertised.at = now;
        record_capability(&mut conn, &advertised, &public, now.timestamp())
            .await
            .unwrap();
        let mut withdrew = advertised.clone();
        withdrew.deploy_capabilities = None;
        msg.payload = serde_json::to_vec(&withdrew).unwrap().into();
        assert_eq!(
            settings.capability_report_key(&withdrew, &msg, now.timestamp()),
            None
        );
        record_capability(&mut conn, &withdrew, &public, now.timestamp())
            .await
            .unwrap();
        record_capability(&mut conn, &beat, &public, now.timestamp() + 1)
            .await
            .unwrap();
        record_capability(&mut conn, &withdrew, &public, now.timestamp() + 2)
            .await
            .unwrap();
        record_capability(&mut conn, &advertised, &public, now.timestamp() + 3)
            .await
            .unwrap();
        let target = ["PC-a".into()];
        let after = facts(&mut conn, &settings, &target).await.unwrap();
        assert!(after[0].evidence.capabilities.is_none());
        assert_eq!(after[0].evidence.received_at, Some(now.timestamp()));

        // At a new report time, reverse the order and use an explicit empty report.
        withdrew.at += chrono::Duration::milliseconds(1);
        advertised.at = withdrew.at;
        withdrew.deploy_capabilities =
            Some(kanade_shared::wire::DeployCapabilities::from_handlers(&[]));
        record_capability(&mut conn, &withdrew, &public, now.timestamp())
            .await
            .unwrap();
        record_capability(&mut conn, &advertised, &public, now.timestamp())
            .await
            .unwrap();
        let after = facts(&mut conn, &settings, &target).await.unwrap();
        assert!(
            after[0]
                .evidence
                .capabilities
                .as_ref()
                .unwrap()
                .handlers
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable nats-server on PATH"]
    async fn publish_retry_reuses_committed_bytes_and_stops_on_revoke_expiry_and_rotation() {
        use std::process::Command;

        use futures::StreamExt;

        use crate::api::{deploy_plans::ApprovePlan, test_broker::TestBroker};

        const BODY: &[u8] = b"\x00stored\xffbody\n";
        const SIGNED_HEADERS: [(&str, &str); 4] = [
            (signing::SIG, "stored-signature"),
            (signing::SIG_KID, "signer"),
            (signing::SIG_ALG, "Ed25519"),
            (signing::SIG_AT, "7"),
        ];
        let headers = serde_json::to_string(&SIGNED_HEADERS.map(|(_, value)| value)).unwrap();

        let (nats, _broker, url) =
            TestBroker::start_with_connector(Command::new("nats-server"), async |url| {
                Ok(async_nats::connect(url).await?)
            })
            .await
            .unwrap();
        let js = async_nats::jetstream::new(nats.clone());
        let mut stream = js
            .create_stream(async_nats::jetstream::stream::Config {
                name: kanade_shared::kv::STREAM_EXEC.into(),
                subjects: vec!["commands.>".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        // A core subscriber sees each publish, including the duplicates that
        // JetStream acknowledges without storing their payload and headers.
        let command_subject = subject::commands_pc("PC-a");
        let mut publishes = nats.subscribe(command_subject.clone()).await.unwrap();
        nats.flush().await.unwrap();

        let now = Utc::now().timestamp();
        let db = tempfile::tempdir().unwrap();
        let path = db.path().join("kanade.db");
        let options = crate::shutdown::sqlite_options(path.to_str().unwrap()).unwrap();
        let mut pool = SqlitePool::connect_with(options.clone()).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        plans::seed_agents(&pool).await;
        let catalog = plans::catalog();
        for id in ["retry", "revoke", "expire", "rotate"] {
            let req = plans::create_request(plans::request(id, &["PC-a"], now));
            let plan = deploy_plans::create_plan(&pool, &catalog, "author", &req, now)
                .await
                .unwrap();
            let digest = ArtifactSha256::try_from(plan.plan_digest).unwrap();
            deploy_plans::approve_plan(
                &pool,
                &catalog,
                id,
                "approver",
                &ApprovePlan {
                    plan_digest: digest,
                    revision: 0,
                },
                now,
            )
            .await
            .unwrap();
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            deploy_plans::consume_plan_on(&mut tx, id, &digest, 1, id, now)
                .await
                .unwrap();
            sqlx::query("INSERT INTO deploy_dispatches (plan_id,exec_id,approval_revision,signer,initiated_by,created_at,deadline) VALUES (?,?,1,?,'op',?,?)")
                .bind(id).bind(id).bind(if id == "rotate" { "previous-signer" } else { "signer" })
                .bind(now).bind(if id == "expire" { now } else { now + 60 })
                .execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO deploy_dispatch_targets (plan_id,pc_id,request_id,subject,body,headers,result_key) VALUES (?,'PC-a',?,?,?,?,zeroblob(32))")
                .bind(id).bind(format!("{id}-request")).bind(&command_subject)
                .bind(if id == "retry" { BODY } else { id.as_bytes() })
                .bind(&headers).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
        deploy_plans::revoke_plan(&pool, "revoke", "operator", None, now)
            .await
            .unwrap();
        assert_eq!(stream.info().await.unwrap().state.messages, 0);

        // Fail only the SQLite write after a real PubAck, leaving the broker's
        // message and the committed attempt intact when the pool closes.
        sqlx::query(
            "CREATE TRIGGER interrupt_ack BEFORE UPDATE OF published_at ON deploy_dispatch_targets \
             WHEN NEW.request_id = 'retry-request' \
             BEGIN SELECT RAISE(ABORT, 'interrupted before recording PubAck'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Before the first pass nothing has been sent. Later passes start with
        // a stored message but no local acknowledgement. Exercise each kind of
        // intervening Agent report independently: neither proves a PubAck.
        for (accepted, terminal) in [
            (None, None),
            (Some(now * 1000), None),
            (None, Some(now * 1000)),
        ] {
            pool.close().await;
            drop(pool);
            pool = SqlitePool::connect_with(options.clone().create_if_missing(false))
                .await
                .unwrap();

            let row = sqlx::query(
                "SELECT a.exec_id, t.request_id, t.body, t.headers, t.attempted_at, t.published_at \
                 FROM deploy_dispatch_targets t JOIN deploy_plan_applications a USING(plan_id, pc_id) \
                 WHERE t.plan_id = 'retry'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(row.get::<String, _>("exec_id"), "retry");
            assert_eq!(row.get::<String, _>("request_id"), "retry-request");
            assert_eq!(row.get::<Vec<u8>, _>("body").as_slice(), BODY);
            assert_eq!(row.get::<String, _>("headers"), headers);
            assert_eq!(row.get::<Option<i64>, _>("published_at"), None);
            let retrying = accepted.is_some() || terminal.is_some();
            assert_eq!(
                row.get::<Option<i64>, _>("attempted_at").is_some(),
                retrying
            );

            if retrying {
                sqlx::query(
                    "UPDATE deploy_dispatch_targets SET accepted_at = ?, terminal_at = ? \
                     WHERE request_id = 'retry-request'",
                )
                .bind(accepted)
                .bind(terminal)
                .execute(&pool)
                .await
                .unwrap();
                // Wait out the production retry throttle without changing the
                // persisted attempt time.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            if terminal.is_some() {
                sqlx::query("DROP TRIGGER interrupt_ack")
                    .execute(&pool)
                    .await
                    .unwrap();
            }

            let result = pump(&pool, &nats, &url, Some("signer")).await;
            if terminal.is_none() {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("interrupted before recording PubAck")
                );
            } else {
                result.unwrap();
            }

            let sent = tokio::time::timeout(Duration::from_secs(2), publishes.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sent.payload.as_ref(), BODY);
            let sent_headers = sent.headers.unwrap();
            let state = &stream.info().await.unwrap().state;
            assert_eq!((state.messages, state.last_sequence), (1, 1));
            let stored = stream
                .get_last_raw_message_by_subject(&command_subject)
                .await
                .unwrap();
            assert_eq!(stored.payload.as_ref(), BODY);
            for (name, value) in SIGNED_HEADERS
                .into_iter()
                .chain([("Nats-Msg-Id", "retry-request")])
            {
                assert_eq!(sent_headers.get(name).map(|v| v.as_str()), Some(value));
                assert_eq!(stored.headers.get(name).map(|v| v.as_str()), Some(value));
            }
        }

        let ack: Option<i64> = sqlx::query_scalar(
            "SELECT published_at FROM deploy_dispatch_targets WHERE request_id = 'retry-request'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(ack.is_some());
        let stopped: Vec<(String, String, Option<i64>)> = sqlx::query_as(
            "SELECT plan_id, delivery_ended, attempted_at FROM deploy_dispatch_targets \
             WHERE plan_id <> 'retry' ORDER BY plan_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(stopped.len(), 3);
        for ((id, reason, attempted), expected) in stopped.iter().zip([
            ("expire", "delivery_unconfirmed", None),
            ("revoke", "revoked", None),
            ("rotate", "delivery_unconfirmed", None),
        ]) {
            assert_eq!((id.as_str(), reason.as_str(), *attempted), expected);
        }
        pool.close().await;
    }
}
