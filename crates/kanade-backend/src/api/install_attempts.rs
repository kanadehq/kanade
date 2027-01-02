//! Bounded, write-only installation telemetry independent of agent registration.
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use super::AppState;
use crate::audit::Caller;

type Error = (StatusCode, String);
const TTL: i64 = 3600;
const RETENTION: i64 = 30 * 86400;
const MAX_EVENTS: i64 = 128;

fn hash(key: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(key.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut result, byte| {
            let _ = write!(result, "{byte:02x}");
            result
        })
}
fn db_error(_: sqlx::Error) -> Error {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "installation log storage unavailable".into(),
    )
}
async fn prune(pool: &SqlitePool) -> Result<(), Error> {
    sqlx::query("DELETE FROM install_events WHERE attempt_id IN (SELECT id FROM install_attempts WHERE created_at < ?)")
        .bind(chrono::Utc::now().timestamp() - RETENTION).execute(pool).await.map_err(db_error)?;
    sqlx::query("DELETE FROM install_attempts WHERE created_at < ?")
        .bind(chrono::Utc::now().timestamp() - RETENTION)
        .execute(pool)
        .await
        .map_err(db_error)?;
    Ok(())
}

pub async fn issue(
    pool: &SqlitePool,
    caller: &Caller,
    os: &str,
) -> Result<(String, String), Error> {
    prune(pool).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let key = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let now = chrono::Utc::now().timestamp();
    sqlx::query("INSERT INTO install_attempts(id,issuer,os,key_hash,created_at,expires_at) VALUES(?,?,?,?,?,?)")
        .bind(&id).bind(&caller.sub).bind(os).bind(hash(&key)).bind(now).bind(now + TTL)
        .execute(pool).await.map_err(db_error)?;
    Ok((id, key))
}

// Enumerations are also the storage sanitization boundary: arbitrary output,
// exception text, source lines and credentials cannot enter an event.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Platform,
    TemporaryDirectory,
    Download,
    Extract,
    Elevate,
    Install,
    Placement,
    ServiceStart,
    ConnectionCheck,
    Complete,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Progress,
    Succeeded,
    Failed,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    PermissionDenied,
    FileNotFound,
    InvalidArchive,
    IoError,
    ServiceError,
    ElevationCancelled,
    HttpError,
    ConfigurationError,
    AuthenticationFailed,
    ConnectionFailed,
    CommandFailed,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Diagnostic {
    InvalidAgentConfig,
    InvalidBrokerAddress,
    CredentialConfiguration,
    BrokerAuthRejected,
    BrokerLoopback,
    BrokerTimeout,
    BrokerDns,
    BrokerConnectionRefused,
    BrokerTls,
    BrokerTransport,
    BrokerProtocol,
    CheckLaunchFailed,
    #[serde(rename = "check_no_diagnostic")]
    CheckMissingCode,
}
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Event {
    seq: i64,
    stage: Stage,
    outcome: Outcome,
    exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_kind: Option<ErrorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostic: Option<Diagnostic>,
}
fn label<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

async fn append(pool: &SqlitePool, id: &str, key: &str, event: &Event) -> Result<(), Error> {
    if (event.outcome != Outcome::Failed && event.error_kind.is_some())
        || (event.diagnostic.is_some()
            && (event.stage != Stage::ConnectionCheck || event.outcome != Outcome::Failed))
        || !(1..=MAX_EVENTS).contains(&event.seq)
        || (event.outcome == Outcome::Succeeded
            && (event.stage != Stage::Complete || event.exit_code != 0))
        || (event.outcome == Outcome::Failed && event.exit_code == 0)
        || (event.outcome == Outcome::Progress && event.exit_code != 0)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid installation event".into()));
    }
    let now = chrono::Utc::now().timestamp();
    // IMMEDIATE: reads the attempt before writing it (#411).
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let row = sqlx::query(
        "SELECT status,seq FROM install_attempts WHERE id=? AND key_hash=? AND expires_at>?",
    )
    .bind(id)
    .bind(hash(key))
    .bind(now)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .ok_or((
        StatusCode::UNAUTHORIZED,
        "invalid or expired report key".into(),
    ))?;
    let stage = label(&event.stage);
    let outcome = label(&event.outcome);
    let error_kind = event.error_kind.as_ref().map(label);
    let diagnostic = event.diagnostic.as_ref().map(label);
    let status: String = row.get("status");
    let seq: i64 = row.get("seq");
    if matches!(status.as_str(), "succeeded" | "failed") && event.outcome == Outcome::Progress {
        return Err((StatusCode::CONFLICT, "attempt is terminal".into()));
    }
    if let Some(old) = sqlx::query(
        "SELECT stage,outcome,exit_code,error_kind,diagnostic FROM install_events WHERE attempt_id=? AND seq=?",
    )
    .bind(id)
    .bind(event.seq)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    {
        if old.get::<String, _>("stage") == stage
            && old.get::<String, _>("outcome") == outcome
            && old.get::<i32, _>("exit_code") == event.exit_code
            && old.get::<Option<String>, _>("error_kind") == error_kind
            && old.get::<Option<String>, _>("diagnostic") == diagnostic
        {
            return Ok(());
        }
        return Err((StatusCode::CONFLICT, "sequence already used".into()));
    }
    if matches!(status.as_str(), "succeeded" | "failed") || event.seq <= seq {
        return Err((
            StatusCode::CONFLICT,
            "attempt is terminal or sequence does not advance".into(),
        ));
    }
    let next = if event.outcome == Outcome::Progress {
        "running"
    } else {
        &outcome
    };
    sqlx::query("UPDATE install_attempts SET status=?,seq=? WHERE id=?")
        .bind(next)
        .bind(event.seq)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    sqlx::query("INSERT INTO install_events(attempt_id,seq,stage,outcome,exit_code,received_at,error_kind,diagnostic) VALUES(?,?,?,?,?,?,?,?)")
        .bind(id)
        .bind(event.seq)
        .bind(stage)
        .bind(outcome)
        .bind(event.exit_code)
        .bind(now)
        .bind(error_kind)
        .bind(diagnostic)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)
}

pub async fn report(
    State(pool): State<SqlitePool>,
    Path(id): Path<String>,
    headers: HeaderMap,
    event: Result<Json<Event>, JsonRejection>,
) -> Result<StatusCode, Error> {
    // Extractor errors can quote rejected values; report only a fixed message.
    let Json(event) = event.map_err(|err| (err.status(), "invalid installation event".into()))?;
    let key = headers
        .get("x-install-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() == 64)
        .ok_or((StatusCode::UNAUTHORIZED, "report key required".into()))?;
    append(&pool, &id, key, &event).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list(State(state): State<AppState>) -> Result<Json<serde_json::Value>, Error> {
    Ok(Json(history(&state.pool).await?))
}

async fn history(pool: &SqlitePool) -> Result<serde_json::Value, Error> {
    prune(pool).await?;
    let rows = sqlx::query("SELECT a.id,a.issuer,a.os,a.created_at,a.expires_at,a.status,a.seq,e.stage AS last_stage,e.outcome AS last_outcome,e.error_kind AS last_error_kind,e.received_at AS last_received_at FROM install_attempts a LEFT JOIN install_events e ON e.attempt_id=a.id AND e.seq=a.seq ORDER BY a.created_at DESC,a.id DESC LIMIT 100")
        .fetch_all(pool).await.map_err(db_error)?;
    let now = chrono::Utc::now().timestamp();
    Ok(rows.into_iter().map(|r| {
        let status: String = r.get("status");
        let expired = r.get::<i64,_>("expires_at") <= now && !matches!(status.as_str(),"succeeded"|"failed");
        serde_json::json!({"id":r.get::<String,_>("id"),"issuer":r.get::<Option<String>,_>("issuer"),"os":r.get::<String,_>("os"),"created_at":r.get::<i64,_>("created_at"),"expires_at":r.get::<i64,_>("expires_at"),"status":if expired {"unknown"} else {&status},"seq":r.get::<i64,_>("seq"),"last_stage":r.get::<Option<String>,_>("last_stage"),"last_outcome":r.get::<Option<String>,_>("last_outcome"),"last_error_kind":r.get::<Option<String>,_>("last_error_kind"),"last_received_at":r.get::<Option<i64>,_>("last_received_at")})
    }).collect::<Vec<_>>().into())
}

pub async fn detail(
    State(pool): State<SqlitePool>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, Error> {
    let rows = sqlx::query("SELECT seq,stage,outcome,exit_code,received_at,error_kind,diagnostic FROM install_events WHERE attempt_id=? AND received_at>=? ORDER BY seq")
        .bind(id).bind(chrono::Utc::now().timestamp()-RETENTION).fetch_all(&pool).await.map_err(db_error)?;
    Ok(Json(rows.into_iter().map(|r| serde_json::json!({"seq":r.get::<i64,_>("seq"),"stage":r.get::<String,_>("stage"),"outcome":r.get::<String,_>("outcome"),"exit_code":r.get::<i32,_>("exit_code"),"received_at":r.get::<i64,_>("received_at"),"error_kind":r.get::<Option<String>,_>("error_kind"),"diagnostic":r.get::<Option<String>,_>("diagnostic")})).collect::<Vec<_>>().into()))
}

/// Bind archive reachability to the authenticated issuer, never a supplied identity.
pub async fn check_download(pool: &SqlitePool, id: &str, caller: &Caller) -> Result<(), Error> {
    let available: i64 = sqlx::query_scalar("SELECT count(*) FROM install_attempts WHERE id=? AND issuer IS ? AND expires_at>? AND download_claimed=0 AND status NOT IN ('succeeded','failed')")
        .bind(id).bind(&caller.sub).bind(chrono::Utc::now().timestamp()).fetch_one(pool).await.map_err(db_error)?;
    if available == 0 {
        return Err((StatusCode::FORBIDDEN, "attempt does not belong to caller, expired, or already downloaded; obtain a fresh one-liner".into()));
    }
    // Validation does not consume the capability. The caller commits the claim
    // only after the complete response payload has been built successfully.
    Ok(())
}

pub async fn claim_download(
    pool: &SqlitePool,
    id: &str,
    caller: &Caller,
    os: &str,
) -> Result<(), Error> {
    let changed = sqlx::query("UPDATE install_attempts SET download_claimed=1,os=? WHERE id=? AND issuer IS ? AND expires_at>? AND download_claimed=0 AND status NOT IN ('succeeded','failed')")
        .bind(os).bind(id).bind(&caller.sub).bind(chrono::Utc::now().timestamp()).execute(pool).await.map_err(db_error)?.rows_affected();
    if changed == 0 {
        return Err((
            StatusCode::FORBIDDEN,
            "attempt already consumed, terminal, or expired".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261012000000_install_attempts.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261012010000_install_error_kinds.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261226000000_install_diagnostics.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }
    fn event(seq: i64, outcome: Outcome) -> Event {
        Event {
            seq,
            stage: if outcome == Outcome::Succeeded {
                Stage::Complete
            } else {
                Stage::Download
            },
            exit_code: if outcome == Outcome::Failed { 22 } else { 0 },
            outcome,
            error_kind: None,
            diagnostic: None,
        }
    }
    #[tokio::test]
    async fn history_exposes_persisted_time_and_last_report_in_stable_order() {
        let p = pool().await;
        let (first, key) = issue(&p, &Caller::default(), "unix").await.unwrap();
        let (second, _) = issue(&p, &Caller::default(), "windows").await.unwrap();
        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE install_attempts SET created_at=?")
            .bind(now)
            .execute(&p)
            .await
            .unwrap();
        append(&p, &first, &key, &event(1, Outcome::Progress))
            .await
            .unwrap();
        let mut failure = event(2, Outcome::Failed);
        failure.error_kind = Some(ErrorKind::HttpError);
        append(&p, &first, &key, &failure).await.unwrap();
        let rows = history(&p).await.unwrap();
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["id"].as_str().unwrap() > rows[1]["id"].as_str().unwrap());
        let reported = rows.iter().find(|r| r["id"] == first).unwrap();
        assert_eq!(reported["created_at"], now);
        assert_eq!(reported["last_stage"], "download");
        assert_eq!(reported["last_outcome"], "failed");
        assert_eq!(reported["status"], "failed");
        assert_eq!(reported["last_error_kind"], "http_error");
        let received: i64 = sqlx::query_scalar(
            "SELECT received_at FROM install_events WHERE attempt_id=? AND seq=2",
        )
        .bind(&first)
        .fetch_one(&p)
        .await
        .unwrap();
        assert_eq!(reported["last_received_at"], received);
        let unreported = rows.iter().find(|r| r["id"] == second).unwrap();
        assert!(unreported["last_stage"].is_null());
        assert!(unreported["last_outcome"].is_null());
        assert!(unreported["last_error_kind"].is_null());
        assert!(unreported["last_received_at"].is_null());
        assert!(reported.get("key_hash").is_none());
        sqlx::query("UPDATE install_attempts SET expires_at=0 WHERE id=?")
            .bind(second)
            .execute(&p)
            .await
            .unwrap();
        let rows = history(&p).await.unwrap();
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|r| r["status"] == "unknown")
        );
    }

    #[tokio::test]
    async fn install_keys_identity_expiry_and_retention() {
        let p = pool().await;
        let caller = Caller {
            sub: Some("issuer".into()),
            source: None,
            ..Default::default()
        };
        let (id, key) = issue(&p, &caller, "unix").await.unwrap();
        let stored: String = sqlx::query_scalar("SELECT key_hash FROM install_attempts")
            .fetch_one(&p)
            .await
            .unwrap();
        assert_ne!(stored, key);
        assert_eq!(
            append(&p, &id, "wrong", &event(1, Outcome::Progress))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            check_download(&p, &id, &Caller::default())
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        append(&p, &id, &key, &event(1, Outcome::Progress))
            .await
            .unwrap();
        let (other_id, _) = issue(&p, &caller, "linux").await.unwrap();
        assert_eq!(
            append(&p, &other_id, &key, &event(1, Outcome::Progress))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        check_download(&p, &id, &caller).await.unwrap();
        // A failed archive build leaves the same attempt available for retry.
        check_download(&p, &id, &caller).await.unwrap();
        claim_download(&p, &id, &caller, "linux").await.unwrap();
        assert_eq!(
            check_download(&p, &id, &caller).await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            check_download(&p, &id, &Caller::default())
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        sqlx::query("UPDATE install_attempts SET expires_at=0")
            .execute(&p)
            .await
            .unwrap();
        assert_eq!(
            append(&p, &id, &key, &event(1, Outcome::Failed))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        sqlx::query("UPDATE install_attempts SET created_at=0")
            .execute(&p)
            .await
            .unwrap();
        prune(&p).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM install_attempts")
                .fetch_one(&p)
                .await
                .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn install_events_are_idempotent_bounded_and_terminal() {
        for outcome in [Outcome::Succeeded, Outcome::Failed] {
            let p = pool().await;
            let (id, key) = issue(&p, &Caller::default(), "windows").await.unwrap();
            let first = event(1, Outcome::Progress);
            append(&p, &id, &key, &first).await.unwrap();
            append(&p, &id, &key, &first).await.unwrap();
            assert_eq!(
                append(&p, &id, &key, &event(1, Outcome::Failed))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                append(&p, &id, &key, &event(129, Outcome::Progress))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::BAD_REQUEST
            );
            // Missing intermediate reports do not prevent delivery of the final result.
            let mut final_event = event(4, outcome);
            if final_event.outcome == Outcome::Failed {
                // Older installers send failed connection checks without a diagnostic.
                final_event.stage = Stage::ConnectionCheck;
                final_event.exit_code = 5;
            }
            append(&p, &id, &key, &final_event).await.unwrap();
            append(&p, &id, &key, &final_event).await.unwrap();
            if final_event.outcome == Outcome::Failed {
                final_event.diagnostic = Some(Diagnostic::BrokerTimeout);
                assert_eq!(
                    append(&p, &id, &key, &final_event).await.unwrap_err().0,
                    StatusCode::CONFLICT
                );
            }
            assert_eq!(
                append(&p, &id, &key, &first).await.unwrap_err().0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                append(&p, &id, &key, &event(5, Outcome::Failed))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM install_events")
                    .fetch_one(&p)
                    .await
                    .unwrap(),
                2
            );
        }
    }
    #[test]
    fn install_events_reject_arbitrary_diagnostics_and_secrets() {
        for body in [
            r#"{"seq":1,"stage":"Bearer secret","outcome":"progress","exit_code":0}"#,
            r#"{"seq":1,"stage":"download","outcome":"progress","exit_code":0,"message":"password=secret"}"#,
        ] {
            assert!(serde_json::from_str::<Event>(body).is_err());
        }
    }

    #[tokio::test]
    async fn install_diagnostic_causes_are_stored_and_checked_for_duplicate_conflicts() {
        let p = pool().await;
        for kind in [ErrorKind::PermissionDenied, ErrorKind::FileNotFound] {
            let (id, key) = issue(&p, &Caller::default(), "windows").await.unwrap();
            let mut failure = event(1, Outcome::Failed);
            failure.stage = Stage::Placement;
            failure.error_kind = Some(kind);
            append(&p, &id, &key, &failure).await.unwrap();
            append(&p, &id, &key, &failure).await.unwrap();
            let stored: Option<String> =
                sqlx::query_scalar("SELECT error_kind FROM install_events WHERE attempt_id=?")
                    .bind(&id)
                    .fetch_one(&p)
                    .await
                    .unwrap();
            assert_eq!(stored, failure.error_kind.as_ref().map(label));
            failure.error_kind = Some(ErrorKind::IoError);
            assert_eq!(
                append(&p, &id, &key, &failure).await.unwrap_err().0,
                StatusCode::CONFLICT
            );
        }
        assert!(serde_json::from_str::<Event>(r#"{"seq":1,"stage":"install","outcome":"failed","exit_code":1,"error_kind":"token-secret"}"#).is_err());
    }

    #[tokio::test]
    async fn install_reports_use_only_attempt_capability_and_enforce_body_limit() {
        use axum::{
            Router,
            body::{Body, to_bytes},
            http::Request,
            middleware,
            routing::{get, post},
        };
        use tower::ServiceExt;

        let p = pool().await;
        let (id, key) = issue(&p, &Caller::default(), "unix").await.unwrap();
        let app = Router::new()
            .route(
                "/api/install-reports/{id}",
                post(report).layer(axum::extract::DefaultBodyLimit::max(1024)),
            )
            .route("/api/agents/install-attempts/{id}", get(detail))
            .with_state(p.clone())
            .layer(middleware::from_fn(crate::auth::require_features))
            .layer(middleware::from_fn_with_state(
                p.clone(),
                crate::auth::verify,
            ));
        let report_url = format!("/api/install-reports/{id}");
        let detail_url = format!("/api/agents/install-attempts/{id}");
        let failure = r#"{"seq":2,"stage":"connection_check","outcome":"failed","exit_code":5,"error_kind":"connection_failed","diagnostic":"broker_dns"}"#;
        let cases = [
            (
                "POST",
                report_url.as_str(),
                serde_json::to_string(&event(1, Outcome::Progress)).unwrap(),
                StatusCode::NO_CONTENT,
            ),
            (
                "POST",
                report_url.as_str(),
                " ".repeat(1025),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            ("GET", report_url.as_str(), String::new(), StatusCode::UNAUTHORIZED),
            ("GET", detail_url.as_str(), String::new(), StatusCode::UNAUTHORIZED),
            (
                "POST",
                report_url.as_str(),
                failure.replace("broker_dns", "nats://user:password@host:4222"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "POST",
                report_url.as_str(),
                failure.replace("broker_dns", "broker_future"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "POST",
                report_url.as_str(),
                failure.replace("connection_check", "service_start"),
                StatusCode::BAD_REQUEST,
            ),
            (
                "POST",
                report_url.as_str(),
                r#"{"seq":2,"stage":"connection_check","outcome":"progress","exit_code":0,"diagnostic":"broker_dns"}"#.into(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "POST",
                report_url.as_str(),
                r#"{"seq":2,"stage":"complete","outcome":"succeeded","exit_code":0,"diagnostic":"broker_dns"}"#.into(),
                StatusCode::BAD_REQUEST,
            ),
            ("POST", report_url.as_str(), failure.into(), StatusCode::NO_CONTENT),
            ("POST", report_url.as_str(), failure.into(), StatusCode::NO_CONTENT),
            (
                "POST",
                report_url.as_str(),
                failure.replace("broker_dns", "broker_timeout"),
                StatusCode::CONFLICT,
            ),
            (
                "POST",
                report_url.as_str(),
                failure.replace(r#","diagnostic":"broker_dns""#, ""),
                StatusCode::CONFLICT,
            ),
        ];
        let (_, other_key) = issue(&p, &Caller::default(), "unix").await.unwrap();
        let wrong_key = Request::post(report_url.as_str())
            .header("content-type", "application/json")
            .header("x-install-key", other_key)
            .body(Body::from(failure))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(wrong_key).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        for (method, url, body, expected) in cases {
            let request = Request::builder()
                .method(method)
                .uri(url)
                .header("content-type", "application/json")
                .header("x-install-key", key.as_str())
                .header("authorization", "Bearer expired-session")
                .body(Body::from(body))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::UNPROCESSABLE_ENTITY {
                let body = to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(body.as_ref(), b"invalid installation event");
            }
        }

        let Json(events) = detail(State(p), Path(id)).await.unwrap();
        assert_eq!(events.as_array().unwrap().len(), 2);
        assert_eq!(events[0].get("diagnostic"), Some(&serde_json::Value::Null));
        assert_eq!(events[1]["diagnostic"], "broker_dns");
        assert_eq!(events[1]["error_kind"], "connection_failed");
    }

    #[tokio::test]
    async fn install_read_requires_operator_and_install_feature() {
        use axum::{
            Router,
            body::Body,
            http::{Method, Request},
            middleware,
            routing::get,
        };
        use tower::ServiceExt;
        for (roles, features, expected) in [
            (
                vec!["viewer"],
                vec![kanade_shared::feature::Feature::AgentInstall],
                StatusCode::FORBIDDEN,
            ),
            (
                vec!["operator"],
                vec![kanade_shared::feature::Feature::Audit],
                StatusCode::FORBIDDEN,
            ),
            (
                vec!["operator"],
                vec![kanade_shared::feature::Feature::AgentInstall],
                StatusCode::OK,
            ),
        ] {
            let claims = crate::auth::Claims {
                sub: "test".into(),
                exp: 0,
                aud: None,
                roles: roles.into_iter().map(String::from).collect(),
                allowed_features: Some(features),
            };
            let app = Router::new()
                .route(
                    "/api/agents/install-attempts",
                    get(|| async { StatusCode::OK }),
                )
                .route("/api/agents/install-attempts/{id}", get(detail))
                .with_state(pool().await)
                .layer(middleware::from_fn(crate::auth::require_operator))
                .layer(middleware::from_fn(crate::auth::require_features));
            for uri in [
                "/api/agents/install-attempts",
                "/api/agents/install-attempts/example",
            ] {
                let mut request = Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap();
                request.extensions_mut().insert(claims.clone());
                assert_eq!(
                    app.clone().oneshot(request).await.unwrap().status(),
                    expected
                );
            }
        }
    }
}
