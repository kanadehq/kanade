//! Managed package-publisher trust (SPEC §2.13.4.3, stage 2b): who may sign
//! package manifests *now*, with explicit rotation, revocation, freshness and
//! anti-rollback.
//!
//! # Trust model
//!
//! ```text
//! administrator ──(1) pins──▶ TrustRoot (public key, root.json, never replaced)
//! root key holder ─(2) signs▶ TrustState snapshot (sequence N)
//! anyone/any channel ─(3)────▶ apply: verified against the PINNED root only
//! agent ──(4) admit──▶ manifest key_id ∈ active ∧ ∉ revoked ∧ inside windows
//! ```
//!
//! * The **trust root** is a purpose-bound Ed25519 public key
//!   ([`ROOT_PURPOSE`]) an administrator installs with an explicit step
//!   ([`PublisherTrustStore::provision_root`]). It is never learned from NATS,
//!   an object store, a package or a manifest, never replaced by `apply`, and
//!   `provision_root` refuses to overwrite a different pinned root.
//! * A **trust state** is a signed snapshot (`state_version` 1.0): a trust set
//!   id, a strictly monotonic `sequence`, issue/expiry times, the active
//!   publisher keys with validity windows, and the cumulative revoked key ids.
//!   Its signing bytes are [`STATE_SIGNING_DOMAIN`] + compact JSON in a fixed
//!   field order, signed with the same strict Ed25519 primitive as manifests
//!   ([`TrustedPublisherKey`]); the domain differs from the manifest domain,
//!   so neither signature type can be replayed as the other.
//! * Publisher keys, the trust root and command-signing keys are separate
//!   authorities. A state that lists the root key as a publisher is rejected.
//!   Reusing one secret for two roles cannot be detected beyond that.
//!
//! # Lifecycle rules (enforced before anything is persisted)
//!
//! * Same `trust_set_id`, `sequence` strictly greater than the stored one;
//!   an identical re-apply of the stored sequence is an idempotent no-op, a
//!   lower sequence is a rollback and a same-sequence different state is a
//!   conflict. `issued_at` may not go backwards.
//! * The revoked set is cumulative: a successor must contain every revoked id
//!   of its predecessor, so revocation is permanent (a revoked key is never
//!   re-activated; rotate to a fresh key instead).
//! * **Rotation** is an overlap: a state with old and new key both active
//!   (overlapping windows), then a later state that revokes the old key.
//! * A state is valid for at most [`MAX_VALIDITY_SECS`] and is unusable at its
//!   `not_after`: an agent that cannot obtain a newer state stops admitting
//!   new packages (fail closed) while everything else keeps running.
//!
//! # Persistence and clock uncertainty
//!
//! `state.json` holds the signed state plus a time high-water mark in one
//! record, replaced atomically (private temp file → fsync → rename → fsync of
//! the directory). A crash leaves the old or the new record; an orphaned temp
//! file is ignored. Every operation re-reads and re-verifies the record
//! against the pinned root, so a corrupt, unauthenticated or tampered record
//! fails closed ([`TrustError::Broken`]) and is never replaced silently by an
//! initial state. Admission refuses when the wall clock is behind the
//! persisted high-water mark, drifts from the monotonic clock by more than
//! [`CLOCK_TOLERANCE_SECS`], or the high-water mark cannot be persisted.
//!
//! Not defended: an administrator who restores an older copy of the whole
//! trust directory (the high-water mark and sequence go back with it), or who
//! sets the clock *and* the files. The directory must be admin-owned,
//! private and not backed up to or synced from untrusted storage.
//!
//! The local delivery operations use the same pin and writer lock as the
//! administrative CLI, but require an existing baseline and check durability
//! before reporting success. No management transport is wired here.
//!
//! The generic path-based store remains Unix-only. Windows callers must
//! explicitly choose the protected NTFS delivery store or the isolated
//! Windows CLI installer store. The Agent's opt-in read-only synchronizer
//! uses the delivery store; the Backend mirror does not support Windows.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::package_manifest::{
    ManifestError, PublisherKeyId, PublisherSigningKey, TrustedPublisherKey, decode_b64_exact,
};

#[cfg(unix)]
mod publication;

#[cfg(windows)]
mod windows_store;

pub const STATE_VERSION: &str = "1.0";
/// Prefix of every byte string signed or verified as a trust state.
pub const STATE_SIGNING_DOMAIN: &[u8] = b"kanade/package-trust-state/ed25519/v1\0";
/// `purpose` required of a trust-root record.
pub const ROOT_PURPOSE: &str = "kanade-package-trust-root-v1";
/// Longest `not_after - issued_at` of a state.
pub const MAX_VALIDITY_SECS: u64 = 90 * 24 * 60 * 60;
/// Allowed disagreement between the wall clock and the monotonic clock /
/// the persisted high-water mark.
pub const CLOCK_TOLERANCE_SECS: u64 = 5 * 60;
/// The high-water mark is persisted when the clock is this far past it.
pub const HIGH_WATER_PERSIST_SECS: u64 = 60 * 60;
/// Maximum size of a signed state passed across the delivery boundary.
pub const MAX_DELIVERY_STATE_BYTES: usize = 64 * 1024;
const MAX_PUBLISHERS: usize = 16;
const MAX_REVOKED: usize = 256;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const RECORD_SCHEMA: u32 = 1;
const ROOT_FILE: &str = "root.json";
const STATE_FILE: &str = "state.json";

const ARTIFACT_TRUST_DIR_ENV: &str = "KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR";

/// Artifact API trust directory setting. An empty value is equivalent to unset;
/// callers validate any nonempty path at their storage boundary.
pub fn artifact_publisher_trust_dir() -> Option<PathBuf> {
    std::env::var_os(ARTIFACT_TRUST_DIR_ENV)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrustError {
    #[error("malformed trust state: {0}")]
    Malformed(String),
    #[error("unsupported state_version {0:?} (supported: \"1.0\")")]
    UnsupportedVersion(String),
    #[error("trust state is not in canonical v1 form (compact JSON, fixed field order)")]
    NonCanonical,
    #[error("invalid trust state: {0}")]
    Invalid(String),
    #[error("trust state names a different root than the pinned trust root")]
    RootMismatch,
    #[error("trust state signature verification failed")]
    SignatureInvalid,
    #[error("trust state is stale or a rollback: {0}")]
    Rollback(String),
    #[error("trust state conflicts with the stored state: {0}")]
    Conflict(String),
    #[error("trust state is expired")]
    Expired,
    #[error("trust state is not yet valid: {0}")]
    NotYetValid(String),
    #[error("no trust root is pinned (administrator provisioning required)")]
    NoRoot,
    #[error("a different trust root is already pinned; refusing to replace it")]
    RootAlreadyPinned,
    #[error("no trust state has been applied")]
    NoState,
    #[error("stored trust data is unusable, refusing to continue: {0}")]
    Broken(String),
    #[error("clock is uncertain, refusing: {0}")]
    ClockUncertain(String),
    #[error("trust storage error: {0}")]
    Storage(String),
    #[error("publisher key is not in the managed trust set")]
    UnknownPublisher,
    #[error("publisher key is revoked")]
    PublisherRevoked,
    #[error("publisher key is outside its validity window")]
    PublisherOutsideWindow,
    #[error("invalid trust input: {0}")]
    Trust(String),
}

impl From<ManifestError> for TrustError {
    fn from(e: ManifestError) -> Self {
        Self::Trust(e.to_string())
    }
}

fn invalid(m: impl Into<String>) -> TrustError {
    TrustError::Invalid(m.into())
}

fn storage(what: &str, e: impl std::fmt::Display) -> TrustError {
    TrustError::Storage(format!("{what}: {e}"))
}

// ------------------------------------------------------------------ root

/// The administrator-pinned public key that authenticates trust states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustRoot(TrustedPublisherKey);

impl TrustRoot {
    pub fn from_root_json(bytes: &[u8]) -> Result<Self, TrustError> {
        Ok(Self(TrustedPublisherKey::from_record_json(
            bytes,
            ROOT_PURPOSE,
        )?))
    }
    /// The root record for the holder of `key` (public material only).
    pub fn from_signing_key(key: &PublisherSigningKey) -> Self {
        Self(key.trusted_key())
    }
    pub fn to_root_json(&self) -> Vec<u8> {
        self.0.to_record_json(ROOT_PURPOSE)
    }
    pub fn key_id(&self) -> &PublisherKeyId {
        self.0.key_id()
    }
}

// ---------------------------------------------------------------- claims

/// One active publisher key and the window in which it may sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherEntry {
    key: TrustedPublisherKey,
    not_before: u64,
    not_after: u64,
}

impl PublisherEntry {
    pub fn new(
        key: TrustedPublisherKey,
        not_before: u64,
        not_after: u64,
    ) -> Result<Self, TrustError> {
        if not_before >= not_after {
            return Err(invalid("publisher not_before must be before not_after"));
        }
        Ok(Self {
            key,
            not_before,
            not_after,
        })
    }
    pub fn key(&self) -> &TrustedPublisherKey {
        &self.key
    }
    pub fn not_before(&self) -> u64 {
        self.not_before
    }
    pub fn not_after(&self) -> u64 {
        self.not_after
    }
}

/// Everything the root signature covers besides the root's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustStateClaims {
    trust_set_id: String,
    sequence: u64,
    issued_at: u64,
    not_after: u64,
    publishers: Vec<PublisherEntry>,
    revoked: Vec<String>,
}

impl TrustStateClaims {
    /// `publishers` and `revoked` must be strictly ascending by key id (so a
    /// duplicate is an error and one byte string stands for one state).
    pub fn new(
        trust_set_id: String,
        sequence: u64,
        issued_at: u64,
        not_after: u64,
        publishers: Vec<PublisherEntry>,
        revoked: Vec<String>,
    ) -> Result<Self, TrustError> {
        let ok_id = !trust_set_id.is_empty()
            && trust_set_id.len() <= 64
            && trust_set_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'));
        if !ok_id {
            return Err(invalid("trust_set_id must be 1-64 bytes of [a-z0-9.-]"));
        }
        if sequence == 0 {
            return Err(invalid("sequence must be at least 1"));
        }
        if issued_at >= not_after {
            return Err(invalid("issued_at must be before not_after"));
        }
        if not_after - issued_at > MAX_VALIDITY_SECS {
            return Err(invalid("state validity exceeds the 90 day maximum"));
        }
        if publishers.len() > MAX_PUBLISHERS || revoked.len() > MAX_REVOKED {
            return Err(invalid("too many publishers or revoked key ids"));
        }
        if !publishers
            .windows(2)
            .all(|w| w[0].key.key_id().as_str() < w[1].key.key_id().as_str())
        {
            return Err(invalid(
                "publishers must be strictly ascending by key_id (no duplicates)",
            ));
        }
        if !revoked.iter().all(|k| valid_key_id(k)) {
            return Err(invalid("revoked entry is not a publisher key id"));
        }
        if !revoked.windows(2).all(|w| w[0] < w[1]) {
            return Err(invalid(
                "revoked must be strictly ascending (no duplicates)",
            ));
        }
        if let Some(p) = publishers
            .iter()
            .find(|p| revoked.iter().any(|r| r == p.key.key_id().as_str()))
        {
            return Err(invalid(format!(
                "key {} is both active and revoked",
                p.key.key_id().as_str()
            )));
        }
        Ok(Self {
            trust_set_id,
            sequence,
            issued_at,
            not_after,
            publishers,
            revoked,
        })
    }

    /// Build from an administrator-written draft; sorts, then validates.
    pub fn from_draft(draft: TrustStateDraft) -> Result<Self, TrustError> {
        let mut publishers = draft
            .publishers
            .iter()
            .map(PublisherJson::to_entry)
            .collect::<Result<Vec<_>, _>>()?;
        publishers.sort_by(|a, b| a.key.key_id().as_str().cmp(b.key.key_id().as_str()));
        let mut revoked = draft.revoked;
        revoked.sort();
        Self::new(
            draft.trust_set_id,
            draft.sequence,
            draft.issued_at,
            draft.not_after,
            publishers,
            revoked,
        )
    }

    pub fn trust_set_id(&self) -> &str {
        &self.trust_set_id
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }
    pub fn not_after(&self) -> u64 {
        self.not_after
    }
    pub fn publishers(&self) -> &[PublisherEntry] {
        &self.publishers
    }
    pub fn revoked(&self) -> &[String] {
        &self.revoked
    }
}

/// `ed25519:` + 64 lowercase hex.
fn valid_key_id(s: &str) -> bool {
    s.strip_prefix("ed25519:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// ------------------------------------------------------------------ wire

/// Public wire shape of one publisher entry (also used by drafts).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublisherJson {
    pub key_id: String,
    pub public_key: String,
    pub not_before: u64,
    pub not_after: u64,
}

impl PublisherJson {
    fn to_entry(&self) -> Result<PublisherEntry, TrustError> {
        let key = TrustedPublisherKey::from_public_key_b64(&self.public_key)?;
        if key.key_id().as_str() != self.key_id {
            return Err(invalid("publisher key_id does not match its public_key"));
        }
        PublisherEntry::new(key, self.not_before, self.not_after)
    }
    fn of(e: &PublisherEntry) -> Self {
        Self {
            key_id: e.key.key_id().as_str().to_owned(),
            public_key: e.key.public_key_b64(),
            not_before: e.not_before,
            not_after: e.not_after,
        }
    }
}

/// What an administrator writes before signing (`trust-state-sign`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustStateDraft {
    pub trust_set_id: String,
    pub sequence: u64,
    pub issued_at: u64,
    pub not_after: u64,
    pub publishers: Vec<PublisherJson>,
    pub revoked: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireState {
    state_version: String,
    trust_set_id: String,
    sequence: u64,
    issued_at: u64,
    not_after: u64,
    root_key_id: String,
    publishers: Vec<PublisherJson>,
    revoked: Vec<String>,
    signature: String,
}

/// Same field order as [`WireState`], minus `signature`.
#[derive(Serialize)]
struct SigningView<'a> {
    state_version: &'a str,
    trust_set_id: &'a str,
    sequence: u64,
    issued_at: u64,
    not_after: u64,
    root_key_id: &'a str,
    publishers: &'a [PublisherJson],
    revoked: &'a [String],
}

#[derive(Deserialize)]
struct VersionProbe {
    state_version: String,
}

fn wire_publishers(c: &TrustStateClaims) -> Vec<PublisherJson> {
    c.publishers.iter().map(PublisherJson::of).collect()
}

fn signing_bytes(c: &TrustStateClaims, root_key_id: &str) -> Vec<u8> {
    let publishers = wire_publishers(c);
    let view = SigningView {
        state_version: STATE_VERSION,
        trust_set_id: &c.trust_set_id,
        sequence: c.sequence,
        issued_at: c.issued_at,
        not_after: c.not_after,
        root_key_id,
        publishers: &publishers,
        revoked: &c.revoked,
    };
    let mut out = STATE_SIGNING_DOMAIN.to_vec();
    serde_json::to_writer(&mut out, &view).expect("signing view serializes");
    out
}

fn canonical_bytes(c: &TrustStateClaims, root_key_id: &str, signature: &[u8; 64]) -> Vec<u8> {
    let wire = WireState {
        state_version: STATE_VERSION.to_owned(),
        trust_set_id: c.trust_set_id.clone(),
        sequence: c.sequence,
        issued_at: c.issued_at,
        not_after: c.not_after,
        root_key_id: root_key_id.to_owned(),
        publishers: wire_publishers(c),
        revoked: c.revoked.clone(),
        signature: STANDARD.encode(signature),
    };
    let mut out = serde_json::to_vec(&wire).expect("trust state serializes");
    out.push(b'\n');
    out
}

/// Sign `claims` as the holder of the (separate) trust-root key. Returns the
/// canonical file bytes.
pub fn sign_trust_state(claims: &TrustStateClaims, root_key: &PublisherSigningKey) -> Vec<u8> {
    let root_key_id = root_key.trusted_key().key_id().as_str().to_owned();
    let signature = root_key.sign_bytes(&signing_bytes(claims, &root_key_id));
    canonical_bytes(claims, &root_key_id, &signature)
}

// -------------------------------------------------------------- verified

/// A trust state whose signature was checked against the pinned root and
/// whose content passed every structural rule. Only [`verify_trust_state`]
/// constructs one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTrustState {
    claims: TrustStateClaims,
    bytes: Vec<u8>,
}

/// A publisher that is authorised at one instant under one state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedPublisher {
    key: TrustedPublisherKey,
    trust_set_id: String,
    trust_sequence: u64,
}

impl AuthorizedPublisher {
    pub fn key(&self) -> &TrustedPublisherKey {
        &self.key
    }
    pub fn trust_set_id(&self) -> &str {
        &self.trust_set_id
    }
    pub fn trust_sequence(&self) -> u64 {
        self.trust_sequence
    }
}

impl VerifiedTrustState {
    pub fn claims(&self) -> &TrustStateClaims {
        &self.claims
    }
    /// Canonical signed state, including its trailing newline.
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Compare verified states under the same pin without treating expiry as
    /// permission to ignore the predecessor's rollback and revocation floors.
    pub fn check_successor(&self, candidate: &Self) -> Result<ApplyOutcome, TrustError> {
        check_successor(Some(self), candidate)
    }

    /// SHA-256 (lowercase hex) of the canonical state bytes.
    pub fn digest_hex(&self) -> String {
        Sha256::digest(&self.bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Is `key_id` allowed to sign at `now`? Fresh, active, unrevoked, inside
    /// its own window.
    pub fn authorize(&self, key_id: &str, now: u64) -> Result<AuthorizedPublisher, TrustError> {
        self.authorize_with_floor(key_id, now, now)
    }

    fn authorize_with_floor(
        &self,
        key_id: &str,
        now: u64,
        expiry_floor: u64,
    ) -> Result<AuthorizedPublisher, TrustError> {
        let c = &self.claims;
        let expiry_now = now.max(expiry_floor);
        if expiry_now >= c.not_after {
            return Err(TrustError::Expired);
        }
        if now + CLOCK_TOLERANCE_SECS < c.issued_at {
            return Err(TrustError::NotYetValid("state issued in the future".into()));
        }
        if c.revoked.iter().any(|r| r == key_id) {
            return Err(TrustError::PublisherRevoked);
        }
        let entry = c
            .publishers
            .iter()
            .find(|p| p.key.key_id().as_str() == key_id)
            .ok_or(TrustError::UnknownPublisher)?;
        if now < entry.not_before || expiry_now >= entry.not_after {
            return Err(TrustError::PublisherOutsideWindow);
        }
        Ok(AuthorizedPublisher {
            key: entry.key.clone(),
            trust_set_id: c.trust_set_id.clone(),
            trust_sequence: c.sequence,
        })
    }
}

/// Strict parse + signature check against the pinned `root`.
pub fn verify_trust_state(
    bytes: &[u8],
    root: &TrustRoot,
) -> Result<VerifiedTrustState, TrustError> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(TrustError::Malformed("too large".into()));
    }
    let probe: VersionProbe =
        serde_json::from_slice(bytes).map_err(|e| TrustError::Malformed(e.to_string()))?;
    if probe.state_version != STATE_VERSION {
        return Err(TrustError::UnsupportedVersion(probe.state_version));
    }
    let wire: WireState =
        serde_json::from_slice(bytes).map_err(|e| TrustError::Malformed(e.to_string()))?;
    let signature = decode_b64_exact::<64>(&wire.signature)
        .ok_or_else(|| invalid("signature must be padded base64 of exactly 64 bytes"))?;
    let publishers = wire
        .publishers
        .iter()
        .map(PublisherJson::to_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let claims = TrustStateClaims::new(
        wire.trust_set_id,
        wire.sequence,
        wire.issued_at,
        wire.not_after,
        publishers,
        wire.revoked,
    )?;
    let canonical = canonical_bytes(&claims, &wire.root_key_id, &signature);
    if canonical != bytes && canonical.strip_suffix(b"\n") != Some(bytes) {
        return Err(TrustError::NonCanonical);
    }
    if wire.root_key_id != root.key_id().as_str() {
        return Err(TrustError::RootMismatch);
    }
    if !root
        .0
        .verify_strict_bytes(&signing_bytes(&claims, &wire.root_key_id), &signature)
    {
        return Err(TrustError::SignatureInvalid);
    }
    // Key-role separation: the root never doubles as a publisher.
    if claims
        .publishers
        .iter()
        .any(|p| p.key.key_id() == root.key_id())
        || claims.revoked.iter().any(|r| r == root.key_id().as_str())
    {
        return Err(invalid(
            "the trust root key must not appear as a publisher key",
        ));
    }
    Ok(VerifiedTrustState {
        claims,
        bytes: canonical,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// A strictly newer state was persisted.
    Advanced,
    /// The identical stored state: nothing changed.
    Unchanged,
}

/// Anti-rollback rules between the stored state and a candidate.
fn check_successor(
    current: Option<&VerifiedTrustState>,
    new: &VerifiedTrustState,
) -> Result<ApplyOutcome, TrustError> {
    let Some(cur) = current else {
        return Ok(ApplyOutcome::Advanced);
    };
    let (c, n) = (&cur.claims, &new.claims);
    if c.trust_set_id != n.trust_set_id {
        return Err(TrustError::Conflict(
            "trust_set_id differs from the stored state".into(),
        ));
    }
    if n.sequence < c.sequence {
        return Err(TrustError::Rollback(format!(
            "sequence {} is lower than the stored {}",
            n.sequence, c.sequence
        )));
    }
    if n.sequence == c.sequence {
        return if cur.bytes == new.bytes {
            Ok(ApplyOutcome::Unchanged)
        } else {
            Err(TrustError::Conflict(format!(
                "a different state with the same sequence {}",
                n.sequence
            )))
        };
    }
    if n.issued_at < c.issued_at {
        return Err(TrustError::Rollback("issued_at went backwards".into()));
    }
    if let Some(r) = c.revoked.iter().find(|r| !n.revoked.contains(r)) {
        return Err(TrustError::Conflict(format!(
            "revocation of {r} would be undone"
        )));
    }
    Ok(ApplyOutcome::Advanced)
}

fn check_state_time(
    state: &VerifiedTrustState,
    wall: u64,
    high_water: u64,
) -> Result<(), TrustError> {
    if wall.max(high_water) >= state.claims.not_after {
        return Err(TrustError::Expired);
    }
    if state.claims.issued_at > wall.saturating_add(CLOCK_TOLERANCE_SECS) {
        return Err(TrustError::NotYetValid("state issued in the future".into()));
    }
    Ok(())
}

// ----------------------------------------------------------------- clock

/// Source of wall and monotonic time; injectable so clock faults are testable.
pub trait WallClock: Send + Sync {
    fn unix_now(&self) -> u64;
    fn monotonic(&self) -> Duration;
}

pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl WallClock for SystemClock {
    fn unix_now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }
}

// ----------------------------------------------------------------- store

/// Publisher trust for one acquisition, with time anchored before transfer.
pub struct AcquisitionTrust<'a> {
    store: &'a PublisherTrustStore,
    wall: u64,
    mono: Duration,
}

impl<'a> AcquisitionTrust<'a> {
    pub fn store(&self) -> &'a PublisherTrustStore {
        self.store
    }

    pub fn authorize(&self, key_id: &str) -> Result<AuthorizedPublisher, TrustError> {
        self.store.authorize_checked(key_id, Some(self))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    high_water: u64,
    /// Standard base64 of the canonical signed state bytes.
    state: String,
}

struct Loaded {
    state: VerifiedTrustState,
    high_water: u64,
}

/// Public, secret-free view for `trust-store-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustStatus {
    pub root_key_id: Option<String>,
    pub state: Option<StateSummary>,
    /// `ok`, `no-root`, `no-state`, `expired`, `clock-uncertain`, or `broken`.
    pub health: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateSummary {
    pub trust_set_id: String,
    pub sequence: u64,
    pub issued_at: u64,
    pub not_after: u64,
    pub digest: String,
    pub publishers: Vec<(String, u64, u64)>,
    pub revoked: Vec<String>,
}

/// A verified, durable state at the instant of the publication snapshot.
/// Only `canonical_bytes` belong in the delivery payload.
#[derive(Debug, PartialEq, Eq)]
pub struct TrustPublicationSnapshot {
    pub canonical_bytes: Vec<u8>,
    pub root_key_id: PublisherKeyId,
    pub trust_set_id: String,
    pub sequence: u64,
    pub not_after: u64,
    pub digest: String,
}

/// Decision and public identity of the state confirmed durable under the
/// synchronization writer lock. No broker-provided metadata is used.
#[derive(Debug, PartialEq, Eq)]
pub struct SynchronizationCommit {
    pub outcome: ApplyOutcome,
    pub root_key_id: PublisherKeyId,
    pub trust_set_id: String,
    pub sequence: u64,
    pub not_after: u64,
    pub digest: String,
}

static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(any(test, all(unix, feature = "test-util")))]
thread_local! {
    static INTERRUPT_STORAGE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static UNSUPPORTED_STORAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(unix)]
    static BEFORE_DELIVERY_FLOCK: std::cell::RefCell<Option<Arc<std::sync::Barrier>>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(unix)]
    static AFTER_DIRECTORY_SYNC: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    #[cfg(unix)]
    static AFTER_TEMP_SYNC: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Directory-backed managed publisher trust. Holds no secrets; every call
/// re-reads and re-verifies the files, so a change (including revocation)
/// takes effect without a restart.
pub struct PublisherTrustStore {
    storage: StoreStorage,
    clock: Arc<dyn WallClock>,
    base_wall: u64,
    base_mono: Duration,
}

enum StoreStorage {
    Platform(PathBuf),
    #[cfg(unix)]
    Publication(Box<publication::Source>),
    #[cfg(windows)]
    WindowsCli(Box<dyn WindowsCliTrustStorage>),
    #[cfg(windows)]
    WindowsDelivery(Box<windows_store::Store>),
}

/// Internal storage boundary for the isolated Windows native CLI installer.
/// Implementations must validate protected directory and file handles, and
/// serialize every store call with the same deployment lease. The generic
/// path-based store deliberately remains unsupported on Windows.
#[cfg(windows)]
pub trait WindowsCliTrustStorage: Send + Sync {
    fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, TrustError>;
    fn persist(&self, name: &str, bytes: &[u8], replace: bool) -> Result<(), TrustError>;
}

impl StoreStorage {
    #[cfg(any(unix, windows))]
    fn publication_only() -> TrustError {
        TrustError::Broken("publication source only supports publication snapshots".into())
    }

    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, TrustError> {
        match self {
            Self::Platform(dir) => read_private(&dir.join(name)),
            #[cfg(unix)]
            Self::Publication(_) => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsCli(store) => store.read(name, MAX_FILE_BYTES),
            #[cfg(windows)]
            Self::WindowsDelivery(store) if store.publication() => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsDelivery(store) => store
                .open_record(name)?
                .map(|mut file| read_private_bytes(&mut file))
                .transpose(),
        }
    }

    fn exists(&self, name: &str) -> Result<bool, TrustError> {
        match self {
            Self::Platform(dir) => Ok(dir.join(name).exists()),
            #[cfg(unix)]
            Self::Publication(_) => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsCli(_) => Ok(self.read(name)?.is_some()),
            #[cfg(windows)]
            Self::WindowsDelivery(store) if store.publication() => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsDelivery(store) => Ok(store.open_record(name)?.is_some()),
        }
    }

    fn lock(&self, provision: bool) -> Result<Option<std::fs::File>, TrustError> {
        match self {
            Self::Platform(dir) => {
                if provision {
                    ensure_private_dir(dir)?;
                }
                lock_directory(dir).map(Some)
            }
            #[cfg(unix)]
            Self::Publication(_) => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsCli(_) => Ok(None),
            #[cfg(windows)]
            Self::WindowsDelivery(store) if store.publication() => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsDelivery(store) => store.lock(provision).map(Some),
        }
    }

    fn persist(&self, name: &str, bytes: &[u8], replace: bool) -> Result<(), TrustError> {
        match self {
            Self::Platform(dir) if replace => write_atomic(&dir.join(name), bytes),
            Self::Platform(dir) => write_new(&dir.join(name), bytes),
            #[cfg(unix)]
            Self::Publication(_) => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsCli(store) => store.persist(name, bytes, replace),
            #[cfg(windows)]
            Self::WindowsDelivery(store) if store.publication() => Err(Self::publication_only()),
            #[cfg(windows)]
            Self::WindowsDelivery(store) => store.persist(name, bytes, replace, || Ok(())),
        }
    }
}

enum DeliveryDirectory<'a> {
    Legacy(&'a Path),
    #[cfg(unix)]
    Verified(&'a publication::Source),
    #[cfg(windows)]
    Windows(&'a windows_store::Store),
}

impl DeliveryDirectory<'_> {
    fn contains(&self, name: &str) -> Result<bool, TrustError> {
        match self {
            Self::Legacy(dir) => match std::fs::symlink_metadata(dir.join(name)) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(storage("stat", e)),
            },
            #[cfg(unix)]
            Self::Verified(source) => source.contains(name),
            #[cfg(windows)]
            Self::Windows(store) => Ok(store.open_record(name)?.is_some()),
        }
    }

    fn lock(&self) -> Result<std::fs::File, TrustError> {
        match self {
            Self::Legacy(dir) => lock_directory(dir),
            #[cfg(unix)]
            Self::Verified(source) => source.lock(),
            #[cfg(windows)]
            Self::Windows(store) => store.lock(false),
        }
    }

    fn open(&self, name: &str) -> Result<Option<std::fs::File>, TrustError> {
        match self {
            Self::Legacy(dir) => open_private(&dir.join(name)),
            #[cfg(unix)]
            Self::Verified(source) => source.open_record(name),
            #[cfg(windows)]
            Self::Windows(store) => store.open_record(name),
        }
    }

    fn persist(&self, state: &VerifiedTrustState, high_water: u64) -> Result<(), TrustError> {
        let bytes = PublisherTrustStore::record_bytes(state, high_water);
        match self {
            Self::Legacy(dir) => write_atomic(&dir.join(STATE_FILE), &bytes),
            #[cfg(unix)]
            Self::Verified(source) => source.replace_state(&bytes),
            #[cfg(windows)]
            Self::Windows(store) => store.persist(STATE_FILE, &bytes, true, || Ok(())),
        }
    }

    fn persist_successor(
        &self,
        state: &VerifiedTrustState,
        baseline: &VerifiedTrustState,
        high_water: u64,
        checked_now: impl Fn() -> Result<u64, TrustError>,
    ) -> Result<(), TrustError> {
        let mut expired_at = None;
        let mut check = || {
            let now = checked_now()?;
            let freshness = check_state_time(state, now, high_water);
            if freshness == Err(TrustError::Expired) {
                expired_at = Some(now);
            }
            freshness
        };
        let bytes = PublisherTrustStore::record_bytes(state, high_water);
        let result = match self {
            Self::Legacy(dir) => {
                let path = dir.join(STATE_FILE);
                write_atomic_checked(&path, &bytes, || {
                    sync_dir(&path)?;
                    check()
                })
            }
            #[cfg(unix)]
            Self::Verified(_) => return Err(StoreStorage::publication_only()),
            #[cfg(windows)]
            Self::Windows(store) => store.persist(STATE_FILE, &bytes, true, check),
        };
        if let Some(now) = expired_at {
            // The successor was never installed. Checkpoint the actual observation
            // on the baseline, even if both records expired during staging.
            self.persist(baseline, now)?;
        }
        result
    }

    fn sync_record(
        &self,
        file: &std::fs::File,
        state: &VerifiedTrustState,
        high_water: u64,
    ) -> Result<(), TrustError> {
        let sync_file = || file.sync_all().map_err(|e| storage("sync state file", e));
        #[cfg(not(windows))]
        let _ = (state, high_water);
        match self {
            Self::Legacy(dir) => sync_file().and_then(|()| sync_dir(&dir.join(STATE_FILE))),
            #[cfg(windows)]
            // The volume flush includes the data of the verified state file.
            Self::Windows(store) => {
                store.flush_state(file, &PublisherTrustStore::record_bytes(state, high_water))
            }
            #[cfg(unix)]
            Self::Verified(source) => sync_file().and_then(|()| source.sync_dir()),
        }
    }
}

impl PublisherTrustStore {
    pub fn open(dir: impl Into<PathBuf>, clock: Arc<dyn WallClock>) -> Self {
        Self::with_storage(StoreStorage::Platform(dir.into()), clock)
    }

    /// Open an existing, protected Unix source for the Backend mirror.
    /// The optional artifact authorization store must be separately verifiable.
    /// Neither directory may change identity during the lifetime of this store;
    /// an intentional replacement requires an explicit new open.
    #[cfg(unix)]
    pub fn open_for_publication(
        dir: PathBuf,
        artifact_dir: Option<PathBuf>,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, TrustError> {
        require_supported_storage()?;
        let source = publication::Source::open(dir, artifact_dir)?;
        Ok(Self::with_storage(
            StoreStorage::Publication(Box::new(source)),
            clock,
        ))
    }

    #[cfg(windows)]
    pub fn for_windows_cli(
        storage: Box<dyn WindowsCliTrustStorage>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self::with_storage(StoreStorage::WindowsCli(storage), clock)
    }

    /// Select the shared Windows delivery store for local administration,
    /// authorization or synchronization. `None` resolves the ProgramData known
    /// folder; only `provision_root` can create storage.
    #[cfg(windows)]
    pub fn open_windows_delivery(
        dir: Option<PathBuf>,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, TrustError> {
        Ok(Self::with_storage(
            StoreStorage::WindowsDelivery(Box::new(windows_store::Store::new(dir)?)),
            clock,
        ))
    }

    /// [`Self::open_windows_delivery`] for the long-lived Agent synchronizer.
    /// Once `stop` returns true, a writer-lock wait is abandoned and a commit
    /// that has not reached rename is not started or continued; both return
    /// `Storage`. A rename already performed is still flushed. Within this
    /// store instance, a visible record is volume-flushed again only when its
    /// NTFS file ID or verified content differs from the last flushed one.
    #[cfg(windows)]
    pub fn open_windows_delivery_with_stop(
        dir: PathBuf,
        clock: Arc<dyn WallClock>,
        stop: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, TrustError> {
        Ok(Self::with_storage(
            StoreStorage::WindowsDelivery(Box::new(
                windows_store::Store::new(Some(dir))?.with_stop(stop),
            )),
            clock,
        ))
    }

    /// Open an existing Windows delivery store as the Backend publication
    /// source. Nothing is created or repaired, and the store refuses every
    /// operation except [`Self::publication_snapshot_with_pin`]. The optional
    /// artifact authorization directory must exist; before the first
    /// snapshot, after each writer-lock acquisition and whenever the store is
    /// opened again, the delivery directory is proven separate from it and
    /// from the installer area by handle identity as well as by name. `stop`
    /// behaves as in [`Self::open_windows_delivery_with_stop`], including the
    /// rule that an unchanged record already flushed by this instance is not
    /// volume-flushed again.
    #[cfg(windows)]
    pub fn open_windows_publication(
        dir: PathBuf,
        artifact_dir: Option<PathBuf>,
        clock: Arc<dyn WallClock>,
        stop: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, TrustError> {
        Ok(Self::with_storage(
            StoreStorage::WindowsDelivery(Box::new(
                windows_store::Store::new(Some(dir))?
                    .with_stop(stop)
                    .for_publication(artifact_dir),
            )),
            clock,
        ))
    }

    /// Successful NTFS volume flushes performed by this Windows delivery
    /// store instance; zero for every other storage.
    #[cfg(windows)]
    pub fn delivery_volume_flushes(&self) -> u64 {
        match &self.storage {
            StoreStorage::WindowsDelivery(store) => store.volume_flushes(),
            _ => 0,
        }
    }

    fn with_storage(storage: StoreStorage, clock: Arc<dyn WallClock>) -> Self {
        let base_wall = clock.unix_now();
        let base_mono = clock.monotonic();
        Self {
            storage,
            clock,
            base_wall,
            base_mono,
        }
    }

    pub fn open_system(dir: impl Into<PathBuf>) -> Self {
        Self::open(dir, Arc::new(SystemClock::new()))
    }

    /// Wall time, or an error when it cannot be relied on.
    fn checked_now(&self, high_water: u64) -> Result<u64, TrustError> {
        self.checked_clock(high_water).map(|(wall, _, _)| wall)
    }

    /// Validated wall time, its store-open projection, and the monotonic sample.
    fn checked_clock(&self, high_water: u64) -> Result<(u64, u64, Duration), TrustError> {
        let wall = self.clock.unix_now();
        let mono = self.clock.monotonic();
        let elapsed = mono.saturating_sub(self.base_mono).as_secs();
        let expected = self.base_wall.saturating_add(elapsed);
        if wall.abs_diff(expected) > CLOCK_TOLERANCE_SECS {
            return Err(TrustError::ClockUncertain(
                "wall clock jumped relative to the monotonic clock".into(),
            ));
        }
        if wall.saturating_add(CLOCK_TOLERANCE_SECS) < high_water {
            return Err(TrustError::ClockUncertain(
                "wall clock is behind the persisted high-water mark".into(),
            ));
        }
        if wall == 0 {
            return Err(TrustError::ClockUncertain("wall clock unavailable".into()));
        }
        Ok((wall, expected, mono))
    }

    /// Administrator step: pin the trust root. Never replaces a different
    /// root; re-pinning the identical root succeeds.
    pub fn provision_root(&self, root_json: &[u8]) -> Result<TrustRoot, TrustError> {
        let root = TrustRoot::from_root_json(root_json)?;
        let _g = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _process_lock = self.storage.lock(true)?;
        if self.storage.exists(ROOT_FILE)? {
            let existing = self.load_root()?;
            return if existing == root {
                #[cfg(windows)]
                if let StoreStorage::WindowsDelivery(store) = &self.storage {
                    store.flush()?;
                }
                Ok(root)
            } else {
                Err(TrustError::RootAlreadyPinned)
            };
        }
        if self.storage.exists(STATE_FILE)? {
            return Err(TrustError::Broken(
                "a state exists without a pinned root; remove it explicitly first".into(),
            ));
        }
        self.storage
            .persist(ROOT_FILE, &root.to_root_json(), false)?;
        Ok(root)
    }

    pub fn load_root(&self) -> Result<TrustRoot, TrustError> {
        match self.storage.read(ROOT_FILE)? {
            None => Err(TrustError::NoRoot),
            Some(b) => Self::parse_pin(&b),
        }
    }

    fn parse_pin(bytes: &[u8]) -> Result<TrustRoot, TrustError> {
        TrustRoot::from_root_json(bytes)
            .map_err(|e| TrustError::Broken(format!("pinned root: {e}")))
    }

    fn load(&self, root: &TrustRoot) -> Result<Option<Loaded>, TrustError> {
        let Some(bytes) = self.storage.read(STATE_FILE)? else {
            return Ok(None);
        };
        Self::verify_record(&bytes, root).map(Some)
    }

    fn verify_record(bytes: &[u8], root: &TrustRoot) -> Result<Loaded, TrustError> {
        let broken = |e: &dyn std::fmt::Display| TrustError::Broken(format!("state record: {e}"));
        let rec: Record = serde_json::from_slice(bytes).map_err(|e| broken(&e))?;
        if rec.schema != RECORD_SCHEMA {
            return Err(broken(&"unsupported record schema"));
        }
        let state_bytes = STANDARD
            .decode(&rec.state)
            .map_err(|_| broken(&"state is not base64"))?;
        let state = verify_trust_state(&state_bytes, root).map_err(|e| broken(&e))?;
        Ok(Loaded {
            state,
            high_water: rec.high_water,
        })
    }

    fn record_bytes(state: &VerifiedTrustState, high_water: u64) -> Vec<u8> {
        let rec = Record {
            schema: RECORD_SCHEMA,
            high_water,
            state: STANDARD.encode(&state.bytes),
        };
        let mut out = serde_json::to_vec(&rec).expect("record serializes");
        out.push(b'\n');
        out
    }

    fn persist(&self, state: &VerifiedTrustState, high_water: u64) -> Result<(), TrustError> {
        self.storage
            .persist(STATE_FILE, &Self::record_bytes(state, high_water), true)
    }

    /// Verify (against the pinned root only) and persist a candidate state.
    /// Nothing is written unless every check passes.
    pub fn apply(&self, state_bytes: &[u8]) -> Result<ApplyOutcome, TrustError> {
        let _g = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // Preserve the unconfigured-store error without creating storage.
        self.load_root()?;
        let _process_lock = self.storage.lock(false)?;
        let root = self.load_root()?;
        let new = verify_trust_state(state_bytes, &root)?;
        let current = self.load(&root)?;
        let outcome = check_successor(current.as_ref().map(|l| &l.state), &new)?;
        if outcome == ApplyOutcome::Unchanged {
            return Ok(outcome);
        }
        let hw = current.as_ref().map_or(0, |l| l.high_water);
        let now = self.checked_now(hw)?;
        // Legacy CLI expiry uses wall time, not the persisted high-water mark.
        check_state_time(&new, now, 0)?;
        self.persist(&new, hw.max(now).max(new.claims.issued_at))?;
        Ok(outcome)
    }

    fn delivery_dir(&self, publication: bool) -> Result<DeliveryDirectory<'_>, TrustError> {
        #[cfg(windows)]
        if let StoreStorage::WindowsDelivery(store) = &self.storage {
            return match (publication, store.publication()) {
                (true, true) | (false, false) => Ok(DeliveryDirectory::Windows(store)),
                (true, false) => Err(unsupported_storage()),
                (false, true) => Err(StoreStorage::publication_only()),
            };
        }
        require_supported_storage()?;
        #[cfg(not(unix))]
        let _ = publication;
        match &self.storage {
            StoreStorage::Platform(dir) => Ok(DeliveryDirectory::Legacy(dir)),
            #[cfg(unix)]
            StoreStorage::Publication(source) if publication => {
                source.recheck()?;
                Ok(DeliveryDirectory::Verified(source))
            }
            #[cfg(unix)]
            StoreStorage::Publication(_) => Err(StoreStorage::publication_only()),
            #[cfg(windows)]
            StoreStorage::WindowsCli(_) | StoreStorage::WindowsDelivery(_) => {
                Err(unsupported_storage())
            }
        }
    }

    fn with_delivery_record<T>(
        dir: &DeliveryDirectory<'_>,
        use_record: impl FnOnce(TrustRoot, Loaded, std::fs::File) -> Result<T, TrustError>,
    ) -> Result<T, TrustError> {
        // A missing pin or baseline must not create even a lock file.
        for (name, missing) in [
            (ROOT_FILE, TrustError::NoRoot),
            (STATE_FILE, TrustError::NoState),
        ] {
            if !dir.contains(name)? {
                return Err(missing);
            }
        }
        #[cfg(all(test, unix))]
        if let Some(barrier) = BEFORE_DELIVERY_FLOCK.with(|hook| hook.take()) {
            barrier.wait();
        }
        // The per-directory flock also serializes separate opens in this
        // process. Do not hold the CLI/admission mutex across delivery I/O.
        let _process_lock = dir.lock()?;
        let (root, loaded, file) = Self::read_delivery_record(dir)?;
        use_record(root, loaded, file)
    }

    fn read_delivery_record(
        dir: &DeliveryDirectory<'_>,
    ) -> Result<(TrustRoot, Loaded, std::fs::File), TrustError> {
        let mut pin = dir.open(ROOT_FILE)?.ok_or(TrustError::NoRoot)?;
        let root = Self::parse_pin(&read_private_bytes(&mut pin)?)?;
        let mut file = dir.open(STATE_FILE)?.ok_or(TrustError::NoState)?;
        let loaded = Self::verify_record(&read_private_bytes(&mut file)?, &root)?;
        Ok((root, loaded, file))
    }

    fn check_delivery_time_after_sync(
        &self,
        dir: &DeliveryDirectory<'_>,
        state: &VerifiedTrustState,
        high_water: u64,
    ) -> Result<(), TrustError> {
        let now = self.checked_now(high_water)?;
        if now >= state.claims.not_after && high_water < state.claims.not_after {
            dir.persist(state, now)?;
        }
        check_state_time(state, now, high_water)
    }

    fn sync_visible_delivery_record(
        &self,
        file: std::fs::File,
        dir: &DeliveryDirectory<'_>,
        state: &VerifiedTrustState,
        high_water: u64,
    ) -> Result<(), TrustError> {
        // A visible record, including an expiry checkpoint, may be
        // left over from a rename whose directory sync failed.
        dir.sync_record(&file, state, high_water)?;
        drop(file);
        self.check_delivery_time_after_sync(dir, state, high_water)
    }

    /// Take a fresh snapshot for publication using a long-lived publication
    /// store (`open_for_publication` on Unix, `open_windows_publication` on
    /// Windows). The mirror must use a
    /// separate store from artifact publication: the mirror records expiry
    /// even when no artifact is being authorized. The writer lock is
    /// released before the caller can send the snapshot.
    pub fn publication_snapshot(&self) -> Result<TrustPublicationSnapshot, TrustError> {
        self.publication_snapshot_with_pin()
            .map(|(snapshot, _)| snapshot)
    }

    /// Take a durable publication snapshot and return the exact local pin
    /// used to verify it, from the same writer-lock scope.
    pub fn publication_snapshot_with_pin(
        &self,
    ) -> Result<(TrustPublicationSnapshot, TrustRoot), TrustError> {
        let dir = self.delivery_dir(true)?;
        Self::with_delivery_record(&dir, |root, loaded, file| {
            let Loaded { state, high_water } = loaded;
            let now = self.checked_now(high_water)?;
            let expired = match check_state_time(&state, now, high_water) {
                Ok(()) => false,
                Err(TrustError::Expired) => true,
                Err(e) => return Err(e),
            };
            if now.saturating_sub(high_water) >= HIGH_WATER_PERSIST_SECS
                || (expired && high_water < state.claims.not_after)
            {
                dir.persist(&state, now)?;
                self.check_delivery_time_after_sync(&dir, &state, now)?;
            } else {
                self.sync_visible_delivery_record(file, &dir, &state, high_water)?;
            }
            let digest = state.digest_hex();
            Ok((
                TrustPublicationSnapshot {
                    canonical_bytes: state.bytes,
                    root_key_id: root.key_id().clone(),
                    trust_set_id: state.claims.trust_set_id,
                    sequence: state.claims.sequence,
                    not_after: state.claims.not_after,
                    digest,
                },
                root,
            ))
        })
    }

    /// Check local eligibility before requesting broker data. This only reads
    /// the protected pin and signed baseline: no lock file, checkpoint or
    /// directory is created. Expiry alone does not invalidate a rollback
    /// floor. This observation is not authority to commit a later response.
    pub fn synchronization_ready(&self) -> Result<(), TrustError> {
        let dir = self.delivery_dir(false)?;
        let (_, loaded, _) = Self::read_delivery_record(&dir)?;
        // A Windows writer lock is provisioned with the pin and never
        // recreated, so a missing or unsafe one refuses the fetch as well.
        #[cfg(windows)]
        if let DeliveryDirectory::Windows(store) = &dir {
            store.check_lock()?;
        }
        let now = self.checked_now(loaded.high_water)?;
        match check_state_time(&loaded.state, now, loaded.high_water) {
            Ok(()) | Err(TrustError::Expired) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Apply a received state to a pre-provisioned delivery store. A valid but
    /// expired baseline still protects against rollback. On a storage error
    /// after rename the new value may be visible but is not confirmed durable.
    /// An identical value that is already expired without a checkpoint is
    /// rejected without writing one. Otherwise, identical retries sync the
    /// visible record without rewriting it and recheck the clock under the
    /// writer lock. An existing expiry checkpoint must be confirmed durable
    /// before returning `Expired`; sync failures return `Storage`. A successor
    /// is checked after staging syncs, immediately before rename. An expiry
    /// observed there is checkpointed on the still-current baseline. Rename
    /// installs a fresh decision; the final storage sync confirms durability,
    /// not continued freshness. The root pin is never replaced.
    pub fn apply_synchronized(
        &self,
        state_bytes: &[u8],
    ) -> Result<SynchronizationCommit, TrustError> {
        let dir = self.delivery_dir(false)?;
        if state_bytes.len() > MAX_DELIVERY_STATE_BYTES {
            return Err(TrustError::Malformed("delivery state too large".into()));
        }
        Self::with_delivery_record(&dir, |root, loaded, file| {
            let new = verify_trust_state(state_bytes, &root)?;
            let outcome = loaded.state.check_successor(&new)?;
            let now = self.checked_now(loaded.high_water)?;
            match check_state_time(&new, now, loaded.high_water) {
                Err(TrustError::Expired)
                    if outcome == ApplyOutcome::Unchanged
                        && loaded.high_water >= new.claims.not_after => {}
                result => result?,
            }
            match outcome {
                ApplyOutcome::Advanced => {
                    // The retained baseline read handle must not block NTFS replacement.
                    drop(file);
                    let high_water = loaded.high_water.max(now).max(new.claims.issued_at);
                    dir.persist_successor(&new, &loaded.state, high_water, || {
                        self.checked_now(high_water)
                    })?;
                    // Windows reports a successor only after reopening and
                    // reverifying the installed record under the same lock.
                    #[cfg(windows)]
                    if let DeliveryDirectory::Windows(_) = &dir {
                        let (_, installed, _) = Self::read_delivery_record(&dir)?;
                        if installed.state.bytes != new.bytes {
                            return Err(TrustError::Storage(
                                "installed delivery record does not read back as the successor"
                                    .into(),
                            ));
                        }
                    }
                }
                ApplyOutcome::Unchanged => {
                    self.sync_visible_delivery_record(
                        file,
                        &dir,
                        &loaded.state,
                        loaded.high_water,
                    )?;
                }
            }
            Ok(SynchronizationCommit {
                outcome,
                root_key_id: root.key_id().clone(),
                digest: new.digest_hex(),
                trust_set_id: new.claims.trust_set_id,
                sequence: new.claims.sequence,
                not_after: new.claims.not_after,
            })
        })
    }

    /// Is `key_id` (the claim of a manifest, not a trusted fact) authorised
    /// to publish right now? Fails closed on every uncertainty.
    pub fn authorize(&self, key_id: &str) -> Result<AuthorizedPublisher, TrustError> {
        self.authorize_checked(key_id, None)
    }

    /// Sample the clock before fetching. This does not read or write trust
    /// storage; authorization must still use the state current at handoff.
    pub fn begin_acquisition(&self) -> Result<AcquisitionTrust<'_>, TrustError> {
        let (wall, _, mono) = self.checked_clock(0)?;
        Ok(AcquisitionTrust {
            store: self,
            wall,
            mono,
        })
    }

    fn authorize_checked(
        &self,
        key_id: &str,
        acquisition: Option<&AcquisitionTrust<'_>>,
    ) -> Result<AuthorizedPublisher, TrustError> {
        let decide = |loaded: &Loaded, now, expected, mono: Duration| {
            let floor = if let Some(start) = acquisition {
                let elapsed = mono.checked_sub(start.mono).ok_or_else(|| {
                    TrustError::ClockUncertain(
                        "monotonic clock moved behind acquisition start".into(),
                    )
                })?;
                // The wall clock may already have drifted since the store
                // opened. Neither projection may be undone by a rewind.
                loaded
                    .high_water
                    .max(expected)
                    .max(start.wall.saturating_add(elapsed.as_secs()))
            } else {
                now
            };
            loaded.state.authorize_with_floor(key_id, now, floor)
        };
        let root = self.load_root()?;
        let loaded = self.load(&root)?.ok_or(TrustError::NoState)?;
        let (now, expected, mono) = self.checked_clock(loaded.high_water)?;
        if now >= loaded.high_water.saturating_add(HIGH_WATER_PERSIST_SECS) {
            let _g = WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let _process_lock = self.storage.lock(false)?;
            // Re-read under the lock so a concurrent apply is not clobbered.
            let again = self.load(&root)?.ok_or(TrustError::NoState)?;
            let (now, expected, mono) = self.checked_clock(again.high_water)?;
            if now > again.high_water {
                self.persist(&again.state, now).map_err(|e| {
                    TrustError::ClockUncertain(format!("high-water mark not persisted: {e}"))
                })?;
            }
            // A state applied while taking the lock may have revoked this key.
            return decide(&again, now, expected, mono);
        }
        decide(&loaded, now, expected, mono)
    }

    pub fn status(&self) -> TrustStatus {
        let root = match self.load_root() {
            Ok(r) => r,
            Err(TrustError::NoRoot) => {
                return TrustStatus {
                    root_key_id: None,
                    state: None,
                    health: "no-root".into(),
                };
            }
            Err(_) => {
                return TrustStatus {
                    root_key_id: None,
                    state: None,
                    health: "broken".into(),
                };
            }
        };
        let root_key_id = Some(root.key_id().as_str().to_owned());
        let loaded = match self.load(&root) {
            Ok(Some(l)) => l,
            Ok(None) => {
                return TrustStatus {
                    root_key_id,
                    state: None,
                    health: "no-state".into(),
                };
            }
            Err(_) => {
                return TrustStatus {
                    root_key_id,
                    state: None,
                    health: "broken".into(),
                };
            }
        };
        let c = loaded.state.claims();
        let summary = StateSummary {
            trust_set_id: c.trust_set_id.clone(),
            sequence: c.sequence,
            issued_at: c.issued_at,
            not_after: c.not_after,
            digest: loaded.state.digest_hex(),
            publishers: c
                .publishers
                .iter()
                .map(|p| {
                    (
                        p.key.key_id().as_str().to_owned(),
                        p.not_before,
                        p.not_after,
                    )
                })
                .collect(),
            revoked: c.revoked.clone(),
        };
        let health = match self.checked_now(loaded.high_water) {
            Err(_) => "clock-uncertain",
            Ok(now) if now.max(loaded.high_water) >= c.not_after => "expired",
            Ok(_) => "ok",
        };
        TrustStatus {
            root_key_id,
            state: Some(summary),
            health: health.into(),
        }
    }
}

// ------------------------------------------------------- private storage

// Linux POSIX ACL effective permissions are bounded by the group mode mask.
#[cfg(not(target_os = "macos"))]
fn no_extended_acl(_: &Path) -> Result<(), TrustError> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn no_extended_acl(path: &Path) -> Result<(), TrustError> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn acl_get_file(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
    }
    let name =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| storage("ACL path", e))?;
    // SAFETY: NUL-terminated path and platform ACL_TYPE_EXTENDED.
    let acl = unsafe { acl_get_file(name.as_ptr(), 0x100) };
    check_macos_acl(acl, || std::fs::symlink_metadata(path).is_ok())
}

#[cfg(target_os = "macos")]
fn check_macos_acl(
    acl: *mut libc::c_void,
    exists: impl FnOnce() -> bool,
) -> Result<(), TrustError> {
    unsafe extern "C" {
        fn acl_get_entry(
            acl: *mut libc::c_void,
            entry_id: libc::c_int,
            entry: *mut *mut libc::c_void,
        ) -> libc::c_int;
        fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    }
    if acl.is_null() {
        let error = std::io::Error::last_os_error();
        // Darwin filesec reports ENOENT when an existing inode has no ACL property.
        if error.raw_os_error() == Some(libc::ENOENT) && exists() {
            return Ok(());
        }
        return Err(storage("inspect ACL", error));
    }
    let mut entry = std::ptr::null_mut();
    // SAFETY: valid ACL, ACL_FIRST_ENTRY and writable entry pointer.
    let count = unsafe { acl_get_entry(acl, 0, &mut entry) };
    let entry_error = std::io::Error::last_os_error();
    // SAFETY: ACL returned by acl_get_file, no references survive.
    unsafe {
        acl_free(acl);
    }
    // macOS returns 0 for a found entry, -1 + EINVAL for no entry.
    if count == 0 {
        return Err(TrustError::Broken(
            "publisher trust storage must have no extended ACL".into(),
        ));
    }
    if entry_error.raw_os_error() != Some(libc::EINVAL) {
        return Err(TrustError::Broken(
            "cannot inspect publisher trust storage ACL".into(),
        ));
    }
    Ok(())
}

fn storage_checkpoint(stage: u8) -> Result<(), TrustError> {
    #[cfg(any(test, all(unix, feature = "test-util")))]
    if INTERRUPT_STORAGE.with(|c| c.get() == stage) {
        return Err(TrustError::Storage(format!(
            "simulated storage interruption at stage {stage}"
        )));
    }
    let _ = stage;
    Ok(())
}

fn check_private_metadata(md: &std::fs::Metadata, dir: bool) -> Result<(), TrustError> {
    if (dir && !md.is_dir()) || (!dir && !md.is_file()) {
        return Err(TrustError::Broken("wrong storage file type".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if md.uid() != uid || md.mode() & 0o077 != 0 || (!dir && md.nlink() != 1) {
            return Err(TrustError::Broken(
                "trust storage requires private, owned, singly linked files".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn check_absolute_dir(dir: &Path) -> Result<(), TrustError> {
    if !dir.is_absolute()
        || dir.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(TrustError::Broken(
            "trust directory must be absolute without relative components".into(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn check_ancestor_metadata(md: &std::fs::Metadata) -> Result<(), TrustError> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    // Sticky shared directories protect owned children against replacement.
    if !md.is_dir()
        || (md.uid() != 0 && md.uid() != uid)
        || (md.mode() & 0o022 != 0 && md.mode() & 0o1000 == 0)
    {
        return Err(TrustError::Broken("unsafe trust directory ancestor".into()));
    }
    Ok(())
}

fn check_trust_directory(dir: &Path) -> Result<(), TrustError> {
    check_private(dir, true)?;
    #[cfg(unix)]
    {
        check_absolute_dir(dir)?;
        for parent in dir.ancestors().skip(1) {
            let md = std::fs::symlink_metadata(parent).map_err(|e| storage("stat ancestor", e))?;
            if md.file_type().is_symlink() {
                return Err(TrustError::Broken(format!(
                    "trust directory ancestor {} is a symbolic link: configure the real path \
                     (on macOS /private/var/... rather than /var/...)",
                    parent.display()
                )));
            }
            no_extended_acl(parent)?;
            check_ancestor_metadata(&md)?;
        }
    }
    Ok(())
}

/// The descriptor owns the advisory lock until drop. Separate opens of the
/// same lock file contend even within one process. All Unix writers use it.
#[cfg(unix)]
fn lock_directory(dir: &Path) -> Result<std::fs::File, TrustError> {
    use std::os::unix::fs::OpenOptionsExt;
    check_trust_directory(dir)?;
    let path = dir.join("write.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| storage("open lock", e))?;
    check_private(&path, false)?;
    check_private_metadata(
        &file.metadata().map_err(|e| storage("fstat lock", e))?,
        false,
    )?;
    flock(file, libc::LOCK_EX)
}

#[cfg(all(unix, feature = "test-util"))]
pub fn hold_trust_store_lock_for_test(dir: &Path) -> Result<std::fs::File, TrustError> {
    lock_directory(dir)
}

/// Whether the effective token of this process is in the enabled built-in
/// Administrators group (an elevated administrator, or SYSTEM). Protected
/// delivery storage needs it to open the volume for flushing.
#[cfg(windows)]
pub fn windows_process_is_elevated() -> Result<bool, TrustError> {
    windows_store::elevated()
}

/// Windows: `Some("commit")` when a stop hook refused to start or continue a
/// commit or a new volume flush, `Some("lock_wait")` when it abandoned a
/// writer-lock wait, otherwise `None`.
#[cfg(windows)]
pub fn windows_stop_stage(error: &TrustError) -> Option<&'static str> {
    windows_store::stop_stage(error)
}

/// Hold the writer lock of an existing Windows delivery store until drop.
#[cfg(all(windows, feature = "test-util"))]
pub fn hold_trust_store_lock_for_test(dir: &Path) -> Result<std::fs::File, TrustError> {
    windows_store::Store::new(Some(dir.to_owned()))?.lock(false)
}

/// Fail directory sync on the calling thread for the duration of `operation`.
#[cfg(all(unix, feature = "test-util"))]
pub fn with_trust_directory_sync_failure_for_test<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore<'a>(&'a std::cell::Cell<u8>, u8);

    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    INTERRUPT_STORAGE.with(|checkpoint| {
        let _restore = Restore(checkpoint, checkpoint.replace(2));
        operation()
    })
}

#[cfg(unix)]
fn flock(file: std::fs::File, operation: libc::c_int) -> Result<std::fs::File, TrustError> {
    use std::os::fd::AsRawFd;
    // SAFETY: file owns a valid descriptor; closing it releases the lock.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
        return Err(storage(
            "lock trust directory",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn lock_directory(_: &Path) -> Result<std::fs::File, TrustError> {
    Err(unsupported_storage())
}

#[cfg(any(test, not(unix)))]
fn unsupported_storage() -> TrustError {
    TrustError::Broken(
        "publisher trust storage is unsupported on this platform: private ownership/ACLs, \
         interprocess locking and durable replacement are required"
            .into(),
    )
}

fn require_supported_storage() -> Result<(), TrustError> {
    #[cfg(test)]
    if UNSUPPORTED_STORAGE.with(|c| c.get()) {
        return Err(unsupported_storage());
    }
    #[cfg(not(unix))]
    {
        Err(unsupported_storage())
    }
    #[cfg(unix)]
    {
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), TrustError> {
    require_supported_storage()?;
    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(dir).map_err(|e| storage("create trust dir", e))?;
        }
        Err(e) => return Err(storage("stat trust dir", e)),
    }
    check_trust_directory(dir)
}

/// Reject unsupported storage, symlinks and group/world access.
fn check_private(path: &Path, dir: bool) -> Result<(), TrustError> {
    require_supported_storage()?;
    no_extended_acl(path)?;
    let md = std::fs::symlink_metadata(path).map_err(|e| storage("stat", e))?;
    if md.file_type().is_symlink() {
        return Err(TrustError::Broken(format!(
            "{} is a symbolic link",
            path.display()
        )));
    }
    check_private_metadata(&md, dir)?;
    Ok(())
}

/// `Ok(None)` when absent; open a private regular file for bounded reads.
fn open_private(path: &Path) -> Result<Option<std::fs::File>, TrustError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(storage("stat", e)),
    }
    if let Some(parent) = path.parent() {
        check_trust_directory(parent)?;
    }
    check_private(path, false)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|e| storage("open", e))?;
    check_private_metadata(&file.metadata().map_err(|e| storage("fstat", e))?, false)?;
    Ok(Some(file))
}

fn read_private_bytes(file: &mut std::fs::File) -> Result<Vec<u8>, TrustError> {
    let mut buf = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| storage("read", e))?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(TrustError::Broken("file too large".into()));
    }
    Ok(buf)
}

fn read_private(path: &Path) -> Result<Option<Vec<u8>>, TrustError> {
    open_private(path)?
        .map(|mut file| read_private_bytes(&mut file))
        .transpose()
}

fn temp_name(name: &str) -> Result<String, TrustError> {
    let mut r = [0u8; 8];
    getrandom::fill(&mut r).map_err(|e| storage("random", e))?;
    let suffix: String = r.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(".{name}.{suffix}.tmp"))
}

fn temp_path(path: &Path) -> Result<PathBuf, TrustError> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("x");
    Ok(path.with_file_name(temp_name(name)?))
}

fn write_tmp(tmp: &Path, bytes: &[u8]) -> Result<(), TrustError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(tmp).map_err(|e| storage("create temp file", e))?;
    f.write_all(bytes).and_then(|()| f.sync_all()).map_err(|e| {
        let _ = std::fs::remove_file(tmp);
        storage("write temp file", e)
    })
}

#[cfg(unix)]
fn sync_directory_with(sync: impl FnOnce() -> std::io::Result<()>) -> Result<(), TrustError> {
    storage_checkpoint(2)?;
    sync().map_err(|e| storage("sync directory", e))?;
    #[cfg(test)]
    if let Some(hook) = AFTER_DIRECTORY_SYNC.with(|hook| hook.take()) {
        hook();
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), TrustError> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        sync_directory_with(|| std::fs::File::open(parent)?.sync_all())?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// tmp → fsync → rename over `path` → fsync dir. Old or new, never partial.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), TrustError> {
    write_atomic_checked(path, bytes, || Ok(()))
}

fn write_atomic_checked(
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce() -> Result<(), TrustError>,
) -> Result<(), TrustError> {
    let tmp = temp_path(path)?;
    write_tmp(&tmp, bytes)?;
    storage_checkpoint(1)?;
    #[cfg(all(test, unix))]
    if let Some(hook) = AFTER_TEMP_SYNC.with(|hook| hook.take()) {
        hook();
    }
    let replaced = before_rename()
        .and_then(|()| std::fs::rename(&tmp, path).map_err(|e| storage("replace file", e)));
    if let Err(e) = replaced {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(path)
}

/// Create `path` only if it does not exist (hard-link of a synced temp file,
/// so a concurrent or earlier file is never overwritten).
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), TrustError> {
    let tmp = temp_path(path)?;
    write_tmp(&tmp, bytes)?;
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    linked.map_err(|e| storage("create file (refusing to overwrite)", e))?;
    sync_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const T0: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    struct TestClock {
        wall: AtomicU64,
        mono: AtomicU64,
    }
    impl TestClock {
        fn new(wall: u64) -> Arc<Self> {
            Arc::new(Self {
                wall: AtomicU64::new(wall),
                mono: AtomicU64::new(0),
            })
        }
        /// Real time passing: both clocks move.
        #[cfg(unix)]
        fn advance(&self, secs: u64) {
            self.wall.fetch_add(secs, Ordering::SeqCst);
            self.mono.fetch_add(secs, Ordering::SeqCst);
        }
        /// A clock fault: only the wall clock moves.
        #[cfg(unix)]
        fn set_wall(&self, wall: u64) {
            self.wall.store(wall, Ordering::SeqCst);
        }
    }
    impl WallClock for TestClock {
        fn unix_now(&self) -> u64 {
            self.wall.load(Ordering::SeqCst)
        }
        fn monotonic(&self) -> Duration {
            Duration::from_secs(self.mono.load(Ordering::SeqCst))
        }
    }

    fn random_key() -> PublisherSigningKey {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        PublisherSigningKey::from_seed(seed)
    }

    fn entry(k: &PublisherSigningKey, nb: u64, na: u64) -> PublisherEntry {
        PublisherEntry::new(k.trusted_key(), nb, na).unwrap()
    }

    fn sorted(mut v: Vec<PublisherEntry>) -> Vec<PublisherEntry> {
        v.sort_by(|a, b| a.key.key_id().as_str().cmp(b.key.key_id().as_str()));
        v
    }

    fn claims(
        seq: u64,
        issued: u64,
        pubs: Vec<PublisherEntry>,
        revoked: &[&PublisherSigningKey],
    ) -> TrustStateClaims {
        let mut r: Vec<String> = revoked
            .iter()
            .map(|k| k.trusted_key().key_id().as_str().to_owned())
            .collect();
        r.sort();
        TrustStateClaims::new(
            "fleet".into(),
            seq,
            issued,
            issued + 30 * DAY,
            sorted(pubs),
            r,
        )
        .unwrap()
    }

    struct Env {
        _dir: tempfile::TempDir,
        path: PathBuf,
        clock: Arc<TestClock>,
        root: PublisherSigningKey,
    }

    impl Env {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().canonicalize().unwrap().join("package-trust");
            Self {
                _dir: dir,
                path,
                clock: TestClock::new(T0),
                root: random_key(),
            }
        }
        fn store(&self) -> PublisherTrustStore {
            PublisherTrustStore::open(&self.path, self.clock.clone())
        }
        #[cfg(unix)]
        fn provisioned(&self) -> PublisherTrustStore {
            let s = self.store();
            s.provision_root(&TrustRoot::from_signing_key(&self.root).to_root_json())
                .unwrap();
            s
        }
        #[cfg(unix)]
        fn mirror(&self, artifact_dir: Option<PathBuf>) -> PublisherTrustStore {
            PublisherTrustStore::open_for_publication(
                self.path.clone(),
                artifact_dir,
                self.clock.clone(),
            )
            .unwrap()
        }
        fn sign(&self, c: &TrustStateClaims) -> Vec<u8> {
            sign_trust_state(c, &self.root)
        }
    }

    fn kid(k: &PublisherSigningKey) -> String {
        k.trusted_key().key_id().as_str().to_owned()
    }

    #[test]
    fn verified_state_authorization_boundaries_without_storage() {
        let signer = PublisherSigningKey::from_seed([1; 32]);
        let root = TrustRoot::from_signing_key(&signer);
        let active = PublisherSigningKey::from_seed([2; 32]);
        let revoked = PublisherSigningKey::from_seed([3; 32]);
        let c = claims(1, T0, vec![entry(&active, T0 - DAY, T0 + DAY)], &[&revoked]);
        let state = verify_trust_state(&sign_trust_state(&c, &signer), &root).unwrap();
        let id = kid(&active);
        assert!(matches!(
            state.authorize(&id, T0 - CLOCK_TOLERANCE_SECS - 1),
            Err(TrustError::NotYetValid(_))
        ));
        assert_eq!(
            state
                .authorize(&id, T0 - CLOCK_TOLERANCE_SECS)
                .unwrap()
                .key(),
            &active.trusted_key()
        );
        state.authorize(&id, T0 + DAY - 1).unwrap();
        assert_eq!(
            state.authorize(&id, T0 + DAY).unwrap_err(),
            TrustError::PublisherOutsideWindow
        );
        assert_eq!(
            state.authorize(&id, T0 + 30 * DAY).unwrap_err(),
            TrustError::Expired
        );
        let unknown = PublisherSigningKey::from_seed([4; 32]);
        assert_eq!(
            state.authorize(&kid(&unknown), T0).unwrap_err(),
            TrustError::UnknownPublisher
        );
        assert_eq!(
            state.authorize(&kid(&revoked), T0).unwrap_err(),
            TrustError::PublisherRevoked
        );
        let c = claims(2, T0, vec![entry(&active, T0 + DAY, T0 + 31 * DAY)], &[]);
        let state = verify_trust_state(&sign_trust_state(&c, &signer), &root).unwrap();
        assert_eq!(
            state.authorize(&id, T0 + DAY - 1).unwrap_err(),
            TrustError::PublisherOutsideWindow
        );
        state.authorize(&id, T0 + DAY).unwrap();
        state.authorize(&id, T0 + 30 * DAY - 1).unwrap();
        assert_eq!(
            state.authorize(&id, T0 + 30 * DAY).unwrap_err(),
            TrustError::Expired
        );
    }

    #[test]
    fn acquisition_floor_never_revives_an_expired_key_or_activates_a_future_one() {
        let signer = PublisherSigningKey::from_seed([1; 32]);
        let publisher = PublisherSigningKey::from_seed([2; 32]);
        let c = claims(1, T0, vec![entry(&publisher, T0 + 1, T0 + DAY)], &[]);
        let state = verify_trust_state(
            &sign_trust_state(&c, &signer),
            &TrustRoot::from_signing_key(&signer),
        )
        .unwrap();
        let id = kid(&publisher);
        for (wall, floor) in [(T0 + DAY - 1, T0 + DAY), (T0, T0 + 1)] {
            assert_eq!(
                state.authorize_with_floor(&id, wall, floor).unwrap_err(),
                TrustError::PublisherOutsideWindow
            );
        }
    }

    #[test]
    fn malformed_and_invalid_state_signatures_without_storage() {
        let signer = PublisherSigningKey::from_seed([1; 32]);
        let root = TrustRoot::from_signing_key(&signer);
        let c = claims(1, T0, vec![], &[]);
        let good = String::from_utf8(sign_trust_state(&c, &signer)).unwrap();
        let wire: WireState = serde_json::from_str(&good).unwrap();
        for bad in [
            String::new(),
            "not base64!".to_owned(),
            wire.signature.trim_end_matches('=').to_owned(),
            STANDARD.encode([0u8; 63]),
            STANDARD.encode([0u8; 65]),
        ] {
            let bytes = good.replace(&wire.signature, &bad);
            assert!(matches!(
                verify_trust_state(bytes.as_bytes(), &root),
                Err(TrustError::Invalid(_))
            ));
        }
        let bytes = canonical_bytes(&c, &kid(&signer), &[0; 64]);
        assert_eq!(
            verify_trust_state(&bytes, &root).unwrap_err(),
            TrustError::SignatureInvalid
        );
        let other = claims(2, T0, vec![], &[]);
        let other_wire: WireState =
            serde_json::from_slice(&sign_trust_state(&other, &signer)).unwrap();
        let bytes = good.replace(&wire.signature, &other_wire.signature);
        assert_eq!(
            verify_trust_state(bytes.as_bytes(), &root).unwrap_err(),
            TrustError::SignatureInvalid
        );
    }

    #[test]
    fn unsupported_storage_refuses_provision_reads_updates_and_locks() {
        let env = Env::new();
        let store = env.store();
        UNSUPPORTED_STORAGE.with(|c| c.set(true));
        let root = TrustRoot::from_signing_key(&env.root).to_root_json();
        let state = env.sign(&claims(1, T0, vec![], &[]));
        let expected = unsupported_storage();
        assert_eq!(store.provision_root(&root).unwrap_err(), expected);
        assert_eq!(store.synchronization_ready().unwrap_err(), expected);
        assert_eq!(store.publication_snapshot().unwrap_err(), expected);
        assert_eq!(store.apply_synchronized(&state).unwrap_err(), expected);
        assert!(!env.path.exists(), "refusal must not create storage");
        // Even an externally created store with a valid root cannot be trusted.
        std::fs::create_dir(&env.path).unwrap();
        std::fs::write(env.path.join(ROOT_FILE), &root).unwrap();
        std::fs::write(env.path.join(STATE_FILE), &state).unwrap();
        assert_eq!(store.load_root().unwrap_err(), expected);
        assert_eq!(store.apply(&state).unwrap_err(), expected);
        assert_eq!(store.synchronization_ready().unwrap_err(), expected);
        assert_eq!(store.publication_snapshot().unwrap_err(), expected);
        assert_eq!(store.apply_synchronized(&state).unwrap_err(), expected);
        assert_eq!(store.authorize(&kid(&random_key())).unwrap_err(), expected);
        assert_eq!(store.status().health, "broken");
        assert_eq!(lock_directory(&env.path).unwrap_err(), expected);
        assert_eq!(std::fs::read(env.path.join(ROOT_FILE)).unwrap(), root);
        assert_eq!(std::fs::read(env.path.join(STATE_FILE)).unwrap(), state);
        assert_eq!(std::fs::read_dir(&env.path).unwrap().count(), 2);
        UNSUPPORTED_STORAGE.with(|c| c.set(false));
    }

    #[test]
    fn unpinned_store_refuses_everything_and_never_learns_a_root() {
        let env = Env::new();
        let s = env.store();
        let p = random_key();
        let state = env.sign(&claims(1, T0, vec![entry(&p, T0 - DAY, T0 + DAY)], &[]));
        assert_eq!(s.apply(&state).unwrap_err(), TrustError::NoRoot);
        #[cfg(unix)]
        {
            assert_eq!(s.synchronization_ready(), Err(TrustError::NoRoot));
            assert_eq!(s.publication_snapshot().unwrap_err(), TrustError::NoRoot);
            assert_eq!(
                s.apply_synchronized(&state).unwrap_err(),
                TrustError::NoRoot
            );
            assert!(!env.path.exists());
        }
        assert_eq!(s.authorize(&kid(&p)).unwrap_err(), TrustError::NoRoot);
        assert_eq!(s.status().health, "no-root");
        assert!(!env.path.join(ROOT_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn provisioned_root_without_state_fails_closed_for_authorize() {
        let env = Env::new();
        let s = env.provisioned();
        assert_eq!(
            s.authorize(&kid(&random_key())).unwrap_err(),
            TrustError::NoState
        );
        assert_eq!(s.status().health, "no-state");
    }

    #[cfg(unix)]
    #[test]
    fn synchronization_ready_reads_an_expired_floor_without_checkpoint_or_lock_creation() {
        use std::os::unix::fs::MetadataExt;

        let env = Env::new();
        let s = env.provisioned();
        s.apply(&env.sign(&claims(1, T0, vec![], &[]))).unwrap();
        let lock = env.path.join("write.lock");
        std::fs::remove_file(&lock).unwrap();
        let record = env.path.join(STATE_FILE);
        let bytes = std::fs::read(&record).unwrap();
        let inode = std::fs::metadata(&record).unwrap().ino();
        env.clock.advance(30 * DAY);
        s.synchronization_ready().unwrap();
        // The probe is not an authorization or durability checkpoint.
        assert_eq!(std::fs::read(&record).unwrap(), bytes);
        assert_eq!(std::fs::metadata(&record).unwrap().ino(), inode);
        assert!(!lock.exists());

        // A well-formed pin that no longer authenticates the local floor is
        // not enough to start a fetch, even when the record itself parses.
        let foreign = TrustRoot::from_signing_key(&random_key());
        std::fs::write(env.path.join(ROOT_FILE), foreign.to_root_json()).unwrap();
        assert!(matches!(
            s.synchronization_ready(),
            Err(TrustError::Broken(_))
        ));
        assert!(!lock.exists());
    }

    #[cfg(unix)]
    #[test]
    fn delivery_requires_a_baseline_but_legacy_apply_can_install_it() {
        let env = Env::new();
        let s = env.provisioned();
        let pin = std::fs::read(env.path.join(ROOT_FILE)).unwrap();
        let lock = env.path.join("write.lock");
        std::fs::remove_file(&lock).unwrap();
        let baseline = env.sign(&claims(1, T0, vec![], &[]));
        assert_eq!(s.synchronization_ready(), Err(TrustError::NoState));
        assert_eq!(s.publication_snapshot().unwrap_err(), TrustError::NoState);
        assert_eq!(
            env.mirror(None)
                .publication_snapshot_with_pin()
                .unwrap_err(),
            TrustError::NoState
        );
        assert_eq!(
            s.apply_synchronized(&baseline).unwrap_err(),
            TrustError::NoState
        );
        assert!(!env.path.join(STATE_FILE).exists());
        assert!(!lock.exists());
        assert_eq!(std::fs::read(env.path.join(ROOT_FILE)).unwrap(), pin);
        assert_eq!(
            s.apply(baseline.strip_suffix(b"\n").unwrap()).unwrap(),
            ApplyOutcome::Advanced
        );
        let snapshot = s.publication_snapshot().unwrap();
        let root = TrustRoot::from_signing_key(&env.root);
        assert_eq!(snapshot.root_key_id, *root.key_id());
        assert_eq!(snapshot.trust_set_id, "fleet");
        assert_eq!(snapshot.sequence, 1);
        assert_eq!(snapshot.not_after, T0 + 30 * DAY);
        assert_eq!(
            snapshot.digest,
            verify_trust_state(&baseline, &root).unwrap().digest_hex()
        );
        assert_eq!(snapshot.canonical_bytes, baseline);
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_rejects_aliases_before_creating_a_lock() {
        let env = Env::new();
        env.provisioned()
            .apply(&env.sign(&claims(1, T0, vec![], &[])))
            .unwrap();
        let lock = env.path.join("write.lock");
        std::fs::remove_file(&lock).unwrap();

        let symlink = env.path.with_file_name("artifact-alias");
        std::os::unix::fs::symlink(&env.path, &symlink).unwrap();
        let missing = env.path.with_file_name("missing-artifact");
        for alias in [env.path.clone(), env.path.join("."), symlink, missing] {
            assert!(
                PublisherTrustStore::open_for_publication(
                    env.path.clone(),
                    Some(alias),
                    env.clock.clone(),
                )
                .is_err()
            );
            assert!(
                !lock.exists(),
                "unverified separation must not create a lock"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_requires_explicit_reopen_after_replacement() {
        let env = Env::new();
        let admin = env.provisioned();
        admin.apply(&env.sign(&claims(1, T0, vec![], &[]))).unwrap();
        let mirror = env.mirror(None);

        let original = env.path.with_file_name("original");
        std::fs::rename(&env.path, &original).unwrap();
        let successor = env.sign(&claims(2, T0, vec![], &[]));
        env.provisioned().apply(&successor).unwrap();
        for dir in [&original, &env.path] {
            std::fs::remove_file(dir.join("write.lock")).unwrap();
        }

        assert!(matches!(
            mirror.publication_snapshot_with_pin(),
            Err(TrustError::Broken(_))
        ));
        for dir in [&original, &env.path] {
            assert!(!dir.join("write.lock").exists());
        }
        let (snapshot, _) = env.mirror(None).publication_snapshot_with_pin().unwrap();
        assert_eq!(snapshot.canonical_bytes, successor);
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_rechecks_artifact_identity_before_creating_a_lock() {
        let env = Env::new();
        env.provisioned()
            .apply(&env.sign(&claims(1, T0, vec![], &[])))
            .unwrap();
        let artifact = Env::new();
        artifact.provisioned();
        let mirror = env.mirror(Some(artifact.path.clone()));
        let lock = env.path.join("write.lock");
        std::fs::remove_file(&lock).unwrap();

        let previous = artifact.path.with_file_name("old-artifact");
        std::fs::rename(&artifact.path, &previous).unwrap();
        artifact.provisioned();
        assert!(matches!(
            mirror.publication_snapshot_with_pin(),
            Err(TrustError::Broken(_))
        ));
        assert!(!lock.exists());
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_rechecks_artifact_after_acquiring_flock() {
        for alias in [false, true] {
            let delivery = Env::new();
            let artifact = Env::new();
            let state = |env: &Env| {
                env.sign(
                    &TrustStateClaims::new("fleet".into(), 1, T0, T0 + 1, vec![], vec![]).unwrap(),
                )
            };
            for env in [&delivery, &artifact] {
                env.provisioned().apply(&state(env)).unwrap();
            }
            let delivery_state = delivery.path.join(STATE_FILE);
            let delivery_before = std::fs::read(&delivery_state).unwrap();
            let artifact_before = std::fs::read(artifact.path.join(STATE_FILE)).unwrap();
            let previous = artifact.path.with_file_name("old-artifact");
            let mirror = delivery.mirror(Some(artifact.path.clone()));
            delivery.clock.advance(1);

            let dir = mirror.delivery_dir(true).unwrap();
            std::fs::rename(&artifact.path, &previous).unwrap();
            if alias {
                std::os::unix::fs::symlink(&delivery.path, &artifact.path).unwrap();
                assert_eq!(artifact.path.canonicalize().unwrap(), delivery.path);
            }

            let result: Result<(), _> =
                PublisherTrustStore::with_delivery_record(&dir, |_, _, _| {
                    panic!("separation must be rechecked before using the local record");
                });
            assert!(
                matches!(result, Err(TrustError::Storage(_))),
                "artifact path changed before locking (alias={alias}): {result:?}"
            );
            assert_eq!(std::fs::read(delivery_state).unwrap(), delivery_before);
            assert_eq!(
                std::fs::read(previous.join(STATE_FILE)).unwrap(),
                artifact_before
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_checkpoints_expiry_without_mutating_artifact_storage() {
        let env = Env::new();
        let artifact = env.path.with_file_name("artifact");
        let expiry = T0 + HIGH_WATER_PERSIST_SECS / 2;
        let state = env
            .sign(&TrustStateClaims::new("fleet".into(), 1, T0, expiry, vec![], vec![]).unwrap());
        env.provisioned().apply(&state).unwrap();
        let artifact_store = PublisherTrustStore::open(&artifact, env.clock.clone());
        artifact_store
            .provision_root(&TrustRoot::from_signing_key(&env.root).to_root_json())
            .unwrap();
        artifact_store.apply(&state).unwrap();
        let artifact_record = std::fs::read(artifact.join(STATE_FILE)).unwrap();
        let mirror = env.mirror(Some(artifact.clone()));

        env.clock.advance(expiry - T0);
        assert_eq!(
            mirror.publication_snapshot_with_pin().unwrap_err(),
            TrustError::Expired
        );
        assert_eq!(
            std::fs::read(artifact.join(STATE_FILE)).unwrap(),
            artifact_record
        );
        let record: Record =
            serde_json::from_slice(&std::fs::read(env.path.join(STATE_FILE)).unwrap()).unwrap();
        assert_eq!(record.high_water, expiry);
        assert_eq!(STANDARD.decode(record.state).unwrap(), state);
        env.clock.set_wall(expiry - 1);
        assert_eq!(
            env.mirror(Some(artifact))
                .publication_snapshot_with_pin()
                .unwrap_err(),
            TrustError::Expired
        );
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_checkpoint_stays_on_verified_descriptor_during_path_change() {
        let env = Env::new();
        let state = env
            .sign(&TrustStateClaims::new("fleet".into(), 1, T0, T0 + 1, vec![], vec![]).unwrap());
        env.provisioned().apply(&state).unwrap();
        let replacement = env.path.with_file_name("replacement");
        let replacement_store = PublisherTrustStore::open(&replacement, env.clock.clone());
        replacement_store
            .provision_root(&TrustRoot::from_signing_key(&env.root).to_root_json())
            .unwrap();
        replacement_store.apply(&state).unwrap();
        let replacement_record = std::fs::read(replacement.join(STATE_FILE)).unwrap();
        let mirror = env.mirror(None);
        let clock = env.clock.clone();
        let path = env.path.clone();
        let original = env.path.with_file_name("old-source");
        let original_path = original.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || {
                std::fs::rename(&path, original_path).unwrap();
                std::fs::rename(replacement, path).unwrap();
                clock.advance(1);
            })));
        });

        assert_eq!(
            mirror.publication_snapshot_with_pin().unwrap_err(),
            TrustError::Expired
        );
        assert_eq!(
            std::fs::read(env.path.join(STATE_FILE)).unwrap(),
            replacement_record
        );
        let checkpoint: Record =
            serde_json::from_slice(&std::fs::read(original.join(STATE_FILE)).unwrap()).unwrap();
        assert_eq!(checkpoint.high_water, T0 + 1);
        assert!(mirror.publication_snapshot_with_pin().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn publication_source_requires_durability_before_returning_snapshot_and_pin() {
        let env = Env::new();
        let admin = env.provisioned();
        let baseline = env.sign(&claims(1, T0, vec![], &[]));
        admin.apply(&baseline).unwrap();
        let mirror = env.mirror(None);
        let successor = env.sign(&claims(2, T0, vec![], &[]));
        INTERRUPT_STORAGE.with(|c| c.set(2));
        let apply = admin.apply(&successor);
        let snapshot = mirror.publication_snapshot_with_pin();
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert!(matches!(apply, Err(TrustError::Storage(_))));
        assert!(matches!(snapshot, Err(TrustError::Storage(_))));

        let (snapshot, pin) = mirror.publication_snapshot_with_pin().unwrap();
        assert_eq!(pin, TrustRoot::from_signing_key(&env.root));
        let current = verify_trust_state(&snapshot.canonical_bytes, &pin).unwrap();
        let old = verify_trust_state(&baseline, &pin).unwrap();
        assert_eq!(current.canonical_bytes(), successor);
        assert_eq!(old.check_successor(&current), Ok(ApplyOutcome::Advanced));
        assert!(matches!(
            current.check_successor(&old),
            Err(TrustError::Rollback(_))
        ));
        assert_eq!(snapshot.digest, current.digest_hex());
    }

    #[cfg(unix)]
    #[test]
    fn delivery_reports_an_unusable_store_path_as_a_storage_error() {
        let env = Env::new();
        let s = env.provisioned();
        let baseline = env.sign(&claims(1, T0, vec![], &[]));
        s.apply(&baseline).unwrap();

        // A regular file in the directory path is ENOTDIR, not a missing pin.
        let state_path = env.path.join(STATE_FILE);
        let wrong_path = PublisherTrustStore::open(&state_path, env.clock.clone());
        assert!(matches!(
            wrong_path.publication_snapshot(),
            Err(TrustError::Storage(_))
        ));
        assert!(matches!(
            wrong_path.apply_synchronized(&baseline),
            Err(TrustError::Storage(_))
        ));
        assert_eq!(s.publication_snapshot().unwrap().canonical_bytes, baseline);
    }

    #[cfg(unix)]
    fn race_delivery<T: Send>(
        env: &Env,
        delivery: impl FnOnce(PublisherTrustStore) -> T + Send,
        local_change: impl FnOnce(),
    ) -> T {
        let process_lock = lock_directory(&env.path).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let store = env.store();
        std::thread::scope(|scope| {
            let ready = barrier.clone();
            let handle = scope.spawn(move || {
                BEFORE_DELIVERY_FLOCK.with(|hook| hook.replace(Some(ready)));
                delivery(store)
            });
            barrier.wait();
            // Model a CLI in another process: it holds the flock but not
            // this process's WRITE_LOCK, and uses the same atomic record write.
            local_change();
            drop(process_lock);
            handle.join().unwrap()
        })
    }

    #[cfg(unix)]
    #[test]
    fn delivery_uses_the_local_winner_and_never_recreates_a_disappeared_baseline() {
        let env = Env::new();
        let s = env.provisioned();
        let root = s.load_root().unwrap();
        let signed = |seq| env.sign(&claims(seq, T0, vec![], &[]));
        let advance = |seq| {
            let new = verify_trust_state(&signed(seq), &root).unwrap();
            s.persist(&new, T0).unwrap();
        };
        s.apply(&signed(1)).unwrap();
        let snapshot = race_delivery(&env, |s| s.publication_snapshot(), || advance(2)).unwrap();
        assert_eq!(snapshot.canonical_bytes, signed(2));

        let candidate = signed(3);
        assert!(matches!(
            race_delivery(&env, |s| s.apply_synchronized(&candidate), || advance(4)),
            Err(TrustError::Rollback(_))
        ));
        assert_eq!(s.publication_snapshot().unwrap().canonical_bytes, signed(4));

        let candidate = signed(5);
        let path = env.path.join(STATE_FILE);
        assert_eq!(
            race_delivery(
                &env,
                |s| s.apply_synchronized(&candidate),
                || std::fs::remove_file(&path).unwrap(),
            )
            .unwrap_err(),
            TrustError::NoState
        );
        assert!(!path.exists());
        assert_eq!(s.load_root().unwrap(), root);
    }

    #[cfg(unix)]
    #[test]
    fn blocked_mirror_does_not_block_admission_checkpoint_on_a_separate_store() {
        let mirror = Env::new();
        mirror
            .provisioned()
            .apply(&mirror.sign(&claims(1, T0, vec![], &[])))
            .unwrap();

        let api = Env::new();
        let admission = api.provisioned();
        let publisher = random_key();
        admission
            .apply(&api.sign(&claims(1, T0, vec![entry(&publisher, T0, T0 + DAY)], &[])))
            .unwrap();
        api.clock.advance(HIGH_WATER_PERSIST_SECS);

        let (tx, rx) = std::sync::mpsc::channel();
        let mut result = None;
        std::thread::scope(|scope| {
            race_delivery(
                &mirror,
                |store| store.publication_snapshot(),
                || {
                    scope.spawn(move || {
                        tx.send(admission.authorize(&kid(&publisher))).unwrap();
                    });
                    result = Some(rx.recv_timeout(Duration::from_secs(5)));
                },
            )
            .unwrap();
        });
        // The receive must have finished before releasing the mirror flock.
        assert_eq!(result.unwrap().unwrap().unwrap().trust_sequence(), 1);
        let bytes = std::fs::read(api.path.join(STATE_FILE)).unwrap();
        let saved: Record = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(saved.high_water, T0 + HIGH_WATER_PERSIST_SECS);
    }

    #[cfg(unix)]
    #[test]
    fn synchronization_rejects_invalid_input_and_can_replace_an_expired_baseline() {
        let env = Env::new();
        let s = env.provisioned();
        let revoked = random_key();
        let baseline = env.sign(&claims(1, T0, vec![], &[&revoked]));
        s.apply(&baseline).unwrap();
        env.clock.advance(30 * DAY);
        let now = env.clock.unix_now();
        let state_path = env.path.join(STATE_FILE);
        let record = std::fs::read(&state_path).unwrap();
        let pin_path = env.path.join(ROOT_FILE);
        let pin = std::fs::read(&pin_path).unwrap();
        let successor = claims(2, now, vec![], &[&revoked]);
        let forged = sign_trust_state(&successor, &random_key());
        let unrevoke = env.sign(&claims(2, now, vec![], &[]));
        let future = env.sign(&claims(
            2,
            now + CLOCK_TOLERANCE_SECS + 1,
            vec![],
            &[&revoked],
        ));
        assert!(matches!(
            s.apply_synchronized(b""),
            Err(TrustError::Malformed(_))
        ));
        assert_eq!(
            s.apply_synchronized(&vec![b' '; MAX_DELIVERY_STATE_BYTES + 1])
                .unwrap_err(),
            TrustError::Malformed("delivery state too large".into())
        );
        assert_eq!(
            s.apply_synchronized(&forged).unwrap_err(),
            TrustError::RootMismatch
        );
        assert!(matches!(
            s.apply_synchronized(&unrevoke),
            Err(TrustError::Conflict(_))
        ));
        assert!(matches!(
            s.apply_synchronized(&future),
            Err(TrustError::NotYetValid(_))
        ));
        INTERRUPT_STORAGE.with(|c| c.set(2));
        let retry = s.apply_synchronized(&baseline);
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert_eq!(retry.unwrap_err(), TrustError::Expired);
        assert_eq!(std::fs::read(&state_path).unwrap(), record);
        assert_eq!(std::fs::read(&pin_path).unwrap(), pin);

        let successor = env.sign(&successor);
        let commit = s.apply_synchronized(&successor).unwrap();
        let root = TrustRoot::from_signing_key(&env.root);
        assert_eq!(commit.outcome, ApplyOutcome::Advanced);
        assert_eq!(commit.root_key_id, *root.key_id());
        assert_eq!(commit.trust_set_id, "fleet");
        assert_eq!(commit.sequence, 2);
        assert_eq!(commit.not_after, now + 30 * DAY);
        assert_eq!(
            commit.digest,
            verify_trust_state(&successor, &root).unwrap().digest_hex()
        );
        assert_eq!(s.publication_snapshot().unwrap().canonical_bytes, successor);
        assert_eq!(std::fs::read(pin_path).unwrap(), pin);
    }

    #[cfg(unix)]
    #[test]
    fn delivery_reconciles_a_visible_but_unconfirmed_rename_after_restart() {
        use std::os::unix::fs::MetadataExt;

        let env = Env::new();
        let s = env.provisioned();
        let old = env.sign(&claims(1, T0, vec![], &[]));
        let new = env.sign(&claims(2, T0, vec![], &[]));
        s.apply(&old).unwrap();
        INTERRUPT_STORAGE.with(|c| c.set(2));
        let staging = s.apply_synchronized(&new);
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert!(matches!(staging, Err(TrustError::Storage(_))));
        assert_eq!(s.status().state.unwrap().sequence, 1);

        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(|| INTERRUPT_STORAGE.with(|c| c.set(2)))));
        });
        assert!(matches!(
            s.apply_synchronized(&new),
            Err(TrustError::Storage(_))
        ));
        drop(s);

        let state_path = env.path.join(STATE_FILE);
        let visible = std::fs::read(&state_path).unwrap();
        let inode = std::fs::metadata(&state_path).unwrap().ino();
        let restarted = env.store();
        assert_eq!(restarted.status().state.unwrap().sequence, 2);
        // The legacy CLI returns unchanged without trying to sync. Delivery
        // must not report success until the visible value is synced.
        assert_eq!(restarted.apply(&new).unwrap(), ApplyOutcome::Unchanged);
        assert!(matches!(
            restarted.apply_synchronized(&new),
            Err(TrustError::Storage(_))
        ));
        assert!(matches!(
            restarted.publication_snapshot(),
            Err(TrustError::Storage(_))
        ));
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert_eq!(
            restarted.apply_synchronized(&new).unwrap().outcome,
            ApplyOutcome::Unchanged
        );
        assert_eq!(
            restarted.publication_snapshot().unwrap().canonical_bytes,
            new
        );
        assert_eq!(std::fs::read(&state_path).unwrap(), visible);
        assert_eq!(std::fs::metadata(&state_path).unwrap().ino(), inode);
        assert!(matches!(
            restarted.apply_synchronized(&old),
            Err(TrustError::Rollback(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_advance_checkpoints_actual_expiry_before_rename() {
        for hook in [&AFTER_TEMP_SYNC, &AFTER_DIRECTORY_SYNC] {
            let env = Env::new();
            let s = env.provisioned();
            let publisher = random_key();
            let baseline = env.sign(
                &TrustStateClaims::new(
                    "fleet".into(),
                    1,
                    T0,
                    T0 + 2,
                    vec![entry(&publisher, T0, T0 + 2)],
                    vec![],
                )
                .unwrap(),
            );
            s.apply(&baseline).unwrap();
            let new = env.sign(
                &TrustStateClaims::new("fleet".into(), 2, T0, T0 + 1, vec![], vec![]).unwrap(),
            );
            let clock = env.clock.clone();
            hook.with(|slot| slot.set(Some(Box::new(move || clock.advance(3)))));
            assert_eq!(s.apply_synchronized(&new).unwrap_err(), TrustError::Expired);
            drop(s);

            let reopened = PublisherTrustStore::open(&env.path, TestClock::new(T0 + 1));
            let status = reopened.status();
            assert_eq!(status.state.unwrap().sequence, 1);
            assert_eq!(status.health, "expired");
            assert_eq!(
                reopened.apply_synchronized(&baseline).unwrap_err(),
                TrustError::Expired
            );
            assert_eq!(
                reopened.publication_snapshot().unwrap_err(),
                TrustError::Expired
            );
            reopened.authorize(&kid(&publisher)).unwrap();
            let bytes = std::fs::read(env.path.join(STATE_FILE)).unwrap();
            let saved: Record = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(saved.high_water, T0 + 3);
            assert_eq!(STANDARD.decode(saved.state).unwrap(), baseline);
            assert_eq!(std::fs::read_dir(&env.path).unwrap().count(), 3);
        }
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_expiry_preserves_baseline_if_checkpoint_storage_fails() {
        for checkpoint in [1, 2] {
            let env = Env::new();
            let s = env.provisioned();
            let baseline = env.sign(&claims(1, T0, vec![], &[]));
            s.apply(&baseline).unwrap();
            let new = env.sign(
                &TrustStateClaims::new("fleet".into(), 2, T0, T0 + 1, vec![], vec![]).unwrap(),
            );
            let clock = env.clock.clone();
            AFTER_DIRECTORY_SYNC.with(|hook| {
                hook.set(Some(Box::new(move || {
                    clock.advance(1);
                    INTERRUPT_STORAGE.with(|c| c.set(checkpoint));
                })));
            });
            let result = s.apply_synchronized(&new);
            INTERRUPT_STORAGE.with(|c| c.set(0));
            assert!(matches!(result, Err(TrustError::Storage(_))));
            drop(s);

            let reopened = env.store();
            assert_eq!(
                reopened.publication_snapshot().unwrap().canonical_bytes,
                baseline
            );
            assert_eq!(
                reopened.apply_synchronized(&new).unwrap_err(),
                TrustError::Expired
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_advance_does_not_undo_a_fresh_rename_after_final_sync() {
        let env = Env::new();
        let s = env.provisioned();
        s.apply(&env.sign(&claims(1, T0, vec![], &[]))).unwrap();
        let new = env
            .sign(&TrustStateClaims::new("fleet".into(), 2, T0, T0 + 1, vec![], vec![]).unwrap());
        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || {
                AFTER_DIRECTORY_SYNC.with(|hook| {
                    hook.set(Some(Box::new(move || clock.advance(1))));
                });
            })));
        });

        assert_eq!(
            s.apply_synchronized(&new).unwrap().outcome,
            ApplyOutcome::Advanced
        );
        drop(s);
        let reopened = env.store();
        let status = reopened.status();
        assert_eq!(status.state.unwrap().sequence, 2);
        assert_eq!(status.health, "expired");
        assert_eq!(
            reopened.publication_snapshot().unwrap_err(),
            TrustError::Expired
        );
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_retry_records_expiry_reached_during_reconciliation() {
        use std::os::unix::fs::MetadataExt;

        let env = Env::new();
        let s = env.provisioned();
        let old = env.sign(&claims(1, T0, vec![], &[]));
        let expiry = T0 + 2;
        let new = env
            .sign(&TrustStateClaims::new("fleet".into(), 2, T0, expiry, vec![], vec![]).unwrap());
        s.apply(&old).unwrap();
        let pin_path = env.path.join(ROOT_FILE);
        let pin = std::fs::read(&pin_path).unwrap();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(|| INTERRUPT_STORAGE.with(|c| c.set(2)))));
        });
        let apply = s.apply_synchronized(&new);
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert!(matches!(apply, Err(TrustError::Storage(_))));
        assert_eq!(s.status().state.unwrap().sequence, 2);

        env.clock.advance(1);
        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| hook.set(Some(Box::new(move || clock.advance(1)))));
        assert_eq!(s.apply_synchronized(&new).unwrap_err(), TrustError::Expired);
        drop(s);

        let state_path = env.path.join(STATE_FILE);
        let record = std::fs::read(&state_path).unwrap();
        let saved: Record = serde_json::from_slice(&record).unwrap();
        assert_eq!(saved.high_water, expiry);
        assert_eq!(STANDARD.decode(saved.state).unwrap(), new);
        assert_eq!(std::fs::read(&pin_path).unwrap(), pin);
        let inode = std::fs::metadata(&state_path).unwrap().ino();

        let restarted = PublisherTrustStore::open(&env.path, TestClock::new(expiry - 1));
        assert_eq!(restarted.status().state.unwrap().sequence, 2);
        assert_eq!(
            restarted.apply_synchronized(&new).unwrap_err(),
            TrustError::Expired
        );
        assert_eq!(
            restarted.publication_snapshot().unwrap_err(),
            TrustError::Expired
        );
        assert!(matches!(
            restarted.apply_synchronized(&old),
            Err(TrustError::Rollback(_))
        ));
        assert_eq!(std::fs::read(&state_path).unwrap(), record);
        assert_eq!(std::fs::metadata(&state_path).unwrap().ino(), inode);

        let successor = env.sign(&claims(3, expiry - 1, vec![], &[]));
        assert_eq!(
            restarted.apply_synchronized(&successor).unwrap().outcome,
            ApplyOutcome::Advanced
        );
        assert_eq!(
            restarted.publication_snapshot().unwrap().canonical_bytes,
            successor
        );
        assert_eq!(std::fs::read(pin_path).unwrap(), pin);
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_retry_confirms_visible_expiry_checkpoint_durability() {
        use std::os::unix::fs::MetadataExt;

        let env = Env::new();
        let s = env.provisioned();
        let old = env.sign(&claims(1, T0, vec![], &[]));
        let expiry = T0 + 2;
        let state = env
            .sign(&TrustStateClaims::new("fleet".into(), 2, T0, expiry, vec![], vec![]).unwrap());
        s.apply(&old).unwrap();
        s.apply_synchronized(&state).unwrap();
        let state_path = env.path.join(STATE_FILE);
        let pin_path = env.path.join(ROOT_FILE);
        let pin = std::fs::read(&pin_path).unwrap();
        let pin_inode = std::fs::metadata(&pin_path).unwrap().ino();

        env.clock.advance(1);
        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || {
                clock.advance(1);
                INTERRUPT_STORAGE.with(|c| c.set(2));
            })));
        });
        let first = s.apply_synchronized(&state);
        AFTER_DIRECTORY_SYNC.with(|hook| hook.take());
        let visible = std::fs::read(&state_path);
        let metadata = std::fs::metadata(&state_path);
        let still_unconfirmed = s.apply_synchronized(&state);
        INTERRUPT_STORAGE.with(|c| c.set(0));

        assert!(matches!(first, Err(TrustError::Storage(_))), "{first:?}");
        let visible = visible.unwrap();
        let saved: Record = serde_json::from_slice(&visible).unwrap();
        assert_eq!(saved.high_water, expiry);
        assert_eq!(STANDARD.decode(saved.state).unwrap(), state);
        let inode = metadata.unwrap().ino();
        assert!(
            matches!(still_unconfirmed, Err(TrustError::Storage(_))),
            "{still_unconfirmed:?}"
        );

        // The hook is consumed only after the parent directory sync succeeds.
        AFTER_DIRECTORY_SYNC.with(|hook| hook.set(Some(Box::new(|| {}))));
        let retry = s.apply_synchronized(&state);
        let synced = AFTER_DIRECTORY_SYNC.with(|hook| hook.take().is_none());
        assert!(synced);
        assert_eq!(retry.unwrap_err(), TrustError::Expired);
        assert_eq!(std::fs::read(&state_path).unwrap(), visible);
        assert_eq!(std::fs::metadata(&state_path).unwrap().ino(), inode);
        assert_eq!(std::fs::read(&pin_path).unwrap(), pin);
        assert_eq!(std::fs::metadata(&pin_path).unwrap().ino(), pin_inode);

        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || {
                clock.set_wall(expiry + CLOCK_TOLERANCE_SECS + 1);
            })));
        });
        let retry = s.apply_synchronized(&state);
        AFTER_DIRECTORY_SYNC.with(|hook| hook.take());
        assert!(matches!(retry, Err(TrustError::ClockUncertain(_))));
        drop(s);

        let restarted = PublisherTrustStore::open(&env.path, TestClock::new(expiry - 1));
        assert_eq!(
            restarted.apply_synchronized(&state).unwrap_err(),
            TrustError::Expired
        );
        assert!(matches!(
            restarted.apply_synchronized(&old),
            Err(TrustError::Rollback(_))
        ));
        assert_eq!(std::fs::read(&state_path).unwrap(), visible);
        assert_eq!(std::fs::metadata(&state_path).unwrap().ino(), inode);
        let successor = env.sign(&claims(3, expiry - 1, vec![], &[]));
        assert_eq!(
            restarted.apply_synchronized(&successor).unwrap().outcome,
            ApplyOutcome::Advanced
        );
        assert_eq!(std::fs::read(&pin_path).unwrap(), pin);
        assert_eq!(std::fs::metadata(&pin_path).unwrap().ino(), pin_inode);
    }

    #[cfg(unix)]
    #[test]
    fn synchronized_retry_refuses_clock_uncertainty_observed_after_sync() {
        use std::os::unix::fs::MetadataExt;

        let env = Env::new();
        let s = env.provisioned();
        let claims = claims(1, T0, vec![], &[]);
        let state = env.sign(&claims);
        s.apply(&state).unwrap();
        let path = env.path.join(STATE_FILE);
        let record = std::fs::read(&path).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || clock.set_wall(claims.not_after))));
        });

        assert!(matches!(
            s.apply_synchronized(&state),
            Err(TrustError::ClockUncertain(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), record);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
    }

    #[cfg(unix)]
    #[test]
    fn publication_records_expiry_crossed_during_either_durability_path() {
        for elapsed in [HIGH_WATER_PERSIST_SECS - 2, HIGH_WATER_PERSIST_SECS] {
            let env = Env::new();
            let s = env.provisioned();
            let expiry = T0 + elapsed + 1;
            let claims =
                TrustStateClaims::new("fleet".into(), 1, T0, expiry, vec![], vec![]).unwrap();
            let state = env.sign(&claims);
            if elapsed < HIGH_WATER_PERSIST_SECS {
                // Reconcile a record left visible by a failed directory sync.
                INTERRUPT_STORAGE.with(|c| c.set(2));
                let result = s.apply(&state);
                INTERRUPT_STORAGE.with(|c| c.set(0));
                assert!(matches!(result, Err(TrustError::Storage(_))));
            } else {
                s.apply(&state).unwrap();
            }
            env.clock.advance(elapsed);
            let clock = env.clock.clone();
            AFTER_DIRECTORY_SYNC.with(|hook| hook.set(Some(Box::new(move || clock.advance(2)))));

            assert_eq!(s.publication_snapshot().unwrap_err(), TrustError::Expired);
            let bytes = std::fs::read(env.path.join(STATE_FILE)).unwrap();
            let saved: Record = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(saved.high_water, expiry + 1);
            assert_eq!(STANDARD.decode(saved.state).unwrap(), state);
            let restarted = PublisherTrustStore::open(&env.path, TestClock::new(expiry - 1));
            assert_eq!(
                restarted.publication_snapshot().unwrap_err(),
                TrustError::Expired
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_refuses_future_state_even_when_high_water_does_not() {
        let env = Env::new();
        let s = env.provisioned();
        let issued_at = T0 + CLOCK_TOLERANCE_SECS + 1;
        let state = env.sign(&claims(1, issued_at, vec![], &[]));
        let verified = verify_trust_state(&state, &s.load_root().unwrap()).unwrap();
        // The signed issue time must be checked even if the unsigned local
        // clock record is inconsistent with it.
        s.persist(&verified, T0).unwrap();
        let path = env.path.join(STATE_FILE);
        let record = std::fs::read(&path).unwrap();

        assert!(matches!(
            s.publication_snapshot(),
            Err(TrustError::NotYetValid(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), record);
        env.clock.advance(1);
        assert_eq!(s.publication_snapshot().unwrap().canonical_bytes, state);
    }

    #[cfg(unix)]
    #[test]
    fn publication_refuses_clock_uncertainty_observed_after_sync() {
        let env = Env::new();
        let s = env.provisioned();
        s.apply(&env.sign(&claims(1, T0, vec![], &[]))).unwrap();
        let clock = env.clock.clone();
        AFTER_DIRECTORY_SYNC.with(|hook| {
            hook.set(Some(Box::new(move || {
                clock.set_wall(T0 - CLOCK_TOLERANCE_SECS - 1);
            })));
        });
        assert!(matches!(
            s.publication_snapshot(),
            Err(TrustError::ClockUncertain(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn publication_persists_periodic_and_expiry_observations_and_refuses_clock_regression() {
        let env = Env::new();
        let s = env.provisioned();
        let publisher = random_key();
        let expiry = T0 + HIGH_WATER_PERSIST_SECS + 1800;
        let state = env.sign(
            &TrustStateClaims::new(
                "fleet".into(),
                1,
                T0,
                expiry,
                vec![entry(&publisher, T0, expiry)],
                vec![],
            )
            .unwrap(),
        );
        s.apply(&state).unwrap();
        let record = || {
            serde_json::from_slice::<Record>(&std::fs::read(env.path.join(STATE_FILE)).unwrap())
                .unwrap()
        };
        env.clock.advance(HIGH_WATER_PERSIST_SECS - 1);
        s.publication_snapshot().unwrap();
        assert_eq!(record().high_water, T0);
        env.clock.advance(1);
        INTERRUPT_STORAGE.with(|c| c.set(1));
        assert!(matches!(
            s.publication_snapshot(),
            Err(TrustError::Storage(_))
        ));
        assert_eq!(record().high_water, T0);
        INTERRUPT_STORAGE.with(|c| c.set(0));
        s.publication_snapshot().unwrap();
        assert_eq!(record().high_water, T0 + HIGH_WATER_PERSIST_SECS);

        env.clock.advance(1800);
        INTERRUPT_STORAGE.with(|c| c.set(2));
        assert!(matches!(
            s.publication_snapshot(),
            Err(TrustError::Storage(_))
        ));
        assert_eq!(record().high_water, expiry);
        assert_eq!(STANDARD.decode(record().state).unwrap(), state);
        let near =
            PublisherTrustStore::open(&env.path, TestClock::new(expiry - CLOCK_TOLERANCE_SECS));
        assert!(matches!(
            near.publication_snapshot(),
            Err(TrustError::Storage(_))
        ));
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert_eq!(
            near.publication_snapshot().unwrap_err(),
            TrustError::Expired
        );
        assert_eq!(
            near.apply_synchronized(&state).unwrap_err(),
            TrustError::Expired
        );
        assert_eq!(
            near.begin_acquisition()
                .unwrap()
                .authorize(&kid(&publisher))
                .unwrap_err(),
            TrustError::Expired
        );
        // Legacy authorization still uses wall time inside the tolerance.
        near.authorize(&kid(&publisher)).unwrap();

        let far =
            PublisherTrustStore::open(&env.path, TestClock::new(expiry - CLOCK_TOLERANCE_SECS - 1));
        assert!(matches!(
            far.publication_snapshot(),
            Err(TrustError::ClockUncertain(_))
        ));
        assert!(matches!(
            far.apply_synchronized(&state),
            Err(TrustError::ClockUncertain(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn root_cannot_be_replaced_and_purpose_is_enforced() {
        let env = Env::new();
        let s = env.provisioned();
        let other = TrustRoot::from_signing_key(&random_key()).to_root_json();
        assert_eq!(
            s.provision_root(&other).unwrap_err(),
            TrustError::RootAlreadyPinned
        );
        // Identical re-provision is fine.
        s.provision_root(&TrustRoot::from_signing_key(&env.root).to_root_json())
            .unwrap();
        // A publisher-purpose record is not a root record.
        let publisher_rec = random_key().trusted_key().to_trust_json();
        assert!(matches!(
            TrustRoot::from_root_json(&publisher_rec),
            Err(TrustError::Trust(_))
        ));
        // ...and a root record is not a publisher trust record.
        let root_rec = TrustRoot::from_signing_key(&random_key()).to_root_json();
        assert!(TrustedPublisherKey::from_trust_json(&root_rec).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn active_key_is_authorized_unknown_and_outside_window_are_not() {
        let env = Env::new();
        let s = env.provisioned();
        let (a, future, unknown) = (random_key(), random_key(), random_key());
        let c = claims(
            1,
            T0,
            vec![
                entry(&a, T0 - DAY, T0 + 20 * DAY),
                entry(&future, T0 + DAY, T0 + 20 * DAY),
            ],
            &[],
        );
        assert_eq!(s.apply(&env.sign(&c)).unwrap(), ApplyOutcome::Advanced);
        let ok = s.authorize(&kid(&a)).unwrap();
        assert_eq!(ok.trust_sequence(), 1);
        assert_eq!(ok.key(), &a.trusted_key());
        assert_eq!(
            s.authorize(&kid(&unknown)).unwrap_err(),
            TrustError::UnknownPublisher
        );
        assert_eq!(
            s.authorize(&kid(&future)).unwrap_err(),
            TrustError::PublisherOutsideWindow
        );
        env.clock.advance(2 * DAY);
        s.authorize(&kid(&future)).unwrap();
        env.clock.advance(19 * DAY);
        assert_eq!(
            s.authorize(&kid(&a)).unwrap_err(),
            TrustError::PublisherOutsideWindow
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotation_overlap_then_permanent_revocation() {
        let env = Env::new();
        let s = env.provisioned();
        let (old, new) = (random_key(), random_key());
        s.apply(&env.sign(&claims(
            1,
            T0,
            vec![entry(&old, T0 - DAY, T0 + 29 * DAY)],
            &[],
        )))
        .unwrap();
        // Overlap: both active.
        s.apply(&env.sign(&claims(
            2,
            T0 + 1,
            vec![
                entry(&old, T0 - DAY, T0 + 29 * DAY),
                entry(&new, T0, T0 + 29 * DAY),
            ],
            &[],
        )))
        .unwrap();
        s.authorize(&kid(&old)).unwrap();
        s.authorize(&kid(&new)).unwrap();
        // Cut-over: old revoked.
        s.apply(&env.sign(&claims(
            3,
            T0 + 2,
            vec![entry(&new, T0, T0 + 29 * DAY)],
            &[&old],
        )))
        .unwrap();
        assert_eq!(
            s.authorize(&kid(&old)).unwrap_err(),
            TrustError::PublisherRevoked
        );
        s.authorize(&kid(&new)).unwrap();
        // Un-revoking (even with a higher sequence) is refused.
        let undo = env.sign(&claims(
            4,
            T0 + 3,
            vec![
                entry(&old, T0 - DAY, T0 + 29 * DAY),
                entry(&new, T0, T0 + 29 * DAY),
            ],
            &[],
        ));
        assert!(matches!(
            s.apply(&undo).unwrap_err(),
            TrustError::Conflict(_)
        ));
        assert_eq!(
            s.authorize(&kid(&old)).unwrap_err(),
            TrustError::PublisherRevoked
        );
    }

    #[cfg(unix)]
    #[test]
    fn replay_downgrade_and_same_sequence_conflict() {
        let env = Env::new();
        let s = env.provisioned();
        let (a, b) = (random_key(), random_key());
        let s1 = env.sign(&claims(1, T0, vec![entry(&a, T0 - DAY, T0 + DAY)], &[]));
        let s2 = env.sign(&claims(2, T0 + 1, vec![entry(&b, T0 - DAY, T0 + DAY)], &[]));
        assert_eq!(s.apply(&s1).unwrap(), ApplyOutcome::Advanced);
        assert_eq!(s.apply(&s1).unwrap(), ApplyOutcome::Unchanged);
        assert_eq!(s.apply(&s2).unwrap(), ApplyOutcome::Advanced);
        assert!(matches!(s.apply(&s1).unwrap_err(), TrustError::Rollback(_)));
        let same_seq = env.sign(&claims(2, T0 + 1, vec![entry(&a, T0 - DAY, T0 + DAY)], &[]));
        assert!(matches!(
            s.apply(&same_seq).unwrap_err(),
            TrustError::Conflict(_)
        ));
        // Different trust set cannot hijack the sequence space.
        let other = TrustStateClaims::new(
            "other".into(),
            9,
            T0 + 2,
            T0 + DAY,
            vec![entry(&a, T0 - DAY, T0 + DAY)],
            vec![],
        )
        .unwrap();
        assert!(matches!(
            s.apply(&env.sign(&other)).unwrap_err(),
            TrustError::Conflict(_)
        ));
        assert_eq!(s.status().state.unwrap().sequence, 2);
    }

    #[cfg(unix)]
    #[test]
    fn unauthenticated_states_are_rejected_before_persisting() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        let c = claims(1, T0, vec![entry(&a, T0 - DAY, T0 + DAY)], &[]);
        // Signed by a different (attacker) root key.
        let forged = sign_trust_state(&c, &random_key());
        assert_eq!(s.apply(&forged).unwrap_err(), TrustError::RootMismatch);
        // Signed by a publisher key claiming the pinned root id: bad signature.
        let good = String::from_utf8(env.sign(&c)).unwrap();
        let sig_start = good.find("\"signature\":\"").unwrap() + 13;
        let mut tampered = good.clone().into_bytes();
        tampered[sig_start] = if tampered[sig_start] == b'A' {
            b'B'
        } else {
            b'A'
        };
        assert_eq!(
            s.apply(&tampered).unwrap_err(),
            TrustError::SignatureInvalid
        );
        // Content tamper (extend validity of the window) breaks the signature.
        let edited = good.replace(&format!("{}", T0 + DAY), &format!("{}", T0 + 2 * DAY));
        assert_ne!(edited, good);
        assert_eq!(
            s.apply(edited.as_bytes()).unwrap_err(),
            TrustError::SignatureInvalid
        );
        assert!(!env.path.join(STATE_FILE).exists());
        // Non-canonical spelling and unknown fields are rejected.
        let spaced = good.replacen("\"sequence\":1", "\"sequence\": 1", 1);
        assert_eq!(
            s.apply(spaced.as_bytes()).unwrap_err(),
            TrustError::NonCanonical
        );
        let extra = good.replacen("{", "{\"extra\":1,", 1);
        assert!(matches!(
            s.apply(extra.as_bytes()).unwrap_err(),
            TrustError::Malformed(_)
        ));
        assert!(matches!(
            s.apply(b"{").unwrap_err(),
            TrustError::Malformed(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn manifest_signing_domain_cannot_stand_in_for_a_state() {
        // A publisher-domain signature over the same JSON does not verify.
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        let c = claims(1, T0, vec![entry(&a, T0 - DAY, T0 + DAY)], &[]);
        let root_id = kid(&env.root);
        let mut forged_msg = crate::package_manifest::SIGNING_DOMAIN.to_vec();
        forged_msg.extend_from_slice(&signing_bytes(&c, &root_id)[STATE_SIGNING_DOMAIN.len()..]);
        let sig = env.root.sign_bytes(&forged_msg);
        let bytes = canonical_bytes(&c, &root_id, &sig);
        assert_eq!(s.apply(&bytes).unwrap_err(), TrustError::SignatureInvalid);
    }

    #[cfg(unix)]
    #[test]
    fn root_key_must_not_double_as_a_publisher() {
        let env = Env::new();
        let s = env.provisioned();
        let c = claims(1, T0, vec![entry(&env.root, T0 - DAY, T0 + DAY)], &[]);
        assert!(matches!(
            s.apply(&env.sign(&c)).unwrap_err(),
            TrustError::Invalid(_)
        ));
    }

    #[test]
    fn structural_rules_reject_duplicates_overlap_and_bad_windows() {
        let a = random_key();
        let e = || entry(&a, T0, T0 + DAY);
        let mk = |pubs, revoked: Vec<String>| {
            TrustStateClaims::new("fleet".into(), 1, T0, T0 + DAY, pubs, revoked)
        };
        assert!(mk(vec![e(), e()], vec![]).is_err(), "duplicate key");
        assert!(mk(vec![e()], vec![kid(&a)]).is_err(), "active and revoked");
        assert!(
            mk(vec![], vec![kid(&a), kid(&a)]).is_err(),
            "duplicate revoked"
        );
        assert!(mk(vec![], vec!["nope".into()]).is_err(), "bad revoked id");
        assert!(
            PublisherEntry::new(a.trusted_key(), T0, T0).is_err(),
            "empty window"
        );
        assert!(
            TrustStateClaims::new("fleet".into(), 0, T0, T0 + DAY, vec![], vec![]).is_err(),
            "sequence 0"
        );
        assert!(
            TrustStateClaims::new("fleet".into(), 1, T0, T0 + 91 * DAY, vec![], vec![]).is_err(),
            "validity too long"
        );
        assert!(
            TrustStateClaims::new("Fleet!".into(), 1, T0, T0 + DAY, vec![], vec![]).is_err(),
            "bad set id"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stale_and_future_states_are_refused() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        // Already expired when applied.
        let old = TrustStateClaims::new(
            "fleet".into(),
            1,
            T0 - 10 * DAY,
            T0 - DAY,
            vec![entry(&a, T0 - 10 * DAY, T0 - DAY)],
            vec![],
        )
        .unwrap();
        assert_eq!(s.apply(&env.sign(&old)).unwrap_err(), TrustError::Expired);
        // Issued in the future.
        let fut = claims(1, T0 + DAY, vec![entry(&a, T0, T0 + 2 * DAY)], &[]);
        assert!(matches!(
            s.apply(&env.sign(&fut)).unwrap_err(),
            TrustError::NotYetValid(_)
        ));
        // A valid state goes stale: admission stops at not_after.
        let ok = claims(1, T0, vec![entry(&a, T0 - DAY, T0 + 100 * DAY)], &[]);
        s.apply(&env.sign(&ok)).unwrap();
        s.authorize(&kid(&a)).unwrap();
        env.clock.advance(31 * DAY);
        assert_eq!(s.authorize(&kid(&a)).unwrap_err(), TrustError::Expired);
        assert_eq!(s.status().health, "expired");
    }

    #[cfg(unix)]
    #[test]
    fn restart_reloads_state_and_keeps_revocation() {
        let env = Env::new();
        let (a, b) = (random_key(), random_key());
        {
            let s = env.provisioned();
            s.apply(&env.sign(&claims(
                1,
                T0,
                vec![
                    entry(&a, T0 - DAY, T0 + 10 * DAY),
                    entry(&b, T0 - DAY, T0 + 10 * DAY),
                ],
                &[],
            )))
            .unwrap();
            s.apply(&env.sign(&claims(
                2,
                T0 + 1,
                vec![entry(&b, T0 - DAY, T0 + 10 * DAY)],
                &[&a],
            )))
            .unwrap();
        }
        let restarted = env.store();
        assert_eq!(
            restarted.authorize(&kid(&a)).unwrap_err(),
            TrustError::PublisherRevoked
        );
        restarted.authorize(&kid(&b)).unwrap();
        // Rollback after restart is still refused.
        let s1 = env.sign(&claims(
            1,
            T0,
            vec![entry(&a, T0 - DAY, T0 + 10 * DAY)],
            &[],
        ));
        assert!(matches!(
            restarted.apply(&s1).unwrap_err(),
            TrustError::Rollback(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_persistence_leaves_the_old_state_intact() {
        let env = Env::new();
        let s = env.provisioned();
        let (a, b) = (random_key(), random_key());
        s.apply(&env.sign(&claims(
            1,
            T0,
            vec![entry(&a, T0 - DAY, T0 + 10 * DAY)],
            &[],
        )))
        .unwrap();
        let s2 = env.sign(&claims(
            2,
            T0 + 1,
            vec![entry(&b, T0 - DAY, T0 + 10 * DAY)],
            &[],
        ));
        INTERRUPT_STORAGE.with(|c| c.set(1));
        assert!(matches!(s.apply(&s2).unwrap_err(), TrustError::Storage(_)));
        INTERRUPT_STORAGE.with(|c| c.set(0));
        // The orphaned temp file is ignored; the old state is still in force.
        let restarted = env.store();
        restarted.authorize(&kid(&a)).unwrap();
        assert_eq!(
            restarted.authorize(&kid(&b)).unwrap_err(),
            TrustError::UnknownPublisher
        );
        assert_eq!(restarted.apply(&s2).unwrap(), ApplyOutcome::Advanced);
        restarted.authorize(&kid(&b)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_after_rename_reloads_new_state_and_refuses_rollback() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        let old = env.sign(&claims(1, T0, vec![entry(&a, T0 - DAY, T0 + DAY)], &[]));
        let new = env.sign(&claims(2, T0 + 1, vec![], &[&a]));
        s.apply(&old).unwrap();
        INTERRUPT_STORAGE.with(|c| c.set(2));
        let result = s.apply(&new);
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert!(matches!(result, Err(TrustError::Storage(_))));
        // Rename completed but directory fsync did not: an error must never
        // lead to resetting or ignoring the newer complete record on restart.
        let restarted = env.store();
        assert_eq!(
            restarted.authorize(&kid(&a)).unwrap_err(),
            TrustError::PublisherRevoked
        );
        assert_eq!(restarted.apply(&new).unwrap(), ApplyOutcome::Unchanged);
        assert!(matches!(
            restarted.apply(&old),
            Err(TrustError::Rollback(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn process_lock_probe() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let Some(path) = std::env::var_os("KANADE_TRUST_LOCK_PROBE") else {
            return;
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .unwrap();
        // SAFETY: the probe owns a valid descriptor; this never blocks.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if std::env::var_os("KANADE_TRUST_EXPECT_BLOCKED").is_some() {
            assert_eq!(result, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EWOULDBLOCK)
            );
        } else {
            assert_eq!(result, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_lock_excludes_another_process_and_releases_on_drop() {
        let env = Env::new();
        env.provisioned();
        let guard = lock_directory(&env.path).unwrap();
        let probe = |blocked: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "publisher_trust::tests::process_lock_probe",
                    "--nocapture",
                ])
                .env("KANADE_TRUST_LOCK_PROBE", env.path.join("write.lock"))
                .env_remove("KANADE_TRUST_EXPECT_BLOCKED");
            if blocked {
                command.env("KANADE_TRUST_EXPECT_BLOCKED", "1");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        };
        probe(true);
        drop(guard);
        probe(false);
    }

    #[cfg(unix)]
    #[test]
    fn hard_links_and_unsafe_ancestors_are_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let s = env.provisioned();
        let extra = env.path.join("root-copy");
        std::fs::hard_link(env.path.join(ROOT_FILE), &extra).unwrap();
        assert!(matches!(s.load_root(), Err(TrustError::Broken(_))));
        std::fs::remove_file(extra).unwrap();
        let ancestor = env.path.parent().unwrap();
        std::fs::set_permissions(ancestor, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(s.load_root(), Err(TrustError::Broken(_))));
        std::fs::set_permissions(ancestor, std::fs::Permissions::from_mode(0o1777)).unwrap();
        s.load_root().unwrap();
        std::fs::set_permissions(ancestor, std::fs::Permissions::from_mode(0o700)).unwrap();
        let linked = ancestor.join("linked-trust");
        std::os::unix::fs::symlink(&env.path, &linked).unwrap();
        assert!(matches!(
            PublisherTrustStore::open_system(linked).load_root(),
            Err(TrustError::Broken(_))
        ));
        // A link above the store (macOS `/var`) is refused with the real-path hint.
        let alias = ancestor.join("alias");
        std::os::unix::fs::symlink(ancestor, &alias).unwrap();
        let through = alias.join(env.path.file_name().unwrap());
        match PublisherTrustStore::open_system(through).load_root() {
            Err(TrustError::Broken(msg)) => {
                assert!(msg.contains("symbolic link"), "{msg}");
                assert!(msg.contains("/private/var/"), "{msg}");
            }
            other => panic!("linked ancestor accepted: {:?}", other.err()),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn extended_acls_on_storage_and_ancestors_are_rejected() {
        let env = Env::new();
        let s = env.provisioned();
        for path in [
            env.path.join(ROOT_FILE),
            env.path.clone(),
            env.path.parent().unwrap().to_path_buf(),
        ] {
            let status = std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let rejected = s.load_root();
            let status = std::process::Command::new("/bin/chmod")
                .args(["-a", "everyone allow read"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(matches!(rejected, Err(TrustError::Broken(_))));
            s.load_root().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_or_tampered_record_fails_closed_without_reset() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        let st = env.sign(&claims(
            1,
            T0,
            vec![entry(&a, T0 - DAY, T0 + 10 * DAY)],
            &[],
        ));
        s.apply(&st).unwrap();
        let path = env.path.join(STATE_FILE);
        let good = std::fs::read(&path).unwrap();
        for bad in [
            b"{\"schema\":1".to_vec(),
            Vec::new(),
            good.iter().map(|b| b.wrapping_add(1)).collect(),
        ] {
            std::fs::write(&path, &bad).unwrap();
            assert!(matches!(
                s.authorize(&kid(&a)).unwrap_err(),
                TrustError::Broken(_)
            ));
            assert!(matches!(s.apply(&st).unwrap_err(), TrustError::Broken(_)));
            assert!(matches!(
                s.synchronization_ready(),
                Err(TrustError::Broken(_))
            ));
            assert!(matches!(
                s.apply_synchronized(&st),
                Err(TrustError::Broken(_))
            ));
            assert!(matches!(
                s.publication_snapshot(),
                Err(TrustError::Broken(_))
            ));
            assert_eq!(std::fs::read(&path).unwrap(), bad);
            assert_eq!(s.status().health, "broken");
        }
        // A record whose embedded state is signed by another root is rejected.
        let foreign = sign_trust_state(
            &claims(5, T0, vec![entry(&a, T0 - DAY, T0 + 10 * DAY)], &[]),
            &random_key(),
        );
        let rec = Record {
            schema: 1,
            high_water: T0,
            state: STANDARD.encode(foreign),
        };
        std::fs::write(&path, serde_json::to_vec(&rec).unwrap()).unwrap();
        assert!(matches!(
            s.authorize(&kid(&a)).unwrap_err(),
            TrustError::Broken(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn clock_going_backwards_or_jumping_blocks_admission() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        s.apply(&env.sign(&claims(
            1,
            T0,
            vec![entry(&a, T0 - DAY, T0 + 20 * DAY)],
            &[],
        )))
        .unwrap();
        // Wall clock jumps (monotonic does not): uncertain, fails closed.
        env.clock.set_wall(T0 - 10 * DAY);
        assert!(matches!(
            s.authorize(&kid(&a)).unwrap_err(),
            TrustError::ClockUncertain(_)
        ));
        assert_eq!(s.status().health, "clock-uncertain");
        env.clock.set_wall(T0 + 10 * DAY);
        assert!(matches!(
            s.authorize(&kid(&a)).unwrap_err(),
            TrustError::ClockUncertain(_)
        ));
        // Back to truth: works again.
        env.clock.set_wall(T0);
        s.authorize(&kid(&a)).unwrap();
        // After a restart the monotonic baseline is fresh, so the persisted
        // high-water mark is what catches a clock that is now far behind.
        env.clock.advance(5 * DAY);
        s.authorize(&kid(&a)).unwrap(); // persists the high-water mark
        let restarted = PublisherTrustStore::open(&env.path, TestClock::new(T0));
        assert!(matches!(
            restarted.authorize(&kid(&a)).unwrap_err(),
            TrustError::ClockUncertain(_)
        ));
        assert!(matches!(
            restarted
                .apply(&env.sign(&claims(2, T0 + 1, vec![], &[])))
                .unwrap_err(),
            TrustError::ClockUncertain(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unpersistable_high_water_mark_blocks_admission() {
        let env = Env::new();
        let s = env.provisioned();
        let a = random_key();
        s.apply(&env.sign(&claims(
            1,
            T0,
            vec![entry(&a, T0 - DAY, T0 + 20 * DAY)],
            &[],
        )))
        .unwrap();
        env.clock.advance(2 * HIGH_WATER_PERSIST_SECS);
        INTERRUPT_STORAGE.with(|c| c.set(1));
        let err = s.authorize(&kid(&a)).unwrap_err();
        INTERRUPT_STORAGE.with(|c| c.set(0));
        assert!(matches!(err, TrustError::ClockUncertain(_)), "{err:?}");
        s.authorize(&kid(&a)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn insecure_permissions_and_symlinks_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let s = env.provisioned();
        let root_path = env.path.join(ROOT_FILE);
        std::fs::set_permissions(&root_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(s.load_root().unwrap_err(), TrustError::Broken(_)));
        std::fs::set_permissions(&root_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        s.load_root().unwrap();
        std::fs::set_permissions(&env.path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(s.load_root().unwrap_err(), TrustError::Broken(_)));
        std::fs::set_permissions(&env.path, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A symlinked root file is refused.
        let target = env.path.join("elsewhere");
        std::fs::rename(&root_path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &root_path).unwrap();
        assert!(matches!(s.load_root().unwrap_err(), TrustError::Broken(_)));
    }

    #[test]
    fn draft_is_sorted_and_signed_state_round_trips() {
        let env = Env::new();
        let (a, b) = (random_key(), random_key());
        let draft = TrustStateDraft {
            trust_set_id: "fleet".into(),
            sequence: 1,
            issued_at: T0,
            not_after: T0 + DAY,
            publishers: vec![
                PublisherJson::of(&entry(&a, T0 - DAY, T0 + DAY)),
                PublisherJson::of(&entry(&b, T0 - DAY, T0 + DAY)),
            ],
            revoked: vec![],
        };
        let c = TrustStateClaims::from_draft(draft).unwrap();
        let bytes = env.sign(&c);
        let root = TrustRoot::from_signing_key(&env.root);
        let v = verify_trust_state(&bytes, &root).unwrap();
        assert_eq!(v.claims(), &c);
        // Optional trailing newline, like manifests.
        verify_trust_state(bytes.strip_suffix(b"\n").unwrap(), &root).unwrap();
    }
}
