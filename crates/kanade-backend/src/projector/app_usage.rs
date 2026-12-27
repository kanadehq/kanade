//! Foreground app spans use the ordinary observation transport, but only
//! typed, app-only columns reach the durable projection and its aggregates.
//! Titles are projected into an isolated, volatile SQLite database.

use std::time::Duration;

use anyhow::Result;
use async_nats::jetstream::{self, consumer::pull};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use kanade_shared::app_usage::{
    APP_MAX_AGE_MS, DAY_MS, KIND, MAX_SPAN_MS, SOURCE, Span, TITLE_FILTER, TITLE_STREAM,
    TITLE_TTL_MS, TitleSpan, clean_title, valid_app,
};
use kanade_shared::{subject, wire::ObsEvent};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use uuid::Uuid;

const MAX_FUTURE_MS: i64 = 60_000;
const DAILY_RETENTION_MS: i64 = 365 * DAY_MS;
const DELETE_EXPIRED_SPANS: &str = "DELETE FROM foreground_app_spans WHERE end_ms <= ?";

pub fn is_app_usage(event: &ObsEvent) -> bool {
    event.source == SOURCE || event.kind == KIND
}

fn valid_window(start: i64, end: i64, now: i64, max_age: i64) -> bool {
    end > now - max_age
        && end <= now + MAX_FUTURE_MS
        && end
            .checked_sub(start)
            .is_some_and(|n| (1..=MAX_SPAN_MS).contains(&n))
}

pub async fn insert_app(pool: &SqlitePool, event: ObsEvent, subject_name: &str) -> Result<()> {
    if event.source != SOURCE
        || event.kind != KIND
        || subject::validate_pc_id(&event.pc_id).is_err()
        || subject_name != subject::obs(&event.pc_id)
    {
        return Ok(());
    }
    let Some(id) = event
        .event_record_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return Ok(());
    };
    let Ok(span) = serde_json::from_value::<Span>(event.payload) else {
        return Ok(());
    };
    if event.at.timestamp_millis() != span.start_ms {
        return Ok(());
    }
    project_span(pool, &event.pc_id, id, span, || {
        Utc::now().timestamp_millis()
    })
    .await
}

async fn project_span(
    pool: &SqlitePool,
    pc_id: &str,
    id: Uuid,
    span: Span,
    now: impl FnOnce() -> i64,
) -> Result<()> {
    if !valid_app(&span.app) {
        return Ok(());
    }
    // Evaluate expiry only after the write lock is held. Cleanup cannot
    // remove the dedup row between this check and the INSERT.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !valid_window(span.start_ms, span.end_ms, now(), APP_MAX_AGE_MS) {
        tx.rollback().await?;
        return Ok(());
    }
    let app = span.app.to_lowercase();
    let inserted = sqlx::query(
        "INSERT INTO foreground_app_spans (pc_id, id, app, start_ms, end_ms)
         VALUES (?, ?, ?, ?, ?) ON CONFLICT (pc_id, id) DO NOTHING",
    )
    .bind(pc_id)
    .bind(id.to_string())
    .bind(&app)
    .bind(span.start_ms)
    .bind(span.end_ms)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() != 0 {
        let mut start = span.start_ms;
        while start < span.end_ms {
            let midnight = start.div_euclid(DAY_MS) * DAY_MS;
            let day = DateTime::from_timestamp_millis(midnight)
                .ok_or_else(|| anyhow::anyhow!("invalid foreground app date"))?
                .date_naive();
            let end = span.end_ms.min(midnight + DAY_MS);
            sqlx::query(
                "INSERT INTO foreground_app_daily (day, pc_id, app, duration_ms) VALUES (?, ?, ?, ?)
                 ON CONFLICT (day, pc_id, app) DO UPDATE SET duration_ms =
                     foreground_app_daily.duration_ms + excluded.duration_ms",
            )
            .bind(day)
            .bind(pc_id)
            .bind(&app)
            .bind(end - start)
            .execute(&mut *tx)
            .await?;
            start = end;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn prune_apps(pool: &SqlitePool, now: DateTime<Utc>) -> Result<()> {
    // Keep the span (also the dedup key) until the same immutable end time
    // makes future deliveries ineligible for ingestion. Do not refresh on replay.
    sqlx::query(DELETE_EXPIRED_SPANS)
        .bind(now.timestamp_millis() - APP_MAX_AGE_MS)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM foreground_app_daily WHERE day < ?")
        .bind((now - chrono::TimeDelta::milliseconds(DAILY_RETENTION_MS)).date_naive())
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Clone)]
pub struct TitleDb(pub SqlitePool);

impl TitleDb {
    pub async fn open() -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .in_memory(true)
                    .pragma("temp_store", "MEMORY"),
            )
            .await?;
        sqlx::raw_sql(
            "CREATE TABLE foreground_titles (
                pc_id TEXT NOT NULL,
                id TEXT NOT NULL,
                app_span_id TEXT NOT NULL,
                title TEXT NOT NULL,
                start_ms INTEGER NOT NULL,
                end_ms INTEGER NOT NULL,
                expires_ms INTEGER NOT NULL,
                PRIMARY KEY (pc_id, id)
             ) WITHOUT ROWID;
             CREATE INDEX foreground_titles_span ON foreground_titles(pc_id, app_span_id, start_ms);
             CREATE INDEX foreground_titles_expiry ON foreground_titles(expires_ms);",
        )
        .execute(&pool)
        .await?;
        Ok(Self(pool))
    }

    pub(crate) async fn insert(&self, event: TitleSpan, subject: &str, now: i64) -> Result<()> {
        if subject != kanade_shared::subject::obs_title(&event.pc_id)
            || kanade_shared::subject::validate_pc_id(&event.pc_id).is_err()
            || !valid_window(event.start_ms, event.end_ms, now, TITLE_TTL_MS)
        {
            return Ok(());
        }
        let Some(title) = clean_title(&event.title) else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO foreground_titles VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (pc_id, id) DO NOTHING",
        )
        .bind(event.pc_id)
        .bind(event.id.to_string())
        .bind(event.app_span_id.to_string())
        .bind(title)
        .bind(event.start_ms)
        .bind(event.end_ms)
        .bind(event.end_ms + TITLE_TTL_MS)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    async fn prune(&self, now: i64) -> Result<()> {
        sqlx::query("DELETE FROM foreground_titles WHERE expires_ms <= ?")
            .bind(now)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    /// Independent of consumer startup, reconnect, and message flow.
    pub async fn cleanup(self) {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        loop {
            timer.tick().await;
            if self.prune(Utc::now().timestamp_millis()).await.is_err() {
                tracing::warn!("foreground title cleanup failed");
            }
        }
    }
}

pub async fn run_titles(js: jetstream::Context, db: TitleDb) -> Result<()> {
    let stream = js.get_stream(TITLE_STREAM).await?;
    // The store is volatile. Replay unexpired messages on process restart
    // instead of reusing a durable cursor that has already acked them.
    let consumer = stream
        .create_consumer(pull::Config {
            filter_subject: TITLE_FILTER.into(),
            inactive_threshold: Duration::from_secs(60),
            ..Default::default()
        })
        .await?;
    let mut messages = consumer.messages().await?;
    while let Some(message) = messages.next().await {
        let message = message?;
        if let Ok(detail) = serde_json::from_slice(&message.payload)
            && db
                .insert(
                    detail,
                    message.subject.as_str(),
                    Utc::now().timestamp_millis(),
                )
                .await
                .is_err()
        {
            anyhow::bail!("foreground title projection failed");
        }
        if message.ack().await.is_err() {
            anyhow::bail!("foreground title acknowledgement failed");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
    async fn foreground_title_replay_is_separate_and_respects_broker_ttl() {
        let (client, _broker) = crate::api::test_broker::TestBroker::start().await;
        let js = jetstream::new(client);
        kanade_shared::bootstrap::ensure_jetstream_resources(&js)
            .await
            .unwrap();
        let db = TitleDb::open().await.unwrap();
        let pc_id = "synthetic-endpoint";
        let now = Utc::now().timestamp_millis();
        let event = TitleSpan {
            pc_id: pc_id.into(),
            id: Uuid::new_v4(),
            app_span_id: Uuid::new_v4(),
            title: "Synthetic draft".into(),
            start_ms: now - 500,
            end_ms: now,
        };
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-TTL", "2s");
        js.publish_with_headers(
            subject::obs_title(pc_id),
            headers,
            serde_json::to_vec(&event).unwrap().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        let runner = tokio::spawn(run_titles(js.clone(), db.clone()));
        let wait = async {
            loop {
                let title: Option<String> =
                    sqlx::query_scalar("SELECT title FROM foreground_titles")
                        .fetch_optional(&db.0)
                        .await
                        .unwrap();
                if let Some(title) = title {
                    return title;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), wait)
                .await
                .unwrap(),
            "Synthetic draft"
        );
        let mut ordinary = js
            .get_stream(kanade_shared::kv::STREAM_OBS_EVENTS)
            .await
            .unwrap();
        assert_eq!(ordinary.info().await.unwrap().state.messages, 0);
        let mut titles = js.get_stream(TITLE_STREAM).await.unwrap();
        assert_eq!(
            titles.info().await.unwrap().config.storage,
            jetstream::stream::StorageType::Memory
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while titles.info().await.unwrap().state.messages != 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        runner.abort();
        assert!(runner.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
    async fn foreground_app_observation_catches_up_without_counting_a_retry() {
        let (client, _broker) = crate::api::test_broker::TestBroker::start().await;
        let js = jetstream::new(client);
        kanade_shared::bootstrap::ensure_jetstream_resources(&js)
            .await
            .unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261227000000_foreground_app_usage.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let stream = js
            .get_stream(kanade_shared::kv::STREAM_OBS_EVENTS)
            .await
            .unwrap();
        let pc_id = "synthetic-endpoint";
        let end_ms = Utc::now().timestamp_millis();
        let make_event = |start_ms, end_ms| ObsEvent {
            pc_id: pc_id.into(),
            at: DateTime::from_timestamp_millis(start_ms).unwrap(),
            kind: KIND.into(),
            source: SOURCE.into(),
            event_record_id: Some(Uuid::new_v4().to_string()),
            payload: serde_json::json!({"app": "synthetic.exe", "start_ms": start_ms, "end_ms": end_ms}),
        };
        let first = make_event(end_ms - 3_000, end_ms - 2_500);
        let publish = async |event: &ObsEvent| {
            js.publish(
                subject::obs(pc_id),
                serde_json::to_vec(event).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap()
            .sequence
        };
        let wait_acked = async |seq| {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let subscriber: Result<jetstream::consumer::PullConsumer, _> = stream
                        .get_consumer(super::super::obs_events::CONSUMER_NAME)
                        .await;
                    if let Ok(mut subscriber) = subscriber
                        && subscriber.info().await.unwrap().ack_floor.stream_sequence >= seq
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        };
        let first_seq = publish(&first).await;
        let worker = tokio::spawn(super::super::obs_events::run(js.clone(), pool.clone()));
        wait_acked(first_seq).await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());

        publish(&first).await;
        let last_seq = publish(&make_event(end_ms - 250, end_ms)).await;
        let worker = tokio::spawn(super::super::obs_events::run(js.clone(), pool.clone()));
        wait_acked(last_seq).await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        let observed_ms: i64 =
            sqlx::query_scalar("SELECT SUM(duration_ms) FROM foreground_app_daily")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(observed_ms, 750);
    }

    #[tokio::test]
    async fn app_replay_waiting_behind_retention_cleanup_does_not_increment_totals() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261227000000_foreground_app_usage.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let span = Span {
            app: "synthetic.exe".into(),
            start_ms: DAY_MS + 500,
            end_ms: DAY_MS + 1000,
        };
        let id = Uuid::new_v4();
        let pc = "test-endpoint";
        let deadline = span.end_ms + APP_MAX_AGE_MS;
        project_span(&pool, pc, id, span.clone(), || span.end_ms)
            .await
            .unwrap();

        let mut cleanup = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let clock = std::cell::Cell::new(deadline - 1);
        let replay = project_span(&pool, pc, id, span.clone(), || clock.get());
        tokio::pin!(replay);
        assert!(futures::poll!(&mut replay).is_pending());

        clock.set(deadline);
        let removed = sqlx::query(DELETE_EXPIRED_SPANS)
            .bind(clock.get() - APP_MAX_AGE_MS)
            .execute(&mut *cleanup)
            .await
            .unwrap();
        assert_eq!(removed.rows_affected(), 1);
        cleanup.commit().await.unwrap();
        replay.await.unwrap();

        let duration: i64 = sqlx::query_scalar("SELECT duration_ms FROM foreground_app_daily")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(duration, 500);
    }

    #[tokio::test]
    async fn expiry_out_of_order_and_retry_do_not_change_daily_usage() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261227000000_foreground_app_usage.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let titles = TitleDb::open().await.unwrap();
        let midnight = 20_000 * DAY_MS;
        let first = Span {
            app: "SYNTHETIC.EXE".into(),
            start_ms: midnight - 500,
            end_ms: midnight + 500,
        };
        let next = Span {
            app: "synthetic.exe".into(),
            start_ms: midnight + 500,
            end_ms: midnight + 1_500,
        };
        let id = Uuid::new_v4();
        let pc = "test-endpoint";
        let detail = || TitleSpan {
            pc_id: pc.into(),
            id,
            app_span_id: id,
            title: "Synthetic draft".into(),
            start_ms: first.start_ms,
            end_ms: first.end_ms,
        };
        project_span(&pool, pc, Uuid::new_v4(), next, || midnight + 1_500)
            .await
            .unwrap();
        for _ in 0..2 {
            project_span(&pool, pc, id, first.clone(), || midnight + 1_500)
                .await
                .unwrap();
            titles
                .insert(detail(), &subject::obs_title(pc), midnight + 1_500)
                .await
                .unwrap();
        }
        let title_count = || {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM foreground_titles")
                .fetch_one(&titles.0)
        };
        assert_eq!(title_count().await.unwrap(), 1);
        let deadline = first.end_ms + TITLE_TTL_MS;
        titles.prune(deadline).await.unwrap();
        titles
            .insert(detail(), &subject::obs_title(pc), deadline)
            .await
            .unwrap();
        assert_eq!(title_count().await.unwrap(), 0);
        let expired = DateTime::from_timestamp_millis(first.end_ms + APP_MAX_AGE_MS).unwrap();
        prune_apps(&pool, expired).await.unwrap();
        project_span(&pool, pc, id, first, || expired.timestamp_millis())
            .await
            .unwrap();
        let totals = sqlx::query_as::<_, (String, i64)>(
            "SELECT app, duration_ms FROM foreground_app_daily ORDER BY day",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            totals,
            [
                ("synthetic.exe".into(), 500),
                ("synthetic.exe".into(), 1500)
            ]
        );
    }
}
