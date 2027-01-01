//! `kanade deploy` — passive deployment-plan surface (SPEC §2.13.8.4 Task 7).
//!
//! Only `plan` and `status` exist. Both are inspection tools over the typed
//! plan contract in `kanade_shared::deploy_plan` and the backend plan API
//! (`/api/deploy-plans`):
//!
//! - `plan` builds and verifies a plan locally; it registers nothing unless
//!   `--register` is given, and a registered plan is only `pending`: it gives
//!   no delivery authority.
//! - `status` reads a stored plan, re-verifies its digest / job binding, and
//!   shows approval, validity, consumption and recorded dispatch as independent facts.
//!
//! Nothing here delivers, dispatches or executes. `apply` is accepted by the
//! parser only so that it can refuse, before any I/O, with a clear error.
//! Dispatch and verification status, if present, are reported by the backend,
//! not independently verified by the CLI.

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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Error `apply` returns. It is the whole behaviour of the command.
pub const APPLY_UNAVAILABLE: &str = "`kanade deploy apply` is not available yet: this command \
cannot dispatch a deployment. Use `deploy plan` to prepare a plan and `deploy status` to inspect it";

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
    /// Not available yet: always fails before any request is made.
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
    /// Accepted for forward compatibility; ignored.
    pub plan_id: Option<String>,
}

pub async fn execute(backend_url: &str, args: DeployArgs) -> Result<()> {
    let base = backend_url.trim_end_matches('/');
    match args.sub {
        // Refused first: no client, no file read, no network.
        DeploySub::Apply(_) => bail!(APPLY_UNAVAILABLE),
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
    // Plan ids are `A-Za-z0-9._-`; refuse anything else before it reaches a URL.
    DeployAuthorizationRef {
        plan_id: plan_id.to_owned(),
        plan_digest: ArtifactSha256::from_bytes([0; 32]),
    }
    .validate()
    .map_err(anyhow::Error::msg)?;
    let url = format!("{base}/api/deploy-plans/{plan_id}");
    let resp = crate::http_client::authed_client()?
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
        let pcs: Vec<String> = pcs.iter().map(|s| s.to_string()).collect();
        build_plan(
            &PlanInput {
                job_text: &job_yaml(),
                artifact: artifact(),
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

    #[tokio::test]
    async fn apply_is_refused_without_any_request() {
        let (base, log) = fake_backend_bytes(vec![]).await;
        let err = execute(
            &base,
            DeployArgs {
                sub: DeploySub::Apply(ApplyArgs {
                    plan_id: Some("plan-1".into()),
                }),
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not available yet"));
        assert!(seen(&log).is_empty());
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
