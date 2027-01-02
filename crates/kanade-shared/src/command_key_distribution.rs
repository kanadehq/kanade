//! Distributing the Backend's command-signing public key to existing Agents
//! (#1721, docs/deploy-operations.md §2).
//!
//! The Backend keeps one built-in job ([`JOB_ID`]) and one schedule
//! ([`SCHEDULE_ID`]) targeting every PC with `per_pc: once_per_version`. The
//! job's version names the key, so the same key is a no-op and a rotated key
//! is distributed again.
//!
//! The job carries the key on its first script line ([`script_for`]). An Agent
//! that knows this job merges that key into its own ring in-process; it never
//! runs the script. The script body exists for Agents too old to know the job:
//! it fails, so the scheduler does not record a completion and retries the PC
//! after it updates. The command still travels as an ordinary signed command,
//! so an enforcing Agent that trusts the current key accepts it.

use serde::{Deserialize, Serialize};

/// Catalog id of the built-in job. Reserved: the generic job and schedule
/// endpoints refuse to write it.
pub const JOB_ID: &str = "kanade-command-key";
/// Id of the built-in schedule that fires [`JOB_ID`].
pub const SCHEDULE_ID: &str = "kanade-command-key";

/// The first script line: this prefix, then the key as compact JSON.
const HEADER: &str = "# kanade:command-key-merge:v1 ";

/// The public key the job distributes: one keyring entry as the installer
/// writes it (`signing::keyring_entry`). Never a break-glass entry, so there is
/// no `max_age_secs` here, and an unknown field is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistributedKey {
    pub kid: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The job version for a key: it changes exactly when the key does.
pub fn version_for(kid: &str, fingerprint: &str) -> String {
    format!("{kid}:{fingerprint}")
}

/// The job script carrying `key`. PowerShell, because most of the fleet is
/// Windows: an Agent that predates this job runs it and fails with a message
/// that says why.
pub fn script_for(key: &DistributedKey) -> String {
    let json = serde_json::to_string(key).expect("a key entry always serializes");
    format!(
        "{HEADER}{json}\n\
         # The kanade Agent merges the key above into its command keyring itself and\n\
         # does not run this script. An Agent that runs it predates that support.\n\
         [Console]::Error.WriteLine('This kanade Agent is too old to install the command-signing key. The job is retried after the Agent updates.')\n\
         exit 1\n"
    )
}

/// The key a job script carries. Anything but the exact first line
/// [`script_for`] writes is refused, so a malformed job is reported as a
/// failure rather than guessed at.
pub fn parse_script(script: &str) -> Result<DistributedKey, String> {
    let first = script.lines().next().unwrap_or_default();
    let json = first.strip_prefix(HEADER).ok_or_else(|| {
        format!(
            "the job script does not start with the `{}` line",
            HEADER.trim_end()
        )
    })?;
    let key: DistributedKey =
        serde_json::from_str(json).map_err(|e| format!("the key line is not a key entry: {e}"))?;
    if key.kid.trim().is_empty() || key.public_key.trim().is_empty() {
        return Err("the key line has an empty kid or public_key".into());
    }
    Ok(key)
}

/// Where an Agent stands with respect to the current key, from its last
/// reported `command_keys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// Holds the current key id.
    Ready,
    /// Reports an empty ring.
    NoKey,
    /// Holds keys, none of them the current one.
    OtherKeys,
    /// Has never reported its ring (an Agent too old to report).
    TooOld,
}

impl Readiness {
    pub const ALL: [Readiness; 4] = [
        Readiness::Ready,
        Readiness::NoKey,
        Readiness::OtherKeys,
        Readiness::TooOld,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Readiness::Ready => "ready",
            Readiness::NoKey => "no_key",
            Readiness::OtherKeys => "other_keys",
            Readiness::TooOld => "too_old",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// Classify one Agent. `reported` is `None` when it never reported.
///
/// An entry matches as `kid:fingerprint` (what current Agents report), or as
/// the bare `kid` of an Agent that predates fingerprints in the report. The
/// same id with a different fingerprint is a different key. The Backend's SQL
/// (`command_key_distribution::push_readiness`) implements this same table.
pub fn classify(reported: Option<&[String]>, kid: &str, fingerprint: &str) -> Readiness {
    let Some(keys) = reported else {
        return Readiness::TooOld;
    };
    if keys.is_empty() {
        return Readiness::NoKey;
    }
    let identity = version_for(kid, fingerprint);
    if keys.iter().any(|k| *k == identity || k == kid) {
        Readiness::Ready
    } else {
        Readiness::OtherKeys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> DistributedKey {
        DistributedKey {
            kid: "backend-1".into(),
            public_key: "AAAA".into(),
            label: Some("backend".into()),
        }
    }

    #[test]
    fn the_script_round_trips_its_key() {
        assert_eq!(parse_script(&script_for(&key())).unwrap(), key());
    }

    #[test]
    fn anything_but_the_exact_key_line_is_refused() {
        let good = script_for(&key());
        for bad in [
            String::new(),
            format!(" {good}"),
            good.replacen("v1", "v2", 1),
            good.replacen("\"kid\"", "\"kidd\"", 1),
            good.replacen("\"backend-1\"", "\"\"", 1),
            good.replacen("{", "{\"max_age_secs\":60,", 1),
            good.replacen("}", "", 1),
        ] {
            assert!(parse_script(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn classification_follows_the_reported_ring() {
        let s = |v: &[&str]| v.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let c = |r: Option<Vec<String>>| classify(r.as_deref(), "backend-1", "aa");
        assert_eq!(c(None), Readiness::TooOld);
        assert_eq!(c(Some(vec![])), Readiness::NoKey);
        assert_eq!(c(Some(s(&["old:11", "backend-1:aa"]))), Readiness::Ready);
        assert_eq!(c(Some(s(&["backend-1"]))), Readiness::Ready);
        assert_eq!(c(Some(s(&["backend-1:bb"]))), Readiness::OtherKeys);
        assert_eq!(c(Some(s(&["old:11"]))), Readiness::OtherKeys);
        for r in Readiness::ALL {
            assert_eq!(Readiness::parse(r.as_str()), Some(r));
        }
    }
}
