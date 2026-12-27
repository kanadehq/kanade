//! Operational foreground spans and UTC totals. No title text is returned
//! by either bulk feed; only the dedicated, admin-only detail route can
//! read the short-lived store.

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use chrono::{NaiveDate, Utc};
use kanade_shared::app_usage::{DAY_MS, MAX_SPAN_MS};
use kanade_shared::kv::{BUCKET_AGENT_CONFIG, agent_config_pc_key};
use kanade_shared::subject::validate_pc_id;
use kanade_shared::wire::ConfigScope;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::AppState;
use crate::projector::app_usage::TitleDb;

const SPAN_LIMIT: usize = 10_000;
const DAILY_LIMIT: usize = 10_000;

#[derive(Deserialize)]
pub struct SpanQuery {
    pc_id: Option<String>,
    meta_any: Option<String>,
    from_ms: i64,
    to_ms: i64,
}

#[derive(Serialize, sqlx::FromRow)]
struct SpanRow {
    id: String,
    pc_id: String,
    app: String,
    start_ms: i64,
    end_ms: i64,
}

pub async fn list(
    State(pool): State<SqlitePool>,
    Query(q): Query<SpanQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    if !q
        .to_ms
        .checked_sub(q.from_ms)
        .is_some_and(|ms| (1..=91 * DAY_MS).contains(&ms))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    validate_pc(q.pc_id.as_deref())?;
    let meta = q
        .meta_any
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(super::sql_like::contains_like);
    macro_rules! spans_sql {
        ($pc:literal) => {
            concat!(
                "SELECT id, pc_id, app, start_ms, end_ms FROM foreground_app_spans WHERE ",
                $pc,
                " AND start_ms >= ?2 AND start_ms < ?3 AND end_ms > ?4
                  AND (?5 IS NULL OR pc_id IN (
                     SELECT pc_id FROM agent_meta WHERE value LIKE ?5 ESCAPE '\\'
                  ))
                  ORDER BY start_ms DESC LIMIT ?6"
            )
        };
    }
    let mut spans = sqlx::query_as::<_, SpanRow>(match q.pc_id {
        Some(_) => spans_sql!("pc_id = ?1"),
        None => spans_sql!("?1 IS NULL"),
    })
    .bind(q.pc_id)
    .bind(q.from_ms.saturating_sub(MAX_SPAN_MS))
    .bind(q.to_ms)
    .bind(q.from_ms)
    .bind(meta)
    .bind(SPAN_LIMIT as i64 + 1)
    .fetch_all(&pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let truncated = spans.len() > SPAN_LIMIT;
    spans.truncate(SPAN_LIMIT);
    Ok(Json(SpanResponse { spans, truncated }))
}

#[derive(Serialize)]
struct SpanResponse {
    spans: Vec<SpanRow>,
    truncated: bool,
}

#[derive(Deserialize)]
pub struct DailyQuery {
    pc_id: Option<String>,
    from: NaiveDate,
    to: NaiveDate,
}

#[derive(Serialize, sqlx::FromRow)]
struct DailyRow {
    day: NaiveDate,
    app: String,
    duration_ms: i64,
}

pub async fn daily(
    State(pool): State<SqlitePool>,
    Query(q): Query<DailyQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    if !(1..=366).contains(&(q.to - q.from).num_days()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    validate_pc(q.pc_id.as_deref())?;
    let mut totals = sqlx::query_as::<_, DailyRow>(match q.pc_id {
        Some(_) => {
            "SELECT day, app, duration_ms FROM foreground_app_daily
                    WHERE pc_id = ?1 AND day >= ?2 AND day < ?3 ORDER BY day DESC, app LIMIT ?4"
        }
        None => {
            "SELECT day, app, SUM(duration_ms) AS duration_ms FROM foreground_app_daily
                 WHERE ?1 IS NULL AND day >= ?2 AND day < ?3 GROUP BY day, app
                 ORDER BY day DESC, app LIMIT ?4"
        }
    })
    .bind(q.pc_id)
    .bind(q.from)
    .bind(q.to)
    .bind(DAILY_LIMIT as i64 + 1)
    .fetch_all(&pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let truncated = totals.len() > DAILY_LIMIT;
    totals.truncate(DAILY_LIMIT);
    Ok(Json(DailyResponse { totals, truncated }))
}

#[derive(Serialize)]
struct DailyResponse {
    totals: Vec<DailyRow>,
    truncated: bool,
}

#[derive(Serialize, sqlx::FromRow)]
struct TitleRow {
    title: String,
    start_ms: i64,
    end_ms: i64,
    expires_ms: i64,
}

#[derive(Serialize)]
struct TitleResponse {
    titles: Vec<TitleRow>,
}

pub async fn titles(
    State(state): State<AppState>,
    db: Option<Extension<TitleDb>>,
    Path((pc_id, id)): Path<(String, Uuid)>,
) -> Result<impl IntoResponse, StatusCode> {
    validate_pc(Some(&pc_id))?;
    // Role and Events feature are checked by the router. Additionally
    // require the *specific* PC to still authorize title collection, and
    // bind the detail to one of its actual, projected app spans.
    let Some(Extension(db)) = db else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let kv = state
        .jetstream
        .get_key_value(BUCKET_AGENT_CONFIG)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let bytes = kv
        .get(agent_config_pc_key(&pc_id))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !bytes
        .as_deref()
        .and_then(|data| serde_json::from_slice::<ConfigScope>(data).ok())
        .is_some_and(|scope| scope.app_usage_title_enabled())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let id = id.to_string();
    let span = sqlx::query_as::<_, (i64, i64)>(
        "SELECT start_ms, end_ms FROM foreground_app_spans WHERE pc_id = ? AND id = ?",
    )
    .bind(&pc_id)
    .bind(&id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .ok_or(StatusCode::NOT_FOUND)?;
    let titles = sqlx::query_as::<_, TitleRow>(
        "SELECT title, start_ms, end_ms, expires_ms FROM foreground_titles
         WHERE pc_id = ? AND app_span_id = ? AND expires_ms > ? AND start_ms >= ? AND end_ms <= ?
         ORDER BY start_ms",
    )
    .bind(&pc_id)
    .bind(&id)
    .bind(Utc::now().timestamp_millis())
    .bind(span.0)
    .bind(span.1)
    .fetch_all(&db.0)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(TitleResponse { titles }),
    ))
}

fn validate_pc(pc_id: Option<&str>) -> Result<(), StatusCode> {
    if let Some(pc_id) = pc_id {
        validate_pc_id(pc_id).map_err(|_| StatusCode::BAD_REQUEST)?;
    }
    Ok(())
}
