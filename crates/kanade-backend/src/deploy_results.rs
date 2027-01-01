//! Authenticated deployment results are durable dispatch state, not shell output.

use async_nats::HeaderMap;
use kanade_shared::deploy_identity::{Domain, HEADER, verify};
use kanade_shared::wire::{EXIT_TYPED_ACCEPTED, ExecResult, typed_accepted_result_id};
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};
use uuid::Uuid;

const RESULT_SCHEMA: &str = "kanade.typed_deploy.v1";

#[derive(Deserialize)]
#[serde(untagged)]
enum Report<'a> {
    Accepted(#[serde(borrow)] Accepted<'a>),
    Terminal(#[serde(borrow)] Terminal<'a>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Accepted<'a> {
    schema: &'a str,
    status: &'a str,
    code: &'a str,
    plan_id: &'a str,
    plan_digest: &'a str,
    terminal_result_id: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal<'a> {
    schema: &'a str,
    status: &'a str,
    code: &'a str,
    installed_verified: bool,
    plan_digest: &'a str,
    version: Option<&'a str>,
    artifact_sha256: Option<&'a str>,
    binary_sha256: Option<&'a str>,
    execution: Option<String>,
    #[serde(rename = "recovered")]
    _recovered: bool,
}

// The agent's disposition for each reason, with no catch-all refusal: only
// fixed, known codes may reach an operator-facing read model.
fn status_of(code: &str) -> Option<&'static str> {
    Some(match code {
        "installed" | "updated" | "adopted" => "installed_verified",
        "no_op_not_observed" => "unverified",
        "rolled_back" => "rolled_back",
        "recovery_required"
        | "staging_cleanup_pending"
        | "staging_conflict"
        | "receipt_corrupt"
        | "journal_corrupt"
        | "inconsistent_state"
        | "disabled_after_launch" => "recovery_required",
        "lock_timeout" | "package_fetch_busy" => "deferred",
        "package_timeout" | "start_deadline_passed" => "timeout",
        "cancelled" | "revoked" => "cancelled",
        "interrupted" => "interrupted",
        "package_transport"
        | "package_staging"
        | "io_error"
        | "probe_failed"
        | "version_mismatch"
        | "concurrent_modification"
        | "ledger_unavailable" => "failed",
        "invalid_envelope"
        | "clock_uncertain"
        | "authorization_expired"
        | "plan_not_yet_valid"
        | "evidence_missing"
        | "not_a_plan_target"
        | "authorization_mismatch"
        | "unsupported_platform"
        | "audited_key_refused"
        | "target_mismatch"
        | "package_identity_mismatch"
        | "package_manifest_mismatch"
        | "package_digest_mismatch"
        | "package_size_mismatch"
        | "unsupported"
        | "admission_refused"
        | "approval_refused"
        | "archive_refused"
        | "executable_refused"
        | "unsafe_root"
        | "unmanaged_existing"
        | "adoption_mismatch"
        | "foreign_path"
        | "drift"
        | "trust_missing"
        | "trust_stale"
        | "trust_expired"
        | "trust_not_yet_valid"
        | "trust_revoked"
        | "trust_unknown_publisher"
        | "trust_publisher_outside_window"
        | "trust_clock_uncertain"
        | "trust_storage"
        | "trust_corrupt"
        | "typed_deploy_disabled"
        | "unsafe_install_dir"
        | "unsafe_state_dir"
        | "unsafe_lock_dir"
        | "unsafe_staging_dir"
        | "unsafe_backup_dir"
        | "install_dir_missing"
        | "state_dir_missing"
        | "lock_dir_missing"
        | "root_required"
        | "read_only_filesystem"
        | "noexec_filesystem" => "refused",
        _ => return None,
    })
}

fn is_terminal_id(id: &str) -> bool {
    let Ok(uuid) = Uuid::parse_str(id) else {
        return false;
    };
    let mut buf = Uuid::encode_buffer();
    let canonical: &str = uuid.hyphenated().encode_lower(&mut buf);
    uuid.get_version() == Some(uuid::Version::Random)
        && uuid.get_variant() == uuid::Variant::RFC4122
        && canonical == id
}

fn is_binary_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Return true if this result is reserved for typed dispatch, whether it was
/// accepted or ignored. Only database failures escape for broker redelivery.
/// The timestamp must come from the stream, never from the agent or this host.
pub(crate) async fn intercept(
    pool: &SqlitePool,
    subject: &str,
    headers: Option<&HeaderMap>,
    payload: &[u8],
    result: &ExecResult,
    recorded_at_ms: impl FnOnce() -> Option<i64>,
) -> Result<bool, sqlx::Error> {
    let mut auth = headers.iter().flat_map(|h| h.iter()).filter(|(name, _)| {
        let name: &str = name.as_ref();
        name.eq_ignore_ascii_case(HEADER)
    });
    let subject_request = subject.strip_prefix("results.");
    let Some((_, values)) = auth.next() else {
        return sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM deploy_dispatch_targets WHERE request_id = ?) \
                 OR EXISTS (SELECT 1 FROM deploy_dispatch_targets WHERE request_id = ?) \
                 OR EXISTS (SELECT 1 FROM deploy_dispatches WHERE exec_id = ?)",
        )
        .bind(&result.request_id)
        .bind(subject_request.filter(|&request| request != result.request_id))
        .bind(&result.exec_id)
        .fetch_one(pool)
        .await;
    };
    let ([tag], None, Some(ms), Some(exec_id)) = (
        values.as_slice(),
        auth.next(),
        recorded_at_ms(),
        result.exec_id.as_deref(),
    ) else {
        return Ok(true);
    };
    if subject_request != Some(result.request_id.as_str())
        || result.parent_result_id.is_some()
        || result.stdout_object.is_some()
        || result.stderr_object.is_some()
        || result.collect_object.is_some()
    {
        return Ok(true);
    }

    // Dispatch targets and their identity keys never change after creation.
    let Some(row) = sqlx::query(
        "SELECT d.plan_id, t.result_key, p.plan_digest, p.job_id, \
                json_extract(p.content, '$.artifact.integrity.sha256') AS artifact_sha256, \
                json_extract(p.content, '$.artifact.identity.version') AS version \
           FROM deploy_dispatch_targets t \
           JOIN deploy_dispatches d ON d.plan_id = t.plan_id \
           JOIN deploy_plans p ON p.plan_id = d.plan_id \
          WHERE t.request_id = ? AND t.pc_id = ? AND d.exec_id = ?",
    )
    .bind(&result.request_id)
    .bind(&result.pc_id)
    .bind(exec_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(true);
    };
    let key: &[u8] = row.try_get("result_key")?;
    let Ok(key) = <&[u8; 32]>::try_from(key) else {
        return Ok(true);
    };
    if !verify(key, Domain::Result, payload, tag.as_str()) {
        return Ok(true);
    }
    let job_id: &str = row.try_get("job_id")?;
    if result.manifest_id.as_deref() != Some(job_id) {
        return Ok(true);
    }
    let plan_digest: &str = row.try_get("plan_digest")?;
    match serde_json::from_str::<Report<'_>>(&result.stdout) {
        Ok(Report::Accepted(report))
            if report.schema == RESULT_SCHEMA
                && report.status == "accepted"
                && report.code == "accepted"
                && report.plan_id == row.try_get::<&str, _>("plan_id")?
                && report.plan_digest == plan_digest
                && result.exit_code == EXIT_TYPED_ACCEPTED
                && result.skipped == Some(true)
                && result.stderr.is_empty()
                && result.result_id
                    == typed_accepted_result_id(&result.request_id, &result.pc_id)
                && is_terminal_id(report.terminal_result_id) =>
        {
            // Both phases may be the first to bind the terminal id. Never
            // require acceptance before terminal, or manufacture acceptance.
            sqlx::query(
                "UPDATE deploy_dispatch_targets SET accepted_at = ?, terminal_result_id = ? \
                  WHERE request_id = ? \
                    AND (terminal_result_id IS NULL OR terminal_result_id = ?) \
                    AND (accepted_at IS NULL OR accepted_at > ?)",
            )
            .bind(ms)
            .bind(report.terminal_result_id)
            .bind(&result.request_id)
            .bind(report.terminal_result_id)
            .bind(ms)
            .execute(&mut crate::shutdown::deployment_writer(pool).await?)
            .await?;
        }
        Ok(Report::Terminal(report))
            if report.schema == RESULT_SCHEMA
                && report.plan_digest == plan_digest
                && status_of(report.code) == Some(report.status)
                && is_terminal_id(&result.result_id)
                && result.skipped == Some(false) =>
        {
            let verified = report.status == "installed_verified";
            if report.installed_verified != verified
                || result.exit_code != i32::from(!verified)
                || result.stderr != if verified { "" } else { report.code }
            {
                return Ok(true);
            }
            if verified || report.status == "unverified" {
                let version: &str = row.try_get("version")?;
                let artifact_sha256: &str = row.try_get("artifact_sha256")?;
                if report.version != Some(version)
                    || report.artifact_sha256 != Some(artifact_sha256)
                    || !report.binary_sha256.is_some_and(is_binary_digest)
                    || (!verified && report.execution.is_some())
                {
                    return Ok(true);
                }
            } else if report.version.is_some()
                || report.artifact_sha256.is_some()
                || report.binary_sha256.is_some()
                || report.execution.is_some()
            {
                return Ok(true);
            }
            // An earlier broker observation wins. Break millisecond ties using
            // only fixed report fields so replay order cannot change the view.
            sqlx::query(
                "UPDATE deploy_dispatch_targets \
                    SET terminal_at = ?, terminal_result_id = ?, terminal_status = ?, \
                        terminal_code = ?, terminal_binary_sha256 = ? \
                  WHERE request_id = ? \
                    AND (terminal_result_id IS NULL OR terminal_result_id = ?) \
                    AND (terminal_at IS NULL OR \
                         (?, ?, ?, COALESCE(?, '')) < \
                         (terminal_at, terminal_status, terminal_code, COALESCE(terminal_binary_sha256, '')))",
            )
            .bind(ms)
            .bind(&result.result_id)
            .bind(report.status)
            .bind(report.code)
            .bind(report.binary_sha256)
            .bind(&result.request_id)
            .bind(&result.result_id)
            .bind(ms)
            .bind(report.status)
            .bind(report.code)
            .bind(report.binary_sha256)
            .execute(&mut crate::shutdown::deployment_writer(pool).await?)
            .await?;
        }
        _ => {}
    }
    Ok(true)
}

#[derive(Debug, Serialize)]
pub struct DispatchView {
    pub(crate) plan_id: String,
    pub(crate) exec_id: String,
    pub(crate) job_id: String,
    pub(crate) version: String,
    pub(crate) initiated_by: String,
    pub(crate) approval_revision: i64,
    pub(crate) signer: String,
    pub(crate) created_at: i64,
    pub(crate) deadline: i64,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) kill_sent_at: Option<i64>,
    pub(crate) target_count: i64,
    pub(crate) success_count: i64,
    pub(crate) failure_count: i64,
    pub(crate) status: String,
    targets: Vec<TargetView>,
}

#[derive(Debug, Serialize)]
struct TargetView {
    pc_id: String,
    request_id: String,
    published_at: Option<i64>,
    delivery_ended: Option<String>,
    accepted_at: Option<i64>,
    accepted_late: bool,
    no_answer_before_deadline: bool,
    terminal: Option<TerminalView>,
}

#[derive(Debug, Serialize)]
struct TerminalView {
    result_id: String,
    recorded_at: i64,
    status: String,
    code: String,
    late: bool,
    version: Option<String>,
    binary_sha256: Option<String>,
}

pub(crate) async fn by_plan(
    pool: &SqlitePool,
    plan_id: &str,
    now_secs: i64,
) -> Result<Option<DispatchView>, sqlx::Error> {
    by(pool, "d.plan_id", plan_id, now_secs).await
}

pub(crate) async fn by_exec(
    pool: &SqlitePool,
    exec_id: &str,
    now_secs: i64,
) -> Result<Option<DispatchView>, sqlx::Error> {
    by(pool, "d.exec_id", exec_id, now_secs).await
}

pub(crate) fn push_execution_page(
    qb: &mut QueryBuilder<Sqlite>,
    now_secs: i64,
    job_id: Option<&str>,
    status: Option<&str>,
    limit: i64,
) {
    qb.push(
        "WITH dispatch_page AS MATERIALIZED (\
             SELECT candidate.* FROM deploy_dispatches candidate",
    );
    if let Some(job_id) = job_id {
        // Keep dispatch order as the outer scan, even for a job-specific page.
        qb.push(" CROSS JOIN deploy_plans plan ON plan.plan_id = candidate.plan_id WHERE ");
        // CASE short-circuits the report probe for other jobs.
        if status.is_some() {
            qb.push("CASE WHEN ");
        }
        qb.push("plan.job_id = ").push_bind(job_id);
        if status.is_some() {
            qb.push(" THEN ");
        }
    }
    if let Some(status) = status {
        // Status depends on the reports. Probe dispatches in index order,
        // stopping once the limit of matching dispatches is met.
        if job_id.is_none() {
            qb.push(" WHERE ");
        }
        qb.push("(SELECT status FROM (");
        push_execution_summary(qb, now_secs, "deploy_dispatches", |qb| {
            qb.push(" WHERE d.plan_id = candidate.plan_id");
        });
        qb.push(")) = ").push_bind(status);
        if job_id.is_some() {
            qb.push(" END");
        }
    }
    qb.push(" ORDER BY candidate.created_at DESC, candidate.exec_id LIMIT ")
        .push_bind(limit)
        .push(") ");
    // Without a status filter, only these selected rows need any aggregation.
    push_execution_summary(qb, now_secs, "dispatch_page", |_| {});
}

// Use the same status and counts on the list and plan/execution detail.
fn push_execution_summary(
    qb: &mut QueryBuilder<Sqlite>,
    now_secs: i64,
    dispatches: &'static str,
    push_filter: impl FnOnce(&mut QueryBuilder<Sqlite>),
) {
    qb.push(
        "SELECT counted.*, CASE \
            WHEN revoked_at IS NOT NULL THEN 'revoked' \
            WHEN target_count > 0 AND success_count = target_count THEN 'installed_verified' \
            WHEN finished_count = target_count OR deadline <= ",
    )
    .push_bind(now_secs)
    .push(
        " THEN 'failed' \
            WHEN started_count > 0 THEN 'running' \
            ELSE 'pending' END AS status \
           FROM (SELECT d.plan_id, d.exec_id, d.initiated_by, d.approval_revision, d.signer, \
                        d.created_at, d.deadline, d.revoked_at, d.kill_sent_at, \
                        p.job_id, json_extract(p.content, '$.artifact.identity.version') AS version, \
                        datetime(d.created_at, 'unixepoch') AS initiated_at, \
                        COUNT(t.pc_id) AS target_count, \
                        COUNT(CASE WHEN t.terminal_at < d.deadline * 1000 \
                                    AND t.terminal_status = 'installed_verified' THEN 1 END) AS success_count, \
                        COUNT(CASE WHEN (t.terminal_at < d.deadline * 1000 AND t.terminal_status <> 'installed_verified') \
                                    OR (t.delivery_ended = 'delivery_unconfirmed' AND t.accepted_at IS NULL AND t.terminal_at IS NULL) \
                                    OR (t.pc_id IS NOT NULL AND d.deadline <= ",
    )
    .push_bind(now_secs)
    .push(
        " AND (t.terminal_at IS NULL OR t.terminal_at >= d.deadline * 1000)) \
                               THEN 1 END) AS failure_count, \
                        COUNT(CASE WHEN t.terminal_at < d.deadline * 1000 \
                                    OR (t.delivery_ended IS NOT NULL AND t.accepted_at IS NULL AND t.terminal_at IS NULL) \
                               THEN 1 END) AS finished_count, \
                        COUNT(CASE WHEN t.published_at IS NOT NULL OR t.accepted_at IS NOT NULL OR t.terminal_at IS NOT NULL THEN 1 END) AS started_count \
                   FROM ",
    )
    .push(dispatches)
    .push(
        " d JOIN deploy_plans p ON p.plan_id = d.plan_id \
            LEFT JOIN deploy_dispatch_targets t ON t.plan_id = d.plan_id",
    );
    push_filter(qb);
    qb.push(" GROUP BY d.plan_id) AS counted");
}

async fn by(
    pool: &SqlitePool,
    column: &'static str,
    id: &str,
    now_secs: i64,
) -> Result<Option<DispatchView>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut qb = QueryBuilder::new("");
    push_execution_summary(&mut qb, now_secs, "deploy_dispatches", |qb| {
        qb.push(" WHERE ").push(column).push(" = ").push_bind(id);
    });
    let Some(row) = qb.build().fetch_optional(&mut *tx).await? else {
        return Ok(None);
    };
    let plan_id: String = row.try_get("plan_id")?;
    let version: String = row.try_get("version")?;
    let deadline: i64 = row.try_get("deadline")?;
    let deadline_ms = deadline * 1000;
    let rows = sqlx::query(
        "SELECT pc_id, request_id, published_at, delivery_ended, accepted_at, terminal_at, \
                terminal_result_id, terminal_status, terminal_code, terminal_binary_sha256 \
           FROM deploy_dispatch_targets WHERE plan_id = ? ORDER BY pc_id",
    )
    .bind(&plan_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let targets = rows
        .into_iter()
        .map(|row| {
            let accepted_at: Option<i64> = row.try_get("accepted_at")?;
            let terminal_at: Option<i64> = row.try_get("terminal_at")?;
            let terminal = match terminal_at {
                Some(recorded_at) => {
                    let binary_sha256: Option<String> = row.try_get("terminal_binary_sha256")?;
                    Some(TerminalView {
                        result_id: row.try_get("terminal_result_id")?,
                        recorded_at,
                        status: row.try_get("terminal_status")?,
                        code: row.try_get("terminal_code")?,
                        late: recorded_at >= deadline_ms,
                        version: binary_sha256.as_ref().map(|_| version.clone()),
                        binary_sha256,
                    })
                }
                None => None,
            };
            Ok::<_, sqlx::Error>(TargetView {
                pc_id: row.try_get("pc_id")?,
                request_id: row.try_get("request_id")?,
                published_at: row.try_get("published_at")?,
                delivery_ended: row.try_get("delivery_ended")?,
                accepted_at,
                accepted_late: accepted_at.is_some_and(|ms| ms >= deadline_ms),
                no_answer_before_deadline: now_secs >= deadline
                    && terminal_at.is_none_or(|ms| ms >= deadline_ms),
                terminal,
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(DispatchView {
        plan_id,
        exec_id: row.try_get("exec_id")?,
        job_id: row.try_get("job_id")?,
        version,
        initiated_by: row.try_get("initiated_by")?,
        approval_revision: row.try_get("approval_revision")?,
        signer: row.try_get("signer")?,
        created_at: row.try_get("created_at")?,
        deadline,
        revoked_at: row.try_get("revoked_at")?,
        kill_sent_at: row.try_get("kill_sent_at")?,
        target_count: row.try_get("target_count")?,
        success_count: row.try_get("success_count")?,
        failure_count: row.try_get("failure_count")?,
        status: row.try_get("status")?,
        targets,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_shared::{deploy_identity::sign, signing::decode_secret};
    use serde_json::{Value, json};
    use sqlx::sqlite::SqlitePoolOptions;

    const PLAN_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ARCHIVE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BINARY: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const UUID: &str = "70df8583-94ad-4c90-8688-4d48e090418a";
    const WRONG_UUID: &str = "70df8583-94ad-4c90-8688-4d48e090418b";

    async fn fixture() -> (SqlitePool, impl Fn(Domain, &[u8]) -> String) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let sign = seed_dispatch(&pool).await;
        (pool, sign)
    }

    async fn seed_dispatch(pool: &SqlitePool) -> impl Fn(Domain, &[u8]) -> String + use<> {
        sqlx::migrate!("./migrations").run(pool).await.unwrap();
        let key = decode_secret("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=").unwrap();
        let public_key = key.verifying_key().to_bytes();
        sqlx::query(
            "INSERT INTO deploy_plans (
                 plan_id, record_version, plan_digest, content, job_manifest, job_id, role,
                 not_before, expires_at, state, revision, created_by, created_at, approved_by, approved_at
             ) VALUES ('plan', 1, ?, ?, '{}', 'job', 'cli', 1, 100, 'approved', 1, 'creator', 1, 'approver', 1)",
        )
        .bind(PLAN_DIGEST)
        .bind(json!({"artifact":{"identity":{"version":"1.2.3"},"integrity":{"sha256":ARCHIVE}}}).to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO deploy_dispatches (plan_id, exec_id, approval_revision, signer, initiated_by, created_at, deadline)
             VALUES ('plan', 'exec', 1, 'signer', 'operator', 2, 100)",
        )
        .execute(pool)
        .await
        .unwrap();
        for (pc, request_id) in [("pc-a", "request-a"), ("pc-b", "request-b")] {
            sqlx::query(
                "INSERT INTO deploy_dispatch_targets (plan_id, pc_id, request_id, subject, body, headers, result_key)
                 VALUES ('plan', ?, ?, ?, X'00', 'command-header-hidden', ?)",
            )
            .bind(pc)
            .bind(request_id)
            .bind(format!("commands.pc.{pc}"))
            .bind(public_key.as_slice())
            .execute(pool)
            .await
            .unwrap();
        }
        move |domain, body| sign(&key, domain, body)
    }

    fn success(pc_id: &str, request_id: &str, id: &str) -> ExecResult {
        // These timestamps deliberately disagree with broker arrival.
        let host_time = chrono::DateTime::from_timestamp(500, 0).unwrap();
        ExecResult {
            result_id: id.into(),
            request_id: request_id.into(),
            exec_id: Some("exec".into()),
            parent_result_id: None,
            pc_id: pc_id.into(),
            exit_code: 0,
            skipped: Some(false),
            stdout: json!({
                "schema": RESULT_SCHEMA,
                "status": "installed_verified",
                "code": "installed",
                "installed_verified": true,
                "plan_digest": PLAN_DIGEST,
                "version": "1.2.3",
                "artifact_sha256": ARCHIVE,
                "binary_sha256": BINARY,
                "execution": "kanade 1.2.3",
                "recovered": false,
            })
            .to_string(),
            stderr: String::new(),
            started_at: host_time,
            finished_at: host_time,
            stdout_object: None,
            stderr_object: None,
            manifest_id: Some("job".into()),
            collect_object: None,
        }
    }

    fn accepted(terminal: &ExecResult, terminal_result_id: &str) -> ExecResult {
        let mut r = terminal.clone();
        r.result_id = typed_accepted_result_id(&r.request_id, &r.pc_id);
        r.exit_code = EXIT_TYPED_ACCEPTED;
        r.skipped = Some(true);
        r.stdout = json!({
            "schema": RESULT_SCHEMA,
            "status": "accepted",
            "code": "accepted",
            "plan_id": "plan",
            "plan_digest": PLAN_DIGEST,
            "terminal_result_id": terminal_result_id,
        })
        .to_string();
        r
    }

    async fn send(
        pool: &SqlitePool,
        r: &ExecResult,
        sign: &impl Fn(Domain, &[u8]) -> String,
        subject: &str,
        ms: Option<i64>,
    ) {
        let bytes = serde_json::to_vec(r).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER, sign(Domain::Result, &bytes).as_str());
        assert!(
            intercept(pool, subject, Some(&headers), &bytes, r, || ms)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn terminal_and_acceptance_replay_independently_and_only_on_time_success_counts() {
        let (pool, sign) = fixture().await;
        let a = success("pc-a", "request-a", UUID);
        let b = success("pc-b", "request-b", WRONG_UUID);
        send(&pool, &a, &sign, "results.request-a", Some(100_000)).await;
        send(&pool, &b, &sign, "results.request-b", Some(92_000)).await;
        send(
            &pool,
            &accepted(&a, WRONG_UUID),
            &sign,
            "results.request-a",
            Some(90_000),
        )
        .await;

        let view = by_plan(&pool, "plan", 101).await.unwrap().unwrap();
        assert_eq!(view.status, "failed");
        assert_eq!((view.success_count, view.failure_count), (1, 1));
        assert!(view.targets[0].no_answer_before_deadline);
        assert!(view.targets[0].terminal.as_ref().unwrap().late);
        assert_eq!(view.targets[0].accepted_at, None);

        let accepted_a = accepted(&a, UUID);
        for ms in [100_010, 89_000, 90_000] {
            send(&pool, &accepted_a, &sign, "results.request-a", Some(ms)).await;
        }
        for ms in [99_999, 100_010] {
            send(&pool, &a, &sign, "results.request-a", Some(ms)).await;
        }

        let view = by_exec(&pool, "exec", 101).await.unwrap().unwrap();
        assert_eq!(view.status, "installed_verified");
        assert_eq!((view.success_count, view.failure_count), (2, 0));
        assert!(!view.targets[0].no_answer_before_deadline);
        assert_eq!(view.targets[0].accepted_at, Some(89_000));
        assert!(!view.targets[0].accepted_late);
        assert_eq!(view.targets[1].accepted_at, None);
        let report = view.targets[0].terminal.as_ref().unwrap();
        assert_eq!(report.recorded_at, 99_999);
        assert_eq!(report.binary_sha256.as_deref(), Some(BINARY));
        assert!(!report.late);
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("command-header-hidden"));
        assert!(!json.contains("kanade 1.2.3"));
        assert!(!json.contains("result_key"));
    }

    #[tokio::test]
    async fn wrong_auth_identity_and_terminal_facts_do_not_project() {
        let (pool, sign) = fixture().await;
        let valid = success("pc-a", "request-a", UUID);
        let subject = "results.request-a";
        send(
            &pool,
            &valid,
            &|_, body| sign(Domain::Heartbeat, body),
            subject,
            Some(9_000),
        )
        .await;
        send(&pool, &valid, &sign, "results.wrong", Some(9_000)).await;
        send(&pool, &valid, &sign, subject, None).await;
        for (field, value) in [
            ("version", json!("9.0.0")),
            ("artifact_sha256", json!(BINARY)),
            ("binary_sha256", json!("bad")),
            ("plan_digest", json!(ARCHIVE)),
            ("code", json!("arbitrary-error")),
            ("code", json!("cancelled")),
            ("installed_verified", json!(false)),
        ] {
            let mut r = valid.clone();
            let mut stdout: Value = serde_json::from_str(&r.stdout).unwrap();
            stdout[field] = value;
            r.stdout = stdout.to_string();
            send(&pool, &r, &sign, subject, Some(9_000)).await;
        }
        for r in [
            ExecResult {
                pc_id: "pc-b".into(),
                ..valid.clone()
            },
            ExecResult {
                exec_id: Some("unrelated".into()),
                ..valid.clone()
            },
            ExecResult {
                result_id: "unbound".into(),
                ..valid.clone()
            },
            ExecResult {
                skipped: Some(true),
                ..valid.clone()
            },
            ExecResult {
                exit_code: 1,
                ..valid.clone()
            },
        ] {
            send(&pool, &r, &sign, subject, Some(9_000)).await;
        }
        let view = by_exec(&pool, "exec", 99).await.unwrap().unwrap();
        assert_eq!(view.status, "pending");
        assert!(
            view.targets
                .iter()
                .all(|t| t.terminal.is_none() && t.accepted_at.is_none())
        );

        let mut noop = valid;
        let mut stdout: Value = serde_json::from_str(&noop.stdout).unwrap();
        stdout["status"] = json!("unverified");
        stdout["code"] = json!("no_op_not_observed");
        stdout["installed_verified"] = json!(false);
        stdout["execution"] = Value::Null;
        noop.stdout = stdout.to_string();
        noop.stderr = "no_op_not_observed".into();
        noop.exit_code = 1;
        send(&pool, &noop, &sign, subject, Some(10_000)).await;
        let b = success("pc-b", "request-b", WRONG_UUID);
        send(&pool, &b, &sign, "results.request-b", Some(11_000)).await;
        let view = by_exec(&pool, "exec", 99).await.unwrap().unwrap();
        assert_eq!(view.status, "failed");
        assert_eq!((view.success_count, view.failure_count), (1, 1));
        assert_eq!(
            view.targets[0].terminal.as_ref().unwrap().status,
            "unverified"
        );
        assert!(!view.targets[0].no_answer_before_deadline);
    }

    #[tokio::test]
    async fn acknowledgement_and_unconfirmed_delivery_are_not_installations() {
        let (pool, _) = fixture().await;
        sqlx::query(
            "UPDATE deploy_dispatch_targets SET published_at = 90 WHERE request_id = 'request-a'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE deploy_dispatch_targets SET delivery_ended = 'delivery_unconfirmed' WHERE request_id = 'request-b'")
            .execute(&pool).await.unwrap();
        let view = by_plan(&pool, "plan", 99).await.unwrap().unwrap();
        assert_eq!(view.status, "running");
        assert_eq!((view.success_count, view.failure_count), (0, 1));
        assert_eq!(view.targets[0].published_at, Some(90));
        assert!(
            view.targets
                .iter()
                .all(|target| target.accepted_at.is_none())
        );
        sqlx::query("UPDATE deploy_dispatch_targets SET accepted_at = 95000, \
                     delivery_ended = 'delivery_unconfirmed', published_at = NULL WHERE request_id = 'request-a'")
            .execute(&pool).await.unwrap();
        let accepted = by_plan(&pool, "plan", 99).await.unwrap().unwrap();
        assert_eq!(accepted.status, "running");
        assert_eq!(accepted.failure_count, 1);
        let view = by_plan(&pool, "plan", 100).await.unwrap().unwrap();
        assert_eq!(view.status, "failed");
        assert_eq!((view.success_count, view.failure_count), (0, 2));
        assert!(
            view.targets
                .iter()
                .all(|target| target.no_answer_before_deadline)
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable nats-server on PATH"]
    async fn broker_results_keep_late_deployments_separate_from_shell_history() {
        use std::{process::Command, time::Duration};

        use async_nats::jetstream::{self, consumer::PullConsumer};
        use kanade_shared::{
            kv::{BUCKET_JOBS, STREAM_RESULTS},
            subject,
        };

        use crate::{
            api::test_broker::TestBroker,
            projector::{results, spec_cache::ExplodeSpecCache},
        };

        let (nats, _broker, _) =
            TestBroker::start_with_connector(Command::new("nats-server"), async |url| {
                Ok(async_nats::connect(url).await?)
            })
            .await
            .unwrap();
        let js = jetstream::new(nats);
        let stream = js
            .create_stream(jetstream::stream::Config {
                name: STREAM_RESULTS.into(),
                subjects: vec!["results.>".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        js.create_key_value(jetstream::kv::Config {
            bucket: BUCKET_JOBS.into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let db = tempfile::tempdir().unwrap();
        let path = db.path().join("kanade.db");
        let options = crate::shutdown::sqlite_options(path.to_str().unwrap()).unwrap();
        let pool = SqlitePool::connect_with(options.clone()).await.unwrap();
        let sign = seed_dispatch(&pool).await;
        // Start at the persisted PubAck boundary. The separate outbox test
        // exercises the real publisher up to this boundary.
        sqlx::query("UPDATE deploy_dispatch_targets SET published_at = 3 WHERE pc_id = 'pc-a'")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        drop(pool);

        let terminal = success("pc-a", "request-a", UUID);
        let mut terminal_sequence = 0;
        let mut last_sequence = 0;
        let mut shell = terminal.clone();
        shell.result_id = "ordinary-result".into();
        shell.request_id = "ordinary-request".into();
        shell.exec_id = None;
        shell.manifest_id = None;
        for (result, auth) in [
            (&terminal, true),
            (&terminal, true),
            (&success("pc-b", "request-b", WRONG_UUID), false),
            (&shell, false),
        ] {
            let bytes = serde_json::to_vec(result).unwrap();
            let mut headers = HeaderMap::new();
            if auth {
                headers.insert(HEADER, sign(Domain::Result, &bytes).as_str());
            }
            last_sequence = js
                .publish_with_headers(subject::results(&result.request_id), headers, bytes.into())
                .await
                .unwrap()
                .await
                .unwrap()
                .sequence;
            if terminal_sequence == 0 {
                terminal_sequence = last_sequence;
            }
        }
        let broker_time = stream
            .get_raw_message(terminal_sequence)
            .await
            .unwrap()
            .time
            .unix_timestamp_nanos()
            / 1_000_000;

        let pool = SqlitePool::connect_with(options.create_if_missing(false))
            .await
            .unwrap();
        let projector = tokio::spawn(results::run(
            js,
            pool.clone(),
            ExplodeSpecCache::new(),
            None,
        ));
        let acked = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let consumer: Result<PullConsumer, _> =
                    stream.get_consumer(results::CONSUMER_NAME).await;
                if let Ok(mut consumer) = consumer
                    && consumer.info().await.unwrap().ack_floor.stream_sequence == last_sequence
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        projector.abort();
        assert!(projector.await.unwrap_err().is_cancelled());
        acked.expect("projector did not acknowledge all results");

        let view = by_plan(&pool, "plan", chrono::Utc::now().timestamp())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(view.status, "failed");
        assert_eq!((view.success_count, view.failure_count), (0, 2));
        assert_eq!(view.targets[0].published_at, Some(3));
        let projected = view.targets[0].terminal.as_ref().unwrap();
        assert!(projected.late);
        assert_eq!(i128::from(projected.recorded_at), broker_time);
        assert!(view.targets[1].terminal.is_none());

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT request_id, stdout FROM execution_results")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows, [(shell.request_id, shell.stdout)]);
        pool.close().await;
    }

    #[tokio::test]
    async fn only_header_or_reserved_ids_intercept_shell_projection() {
        let (pool, _) = fixture().await;
        let mut r = success("pc-a", "request-a", UUID);
        r.stdout.clear();
        assert!(
            intercept(&pool, "results.request-a", None, b"", &r, || None)
                .await
                .unwrap()
        );
        r.exec_id = Some("ordinary-exec".into());
        assert!(
            intercept(&pool, "results.request-a", None, b"", &r, || None)
                .await
                .unwrap()
        );
        r.request_id = "ordinary-request".into();
        assert!(
            intercept(&pool, "results.request-a", None, b"", &r, || None)
                .await
                .unwrap()
        );
        r.exec_id = Some("exec".into());
        assert!(
            intercept(&pool, "results.ordinary-request", None, b"", &r, || None)
                .await
                .unwrap()
        );
        r.exec_id = Some("ordinary-exec".into());

        let mut headers = HeaderMap::new();
        headers.insert(HEADER, "invalid");
        assert!(
            intercept(
                &pool,
                "results.ordinary-request",
                Some(&headers),
                b"",
                &r,
                || None
            )
            .await
            .unwrap()
        );
        for stdout in [
            r#"{"schema":"kanade.typed_deploy.v1"}"#,
            r#"{"schema":"ordinary"}"#,
        ] {
            r.stdout = stdout.into();
            assert!(
                !intercept(&pool, "results.ordinary-request", None, b"", &r, || None)
                    .await
                    .unwrap()
            );
        }
    }
}
