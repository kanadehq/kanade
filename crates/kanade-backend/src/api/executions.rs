//! `GET /api/executions` and `GET /api/executions/{exec_id}` — shell
//! executions and authenticated typed deployment dispatches.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use tracing::warn;

use crate::deploy_results::{self, DispatchView};

#[derive(Serialize)]
pub struct ExecutionRow {
    pub exec_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// `Manifest.id` of the job that was fired (= `jobs.{id}`).
    pub job_id: String,
    pub version: String,
    pub initiated_by: String,
    pub initiated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub target_count: i64,
    pub success_count: i64,
    pub failure_count: i64,
    /// Shell status comes from the projector; deployment status reflects
    /// authenticated reports and the dispatch deadline.
    pub status: String,
}

#[derive(Deserialize)]
pub struct ListParams {
    #[serde(default = "default_limit")]
    pub limit: u32,
    /// Optional filter on `executions.job_id` (the cmd id, not the
    /// exec_id) — lets the SPA show only fires of one job.
    pub job_id: Option<String>,
    /// Optional execution status filter. Unknown values match nothing.
    pub status: Option<String>,
}

fn default_limit() -> u32 {
    50
}

/// `GET /api/executions` — list, newest-first. The 'pending' status
/// rows show ones that haven't received any results yet; 'running'
/// rows are partially complete; 'completed' rows have all
/// `target_count` results in.
pub async fn list(
    State(pool): State<SqlitePool>,
    Query(params): Query<ListParams>,
) -> Result<Json<Vec<ExecutionRow>>, StatusCode> {
    let job_id = params.job_id.as_deref().filter(|s| !s.is_empty());
    let status = params.status.as_deref().filter(|s| !s.is_empty());
    let limit = i64::from(params.limit);
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "WITH shell_page AS (\
             SELECT exec_id, job_id, version, initiated_by, initiated_at, \
                    target_count, success_count, failure_count, status, NULL AS plan_id, history_at \
               FROM executions",
    );
    if let Some(job_id) = job_id {
        qb.push(" WHERE job_id = ").push_bind(job_id);
    }
    if let Some(status) = status {
        qb.push(if job_id.is_some() { " AND " } else { " WHERE " })
            .push("status = ")
            .push_bind(status);
    }
    qb.push(" ORDER BY history_at DESC, exec_id LIMIT ")
        .push_bind(limit)
        .push("), typed_page AS (");
    deploy_results::push_execution_page(
        &mut qb,
        chrono::Utc::now().timestamp(),
        job_id,
        status,
        limit,
    );
    // Both pages use the same time/ID order as the merge. plan_id breaks
    // cross-source ties if a shell execution and dispatch share an ID.
    qb.push(
        ") SELECT * FROM shell_page \
           UNION ALL \
           SELECT exec_id, job_id, version, initiated_by, initiated_at, \
                  target_count, success_count, failure_count, status, plan_id, \
                  strftime('%Y-%m-%dT%H:%M:%S.000000000', created_at, 'unixepoch') AS history_at \
             FROM typed_page \
           ORDER BY history_at DESC, exec_id, plan_id LIMIT ",
    )
    .push_bind(limit);

    let rows = qb.build().fetch_all(&pool).await.map_err(|e| {
        warn!(error = %e, "list executions");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(rows.into_iter().map(row_to_execution).collect()))
}

/// `GET /api/executions/{exec_id}` — a shell run and its results, or a
/// deployment dispatch with its authenticated per-target reports.
pub async fn detail(
    State(pool): State<SqlitePool>,
    Path(exec_id): Path<String>,
) -> Result<Json<ExecutionDetail>, StatusCode> {
    if let Some(dispatch) = deploy_results::by_exec(&pool, &exec_id, chrono::Utc::now().timestamp())
        .await
        .map_err(|e| {
            warn!(error = %e, "detail deployment execution");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    {
        return Ok(Json(ExecutionDetail {
            execution: ExecutionRow {
                exec_id,
                plan_id: Some(dispatch.plan_id.clone()),
                job_id: dispatch.job_id.clone(),
                version: dispatch.version.clone(),
                initiated_by: dispatch.initiated_by.clone(),
                initiated_at: chrono::DateTime::from_timestamp(dispatch.created_at, 0),
                target_count: dispatch.target_count,
                success_count: dispatch.success_count,
                failure_count: dispatch.failure_count,
                status: dispatch.status.clone(),
            },
            results: Vec::new(),
            dispatch: Some(dispatch),
        }));
    }
    let row = sqlx::query(
        "SELECT exec_id, job_id, version, initiated_by, initiated_at, \
                target_count, success_count, failure_count, status, NULL AS plan_id \
           FROM executions WHERE exec_id = ?",
    )
    .bind(&exec_id)
    .fetch_optional(&pool)
    .await
    .map_err(|e| {
        warn!(error = %e, "detail execution");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let execution = match row {
        Some(r) => row_to_execution(r),
        None => return Err(StatusCode::NOT_FOUND),
    };
    let result_rows = sqlx::query(
        "SELECT result_id, request_id, pc_id, exit_code, skipped, started_at,
                finished_at, recorded_at
           FROM execution_results
          WHERE exec_id = ?
          ORDER BY recorded_at DESC",
    )
    .bind(&exec_id)
    .fetch_all(&pool)
    .await
    .map_err(|e| {
        warn!(error = %e, "detail execution results");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let results: Vec<ExecutionResultSummary> = result_rows
        .into_iter()
        .map(|r| ExecutionResultSummary {
            result_id: r.try_get("result_id").unwrap_or_default(),
            request_id: r.try_get("request_id").unwrap_or_default(),
            pc_id: r.try_get("pc_id").unwrap_or_default(),
            exit_code: r.try_get("exit_code").unwrap_or(0),
            skipped: r.try_get("skipped").unwrap_or(false),
            started_at: r.try_get("started_at").ok(),
            finished_at: r.try_get("finished_at").ok(),
        })
        .collect();
    Ok(Json(ExecutionDetail {
        execution,
        results,
        dispatch: None,
    }))
}

#[derive(Serialize)]
pub struct ExecutionDetail {
    pub execution: ExecutionRow,
    pub results: Vec<ExecutionResultSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatch: Option<DispatchView>,
}

/// Trimmed projection of `execution_results` — stdout / stderr are
/// dropped from the list so a big fan-out's detail payload doesn't
/// balloon. The Activity detail page fetches per-result full payloads
/// via the existing `GET /api/results/{result_id}` on demand.
#[derive(Serialize)]
pub struct ExecutionResultSummary {
    pub result_id: String,
    pub request_id: String,
    pub pc_id: String,
    pub exit_code: i64,
    /// The agent published this row instead of running the script;
    /// `exit_code` then says why.
    pub skipped: bool,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn row_to_execution(r: sqlx::sqlite::SqliteRow) -> ExecutionRow {
    ExecutionRow {
        exec_id: r.try_get("exec_id").unwrap_or_default(),
        plan_id: r.try_get("plan_id").unwrap_or_default(),
        job_id: r.try_get("job_id").unwrap_or_default(),
        version: r.try_get("version").unwrap_or_default(),
        initiated_by: r.try_get("initiated_by").unwrap_or_default(),
        initiated_at: r.try_get("initiated_at").ok(),
        target_count: r.try_get("target_count").unwrap_or(0),
        success_count: r.try_get("success_count").unwrap_or(0),
        failure_count: r.try_get("failure_count").unwrap_or(0),
        status: r.try_get("status").unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    #[tokio::test]
    async fn list_merges_newest_matching_shell_and_deployment_executions() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO executions
                 (exec_id, job_id, version, initiated_by, initiated_at, target_count, status)
             VALUES
                 ('shell-other', 'other', '1', 'operator', '1970-01-01T00:00:16+00:00', 1, 'pending'),
                 ('shell-running', 'job', '1', 'operator', '1970-01-01T00:00:13+00:00', 1, 'running'),
                 ('z-newest-fraction', 'job', '1', 'operator', '1970-01-01T00:00:10.000000002+00:00', 1, 'pending'),
                 ('y-older-fraction', 'job', '1', 'operator', '1970-01-01T00:00:10.000000001+00:00', 1, 'pending'),
                 ('a-shell-exact', 'job', '1', 'operator', '1970-01-01T00:00:10.000+00:00', 1, 'pending'),
                 ('c-shell-legacy', 'job', '1', 'operator', '1970-01-01 00:00:10', 1, 'pending')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let deadline = chrono::Utc::now().timestamp() + 3600;
        for (plan_id, exec_id, job_id, created_at, installed) in [
            ("other", "deploy-other", "other", 15, false),
            ("installed", "deploy-installed", "job", 14, true),
            ("exact", "b-deploy-exact", "job", 10, false),
            ("older", "deploy-older", "job", 9, false),
        ] {
            sqlx::query(
                "INSERT INTO deploy_plans (
                     plan_id, record_version, plan_digest, content, job_manifest, job_id, role,
                     not_before, expires_at, state, revision, created_by, created_at, approved_by, approved_at
                 ) VALUES (?, 1, ?, '{\"artifact\":{\"identity\":{\"version\":\"1\"}}}',
                           '{}', ?, 'cli', 1, ?, 'approved', 1, 'creator', 1, 'approver', 1)",
            )
            .bind(plan_id)
            .bind("a".repeat(64))
            .bind(job_id)
            .bind(deadline)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO deploy_dispatches
                     (plan_id, exec_id, approval_revision, signer, initiated_by, created_at, deadline)
                 VALUES (?, ?, 1, 'signer', 'operator', ?, ?)",
            )
            .bind(plan_id)
            .bind(exec_id)
            .bind(i64::from(created_at))
            .bind(deadline)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO deploy_dispatch_targets
                     (plan_id, pc_id, request_id, subject, body, headers, result_key, terminal_at, terminal_status)
                 VALUES (?, 'pc', ?, 'commands.pc.pc', X'00', '{}', zeroblob(32), ?, ?)",
            )
            .bind(plan_id)
            .bind(exec_id)
            .bind(installed.then_some(14_000_i64))
            .bind(installed.then_some("installed_verified"))
            .execute(&pool)
            .await
            .unwrap();
        }

        async fn page(
            pool: &SqlitePool,
            limit: u32,
            job_id: Option<&str>,
            status: Option<&str>,
        ) -> Vec<ExecutionRow> {
            list(
                State(pool.clone()),
                Query(ListParams {
                    limit,
                    job_id: job_id.map(str::to_owned),
                    status: status.map(str::to_owned),
                }),
            )
            .await
            .unwrap()
            .0
        }

        let first = page(&pool, 3, None, None).await;
        assert_eq!(
            first
                .iter()
                .map(|row| row.exec_id.as_str())
                .collect::<Vec<_>>(),
            ["shell-other", "deploy-other", "deploy-installed"]
        );
        assert_eq!(first[2].status, "installed_verified");
        assert_eq!(first[2].success_count, 1);

        let by_job = page(&pool, 1, Some("job"), None).await;
        assert_eq!(by_job[0].exec_id, "deploy-installed");
        let running = page(&pool, 1, None, Some("running")).await;
        assert_eq!(running[0].exec_id, "shell-running");
        let installed = page(&pool, 1, None, Some("installed_verified")).await;
        assert_eq!(installed[0].exec_id, "deploy-installed");

        let pending = page(&pool, 5, Some("job"), Some("pending")).await;
        assert_eq!(
            pending
                .iter()
                .map(|row| row.exec_id.as_str())
                .collect::<Vec<_>>(),
            [
                "z-newest-fraction",
                "y-older-fraction",
                "a-shell-exact",
                "b-deploy-exact",
                "c-shell-legacy",
            ]
        );
        assert_eq!(pending[3].plan_id.as_deref(), Some("exact"));
        assert_eq!(pending[3].target_count, 1);
        assert!(page(&pool, 1, None, Some("unknown")).await.is_empty());
    }
}
