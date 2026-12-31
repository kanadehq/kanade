//! Keeps the idle sensor in the active console session. Foreground sampling
//! is opt-in for the current token and uses the same child/pipe lifetime;
//! changing the policy replaces the child and discards its queued samples.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result};
use kanade_shared::app_usage::{KIND, Mode, SOURCE, TitleSpan, clean_title, valid_app};
use kanade_shared::wire::{EffectiveConfig, ObsEvent};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};
use uuid::Uuid;

use crate::app_usage::{Closed, Foreground, Mark, Sample, Tracker};
use crate::env_gate::set_console_idle;
use crate::obs_outbox;
use crate::process_as_user::{active_console_session, read_lines, spawn_session_agent_child};
use crate::session_sensor::{Access, Reading, console_access, console_account, now};

const IDLE_POLL: Duration = Duration::from_secs(3);
const USAGE_POLL: Duration = Duration::from_secs(1);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct Signal {
    session: Option<u32>,
    boundary: Option<Mark>,
}

static SIGNALS: LazyLock<broadcast::Sender<Signal>> = LazyLock::new(|| broadcast::channel(32).0);
static SUSPENDED: AtomicBool = AtomicBool::new(false);
static BLOCKED_SESSION: AtomicU32 = AtomicU32::new(u32::MAX);

pub(crate) fn session_changed(session: u32, closes_usage: bool) {
    if closes_usage && active_console_session() == Some(session) {
        // Do not immediately relaunch a collecting child while WTS still
        // reports the state from before a lock/disconnect notification.
        BLOCKED_SESSION.store(session, Ordering::Release);
    } else if !closes_usage {
        clear_session_block(session);
    }
    let _ = SIGNALS.send(Signal {
        session: Some(session),
        boundary: closes_usage.then(now),
    });
}

pub(crate) fn power_changed(suspended: bool) {
    SUSPENDED.store(suspended, Ordering::Release);
    let _ = SIGNALS.send(Signal {
        session: None,
        boundary: suspended.then(now),
    });
}

#[derive(PartialEq, Eq)]
struct Policy {
    sid: String,
    mode: Mode,
}

fn clear_session_block(session: u32) {
    let _ =
        BLOCKED_SESSION.compare_exchange(session, u32::MAX, Ordering::AcqRel, Ordering::Acquire);
}

fn configured_policy(cfg: &watch::Receiver<EffectiveConfig>, session: u32) -> Option<Policy> {
    if !cfg.borrow().app_usage_enabled() || SUSPENDED.load(Ordering::Acquire) {
        return None;
    }
    match console_access(session) {
        Access::Unavailable => {
            // WTS caught up: polling alone can now detect the return to
            // a usable console, even if the matching notification is lost.
            clear_session_block(session);
            return None;
        }
        Access::Ready if BLOCKED_SESSION.load(Ordering::Acquire) != session => (),
        _ => return None,
    }
    let sid = console_account(session)?;
    let mode = match cfg.borrow().app_usage_mode_for(&sid) {
        Mode::Title if !obs_outbox::title_transport_allowed() => Mode::App,
        mode => mode,
    };
    (mode != Mode::Off).then_some(Policy { sid, mode })
}

struct Sink {
    pc_id: String,
    outbox: PathBuf,
    titles: mpsc::Sender<TitleSpan>,
}

impl Sink {
    fn emit(&self, closed: Option<Closed>) {
        if let Some(closed) = closed
            && self.enqueue(closed).is_err()
        {
            warn!("session-agent: could not enqueue foreground usage");
        }
    }

    fn enqueue(&self, closed: Closed) -> Result<()> {
        let app_span_id = Uuid::new_v4();
        let at = chrono::DateTime::from_timestamp_millis(closed.span.start_ms)
            .context("invalid usage timestamp")?;
        let event = ObsEvent {
            pc_id: self.pc_id.clone(),
            at,
            kind: KIND.into(),
            source: SOURCE.into(),
            event_record_id: Some(app_span_id.to_string()),
            payload: serde_json::to_value(closed.span)?,
        };
        obs_outbox::ensure_outbox_dir(&self.outbox)?;
        obs_outbox::enqueue(&self.outbox, &event)?;
        for title in closed.titles {
            if self
                .titles
                .try_send(TitleSpan {
                    pc_id: self.pc_id.clone(),
                    id: Uuid::new_v4(),
                    app_span_id,
                    title: title.text,
                    start_ms: title.start_ms,
                    end_ms: title.end_ms,
                })
                .is_err()
            {
                warn!("session-agent: foreground title buffer unavailable");
            }
        }
        Ok(())
    }
}

pub(crate) async fn run(
    exe: PathBuf,
    pc_id: String,
    outbox: PathBuf,
    titles: mpsc::Sender<TitleSpan>,
    mut cfg: watch::Receiver<EffectiveConfig>,
) {
    let sink = Sink {
        pc_id,
        outbox,
        titles,
    };
    let mut signals = SIGNALS.subscribe();
    let mut backoff = BACKOFF_MIN;
    loop {
        if cfg.has_changed().is_err() {
            return;
        }
        drop(cfg.borrow_and_update());
        let delay = if let Some(session) = active_console_session() {
            let policy = configured_policy(&cfg, session);
            let unexpected = pump_one(&exe, session, policy, &mut cfg, &mut signals, &sink).await;
            set_console_idle(None);
            if !unexpected {
                backoff = BACKOFF_MIN;
                continue;
            }
            warn!(
                backoff_s = backoff.as_secs(),
                "session-agent exited; backing off before respawn"
            );
            let delay = backoff;
            backoff = (backoff * 2).min(BACKOFF_MAX);
            delay
        } else {
            set_console_idle(None);
            IDLE_POLL
        };
        tokio::select! {
            _ = cfg.changed() => (),
            _ = signals.recv() => (),
            _ = tokio::time::sleep(delay) => (),
        }
    }
}

// Returns true on a failed spawn or unexpected EOF. A policy change,
// console switch, or physical-session boundary restarts without backoff.
async fn pump_one(
    exe: &Path,
    session: u32,
    policy: Option<Policy>,
    cfg: &mut watch::Receiver<EffectiveConfig>,
    signals: &mut broadcast::Receiver<Signal>,
    sink: &Sink,
) -> bool {
    let exe = exe.to_path_buf();
    let started = now();
    let sid = policy.as_ref().map(|p| p.sid.clone());
    let allow_title = policy.as_ref().is_some_and(|p| p.mode == Mode::Title);
    let mut child = match tokio::task::spawn_blocking(move || {
        spawn_session_agent_child(&exe, session, sid.as_deref(), allow_title)
    })
    .await
    {
        Ok(Ok(child)) => child,
        Ok(Err(error)) => {
            warn!(%error, "spawn session-agent failed");
            return true;
        }
        Err(error) => {
            warn!(%error, "spawn session-agent join failed");
            return true;
        }
    };
    info!(session, "session-agent started");

    let stdout = child
        .take_stdout()
        .expect("spawned session-agent has stdout");
    let (tx, mut rx) = mpsc::channel(4);
    let received = Arc::new(AtomicU64::new(0));
    let reader = tokio::task::spawn_blocking({
        let received = received.clone();
        move || read_lines(stdout, |line| forward_reading(&tx, &received, line))
    });
    let mut tracker = Tracker::default();
    let mut previous = 0;
    let mut last_tick = started.tick_ms.saturating_sub(1);
    let interval = if policy.is_some() {
        USAGE_POLL
    } else {
        IDLE_POLL
    };
    let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let unexpected = loop {
        tokio::select! {
            biased;
            changed = cfg.changed() => {
                // A watch version may coalesce a revoke + re-enable. Never
                // reuse an opted-in child across any new config version.
                if changed.is_err() || policy.is_some() || configured_policy(cfg, session).is_some() {
                    break false;
                }
            },
            signal = signals.recv() => match signal {
                Ok(signal) if signal.session.is_none_or(|id| id == session) => {
                    if policy.is_some() || active_console_session() != Some(session)
                        || configured_policy(cfg, session).is_some()
                    {
                        // Do not extend to the notification across unread telemetry.
                        let boundary = signal.boundary.filter(|_| received.load(Ordering::Acquire) == previous);
                        sink.emit(tracker.stop(boundary));
                        break false;
                    }
                },
                Err(broadcast::error::RecvError::Lagged(_)) => break false,
                _ => (),
            },
            _ = poll.tick() => {
                if active_console_session() != Some(session) || configured_policy(cfg, session) != policy {
                    // Polls know that eligibility ended, not when it ended.
                    break false;
                }
                sink.emit(tracker.expire(now()));
            },
            line = rx.recv() => {
                let Some((sequence, reading)) = line else { break true };
                sink.emit(close_on_gap(&mut tracker, &mut previous, sequence));
                set_console_idle(reading.as_ref().and_then(|reading| reading.idle_ms).map(Duration::from_millis));
                let Some(policy) = &policy else { continue };
                // Child identity is pinned at launch. Check that it still
                // belongs to the current physical session before every use.
                if console_access(session) != Access::Ready
                    || SUSPENDED.load(Ordering::Acquire)
                    || BLOCKED_SESSION.load(Ordering::Acquire) == session
                    || console_account(session).as_ref() != Some(&policy.sid)
                {
                    break false;
                }
                if !matches!(cfg.has_changed(), Ok(false))
                    || (policy.mode == Mode::Title && !obs_outbox::title_transport_allowed())
                {
                    break false;
                }
                let sample = reading.and_then(|r| r.usage)
                    .and_then(|sample| checked_sample(sample, policy.mode, last_tick, now()));
                if let Some(sample) = sample {
                    last_tick = sample.mark.tick_ms;
                    sink.emit(tracker.sample(sample));
                } else {
                    sink.emit(tracker.stop(None));
                }
            },
        }
    };
    // Close the pipe and kill before writing out any remaining intervals;
    // no old child data survives a policy, account or generation change.
    child.terminate();
    drop(rx);
    sink.emit(tracker.stop(None));
    let _ = reader.await;
    unexpected
}

fn forward_reading(tx: &mpsc::Sender<(u64, Option<Reading>)>, received: &AtomicU64, line: &str) {
    // Advance even for a dropped or invalid frame. The receiver must not
    // treat the frames on either side of a drop as continuous evidence.
    let sequence = received.fetch_add(1, Ordering::Release) + 1;
    if let Ok(permit) = tx.try_reserve() {
        permit.send((sequence, serde_json::from_str::<Reading>(line).ok()));
    }
}

fn close_on_gap(tracker: &mut Tracker, previous: &mut u64, sequence: u64) -> Option<Closed> {
    let contiguous = sequence == *previous + 1;
    *previous = sequence;
    if contiguous { None } else { tracker.stop(None) }
}

fn checked_sample(mut sample: Sample, mode: Mode, last_tick: u64, at: Mark) -> Option<Sample> {
    if mode == Mode::Off || sample.mark.tick_ms <= last_tick || !at.follows(sample.mark) {
        return None;
    }
    if let Foreground::App { app, title } = &mut sample.foreground {
        if !valid_app(app) {
            sample.foreground = Foreground::Unknown;
        } else {
            *title = title
                .take()
                .filter(|_| mode == Mode::Title)
                .and_then(|title| clean_title(&title));
        }
    }
    Some(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(ms: u64) -> Mark {
        Mark {
            at_ms: ms as i64,
            tick_ms: ms,
        }
    }

    fn sample(title: &str) -> Sample {
        Sample {
            mark: mark(5000),
            foreground: Foreground::App {
                app: "editor.exe".into(),
                title: Some(title.into()),
            },
        }
    }

    #[test]
    fn idle_sensor_still_reports_with_no_foreground_payload() {
        let idle: Reading = serde_json::from_str(r#"{"idle_ms":2500}"#).unwrap();
        assert_eq!(idle.idle_ms, Some(2500));
        assert!(idle.usage.is_none());
        let failed: Reading = serde_json::from_str(r#"{"idle_ms":null}"#).unwrap();
        assert_eq!(failed.idle_ms, None);
        assert!(serde_json::from_str::<Reading>("not json").is_err());
    }

    #[test]
    fn full_queue_ends_usage_at_last_confirmation_before_a_dropped_unknown() {
        let (tx, mut rx) = mpsc::channel(4);
        let received = AtomicU64::new(0);
        let send = |ms, foreground| {
            let frame = Reading {
                idle_ms: None,
                usage: Some(Sample {
                    mark: mark(ms),
                    foreground,
                }),
            };
            forward_reading(&tx, &received, &serde_json::to_string(&frame).unwrap());
        };
        let app = || Foreground::App {
            app: "editor.exe".into(),
            title: None,
        };
        for ms in [1000, 2000, 3000, 4000] {
            send(ms, app());
        }
        send(4500, Foreground::Unknown); // Queue is still full.
        let mut tracker = Tracker::default();
        let mut previous = 0;
        let mut ended = Vec::new();
        let mut drain = |rx: &mut mpsc::Receiver<(u64, Option<Reading>)>| {
            while let Ok((sequence, frame)) = rx.try_recv() {
                ended.extend(close_on_gap(&mut tracker, &mut previous, sequence));
                ended.extend(tracker.sample(frame.unwrap().usage.unwrap()));
            }
        };
        drain(&mut rx);
        send(5000, app());
        send(6000, app());
        drain(&mut rx);
        let tail = tracker.stop(None).unwrap().span;
        let ranges: Vec<_> = ended
            .into_iter()
            .map(|c| (c.span.start_ms, c.span.end_ms))
            .collect();
        assert_eq!(ranges, [(1000, 4000)]);
        assert_eq!((tail.start_ms, tail.end_ms), (5000, 6000));
    }

    #[test]
    fn caption_is_stripped_at_the_parent_even_if_child_sent_it() {
        let app_only = checked_sample(sample("hello"), Mode::App, 4000, mark(5000)).unwrap();
        assert!(matches!(
            app_only.foreground,
            Foreground::App { title: None, .. }
        ));
        let title = checked_sample(
            sample("https://example.test"),
            Mode::Title,
            4000,
            mark(5000),
        )
        .unwrap();
        assert!(matches!(
            title.foreground,
            Foreground::App { title: None, .. }
        ));
        let title = checked_sample(sample("hello"), Mode::Title, 4000, mark(5000)).unwrap();
        assert!(
            matches!(title.foreground, Foreground::App { title: Some(caption), .. } if caption == "hello")
        );
    }

    #[test]
    fn disabled_stale_and_replayed_frames_do_not_confirm_usage() {
        assert!(checked_sample(sample("hello"), Mode::Off, 4000, mark(5000)).is_none());
        assert!(checked_sample(sample("hello"), Mode::Title, 4000, mark(9000)).is_none());
        assert!(checked_sample(sample("hello"), Mode::Title, 5000, mark(5000)).is_none());
    }
}
