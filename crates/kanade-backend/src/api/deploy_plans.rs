//! Deployment plan records: persistence and the authenticated
//! create / read / approve / revoke API (SPEC §2.13.5.6, migration stage 4).
//!
//! A plan is **authorization state**, kept apart from the other two decisions a
//! deployment needs: who published a package (publisher trust) and whether this
//! exact package was admitted (package admission). Registering and approving a
//! plan verify that a committed publication in `OBJECT_APP_PACKAGES` matches
//! the plan's artifact identity, integrity and digest of the exact signed
//! manifest. The committed signature is historical publication evidence, not
//! a check of live chunk bytes or of current Agent-side trust. Neither publisher
//! trust nor package admission proves a human approved the rollout. Approval
//! alone does not make a typed job deliverable: the dedicated dispatch route
//! re-checks authorization, capability and artifact readiness before consuming it.
//!
//! Rules enforced here:
//!
//! * Plans are immutable. There is no content-edit endpoint; a change is a new
//!   plan with a new id and digest.
//! * Identity and permission come only from the authenticated context
//!   ([`Caller`]); request bodies carry no actor, no `approved` flag and no
//!   state, and unknown request fields are rejected.
//! * Every state change is a single conditional `UPDATE` (state, revision,
//!   digest and validity in the `WHERE`), so concurrent approve / revoke /
//!   consume cannot both win and a stale approval cannot land.
//! * Approval names the digest and revision the approver reviewed; if either
//!   moved, or if the plan is already revoked, approved, or expired, approval
//!   is refused before any artifact-store lookup. After lookup, state and
//!   expiry are re-evaluated against the current clock so artifact failures
//!   never mask existing refusal statuses and lookup latency cannot extend
//!   approval past expiry.
//! * The plan digest, immutable columns, and job manifest are re-verified from
//!   the stored content on every read that matters; a record whose columns
//!   disagree is reported, never trusted.

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get, routing::post};
use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::deploy_plan::{
    ExecutionPolicy, MAX_PLAN_VALIDITY_SECS, PLAN_RECORD_VERSION, PlanArtifact, PlanContent,
    PlanRecord, PlanState, job_manifest_digest,
};
use kanade_shared::manifest::Manifest;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

use super::AppState;
use crate::audit::{self, Caller};

type Error = (StatusCode, String);

/// The NATS handle used only to publish audit events. Optional so the plan API
/// can be exercised (and its router built) over SQLite alone.
#[derive(Clone)]
pub struct AuditSink(pub Option<async_nats::Client>);

impl FromRef<AppState> for AuditSink {
    fn from_ref(state: &AppState) -> Self {
        AuditSink(Some(state.nats.clone()))
    }
}

#[cfg(test)]
type LookupHook = std::sync::Arc<
    dyn Fn(&str) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

#[cfg(test)]
pub struct FixedCatalog {
    objects: std::sync::RwLock<
        std::collections::BTreeMap<
            String,
            Result<async_nats::jetstream::object_store::ObjectInfo, String>,
        >,
    >,
    lookups: std::sync::atomic::AtomicUsize,
    on_lookup: std::sync::RwLock<Option<LookupHook>>,
}

/// Read-only view of committed app artifacts used for deployment plan
/// admission. Mirrors [`AuditSink`] so the plan API can be exercised over
/// SQLite alone without a live NATS broker.
#[derive(Clone)]
pub enum ArtifactCatalog {
    Store(Box<async_nats::jetstream::Context>),
    #[cfg(test)]
    Fixed(std::sync::Arc<FixedCatalog>),
}

impl FromRef<AppState> for ArtifactCatalog {
    fn from_ref(state: &AppState) -> Self {
        Self::Store(Box::new(state.jetstream.clone()))
    }
}

impl ArtifactCatalog {
    async fn lookup(
        &self,
        key: &str,
    ) -> Result<Option<async_nats::jetstream::object_store::ObjectInfo>, Error> {
        match self {
            Self::Store(js) => super::app_artifacts::read_object_info(js, key).await,
            #[cfg(test)]
            Self::Fixed(fixed) => {
                fixed
                    .lookups
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let hook = fixed
                    .on_lookup
                    .read()
                    .expect("fixed artifact catalog hook lock")
                    .clone();
                if let Some(hook) = hook {
                    hook(key).await;
                }
                match fixed
                    .objects
                    .read()
                    .expect("fixed artifact catalog lock")
                    .get(key)
                    .cloned()
                {
                    Some(Ok(info)) => Ok(Some(info)),
                    Some(Err(msg)) => Err(err(StatusCode::SERVICE_UNAVAILABLE, msg)),
                    None => Ok(None),
                }
            }
        }
    }

    async fn admit(&self, artifact: &PlanArtifact, reject_status: StatusCode) -> Result<(), Error> {
        let key = artifact.identity.app_package_key().map_err(|e| {
            err(
                reject_status,
                format!("artifact identity has no package key: {e}"),
            )
        })?;
        let info = self.lookup(&key).await?;
        super::app_artifacts::admit_plan_artifact(artifact, info.as_ref())
            .map(|_| ())
            .map_err(|e| {
                err(
                    reject_status,
                    format!("artifact admission failed for {key}: {e}"),
                )
            })
    }
}

pub(crate) async fn admit_within_validity(
    catalog: &ArtifactCatalog,
    artifact: &PlanArtifact,
    reject_status: StatusCode,
    remaining_secs: i64,
) -> Result<(), Error> {
    let budget = std::time::Duration::from_secs(u64::try_from(remaining_secs).unwrap_or(0));
    match tokio::time::timeout(budget, catalog.admit(artifact, reject_status)).await {
        Ok(res) => res,
        Err(_) => Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "artifact store lookup timed out before plan expiry",
        )),
    }
}

#[cfg(test)]
impl ArtifactCatalog {
    pub fn fixed(
        infos: impl IntoIterator<Item = async_nats::jetstream::object_store::ObjectInfo>,
    ) -> Self {
        let map = infos
            .into_iter()
            .map(|info| (info.name.clone(), Ok(info)))
            .collect();
        Self::Fixed(std::sync::Arc::new(FixedCatalog {
            objects: std::sync::RwLock::new(map),
            lookups: std::sync::atomic::AtomicUsize::new(0),
            on_lookup: std::sync::RwLock::new(None),
        }))
    }

    pub fn insert(&self, info: async_nats::jetstream::object_store::ObjectInfo) {
        let Self::Fixed(fixed) = self else {
            panic!("cannot mutate non-fixed catalog");
        };
        fixed
            .objects
            .write()
            .expect("fixed artifact catalog lock")
            .insert(info.name.clone(), Ok(info));
    }

    pub fn remove(&self, key: &str) {
        let Self::Fixed(fixed) = self else {
            panic!("cannot mutate non-fixed catalog");
        };
        fixed
            .objects
            .write()
            .expect("fixed artifact catalog lock")
            .remove(key);
    }

    pub fn fail(&self, key: impl Into<String>, message: impl Into<String>) {
        let Self::Fixed(fixed) = self else {
            panic!("cannot mutate non-fixed catalog");
        };
        fixed
            .objects
            .write()
            .expect("fixed artifact catalog lock")
            .insert(key.into(), Err(message.into()));
    }

    pub fn lookup_count(&self) -> usize {
        let Self::Fixed(fixed) = self else {
            panic!("cannot inspect lookup count on non-fixed catalog");
        };
        fixed.lookups.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn reset_lookups(&self) {
        let Self::Fixed(fixed) = self else {
            panic!("cannot reset lookup count on non-fixed catalog");
        };
        fixed.lookups.store(0, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_on_lookup<F, Fut>(&self, hook: F)
    where
        F: Fn(&str) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Self::Fixed(fixed) = self else {
            panic!("cannot set hook on non-fixed catalog");
        };
        *fixed
            .on_lookup
            .write()
            .expect("fixed artifact catalog hook lock") =
            Some(std::sync::Arc::new(move |key| Box::pin(hook(key))));
    }
}

/// Production routes, also used verbatim by the access-control tests so the two
/// cannot drift. Every route needs at least `operator`.
pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    SqlitePool: FromRef<S>,
    AuditSink: FromRef<S>,
    ArtifactCatalog: FromRef<S>,
{
    Router::new()
        .route("/api/deploy-plans", get(list).post(create))
        .route("/api/deploy-plans/{plan_id}", get(read))
        .route("/api/deploy-plans/{plan_id}/approve", post(approve))
        .route("/api/deploy-plans/{plan_id}/revoke", post(revoke))
        .route_layer(axum::middleware::from_fn(crate::auth::require_operator))
}

fn err(status: StatusCode, msg: impl Into<String>) -> Error {
    (status, msg.into())
}

pub(crate) fn db_error(e: sqlx::Error) -> Error {
    tracing::warn!(error = %e, "deploy plan storage error");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "deployment plan storage unavailable",
    )
}

/// The authenticated, currently-authorized actor, or a 403.
fn actor(caller: &Caller) -> Result<String, Error> {
    match caller.principal() {
        Some(p) if p.operator && p.exec_feature => Ok(p.subject),
        _ => Err(err(
            StatusCode::FORBIDDEN,
            "an authenticated operator with exec permission is required",
        )),
    }
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// `POST /api/deploy-plans`. No actor, no approval flag, no state: the server
/// derives identity and starts every plan `pending`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePlan {
    pub plan_id: String,
    /// The digest the operator computed locally for this exact content. It is
    /// never trusted: the server recomputes it and refuses a mismatch.
    pub plan_digest: ArtifactSha256,
    /// The typed job definition (it must reference this plan id and digest).
    pub job: serde_json::Value,
    pub artifact: PlanArtifact,
    /// Exact registered pc_ids (case-sensitive).
    pub targets: Vec<String>,
    pub not_before: i64,
    pub expires_at: i64,
    pub execution_policy: ExecutionPolicy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovePlan {
    /// The digest the approver reviewed.
    pub plan_digest: ArtifactSha256,
    /// The record revision the approver reviewed.
    pub revision: i64,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RevokePlan {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct PlanView {
    pub plan_id: String,
    pub plan_digest: String,
    pub state: PlanState,
    /// `true` once `now` is past `expires_at` (a derived fact, not a state).
    pub expired: bool,
    pub revision: i64,
    pub content: PlanContent,
    pub job: serde_json::Value,
    pub created_by: String,
    pub created_at: i64,
    pub approved_by: Option<String>,
    pub approved_at: Option<i64>,
    pub revoked_by: Option<String>,
    pub revoked_at: Option<i64>,
    pub revoke_reason: Option<String>,
    pub applied_targets: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<crate::deploy_results::DispatchView>,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

pub(crate) struct Row_ {
    record_version: i64,
    plan_digest: String,
    content: String,
    pub(crate) job_manifest: String,
    job_id: String,
    role: String,
    not_before: i64,
    expires_at: i64,
    state: String,
    pub(crate) revision: i64,
    created_by: String,
    created_at: i64,
    approved_by: Option<String>,
    approved_at: Option<i64>,
    revoked_by: Option<String>,
    revoked_at: Option<i64>,
    revoke_reason: Option<String>,
}

fn row_of(r: &SqliteRow) -> Row_ {
    Row_ {
        record_version: r.get("record_version"),
        plan_digest: r.get("plan_digest"),
        content: r.get("content"),
        job_manifest: r.get("job_manifest"),
        job_id: r.get("job_id"),
        role: r.get("role"),
        not_before: r.get("not_before"),
        expires_at: r.get("expires_at"),
        state: r.get("state"),
        revision: r.get("revision"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        approved_by: r.get("approved_by"),
        approved_at: r.get("approved_at"),
        revoked_by: r.get("revoked_by"),
        revoked_at: r.get("revoked_at"),
        revoke_reason: r.get("revoke_reason"),
    }
}

fn parse_state(s: &str) -> Option<PlanState> {
    match s {
        "pending" => Some(PlanState::Pending),
        "approved" => Some(PlanState::Approved),
        "revoked" => Some(PlanState::Revoked),
        _ => None,
    }
}

/// Why a stored plan could not be turned into a trustworthy record.
#[derive(Debug, PartialEq, Eq)]
pub enum LoadError {
    Missing,
    Corrupt(String),
    Storage,
}

/// Load a plan and its single-use ledger. A record that no longer decodes, or
/// whose stored digest differs from the digest of its stored content, is
/// `Corrupt` — never silently accepted.
pub async fn load_record(pool: &SqlitePool, plan_id: &str) -> Result<PlanRecord, LoadError> {
    let (record, _) = load_full(pool, plan_id).await?;
    Ok(record)
}

pub(crate) async fn load_full(
    pool: &SqlitePool,
    plan_id: &str,
) -> Result<(PlanRecord, Row_), LoadError> {
    let mut conn = pool.acquire().await.map_err(|_| LoadError::Storage)?;
    load_full_on(&mut conn, plan_id).await
}

pub(crate) async fn load_full_on(
    conn: &mut sqlx::SqliteConnection,
    plan_id: &str,
) -> Result<(PlanRecord, Row_), LoadError> {
    let row = sqlx::query("SELECT * FROM deploy_plans WHERE plan_id = ?")
        .bind(plan_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| LoadError::Storage)?
        .ok_or(LoadError::Missing)?;
    let r = row_of(&row);
    let corrupt = |m: &str| LoadError::Corrupt(m.to_owned());
    let content: PlanContent =
        serde_json::from_str(&r.content).map_err(|_| corrupt("plan content does not decode"))?;
    let stored_digest = ArtifactSha256::try_from(r.plan_digest.clone())
        .map_err(|_| corrupt("stored digest is malformed"))?;
    if content.plan_id != plan_id {
        return Err(corrupt("stored content names another plan id"));
    }
    if content.digest() != stored_digest {
        return Err(corrupt("stored digest does not match the stored content"));
    }
    content
        .validate()
        .map_err(|e| LoadError::Corrupt(format!("stored plan content is invalid: {e}")))?;
    if i64::from(content.record_version) != r.record_version
        || content.job_id != r.job_id
        || content.role.as_str() != r.role
        || content.not_before != r.not_before
        || content.expires_at != r.expires_at
    {
        return Err(corrupt("stored columns disagree with the plan content"));
    }
    let job: Manifest = kanade_shared::strict::from_json_slice(r.job_manifest.as_bytes())
        .map_err(|e| LoadError::Corrupt(format!("stored job manifest does not decode: {e}")))?;
    content.verify_job(&job).map_err(|e| {
        LoadError::Corrupt(format!(
            "stored job manifest does not match plan content: {e}"
        ))
    })?;
    let state = parse_state(&r.state).ok_or_else(|| corrupt("unknown plan state"))?;
    let applied: Vec<String> =
        sqlx::query_scalar("SELECT pc_id FROM deploy_plan_applications WHERE plan_id = ?")
            .bind(plan_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|_| LoadError::Storage)?;
    let record = PlanRecord {
        content,
        stored_digest,
        state,
        approved_by: r.approved_by.clone(),
        revoked_by: r.revoked_by.clone(),
        applied_targets: applied,
    };
    Ok((record, r))
}

/// The artifacts that approved, unexpired plans of `roles` reference, each
/// re-read through the same integrity checks as every other plan read. A
/// record that fails them is reported and skipped, never trusted; storage
/// failures fail closed. Run inside a write transaction this also orders the
/// answer against concurrent approvals and revocations. Each artifact comes
/// with its plan's `expires_at`.
pub(crate) async fn approved_artifacts_on(
    conn: &mut sqlx::SqliteConnection,
    roles: &[kanade_shared::artifact::ArtifactRole],
    now: i64,
) -> Result<Vec<(PlanArtifact, i64)>, LoadError> {
    let ids: Vec<(String, String)> = sqlx::query_as(
        "SELECT plan_id, role FROM deploy_plans WHERE state = 'approved' AND expires_at > ? \
         ORDER BY plan_id",
    )
    .bind(now)
    .fetch_all(&mut *conn)
    .await
    .map_err(|_| LoadError::Storage)?;
    let mut artifacts = Vec::new();
    for (plan_id, role) in ids {
        if !roles.iter().any(|r| r.as_str() == role) {
            continue;
        }
        match load_full_on(conn, &plan_id).await {
            Ok((record, _))
                if record.state == PlanState::Approved
                    && record.content.expires_at > now
                    && roles.contains(&record.content.role) =>
            {
                let expires_at = record.content.expires_at;
                artifacts.push((record.content.artifact, expires_at));
            }
            Ok(_) | Err(LoadError::Missing) => {}
            Err(LoadError::Corrupt(reason)) => {
                tracing::warn!(%plan_id, %reason, "approved deploy plan failed its integrity check; not delivered");
            }
            Err(LoadError::Storage) => return Err(LoadError::Storage),
        }
    }
    Ok(artifacts)
}

/// The earliest future expiry among approved plans, so delivery cleanup can
/// run when the first approval lapses instead of on the next periodic pass.
pub(crate) async fn next_approved_expiry(pool: &SqlitePool, now: i64) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT MIN(expires_at) FROM deploy_plans WHERE state = 'approved' AND expires_at > ?",
    )
    .bind(now)
    .fetch_one(pool)
    .await
    .ok()
    .flatten()
}

fn view_of(record: PlanRecord, r: Row_, now: i64) -> PlanView {
    PlanView {
        plan_id: record.content.plan_id.clone(),
        plan_digest: r.plan_digest,
        state: record.state,
        expired: now >= record.content.expires_at,
        revision: r.revision,
        job: serde_json::from_str(&r.job_manifest).unwrap_or(serde_json::Value::Null),
        created_by: r.created_by,
        created_at: r.created_at,
        approved_by: r.approved_by,
        approved_at: r.approved_at,
        revoked_by: r.revoked_by,
        revoked_at: r.revoked_at,
        revoke_reason: r.revoke_reason,
        applied_targets: record.applied_targets,
        dispatch: None,
        content: record.content,
    }
}

pub(crate) fn load_error(e: LoadError) -> Error {
    match e {
        LoadError::Missing => err(StatusCode::NOT_FOUND, "deploy plan not found"),
        LoadError::Corrupt(m) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("deploy plan record failed its integrity check: {m}"),
        ),
        LoadError::Storage => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "deployment plan storage unavailable",
        ),
    }
}

fn validate_create_validity(expires_at: i64, now: i64) -> Result<(), Error> {
    let bad = |m: String| err(StatusCode::BAD_REQUEST, m);
    if expires_at <= now {
        return Err(bad("the plan is already expired".into()));
    }
    match expires_at.checked_sub(now) {
        Some(remaining) if remaining <= MAX_PLAN_VALIDITY_SECS => Ok(()),
        _ => Err(bad(format!(
            "expires_at is more than {MAX_PLAN_VALIDITY_SECS}s in the future"
        ))),
    }
}

/// Build and validate the plan a create request describes. Pure.
pub fn content_from_request(req: &CreatePlan, now: i64) -> Result<(PlanContent, Manifest), Error> {
    let bad = |m: String| err(StatusCode::BAD_REQUEST, m);
    let job_bytes = serde_json::to_vec(&req.job).map_err(|e| bad(e.to_string()))?;
    let job: Manifest = kanade_shared::strict::from_json_slice(&job_bytes)
        .map_err(|e| bad(format!("invalid job: {e}")))?;
    let typed = job
        .execute
        .typed()
        .ok_or_else(|| bad("the job must be a typed_operation job".into()))?;
    job.validate()
        .map_err(|e| bad(format!("invalid job: {e}")))?;
    let targets = PlanContent::normalize_targets(&req.targets).map_err(bad)?;
    let content = PlanContent {
        record_version: PLAN_RECORD_VERSION,
        plan_id: req.plan_id.clone(),
        job_id: job.id.clone(),
        job_manifest_digest: job_manifest_digest(&job).map_err(bad)?,
        role: typed.operation.expected_role(),
        operation: typed.operation.clone(),
        artifact: req.artifact.clone(),
        targets,
        not_before: req.not_before,
        expires_at: req.expires_at,
        execution_policy: req.execution_policy,
    };
    content.validate().map_err(bad)?;
    validate_create_validity(req.expires_at, now)?;
    if content.digest() != req.plan_digest {
        return Err(bad(
            "plan_digest does not match the digest of the submitted plan content".into(),
        ));
    }
    // The job must reference exactly this plan, and be the job the plan binds.
    content
        .verify_job(&job)
        .map_err(|e| bad(format!("the job does not match the plan: {e}")))?;
    Ok((content, job))
}

/// Every target must be a registered agent with exactly this pc_id.
async fn check_targets_registered(pool: &SqlitePool, targets: &[String]) -> Result<(), Error> {
    let mut missing = Vec::new();
    for t in targets {
        // `=` on TEXT is BINARY (case-sensitive) in SQLite.
        let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM agents WHERE pc_id = ?")
            .bind(t)
            .fetch_optional(pool)
            .await
            .map_err(db_error)?;
        if found.is_none() {
            missing.push(t.clone());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "targets are not registered agents (pc_id is matched case-sensitively): {missing:?}"
            ),
        ))
    }
}

/// Pure approval refusal predicate shared before artifact admission and after
/// reloading the row. Preserves existing refusal precedence and HTTP statuses:
/// `Revoked` (409) > `Approved` (409) > expired `Pending` (410) > digest
/// mismatch (409) > revision mismatch (409).
fn approval_refusal(
    record: &PlanRecord,
    row: &Row_,
    expected_digest: &str,
    expected_revision: i64,
    now: i64,
) -> Option<Error> {
    match record.state {
        PlanState::Revoked => Some(err(StatusCode::CONFLICT, "the plan was revoked")),
        PlanState::Approved => Some(err(StatusCode::CONFLICT, "the plan is already approved")),
        PlanState::Pending if now >= record.content.expires_at => {
            Some(err(StatusCode::GONE, "the plan expired"))
        }
        PlanState::Pending if row.plan_digest != expected_digest => Some(err(
            StatusCode::CONFLICT,
            "the plan_digest differs from the stored plan; review the current plan",
        )),
        PlanState::Pending if row.revision != expected_revision => Some(err(
            StatusCode::CONFLICT,
            "the plan revision moved since it was reviewed",
        )),
        PlanState::Pending => None,
    }
}

/// Register a pending plan using an explicit clock so expiry is checked around
/// the artifact-store lookup and after acquiring the write lock.
pub async fn create_plan_with_clock(
    pool: &SqlitePool,
    catalog: &ArtifactCatalog,
    created_by: &str,
    req: &CreatePlan,
    clock: impl Fn() -> i64,
) -> Result<PlanView, Error> {
    let pre_now = clock();
    let (content, job) = content_from_request(req, pre_now)?;
    check_targets_registered(pool, &content.targets).await?;
    let existing: Option<i64> = sqlx::query_scalar("SELECT 1 FROM deploy_plans WHERE plan_id = ?")
        .bind(&content.plan_id)
        .fetch_optional(pool)
        .await
        .map_err(db_error)?;
    if existing.is_some() {
        return Err(err(
            StatusCode::CONFLICT,
            "a deploy plan with this id already exists (plans are immutable; use a new id)",
        ));
    }
    let lookup_now = clock();
    validate_create_validity(content.expires_at, lookup_now)?;
    let remaining_secs = content.expires_at.saturating_sub(lookup_now);
    let admit_result = admit_within_validity(
        catalog,
        &content.artifact,
        StatusCode::UNPROCESSABLE_ENTITY,
        remaining_secs,
    )
    .await;
    let post_now = clock();
    validate_create_validity(content.expires_at, post_now)?;
    admit_result?;
    let canonical = String::from_utf8(kanade_shared::deploy_plan::canonical_json(
        &serde_json::to_value(&content).expect("plan content serializes"),
    ))
    .expect("canonical JSON is UTF-8");
    let job_json = serde_json::to_string(&job).expect("job serializes");
    let digest = String::from(content.digest());
    let role = content.role.as_str();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let write_now = clock();
    validate_create_validity(content.expires_at, write_now)?;
    let res = sqlx::query(
        "INSERT INTO deploy_plans (plan_id, record_version, plan_digest, content, job_manifest, \
         job_id, role, not_before, expires_at, state, revision, created_by, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?)",
    )
    .bind(&content.plan_id)
    .bind(PLAN_RECORD_VERSION as i64)
    .bind(&digest)
    .bind(&canonical)
    .bind(&job_json)
    .bind(&content.job_id)
    .bind(role)
    .bind(content.not_before)
    .bind(content.expires_at)
    .bind(created_by)
    .bind(write_now)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => tx.commit().await.map_err(db_error)?,
        Err(sqlx::Error::Database(d)) if d.is_unique_violation() => {
            return Err(err(
                StatusCode::CONFLICT,
                "a deploy plan with this id already exists (plans are immutable; use a new id)",
            ));
        }
        Err(e) => return Err(db_error(e)),
    }
    let (record, row) = load_full(pool, &content.plan_id)
        .await
        .map_err(load_error)?;
    Ok(view_of(record, row, write_now))
}

/// Register a pending plan. Returns the stored view.
#[cfg(test)]
pub async fn create_plan(
    pool: &SqlitePool,
    catalog: &ArtifactCatalog,
    created_by: &str,
    req: &CreatePlan,
    now: i64,
) -> Result<PlanView, Error> {
    create_plan_with_clock(pool, catalog, created_by, req, || now).await
}

/// Approve a pending plan using an explicit clock so expiry and state are
/// checked before any artifact lookup and re-checked after lookup before the
/// single conditional UPDATE. On a lost race the row is re-read to say why.
pub async fn approve_plan_with_clock(
    pool: &SqlitePool,
    catalog: &ArtifactCatalog,
    plan_id: &str,
    approver: &str,
    req: &ApprovePlan,
    clock: impl Fn() -> i64,
) -> Result<PlanView, Error> {
    // Refuse to approve a record whose stored content, columns or job manifest
    // fail integrity checks before looking at anything else.
    let (record, row) = load_full(pool, plan_id).await.map_err(load_error)?;
    let digest = String::from(req.plan_digest);
    let pre_now = clock();
    if let Some(refusal) = approval_refusal(&record, &row, &digest, req.revision, pre_now) {
        return Err(refusal);
    }
    // Bound external artifact lookup to the remaining validity window without
    // holding any SQLite write lock.
    let remaining_secs = record.content.expires_at.saturating_sub(pre_now);
    let admit_result = admit_within_validity(
        catalog,
        &record.content.artifact,
        StatusCode::CONFLICT,
        remaining_secs,
    )
    .await;
    // Always re-evaluate the latest DB state and current clock after lookup,
    // regardless of whether admission succeeded or failed, so artifact errors
    // never mask revocation/approval/expiry and lookup latency never extends
    // approval past expiry.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let (latest_record, latest_row) = load_full_on(&mut tx, plan_id).await.map_err(load_error)?;
    let post_now = clock();
    if let Some(refusal) =
        approval_refusal(&latest_record, &latest_row, &digest, req.revision, post_now)
    {
        return Err(refusal);
    }
    admit_result?;
    let res = sqlx::query(
        "UPDATE deploy_plans SET state = 'approved', approved_by = ?, approved_at = ?, \
         revision = revision + 1 \
         WHERE plan_id = ? AND state = 'pending' AND plan_digest = ? AND revision = ? \
         AND expires_at > ?",
    )
    .bind(approver)
    .bind(post_now)
    .bind(plan_id)
    .bind(&digest)
    .bind(req.revision)
    .bind(post_now)
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    if res.rows_affected() == 1 {
        let (record, row) = load_full(pool, plan_id).await.map_err(load_error)?;
        return Ok(view_of(record, row, post_now));
    }
    // Explain the refusal from the current row (never from the request).
    let (record, row) = load_full(pool, plan_id).await.map_err(load_error)?;
    Err(
        approval_refusal(&record, &row, &digest, req.revision, clock())
            .unwrap_or_else(|| err(StatusCode::CONFLICT, "the plan could not be approved")),
    )
}

/// Approve a pending plan: one conditional UPDATE keyed on state, digest,
/// revision and validity. On a lost race the row is re-read to say why.
#[cfg(test)]
pub async fn approve_plan(
    pool: &SqlitePool,
    catalog: &ArtifactCatalog,
    plan_id: &str,
    approver: &str,
    req: &ApprovePlan,
    now: i64,
) -> Result<PlanView, Error> {
    approve_plan_with_clock(pool, catalog, plan_id, approver, req, || now).await
}

/// Revoke a pending or approved plan (idempotent refusal if already revoked).
pub async fn revoke_plan(
    pool: &SqlitePool,
    plan_id: &str,
    revoker: &str,
    reason: Option<&str>,
    now: i64,
) -> Result<PlanView, Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let res = sqlx::query(
        "UPDATE deploy_plans SET state = 'revoked', revoked_by = ?, revoked_at = ?, \
         revoke_reason = ?, revision = revision + 1 \
         WHERE plan_id = ? AND state IN ('pending', 'approved')",
    )
    .bind(revoker)
    .bind(now)
    .bind(reason)
    .bind(plan_id)
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    if res.rows_affected() != 1 {
        load_full_on(&mut tx, plan_id).await.map_err(load_error)?;
        return Err(err(StatusCode::CONFLICT, "the plan was already revoked"));
    }
    let revoked = sqlx::query("UPDATE deploy_dispatches SET revoked_at = ? WHERE plan_id = ?")
        .bind(now)
        .bind(plan_id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    if revoked.rows_affected() != 0 {
        sqlx::query(
            "UPDATE deploy_dispatch_targets SET delivery_ended = 'revoked' \
                     WHERE plan_id = ? AND published_at IS NULL AND delivery_ended IS NULL \
                     AND accepted_at IS NULL AND terminal_at IS NULL",
        )
        .bind(plan_id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    }
    let (record, row) = load_full_on(&mut tx, plan_id).await.map_err(load_error)?;
    tx.commit().await.map_err(db_error)?;
    if revoked.rows_affected() != 0 {
        crate::deploy_dispatch::wake();
    }
    with_dispatch(pool, record, row, now).await
}

/// Why a consume attempt failed.
#[derive(Debug, PartialEq, Eq)]
pub enum ConsumeError {
    /// Not approved / revoked / outside its window / digest or revision moved.
    NotConsumable,
    /// At least one (plan, target) pair was already applied.
    Replay,
    Storage,
}

/// Atomically consume an approved plan for its exact target set, recording one
/// ledger row per target. The conditional UPDATE both checks and takes the
/// write lock; the ledger's primary key makes a second application of any
/// (plan, target) pair impossible. Everything rolls back on any failure.
///
#[cfg(test)]
pub async fn consume_plan(
    pool: &SqlitePool,
    plan_id: &str,
    expected_digest: &ArtifactSha256,
    expected_revision: i64,
    exec_id: &str,
    now: i64,
) -> Result<Vec<String>, ConsumeError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| ConsumeError::Storage)?;
    let targets = consume_plan_on(
        &mut tx,
        plan_id,
        expected_digest,
        expected_revision,
        exec_id,
        now,
    )
    .await?;
    tx.commit().await.map_err(|_| ConsumeError::Storage)?;
    Ok(targets)
}

/// The caller owns the transaction; its outbox and this ledger commit together.
pub(crate) async fn consume_plan_on(
    conn: &mut sqlx::SqliteConnection,
    plan_id: &str,
    expected_digest: &ArtifactSha256,
    expected_revision: i64,
    exec_id: &str,
    now: i64,
) -> Result<Vec<String>, ConsumeError> {
    let res = sqlx::query(
        "UPDATE deploy_plans SET revision = revision + 1 \
         WHERE plan_id = ? AND state = 'approved' AND plan_digest = ? AND revision = ? \
         AND not_before <= ? AND expires_at > ?",
    )
    .bind(plan_id)
    .bind(String::from(*expected_digest))
    .bind(expected_revision)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(|_| ConsumeError::Storage)?;
    if res.rows_affected() != 1 {
        return Err(ConsumeError::NotConsumable);
    }
    let content: String = sqlx::query_scalar("SELECT content FROM deploy_plans WHERE plan_id = ?")
        .bind(plan_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| ConsumeError::Storage)?;
    let content: PlanContent =
        serde_json::from_str(&content).map_err(|_| ConsumeError::NotConsumable)?;
    if content.digest() != *expected_digest {
        return Err(ConsumeError::NotConsumable);
    }
    for pc in &content.targets {
        let r = sqlx::query(
            "INSERT INTO deploy_plan_applications (plan_id, pc_id, exec_id, applied_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(plan_id)
        .bind(pc)
        .bind(exec_id)
        .bind(now)
        .execute(&mut *conn)
        .await;
        match r {
            Ok(_) => {}
            Err(sqlx::Error::Database(d)) if d.is_unique_violation() => {
                return Err(ConsumeError::Replay);
            }
            Err(_) => return Err(ConsumeError::Storage),
        }
    }
    Ok(content.targets)
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn audit_event(sink: &AuditSink, caller: &Caller, who: &str, action: &str, plan: &PlanView) {
    if let Some(nats) = &sink.0 {
        audit::record(
            nats,
            who,
            action,
            Some(&plan.plan_id),
            Some(caller),
            serde_json::json!({
                "plan_digest": plan.plan_digest,
                "state": plan.state,
                "revision": plan.revision,
                "role": plan.content.role,
                "targets": plan.content.targets,
                "expires_at": plan.content.expires_at,
            }),
        )
        .await;
    }
}

pub async fn create(
    State(pool): State<SqlitePool>,
    State(sink): State<AuditSink>,
    State(catalog): State<ArtifactCatalog>,
    caller: Caller,
    Json(req): Json<CreatePlan>,
) -> Result<(StatusCode, Json<PlanView>), Error> {
    let who = actor(&caller)?;
    let view = create_plan_with_clock(&pool, &catalog, &who, &req, now).await?;
    audit_event(&sink, &caller, &who, "deploy_plan.create", &view).await;
    Ok((StatusCode::CREATED, Json(view)))
}

async fn with_dispatch(
    pool: &SqlitePool,
    record: PlanRecord,
    row: Row_,
    now: i64,
) -> Result<PlanView, Error> {
    let mut view = view_of(record, row, now);
    if !view.applied_targets.is_empty() {
        view.dispatch = crate::deploy_results::by_plan(pool, &view.plan_id, now)
            .await
            .map_err(db_error)?;
    }
    Ok(view)
}

pub async fn list(State(pool): State<SqlitePool>) -> Result<Json<Vec<PlanView>>, Error> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT plan_id FROM deploy_plans ORDER BY created_at DESC, plan_id")
            .fetch_all(&pool)
            .await
            .map_err(db_error)?;
    let n = now();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let (record, row) = load_full(&pool, &id).await.map_err(load_error)?;
        out.push(with_dispatch(&pool, record, row, n).await?);
    }
    Ok(Json(out))
}

pub async fn read(
    State(pool): State<SqlitePool>,
    Path(plan_id): Path<String>,
) -> Result<Json<PlanView>, Error> {
    let (record, row) = load_full(&pool, &plan_id).await.map_err(load_error)?;
    Ok(Json(with_dispatch(&pool, record, row, now()).await?))
}

pub async fn approve(
    State(pool): State<SqlitePool>,
    State(sink): State<AuditSink>,
    State(catalog): State<ArtifactCatalog>,
    Path(plan_id): Path<String>,
    caller: Caller,
    Json(req): Json<ApprovePlan>,
) -> Result<Json<PlanView>, Error> {
    let who = actor(&caller)?;
    let view = approve_plan_with_clock(&pool, &catalog, &plan_id, &who, &req, now).await?;
    crate::deployment_artifacts::wake();
    audit_event(&sink, &caller, &who, "deploy_plan.approve", &view).await;
    Ok(Json(view))
}

pub async fn revoke(
    State(pool): State<SqlitePool>,
    State(sink): State<AuditSink>,
    Path(plan_id): Path<String>,
    caller: Caller,
    body: axum::body::Bytes,
) -> Result<Json<PlanView>, Error> {
    let who = actor(&caller)?;
    // The body is optional (`{"reason": ".."}`); an empty one is a plain revoke.
    let reason = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<RevokePlan>(&body)
            .map_err(|e| err(StatusCode::BAD_REQUEST, format!("invalid revoke body: {e}")))?
            .reason
    };
    if reason.as_deref().is_some_and(|r| r.len() > 256) {
        return Err(err(StatusCode::BAD_REQUEST, "reason is at most 256 bytes"));
    }
    let view = revoke_plan(&pool, &plan_id, &who, reason.as_deref(), now()).await?;
    crate::deployment_artifacts::wake();
    audit_event(&sink, &caller, &who, "deploy_plan.revoke", &view).await;
    Ok(Json(view))
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared fixtures for the plan API, store and gate tests: a real SQLite
    //! database with the production migrations, the production plan routes with
    //! the production layers, and a valid typed backend plan.
    use super::*;
    use crate::api::app_artifacts::signed_plan_fixture;
    use async_nats::jetstream::object_store::ObjectInfo;
    use axum::body::Body;
    use axum::http::Request;
    use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity};
    use sqlx::sqlite::SqlitePoolOptions;
    use tower::ServiceExt;

    pub const NOW: i64 = 1_800_000_000;
    pub const ARTIFACT_BYTES: &[u8] = b"backend package bytes";

    static PUBLICATION: std::sync::LazyLock<(PlanArtifact, ObjectInfo)> =
        std::sync::LazyLock::new(|| {
            signed_plan_fixture(
                identity(),
                ArtifactIntegrity::of(ARTIFACT_BYTES),
                "committed-backend",
            )
        });

    #[derive(Clone)]
    pub struct TestState {
        pub pool: SqlitePool,
        pub sink: AuditSink,
        pub catalog: ArtifactCatalog,
    }
    impl FromRef<TestState> for SqlitePool {
        fn from_ref(s: &TestState) -> Self {
            s.pool.clone()
        }
    }
    impl FromRef<TestState> for AuditSink {
        fn from_ref(s: &TestState) -> Self {
            s.sink.clone()
        }
    }
    impl FromRef<TestState> for ArtifactCatalog {
        fn from_ref(s: &TestState) -> Self {
            s.catalog.clone()
        }
    }

    pub fn committed_info() -> ObjectInfo {
        PUBLICATION.1.clone()
    }

    /// Fixed catalog seeded with the committed publication matching [`artifact()`].
    pub fn catalog() -> ArtifactCatalog {
        ArtifactCatalog::fixed([committed_info()])
    }

    /// In-memory database (one connection) with the real migrations and agents
    /// `PC-a`, `pc-A` (distinct registered ids that differ only by case).
    pub async fn pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        seed_agents(&pool).await;
        pool
    }

    pub async fn seed_agents(pool: &SqlitePool) {
        for pc in ["PC-a", "pc-A"] {
            sqlx::query("INSERT INTO agents (pc_id, hostname) VALUES (?, ?)")
                .bind(pc)
                .bind(pc)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    pub fn identity() -> ArtifactIdentity {
        serde_json::from_value(serde_json::json!({
            "role": "backend", "version": "0.80.0", "os": "linux",
            "arch": "aarch64", "distro_abi": "musl", "format": "tar_gz"
        }))
        .unwrap()
    }

    pub fn artifact() -> PlanArtifact {
        PUBLICATION.0.clone()
    }

    /// A typed backend job. `auth` is the (plan id, digest) it names.
    pub fn job_json(auth: Option<(&str, &ArtifactSha256)>) -> serde_json::Value {
        let a = artifact();
        let mut job = serde_json::json!({
            "id": "deploy-backend",
            "version": "1.0.0",
            "require_approval": true,
            "execute": {
                "kind": "typed_operation",
                "payload_version": 1,
                "timeout": "10m",
                "run_as": "system",
                "operation": {"type": "deploy_backend", "spec": {
                    "artifact_identity": a.identity,
                    "package_object_key": "backend/0.80.0/linux-aarch64-musl.tar_gz",
                    "artifact_sha256": a.integrity.sha256,
                    "artifact_size_bytes": a.integrity.size_bytes,
                    "package_id": "com.kanade.package",
                    "manifest_sha256": a.manifest_sha256,
                    "preserve_config": true,
                    "require_db_backup": true,
                    "wipe_db": false,
                    "start_policy": "preserve",
                    "firewall": "preserve"
                }}
            }
        });
        if let Some((id, digest)) = auth {
            job["deploy_authorization"] = serde_json::json!({"plan_id": id, "plan_digest": digest});
        }
        job
    }

    pub fn manifest_of(job: &serde_json::Value) -> Manifest {
        kanade_shared::strict::from_json_slice(&serde_json::to_vec(job).unwrap()).unwrap()
    }

    /// The plan content a correct client would build for these inputs.
    pub fn content(plan_id: &str, targets: &[&str], now: i64) -> PlanContent {
        let job = manifest_of(&job_json(Some(("x", &ArtifactSha256::of(b"x")))));
        let typed = job.execute.typed().unwrap();
        let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
        PlanContent {
            record_version: PLAN_RECORD_VERSION,
            plan_id: plan_id.into(),
            job_id: job.id.clone(),
            job_manifest_digest: job_manifest_digest(&job).unwrap(),
            role: typed.operation.expected_role(),
            operation: typed.operation.clone(),
            artifact: artifact(),
            targets: PlanContent::normalize_targets(&targets).unwrap(),
            not_before: now - 10,
            expires_at: now + 3600,
            execution_policy: ExecutionPolicy::SingleUsePerTarget,
        }
    }

    /// A correct create request (and the job it carries) for `plan_id`.
    pub fn request(plan_id: &str, targets: &[&str], now: i64) -> serde_json::Value {
        let c = content(plan_id, targets, now);
        let digest = c.digest();
        serde_json::json!({
            "plan_id": plan_id,
            "plan_digest": digest,
            "job": job_json(Some((plan_id, &digest))),
            "artifact": c.artifact,
            "targets": targets,
            "not_before": c.not_before,
            "expires_at": c.expires_at,
            "execution_policy": "single_use_per_target",
        })
    }

    pub fn create_request(v: serde_json::Value) -> CreatePlan {
        serde_json::from_value(v).unwrap()
    }

    /// Production plan routes + the production Exec feature gate, using an
    /// explicit artifact catalog.
    pub fn router_with_catalog(pool: &SqlitePool, catalog: ArtifactCatalog) -> Router {
        routes::<TestState>()
            .with_state(TestState {
                pool: pool.clone(),
                sink: AuditSink(None),
                catalog,
            })
            .layer(axum::middleware::from_fn(crate::auth::require_features))
    }

    /// Production plan routes + the production Exec feature gate, seeded with
    /// the committed publication matching [`artifact()`].
    pub fn router(pool: &SqlitePool) -> Router {
        router_with_catalog(pool, catalog())
    }

    pub fn claims(sub: &str, role: &str, features: Option<Vec<&str>>) -> crate::auth::Claims {
        crate::auth::Claims {
            sub: sub.into(),
            exp: 4_102_444_800,
            aud: None,
            roles: vec![role.into()],
            allowed_features: features.map(|f| {
                f.into_iter()
                    .map(|k| serde_json::from_value(serde_json::json!(k)).unwrap())
                    .collect()
            }),
        }
    }

    /// Issue one request as `claims` (`None` = unauthenticated).
    pub async fn call(
        router: &Router,
        claims: Option<crate::auth::Claims>,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(match body {
                Some(b) => Body::from(serde_json::to_vec(&b).unwrap()),
                None => Body::empty(),
            })
            .unwrap();
        if let Some(c) = claims {
            req.extensions_mut().insert(c);
        }
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, value)
    }

    pub fn operator(sub: &str) -> Option<crate::auth::Claims> {
        Some(claims(sub, "operator", None))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::api::app_artifacts::signed_plan_fixture;
    use serde_json::json;

    #[tokio::test]
    async fn artifact_admission_rejects_missing_mismatched_and_unavailable_publications() {
        let db = pool().await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a"], NOW));
        let approval = ApprovePlan {
            plan_digest: req.plan_digest,
            revision: 0,
        };
        create_plan(&db, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        let other = create_request(request("plan-2", &["PC-a"], NOW));
        let info = committed_info();
        let key = info.name.clone();
        for case in 0..5 {
            catalog.remove(&key);
            match case {
                0 => {}
                1 => {
                    let mut broken = info.clone();
                    broken.size += 1;
                    catalog.insert(broken);
                }
                2 => {
                    let mut wrong = artifact();
                    wrong.integrity.sha256 = ArtifactSha256::of(b"wrong");
                    catalog.insert(signed_plan_fixture(wrong.identity, wrong.integrity, "wrong").1);
                }
                3 => {
                    let mut wrong = artifact();
                    wrong.integrity.size_bytes += 1;
                    catalog.insert(signed_plan_fixture(wrong.identity, wrong.integrity, "wrong").1);
                }
                _ => catalog.fail(&key, "unavailable"),
            }
            let (create_status, approve_status) = if case == 4 {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    StatusCode::SERVICE_UNAVAILABLE,
                )
            } else {
                (StatusCode::UNPROCESSABLE_ENTITY, StatusCode::CONFLICT)
            };
            assert_eq!(
                create_plan(&db, &catalog, "alice", &other, NOW)
                    .await
                    .unwrap_err()
                    .0,
                create_status
            );
            assert_eq!(
                approve_plan(&db, &catalog, "plan-1", "bob", &approval, NOW)
                    .await
                    .unwrap_err()
                    .0,
                approve_status
            );
            assert_eq!(
                load_record(&db, "plan-1").await.unwrap().state,
                PlanState::Pending
            );
            assert_eq!(
                load_record(&db, "plan-2").await.unwrap_err(),
                LoadError::Missing
            );
        }
        catalog.reset_lookups();
        assert_eq!(
            approve_plan(&db, &catalog, "plan-1", "bob", &approval, req.expires_at)
                .await
                .unwrap_err()
                .0,
            StatusCode::GONE
        );
        assert_eq!(catalog.lookup_count(), 0);
        catalog.insert(info);
        approve_plan(&db, &catalog, "plan-1", "bob", &approval, NOW)
            .await
            .unwrap();
        catalog.fail(&key, "unavailable");
        catalog.reset_lookups();
        assert_eq!(
            approve_plan(&db, &catalog, "plan-1", "bob", &approval, NOW)
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(catalog.lookup_count(), 0);
    }

    #[test]
    fn artifact_admission_rejects_different_identity_with_matching_integrity() {
        use crate::api::app_artifacts::{PlanArtifactAdmissionError, admit_plan_artifact};

        let expected = artifact();
        let mut other = expected.clone();
        other.identity = serde_json::from_value(json!({
            "role": "backend", "version": "0.80.1", "os": "linux",
            "arch": "aarch64", "distro_abi": "musl", "format": "tar_gz"
        }))
        .unwrap();
        let (other, info) = signed_plan_fixture(other.identity, other.integrity, "other-version");
        // The catalog indexes by identity-derived key, so exercise admission
        // directly rather than turning a different identity into a missing lookup.
        assert!(admit_plan_artifact(&other, Some(&info)).is_ok());
        assert_eq!(
            admit_plan_artifact(&expected, Some(&info)).unwrap_err(),
            PlanArtifactAdmissionError::IdentityMismatch
        );
    }

    #[tokio::test]
    async fn expiry_during_registration_precedes_artifact_refusal() {
        let db = pool().await;
        let catalog = ArtifactCatalog::fixed([]);
        let req = create_request(request("expires", &["PC-a"], NOW));
        let error = create_plan_with_clock(&db, &catalog, "alice", &req, || {
            if catalog.lookup_count() == 0 {
                NOW
            } else {
                req.expires_at
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(error.1.contains("expired"));
        assert_eq!(catalog.lookup_count(), 1);
        assert_eq!(
            load_record(&db, "expires").await.unwrap_err(),
            LoadError::Missing
        );
    }

    #[tokio::test]
    async fn artifact_lookup_cannot_extend_approval_validity() {
        use std::sync::{
            Arc,
            atomic::{AtomicI64, Ordering},
        };
        for (case, unavailable, seconds_before_expiry) in [
            ("successful lookup at expiry", false, 0),
            ("failed lookup at expiry", true, 0),
            ("successful lookup before expiry", false, 1),
        ] {
            let db = pool().await;
            let catalog = catalog();
            let req = create_request(request("plan-1", &["PC-a"], NOW));
            create_plan(&db, &catalog, "alice", &req, NOW)
                .await
                .unwrap();
            let now = Arc::new(AtomicI64::new(NOW));
            let clock = now.clone();
            let lookup_time = req.expires_at - seconds_before_expiry;
            catalog.set_on_lookup(move |_| {
                let clock = clock.clone();
                async move {
                    clock.store(lookup_time, Ordering::SeqCst);
                }
            });
            if unavailable {
                catalog.fail(
                    artifact().identity.app_package_key().unwrap(),
                    "unavailable",
                );
            }
            catalog.reset_lookups();
            let approval = ApprovePlan {
                plan_digest: req.plan_digest,
                revision: 0,
            };
            let result = approve_plan_with_clock(&db, &catalog, "plan-1", "bob", &approval, || {
                now.load(Ordering::SeqCst)
            })
            .await;
            assert_eq!(catalog.lookup_count(), 1, "{case}");
            let (record, row) = load_full(&db, "plan-1").await.unwrap();
            if seconds_before_expiry == 0 {
                assert_eq!(result.unwrap_err().0, StatusCode::GONE, "{case}");
                assert_eq!(record.state, PlanState::Pending, "{case}");
                assert_eq!(row.revision, 0, "{case}");
                assert_eq!(row.approved_at, None, "{case}");
            } else {
                assert_eq!(result.unwrap().approved_at, Some(lookup_time), "{case}");
                assert_eq!(record.state, PlanState::Approved, "{case}");
                assert_eq!(row.revision, 1, "{case}");
                assert_eq!(row.approved_at, Some(lookup_time), "{case}");
            }
        }
    }
    use sqlx::sqlite::SqlitePoolOptions;

    async fn create_ok(router: &Router, id: &str) -> serde_json::Value {
        let (s, v) = call(
            router,
            operator("alice"),
            "POST",
            "/api/deploy-plans",
            Some(request(
                id,
                &["PC-a", "pc-A"],
                chrono::Utc::now().timestamp(),
            )),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v
    }

    #[tokio::test]
    async fn authorized_lifecycle_over_the_real_router_and_database() {
        let pool = pool().await;
        let router = router(&pool);
        let created = create_ok(&router, "plan-1").await;
        assert_eq!(created["state"], "pending");
        assert_eq!(created["created_by"], "alice");
        assert_eq!(created["revision"], 0);
        assert_eq!(created["content"]["targets"], json!(["PC-a", "pc-A"]));
        let digest = created["plan_digest"].as_str().unwrap().to_owned();

        let (s, v) = call(
            &router,
            operator("bob"),
            "GET",
            "/api/deploy-plans/plan-1",
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["plan_digest"], digest);
        let (s, v) = call(&router, operator("bob"), "GET", "/api/deploy-plans", None).await;
        assert_eq!((s, v.as_array().unwrap().len()), (StatusCode::OK, 1));

        // The approver is the authenticated account, not anything in the body.
        let (s, v) = call(
            &router,
            operator("bob"),
            "POST",
            "/api/deploy-plans/plan-1/approve",
            Some(json!({"plan_digest": digest, "revision": 0})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["state"], "approved");
        assert_eq!(v["approved_by"], "bob");
        assert_eq!(v["revision"], 1);

        // Replaying the approval, or approving a different revision, fails.
        let (s, _) = call(
            &router,
            operator("bob"),
            "POST",
            "/api/deploy-plans/plan-1/approve",
            Some(json!({"plan_digest": digest, "revision": 0})),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        let (s, v) = call(
            &router,
            operator("carol"),
            "POST",
            "/api/deploy-plans/plan-1/revoke",
            Some(json!({"reason": "wrong window"})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["state"], "revoked");
        assert_eq!(v["revoked_by"], "carol");
        assert_eq!(v["revoke_reason"], "wrong window");
        // Approval history survives revocation.
        assert_eq!(v["approved_by"], "bob");

        // A revoked plan cannot be approved again, nor revoked twice.
        let (s, _) = call(
            &router,
            operator("bob"),
            "POST",
            "/api/deploy-plans/plan-1/approve",
            Some(json!({"plan_digest": digest, "revision": 2})),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, _) = call(
            &router,
            operator("carol"),
            "POST",
            "/api/deploy-plans/plan-1/revoke",
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        let (s, _) = call(
            &router,
            operator("bob"),
            "GET",
            "/api/deploy-plans/missing",
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn identity_and_permission_come_from_the_authenticated_context() {
        let pool = pool().await;
        let router = router(&pool);
        create_ok(&router, "plan-1").await;
        let digest = load_record(&pool, "plan-1").await.unwrap().stored_digest;
        let approve_body = json!({"plan_digest": digest, "revision": 0});
        let create_body = request("plan-2", &["PC-a"], chrono::Utc::now().timestamp());

        let viewer = Some(claims("v", "viewer", None));
        let no_exec = Some(claims("o", "operator", Some(vec!["jobs"])));
        let with_exec = Some(claims("o", "operator", Some(vec!["exec"])));
        for (who, expect) in [
            (None, StatusCode::FORBIDDEN),
            (viewer, StatusCode::FORBIDDEN),
            (no_exec, StatusCode::FORBIDDEN),
        ] {
            for (method, uri, body) in [
                ("GET", "/api/deploy-plans", None),
                ("GET", "/api/deploy-plans/plan-1", None),
                ("POST", "/api/deploy-plans", Some(create_body.clone())),
                (
                    "POST",
                    "/api/deploy-plans/plan-1/approve",
                    Some(approve_body.clone()),
                ),
                ("POST", "/api/deploy-plans/plan-1/revoke", None),
            ] {
                let (s, _) = call(&router, who.clone(), method, uri, body).await;
                assert_eq!(
                    s,
                    expect,
                    "{method} {uri} as {:?}",
                    who.as_ref().map(|c| &c.roles)
                );
            }
        }
        // Nothing changed for the refused callers.
        let rec = load_record(&pool, "plan-1").await.unwrap();
        assert_eq!(rec.state, PlanState::Pending);
        assert!(load_record(&pool, "plan-2").await.is_err());
        // A feature-restricted operator who *does* hold exec may act.
        let (s, _) = call(
            &router,
            with_exec,
            "POST",
            "/api/deploy-plans/plan-1/approve",
            Some(approve_body.clone()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // A caller-asserted approval or actor is rejected outright, and the
        // handler-level check also refuses a Caller with no operator standing
        // even if a route layer were missing.
        let mut asserted = request("plan-3", &["PC-a"], chrono::Utc::now().timestamp());
        asserted["approved"] = json!(true);
        let (s, _) = call(
            &router,
            operator("a"),
            "POST",
            "/api/deploy-plans",
            Some(asserted),
        )
        .await;
        assert!(s.is_client_error(), "{s}");
        let mut with_actor = approve_body;
        with_actor["approved_by"] = json!("admin");
        let (s, _) = call(
            &router,
            operator("a"),
            "POST",
            "/api/deploy-plans/plan-1/approve",
            Some(with_actor),
        )
        .await;
        assert!(s.is_client_error(), "{s}");
        assert!(actor(&Caller::default()).is_err());
        assert!(
            actor(&Caller {
                sub: Some("x".into()),
                operator: true,
                exec_feature: false,
                source: None
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn create_refuses_altered_or_inconsistent_content() {
        let pool = pool().await;
        let router = router(&pool);
        let now = chrono::Utc::now().timestamp();
        let post = |body: serde_json::Value| {
            let router = router.clone();
            async move {
                call(
                    &router,
                    operator("a"),
                    "POST",
                    "/api/deploy-plans",
                    Some(body),
                )
                .await
            }
        };

        let good = request("plan-ok", &["PC-a", "pc-A"], now);
        // Caller-supplied digest that is not the content's digest.
        let mut b = good.clone();
        b["plan_digest"] = json!(ArtifactSha256::of(b"forged"));
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // Targets changed after the digest was computed (case differs).
        let mut b = good.clone();
        b["targets"] = json!(["pc-a", "pc-A"]);
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // Duplicate targets are rejected, not silently de-duplicated.
        let mut b = request("plan-dup", &["PC-a"], now);
        b["targets"] = json!(["PC-a", "PC-a"]);
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // Unregistered target, and a case-different spelling of a registered one.
        let (s, v) = post(request("plan-un", &["PC-a", "PC-A"], now)).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v.as_str().unwrap().contains("PC-A"));
        // Artifact altered: the operation no longer matches the expected artifact.
        let mut b = good.clone();
        b["artifact"]["integrity"]["size_bytes"] = json!(22);
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // The job names another plan / digest, or a different job body.
        let mut b = good.clone();
        b["job"]["deploy_authorization"]["plan_id"] = json!("other");
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        let mut b = good.clone();
        b["job"]["deploy_authorization"]["plan_digest"] = json!(ArtifactSha256::of(b"z"));
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // A job edited after the digest was made changes the job digest.
        let mut b = good.clone();
        b["job"]["version"] = json!("1.0.1");
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // Shell jobs are not plan subjects.
        let mut b = good.clone();
        b["job"] = json!({"id": "j", "version": "1.0.0",
            "execute": {"shell": "sh", "script": "x", "timeout": "30s"}});
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        // Unbounded / already-expired validity.
        let mut b = good.clone();
        b["expires_at"] = json!(now - 1);
        assert_eq!(post(b).await.0, StatusCode::BAD_REQUEST);
        let mut far = request("plan-far", &["PC-a"], now);
        far["expires_at"] = json!(now + MAX_PLAN_VALIDITY_SECS + 100);
        far["not_before"] = json!(now);
        assert_eq!(post(far).await.0, StatusCode::BAD_REQUEST);
        // Unknown field / unsupported policy.
        let mut b = good.clone();
        b["execution_policy"] = json!("repeat");
        assert!(post(b).await.0.is_client_error());
        // None of the above stored anything.
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy_plans")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);

        // The good request works once; plan ids are never reused or edited.
        assert_eq!(post(good.clone()).await.0, StatusCode::CREATED);
        assert_eq!(post(good).await.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn approval_is_bound_to_the_reviewed_digest_revision_and_validity() {
        let pool = pool().await;
        let catalog = catalog();
        let now = NOW;
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], now));
        let view = create_plan(&pool, &catalog, "alice", &req, now)
            .await
            .unwrap();
        let digest = ArtifactSha256::try_from(view.plan_digest.clone()).unwrap();

        let wrong_digest = ApprovePlan {
            plan_digest: ArtifactSha256::of(b"other"),
            revision: 0,
        };
        let e = approve_plan(&pool, &catalog, "plan-1", "bob", &wrong_digest, now)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT);
        let wrong_rev = ApprovePlan {
            plan_digest: digest,
            revision: 7,
        };
        let e = approve_plan(&pool, &catalog, "plan-1", "bob", &wrong_rev, now)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT);
        let ok = ApprovePlan {
            plan_digest: digest,
            revision: 0,
        };
        // Expired plans cannot be approved.
        let e = approve_plan(&pool, &catalog, "plan-1", "bob", &ok, now + 3600)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::GONE);
        let rec = load_record(&pool, "plan-1").await.unwrap();
        assert_eq!(rec.state, PlanState::Pending, "refusals changed nothing");
        let v = approve_plan(&pool, &catalog, "plan-1", "bob", &ok, now)
            .await
            .unwrap();
        assert_eq!(v.state, PlanState::Approved);
        assert!(!v.expired);
        let later = approve_plan(&pool, &catalog, "plan-1", "bob", &ok, now)
            .await
            .unwrap_err();
        assert_eq!(later.0, StatusCode::CONFLICT);
        // Read-side expiry is derived from the clock, not stored.
        let (rec, row) = load_full(&pool, "plan-1").await.unwrap();
        assert!(view_of(rec, row, now + 3600).expired);

        // Missing plan.
        let e = approve_plan(&pool, &catalog, "nope", "bob", &ok, now)
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_tampered_record_is_reported_never_trusted_or_approved() {
        let pool = pool().await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], NOW));
        let view = create_plan(&pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
        // Someone widens the stored targets without recomputing the digest.
        let content: String = sqlx::query_scalar("SELECT content FROM deploy_plans")
            .fetch_one(&pool)
            .await
            .unwrap();
        let widened = content.replace("\"PC-a\"", "\"PC-a\",\"PC-evil\"");
        assert_ne!(widened, content);
        assert!(
            sqlx::query("UPDATE deploy_plans SET content = ?")
                .bind(&widened)
                .execute(&pool)
                .await
                .is_err()
        );
        // Simulate a corrupt database predating the guard; read-side integrity
        // checks remain a separate defense.
        sqlx::query("DROP TRIGGER deploy_plan_immutable")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TRIGGER deploy_plan_transition")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE deploy_plans SET content = ?")
            .bind(widened)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            load_record(&pool, "plan-1").await,
            Err(LoadError::Corrupt(_))
        ));
        let e = approve_plan(
            &pool,
            &catalog,
            "plan-1",
            "bob",
            &ApprovePlan {
                plan_digest: digest,
                revision: 0,
            },
            NOW,
        )
        .await
        .unwrap_err();
        assert_eq!(e.0, StatusCode::INTERNAL_SERVER_ERROR);
        let state: String = sqlx::query_scalar("SELECT state FROM deploy_plans")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "pending");
    }

    #[tokio::test]
    async fn the_schema_makes_contradictory_approval_state_unrepresentable() {
        let pool = pool().await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], NOW));
        create_plan(&pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        for bad in [
            // approved without an approver
            "UPDATE deploy_plans SET state = 'approved'",
            // approver without a timestamp
            "UPDATE deploy_plans SET approved_by = 'x'",
            // pending but carrying an approval
            "UPDATE deploy_plans SET approved_by = 'x', approved_at = 1",
            // revoked without a revoker
            "UPDATE deploy_plans SET state = 'revoked'",
            // approved while also revoked
            "UPDATE deploy_plans SET state = 'approved', approved_by = 'x', approved_at = 1, \
             revoked_by = 'y', revoked_at = 2",
            // unknown state
            "UPDATE deploy_plans SET state = 'applied'",
            // empty approver identity
            "UPDATE deploy_plans SET state = 'approved', approved_by = '', approved_at = 1",
            // agent plans do not exist
            "UPDATE deploy_plans SET role = 'agent'",
            // empty validity window
            "UPDATE deploy_plans SET expires_at = not_before",
        ] {
            assert!(
                sqlx::query(bad).execute(&pool).await.is_err(),
                "accepted: {bad}"
            );
        }
        // Coherent transitions are accepted.
        sqlx::query(
            "UPDATE deploy_plans SET state = 'approved', approved_by = 'x', approved_at = 1, revision = revision + 1",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE deploy_plans SET state = 'revoked', revoked_by = 'y', revoked_at = 2, revision = revision + 1")
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn triggers_protect_bindings_transitions_and_approval_history() {
        let pool = pool().await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], NOW));
        let view = create_plan(&pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        for change in [
            "plan_id = 'other'",
            "record_version = 2",
            "plan_digest = printf('%064d', 0)",
            "content = '{}'",
            "job_manifest = '{}'",
            "job_id = 'other'",
            "role = 'cli'",
            "not_before = not_before - 1",
            "expires_at = expires_at + 1",
            "created_by = 'mallory'",
            "created_at = created_at + 1",
        ] {
            let sql = format!(
                "UPDATE deploy_plans SET {change}, state = 'approved', approved_by = 'bob', approved_at = 1, revision = revision + 1"
            );
            // Only the fixed SQL fragments in this test enter this string.
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .execute(&pool)
                    .await
                    .is_err(),
                "{sql}"
            );
        }
        for bad in [
            "UPDATE deploy_plans SET revision = revision + 1",
            "UPDATE deploy_plans SET state = 'approved', approved_by = 'bob', approved_at = 1",
            "UPDATE deploy_plans SET state = 'revoked', revoked_by = 'carol', revoked_at = 1, approved_by = 'bob', approved_at = 1, revision = revision + 1",
        ] {
            assert!(sqlx::query(bad).execute(&pool).await.is_err(), "{bad}");
        }
        let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
        approve_plan(
            &pool,
            &catalog,
            "plan-1",
            "bob",
            &ApprovePlan {
                plan_digest: digest,
                revision: 0,
            },
            NOW,
        )
        .await
        .unwrap();
        for change in [
            "state = 'pending', approved_by = NULL, approved_at = NULL",
            "approved_by = 'mallory'",
            "approved_at = approved_at + 1",
            "state = 'revoked', revoked_by = 'carol', revoked_at = 2, approved_by = NULL, approved_at = NULL",
        ] {
            let sql = format!("UPDATE deploy_plans SET {change}, revision = revision + 1");
            // Only the fixed SQL fragments in this test enter this string.
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .execute(&pool)
                    .await
                    .is_err(),
                "{sql}"
            );
        }
        revoke_plan(&pool, "plan-1", "carol", None, NOW)
            .await
            .unwrap();
        for change in [
            "state = 'approved', revoked_by = NULL, revoked_at = NULL",
            "revoked_by = 'mallory'",
            "revoked_at = revoked_at + 1",
            "revoke_reason = 'rewritten'",
        ] {
            let sql = format!("UPDATE deploy_plans SET {change}, revision = revision + 1");
            // Only the fixed SQL fragments in this test enter this string.
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .execute(&pool)
                    .await
                    .is_err(),
                "{sql}"
            );
        }
    }

    /// File-backed database with several connections, so the races below are
    /// real contention on SQLite's write lock rather than a single connection.
    async fn shared_pool(dir: &tempfile::TempDir) -> SqlitePool {
        let path = dir.path().join("plans.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .busy_timeout(std::time::Duration::from_secs(30)),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        seed_agents(&pool).await;
        pool
    }

    #[tokio::test]
    async fn sqlite_write_lock_wait_cannot_extend_registration_validity() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(&dir).await;
        let catalog = catalog();
        let req = create_request(request("expires", &["PC-a"], NOW));
        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (checked, after_lookup) = tokio::sync::oneshot::channel();
        let checked = Cell::new(Some(checked));
        let now = Cell::new(NOW);
        let registration = create_plan_with_clock(&pool, &catalog, "alice", &req, || {
            if catalog.lookup_count() == 1
                && let Some(checked) = checked.take()
            {
                checked.send(()).unwrap();
            }
            now.get()
        });
        tokio::pin!(registration);

        tokio::select! {
            result = &mut registration => panic!("registration finished before release: {result:?}"),
            result = after_lookup => result.unwrap(),
        }
        now.set(req.expires_at);
        writer.rollback().await.unwrap();

        let error = registration.await.unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(error.1.contains("already expired"));
        assert_eq!(
            load_record(&pool, "expires").await.unwrap_err(),
            LoadError::Missing
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_approvals_have_exactly_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(&dir).await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], NOW));
        let view = create_plan(&pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let pool = pool.clone();
                let catalog = catalog.clone();
                tokio::spawn(async move {
                    approve_plan(
                        &pool,
                        &catalog,
                        "plan-1",
                        &format!("approver-{i}"),
                        &ApprovePlan {
                            plan_digest: digest,
                            revision: 0,
                        },
                        NOW,
                    )
                    .await
                })
            })
            .collect();
        let mut wins = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(_) => wins += 1,
                Err(e) => assert_eq!(e.0, StatusCode::CONFLICT),
            }
        }
        assert_eq!(wins, 1);
        let rec = load_record(&pool, "plan-1").await.unwrap();
        assert_eq!(rec.state, PlanState::Approved);
        assert!(rec.approved_by.unwrap().starts_with("approver-"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_approve_and_revoke_never_leave_an_ambiguous_record() {
        for round in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let pool = shared_pool(&dir).await;
            let catalog = catalog();
            let id = format!("plan-{round}");
            let req = create_request(request(&id, &["PC-a", "pc-A"], NOW));
            let view = create_plan(&pool, &catalog, "alice", &req, NOW)
                .await
                .unwrap();
            let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
            let (p1, p2, id1, id2) = (pool.clone(), pool.clone(), id.clone(), id.clone());
            let approve = tokio::spawn(async move {
                approve_plan(
                    &p1,
                    &catalog,
                    &id1,
                    "bob",
                    &ApprovePlan {
                        plan_digest: digest,
                        revision: 0,
                    },
                    NOW,
                )
                .await
            });
            let revoke =
                tokio::spawn(async move { revoke_plan(&p2, &id2, "carol", None, NOW).await });
            let (a, r) = (approve.await.unwrap(), revoke.await.unwrap());
            // Revoke always lands (a pending or approved plan is revocable).
            assert!(r.is_ok(), "{r:?}");
            let rec = load_record(&pool, &id).await.unwrap();
            assert_eq!(rec.state, PlanState::Revoked, "revocation must be final");
            assert_eq!(rec.revoked_by.as_deref(), Some("carol"));
            // Approval either happened first (recorded) or lost cleanly.
            match a {
                Ok(_) => assert_eq!(rec.approved_by.as_deref(), Some("bob")),
                Err(e) => {
                    assert_eq!(e.0, StatusCode::CONFLICT);
                    assert_eq!(rec.approved_by, None);
                }
            }
        }
    }

    async fn approved_plan(pool: &SqlitePool, id: &str) -> (ArtifactSha256, i64) {
        let catalog = catalog();
        let req = create_request(request(id, &["PC-a", "pc-A"], NOW));
        let view = create_plan(pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
        let v = approve_plan(
            pool,
            &catalog,
            id,
            "bob",
            &ApprovePlan {
                plan_digest: digest,
                revision: 0,
            },
            NOW,
        )
        .await
        .unwrap();
        (digest, v.revision)
    }

    #[tokio::test]
    async fn consume_is_single_use_and_rolls_back_atomically() {
        let pool = pool().await;
        let (digest, rev) = approved_plan(&pool, "plan-1").await;
        // Wrong digest / revision / outside the window cannot consume.
        assert_eq!(
            consume_plan(&pool, "plan-1", &ArtifactSha256::of(b"x"), rev, "e1", NOW).await,
            Err(ConsumeError::NotConsumable)
        );
        assert_eq!(
            consume_plan(&pool, "plan-1", &digest, rev + 1, "e1", NOW).await,
            Err(ConsumeError::NotConsumable)
        );
        assert_eq!(
            consume_plan(&pool, "plan-1", &digest, rev, "e1", NOW + 3600).await,
            Err(ConsumeError::NotConsumable)
        );
        assert_eq!(
            consume_plan(&pool, "plan-1", &digest, rev, "e1", NOW - 11).await,
            Err(ConsumeError::NotConsumable),
            "before not_before"
        );
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy_plan_applications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "refusals recorded nothing");

        let targets = consume_plan(&pool, "plan-1", &digest, rev, "e1", NOW)
            .await
            .unwrap();
        assert_eq!(targets, vec!["PC-a".to_owned(), "pc-A".to_owned()]);
        // Replay with the fresh revision: the ledger refuses and nothing moves.
        let rev2: i64 = sqlx::query_scalar("SELECT revision FROM deploy_plans")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rev2, rev + 1);
        assert_eq!(
            consume_plan(&pool, "plan-1", &digest, rev2, "e2", NOW).await,
            Err(ConsumeError::Replay)
        );
        let rev3: i64 = sqlx::query_scalar("SELECT revision FROM deploy_plans")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rev3, rev2, "the failed replay rolled back");
        // The gate sees the ledger.
        assert_eq!(
            load_record(&pool, "plan-1")
                .await
                .unwrap()
                .applied_targets
                .len(),
            2
        );

        // A partially-applied ledger row (hand edit) makes consumption fail as a
        // whole instead of applying to the rest.
        let (digest, rev) = approved_plan(&pool, "plan-2").await;
        sqlx::query(
            "INSERT INTO deploy_plan_applications (plan_id, pc_id, exec_id, applied_at) \
             VALUES ('plan-2', 'pc-A', 'old', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            consume_plan(&pool, "plan-2", &digest, rev, "e3", NOW).await,
            Err(ConsumeError::Replay)
        );
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM deploy_plan_applications WHERE plan_id = 'plan-2'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "no partial application");
    }

    #[tokio::test]
    async fn pending_and_revoked_plans_cannot_be_consumed() {
        let pool = pool().await;
        let catalog = catalog();
        let req = create_request(request("plan-1", &["PC-a", "pc-A"], NOW));
        let view = create_plan(&pool, &catalog, "alice", &req, NOW)
            .await
            .unwrap();
        let digest = ArtifactSha256::try_from(view.plan_digest).unwrap();
        assert_eq!(
            consume_plan(&pool, "plan-1", &digest, 0, "e", NOW).await,
            Err(ConsumeError::NotConsumable)
        );
        let (digest, rev) = approved_plan(&pool, "plan-2").await;
        revoke_plan(&pool, "plan-2", "carol", None, NOW)
            .await
            .unwrap();
        assert_eq!(
            consume_plan(&pool, "plan-2", &digest, rev + 1, "e", NOW).await,
            Err(ConsumeError::NotConsumable)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_consumption_and_revocation_have_one_consistent_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(&dir).await;
        let (digest, rev) = approved_plan(&pool, "plan-1").await;
        let mut tasks = Vec::new();
        for i in 0..6 {
            let pool = pool.clone();
            tasks.push(tokio::spawn(async move {
                consume_plan(&pool, "plan-1", &digest, rev, &format!("e{i}"), NOW)
                    .await
                    .is_ok()
            }));
        }
        let revoke = {
            let pool = pool.clone();
            tokio::spawn(async move {
                revoke_plan(&pool, "plan-1", "carol", None, NOW)
                    .await
                    .is_ok()
            })
        };
        let mut consumed = 0;
        for t in tasks {
            consumed += usize::from(t.await.unwrap());
        }
        assert!(revoke.await.unwrap());
        assert!(
            consumed <= 1,
            "a plan is consumed at most once ({consumed})"
        );
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy_plan_applications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 2 * consumed as i64, "ledger rows match the winners");
    }

    #[tokio::test]
    async fn deploy_plan_routes_map_to_the_exec_feature_only() {
        use crate::api::feature_for_path;
        use kanade_shared::feature::Feature;
        for p in [
            "/api/deploy-plans",
            "/api/deploy-plans/{plan_id}",
            "/api/deploy-plans/{plan_id}/approve",
            "/api/deploy-plans/{plan_id}/revoke",
        ] {
            assert_eq!(feature_for_path(p), Some(Feature::Exec), "{p}");
        }
    }
}
