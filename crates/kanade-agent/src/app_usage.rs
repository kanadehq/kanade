//! Foreground interval tracking, independent of Win32 and the observation outbox.

use kanade_shared::app_usage::{MAX_SPAN_MS, Span};
use serde::{Deserialize, Serialize};

pub(crate) const STALE_MS: u64 = 3_000;
const CLOCK_TOLERANCE_MS: u64 = 1_000;
const FLUSH_MS: i64 = MAX_SPAN_MS - STALE_MS as i64;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(crate) struct Mark {
    pub at_ms: i64,
    pub tick_ms: u64,
}

impl Mark {
    pub fn follows(self, previous: Self) -> bool {
        let Some(elapsed) = self.tick_ms.checked_sub(previous.tick_ms) else {
            return false;
        };
        let wall = self.at_ms.saturating_sub(previous.at_ms);
        (0..=STALE_MS as i64).contains(&wall)
            && elapsed <= STALE_MS
            && (wall as u64).abs_diff(elapsed) <= CLOCK_TOLERANCE_MS
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) enum Foreground {
    Unknown,
    App {
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Sample {
    pub mark: Mark,
    pub foreground: Foreground,
}

pub(crate) struct Title {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

pub(crate) struct Closed {
    pub span: Span,
    pub titles: Vec<Title>,
}

struct Active {
    app: String,
    start_ms: i64,
    last: Mark,
    title: Option<(String, i64)>,
    titles: Vec<Title>,
}

impl Active {
    fn new(app: String, mark: Mark, title: Option<String>) -> Self {
        Self {
            app,
            start_ms: mark.at_ms,
            last: mark,
            title: title.map(|text| (text, mark.at_ms)),
            titles: Vec::new(),
        }
    }

    fn close_title(&mut self, end_ms: i64) {
        if let Some((text, start_ms)) = self.title.take()
            && start_ms < end_ms
        {
            self.titles.push(Title {
                text,
                start_ms,
                end_ms,
            });
        }
    }

    fn close(mut self, end_ms: i64) -> Option<Closed> {
        if end_ms <= self.start_ms {
            return None;
        }
        self.close_title(end_ms);
        Some(Closed {
            span: Span {
                app: self.app,
                start_ms: self.start_ms,
                end_ms,
            },
            titles: self.titles,
        })
    }
}

#[derive(Default)]
pub(crate) struct Tracker(Option<Active>);

impl Tracker {
    /// An explicit boundary is usable only while the previous observation is
    /// still fresh and both UTC and boot time agree. Unknown closes at the
    /// last confirmation, never at timeout, reader EOF, or a clock jump.
    pub fn stop(&mut self, boundary: Option<Mark>) -> Option<Closed> {
        let active = self.0.take()?;
        let end = boundary
            .filter(|mark| mark.follows(active.last))
            .unwrap_or(active.last);
        active.close(end.at_ms)
    }

    pub fn expire(&mut self, now: Mark) -> Option<Closed> {
        if self
            .0
            .as_ref()
            .is_some_and(|active| !now.follows(active.last))
        {
            self.stop(None)
        } else {
            None
        }
    }

    pub fn sample(&mut self, sample: Sample) -> Option<Closed> {
        let Sample { mark, foreground } = sample;
        let (app, title) = match foreground {
            Foreground::Unknown => return self.stop(None),
            Foreground::App { app, title } => (app, title),
        };
        let Some(active) = self.0.as_mut() else {
            self.0 = Some(Active::new(app, mark, title));
            return None;
        };
        if !mark.follows(active.last) || active.app != app {
            let closed = self.stop(Some(mark));
            self.0 = Some(Active::new(app, mark, title));
            return closed;
        }
        if active.title.as_ref().map(|(text, _)| text) != title.as_ref() {
            // A different caption is evidence of a transition; a missing
            // caption is not evidence of how long the old one stayed visible.
            active.close_title(if title.is_some() {
                mark.at_ms
            } else {
                active.last.at_ms
            });
            active.title = title.map(|text| (text, mark.at_ms));
        }
        active.last = mark;
        if mark.at_ms - active.start_ms >= FLUSH_MS {
            let title = active.title.as_ref().map(|(text, _)| text.clone());
            let closed = self.stop(Some(mark));
            self.0 = Some(Active::new(app, mark, title));
            return closed;
        }
        None
    }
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

    fn app(ms: u64, app: &str, title: Option<&str>) -> Sample {
        Sample {
            mark: mark(ms),
            foreground: Foreground::App {
                app: app.into(),
                title: title.map(str::to_owned),
            },
        }
    }

    #[test]
    fn caption_changes_and_unknown_captions_do_not_split_app_usage() {
        let mut tracker = Tracker::default();
        assert!(tracker.sample(app(1000, "a.exe", Some("first"))).is_none());
        assert!(tracker.sample(app(2000, "a.exe", Some("second"))).is_none());
        assert!(tracker.sample(app(3000, "a.exe", Some("second"))).is_none());
        assert!(tracker.sample(app(4000, "a.exe", None)).is_none());
        let closed = tracker.sample(app(5000, "b.exe", None)).unwrap();
        assert_eq!((closed.span.start_ms, closed.span.end_ms), (1000, 5000));
        let titles: Vec<_> = closed
            .titles
            .iter()
            .map(|t| (t.text.as_str(), t.start_ms, t.end_ms))
            .collect();
        assert_eq!(titles, [("first", 1000, 2000), ("second", 2000, 3000)]);
    }

    #[test]
    fn timestamped_notification_and_polled_loss_have_different_endpoints() {
        let confirmed = || {
            let mut tracker = Tracker::default();
            tracker.sample(app(1000, "a.exe", None));
            tracker.sample(app(2000, "a.exe", None));
            tracker
        };

        let notified = confirmed().stop(Some(mark(3000))).unwrap();
        assert_eq!(notified.span.end_ms, 3000);

        let polled = confirmed()
            .sample(Sample {
                mark: mark(3000),
                foreground: Foreground::Unknown,
            })
            .unwrap();
        assert_eq!(polled.span.end_ms, 2000);
    }

    #[test]
    fn suspend_and_clock_jumps_do_not_bridge_across_unobserved_time() {
        let mut tracker = Tracker::default();
        tracker.sample(app(1000, "a.exe", None));
        tracker.sample(app(2000, "a.exe", None));
        let closed = tracker.sample(app(60_000, "a.exe", None)).unwrap();
        assert_eq!(closed.span.end_ms, 2000);
        tracker.sample(app(61_000, "a.exe", None));
        let closed = tracker
            .expire(Mark {
                at_ms: 10_000,
                tick_ms: 62_000,
            })
            .unwrap();
        assert_eq!((closed.span.start_ms, closed.span.end_ms), (60_000, 61_000));
    }

    #[test]
    fn periodic_flush_preserves_continuity_without_waiting_for_an_app_change() {
        let mut tracker = Tracker::default();
        tracker.sample(app(0, "a.exe", Some("steady")));
        let last_poll = MAX_SPAN_MS as u64 / 1000 + 1;
        let closed = (1..=last_poll)
            .find_map(|n| tracker.sample(app(n * 1000, "a.exe", Some("steady"))))
            .unwrap();
        assert!(closed.span.end_ms <= MAX_SPAN_MS);
        assert_eq!(closed.titles[0].end_ms, closed.span.end_ms);
        let next = tracker
            .sample(app(closed.span.end_ms as u64 + 1000, "b.exe", None))
            .unwrap();
        assert_eq!(next.span.start_ms, closed.span.end_ms);
        assert_eq!(next.titles[0].start_ms, closed.span.end_ms);
    }
}
