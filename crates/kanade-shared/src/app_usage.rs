//! Windows foreground observations. App spans and title details deliberately
//! have distinct wire types and transports.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const KIND: &str = "foreground_app";
pub const SOURCE: &str = "agent:foreground";
pub const TITLE_STREAM: &str = "OBS_APP_TITLES";
pub const TITLE_FILTER: &str = "obs_title.>";
pub const DAY_MS: i64 = 86_400_000;
pub const TITLE_TTL_MS: i64 = DAY_MS;
pub const APP_MAX_AGE_MS: i64 = 90 * DAY_MS;
pub const MAX_SPAN_MS: i64 = 60_000;
pub const MAX_TITLE_CHARS: usize = 160;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[serde(rename = "app+duration")]
    App,
    #[serde(rename = "app+duration+title")]
    Title,
    #[default]
    #[serde(rename = "off", other)]
    Off,
}

impl Mode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "app+duration" => Some(Self::App),
            "app+duration+title" => Some(Self::Title),
            _ => None,
        }
    }
}

/// Canonical textual form of a Windows account SID, not a name or a
/// well-known SID. The collector separately verifies the token and session.
pub fn is_account_sid(sid: &str) -> bool {
    let Some(parts) = sid.strip_prefix("S-1-5-21-") else {
        return false;
    };
    let mut parts = parts.split('-');
    (0..4).all(|_| {
        parts.next().is_some_and(|part| {
            part.parse::<u32>().is_ok()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        })
    }) && parts.next().is_none()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Span {
    pub app: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TitleSpan {
    pub pc_id: String,
    pub id: Uuid,
    pub app_span_id: Uuid,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

pub fn valid_app(app: &str) -> bool {
    app.len() <= 255
        && app
            .get(app.len().saturating_sub(4)..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"))
        && app.len() > 4
        && !app
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
}

/// Reject URLs and path-like titles rather than attempting to redact just a
/// prefix. Reject overlong candidates: truncation could hide a URL suffix.
pub fn clean_title(raw: &str) -> Option<String> {
    let title: String = raw.chars().filter(|c| !c.is_control()).collect();
    let title = title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
        return None;
    }
    let lower = title.to_ascii_lowercase();
    if lower.contains(['/', '\\', '@'])
        || lower.contains("www.")
        // Check the scheme before trimming punctuation. Opaque URLs can
        // have no alphanumeric payload at all (for example `data:,`).
        || lower.match_indices(':').any(|(i, _)| {
            let scheme = lower[..i].rsplit(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            }).next().unwrap_or_default();
            scheme.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        })
        || lower.split_whitespace().any(|word| {
            let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            word.rsplit_once('.').is_some_and(|(host, suffix)| {
                !host.is_empty()
                    && (2..=63).contains(&suffix.len())
                    && suffix.bytes().all(|c| c.is_ascii_alphabetic())
            })
        })
    {
        return None;
    }
    Some(title.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_overlong_title_candidates_are_dropped() {
        for candidate in [
            "synthetic https://example.invalid/secret",
            "synthetic www.example.invalid",
            "synthetic (example.invalid)",
            "mailto:synthetic",
            "data:,",
            "Synthetic (DaTa:,)",
            "[x-demo+test:]",
            "ht\ntps://example.invalid",
        ] {
            assert_eq!(clean_title(candidate), None, "{candidate}");
        }
        assert_eq!(clean_title(&"a".repeat(MAX_TITLE_CHARS + 1)), None);
        assert_eq!(clean_title("  Draft\n  ").as_deref(), Some("Draft"));
    }
}
