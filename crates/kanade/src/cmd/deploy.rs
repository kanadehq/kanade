//! `kanade deploy` — deployment plans (SPEC §2.13.8.4 Task 7, #1728).
//!
//! `plan` and `status` are inspection tools over the typed plan contract in
//! `kanade_shared::deploy_plan` and the backend plan API
//! (`/api/deploy-plans`); `apply` is the one command here that writes:
//!
//! - `plan` builds and verifies a plan locally; it registers nothing unless
//!   `--register` is given, and a registered plan is only `pending`: it gives
//!   no delivery authority.
//! - `status` reads a stored plan, re-verifies its digest / job binding, and
//!   shows approval, validity, consumption and recorded dispatch as independent facts.
//! - `apply` verifies a stored admin CLI plan the way `status` does, approves
//!   it only when `--approve` is given, dispatches it through
//!   `POST /api/deploy-plans/{id}/dispatch` and waits for the result.
//!
//! Dispatch and verification status are reported by the backend, not
//! independently verified by the CLI.

use crate::term;
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::deploy_plan::{
    ExecutionPolicy, MAX_PLAN_VALIDITY_SECS, PLAN_RECORD_VERSION, PlanArtifact, PlanContent,
    PlanState, job_manifest_digest,
};
use kanade_shared::manifest::Manifest;
use kanade_shared::typed_operation::DeployAuthorizationRef;
use kanade_shared::typed_operation::TypedOperation;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Args, Debug)]
pub struct DeployArgs {
    #[command(subcommand)]
    pub sub: DeploySub,
}

#[derive(Subcommand, Debug)]
pub enum DeploySub {
    /// Build and verify a deployment plan locally (read-only). With
    /// `--register` the plan is stored as `pending`; that grants no delivery
    /// authority and nothing is delivered.
    Plan(PlanArgs),
    /// Show a stored plan: digest verification, approval, validity, recorded
    /// consumption, and any dispatch status reported by the backend.
    ///
    /// Exit zero means the plan passed integrity checks, not that deployment
    /// succeeded. Automation should inspect `dispatch.status` in `--json`.
    Status(StatusArgs),
    /// Dispatch an admin CLI plan and wait for the result.
    ///
    /// Verifies the stored plan exactly as `status` does first. A `pending`
    /// plan is approved only with `--approve`; a revoked or expired plan is
    /// refused. Exit zero means every target reported `installed_verified`
    /// (or, with `--no-wait`, only that the dispatch was accepted).
    Apply(ApplyArgs),
}

#[derive(Args, Debug)]
pub struct PlanArgs {
    /// Typed job manifest (YAML or JSON) without `deploy_authorization`; the
    /// plan id and digest are filled in from this plan.
    #[arg(long)]
    pub job: PathBuf,
    /// JSON file with the immutable artifact the plan is for:
    /// `{identity, integrity, manifest_sha256}`. Nothing is resolved
    /// dynamically (no `latest`).
    #[arg(long)]
    pub artifact: PathBuf,
    /// Exact registered pc_id (case-sensitive). Repeat for several targets.
    #[arg(long = "pc", required = true)]
    pub pcs: Vec<String>,
    /// Plan id (`A-Za-z0-9._-`, 1..=128). Default: a fresh random id.
    #[arg(long)]
    pub plan_id: Option<String>,
    /// Start of validity, unix seconds. Default: now.
    #[arg(long)]
    pub not_before: Option<i64>,
    /// Validity length from `not_before` (e.g. 1h, 30m). At most 24h.
    #[arg(long, default_value = "1h")]
    pub valid_for: String,
    /// Register as `pending` only if the committed signed publication matches
    /// the planned artifact and manifest digest. Grants no delivery authority.
    #[arg(long)]
    pub register: bool,
    /// Machine-readable output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Plan id, not an execution id.
    pub plan_id: String,
    /// Machine-readable output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ApplyArgs {
    /// Plan id, not an execution id.
    pub plan_id: String,
    /// Approve a `pending` plan at the digest and revision shown, then
    /// dispatch it. Without it a pending plan is refused: approval is never
    /// implied.
    #[arg(long)]
    pub approve: bool,
    /// Do not ask for confirmation. Required when stdin is not a terminal.
    #[arg(long)]
    pub yes: bool,
    /// Return once the dispatch is accepted. That is not a successful
    /// deployment; follow it with `deploy status`.
    #[arg(long)]
    pub no_wait: bool,
    /// One final machine-readable document on stdout; progress on stderr.
    #[arg(long)]
    pub json: bool,
}

pub async fn execute(backend_url: &str, args: DeployArgs) -> Result<()> {
    let base = backend_url.trim_end_matches('/');
    match args.sub {
        DeploySub::Apply(a) => {
            apply_with(
                base,
                a,
                || chrono::Utc::now().timestamp(),
                &PACE,
                confirm_on_terminal,
                interrupted(),
            )
            .await
        }
        DeploySub::Plan(a) => plan(base, a, chrono::Utc::now().timestamp()).await,
        DeploySub::Status(a) => status(base, a, chrono::Utc::now().timestamp()).await,
    }
}

// ---------------------------------------------------------------------------
// plan
// ---------------------------------------------------------------------------

/// A locally built and verified plan.
#[derive(Debug)]
pub struct BuiltPlan {
    pub content: PlanContent,
    pub job: Manifest,
    pub digest: ArtifactSha256,
    /// The exact `POST /api/deploy-plans` body.
    pub request: Value,
}

pub struct PlanInput<'a> {
    pub job_text: &'a str,
    pub artifact: PlanArtifact,
    pub pcs: &'a [String],
    pub plan_id: String,
    pub not_before: i64,
    pub valid_for_secs: i64,
}

/// Build the plan the way the backend will re-derive it. Pure: the clock is
/// an argument.
pub fn build_plan(input: &PlanInput<'_>, now: i64) -> Result<BuiltPlan> {
    let mut job: Manifest = kanade_shared::strict::from_yaml_str(input.job_text)
        .map_err(|e| anyhow::anyhow!("invalid job manifest: {e}"))?;
    let typed = job
        .execute
        .typed()
        .context("the job must be a typed_operation job")?
        .clone();
    // The plan digests the job without its authorization reference.
    let job_digest = job_manifest_digest(&job).map_err(anyhow::Error::msg)?;
    let expires_at = input
        .not_before
        .checked_add(input.valid_for_secs)
        .context("validity overflows")?;
    let content = PlanContent {
        record_version: PLAN_RECORD_VERSION,
        plan_id: input.plan_id.clone(),
        job_id: job.id.clone(),
        job_manifest_digest: job_digest,
        role: typed.operation.expected_role(),
        operation: typed.operation,
        artifact: input.artifact.clone(),
        targets: PlanContent::normalize_targets(input.pcs).map_err(anyhow::Error::msg)?,
        not_before: input.not_before,
        expires_at,
        execution_policy: ExecutionPolicy::SingleUsePerTarget,
    };
    content.validate().map_err(anyhow::Error::msg)?;
    if expires_at <= now {
        bail!("the plan would already be expired");
    }
    if expires_at - now > MAX_PLAN_VALIDITY_SECS {
        bail!("expires_at is more than {MAX_PLAN_VALIDITY_SECS}s in the future");
    }
    let digest = content.digest();
    job.deploy_authorization = Some(DeployAuthorizationRef {
        plan_id: content.plan_id.clone(),
        plan_digest: digest,
    });
    job.validate().map_err(anyhow::Error::msg)?;
    content.verify_job(&job).map_err(anyhow::Error::msg)?;
    let request = json!({
        "plan_id": content.plan_id,
        "plan_digest": digest,
        "job": serde_json::to_value(&job)?,
        "artifact": content.artifact,
        "targets": content.targets,
        "not_before": content.not_before,
        "expires_at": content.expires_at,
        "execution_policy": content.execution_policy,
    });
    Ok(BuiltPlan {
        content,
        job,
        digest,
        request,
    })
}

async fn plan(base: &str, a: PlanArgs, now: i64) -> Result<()> {
    let job_text = std::fs::read_to_string(&a.job)
        .with_context(|| format!("read job manifest {}", a.job.display()))?;
    let artifact_text = std::fs::read_to_string(&a.artifact)
        .with_context(|| format!("read artifact file {}", a.artifact.display()))?;
    let artifact: PlanArtifact = serde_json::from_str(&artifact_text)
        .context("artifact file is not a valid {identity, integrity, manifest_sha256} object")?;
    let valid_for = humantime::parse_duration(&a.valid_for)
        .with_context(|| format!("invalid --valid-for {:?}", a.valid_for))?;
    let built = build_plan(
        &PlanInput {
            job_text: &job_text,
            artifact,
            pcs: &a.pcs,
            plan_id: a
                .plan_id
                .unwrap_or_else(|| format!("plan-{}", uuid::Uuid::new_v4().simple())),
            not_before: a.not_before.unwrap_or(now),
            valid_for_secs: i64::try_from(valid_for.as_secs()).context("--valid-for too large")?,
        },
        now,
    )?;

    let registered = if a.register {
        let view = register(base, &built).await?;
        let assessment = assess(&view, &built.content.plan_id, now);
        if view.plan_digest != String::from(built.digest) {
            bail!(
                "the backend returned a different digest for plan_id={} plan_digest={}; check `kanade deploy status {}` before retrying",
                built.content.plan_id,
                String::from(built.digest),
                built.content.plan_id
            );
        }
        Some((view, assessment))
    } else {
        None
    };

    if a.json {
        let mut out = plan_json(&built, now);
        if let Some((view, assessment)) = &registered {
            out["registered"] = status_json(view, assessment, now);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!("{}", plan_text(&built));
        match &registered {
            None => println!(
                "registration: NOT registered (dry run; pass --register to store it as pending)"
            ),
            Some((view, assessment)) => {
                println!("registration: registered as pending (grants no delivery authority)");
                print!("{}", status_text(view, assessment, now));
            }
        }
    }
    if let Some((_, assessment)) = &registered
        && !assessment.problems.is_empty()
    {
        bail!(
            "the stored plan failed verification: {}",
            assessment.problems.join("; ")
        );
    }
    Ok(())
}

async fn register(base: &str, built: &BuiltPlan) -> Result<PlanView> {
    let unknown_outcome = || {
        format!(
            "registration outcome unknown for plan_id={} plan_digest={}; check `kanade deploy status {}` before retrying",
            built.content.plan_id,
            String::from(built.digest),
            built.content.plan_id
        )
    };
    let url = format!("{base}/api/deploy-plans");
    let resp = crate::http_client::authed_client()?
        .post(&url)
        .json(&built.request)
        .send()
        .await
        .with_context(|| format!("POST {url}"))
        .with_context(unknown_outcome)?;
    if resp.status().is_client_error() {
        let what = format!(
            "register plan_id={} plan_digest={}",
            built.content.plan_id,
            String::from(built.digest)
        );
        return parse_view(resp, &what).await;
    }
    parse_view(resp, "register plan")
        .await
        .with_context(unknown_outcome)
}

/// What a plan check established locally and what only the backend can.
const UNVERIFIED_BY_CLI: [&str; 4] = [
    "targets are registered agents (checked by the backend at registration)",
    "committed publication matches the planned identity, artifact digest and size, and signed manifest digest (checked by the backend at registration, approval and the execution gate)",
    "current publisher authorization (requires Agent-side package admission)",
    "targets' capability / liveness (checked by the backend at dispatch, not when planning)",
];

fn plan_json(b: &BuiltPlan, now: i64) -> Value {
    json!({
        "plan_id": b.content.plan_id,
        "plan_digest": b.digest,
        "job_id": b.job.id,
        "role": b.content.role,
        "operation": operation_type(&b.content),
        "artifact": b.content.artifact,
        "targets": b.content.targets,
        "not_before": b.content.not_before,
        "expires_at": b.content.expires_at,
        "execution_policy": b.content.execution_policy,
        "locally_verified": ["digest", "job_binding", "artifact_binding", "validity_window"],
        "unverified": UNVERIFIED_BY_CLI,
        "evaluated_at": now,
        "delivery": delivery_json(),
        "deployment_verified": false,
        "request": b.request,
    })
}

fn plan_text(b: &BuiltPlan) -> String {
    let c = &b.content;
    let mut s = String::new();
    s.push_str(&format!("plan_id     : {}\n", c.plan_id));
    s.push_str(&format!("plan_digest : {}\n", String::from(b.digest)));
    s.push_str(&format!(
        "role        : {:?} ({})\n",
        c.role,
        operation_type(c)
    ));
    s.push_str(&format!(
        "artifact    : {}\n",
        serde_json::to_string(&c.artifact.identity).unwrap_or_default()
    ));
    s.push_str(&format!("targets     : {}\n", c.targets.join(", ")));
    s.push_str(&format!(
        "window      : {} .. {}\n",
        fmt_ts(c.not_before),
        fmt_ts(c.expires_at)
    ));
    s.push_str(
        "verified locally: digest, job binding, binding to supplied artifact fields, validity window\n",
    );
    for u in UNVERIFIED_BY_CLI {
        s.push_str(&format!("UNVERIFIED  : {u}\n"));
    }
    s.push_str("delivery    : unavailable — planning does not dispatch a deployment\n");
    s
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// A plan as `GET /api/deploy-plans/{id}` returns it.
#[derive(Deserialize, Debug)]
pub struct PlanView {
    pub plan_id: String,
    pub plan_digest: String,
    pub state: PlanState,
    #[serde(default)]
    pub expired: bool,
    pub revision: i64,
    pub content: PlanContent,
    pub job: Value,
    pub created_by: String,
    pub created_at: i64,
    pub approved_by: Option<String>,
    pub approved_at: Option<i64>,
    pub revoked_by: Option<String>,
    pub revoked_at: Option<i64>,
    pub revoke_reason: Option<String>,
    pub applied_targets: Vec<String>,
    dispatch: Option<DispatchView>,
}

#[derive(Deserialize, Serialize, Debug)]
struct DispatchView {
    exec_id: String,
    status: String,
    targets: Vec<Value>,
    /// The approval revision the dispatch was made with. A repeated dispatch
    /// must name it: consumption moves the plan's own revision past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval_revision: Option<i64>,
    /// Unix seconds after which the backend stops waiting for answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    NotYetValid,
    Valid,
    Expired,
}

impl Validity {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotYetValid => "not_yet_valid",
            Self::Valid => "valid",
            Self::Expired => "expired",
        }
    }
}

/// Consumption *records* in the single-use ledger. A record says the gate
/// consumed the plan for a target; it is not evidence that anything was
/// delivered or that the host runs the new version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumption {
    NoneRecorded,
    Partial { recorded: usize, total: usize },
    AllRecorded,
}

/// Independently checked facts about a stored plan. Dispatch outcomes are
/// reported separately as backend observations.
#[derive(Debug)]
pub struct Assessment {
    pub approval: PlanState,
    pub validity: Validity,
    pub consumption: Consumption,
    /// Integrity violations. A non-empty list makes `status` fail.
    pub problems: Vec<String>,
}

/// Classify a stored plan against a fixed clock. Pure.
pub fn assess(view: &PlanView, requested_id: &str, now: i64) -> Assessment {
    let c = &view.content;
    let mut problems = Vec::new();
    if view.plan_id != requested_id || c.plan_id != requested_id {
        problems.push(format!(
            "the backend answered for plan {:?} / {:?}, not the requested {requested_id:?}",
            view.plan_id, c.plan_id
        ));
    }
    let recomputed = String::from(c.digest());
    if view.plan_digest != recomputed {
        problems.push(
            "the stored plan_digest does not match the digest of the plan content".to_string(),
        );
    }
    if let Err(e) = c.validate() {
        problems.push(format!("plan content is invalid: {e}"));
    }
    match kanade_shared::strict::from_json_slice::<Manifest>(
        serde_json::to_vec(&view.job).unwrap_or_default().as_slice(),
    ) {
        Ok(job) => {
            if let Err(e) = c.verify_job(&job) {
                problems.push(format!("the stored job does not match the plan: {e}"));
            }
        }
        Err(e) => problems.push(format!("the stored job does not decode: {e}")),
    }
    for t in &view.applied_targets {
        if c.targets.binary_search(t).is_err() {
            problems.push(format!("consumption recorded for non-target {t:?}"));
        }
    }
    let mut applied = view.applied_targets.clone();
    applied.sort();
    if applied.windows(2).any(|p| p[0] == p[1]) {
        problems.push("duplicate consumption records".to_string());
    }
    match view.state {
        PlanState::Approved if view.approved_by.is_none() => {
            problems.push("approved plan has no approver".to_string());
        }
        PlanState::Revoked if view.revoked_by.is_none() => {
            problems.push("revoked plan has no revoker".to_string());
        }
        PlanState::Pending if !view.applied_targets.is_empty() => {
            problems.push("a pending plan has consumption records".to_string());
        }
        _ => {}
    }
    let validity = if view.expired || now >= c.expires_at {
        Validity::Expired
    } else if now < c.not_before {
        Validity::NotYetValid
    } else {
        Validity::Valid
    };
    let consumption = match applied.len() {
        0 => Consumption::NoneRecorded,
        n if n >= c.targets.len() => Consumption::AllRecorded,
        n => Consumption::Partial {
            recorded: n,
            total: c.targets.len(),
        },
    };
    Assessment {
        approval: view.state,
        validity,
        consumption,
        problems,
    }
}

fn state_str(s: PlanState) -> &'static str {
    match s {
        PlanState::Pending => "pending",
        PlanState::Approved => "approved",
        PlanState::Revoked => "revoked",
    }
}

fn consumption_json(c: Consumption) -> Value {
    match c {
        Consumption::NoneRecorded => json!({"state": "none_recorded"}),
        Consumption::Partial { recorded, total } => {
            json!({"state": "partial_recorded", "recorded": recorded, "total": total})
        }
        Consumption::AllRecorded => json!({"state": "all_recorded"}),
    }
}

fn delivery_json() -> Value {
    json!({"state": "unavailable", "detail": "no dispatch is recorded in this view"})
}

fn operation_type(c: &PlanContent) -> String {
    serde_json::to_value(&c.operation)
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn status_json(v: &PlanView, a: &Assessment, now: i64) -> Value {
    let mut out = json!({
        "plan_id": v.plan_id,
        "plan_digest": v.plan_digest,
        "revision": v.revision,
        "approval": state_str(a.approval),
        "validity": a.validity.as_str(),
        "consumption": consumption_json(a.consumption),
        "role": v.content.role,
        "operation": operation_type(&v.content),
        "content": v.content,
        "job": v.job,
        "artifact": v.content.artifact,
        "targets": v.content.targets,
        "applied_targets": v.applied_targets,
        "not_before": v.content.not_before,
        "expires_at": v.content.expires_at,
        "created_by": v.created_by,
        "created_at": v.created_at,
        "approved_by": v.approved_by,
        "approved_at": v.approved_at,
        "revoked_by": v.revoked_by,
        "revoked_at": v.revoked_at,
        "revoke_reason": v.revoke_reason,
        "integrity_problems": a.problems,
        "evaluated_at": now,
        "delivery": delivery_json(),
        "deployment_verified": false,
    });
    if let Some(dispatch) = &v.dispatch {
        out["delivery"] = json!({"state": dispatch.status});
        out["deployment_verified"] =
            json!(a.problems.is_empty() && dispatch.status == "installed_verified");
        out["dispatch"] = json!(dispatch);
    }
    out
}

fn status_text(v: &PlanView, a: &Assessment, now: i64) -> String {
    let c = &v.content;
    let mut s = String::new();
    s.push_str(&format!("plan_id     : {}\n", v.plan_id));
    s.push_str(&format!("plan_digest : {}\n", v.plan_digest));
    s.push_str(&format!("revision    : {}\n", v.revision));
    s.push_str(&format!(
        "approval    : {}{}\n",
        state_str(a.approval),
        match (&v.approved_by, &v.revoked_by) {
            (_, Some(r)) => format!(
                " (by {r}{})",
                v.revoke_reason
                    .as_deref()
                    .map(|x| format!(": {x}"))
                    .unwrap_or_default()
            ),
            (Some(p), None) => format!(" (by {p})"),
            _ => String::new(),
        }
    ));
    s.push_str(&format!(
        "validity    : {} ({} .. {}, now {})\n",
        a.validity.as_str(),
        fmt_ts(c.not_before),
        fmt_ts(c.expires_at),
        fmt_ts(now)
    ));
    s.push_str(&format!(
        "role        : {:?} ({})\n",
        c.role,
        operation_type(c)
    ));
    s.push_str(&format!(
        "artifact    : {}\n",
        serde_json::to_string(&c.artifact.identity).unwrap_or_default()
    ));
    s.push_str(&format!("targets     : {}\n", c.targets.join(", ")));
    s.push_str(&format!("content     : {}\n", json!(c)));
    s.push_str(&format!("job         : {}\n", v.job));
    s.push_str(&format!(
        "consumption : {}\n",
        match a.consumption {
            Consumption::NoneRecorded => "no record".to_string(),
            Consumption::Partial { recorded, total } =>
                format!("{recorded}/{total} targets recorded (NOT verified)"),
            Consumption::AllRecorded => "all targets recorded (NOT verified)".to_string(),
        }
    ));
    if !v.applied_targets.is_empty() {
        s.push_str(&format!("  recorded  : {}\n", v.applied_targets.join(", ")));
    }
    if let Some(dispatch) = &v.dispatch {
        s.push_str(&format!(
            "dispatch    : {} (exec_id: {})\n",
            dispatch.status, dispatch.exec_id
        ));
        for target in &dispatch.targets {
            s.push_str(&format!("  target    : {target}\n"));
        }
    } else {
        s.push_str(
            "delivery    : unavailable — no dispatch is recorded in this view\n\
             verification: not performed — a record or an HTTP 200 is not a successful deployment\n",
        );
    }
    for p in &a.problems {
        s.push_str(&format!("INTEGRITY   : {p}\n"));
    }
    s
}

fn fmt_ts(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| format!("{secs}"))
}

async fn parse_view(resp: reqwest::Response, what: &str) -> Result<PlanView> {
    let code = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !code.is_success() {
        bail!("{what} failed: {code} — {body}");
    }
    serde_json::from_str(&body)
        .with_context(|| format!("{what}: the backend reply is not a recognised plan record"))
}

async fn fetch(base: &str, plan_id: &str) -> Result<PlanView> {
    fetch_with(&crate::http_client::authed_client()?, base, plan_id).await
}

async fn fetch_with(client: &reqwest::Client, base: &str, plan_id: &str) -> Result<PlanView> {
    // Plan ids are `A-Za-z0-9._-`; refuse anything else before it reaches a URL.
    DeployAuthorizationRef {
        plan_id: plan_id.to_owned(),
        plan_digest: ArtifactSha256::from_bytes([0; 32]),
    }
    .validate()
    .map_err(anyhow::Error::msg)?;
    let url = format!("{base}/api/deploy-plans/{plan_id}");
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    parse_view(resp, "read plan").await
}

async fn status(base: &str, a: StatusArgs, now: i64) -> Result<()> {
    let view = fetch(base, &a.plan_id).await?;
    let assessment = assess(&view, &a.plan_id, now);
    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_json(&view, &assessment, now))?
        );
    } else {
        print!("{}", status_text(&view, &assessment, now));
    }
    refuse_integrity_problems(&assessment)
}

fn refuse_integrity_problems(assessment: &Assessment) -> Result<()> {
    if !assessment.problems.is_empty() {
        term::eprintln!(
            "{} the plan record failed verification",
            term::Palette::stderr().err("error:")
        );
        bail!(
            "plan integrity violation: {}",
            assessment.problems.join("; ")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// apply
// ---------------------------------------------------------------------------

/// The Backend's 503 body while an approved artifact is still being copied
/// into the delivery store. Same text as `unavailable()` in
/// `crates/kanade-backend/src/deploy_dispatch.rs`; only this answer is retried.
const NOT_READY: &str = "deployment artifact is not ready; retry with the same plan";

/// Timing of `apply`. The command uses [`PACE`]; tests shorten it.
struct Pace {
    /// Between two reads of the plan while waiting for the result.
    poll: Duration,
    /// Longest wait for one of those reads before it counts as failed.
    read_for: Duration,
    /// Longest time the [`NOT_READY`] answer is retried.
    not_ready_for: Duration,
    /// Between two dispatch attempts while the artifact is not ready.
    not_ready_every: Duration,
    /// How long past the dispatch deadline to keep reading: the backend turns
    /// an unanswered target into `failed` only once the deadline has passed.
    grace_secs: i64,
}

const PACE: Pace = Pace {
    poll: Duration::from_secs(2),
    read_for: Duration::from_secs(20),
    not_ready_for: Duration::from_secs(60),
    not_ready_every: Duration::from_secs(2),
    grace_secs: 30,
};

/// How a run of `apply` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Accepted,
    InstalledVerified,
    Failed,
    Revoked,
    NoAnswer,
    UnknownStatus,
    Interrupted,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::InstalledVerified => "installed_verified",
            Self::Failed => "failed",
            Self::Revoked => "revoked",
            Self::NoAnswer => "no_answer_before_deadline",
            Self::UnknownStatus => "unknown_status",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Human-facing lines: stdout normally, stderr under `--json` so stdout
/// carries only the final document.
struct Say {
    json: bool,
}

impl Say {
    fn line(&self, s: &str) {
        if self.json {
            eprintln!("{s}");
        } else {
            println!("{s}");
        }
    }

    fn block(&self, s: &str) {
        if self.json {
            eprint!("{s}");
        } else {
            print!("{s}");
        }
    }
}

/// `Ok(None)` when stdin is not a terminal; the caller refuses.
async fn confirm_on_terminal(prompt: String) -> Result<Option<bool>> {
    tokio::task::spawn_blocking(move || -> Result<Option<bool>> {
        use std::io::{IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            return Ok(None);
        }
        eprint!("{prompt} [y/N] ");
        std::io::stderr().flush().ok();
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .context("read confirmation from stdin")?;
        Ok(Some(matches!(
            buf.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        )))
    })
    .await
    .context("confirmation prompt task")?
}

/// Resolves on Ctrl-C. Without a signal handler it never resolves, so a
/// failure to install one cannot end the wait early.
async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Everything that makes a verified plan unfit for `apply`, before any write.
fn refuse_unless_applicable(v: &PlanView, a: &Assessment, approve: bool) -> Result<()> {
    refuse_integrity_problems(a)?;
    let id = &v.plan_id;
    match a.approval {
        PlanState::Revoked => bail!("plan {id} is revoked; it cannot be applied"),
        PlanState::Pending | PlanState::Approved => {}
    }
    match a.validity {
        Validity::Expired => bail!("plan {id} has expired; register a new plan"),
        Validity::NotYetValid => bail!(
            "plan {id} is not valid before {}; nothing was changed",
            fmt_ts(v.content.not_before)
        ),
        Validity::Valid => {}
    }
    let TypedOperation::DeployCli(spec) = &v.content.operation else {
        bail!(
            "`deploy apply` supports only admin CLI (deploy_cli) plans; plan {id} is {}",
            operation_type(&v.content)
        );
    };
    // The backend's `check_adoption` requires an observation exactly when the
    // approved job carries an adoption digest; this command never guesses one.
    if spec.adopt_existing_cli || spec.adoption_observation_sha256.is_some() {
        bail!(
            "plan {id} adopts an existing macOS CLI and needs the adoption observation it was \
             approved with; `deploy apply` does not supply adoption evidence. Nothing was changed"
        );
    }
    if a.approval == PlanState::Pending && !approve {
        bail!(
            "plan {id} is pending. Approval is a separate, explicit act: review the plan above and \
             re-run with --approve to approve plan_digest {} at revision {} and dispatch it. \
             Nothing was changed",
            v.plan_digest,
            v.revision
        );
    }
    Ok(())
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
) -> Result<(StatusCode, String)> {
    let resp = client
        .post(url)
        .json(body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let code = resp.status();
    let text = resp
        .text()
        .await
        .with_context(|| format!("POST {url}: read reply"))?;
    Ok((code, text))
}

async fn approve_plan(client: &reqwest::Client, base: &str, v: &PlanView) -> Result<PlanView> {
    let url = format!("{base}/api/deploy-plans/{}/approve", v.plan_id);
    let what = format!(
        "approve plan_id={} plan_digest={} revision={}",
        v.plan_id, v.plan_digest, v.revision
    );
    let resp = client
        .post(&url)
        .json(&json!({"plan_digest": v.plan_digest, "revision": v.revision}))
        .send()
        .await
        .with_context(|| format!("POST {url}"))
        .with_context(|| {
            format!(
                "approval outcome unknown; check `kanade deploy status {}` before retrying",
                v.plan_id
            )
        })?;
    parse_view(resp, &what).await
}

/// POST the dispatch, retrying only the backend's [`NOT_READY`] answer, for
/// at most `pace.not_ready_for` and never past the plan's expiry.
async fn dispatch_plan(
    client: &reqwest::Client,
    base: &str,
    view: &PlanView,
    request: &Value,
    now: &impl Fn() -> i64,
    pace: &Pace,
    say: &Say,
) -> Result<DispatchView> {
    let id = &view.plan_id;
    let expires_at = view.content.expires_at;
    let url = format!("{base}/api/deploy-plans/{id}/dispatch");
    let started = tokio::time::Instant::now();
    let mut announced = false;
    loop {
        let (code, body) = post_json(client, &url, request).await.with_context(|| {
            format!(
                "dispatch outcome unknown for plan_id={id}; check `kanade deploy status {id}`. \
                 Re-running `kanade deploy apply {id}` is safe: a repeated dispatch returns the same exec_id"
            )
        })?;
        if code.is_success() {
            return serde_json::from_str(&body).with_context(|| {
                format!(
                    "dispatch plan_id={id} was accepted ({code}) but the reply is not a recognised \
                     dispatch record; check `kanade deploy status {id}`"
                )
            });
        }
        let retry = code == StatusCode::SERVICE_UNAVAILABLE
            && body.trim() == NOT_READY
            && started.elapsed() + pace.not_ready_every <= pace.not_ready_for
            && now() < expires_at;
        if !retry {
            bail!("dispatch plan_id={id} failed: {code} — {body}");
        }
        if !announced {
            say.line(&format!("dispatch    : {code} — {body}; retrying"));
            announced = true;
        }
        tokio::time::sleep(pace.not_ready_every).await;
    }
}

/// One target's state as the backend reports it. The target shape is read
/// loosely so that an unfamiliar field never hides a result.
fn target_state(t: &Value) -> (String, String) {
    let pc = t["pc_id"].as_str().unwrap_or("<unknown pc>").to_owned();
    let state = if !t["terminal"].is_null() {
        let term = &t["terminal"];
        let mut s = term["status"].as_str().unwrap_or("unknown").to_owned();
        if let Some(code) = term["code"].as_str() {
            s.push_str(&format!(" (code: {code})"));
        }
        if term["late"].as_bool() == Some(true) {
            s.push_str(" late");
        }
        s
    } else if t["no_answer_before_deadline"].as_bool() == Some(true) {
        "no_answer_before_deadline".to_owned()
    } else if let Some(ended) = t["delivery_ended"].as_str() {
        format!("delivery_ended: {ended}")
    } else if !t["accepted_at"].is_null() {
        "accepted".to_owned()
    } else if !t["published_at"].is_null() {
        "published".to_owned()
    } else {
        "queued".to_owned()
    };
    (pc, state)
}

/// Print the overall status and every target whose state changed since the
/// last report. The empty key holds the overall status.
fn report_changes(say: &Say, d: &DispatchView, last: &mut BTreeMap<String, String>) {
    if last.get("") != Some(&d.status) {
        say.line(&format!(
            "dispatch    : {} (exec_id: {})",
            d.status, d.exec_id
        ));
        last.insert(String::new(), d.status.clone());
    }
    for t in &d.targets {
        let (pc, state) = target_state(t);
        if last.get(&pc) != Some(&state) {
            say.line(&format!("  target    : {pc}: {state}"));
            last.insert(pc, state);
        }
    }
}

async fn apply_with<F, Fut>(
    base: &str,
    a: ApplyArgs,
    now: impl Fn() -> i64,
    pace: &Pace,
    confirm: F,
    interrupt: impl Future<Output = ()>,
) -> Result<()>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Option<bool>>>,
{
    let say = Say { json: a.json };
    let id = a.plan_id.as_str();
    let client = crate::http_client::authed_client()?;
    let mut view = fetch_with(&client, base, id).await?;
    let at = now();
    let assessment = assess(&view, id, at);
    say.block(&status_text(&view, &assessment, at));
    refuse_unless_applicable(&view, &assessment, a.approve)?;

    let approve = view.state == PlanState::Pending;
    let action = if approve {
        "approve and dispatch"
    } else {
        "dispatch"
    };
    say.line(&format!(
        "apply       : {action} {} {} to {} target(s): {}",
        operation_type(&view.content),
        view.content.artifact.identity.version().as_str(),
        view.content.targets.len(),
        view.content.targets.join(", ")
    ));
    if !a.yes {
        let prompt = format!(
            "{action} plan {id} (plan_digest {}, revision {})?",
            view.plan_digest, view.revision
        );
        match confirm(prompt).await? {
            Some(true) => {}
            Some(false) => bail!("aborted; nothing was changed"),
            None => bail!(
                "refusing to {action} without confirmation: stdin is not a terminal. Pass --yes \
                 to confirm non-interactively. Nothing was changed"
            ),
        }
    }

    if approve {
        let digest = view.plan_digest.clone();
        view = approve_plan(&client, base, &view).await?;
        refuse_integrity_problems(&assess(&view, id, now()))?;
        if view.plan_digest != digest || view.state != PlanState::Approved {
            bail!(
                "the backend answered the approval of plan {id} with plan_digest {} in state {}; \
                 check `kanade deploy status {id}`",
                view.plan_digest,
                state_str(view.state)
            );
        }
        say.line(&format!(
            "approval    : approved at revision {} (by {})",
            view.revision,
            view.approved_by.as_deref().unwrap_or("?")
        ));
    }

    // A plan dispatched before was consumed, which moved its revision past
    // the approval; repeating the dispatch names the approval revision.
    let revision = view
        .dispatch
        .as_ref()
        .and_then(|d| d.approval_revision)
        .unwrap_or(view.revision);
    let request = json!({
        "plan_digest": view.plan_digest,
        "revision": revision,
        "targets": view.content.targets,
    });
    let dispatch = dispatch_plan(&client, base, &view, &request, &now, pace, &say).await?;
    let exec_id = dispatch.exec_id.clone();
    let mut last = BTreeMap::new();
    report_changes(&say, &dispatch, &mut last);
    let deadline = dispatch
        .deadline
        .unwrap_or(view.content.expires_at)
        .saturating_add(pace.grace_secs);
    view.dispatch = Some(dispatch);

    let outcome = if a.no_wait {
        say.line(&format!(
            "result      : accepted, NOT a successful deployment — the result is not known yet. \
             Follow it with `kanade deploy status {id}`"
        ));
        Outcome::Accepted
    } else {
        let mut interrupt = std::pin::pin!(interrupt);
        loop {
            match view.dispatch.as_ref().map_or("", |d| d.status.as_str()) {
                "installed_verified" => break Outcome::InstalledVerified,
                "failed" => break Outcome::Failed,
                "revoked" => break Outcome::Revoked,
                "pending" | "running" => {}
                _ => break Outcome::UnknownStatus,
            }
            if now() >= deadline {
                break Outcome::NoAnswer;
            }
            // The read runs inside the select so that Ctrl-C also ends a
            // read the backend never answers.
            let read = async {
                tokio::time::sleep(pace.poll).await;
                tokio::time::timeout(pace.read_for, fetch_with(&client, base, id))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("no reply within {:?}", pace.read_for)))
            };
            let next = tokio::select! {
                () = &mut interrupt => break Outcome::Interrupted,
                next = read => next,
            };
            // The deployment goes on without this CLI; a failed read is
            // retried until the deadline rather than ending the wait.
            let next = match next {
                Ok(next) => next,
                Err(e) => {
                    say.line(&format!(
                        "poll        : reading plan {id} failed ({e:#}); retrying (exec_id: {exec_id})"
                    ));
                    continue;
                }
            };
            refuse_integrity_problems(&assess(&next, id, now())).with_context(|| {
                format!(
                    "stopped waiting for exec_id {exec_id}; the deployment was NOT stopped. \
                     Check `kanade deploy status {id}`"
                )
            })?;
            if let Some(d) = &next.dispatch {
                if d.exec_id != exec_id {
                    bail!(
                        "plan {id} now reports exec_id {} instead of {exec_id}",
                        d.exec_id
                    );
                }
                report_changes(&say, d, &mut last);
                view = next;
            }
        }
    };

    let at = now();
    if a.json {
        let mut doc = status_json(&view, &assess(&view, id, at), at);
        doc["apply"] = json!({
            "approved_by_this_run": approve,
            "exec_id": exec_id,
            "waited": !a.no_wait,
            "outcome": outcome.as_str(),
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
    }
    match outcome {
        Outcome::Accepted => Ok(()),
        Outcome::InstalledVerified => {
            say.line("result      : installed_verified on every target");
            Ok(())
        }
        Outcome::Interrupted => bail!(
            "stopped waiting; the deployment was NOT stopped and continues. \
             Follow it with `kanade deploy status {id}`"
        ),
        other => {
            let dispatch = view.dispatch.as_ref();
            let detail: Vec<String> = dispatch
                .map_or(&[][..], |d| &d.targets[..])
                .iter()
                .map(|t| {
                    let (pc, state) = target_state(t);
                    format!("{pc}: {state}")
                })
                .collect();
            for line in &detail {
                say.line(&format!("  target    : {line}"));
            }
            bail!(
                "deployment of plan {id} did not succeed: {} (dispatch status {:?}; {}). \
                 See `kanade deploy status {id}`",
                other.as_str(),
                dispatch.map_or("", |d| d.status.as_str()),
                detail.join("; ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{fake_backend_bytes, seen};
    use kanade_shared::artifact::ArtifactIntegrity;

    const NOW: i64 = 1_800_000_000;

    fn artifact() -> PlanArtifact {
        PlanArtifact {
            identity: serde_json::from_value(json!({
                "role": "backend", "version": "0.80.0", "os": "linux",
                "arch": "aarch64", "distro_abi": "musl", "format": "tar_gz"
            }))
            .unwrap(),
            integrity: ArtifactIntegrity::of(b"artifact bytes"),
            manifest_sha256: ArtifactSha256::of(b"signed manifest"),
        }
    }

    fn job_yaml() -> String {
        let a = artifact();
        serde_json::to_string(&json!({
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
        }))
        .unwrap()
    }

    fn built(pcs: &[&str]) -> BuiltPlan {
        built_with(&job_yaml(), artifact(), pcs)
    }

    fn built_with(job_text: &str, artifact: PlanArtifact, pcs: &[&str]) -> BuiltPlan {
        let pcs: Vec<String> = pcs.iter().map(|s| s.to_string()).collect();
        build_plan(
            &PlanInput {
                job_text,
                artifact,
                pcs: &pcs,
                plan_id: "plan-1".into(),
                not_before: NOW,
                valid_for_secs: 3600,
            },
            NOW,
        )
        .unwrap()
    }

    /// A backend reply for a plan in the given state, built from the real
    /// plan content so its digest and job binding verify.
    fn view_json(b: &BuiltPlan, state: &str, applied: &[&str]) -> Value {
        json!({
            "plan_id": b.content.plan_id,
            "plan_digest": b.digest,
            "state": state,
            "expired": false,
            "revision": 1,
            "content": b.content,
            "job": serde_json::to_value(&b.job).unwrap(),
            "created_by": "op",
            "created_at": NOW,
            "approved_by": if state == "approved" { json!("boss") } else { Value::Null },
            "approved_at": Value::Null,
            "revoked_by": if state == "revoked" { json!("boss") } else { Value::Null },
            "revoked_at": Value::Null,
            "revoke_reason": Value::Null,
            "applied_targets": applied,
        })
    }

    fn view(v: Value) -> PlanView {
        serde_json::from_value(v).unwrap()
    }

    fn cli_artifact(macos: bool) -> PlanArtifact {
        let (os, arch, abi) = if macos {
            ("macos", "aarch64", "darwin")
        } else {
            ("linux", "x86_64", "musl")
        };
        PlanArtifact {
            identity: serde_json::from_value(json!({
                "role": "cli", "version": "0.80.0", "os": os,
                "arch": arch, "distro_abi": abi, "format": "tar_gz"
            }))
            .unwrap(),
            integrity: ArtifactIntegrity::of(b"cli bytes"),
            manifest_sha256: ArtifactSha256::of(b"cli manifest"),
        }
    }

    /// An admin CLI plan for `PC-a`; `adopt` makes it a macOS adoption of an
    /// existing CLI.
    fn cli_built(adopt: bool) -> BuiltPlan {
        let a = cli_artifact(adopt);
        let mut spec = json!({
            "artifact_identity": a.identity,
            "package_object_key": a.identity.app_package_key().unwrap(),
            "artifact_sha256": a.integrity.sha256,
            "artifact_size_bytes": a.integrity.size_bytes,
            "package_id": "com.kanade.package",
            "manifest_sha256": a.manifest_sha256,
        });
        if adopt {
            spec["adopt_existing_cli"] = json!(true);
            spec["adoption_observation_sha256"] = json!(ArtifactSha256::of(b"observed"));
        }
        let job = serde_json::to_string(&json!({
            "id": "deploy-cli",
            "version": "1",
            "require_approval": true,
            "execute": {
                "kind": "typed_operation",
                "payload_version": 1,
                "timeout": "5m",
                "run_as": "system",
                "operation": {"type": "deploy_cli", "spec": spec}
            }
        }))
        .unwrap();
        built_with(&job, a, &["PC-a"])
    }

    #[test]
    fn plan_digest_is_deterministic_and_binds_the_job() {
        let a = built(&["PC-b", "PC-a"]);
        let b = built(&["PC-a", "PC-b"]);
        assert_eq!(a.digest, b.digest);
        assert_eq!(a.content.targets, ["PC-a", "PC-b"]);
        assert_eq!(a.request["plan_digest"], json!(a.digest));
        let auth = &a.request["job"]["deploy_authorization"];
        assert_eq!(auth["plan_id"], "plan-1");
        assert_eq!(auth["plan_digest"], json!(a.digest));
        a.content.verify_job(&a.job).unwrap();
    }

    #[test]
    fn plan_preserves_case_and_rejects_duplicates_and_bad_windows() {
        let c = built(&["PC-a", "pc-A"]);
        assert_eq!(c.content.targets, ["PC-a", "pc-A"]);
        let pcs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let job = job_yaml();
        let mk = |p: &[String], nb: i64, valid: i64| {
            build_plan(
                &PlanInput {
                    job_text: &job,
                    artifact: artifact(),
                    pcs: p,
                    plan_id: "plan-1".into(),
                    not_before: nb,
                    valid_for_secs: valid,
                },
                NOW,
            )
        };
        assert!(mk(&pcs(&["PC-a", "PC-a"]), NOW, 3600).is_err());
        assert!(mk(&pcs(&[]), NOW, 3600).is_err());
        assert!(mk(&pcs(&["PC-a"]), NOW - 7200, 3600).is_err(), "expired");
        assert!(mk(&pcs(&["PC-a"]), NOW, 25 * 3600).is_err(), "too long");
        assert!(mk(&pcs(&["PC-a"]), NOW, 0).is_err());
    }

    #[test]
    fn plan_rejects_an_artifact_that_does_not_match_the_job() {
        let mut other = artifact();
        other.manifest_sha256 = ArtifactSha256::of(b"different");
        let pcs = vec!["PC-a".to_string()];
        let r = build_plan(
            &PlanInput {
                job_text: &job_yaml(),
                artifact: other,
                pcs: &pcs,
                plan_id: "plan-1".into(),
                not_before: NOW,
                valid_for_secs: 3600,
            },
            NOW,
        );
        assert!(r.is_err());
    }

    #[test]
    fn assess_reports_independent_facts_and_never_success() {
        let b = built(&["PC-a", "PC-b"]);
        let a = assess(&view(view_json(&b, "approved", &[])), "plan-1", NOW);
        assert!(a.problems.is_empty(), "{:?}", a.problems);
        assert_eq!(a.approval, PlanState::Approved);
        assert_eq!(a.validity, Validity::Valid);
        assert_eq!(a.consumption, Consumption::NoneRecorded);

        let a = assess(&view(view_json(&b, "approved", &["PC-a"])), "plan-1", NOW);
        assert_eq!(
            a.consumption,
            Consumption::Partial {
                recorded: 1,
                total: 2
            }
        );
        let a = assess(
            &view(view_json(&b, "approved", &["PC-a", "PC-b"])),
            "plan-1",
            NOW,
        );
        assert_eq!(a.consumption, Consumption::AllRecorded);
        let v = view(view_json(&b, "approved", &["PC-a", "PC-b"]));
        let out = status_json(&v, &a, NOW);
        assert_eq!(out["deployment_verified"], false);
        assert_eq!(out["delivery"]["state"], "unavailable");
        assert!(status_text(&v, &a, NOW).contains("NOT verified"));

        let a = assess(&view(view_json(&b, "approved", &[])), "plan-1", NOW + 7200);
        assert_eq!(a.validity, Validity::Expired);
        let a = assess(&view(view_json(&b, "pending", &[])), "plan-1", NOW - 5);
        assert_eq!(a.validity, Validity::NotYetValid);
        let a = assess(&view(view_json(&b, "revoked", &[])), "plan-1", NOW);
        assert_eq!(a.approval, PlanState::Revoked);
    }

    #[test]
    fn status_distinguishes_acceptance_from_verified_dispatch() {
        let b = built(&["PC-a"]);
        let mut stored = view_json(&b, "approved", &["PC-a"]);
        for verified in [false, true] {
            let state = if verified {
                "installed_verified"
            } else {
                "running"
            };
            stored["dispatch"] = json!({
                "exec_id": "exec-1",
                "status": state,
                "targets": [{
                    "pc_id": "PC-a",
                    "published_at": NOW,
                    "accepted_at": NOW * 1000,
                    "terminal": verified.then(|| json!({
                        "status": "installed_verified", "late": false,
                    })),
                }],
            });
            let v = view(stored.clone());
            let a = assess(&v, "plan-1", NOW);
            let out = status_json(&v, &a, NOW);
            assert_eq!(out["dispatch"], stored["dispatch"]);
            assert_eq!(out["delivery"]["state"], state);
            assert_eq!(out["deployment_verified"], verified);
            let text = status_text(&v, &a, NOW);
            assert!(text.contains(&format!("{state} (exec_id: exec-1)")));
            assert!(text.contains(&stored["dispatch"]["targets"][0].to_string()));
            assert!(!text.contains("unavailable"));
        }
    }

    #[test]
    fn status_exposes_the_stored_approval_subject() {
        let b = built(&["PC-a"]);
        let stored = view_json(&b, "pending", &[]);
        let v = view(stored.clone());
        let a = assess(&v, "plan-1", NOW);
        let out = status_json(&v, &a, NOW);
        assert_eq!(out["content"], stored["content"]);
        assert_eq!(out["job"], stored["job"]);
        assert_eq!(out["operation"], "deploy_backend");
        let text = status_text(&v, &a, NOW);
        assert!(text.contains(&format!("content     : {}", stored["content"])));
        assert!(text.contains(&format!("job         : {}", stored["job"])));
        assert!(text.contains("\"require_db_backup\":true"));
        assert!(text.contains("\"preserve_config\":true"));
    }

    #[test]
    fn assess_flags_tampering_and_inconsistency() {
        let b = built(&["PC-a"]);
        // Digest field altered.
        let mut j = view_json(&b, "pending", &[]);
        j["plan_digest"] = json!("0".repeat(64));
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
        // Content altered (target swapped) while the digest field stays.
        let mut j = view_json(&b, "pending", &[]);
        j["content"]["targets"] = json!(["PC-z"]);
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
        // Job altered.
        let mut j = view_json(&b, "pending", &[]);
        j["job"]["version"] = json!("9.9.9");
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
        // Wrong plan answered.
        let j = view_json(&b, "pending", &[]);
        assert!(!assess(&view(j), "other", NOW).problems.is_empty());
        // Consumption for a non-target, and on a pending plan.
        let j = view_json(&b, "approved", &["PC-x"]);
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
        let j = view_json(&b, "pending", &["PC-a"]);
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
        // Approved with no approver.
        let mut j = view_json(&b, "approved", &[]);
        j["approved_by"] = Value::Null;
        assert!(!assess(&view(j), "plan-1", NOW).problems.is_empty());
    }

    #[test]
    fn unknown_state_does_not_decode() {
        let b = built(&["PC-a"]);
        let mut j = view_json(&b, "pending", &[]);
        j["state"] = json!("deployed");
        assert!(serde_json::from_value::<PlanView>(j).is_err());
    }

    const FAST: Pace = Pace {
        poll: Duration::from_millis(1),
        read_for: Duration::from_secs(5),
        not_ready_for: Duration::from_secs(5),
        not_ready_every: Duration::from_millis(1),
        grace_secs: 30,
    };

    fn apply_args(approve: bool, yes: bool, no_wait: bool) -> ApplyArgs {
        ApplyArgs {
            plan_id: "plan-1".into(),
            approve,
            yes,
            no_wait,
            json: true,
        }
    }

    /// Run `apply` with a fixed clock; `answer` is what the terminal says
    /// (`None`: not a terminal).
    async fn run_apply(base: &str, args: ApplyArgs, answer: Option<bool>) -> Result<()> {
        apply_with(
            base,
            args,
            || NOW,
            &FAST,
            move |_| async move { Ok(answer) },
            std::future::pending(),
        )
        .await
    }

    fn dispatch_json(status: &str, terminal: Option<(&str, &str)>) -> Value {
        json!({
            "exec_id": "exec-1",
            "status": status,
            "approval_revision": 1,
            "deadline": NOW + 3600,
            "targets": [{
                "pc_id": "PC-a",
                "published_at": NOW,
                "accepted_at": terminal.map(|_| NOW * 1000),
                "no_answer_before_deadline": false,
                "terminal": terminal.map(|(s, c)| json!({"status": s, "code": c, "late": false})),
            }],
        })
    }

    fn verified() -> Value {
        dispatch_json("installed_verified", Some(("installed_verified", "ok")))
    }

    fn bytes(v: &Value) -> Vec<u8> {
        serde_json::to_vec(v).unwrap()
    }

    /// An approved plan as read back after a dispatch was recorded.
    fn dispatched(b: &BuiltPlan, revision: i64, d: Value) -> Vec<u8> {
        let mut v = view_json(b, "approved", &["PC-a"]);
        v["revision"] = json!(revision);
        v["dispatch"] = d;
        bytes(&v)
    }

    fn body(s: &crate::test_http::Seen) -> Value {
        serde_json::from_str(&s.body).unwrap()
    }

    fn dispatch_body(b: &BuiltPlan, revision: i64) -> Value {
        json!({"plan_digest": b.digest, "revision": revision, "targets": ["PC-a"]})
    }

    #[tokio::test]
    async fn apply_dispatches_an_approved_plan_and_waits_for_verification() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("running", None))),
            (200, dispatched(&b, 2, dispatch_json("running", None))),
            (200, dispatched(&b, 2, verified())),
        ])
        .await;
        run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap();
        let got = seen(&log);
        let calls: Vec<_> = got
            .iter()
            .map(|s| (s.method.as_str(), s.target.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("GET", "/api/deploy-plans/plan-1"),
                ("POST", "/api/deploy-plans/plan-1/dispatch"),
                ("GET", "/api/deploy-plans/plan-1"),
                ("GET", "/api/deploy-plans/plan-1"),
            ]
        );
        assert_eq!(body(&got[1]), dispatch_body(&b, 1));
    }

    #[tokio::test]
    async fn apply_never_approves_a_pending_plan_without_the_flag() {
        let b = cli_built(false);
        let (base, log) =
            fake_backend_bytes(vec![(200, bytes(&view_json(&b, "pending", &[])))]).await;
        let err = run_apply(&base, apply_args(false, true, false), Some(true))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--approve") && err.contains("pending"),
            "{err}"
        );
        let got = seen(&log);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].method, "GET");
    }

    #[tokio::test]
    async fn apply_approves_at_the_shown_revision_then_dispatches_the_new_one() {
        let b = cli_built(false);
        let mut approved = view_json(&b, "approved", &[]);
        approved["revision"] = json!(2);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "pending", &[]))),
            (200, bytes(&approved)),
            (202, bytes(&verified())),
        ])
        .await;
        run_apply(&base, apply_args(true, false, false), Some(true))
            .await
            .unwrap();
        let got = seen(&log);
        assert_eq!(got.len(), 3);
        assert_eq!(got[1].method, "POST");
        assert_eq!(got[1].target, "/api/deploy-plans/plan-1/approve");
        assert_eq!(
            body(&got[1]),
            json!({"plan_digest": b.digest, "revision": 1})
        );
        assert_eq!(got[2].target, "/api/deploy-plans/plan-1/dispatch");
        assert_eq!(body(&got[2]), dispatch_body(&b, 2));
    }

    #[tokio::test]
    async fn apply_retries_only_the_not_ready_answer() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (503, NOT_READY.as_bytes().to_vec()),
            (202, bytes(&verified())),
        ])
        .await;
        run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap();
        let got = seen(&log);
        assert_eq!(got.len(), 3);
        assert_eq!(got[1].target, "/api/deploy-plans/plan-1/dispatch");
        assert_eq!(got[1].target, got[2].target);
        assert_eq!(body(&got[1]), body(&got[2]));

        // Any other refusal is shown verbatim and not retried.
        for (code, text) in [
            (503, "typed deployment dispatch is not enabled"),
            (
                409,
                "the request does not match the approved plan digest or revision",
            ),
            (
                422,
                "target PC-a is not eligible: no fresh capability report",
            ),
        ] {
            let (base, log) = fake_backend_bytes(vec![
                (200, bytes(&view_json(&b, "approved", &[]))),
                (code, text.as_bytes().to_vec()),
            ])
            .await;
            let err = run_apply(&base, apply_args(false, true, false), None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&code.to_string()) && err.contains(text),
                "{err}"
            );
            assert_eq!(seen(&log).len(), 2);
        }
    }

    #[tokio::test]
    async fn apply_fails_with_each_targets_status_and_code() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("running", None))),
            (
                200,
                dispatched(
                    &b,
                    2,
                    dispatch_json("failed", Some(("install_failed", "min_os_version"))),
                ),
            ),
        ])
        .await;
        let err = run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not succeed: failed"), "{err}");
        assert!(
            err.contains("PC-a: install_failed (code: min_os_version)"),
            "{err}"
        );
        assert_eq!(seen(&log).len(), 3);

        // An unknown overall status is not success either.
        let (base, _) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("exploded", None))),
        ])
        .await;
        let err = run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown_status"), "{err}");
    }

    #[tokio::test]
    async fn apply_keeps_waiting_through_a_failed_poll() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("running", None))),
            (502, b"bad gateway".to_vec()),
            (200, dispatched(&b, 2, verified())),
        ])
        .await;
        run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap();
        assert_eq!(seen(&log).len(), 4);
    }

    #[tokio::test]
    async fn apply_gives_up_after_the_deadline_without_an_answer() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("running", None))),
            (200, dispatched(&b, 2, dispatch_json("running", None))),
        ])
        .await;
        // The clock jumps past deadline + grace after the first poll.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let clock = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 { NOW } else { NOW + 3600 + 31 }
        };
        let err = apply_with(
            &base,
            apply_args(false, true, false),
            clock,
            &FAST,
            |_| async { Ok(None) },
            std::future::pending(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("no_answer_before_deadline"), "{err}");
        assert!(err.contains("PC-a: published"), "{err}");
        assert_eq!(seen(&log).len(), 3);
    }

    #[tokio::test]
    async fn apply_stops_waiting_on_interrupt_without_touching_the_deployment() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("running", None))),
        ])
        .await;
        let err = apply_with(
            &base,
            apply_args(false, true, false),
            || NOW,
            &Pace {
                poll: Duration::from_secs(60),
                ..FAST
            },
            |_| async { Ok(None) },
            async {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("NOT stopped") && err.contains("deploy status plan-1"),
            "{err}"
        );
        assert_eq!(seen(&log).len(), 2);
    }

    #[tokio::test]
    async fn apply_refuses_revoked_tampered_adoption_and_other_roles_before_any_write() {
        let cli = cli_built(false);
        let mut tampered = view_json(&cli, "approved", &[]);
        tampered["plan_digest"] = json!("f".repeat(64));
        let backend = built(&["PC-a"]);
        let mut expired = view_json(&cli, "approved", &[]);
        expired["expired"] = json!(true);
        for (reply, expect) in [
            (view_json(&cli, "revoked", &[]), "revoked"),
            (expired, "expired"),
            (tampered, "integrity"),
            (view_json(&cli_built(true), "approved", &[]), "adoption"),
            (view_json(&backend, "approved", &[]), "deploy_cli"),
        ] {
            let (base, log) = fake_backend_bytes(vec![(200, bytes(&reply))]).await;
            let err = run_apply(&base, apply_args(true, true, false), Some(true))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expect), "{expect}: {err}");
            let got = seen(&log);
            assert_eq!(got.len(), 1, "{expect}");
            assert_eq!(got[0].method, "GET");
        }
    }

    #[tokio::test]
    async fn apply_needs_yes_or_a_terminal_answer() {
        let b = cli_built(false);
        for (answer, expect) in [(None, "--yes"), (Some(false), "aborted")] {
            let (base, log) =
                fake_backend_bytes(vec![(200, bytes(&view_json(&b, "approved", &[])))]).await;
            let err = run_apply(&base, apply_args(false, false, false), answer)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expect), "{err}");
            assert_eq!(seen(&log).len(), 1);
        }
    }

    #[tokio::test]
    async fn apply_no_wait_returns_once_accepted() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, bytes(&view_json(&b, "approved", &[]))),
            (202, bytes(&dispatch_json("pending", None))),
        ])
        .await;
        run_apply(&base, apply_args(false, true, true), None)
            .await
            .unwrap();
        let got = seen(&log);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].target, "/api/deploy-plans/plan-1/dispatch");
    }

    #[tokio::test]
    async fn apply_repeats_a_recorded_dispatch_with_its_approval_revision() {
        let b = cli_built(false);
        let (base, log) = fake_backend_bytes(vec![
            (200, dispatched(&b, 3, verified())),
            (202, bytes(&verified())),
        ])
        .await;
        run_apply(&base, apply_args(false, true, false), None)
            .await
            .unwrap();
        let got = seen(&log);
        assert_eq!(got.len(), 2);
        assert_eq!(body(&got[1]), dispatch_body(&b, 1));
    }

    #[tokio::test]
    async fn status_reads_the_plan_and_fails_on_a_tampered_record() {
        let b = built(&["PC-a"]);
        let good = serde_json::to_vec(&view_json(&b, "approved", &["PC-a"])).unwrap();
        let mut bad = view_json(&b, "approved", &[]);
        bad["plan_digest"] = json!("f".repeat(64));
        let bad = serde_json::to_vec(&bad).unwrap();
        let (base, log) = fake_backend_bytes(vec![
            (200, good),
            (200, bad),
            (404, b"deploy plan not found".to_vec()),
        ])
        .await;
        let args = |id: &str| StatusArgs {
            plan_id: id.into(),
            json: true,
        };
        status(&base, args("plan-1"), NOW).await.unwrap();
        assert!(status(&base, args("plan-1"), NOW).await.is_err());
        assert!(status(&base, args("plan-1"), NOW).await.is_err());
        // An id that is not a plan id never reaches the network.
        assert!(status(&base, args("../x"), NOW).await.is_err());
        let got = seen(&log);
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(|s| s.method == "GET"));
        assert_eq!(got[0].target, "/api/deploy-plans/plan-1");
    }

    #[tokio::test]
    async fn plan_without_register_sends_nothing_and_register_posts_the_digest() {
        let dir = tempfile::tempdir().unwrap();
        let job = dir.path().join("job.json");
        let art = dir.path().join("artifact.json");
        std::fs::write(&job, job_yaml()).unwrap();
        std::fs::write(&art, serde_json::to_string(&artifact()).unwrap()).unwrap();
        let args = |register: bool| PlanArgs {
            job: job.clone(),
            artifact: art.clone(),
            pcs: vec!["PC-a".into()],
            plan_id: Some("plan-1".into()),
            not_before: Some(NOW),
            valid_for: "1h".into(),
            register,
            json: true,
        };
        let expected = built(&["PC-a"]);
        let reply = serde_json::to_vec(&view_json(&expected, "pending", &[])).unwrap();
        let refusals = [
            "referenced artifact publication has no signed manifest",
            "referenced artifact manifest digest does not match the committed signed manifest",
            "referenced artifact signed publication record is inconsistent",
        ];
        let key = "backend/0.80.0/linux-aarch64-musl.tar_gz";
        let mut replies = vec![(201, reply)];
        for reason in refusals {
            let body = format!("artifact admission failed for {key}: {reason}");
            replies.push((422, body.into_bytes()));
        }
        let (base, log) = fake_backend_bytes(replies).await;
        plan(&base, args(false), NOW).await.unwrap();
        assert!(seen(&log).is_empty(), "dry run must not touch the backend");
        plan(&base, args(true), NOW).await.unwrap();
        let got = seen(&log);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].method, "POST");
        assert_eq!(got[0].target, "/api/deploy-plans");
        let body: Value = serde_json::from_str(&got[0].body).unwrap();
        assert_eq!(body, expected.request);
        for reason in refusals {
            let err = plan(&base, args(true), NOW).await.unwrap_err().to_string();
            assert!(err.contains("422") && err.contains(reason), "{err}");
            assert!(!err.contains("outcome unknown"), "{err}");
        }
    }

    #[tokio::test]
    async fn failed_registration_reports_generated_identity() {
        let dir = tempfile::tempdir().unwrap();
        let job = dir.path().join("job.json");
        let art = dir.path().join("artifact.json");
        std::fs::write(&job, job_yaml()).unwrap();
        std::fs::write(&art, serde_json::to_string(&artifact()).unwrap()).unwrap();
        // Neither an unreadable success nor a server error confirms persistence.
        let (base, log) = fake_backend_bytes(vec![
            (201, b"invalid reply".to_vec()),
            (503, b"artifact store unavailable".to_vec()),
        ])
        .await;
        for json in [false, true] {
            let err = plan(
                &base,
                PlanArgs {
                    job: job.clone(),
                    artifact: art.clone(),
                    pcs: vec!["PC-a".into()],
                    plan_id: None,
                    not_before: Some(NOW),
                    valid_for: "1h".into(),
                    register: true,
                    json,
                },
                NOW,
            )
            .await
            .unwrap_err();
            let got = seen(&log);
            assert_eq!(got.len(), if json { 2 } else { 1 });
            let body: Value = serde_json::from_str(&got.last().unwrap().body).unwrap();
            let id = body["job"]["deploy_authorization"]["plan_id"]
                .as_str()
                .unwrap();
            let digest = body["plan_digest"].as_str().unwrap();
            assert!(err.to_string().contains(&format!("plan_id={id}")));
            assert!(err.to_string().contains(&format!("plan_digest={digest}")));
            assert!(err.to_string().contains(&format!("deploy status {id}")));
            if json {
                let chain = format!("{err:#}");
                assert!(chain.contains("503") && chain.contains("artifact store unavailable"));
            }
        }
    }

    #[tokio::test]
    async fn registration_connection_loss_reports_status_before_retrying() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let disconnect = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });

        let expected = built(&["PC-a"]);
        let error = register(&base, &expected).await.unwrap_err().to_string();
        assert!(error.contains("registration outcome unknown"), "{error}");
        assert!(error.contains("deploy status plan-1"), "{error}");
        assert!(error.contains(&String::from(expected.digest)), "{error}");
        disconnect.await.unwrap();
    }
}
