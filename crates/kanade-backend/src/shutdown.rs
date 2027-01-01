//! SQLite retention and orderly backend teardown (#1433).

use std::{future::Future, str::FromStr, time::Duration};

use anyhow::{Context, Result};
use sqlx::{
    ConnectOptions, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
};
use tokio::task::JoinHandle;

// Retained WAL size after reuse, NOT a hard cap: active readers or a large
// transaction can still grow the WAL beyond this until checkpointing succeeds.
const WAL_RETAIN_BYTES: u64 = 16 * 1024 * 1024;
/// How long a writer waits for SQLite's write lock before failing. Work done
/// while holding that lock must finish well inside it.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

// Keep below deploy-backend.ps1's 30-second service-stop wait.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(25);

/// Windows: how long a stop waits for the publisher trust mirror's local I/O
/// in flight (a writer-lock wait, a checkpoint or a volume flush). It runs
/// concurrently with, and well inside, [`CLOSE_TIMEOUT`]; an idle mirror
/// returns at once.
#[cfg(windows)]
pub(crate) const MIRROR_DRAIN_BUDGET: Duration = Duration::from_secs(3);

/// Set when the mirror's blocking I/O outlived [`MIRROR_DRAIN_BUDGET`]. The
/// runtime owner must then shut down without waiting for blocking tasks:
/// a normal runtime drop would wait for that I/O without any bound.
#[cfg(windows)]
static MIRROR_IO_ABANDONED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Drop `runtime` after [`BackendResources::close`]. Unchanged (a normal
/// drop) unless the mirror's I/O was abandoned at its drain budget; then the
/// blocking task is left to process exit instead of being waited for.
#[cfg(windows)]
pub(crate) fn drop_runtime(runtime: tokio::runtime::Runtime) {
    if MIRROR_IO_ABANDONED.load(std::sync::atomic::Ordering::SeqCst) {
        runtime.shutdown_background();
    } else {
        drop(runtime);
    }
}

/// Shared writable connection settings, including retention on every connection.
pub(crate) fn sqlite_options(path: &str) -> Result<SqliteConnectOptions> {
    Ok(SqliteConnectOptions::from_str(&format!("sqlite://{path}"))
        .with_context(|| format!("parse sqlite path {path}"))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(BUSY_TIMEOUT)
        .pragma("journal_size_limit", WAL_RETAIN_BYTES.to_string()))
}

/// Deployment consumption and result commits must survive an external publish
/// or ACK. Set FULL before any transaction, on a connection that is never pooled.
pub(crate) async fn deployment_writer(pool: &SqlitePool) -> Result<SqliteConnection, sqlx::Error> {
    pool.connect_options()
        .as_ref()
        .clone()
        .synchronous(SqliteSynchronous::Full)
        .connect()
        .await
}

#[derive(Default)]
/// Own pools and top-level tasks independently of cancellable backend work.
pub(crate) struct BackendResources {
    pub writer: Option<SqlitePool>,
    pub reader: Option<SqlitePool>,
    pub publisher_trust_mirror: Option<crate::publisher_trust_mirror::Worker>,
    tasks: Vec<JoinHandle<()>>,
}

impl BackendResources {
    /// Spawn a task that must be cancelled and joined before pool closure.
    pub fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.track(tokio::spawn(task));
    }

    /// Adopt a task started by a helper such as the periodic cleanup worker.
    pub fn track(&mut self, task: JoinHandle<()>) {
        self.tasks.push(task);
    }

    /// Stop tracked work and await ordered pool closure within the stop budget.
    pub async fn close(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        #[cfg(unix)]
        let mirror = self
            .publisher_trust_mirror
            .take()
            .map(|worker| worker.stop());
        // Signal the stop before closing SQLite so a lock wait or a commit
        // not yet at rename is abandoned while the pools drain.
        #[cfg(windows)]
        let drain = drain_publisher_trust_mirror(
            self.publisher_trust_mirror
                .take()
                .map(|worker| worker.stop()),
        );
        let close = async {
            for task in self.tasks.drain(..) {
                let _ = task.await;
            }
            // Close readers first so the last writable connection can perform
            // SQLite's close-time checkpoint and remove the WAL. Pool::close
            // rejects new acquisitions through ALL clones and waits for checked
            // out connections (including HTTP handlers) to finish.
            if let Some(reader) = &self.reader {
                reader.close().await;
            }
            if let Some(writer) = &self.writer {
                writer.close().await;
            }
        };
        #[cfg(windows)]
        let close = async {
            tokio::join!(close, drain);
        };
        if tokio::time::timeout(CLOSE_TIMEOUT, close).await.is_err() {
            tracing::warn!("SQLite shutdown timed out; WAL recovery will run on next open");
        } else {
            tracing::info!("backend tasks stopped and SQLite pools closed");
        }
        #[cfg(unix)]
        if let Some(mirror) = mirror
            && let Err(error) = mirror.await
        {
            tracing::error!(%error, "publisher trust mirror task failed");
        }
    }
}

/// Stop the Windows publisher trust mirror and wait for its local I/O in
/// flight, for at most [`MIRROR_DRAIN_BUDGET`]. Without the opt-in there is
/// no worker and nothing to wait for.
#[cfg(windows)]
async fn drain_publisher_trust_mirror(task: Option<JoinHandle<()>>) {
    let Some(task) = task else {
        return;
    };
    match tokio::time::timeout(MIRROR_DRAIN_BUDGET, task).await {
        Ok(Ok(())) => tracing::info!("publisher trust mirror stopped"),
        Ok(Err(error)) => tracing::error!(%error, "publisher trust mirror task failed"),
        // The blocking task keeps running; a rename it already performed
        // is confirmed by the next start, not by this stop.
        Err(_) => {
            MIRROR_IO_ABANDONED.store(true, std::sync::atomic::Ordering::SeqCst);
            tracing::warn!(
                "publisher trust mirror local I/O did not finish within its stop budget; \
                 outcome not confirmed"
            );
        }
    }
}

/// Wait for console Ctrl+C, or SIGTERM when running under a Unix service manager.
pub(crate) async fn console_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl+C handler");
    };
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, sqlite::SqlitePoolOptions};

    #[tokio::test]
    async fn wal_shrinks_on_reuse_and_every_writer_has_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retention.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(sqlite_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        let mut first = pool.acquire().await.unwrap();
        let mut second = pool.acquire().await.unwrap();
        for connection in [&mut first, &mut second] {
            let limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
            assert_eq!(limit, WAL_RETAIN_BYTES as i64);
        }
        sqlx::query("CREATE TABLE payload (data BLOB)")
            .execute(&mut *first)
            .await
            .unwrap();
        // A single large commit can exceed the retention limit. Its automatic
        // checkpoint completes, then the next write reuses and shrinks the WAL.
        sqlx::query("INSERT INTO payload VALUES (zeroblob(20971520))")
            .execute(&mut *first)
            .await
            .unwrap();
        let wal = dir.path().join("retention.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > WAL_RETAIN_BYTES);
        sqlx::query("INSERT INTO payload VALUES (X'01')")
            .execute(&mut *first)
            .await
            .unwrap();
        assert!(std::fs::metadata(&wal).unwrap().len() <= WAL_RETAIN_BYTES);
        drop(first);
        drop(second);
        pool.close().await;
    }

    #[tokio::test]
    async fn deployment_sync_is_separate_from_ordinary_pool_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deployment-sync.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(sqlite_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        let mut deployment = deployment_writer(&pool).await.unwrap();
        let mode: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut deployment)
            .await
            .unwrap();
        assert_eq!(mode, 2); // FULL
        let mut first = pool.acquire().await.unwrap();
        let mut second = pool.acquire().await.unwrap();
        for ordinary in [&mut first, &mut second] {
            let mode: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut **ordinary)
                .await
                .unwrap();
            assert_eq!(mode, 1); // NORMAL
        }
        deployment.close().await.unwrap();
        drop((first, second));
        pool.close().await;
    }

    #[tokio::test]
    async fn shutdown_releases_tasks_waits_for_readers_and_preserves_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shutdown.db");
        let writer = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(sqlite_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        sqlx::query("CREATE TABLE payload (id INTEGER)")
            .execute(&writer)
            .await
            .unwrap();
        sqlx::query("INSERT INTO payload VALUES (1)")
            .execute(&writer)
            .await
            .unwrap();
        let reader = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&path).read_only(true))
            .await
            .unwrap();
        let mut read_tx = reader.begin().await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payload")
            .fetch_one(&mut *read_tx)
            .await
            .unwrap();
        let mut resources = BackendResources {
            writer: Some(writer.clone()),
            reader: Some(reader.clone()),
            ..Default::default()
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task_pool = writer.clone();
        resources.spawn(async move {
            let mut tx = task_pool.begin().await.unwrap();
            sqlx::query("INSERT INTO payload VALUES (2)")
                .execute(&mut *tx)
                .await
                .unwrap();
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(tx);
        });
        ready_rx.await.unwrap();
        let closing = tokio::spawn(async move { resources.close().await });
        tokio::time::timeout(Duration::from_secs(5), reader.close_event())
            .await
            .unwrap();
        assert!(
            !closing.is_finished(),
            "shutdown must wait for the borrowed reader"
        );
        read_tx.rollback().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), closing)
            .await
            .unwrap()
            .unwrap();
        assert!(writer.is_closed());
        assert!(reader.is_closed());
        let wal = dir.path().join("shutdown.db-wal");
        assert!(!wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0);
        let reopened = SqlitePoolOptions::new()
            .connect_with(sqlite_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM payload ORDER BY id")
            .fetch_all(&reopened)
            .await
            .unwrap();
        assert_eq!(
            ids,
            vec![1],
            "committed data survives; interrupted transaction rolls back"
        );
        reopened.close().await;
    }
}
