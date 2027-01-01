//! Real broker and SQLite: the worker is driven through the production
//! approval, revocation and expiry paths, with interruptions injected
//! between its steps. `fake` runs the same reconciliation over an in-memory
//! store, so it needs no broker and injects broker faults.
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use async_nats::jetstream::object_store::ObjectMetadata;
use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity};
use kanade_shared::deploy_plan::{
    ExecutionPolicy, PLAN_RECORD_VERSION, PlanContent, job_manifest_digest,
};
use kanade_shared::deployment_artifacts as wire;
use kanade_shared::manifest::Manifest;

use super::*;
use crate::api::app_artifacts::signed_plan_fixture;
use crate::api::deploy_plans::{self, ApprovePlan, ArtifactCatalog, CreatePlan, test_support::NOW};
use crate::api::test_broker::TestBroker;

mod fake;

const MIB: u64 = 1024 * 1024;

struct Fx {
    _broker: TestBroker,
    url: String,
    nats: async_nats::Client,
    js: Context,
    pool: SqlitePool,
    _db: tempfile::TempDir,
    clock: Arc<AtomicI64>,
}

impl Fx {
    async fn new() -> Self {
        let (nats, broker, url) = TestBroker::start_with_connector(
            std::process::Command::new("nats-server"),
            async |url| Ok(async_nats::connect(url).await?),
        )
        .await
        .unwrap();
        let js = async_nats::jetstream::new(nats.clone());
        kanade_shared::bootstrap::ensure_jetstream_resources(&js)
            .await
            .unwrap();
        let (pool, db) = ledger_pool().await;
        Self {
            _broker: broker,
            url,
            nats,
            js,
            pool,
            _db: db,
            clock: Arc::new(AtomicI64::new(NOW)),
        }
    }

    fn clock(&self) -> impl Fn() -> i64 + use<> {
        let clock = self.clock.clone();
        move || clock.load(Ordering::SeqCst)
    }

    async fn worker(&self, max_bytes: u64) -> Worker {
        self.worker_on(self.js.clone(), publisher(self.url.clone()), max_bytes)
            .await
    }

    async fn worker_on(&self, js: Context, connect: Connect, max_bytes: u64) -> Worker {
        Worker::start(js, connect, self.pool.clone(), Settings { max_bytes })
            .await
            .unwrap()
    }

    /// Commit a signed CLI publication to `OBJ_app_packages`.
    async fn commit(&self, version: &str, len: usize) -> (PlanArtifact, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 + version.len()) as u8).collect();
        let identity = ArtifactIdentity::from_app_package_key(&format!(
            "cli/{version}/linux-x86_64-musl.tar_gz"
        ))
        .unwrap();
        let (artifact, info) =
            signed_plan_fixture(identity, ArtifactIntegrity::of(&bytes), "unused");
        let store = self.js.get_object_store(OBJECT_APP_PACKAGES).await.unwrap();
        let mut meta = ObjectMetadata {
            name: info.name.clone(),
            ..Default::default()
        };
        meta.metadata = info.metadata.clone();
        store.put(meta, &mut &bytes[..]).await.unwrap();
        (artifact, bytes)
    }

    async fn approve(&self, plan_id: &str, artifact: &PlanArtifact, expires_at: i64) {
        let catalog = ArtifactCatalog::Store(Box::new(self.js.clone()));
        approve(&self.pool, &catalog, plan_id, artifact, expires_at).await;
    }

    async fn revoke(&self, plan_id: &str) {
        deploy_plans::revoke_plan(&self.pool, plan_id, "op", None, NOW)
            .await
            .unwrap();
    }

    async fn delivered(&self, key: &str) -> Option<Vec<u8>> {
        let info = wire::read_info(&self.nats, key).await.unwrap()?;
        wire::delivered(&info, key).unwrap();
        let mut bytes = Vec::new();
        let mut next = 1;
        for _ in 0..info.chunks {
            let (seq, message) = wire::read_chunk(&self.nats, &info.nuid, next)
                .await
                .unwrap()
                .expect("chunk");
            bytes.extend_from_slice(&message.payload);
            next = seq + 1;
        }
        assert!(
            wire::read_chunk(&self.nats, &info.nuid, next)
                .await
                .unwrap()
                .is_none()
        );
        Some(bytes)
    }

    async fn ledger(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT object_key, state FROM deployment_artifacts ORDER BY object_key")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn subjects(&self, stream: &str) -> Vec<String> {
        let stream = self.js.get_stream(stream).await.unwrap();
        let mut subjects: Vec<String> = stream
            .info_with_subjects(">")
            .await
            .unwrap()
            .map_ok(|(subject, _)| subject)
            .try_collect()
            .await
            .unwrap();
        subjects.sort();
        subjects
    }

    async fn committed_messages(&self) -> u64 {
        let mut stream = self
            .js
            .get_stream(format!("OBJ_{OBJECT_APP_PACKAGES}"))
            .await
            .unwrap();
        stream.info().await.unwrap().state.messages
    }
}

/// The production publication connection, unauthenticated as the test broker is.
fn publisher(url: String) -> Connect {
    Arc::new(move || {
        let url = url.clone();
        Box::pin(async move {
            kanade_shared::nats_client::connect_once_with_credentials(
                kanade_shared::nats_client::NatsRole::Backend,
                &url,
                Default::default(),
            )
            .await
        })
    })
}

/// A TCP pass-through whose live connections can all be cut at once, which
/// can refuse new ones until reopened, and which can hold what the live
/// connections send towards the broker: a request delayed in flight.
struct Proxy {
    url: String,
    state: Arc<std::sync::Mutex<ProxyState>>,
    accept: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct ProxyState {
    blocked: bool,
    conns: Vec<(tokio::task::AbortHandle, Arc<Hold>)>,
}

#[derive(Default)]
struct Hold {
    held: std::sync::atomic::AtomicBool,
    released: Notify,
}

impl Hold {
    async fn pass(&self) {
        loop {
            let released = self.released.notified();
            if !self.held.load(Ordering::SeqCst) {
                return;
            }
            released.await;
        }
    }
}

/// Relay both ways; bytes towards the broker wait while `hold` is held.
async fn relay(inbound: tokio::net::TcpStream, out: tokio::net::TcpStream, hold: Arc<Hold>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (mut client_rx, mut client_tx) = inbound.into_split();
    let (mut broker_rx, mut broker_tx) = out.into_split();
    let up = async {
        let mut buf = vec![0; 16 * 1024];
        loop {
            let n = client_rx.read(&mut buf).await?;
            hold.pass().await;
            if n == 0 {
                return broker_tx.shutdown().await;
            }
            broker_tx.write_all(&buf[..n]).await?;
        }
    };
    let down = tokio::io::copy(&mut broker_rx, &mut client_tx);
    let _: (std::io::Result<()>, _) = tokio::join!(up, down);
}

impl Proxy {
    async fn start(target: &str) -> Self {
        let target = target.trim_start_matches("nats://").to_owned();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        let state = Arc::new(std::sync::Mutex::new(ProxyState::default()));
        let reg = state.clone();
        let accept = tokio::spawn(async move {
            while let Ok((inbound, _)) = listener.accept().await {
                let mut state = reg.lock().unwrap();
                if state.blocked {
                    continue;
                }
                state.conns.retain(|(conn, _)| !conn.is_finished());
                let target = target.clone();
                let hold = Arc::new(Hold::default());
                let held = hold.clone();
                let task = tokio::spawn(async move {
                    if let Ok(out) = tokio::net::TcpStream::connect(target).await {
                        relay(inbound, out, held).await;
                    }
                });
                state.conns.push((task.abort_handle(), hold));
            }
        });
        Self { url, state, accept }
    }

    /// Cut every live connection; with `blocked`, refuse new ones too.
    fn cut(&self, blocked: bool) {
        let mut state = self.state.lock().unwrap();
        state.blocked = blocked;
        for (conn, _) in state.conns.drain(..) {
            conn.abort();
        }
    }

    fn reopen(&self) {
        self.state.lock().unwrap().blocked = false;
    }

    /// Hold what every live connection sends towards the broker; new
    /// connections pass. Returns the held relays.
    fn hold_live(&self) -> Vec<tokio::task::AbortHandle> {
        let state = self.state.lock().unwrap();
        state
            .conns
            .iter()
            .filter(|(conn, _)| !conn.is_finished())
            .map(|(conn, hold)| {
                hold.held.store(true, Ordering::SeqCst);
                conn.clone()
            })
            .collect()
    }

    /// Deliver everything held.
    fn release(&self) {
        for (_, hold) in &self.state.lock().unwrap().conns {
            hold.held.store(false, Ordering::SeqCst);
            hold.released.notify_waiters();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
        self.cut(true);
    }
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// The production migrations on a file database, so a hook can write while
/// the worker holds a transaction.
async fn ledger_pool() -> (SqlitePool, tempfile::TempDir) {
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("kanade.db");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(crate::shutdown::sqlite_options(path.to_str().unwrap()).unwrap())
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    deploy_plans::test_support::seed_agents(&pool).await;
    (pool, db)
}

/// Create and approve a plan through the production plan API.
async fn approve(
    pool: &SqlitePool,
    catalog: &ArtifactCatalog,
    plan_id: &str,
    artifact: &PlanArtifact,
    expires_at: i64,
) {
    let req = plan_request(plan_id, artifact, NOW, expires_at);
    let view = deploy_plans::create_plan_with_clock(pool, catalog, "op", &req, || NOW)
        .await
        .unwrap();
    let approve = ApprovePlan {
        plan_digest: req.plan_digest,
        revision: view.revision,
    };
    deploy_plans::approve_plan_with_clock(pool, catalog, plan_id, "op", &approve, || NOW)
        .await
        .unwrap();
}

fn key(artifact: &PlanArtifact) -> String {
    artifact.identity.app_package_key().unwrap()
}

fn job_json(artifact: &PlanArtifact, auth: (&str, &ArtifactSha256)) -> serde_json::Value {
    serde_json::json!({
        "id": "deploy-cli",
        "version": "1.0.0",
        "require_approval": true,
        "deploy_authorization": {"plan_id": auth.0, "plan_digest": auth.1},
        "execute": {
            "kind": "typed_operation",
            "payload_version": 1,
            "timeout": "5m",
            "operation": {"type": "deploy_cli", "spec": {
                "artifact_identity": artifact.identity,
                "package_object_key": key(artifact),
                "artifact_sha256": artifact.integrity.sha256,
                "artifact_size_bytes": artifact.integrity.size_bytes,
                "package_id": "com.kanade.package",
                "manifest_sha256": artifact.manifest_sha256,
            }}
        }
    })
}

fn plan_request(plan_id: &str, artifact: &PlanArtifact, now: i64, expires_at: i64) -> CreatePlan {
    let mut draft = job_json(artifact, ("x", &ArtifactSha256::of(b"x")));
    if plan_id == "wrong_package_id" {
        draft["execute"]["operation"]["spec"]["package_id"] = "com.kanade.other".into();
    }
    let job: Manifest =
        kanade_shared::strict::from_json_slice(&serde_json::to_vec(&draft).unwrap()).unwrap();
    let typed = job.execute.typed().unwrap();
    let content = PlanContent {
        record_version: PLAN_RECORD_VERSION,
        plan_id: plan_id.into(),
        job_id: job.id.clone(),
        job_manifest_digest: job_manifest_digest(&job).unwrap(),
        role: typed.operation.expected_role(),
        operation: typed.operation.clone(),
        artifact: artifact.clone(),
        targets: PlanContent::normalize_targets(&["PC-a".to_owned()]).unwrap(),
        not_before: now - 10,
        expires_at,
        execution_policy: ExecutionPolicy::SingleUsePerTarget,
    };
    let digest = content.digest();
    draft["deploy_authorization"] = serde_json::json!({"plan_id": plan_id, "plan_digest": digest});
    serde_json::from_value(serde_json::json!({
        "plan_id": plan_id,
        "plan_digest": digest,
        "job": draft,
        "artifact": artifact,
        "targets": ["PC-a"],
        "not_before": content.not_before,
        "expires_at": expires_at,
        "execution_policy": "single_use_per_target",
    }))
    .unwrap()
}

/// A hook that parks the pass forever at `at` (for `key`) after signalling,
/// so the caller can drop it there: a crash between two steps.
fn crash_at(
    at: Step,
    key: String,
) -> (
    impl Fn(Step, &str) -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static,
    Arc<Notify>,
) {
    let reached = Arc::new(Notify::new());
    let signal = reached.clone();
    let hook = move |step: Step, k: &str| -> futures::future::BoxFuture<'static, ()> {
        if step == at && k == key {
            signal.notify_one();
            Box::pin(std::future::pending())
        } else {
            Box::pin(std::future::ready(()))
        }
    };
    (hook, reached)
}

async fn crash<O: Objects>(worker: Worker<O>, clock: impl Fn() -> i64, reached: Arc<Notify>) {
    tokio::select! {
        result = worker.reconcile(clock) => panic!("pass finished before the crash point: {result:?}"),
        () = reached.notified() => {}
    }
}

#[test]
fn delivery_is_off_unless_explicitly_enabled_with_a_bound() {
    assert_eq!(settings(None, Some("10")).unwrap(), None);
    assert_eq!(settings(Some("disabled"), None).unwrap(), None);
    assert_eq!(
        settings(Some("enabled"), Some("4096")).unwrap(),
        Some(Settings { max_bytes: 4096 })
    );
    for (enable, max) in [
        (Some("enabled"), None),
        (Some("enabled"), Some("0")),
        (Some("enabled"), Some("-1")),
        (Some("enabled"), Some("18446744073709551615")),
        (Some("yes"), Some("10")),
    ] {
        assert!(settings(enable, max).is_err(), "{enable:?} {max:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires disposable nats-server on PATH"]
async fn dispatch_refusals_at_artifact_lookup_and_commit_do_not_spend_plan() {
    use crate::{
        api::{AppState, deploy_plans::test_support as plans},
        audit::Caller,
        command_publisher::CommandPublisher,
        deploy_dispatch::{self, DispatchRequest},
    };
    use axum::{
        Json, Router,
        extract::{Path, State},
        http::StatusCode,
        routing::post,
    };
    use chrono::{DateTime, Utc};
    use kanade_shared::{
        artifact::{TargetArch, TargetOs},
        deploy_plan::MAX_CAPABILITY_EVIDENCE_AGE_SECS,
        signing::{Signer, fingerprint, generate_keypair},
        wire::{
            DeployCapabilities, DeployHandler, Heartbeat, OPERATION_DEPLOY_CLI, PROTOCOL_V2,
            TYPED_DEPLOY_CONTRACT_V1,
        },
    };

    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.2.3", 64).await;
    let object_key = key(&artifact);
    let committed = fx
        .js
        .get_object_store(OBJECT_APP_PACKAGES)
        .await
        .unwrap()
        .info(&object_key)
        .await
        .unwrap();
    let publisher = CommandPublisher::new(
        fx.nats.clone(),
        Some(Signer::new(generate_keypair().unwrap(), "dispatch-test")),
    );
    let signer = publisher.identity().unwrap();
    let agent_key = generate_keypair().unwrap().verifying_key().to_bytes();
    let mut caps = DeployCapabilities::from_handlers(&[DeployHandler::new(
        TYPED_DEPLOY_CONTRACT_V1,
        OPERATION_DEPLOY_CLI,
        TargetOs::Linux,
        TargetArch::X86_64,
    )]);
    let other_key = format!(
        "other-backend:{}",
        fingerprint(&generate_keypair().unwrap().verifying_key())
    );
    caps.typed_command_keys = Some(vec![signer.clone(), other_key.clone()]);
    let state = AppState {
        typed_dispatch: Some(Arc::new(deploy_dispatch::Settings::for_test(
            "PC-a",
            agent_key,
            signer.clone(),
        ))),
        passkeys: Default::default(),
        pool: fx.pool.clone(),
        query_pool: fx.pool.clone(),
        commands: Arc::new(publisher),
        nats: fx.nats.clone(),
        jetstream: fx.js.clone(),
        explode_spec_cache: Default::default(),
        sql_view_cache: crate::api::view_sql::new_cache(),
        group_cache: crate::api::group_sql::new_cache(),
        mailer: None,
        public_url: None,
        nats_url: fx.url.clone(),
        login_throttle: Default::default(),
        app_artifact_publisher_trust: None,
    };
    let expires_at = NOW + 600;
    let worker = fx.worker(MIB).await;
    for (case, expected) in [
        ("success", StatusCode::ACCEPTED),
        ("wrong_package_id", StatusCode::UNPROCESSABLE_ENTITY),
        ("unsigned_withdrawal", StatusCode::UNPROCESSABLE_ENTITY),
        ("typed_keys_unreported", StatusCode::UNPROCESSABLE_ENTITY),
        ("audited_signer", StatusCode::UNPROCESSABLE_ENTITY),
        ("revoked_during_lookup", StatusCode::CONFLICT),
        ("expired_during_lookup", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "signer_trust_changed_during_lookup",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "generation_changed_during_lookup",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        ("expired_at_commit", StatusCode::UNPROCESSABLE_ENTITY),
        ("stale_at_commit", StatusCode::UNPROCESSABLE_ENTITY),
        ("corrupt_bytes", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        fx.approve(case, &artifact, expires_at).await;
        let report = worker.reconcile(|| NOW).await.unwrap();
        assert!(report.refused.is_empty(), "{report:?}");
        let delivery = wire::read_info(&fx.nats, &object_key)
            .await
            .unwrap()
            .unwrap();
        let req = plan_request(case, &artifact, NOW, expires_at);
        let mut caps = caps.clone();
        match case {
            "typed_keys_unreported" => caps.typed_command_keys = None,
            // The agent has a usable typed key and therefore still advertises
            // its handler, but this Backend's signer is shell-only.
            "audited_signer" => caps.typed_command_keys = Some(vec![other_key.clone()]),
            _ => {}
        }
        let beat: Heartbeat = serde_json::from_value(serde_json::json!({
            "pc_id": "PC-a", "at": DateTime::from_timestamp(NOW, 0).unwrap(),
            "agent_version": "1.0.0", "os_family": "linux", "agent_arch": "x86_64",
            "command_keys": [signer, other_key], "command_protocols": [PROTOCOL_V2],
            "deploy_capabilities": caps,
        }))
        .unwrap();
        sqlx::query("DELETE FROM deploy_capability_reports")
            .execute(&fx.pool)
            .await
            .unwrap();
        let mut conn = fx.pool.acquire().await.unwrap();
        crate::projector::heartbeat::upsert_baseline(&mut *conn, &beat)
            .await
            .unwrap();
        deploy_dispatch::record_capability(&mut conn, &beat, &agent_key, NOW)
            .await
            .unwrap();
        if case == "unsigned_withdrawal" {
            let mut withdrawn = beat.clone();
            withdrawn.deploy_capabilities = Some(DeployCapabilities::from_handlers(&[]));
            let msg = async_nats::Message {
                subject: kanade_shared::subject::heartbeat(&withdrawn.pc_id).into(),
                reply: None,
                payload: serde_json::to_vec(&withdrawn).unwrap().into(),
                headers: None,
                status: None,
                description: None,
                length: 0,
            };
            let settings = state.typed_dispatch.as_ref().unwrap();
            let key = settings
                .capability_report_key(&withdrawn, &msg, NOW)
                .unwrap();
            deploy_dispatch::record_capability(&mut conn, &withdrawn, &key, NOW)
                .await
                .unwrap();
            // The startup withdrawal can share the preceding report's millisecond.
            let stored: String = sqlx::query_scalar(
                "SELECT heartbeat FROM deploy_capability_reports WHERE pc_id = 'PC-a'",
            )
            .fetch_one(&mut *conn)
            .await
            .unwrap();
            let stored: Heartbeat = serde_json::from_str(&stored).unwrap();
            assert!(deploy_dispatch::capability_withdrawn(&stored));
        }
        drop(conn);

        if case == "corrupt_bytes" {
            let (seq, _) = wire::read_chunk(&fx.nats, &delivery.nuid, 1)
                .await
                .unwrap()
                .unwrap();
            let stream = fx.js.get_stream(STREAM).await.unwrap();
            assert!(stream.delete_message(seq).await.unwrap());
            fx.js
                .publish(chunk_subject(&delivery.nuid), vec![0; bytes.len()].into())
                .await
                .unwrap()
                .await
                .unwrap();
        }

        let now = Arc::new(AtomicI64::new(NOW));
        let catalog = ArtifactCatalog::fixed([committed.clone()]);
        catalog.set_on_lookup({
            let pool = fx.pool.clone();
            let now = now.clone();
            let key = object_key.clone();
            let mut beat = beat.clone();
            beat.at += chrono::Duration::milliseconds(1);
            beat.deploy_capabilities
                .as_mut()
                .unwrap()
                .typed_command_keys = Some(vec![other_key.clone()]);
            move |_| {
                let (pool, now, key, beat) = (pool.clone(), now.clone(), key.clone(), beat.clone());
                async move {
                    match case {
                        "typed_keys_unreported" | "audited_signer" | "unsigned_withdrawal" => {
                            panic!("{case}: refused capability evidence reached artifact lookup");
                        }
                        "revoked_during_lookup" => {
                            deploy_plans::revoke_plan(&pool, case, "revoker", None, NOW)
                                .await
                                .unwrap();
                        }
                        "expired_during_lookup" => now.store(expires_at, Ordering::SeqCst),
                        "signer_trust_changed_during_lookup" => {
                            let mut conn = pool.acquire().await.unwrap();
                            deploy_dispatch::record_capability(&mut conn, &beat, &agent_key, NOW)
                                .await
                                .unwrap();
                        }
                        "generation_changed_during_lookup" => {
                            sqlx::query(
                                "UPDATE deployment_artifacts SET nuid = ? WHERE object_key = ?",
                            )
                            .bind("a".repeat(32))
                            .bind(&key)
                            .execute(&pool)
                            .await
                            .unwrap();
                        }
                        _ => {}
                    }
                }
            }
        });
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let pause = Arc::new(std::sync::Mutex::new(
            (case == "success").then_some((entered, blocked)),
        ));
        let route = Router::new()
            .route(
                "/api/deploy-plans/{plan_id}/dispatch",
                post(
                    move |State(state): State<AppState>,
                          Path(id): Path<String>,
                          caller: Caller,
                          Json(req): Json<DispatchRequest>| {
                        let (catalog, now) = (catalog.clone(), now.clone());
                        let pause = std::sync::Mutex::new(pause.lock().unwrap().take());
                        async move {
                            let reads = AtomicI64::new(0);
                            deploy_dispatch::dispatch_with(
                                &state,
                                id,
                                caller,
                                req,
                                &catalog,
                                || {
                                    // Advance only on the fifth sample, after writing the outbox.
                                    let sample = reads.fetch_add(1, Ordering::SeqCst);
                                    if sample == 0
                                        && let Some((entered, blocked)) =
                                            pause.lock().unwrap().take()
                                    {
                                        tokio::task::block_in_place(|| {
                                            // Park after the initial lookup, before reading capability.
                                            entered.send(()).unwrap();
                                            blocked
                                                .recv_timeout(std::time::Duration::from_secs(10))
                                                .unwrap();
                                        });
                                    }
                                    let after_writes = sample >= 4;
                                    let at = match (case, after_writes) {
                                        ("expired_at_commit", true) => expires_at,
                                        ("stale_at_commit", true) => {
                                            NOW + MAX_CAPABILITY_EVIDENCE_AGE_SECS + 1
                                        }
                                        _ => now.load(Ordering::SeqCst),
                                    };
                                    DateTime::<Utc>::from_timestamp(at, 0).unwrap()
                                },
                            )
                            .await
                        }
                    },
                ),
            )
            .with_state(state.clone());
        let send = move |router: Router| async move {
            plans::call(
                &router, plans::operator("op"), "POST", &format!("/api/deploy-plans/{case}/dispatch"),
                Some(serde_json::json!({"plan_digest": req.plan_digest, "revision": 1, "targets": ["PC-a"]})),
            ).await
        };
        let retry = if case == "success" {
            let retry = tokio::spawn(send(route.clone()));
            tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
                .await
                .unwrap()
                .unwrap();
            Some(retry)
        } else {
            None
        };
        let (status, body) = send(route).await;
        assert_eq!(status, expected, "{case}: {body}");
        if let Some(retry) = retry {
            let mut conn = fx.pool.acquire().await.unwrap();
            let mut withdrew = beat.clone();
            withdrew.at -= chrono::Duration::seconds(1);
            withdrew.deploy_capabilities = None;
            deploy_dispatch::record_capability(&mut conn, &withdrew, &agent_key, NOW)
                .await
                .unwrap();
            drop(conn);
            resume.send(()).unwrap();
            assert_eq!(retry.await.unwrap(), (status, body.clone()));
        }
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM deploy_plan_applications WHERE plan_id = ?1),
                    (SELECT count(*) FROM deploy_dispatches WHERE plan_id = ?1),
                    (SELECT count(*) FROM deploy_dispatch_targets WHERE plan_id = ?1)",
        )
        .bind(case)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
        assert_eq!(
            counts,
            if case == "success" {
                (1, 1, 1)
            } else {
                (0, 0, 0)
            },
            "{case}: {body}"
        );

        if case == "success" {
            let (body, stored_key): (Vec<u8>, Vec<u8>) = sqlx::query_as(
                "SELECT body, result_key FROM deploy_dispatch_targets WHERE plan_id = ?",
            )
            .bind(case)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
            let envelope: kanade_shared::wire::CommandEnvelope<kanade_shared::wire::TypedCommand> =
                serde_json::from_slice(&body).unwrap();
            let expected = envelope
                .command
                .deploy_evidence
                .unwrap()
                .result_key
                .unwrap();
            assert!(expected == agent_key && stored_key == expected);
        }

        if case == "generation_changed_during_lookup" {
            sqlx::query("UPDATE deployment_artifacts SET nuid = ? WHERE object_key = ?")
                .bind(delivery.nuid)
                .bind(&object_key)
                .execute(&fx.pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn nothing_is_created_until_delivery_starts() {
    let fx = Fx::new().await;
    assert!(fx.js.get_stream(STREAM).await.is_err());
    let _worker = fx.worker(MIB).await;
    let mut stream = fx.js.get_stream(STREAM).await.unwrap();
    let config = stream.info().await.unwrap().config.clone();
    assert_eq!(config.max_bytes, MIB as i64);
    assert_eq!(config.discard, DiscardPolicy::New);
    assert!(config.allow_direct && config.max_age.is_zero());
    // A changed bound is applied to the existing store.
    let _worker = fx.worker(2 * MIB).await;
    assert_eq!(
        stream.info().await.unwrap().config.max_bytes,
        2 * MIB as i64
    );
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn approved_artifacts_are_copied_shared_and_removed_with_the_last_plan() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let committed = fx.committed_messages().await;
    let worker = fx.worker(MIB).await;

    // Pending or unapproved plans deliver nothing.
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.copied.is_empty() && report.refused.is_empty());
    assert_eq!(fx.delivered(&key(&artifact)).await, None);

    fx.approve("p1", &artifact, NOW + 600).await;
    fx.approve("p2", &artifact, NOW + 1200).await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, [key(&artifact)], "{report:?}");
    assert_eq!(
        fx.delivered(&key(&artifact)).await.as_deref(),
        Some(&bytes[..])
    );
    assert_eq!(fx.ledger().await, [(key(&artifact), "ready".into())]);

    // Idempotent: a second pass and a restarted worker keep the one copy.
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.removed.is_empty(),
        "{report:?}"
    );
    let report = fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.removed.is_empty(),
        "{report:?}"
    );

    // Revoking one of two plans keeps the shared artifact.
    fx.revoke("p1").await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(fx.delivered(&key(&artifact)).await.is_some());

    // The other plan's expiry removes it, and nothing else.
    fx.clock.store(NOW + 1200, Ordering::SeqCst);
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.removed, [key(&artifact)], "{report:?}");
    assert_eq!(fx.delivered(&key(&artifact)).await, None);
    assert!(fx.ledger().await.is_empty());
    assert!(fx.subjects(STREAM).await.is_empty());
    assert_eq!(fx.committed_messages().await, committed);
    assert!(
        read_object_info(&fx.js, &key(&artifact))
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn revocation_or_expiry_during_the_copy_publishes_nothing() {
    let fx = Fx::new().await;
    let (artifact, _) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    for case in ["revoke", "expire"] {
        let plan = format!("p-{case}");
        fx.approve(&plan, &artifact, NOW + 600).await;
        let pool = fx.pool.clone();
        let clock = fx.clock.clone();
        let target = k.clone();
        let plan_id = plan.clone();
        let worker = fx.worker(MIB).await.with_hook(move |step, key| {
            let (pool, clock, plan_id) = (pool.clone(), clock.clone(), plan_id.clone());
            let hit = step == Step::ChunksWritten && key == target;
            Box::pin(async move {
                if !hit {
                    return;
                }
                if case == "revoke" {
                    deploy_plans::revoke_plan(&pool, &plan_id, "op", None, NOW)
                        .await
                        .unwrap();
                } else {
                    clock.store(NOW + 600, Ordering::SeqCst);
                }
            })
        });
        let report = worker.reconcile(fx.clock()).await.unwrap();
        assert!(
            report.copied.is_empty() && report.refused.is_empty(),
            "{case}: {report:?}"
        );
        assert_eq!(fx.delivered(&k).await, None, "{case}");
        assert!(fx.ledger().await.is_empty(), "{case}");
        assert!(
            fx.subjects(STREAM).await.is_empty(),
            "{case}: no staged chunks"
        );
        fx.clock.store(NOW, Ordering::SeqCst);
    }
    // Revoked or expired before the copy starts: nothing is attempted.
    fx.clock.store(NOW + 600, Ordering::SeqCst);
    let report = fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "{report:?}"
    );
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn a_revocation_waits_for_the_publication_it_races() {
    let fx = Fx::new().await;
    let (artifact, _) = fx.commit("1.0.0", 200_000).await;
    fx.approve("p1", &artifact, NOW + 600).await;
    let pool = fx.pool.clone();
    let revoked = Arc::new(Notify::new());
    let done = revoked.clone();
    let worker = fx.worker(MIB).await.with_hook(move |step, _| {
        let (pool, done) = (pool.clone(), done.clone());
        Box::pin(async move {
            if step == Step::Rechecked {
                // The write lock is held: the revocation lands after the
                // publication and the next pass removes the copy.
                tokio::spawn(async move {
                    deploy_plans::revoke_plan(&pool, "p1", "op", None, NOW)
                        .await
                        .unwrap();
                    done.notify_one();
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
    });
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, [key(&artifact)]);
    revoked.notified().await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.removed, [key(&artifact)]);
    assert_eq!(fx.delivered(&key(&artifact)).await, None);
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn restarts_finish_interrupted_copies_and_removals() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    let mut plan = "p1".to_owned();
    fx.approve(&plan, &artifact, NOW + 600).await;

    for at in [
        Step::Recorded,
        Step::ChunksWritten,
        Step::Rechecked,
        Step::Published,
    ] {
        let (hook, reached) = crash_at(at, k.clone());
        crash(fx.worker(MIB).await.with_hook(hook), fx.clock(), reached).await;
        // Nothing half-copied is ever visible as complete.
        match fx.delivered(&k).await {
            None => assert_ne!(at, Step::Published),
            Some(found) => assert_eq!(found, bytes, "{at:?}"),
        }
        let report = fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
        assert!(report.refused.is_empty(), "{at:?}: {report:?}");
        assert_eq!(
            fx.delivered(&k).await.as_deref(),
            Some(&bytes[..]),
            "{at:?}"
        );
        assert_eq!(fx.ledger().await, [(k.clone(), "ready".into())], "{at:?}");
        // Exactly one chunk set and one ObjectInfo survive the recovery.
        assert_eq!(fx.subjects(STREAM).await.len(), 2, "{at:?}");
        // Start the next case from an empty store.
        if at != Step::Published {
            fx.revoke(&plan).await;
            fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
            assert!(fx.subjects(STREAM).await.is_empty(), "{at:?}");
            plan = format!("p1-{at:?}");
            fx.approve(&plan, &artifact, NOW + 600).await;
        }
    }

    fx.clock.store(NOW + 600, Ordering::SeqCst);
    for at in [Step::MarkedDeleting, Step::MetadataPurged] {
        let (hook, reached) = crash_at(at, k.clone());
        crash(fx.worker(MIB).await.with_hook(hook), fx.clock(), reached).await;
        assert_eq!(fx.ledger().await, [(k.clone(), "ready".into())], "{at:?}");
        if at == Step::MetadataPurged {
            assert_eq!(fx.delivered(&k).await, None);
        }
        fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
        assert!(fx.ledger().await.is_empty(), "{at:?}");
        assert!(fx.subjects(STREAM).await.is_empty(), "{at:?}");
        if at == Step::MarkedDeleting {
            fx.clock.store(NOW, Ordering::SeqCst);
            fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
            fx.clock.store(NOW + 600, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn an_approval_during_removal_waits_for_it_and_is_copied_again() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 200_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
    fx.revoke("p1").await;
    let js = fx.js.clone();
    let pool = fx.pool.clone();
    let a = artifact.clone();
    let approval = Arc::new(std::sync::Mutex::new(None));
    let started = approval.clone();
    let worker = fx.worker(MIB).await.with_hook(move |step, _| {
        let (js, pool, a, started) = (js.clone(), pool.clone(), a.clone(), started.clone());
        Box::pin(async move {
            if step != Step::MarkedDeleting {
                return;
            }
            // The approval starts after the removal decided, and must not
            // commit until the removal is finished.
            let task = tokio::spawn(async move {
                let req = plan_request("p2", &a, NOW, NOW + 600);
                let catalog = ArtifactCatalog::Store(Box::new(js));
                let view =
                    deploy_plans::create_plan_with_clock(&pool, &catalog, "op", &req, || NOW)
                        .await
                        .unwrap();
                let approve = ApprovePlan {
                    plan_digest: req.plan_digest,
                    revision: view.revision,
                };
                deploy_plans::approve_plan_with_clock(
                    &pool,
                    &catalog,
                    "p2",
                    "op",
                    &approve,
                    || NOW,
                )
                .await
                .unwrap();
            });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!task.is_finished(), "the approval waited for the removal");
            *started.lock().unwrap() = Some(task);
        })
    });
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.removed, vec![k.clone()]);
    let task = approval.lock().unwrap().take().unwrap();
    task.await.unwrap();
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()]);
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn a_full_store_refuses_without_evicting_what_plans_need() {
    let fx = Fx::new().await;
    let (first, first_bytes) = fx.commit("1.0.0", 300_000).await;
    let (second, _) = fx.commit("2.0.0", 300_000).await;
    fx.approve("p1", &first, NOW + 600).await;
    let worker = fx.worker(500_000).await;
    worker.reconcile(fx.clock()).await.unwrap();
    fx.approve("p2", &second, NOW + 600).await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.copied.is_empty(), "{report:?}");
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &key(&second));
    assert!(
        reason.contains("deployment artifact store full"),
        "{reason}"
    );
    assert_eq!(
        fx.delivered(&key(&first)).await.as_deref(),
        Some(&first_bytes[..])
    );
    assert_eq!(fx.delivered(&key(&second)).await, None);
    // Space freed by the first plan's revocation is used on the next pass.
    fx.revoke("p1").await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.removed, [key(&first)]);
    assert_eq!(report.copied, [key(&second)]);
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn tampered_missing_and_unrecorded_objects_are_replaced_or_removed() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let worker = fx.worker(MIB).await;
    worker.reconcile(fx.clock()).await.unwrap();
    let stream = fx.js.get_stream(STREAM).await.unwrap();

    // A changed record under the delivered key.
    let mut info = wire::read_info(&fx.nats, &k).await.unwrap().unwrap();
    info.metadata.insert(RECORD.into(), "{}".into());
    fx.js
        .publish(meta_subject(&k), serde_json::to_vec(&info).unwrap().into())
        .await
        .unwrap()
        .await
        .unwrap();
    // Chunks and metadata nothing recorded.
    fx.js
        .publish(
            chunk_subject("0123456789abcdef0123456789abcdef"),
            "x".into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    fx.js
        .publish(
            meta_subject("cli/9.9.9/linux-x86_64-musl.tar_gz"),
            "{}".into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
    assert_eq!(fx.subjects(STREAM).await.len(), 2);

    // Missing chunks.
    let info = wire::read_info(&fx.nats, &k).await.unwrap().unwrap();
    stream
        .purge()
        .filter(chunk_subject(&info.nuid))
        .await
        .unwrap();
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));

    // Changed chunk bytes are found when a restarted worker re-hashes.
    let info = wire::read_info(&fx.nats, &k).await.unwrap().unwrap();
    let mut tampered = bytes.clone();
    tampered[1] ^= 1;
    stream
        .purge()
        .filter(chunk_subject(&info.nuid))
        .await
        .unwrap();
    for chunk in tampered.chunks(CHUNK_SIZE) {
        fx.js
            .publish(chunk_subject(&info.nuid), chunk.to_vec().into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().copied,
        Vec::<String>::new(),
        "the running worker already hashed this copy"
    );
    let report = fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));

    // The committed artifact itself going missing stops delivery.
    fx.js
        .get_object_store(OBJECT_APP_PACKAGES)
        .await
        .unwrap()
        .delete(&k)
        .await
        .unwrap();
    let report = worker.reconcile(fx.clock()).await.unwrap();
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &k);
    assert!(reason.contains("not admissible"), "{reason}");
    assert_eq!(fx.delivered(&k).await, None);
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn an_occupied_key_is_never_overwritten() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 200_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let js = fx.js.clone();
    let target = k.clone();
    let worker = fx.worker(MIB).await.with_hook(move |step, _| {
        let (js, target) = (js.clone(), target.clone());
        Box::pin(async move {
            if step == Step::Rechecked {
                js.publish(meta_subject(&target), "{}".into())
                    .await
                    .unwrap()
                    .await
                    .unwrap();
            }
        })
    });
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert!(fx.ledger().await.is_empty());
    let report = fx.worker(MIB).await.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()]);
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn the_store_bound_counts_what_the_broker_stores() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    let refused_as_full = |report: Report| {
        let [(refused, reason)] = &report.refused[..] else {
            panic!("{report:?}")
        };
        assert_eq!(refused, &k);
        assert!(
            reason.contains("deployment artifact store full"),
            "{reason}"
        );
    };

    // The bytes alone fit; with what the broker stores besides them they
    // do not. Refused before anything is written.
    fx.approve("p1", &artifact, NOW + 600).await;
    refused_as_full(
        fx.worker(300_000)
            .await
            .reconcile(fx.clock())
            .await
            .unwrap(),
    );
    assert!(fx.subjects(STREAM).await.is_empty() && fx.ledger().await.is_empty());

    let worker = fx.worker(MIB).await;
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().copied,
        vec![k.clone()]
    );
    let need: i64 = sqlx::query_scalar("SELECT size_bytes FROM deployment_artifacts")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    let need = u64::try_from(need).unwrap();
    fx.revoke("p1").await;
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().removed,
        vec![k.clone()]
    );

    // Exactly the accounted footprint: the broker accepts every message.
    fx.approve("p2", &artifact, NOW + 600).await;
    let worker = fx.worker(need).await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
    fx.revoke("p2").await;
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().removed,
        vec![k.clone()]
    );

    // One byte less is refused up front, not rejected by the broker midway.
    fx.approve("p3", &artifact, NOW + 600).await;
    refused_as_full(
        fx.worker(need - 1)
            .await
            .reconcile(fx.clock())
            .await
            .unwrap(),
    );
    assert!(fx.subjects(STREAM).await.is_empty() && fx.ledger().await.is_empty());
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn losing_one_chunk_is_found_without_a_restart() {
    let fx = Fx::new().await;
    // Three chunks.
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let worker = fx.worker(MIB).await;
    worker.reconcile(fx.clock()).await.unwrap();
    let stream = fx.js.get_stream(STREAM).await.unwrap();
    for lost in ["first", "middle"] {
        let info = wire::read_info(&fx.nats, &k).await.unwrap().unwrap();
        let (first, _) = wire::read_chunk(&fx.nats, &info.nuid, 1)
            .await
            .unwrap()
            .unwrap();
        let seq = match lost {
            "first" => first,
            _ => {
                wire::read_chunk(&fx.nats, &info.nuid, first + 1)
                    .await
                    .unwrap()
                    .unwrap()
                    .0
            }
        };
        assert!(stream.delete_message(seq).await.unwrap());
        // The same worker, which hashed this copy when it wrote it.
        let report = worker.reconcile(fx.clock()).await.unwrap();
        assert_eq!(report.copied, vec![k.clone()], "{lost}: {report:?}");
        assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
        assert_ne!(
            wire::read_info(&fx.nats, &k).await.unwrap().unwrap().nuid,
            info.nuid
        );
    }
}

/// The required ordering: the broker link drops after the last chunk is
/// acknowledged and before the ObjectInfo is sent, the approval is revoked
/// while it is down, and then it comes back. Nothing may be published.
#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn a_publication_queued_across_a_disconnect_is_never_sent_late() {
    use async_nats::connection::State as Link;

    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let proxy = Arc::new(Proxy::start(&fx.url).await);
    // Everything the worker sends goes over the proxied link, as it would
    // over a Backend's broker link that drops.
    let shared = async_nats::connect(&proxy.url).await.unwrap();
    let inner = publisher(proxy.url.clone());
    let cut_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connect: Connect = {
        let (proxy, shared) = (proxy.clone(), shared.clone());
        Arc::new(move || {
            let (proxy, shared, inner, cut_once) = (
                proxy.clone(),
                shared.clone(),
                inner.clone(),
                cut_once.clone(),
            );
            Box::pin(async move {
                let client = inner().await?;
                if !cut_once.swap(true, Ordering::SeqCst) {
                    proxy.cut(true);
                    until("both clients to lose the link", || {
                        shared.connection_state() != Link::Connected
                            && client.connection_state() != Link::Connected
                    })
                    .await;
                }
                Ok(client)
            })
        })
    };
    let worker = fx
        .worker_on(async_nats::jetstream::new(shared.clone()), connect, MIB)
        .await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.copied.is_empty(), "{report:?}");
    assert_eq!(fx.ledger().await, [(k.clone(), "copying".into())]);

    fx.revoke("p1").await;
    proxy.reopen();
    until("the shared client to reconnect", || {
        shared.connection_state() == Link::Connected
    })
    .await;
    shared.flush().await.unwrap();
    for _ in 0..20 {
        assert!(
            wire::read_info(&fx.nats, &k).await.unwrap().is_none(),
            "an ObjectInfo was published after its attempt returned"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The next pass recovers the interrupted copy: with no ObjectInfo, its
    // chunks and its row are removed.
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.refused.is_empty(), "{report:?}");
    assert!(fx.subjects(STREAM).await.is_empty() && fx.ledger().await.is_empty());

    // With an approval and a working link the same worker delivers.
    fx.approve("p2", &artifact, NOW + 600).await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
}

/// The publication connection is refused a second CONNECT even when the
/// broker is reachable again, so nothing queued on it is sent after a drop.
#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn the_publication_connection_never_reconnects() {
    use async_nats::connection::State as Link;
    use futures::StreamExt;

    let fx = Fx::new().await;
    let proxy = Proxy::start(&fx.url).await;
    let mut watch = fx.nats.subscribe("late.publication").await.unwrap();
    fx.nats.flush().await.unwrap();
    let client = publisher(proxy.url.clone())().await.unwrap();
    proxy.cut(false);
    until("the publication client to lose its link", || {
        client.connection_state() != Link::Connected
    })
    .await;
    let _ = client.publish("late.publication", "x".into()).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !kanade_shared::nats_client::is_dead(&client).await {}
    })
    .await
    .expect("the connection task ends instead of reconnecting");
    // The broker was reachable the whole time after the cut.
    let probe = async_nats::connect(&proxy.url).await.unwrap();
    probe.flush().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), watch.next())
            .await
            .is_err(),
        "a request queued on the publication client was sent"
    );
}

/// A removal whose purge is cut off after the re-check rolls back; an
/// approval that commits before the link returns keeps a readable copy.
#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn a_purge_queued_across_a_disconnect_is_never_sent_late() {
    use async_nats::connection::State as Link;

    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let proxy = Arc::new(Proxy::start(&fx.url).await);
    let shared = async_nats::connect(&proxy.url).await.unwrap();
    let inner = publisher(proxy.url.clone());
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connect: Connect = {
        let (proxy, shared, armed) = (proxy.clone(), shared.clone(), armed.clone());
        Arc::new(move || {
            let (proxy, shared, inner, armed) =
                (proxy.clone(), shared.clone(), inner.clone(), armed.clone());
            Box::pin(async move {
                let client = inner().await?;
                if armed.swap(false, Ordering::SeqCst) {
                    proxy.cut(true);
                    until("both clients to lose the link", || {
                        shared.connection_state() != Link::Connected
                            && client.connection_state() != Link::Connected
                    })
                    .await;
                }
                Ok(client)
            })
        })
    };
    let worker = fx
        .worker_on(async_nats::jetstream::new(shared.clone()), connect, MIB)
        .await;
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().copied,
        vec![k.clone()]
    );

    fx.revoke("p1").await;
    armed.store(true, Ordering::SeqCst);
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    // The purge may or may not have been sent: no longer trusted to stay.
    assert_eq!(fx.ledger().await, [(k.clone(), "deleting".into())]);

    fx.approve("p2", &artifact, NOW + 600).await;
    proxy.reopen();
    until("the shared client to reconnect", || {
        shared.connection_state() == Link::Connected
    })
    .await;
    shared.flush().await.unwrap();
    for _ in 0..20 {
        assert!(
            wire::read_info(&fx.nats, &k).await.unwrap().is_some(),
            "a purge was sent after its attempt returned"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
    // The next pass finishes the uncertain removal and copies it again.
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert!(report.refused.is_empty(), "{report:?}");
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
}

/// A purge sent and then delayed in flight past its wait: the removal is
/// recorded as uncertain, an approval commits, the next pass copies again,
/// and only then does the delayed purge reach the broker. It must not
/// remove the new copy.
#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn a_purge_delayed_in_flight_never_removes_a_later_copy() {
    let fx = Fx::new().await;
    let (artifact, bytes) = fx.commit("1.0.0", 300_000).await;
    let k = key(&artifact);
    fx.approve("p1", &artifact, NOW + 600).await;
    let proxy = Arc::new(Proxy::start(&fx.url).await);
    let inner = publisher(proxy.url.clone());
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    let connect: Connect = {
        let (proxy, armed, held) = (proxy.clone(), armed.clone(), held.clone());
        Arc::new(move || {
            let (proxy, inner, armed, held) =
                (proxy.clone(), inner.clone(), armed.clone(), held.clone());
            Box::pin(async move {
                let client = inner().await?;
                if armed.swap(false, Ordering::SeqCst) {
                    *held.lock().unwrap() = proxy.hold_live();
                }
                Ok(client)
            })
        })
    };
    let worker = fx.worker_on(fx.js.clone(), connect, MIB).await;
    assert_eq!(
        worker.reconcile(fx.clock()).await.unwrap().copied,
        vec![k.clone()]
    );

    fx.revoke("p1").await;
    armed.store(true, Ordering::SeqCst);
    let report = worker.reconcile(fx.clock()).await.unwrap();
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &k);
    assert!(reason.contains("timed out"), "{reason}");
    assert_eq!(fx.ledger().await, [(k.clone(), "deleting".into())]);
    assert!(
        wire::read_info(&fx.nats, &k).await.unwrap().is_some(),
        "the purge is still in flight"
    );

    fx.approve("p2", &artifact, NOW + 600).await;
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");

    proxy.release();
    let held = std::mem::take(&mut *held.lock().unwrap());
    assert!(!held.is_empty());
    until("the delayed purge to be delivered", || {
        held.iter().all(|relay| relay.is_finished())
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(fx.delivered(&k).await.as_deref(), Some(&bytes[..]));
    let report = worker.reconcile(fx.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "{report:?}"
    );
}
