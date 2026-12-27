//! Issue #246 — file-based outbox for `ObsEvent` publishes on
//! `obs.<pc_id>`.
//!
//! Mirrors `crate::events_outbox`'s design (atomic tmp-then-rename,
//! background drain task that publishes via JetStream PubAck, file
//! deleted on ack) but for the per-PC observability timeline stream.
//! Separate directory (`obs-outbox/`) so existing events_outbox and
//! ExecResult outbox files keep working unchanged across the upgrade.
//!
//! Filename strategy: each enqueued event gets a fresh UUID since
//! `ObsEvent` doesn't carry a `result_id` (events are bulk emissions
//! from a single script run — 50+ per poll is normal). Backend
//! dedup happens server-side via the UNIQUE
//! `(pc_id, source, event_record_id)` constraint on the
//! `obs_events` table, so a retry that re-publishes the same event
//! is harmless.
//!
//! Offline-safety: an agent that goes offline mid-poll still has
//! the parsed events reach the backend on reconnect. Without
//! persistence, a process restart between "parse stdout" and
//! "publish" would lose every event the script emitted — survivable
//! only because the script's watermark file should still hold the
//! "last reported" position, so the next run would re-emit. But
//! that depends on the script implementing the watermark correctly
//! AND being run by the local scheduler within the JetStream
//! retention window; the outbox makes the "I just emitted these"
//! commitment durable so neither contract has to be perfect.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use kanade_shared::app_usage::TITLE_TTL_MS;
#[cfg(any(target_os = "windows", test))]
use kanade_shared::app_usage::TitleSpan;
use kanade_shared::subject;
use kanade_shared::wire::ObsEvent;
use tracing::{debug, warn};
use uuid::Uuid;

const DRAIN_INTERVAL: Duration = Duration::from_secs(1);

/// Hard upper bound on how long we'll wait for a single publish's
/// PubAck before giving up on that file for this drain iteration.
/// Matches `outbox::ACK_TIMEOUT`; see that constant's doc for the
/// rationale (#139).
const ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// The agent's standard obs-outbox directory. One source of truth for the
/// callers that don't already receive the path from `main` (the KLP
/// handlers, which are constructed long before it is computed there).
pub fn default_dir() -> PathBuf {
    kanade_shared::default_paths::data_dir().join("obs-outbox")
}

/// Idempotently make sure the outbox directory exists. Cheap on
/// the steady state (one stat call) but on a long-tail-busy agent
/// the per-enqueue `create_dir_all` adds up — Gemini #249 medium.
/// Hoist this to the caller (e.g. `forward_obs_events` calls once
/// before the loop, drain task calls once per tick) so the
/// per-event `enqueue` skips the syscall entirely on the hot path.
pub fn ensure_outbox_dir(obs_outbox_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(obs_outbox_dir)
        .with_context(|| format!("create obs outbox dir {obs_outbox_dir:?}"))
}

/// Atomically persist one `ObsEvent` to `obs_outbox_dir`. Filename
/// is `<uuid>.json` — the UUID exists only for filesystem
/// uniqueness; the event's own dedup key is the
/// `(pc_id, source, event_record_id)` triplet that the backend's
/// UNIQUE constraint enforces.
///
/// PRE-CONDITION: `obs_outbox_dir` exists. Call
/// [`ensure_outbox_dir`] once before a batch of enqueues to make
/// this side-effect-free.
pub fn enqueue(obs_outbox_dir: &Path, event: &ObsEvent) -> Result<PathBuf> {
    let file_id = Uuid::new_v4().simple().to_string();
    let final_path = obs_outbox_dir.join(format!("{file_id}.json"));
    let tmp_path = obs_outbox_dir.join(format!("{file_id}.json.tmp"));
    let bytes = serde_json::to_vec(event).context("serialise ObsEvent")?;
    std::fs::write(&tmp_path, &bytes)
        .with_context(|| format!("write tmp obs outbox file {tmp_path:?}"))?;
    std::fs::rename(&tmp_path, &final_path)
        .with_context(|| format!("rename tmp → {final_path:?}"))?;
    Ok(final_path)
}

/// Long-running drain task. Each iteration scans the directory,
/// publishes pending events via `js.publish().await.await`
/// (PubAck-waited), deletes on success. Same shape as
/// `events_outbox::spawn_drain` — the broker-down / disk-full /
/// permission-error recovery posture is identical.
pub fn spawn_drain(
    client: async_nats::Client,
    obs_outbox_dir: PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let js = async_nats::jetstream::new(client);

        // Per-file retry state, owned by the drain task so it survives across
        // ticks. A ledger scoped to one `drain_once` call would reset every
        // second and back off nothing.
        let mut ledger = crate::outbox_retry::RetryLedger::new();
        loop {
            if let Err(e) = std::fs::create_dir_all(&obs_outbox_dir) {
                warn!(
                    error = %e,
                    dir = %obs_outbox_dir.display(),
                    "obs_outbox: create dir failed; will retry next tick",
                );
                tokio::time::sleep(DRAIN_INTERVAL).await;
                continue;
            }
            drain_once(&js, &obs_outbox_dir, &mut ledger).await;
            tokio::time::sleep(DRAIN_INTERVAL).await;
        }
    })
}

async fn drain_once(
    js: &async_nats::jetstream::Context,
    obs_outbox_dir: &Path,
    ledger: &mut crate::outbox_retry::RetryLedger,
) {
    let entries = match std::fs::read_dir(obs_outbox_dir) {
        Ok(e) => e,
        Err(e) => {
            warn!(
                error = %e,
                dir = %obs_outbox_dir.display(),
                "obs_outbox: read_dir failed",
            );
            return;
        }
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|r| r.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    if files.is_empty() {
        return;
    }
    files.sort_by_cached_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());

    // Forget files that have left the directory, so the ledger tracks the
    // currently-stuck set rather than everything ever seen (#1319).
    ledger.retain_present(&files);
    for path in files {
        // Read per file, not once per sweep. Each `publish_one` can block up
        // to `ACK_TIMEOUT`, so a sweep over a long queue outlasts the drain
        // interval by minutes — anchoring every decision to the instant the
        // sweep began would shorten the real backoff and skip files that
        // became due while it ran.
        let now = std::time::Instant::now();
        // Checked BEFORE the read, not after: `publish_one` opens with
        // `std::fs::read` of the whole file, and re-reading the queue every
        // second is what pinned a core for two days. Skipping here is the
        // entire saving.
        if !ledger.is_due(&path, now) {
            continue;
        }
        match publish_one(js, &path).await {
            Ok(()) => ledger.record_success(&path),
            Err(e) => {
                let outcome = ledger.record_failure(&path, now);
                if ledger.should_warn(&path) {
                    warn!(
                        error = %e,
                        path = %path.display(),
                        failures = ledger.failures(&path),
                        "obs_outbox: publish keeps failing for this file",
                    );
                } else {
                    debug!(
                        error = %e,
                        path = %path.display(),
                        "obs_outbox: publish failed; backing off, continuing with others",
                    );
                }
                if outcome == crate::outbox_retry::AfterFailure::Quarantine
                    && crate::outbox_retry::quarantine(&path, "obs_outbox")
                {
                    // Only once the file has actually left the directory.
                    // Clearing it for a file still sitting there would
                    // restart it at zero failures with no backoff — the 1 Hz
                    // re-read this change removes, back again.
                    ledger.record_success(&path);
                }
            }
        }
    }
}

async fn publish_one(js: &async_nats::jetstream::Context, path: &Path) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("read {path:?}"))?;
    let event: ObsEvent = match serde_json::from_slice(&bytes) {
        Ok(e) => e,
        Err(e) => {
            warn!(
                error = %e,
                path = %path.display(),
                "obs_outbox: corrupted file — removing so drain can proceed",
            );
            let _ = std::fs::remove_file(path);
            return Ok(());
        }
    };
    let subj = subject::obs(&event.pc_id);
    // Gemini #249 medium: pass `bytes` by move (`bytes.into()`)
    // instead of `bytes.clone().into()`. `bytes` is unused after
    // this call, so the clone was an unnecessary heap allocation
    // per published event — significant at the ~50/day/PC × N PCs
    // scale.
    let ack_future = js
        .publish(subj.clone(), bytes.into())
        .await
        .with_context(|| format!("publish {subj}"))?;
    let _ack = tokio::time::timeout(ACK_TIMEOUT, ack_future)
        .await
        .with_context(|| format!("ack timeout {subj} after {}s", ACK_TIMEOUT.as_secs()))?
        .with_context(|| format!("ack {subj}"))?;
    std::fs::remove_file(path).with_context(|| format!("remove {path:?}"))?;
    debug!(
        pc_id = %event.pc_id,
        kind = %event.kind,
        source = %event.source,
        subject = %subj,
        "obs_outbox: event delivered + file removed",
    );
    Ok(())
}

// A separate lane in the existing outbox: scripts cannot enter it through
// ObsEvent, and its drain never moves title bytes into a quarantine.
const TITLE_DIR: &str = "titles";
const TITLE_SUFFIX: &str = ".title";
const TITLE_TMP_SUFFIX: &str = ".title.tmp";
const TEMP_GRACE: Duration = Duration::from_secs(60);

#[cfg(target_os = "windows")]
pub(crate) fn enqueue_title(obs_outbox_dir: &Path, title: &TitleSpan) -> Result<()> {
    enqueue_title_at(obs_outbox_dir, title, chrono::Utc::now().timestamp_millis())
}

#[cfg(any(target_os = "windows", test))]
fn enqueue_title_at(obs_outbox_dir: &Path, title: &TitleSpan, now_ms: i64) -> Result<()> {
    if remaining_title_seconds(title.end_ms, now_ms).is_none() {
        return Ok(());
    }
    let dir = obs_outbox_dir.join(TITLE_DIR);
    std::fs::create_dir_all(&dir).context("create title outbox directory")?;
    let stem = format!("{}_{}", title.end_ms, title.id.simple());
    let tmp = dir.join(format!("{stem}{TITLE_TMP_SUFFIX}"));
    let dest = dir.join(format!("{stem}{TITLE_SUFFIX}"));
    let mut file = create_title_file(&tmp).context("create title outbox temp file")?;
    let result = (|| {
        serde_json::to_writer(&mut file, title).context("write title outbox file")?;
        drop(file);
        std::fs::rename(&tmp, dest).context("commit title outbox file")
    })();
    if result.is_err() {
        remove_title_file(&tmp);
    }
    result
}

#[cfg(target_os = "windows")]
fn create_title_file(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Foundation::{GENERIC_WRITE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE,
    };
    use windows::core::{HSTRING, w};

    // ProgramData can allow ordinary users to read inherited files.
    // Apply the protected DACL at creation, before writing any title.
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)"),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let file = CreateFileW(
            &HSTRING::from(path.as_os_str()),
            GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            Some(&attrs),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(std::fs::File::from_raw_handle(file?.0))
    }
}

#[cfg(all(test, not(target_os = "windows")))]
fn create_title_file(path: &Path) -> Result<std::fs::File> {
    Ok(std::fs::File::create_new(path)?)
}

fn title_file_end(path: &Path, suffix: &str) -> Option<i64> {
    let (end, id) = path
        .file_name()?
        .to_str()?
        .strip_suffix(suffix)?
        .split_once('_')?;
    Uuid::parse_str(id).ok()?;
    end.parse().ok()
}

fn remaining_title_seconds(end_ms: i64, now_ms: i64) -> Option<i64> {
    let seconds = end_ms.saturating_add(TITLE_TTL_MS).saturating_sub(now_ms) / 1000;
    (seconds > 0 && seconds <= TITLE_TTL_MS / 1000).then_some(seconds)
}

fn delete_title_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_title_file(path: &Path) {
    if let Err(error) = delete_title_file(path) {
        warn!(%error, "obs_outbox: could not remove title file");
    }
}

/// Run even before NATS connects and independently of the title drain's
/// backoff and in-flight publish/ack waits.
pub(crate) fn spawn_title_cleanup(obs_outbox_dir: &Path) {
    let dir = obs_outbox_dir.join(TITLE_DIR);
    tokio::spawn(async move {
        loop {
            purge_expired_titles(&dir, chrono::Utc::now());
            tokio::time::sleep(DRAIN_INTERVAL).await;
        }
    });
}

fn purge_expired_titles(dir: &Path, now: chrono::DateTime<chrono::Utc>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(TITLE_SUFFIX) {
            if title_file_end(&path, TITLE_SUFFIX)
                .is_none_or(|end| remaining_title_seconds(end, now.timestamp_millis()).is_none())
            {
                remove_title_file(&path);
            }
        } else if name.ends_with(TITLE_TMP_SUFFIX) {
            let abandoned = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|modified| {
                    std::time::SystemTime::from(now)
                        .duration_since(modified)
                        .is_ok_and(|age| age >= TEMP_GRACE)
                });
            if abandoned {
                remove_title_file(&path);
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn title_transport_allowed() -> bool {
    use kanade_shared::nats_client::{CredentialKind, CredentialProbe, NatsRole};
    static PROBE: std::sync::LazyLock<CredentialProbe> =
        std::sync::LazyLock::new(|| CredentialProbe::for_role(NatsRole::Agent));
    PROBE.kind() == CredentialKind::User
}

#[cfg(target_os = "windows")]
pub(crate) fn spawn_title_drain(url: String, obs_outbox_dir: &Path) {
    use async_nats::connection::State;
    use kanade_shared::nats_client::{NatsRole, connect_role_user_once};

    let dir = obs_outbox_dir.join(TITLE_DIR);
    tokio::spawn(async move {
        let mut private_client: Option<async_nats::Client> = None;
        let mut ledger = crate::outbox_retry::RetryLedger::new();
        let mut poll = tokio::time::interval(DRAIN_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            poll.tick().await;
            if !title_transport_allowed() {
                private_client = None;
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let files: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "title"))
                .collect();
            ledger.retain_present(&files);
            let now = std::time::Instant::now();
            if !files.iter().any(|p| ledger.is_due(p, now)) {
                continue;
            }
            if private_client
                .as_ref()
                .is_none_or(|c| c.connection_state() != State::Connected)
            {
                // Do not use the agent's fallback-capable client. Checking
                // the probe alone would not stop an enqueued publish from
                // crossing a reconnect to the shared token.
                private_client = connect_role_user_once(NatsRole::Agent, &url, |_| async {})
                    .await
                    .ok();
            }
            let Some(client) = &private_client else {
                continue;
            };
            let js = async_nats::jetstream::new(client.clone());
            for path in files {
                if !title_transport_allowed() || client.connection_state() != State::Connected {
                    break;
                }
                let now = std::time::Instant::now();
                if !ledger.is_due(&path, now) {
                    continue;
                }
                match publish_title(&js, &path).await {
                    Ok(()) => ledger.record_success(&path),
                    Err(_) => {
                        // These files are never quarantined, and errors
                        // that could contain title bytes are never logged.
                        ledger.record_failure(&path, now);
                        if ledger.should_warn(&path) {
                            warn!(
                                failures = ledger.failures(&path),
                                "obs_outbox: title publish failed; retrying before expiry"
                            );
                        }
                    }
                }
            }
        }
    });
}

#[cfg(target_os = "windows")]
async fn publish_title(js: &async_nats::jetstream::Context, path: &Path) -> Result<()> {
    let Some(end_ms) = title_file_end(path, TITLE_SUFFIX) else {
        remove_title_file(path);
        return Ok(());
    };
    if remaining_title_seconds(end_ms, chrono::Utc::now().timestamp_millis()).is_none() {
        remove_title_file(path);
        return Ok(());
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let Ok(title) = serde_json::from_slice::<TitleSpan>(&bytes) else {
        remove_title_file(path);
        return Ok(());
    };
    if title.end_ms != end_ms {
        remove_title_file(path);
        return Ok(());
    }
    let Some(seconds) = remaining_title_seconds(end_ms, chrono::Utc::now().timestamp_millis())
    else {
        remove_title_file(path);
        return Ok(());
    };
    if !title_transport_allowed() {
        return Ok(());
    }
    let mut headers = async_nats::HeaderMap::new();
    headers.insert(async_nats::header::NATS_MESSAGE_TTL, format!("{seconds}s"));
    headers.insert(async_nats::header::NATS_MESSAGE_ID, title.id.to_string());
    tokio::time::timeout(
        ACK_TIMEOUT.min(Duration::from_secs(seconds as u64)),
        async {
            js.publish_with_headers(subject::obs_title(&title.pc_id), headers, bytes.into())
                .await?
                .await?;
            Ok::<_, anyhow::Error>(())
        },
    )
    .await??;
    Ok(delete_title_file(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    fn sample(pc_id: &str, event_record_id: &str) -> ObsEvent {
        ObsEvent {
            pc_id: pc_id.into(),
            at: Utc.with_ymd_and_hms(2026, 5, 28, 10, 41, 0).unwrap(),
            kind: "logon".into(),
            source: "winlog:Security".into(),
            event_record_id: Some(event_record_id.into()),
            payload: json!({ "user": "yukimemi" }),
        }
    }

    #[test]
    fn enqueue_creates_uuid_named_file() {
        let dir = tempfile::tempdir().unwrap();
        let e = sample("pc-01", "1");
        let path = enqueue(dir.path(), &e).unwrap();
        let name = path.file_name().unwrap().to_string_lossy();
        // 32 hex chars + `.json` suffix
        assert!(name.ends_with(".json"), "expected .json suffix on {name}");
        assert_eq!(
            name.len(),
            32 + ".json".len(),
            "UUID simple form is 32 chars; got {name}"
        );
        let back: ObsEvent = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.pc_id, "pc-01");
        assert_eq!(back.event_record_id.as_deref(), Some("1"));
    }

    #[test]
    fn title_ttl_uses_whole_seconds_remaining_since_observation() {
        let end = 1_000_000;
        assert_eq!(
            remaining_title_seconds(end, end + TITLE_TTL_MS - 1650),
            Some(1)
        );
        assert_eq!(remaining_title_seconds(end, end + TITLE_TTL_MS - 999), None);
        assert_eq!(remaining_title_seconds(end, end + TITLE_TTL_MS), None);
    }

    #[test]
    fn sweep_removes_expired_and_abandoned_titles_without_touching_app_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let app = enqueue(dir.path(), &sample("pc-01", "2")).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 5, 28, 10, 42, 0).unwrap();
        let title = TitleSpan {
            pc_id: "pc-01".into(),
            id: Uuid::new_v4(),
            app_span_id: Uuid::new_v4(),
            title: "Test caption".into(),
            start_ms: now.timestamp_millis() - 1000,
            end_ms: now.timestamp_millis(),
        };
        enqueue_title_at(dir.path(), &title, now.timestamp_millis()).unwrap();
        let titles = dir.path().join(TITLE_DIR);
        let stem = format!("{}_{}", title.end_ms, title.id.simple());
        let fresh = titles.join(format!("{stem}{TITLE_SUFFIX}"));
        let tmp = titles.join(format!("{stem}{TITLE_TMP_SUFFIX}"));
        let file = create_title_file(&tmp).unwrap();
        file.set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::from(now) - TEMP_GRACE - Duration::from_secs(1),
            ),
        )
        .unwrap();
        drop(file);

        purge_expired_titles(&titles, now);
        assert!(fresh.exists());
        assert!(!tmp.exists());

        purge_expired_titles(&titles, now + chrono::Duration::milliseconds(TITLE_TTL_MS));
        assert!(!fresh.exists());
        assert!(app.exists());
    }

    #[test]
    fn enqueue_multiple_events_creates_distinct_files() {
        // ObsEvent has no result_id-style natural key, so the
        // outbox uses fresh UUIDs per enqueue. Two enqueues of
        // semantically-identical events still produce two files
        // (server-side UNIQUE constraint collapses them at insert
        // time).
        let dir = tempfile::tempdir().unwrap();
        let e = sample("pc-01", "1");
        let p1 = enqueue(dir.path(), &e).unwrap();
        let p2 = enqueue(dir.path(), &e).unwrap();
        assert_ne!(p1, p2, "two enqueues should land on distinct paths");
    }
}
