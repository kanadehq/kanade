//! Authorization and delivery state that cannot be rebuilt by projector replay.

use anyhow::{Context, Result};
use futures::TryStreamExt;
use sqlx::{AssertSqlSafe, Row, SqliteConnection, SqlitePool, TypeInfo, ValueRef};

// Restore parents before children. A table not yet present on the old schema
// has no history to restore; in particular, never infer dispatches from the
// application ledger.
const TABLES: [&str; 6] = [
    "deploy_plans",
    "deploy_plan_applications",
    "deploy_dispatches",
    "deploy_dispatch_targets",
    // Losing the artifact generation ledger makes reconciliation purge the
    // broker objects that already-committed dispatches can still need.
    "deployment_artifacts",
    // Preserve the monotonic withdrawal/replay boundary across a rebuild.
    "deploy_capability_reports",
];

#[derive(Default)]
pub(crate) struct Snapshot {
    tables: Vec<Table>,
}

struct Table {
    name: &'static str,
    columns: String,
    rows: Vec<Vec<Cell>>,
}

// Dispatch payloads and headers are not for logs or Debug output.
enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Snapshot {
    pub(crate) async fn read(pool: &SqlitePool) -> Result<Self> {
        let mut tx = pool.begin().await?;
        let mut snapshot = Self::default();
        for name in TABLES {
            // An absent table yields no columns. Skip hidden/generated columns
            // so the replacement schema is free to compute them itself.
            let columns: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM pragma_table_xinfo(?, 'main') WHERE hidden = 0 ORDER BY cid",
            )
            .bind(name)
            .fetch_all(&mut *tx)
            .await
            .with_context(|| format!("read schema of {name}"))?;
            if columns.is_empty() {
                continue;
            }
            let column_count = columns.len();
            let columns = columns
                .iter()
                .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", ");
            let mut rows = Vec::new();
            let mut stream =
                sqlx::query(AssertSqlSafe(format!("SELECT {columns} FROM main.{name}")))
                    .fetch(&mut *tx);
            while let Some(row) = stream
                .try_next()
                .await
                .with_context(|| format!("read {name}"))?
            {
                let cells = (0..column_count)
                    .map(|i| {
                        let raw = row.try_get_raw(i)?;
                        Ok(if raw.is_null() {
                            Cell::Null
                        } else {
                            match raw.type_info().name() {
                                "INTEGER" => Cell::Integer(row.try_get_unchecked(i)?),
                                "REAL" => Cell::Real(row.try_get_unchecked(i)?),
                                "TEXT" => Cell::Text(row.try_get_unchecked(i)?),
                                "BLOB" => Cell::Blob(row.try_get_unchecked(i)?),
                                _ => anyhow::bail!("unexpected SQLite storage class"),
                            }
                        })
                    })
                    .collect::<Result<Vec<_>>>()
                    .with_context(|| format!("decode {name}"))?;
                rows.push(cells);
            }
            if !rows.is_empty() {
                snapshot.tables.push(Table {
                    name,
                    columns,
                    rows,
                });
            }
        }
        tx.commit().await?;
        Ok(snapshot)
    }

    pub(crate) async fn restore(&self, conn: &mut SqliteConnection) -> Result<()> {
        for Table {
            name,
            columns,
            rows,
        } in &self.tables
        {
            let placeholders = std::iter::repeat_n("?", rows[0].len())
                .collect::<Vec<_>>()
                .join(", ");
            let insert = format!("INSERT INTO main.{name} ({columns}) VALUES ({placeholders})");
            for row in rows {
                let mut query = sqlx::query(AssertSqlSafe(insert.as_str()));
                for cell in row {
                    query = match cell {
                        Cell::Null => query.bind(Option::<i64>::None),
                        Cell::Integer(value) => query.bind(*value),
                        Cell::Real(value) => query.bind(*value),
                        Cell::Text(value) => query.bind(value.as_str()),
                        Cell::Blob(value) => query.bind(value.as_slice()),
                    };
                }
                query
                    .execute(&mut *conn)
                    .await
                    .with_context(|| format!("restore {name}"))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn legacy_schema() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE agents (pc_id TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../migrations/20261024000000_deploy_plans.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn install_dispatch_schema(pool: &SqlitePool) {
        sqlx::raw_sql(concat!(
            include_str!("../migrations/20261231000000_deployment_artifacts.sql"),
            "\n",
            include_str!("../migrations/20270101000000_deploy_dispatches.sql"),
        ))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn add_plan(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO deploy_plans (
                 plan_id, record_version, plan_digest, content, job_manifest, job_id, role,
                 not_before, expires_at, state, revision, created_by, created_at, approved_by,
                 approved_at
             ) VALUES ('plan', 1, ?, ?, '{}', 'job', 'client', 10, 90, 'approved', 1, 'creator', 8,
                       'reviewer', 9)",
        )
        .bind("ab".repeat(32))
        .bind("creator's plan")
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO deploy_plan_applications VALUES ('plan', 'pc', 'exec', 12)")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn restores_old_plan_and_single_use_ledger_without_creating_dispatch() {
        let old = legacy_schema().await;
        add_plan(&old).await;
        let snapshot = Snapshot::read(&old).await.unwrap();
        old.close().await;
        let rebuilt = legacy_schema().await;
        install_dispatch_schema(&rebuilt).await;
        let mut tx = rebuilt.begin().await.unwrap();
        snapshot.restore(&mut tx).await.unwrap();
        tx.commit().await.unwrap();

        let record: (String, String, i64, Option<String>, String, i64) = sqlx::query_as(
            "SELECT p.content, p.state, p.revision, p.revoked_by, a.exec_id, a.applied_at
             FROM deploy_plans p JOIN deploy_plan_applications a USING (plan_id)
             WHERE a.pc_id = 'pc'",
        )
        .fetch_one(&rebuilt)
        .await
        .unwrap();
        assert_eq!(
            record,
            (
                "creator's plan".into(),
                "approved".into(),
                1,
                None,
                "exec".into(),
                12
            )
        );
        let dispatches: i64 = sqlx::query_scalar("SELECT count(*) FROM deploy_dispatches")
            .fetch_one(&rebuilt)
            .await
            .unwrap();
        assert_eq!(dispatches, 0);
    }

    #[tokio::test]
    async fn preserves_exact_dispatch_payload_and_progress() {
        let old = legacy_schema().await;
        install_dispatch_schema(&old).await;
        add_plan(&old).await;
        sqlx::query(
            "INSERT INTO deploy_dispatches (
                plan_id, exec_id, approval_revision, signer, initiated_by, created_at, deadline
             ) VALUES ('plan', 'exec', 1, 'signer', 'operator', 12, 90)",
        )
        .execute(&old)
        .await
        .unwrap();
        sqlx::query("INSERT INTO deployment_artifacts VALUES ('object', 'ready', ?, 17, 11)")
            .bind("a".repeat(32))
            .execute(&old)
            .await
            .unwrap();
        let body = [0, 0xff, 2];
        let headers = r#"{"signature":"first/last='"}"#;
        let key = [0x81; 32];
        sqlx::query(
            "INSERT INTO deploy_dispatch_targets (
                plan_id, pc_id, request_id, subject, body, headers, result_key, published_at,
                accepted_at
             ) VALUES ('plan', 'pc', 'request', 'subject', ?, ?, ?, 13, 14)",
        )
        .bind(body.as_slice())
        .bind(headers)
        .bind(key.as_slice())
        .execute(&old)
        .await
        .unwrap();

        let snapshot = Snapshot::read(&old).await.unwrap();
        old.close().await;
        let rebuilt = legacy_schema().await;
        install_dispatch_schema(&rebuilt).await;
        let mut tx = rebuilt.begin().await.unwrap();
        snapshot.restore(&mut tx).await.unwrap();
        tx.commit().await.unwrap();

        let (restored_body, restored_headers, restored_key, exec_id, published_at, accepted_at): (
            Vec<u8>,
            String,
            Vec<u8>,
            String,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT t.body, t.headers, t.result_key, d.exec_id, t.published_at, t.accepted_at
             FROM deploy_dispatch_targets t JOIN deploy_dispatches d USING (plan_id)
             WHERE t.request_id = 'request'",
        )
        .fetch_one(&rebuilt)
        .await
        .unwrap();
        // Avoid emitting body/header/key contents even if this test fails.
        assert!(restored_body == body && restored_headers == headers && restored_key == key);
        assert_eq!(
            (exec_id.as_str(), published_at, accepted_at),
            ("exec", 13, 14)
        );
        let artifact: (String, String, i64) = sqlx::query_as(
            "SELECT state, nuid, size_bytes FROM deployment_artifacts WHERE object_key = 'object'",
        )
        .fetch_one(&rebuilt)
        .await
        .unwrap();
        assert_eq!(artifact, ("ready".into(), "a".repeat(32), 17));
    }
}
