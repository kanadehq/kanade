use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Prefix injected into the UUIDv5 name string for deriving legacy
/// `result_id`s. Fixed marker so two backends (or one backend across
/// restarts) projecting the same legacy payload arrive at the same
/// id. Tied to the standard `Uuid::NAMESPACE_OID` namespace below.
/// Bumping this prefix would break dedupe of legacy redeliveries
/// crossing the upgrade — don't.
const LEGACY_RESULT_ID_PREFIX: &str = "kanade-issue-19/legacy-result-id:";

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ExecResult {
    /// v0.29 / Issue #19: agent-minted UUID, unique per (Command, PC)
    /// run. Replaces `request_id` as the projector's primary key so
    /// broadcast Commands (commands.all / commands.group.X) — where N
    /// PCs share one `request_id` — finally persist all N results
    /// instead of silently dropping all but the first. Pre-v0.29
    /// agents omit this field; it deserialises as the empty string,
    /// and [`Self::stable_result_id`] derives a deterministic UUIDv5
    /// from `(request_id, pc_id)` so legacy payloads (a) get distinct
    /// ids across broadcast PCs (PC #2's row stops being dropped) and
    /// (b) get the SAME id on JetStream redelivery (the new `ON
    /// CONFLICT(result_id) DO NOTHING` path correctly dedupes, so
    /// `executions.success_count` doesn't double-count across retries).
    #[serde(default)]
    pub result_id: String,
    /// The NATS reply token. Still surfaced for joining back to the
    /// `kanade run` request/reply path. No longer unique across rows
    /// (broadcast Commands share it).
    pub request_id: String,
    /// v0.29 / Issue #19: back-link to `executions.exec_id`. Copied
    /// from `Command.exec_id` by the agent. `None` for ad-hoc
    /// `kanade run` (no deployment) and for results emitted by
    /// pre-v0.29 agents (decoded via `serde(default)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    /// #955: back-link to the parent run's `result_id` for a
    /// `finalize:` hook's own result row. Set by the agent to the
    /// triggering run's `result_id` so the SPA can link the
    /// `<job>__finalize` row to (and from) the run whose collect it
    /// cleaned up. `None` for every ordinary run and every pre-#955
    /// payload (`serde(default)` keeps older results decodable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_result_id: Option<String>,
    pub pc_id: String,
    pub exit_code: i32,
    /// Whether the agent ran the script, as the agent itself reports it.
    ///
    /// - `Some(true)`: it published this result *instead of* running the
    ///   script because policy (or this OS) said "not now": deadline /
    ///   revoke / version-pin / staleness / unsupported-OS. Such a result
    ///   says nothing about the script's outcome, so aggregations count it
    ///   as `skipped`, never as a failure.
    /// - `Some(false)`: authoritative "this is not a skip" — the script ran
    ///   (whatever it exited, including 126 / 127, which a real script under
    ///   sh returns for "not executable" / "command not found"), or the
    ///   agent refused the command ([`EXIT_REJECTED_UNSIGNED`]). A refusal
    ///   is deliberately not a skip: "this command was not authorised" is
    ///   something the fleet's failure counts must surface.
    /// - `None`: the key was absent, i.e. an agent that predates the flag.
    ///   See [`Self::is_reported_skip`] and
    ///   [`Self::skips_check_projection`] for how each consumer reads it.
    ///
    /// Agents that know the flag always send it (never `null`), so absence
    /// means exactly "legacy agent". The reserved exit codes only say *why*.
    #[serde(default)]
    pub skipped: Option<bool>,
    /// stdout. Empty string when [`Self::stdout_object`] is set — the
    /// agent overflowed the bytes into [`crate::kv::OBJECT_RESULT_OUTPUT`]
    /// because the inline payload would have exceeded NATS's default
    /// `max_payload` (#227). The backend projector derefs the pointer
    /// before inserting; SQLite still stores the full text inline so
    /// the SPA Activity page reads unchanged.
    pub stdout: String,
    pub stderr: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: chrono::DateTime<chrono::Utc>,
    /// Object Store key under [`crate::kv::OBJECT_RESULT_OUTPUT`] when
    /// `stdout` overflowed the agent's inline threshold (#227). Set to
    /// `Some("<request_id>/<pc_id>/stdout")` by the agent's outbox drain; the
    /// backend projector fetches the bytes from that key and uses them
    /// in place of the (empty) `stdout` field. `None` for the common
    /// small-stdout case + every pre-#227 payload (`serde(default)`
    /// keeps older results decodable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_object: Option<String>,
    /// Sibling of `stdout_object` for the stderr stream. Same key
    /// shape (`<request_id>/stderr`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_object: Option<String>,
    /// v0.13: the manifest id that produced this result. Sourced
    /// from `Command.id` (which is the YAML `manifest.id`, e.g.
    /// `"inventory-hw"`). Distinct from the per-deploy UUID stored
    /// in `Command.exec_id`. The results projector uses this to
    /// look up the manifest's `inventory:` hint and upsert
    /// `inventory_facts` rows for inventory-tagged jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_id: Option<String>,
    /// #219: Object Store key under [`crate::kv::OBJECT_COLLECTIONS`] for
    /// the bundle this run collected, when the job carried a `collect:`
    /// hint and the run succeeded. Set by the agent to
    /// `Some("<pc_id>/<job_id>/<rfc3339>.zip")` after it zips the
    /// script's listed files and uploads the archive. `None` for every
    /// non-collect job + every pre-#219 payload (`serde(default)` keeps
    /// older results decodable). The SPA Collect page lists / downloads
    /// these straight from the bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_object: Option<String>,
}

/// Synthetic exit code for a run the agent skipped because the
/// Command's `version` didn't match the `script_current` pin. One of
/// the reserved synthetic codes (122–127) saying *why* the agent
/// published a result instead of running the script; the result
/// carries [`ExecResult::skipped`], which is what consumers key on —
/// the code alone proves nothing, as a real script can exit with the
/// same number. Consumers that derive state from a run's output (e.g.
/// the backend's `check_status` projection) treat a skip as "no new
/// evidence", not as a run (#909).
pub const EXIT_SKIP_VERSION_PIN: i32 = 124;
/// Synthetic exit code: `deadline_at` passed before the agent could
/// fire. See [`EXIT_SKIP_VERSION_PIN`] for the shared contract.
pub const EXIT_SKIP_DEADLINE: i32 = 125;
/// Synthetic exit code: the script is revoked in
/// `BUCKET_SCRIPT_STATUS`. See [`EXIT_SKIP_VERSION_PIN`].
pub const EXIT_SKIP_REVOKED: i32 = 126;
/// Synthetic exit code: the `staleness.mode: strict` policy suppressed
/// the fire. See [`EXIT_SKIP_VERSION_PIN`].
pub const EXIT_SKIP_STALENESS: i32 = 127;
/// Synthetic exit code: the agent **refused** the command because its
/// provenance signature did not check out (#1165 stage 3).
///
/// Extends the reserved block downwards, because 124–127 was full. The script
/// never ran, so this is not evidence about its outcome — but it is not a
/// *skip*: the others mean "policy (or this OS) said not now", while this one
/// means "this command was not authorised". So the result is published with
/// [`ExecResult::skipped`] `Some(false)` and counts as a failure everywhere
/// results are tallied: a fleet refusing unsigned commands must show up in
/// the failure counts, not vanish into "skipped". The one consumer that only
/// asks whether the script ran — the `check_status` projection — recognises a
/// refusal by [`ExecResult::is_signature_refusal`] instead.
///
/// Emitting a result at all is the point. `kanade run` waits on
/// `results.<request_id>`, so a refusal that published nothing would be
/// indistinguishable from an agent that is simply gone — and the most likely
/// refusal in practice is an operator's own break-glass command going stale on
/// a host whose clock is wrong, during an incident, with the backend down and
/// the obs event stuck in the outbox.
pub const EXIT_REJECTED_UNSIGNED: i32 = 123;
/// Synthetic exit code: the schedule needs a feature this agent's OS
/// **cannot evaluate or source** — a `constraints.require` gate with no
/// sensing on this platform, or a `when.on` event this OS never emits.
/// Emitted by the agent's local scheduler, which fails closed (the job is
/// not run and no per-pc completion is recorded, so it still runs once the
/// gate becomes supported). Grew the reserved block downwards again (123
/// was the edge); shares the [`EXIT_SKIP_VERSION_PIN`] contract — the
/// script never ran.
pub const EXIT_SKIP_UNSUPPORTED: i32 = 122;

/// Synthetic exit code: the agent restarted while this command was
/// launching or running, so what became of the script is **unknown**.
///
/// Reported once, at the next start, for an admitted command whose durable
/// record says it had begun but whose outcome never reached disk. The process
/// may still be running, may have finished, or may never have started; the
/// agent does not relaunch it, because a second launch could repeat a side
/// effect. Sits just below the skip block (122..=127) on purpose: the result is
/// published with [`ExecResult::skipped`] `Some(false)`, so it is a failure in
/// every tally, never a skip and never a success.
pub const EXIT_RESTARTED_OUTCOME_UNKNOWN: i32 = 121;

/// Synthetic exit code of a typed deployment's **Accepted** report: the Agent
/// verified the signed command and recorded it in its admission ledger. Not
/// an outcome. It is published under its own derived `result_id`
/// ([`typed_accepted_result_id`]) beside the terminal result, and with
/// [`ExecResult::skipped`] `Some(true)` so no tally counts it as a success or
/// a failure. Only the terminal result says what happened; of those, only a
/// verified installation exits 0.
pub const EXIT_TYPED_ACCEPTED: i32 = 120;

/// The deterministic `result_id` of the Accepted report for
/// `(request_id, pc_id)`, so every re-queue of it lands on one row.
pub fn typed_accepted_result_id(request_id: &str, pc_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("{request_id}|{pc_id}|typed-accepted").as_bytes(),
    )
    .to_string()
}

/// The deterministic `result_id` of the signature refusal for
/// `(request_id, pc_id)` (#1165). Deterministic because a refusal is the one
/// result that repeats — the replay re-delivers the same unverifiable command
/// on every reconnect — so every re-publish must land on the same row. It also
/// makes a refusal recognisable without trusting the exit code alone: see
/// [`ExecResult::is_signature_refusal`].
pub fn signature_refusal_result_id(request_id: &str, pc_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("{request_id}|{pc_id}|signature-refused").as_bytes(),
    )
    .to_string()
}

impl ExecResult {
    /// Return the `result_id` if the agent supplied one (v0.29+
    /// payloads always do), otherwise derive a stable UUIDv5 from
    /// `(request_id, pc_id)`. The projector calls this before INSERT
    /// so legacy payloads still get a non-empty PK, AND so that
    /// JetStream redeliveries of the same legacy payload hash to the
    /// same id and dedupe via `ON CONFLICT`. Per-PC fan-out stays
    /// distinct (different `pc_id` → different hash).
    pub fn stable_result_id(&self) -> String {
        if !self.result_id.is_empty() {
            return self.result_id.clone();
        }
        let name = format!(
            "{LEGACY_RESULT_ID_PREFIX}{}:{}",
            self.request_id, self.pc_id
        );
        Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
    }

    /// True when the agent reported this result as a skip. What every
    /// result tally (and `execution_results.skipped`) counts. A legacy
    /// result (`None`) is not one: tallies read those by exit code, exactly
    /// as they did before the flag existed.
    pub fn is_reported_skip(&self) -> bool {
        self.skipped == Some(true)
    }

    /// True when this result must be kept out of the `check_status`
    /// projection because the script never ran (#909). Follows the flag
    /// when the agent sent one. For a legacy result (`None`) it keeps the
    /// rule the projector applied before the flag existed: every reserved
    /// exit code 122..=127 is dropped. A legacy agent cannot tell its own
    /// skip from a script that really exited 126 / 127, so those real exits
    /// stay dropped for legacy agents too — unchanged behaviour, not a new
    /// guess. (The signature refusal is handled separately, see
    /// [`Self::is_signature_refusal`].)
    pub fn skips_check_projection(&self) -> bool {
        match self.skipped {
            Some(skipped) => skipped,
            None => (EXIT_SKIP_UNSUPPORTED..=EXIT_SKIP_STALENESS).contains(&self.exit_code),
        }
    }

    /// True for the agent's signature refusal (#1165): exit
    /// [`EXIT_REJECTED_UNSIGNED`] under the refusal's derived `result_id`.
    /// A script that merely exits 123 (xargs does, for one) carries an
    /// ordinary random id and is not a refusal.
    pub fn is_signature_refusal(&self) -> bool {
        self.exit_code == EXIT_REJECTED_UNSIGNED
            && self.result_id == signature_refusal_result_id(&self.request_id, &self.pc_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample(exit_code: i32, skipped: Option<bool>) -> ExecResult {
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 9, 27, 0, 0, 0).unwrap();
        ExecResult {
            result_id: "r1".into(),
            request_id: "req".into(),
            exec_id: None,
            parent_result_id: None,
            pc_id: "PC1".into(),
            exit_code,
            skipped,
            stdout: String::new(),
            stderr: String::new(),
            started_at: t0,
            finished_at: t0,
            stdout_object: None,
            stderr_object: None,
            manifest_id: None,
            collect_object: None,
        }
    }

    #[test]
    fn restart_outcome_unknown_is_a_failure_outside_the_skip_block() {
        assert!(
            !(EXIT_SKIP_UNSUPPORTED..=EXIT_SKIP_STALENESS)
                .contains(&EXIT_RESTARTED_OUTCOME_UNKNOWN)
        );
        let r = sample(EXIT_RESTARTED_OUTCOME_UNKNOWN, Some(false));
        assert!(!r.is_reported_skip());
        assert!(!r.skips_check_projection());
    }

    #[test]
    fn skipped_is_always_on_the_wire_and_absent_means_legacy() {
        for flag in [Some(true), Some(false)] {
            let json = serde_json::to_string(&sample(127, flag)).unwrap();
            let expected = format!("\"skipped\":{}", flag.unwrap());
            assert!(json.contains(&expected), "{expected} missing: {json}");
            let back: ExecResult = serde_json::from_str(&json).unwrap();
            assert_eq!(back.skipped, flag);
        }
        // An agent that predates the flag sends no key at all.
        let json = r#"{
            "request_id":"r","pc_id":"x","exit_code":125,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let legacy: ExecResult = serde_json::from_str(json).unwrap();
        assert_eq!(legacy.skipped, None);
    }

    #[test]
    fn reporting_follows_the_flag_and_check_projection_falls_back_for_legacy() {
        // Reporting: only an explicit skip; legacy is read by exit code.
        assert!(sample(125, Some(true)).is_reported_skip());
        assert!(!sample(127, Some(false)).is_reported_skip());
        assert!(!sample(125, None).is_reported_skip());

        // Check projection: the flag decides when present...
        assert!(sample(0, Some(true)).skips_check_projection());
        assert!(!sample(127, Some(false)).skips_check_projection());
        // ...and legacy keeps the pre-flag 122..=127 rule, edges included.
        for code in [122, 123, 125, 127] {
            assert!(sample(code, None).skips_check_projection(), "{code}");
        }
        for code in [0, 1, 121, 128] {
            assert!(!sample(code, None).skips_check_projection(), "{code}");
        }
    }

    #[test]
    fn signature_refusal_is_recognised_by_its_derived_id_not_by_exit_123() {
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 9, 27, 0, 0, 0).unwrap();
        let mut r = ExecResult {
            result_id: signature_refusal_result_id("req-1", "PC1"),
            request_id: "req-1".into(),
            exec_id: None,
            parent_result_id: None,
            pc_id: "PC1".into(),
            exit_code: EXIT_REJECTED_UNSIGNED,
            skipped: Some(false),
            stdout: String::new(),
            stderr: "refused: unsigned".into(),
            started_at: t0,
            finished_at: t0,
            stdout_object: None,
            stderr_object: None,
            manifest_id: None,
            collect_object: None,
        };
        assert!(r.is_signature_refusal());
        // A script that just exits 123 (xargs does) has an ordinary id.
        r.result_id = "3f0e6a52-1b7c-4c1e-9d55-0d8f1f2b7a10".into();
        assert!(!r.is_signature_refusal());
        // The derived id with any other exit code is not a refusal either.
        r.result_id = signature_refusal_result_id("req-1", "PC1");
        r.exit_code = 1;
        assert!(!r.is_signature_refusal());
    }

    #[test]
    fn exec_result_round_trips_through_json() {
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 5, 16, 0, 0, 0).unwrap();
        let t1 = chrono::Utc.with_ymd_and_hms(2026, 5, 16, 0, 0, 5).unwrap();
        let r = ExecResult {
            result_id: "result-uuid-1".into(),
            request_id: "req-1".into(),
            exec_id: Some("exec-uuid-1".into()),
            parent_result_id: None,
            pc_id: "pc-01".into(),
            exit_code: 0,
            skipped: Some(false),
            stdout: "hello\n".into(),
            stderr: String::new(),
            started_at: t0,
            finished_at: t1,
            stdout_object: None,
            stderr_object: None,
            manifest_id: Some("inventory-hw".into()),
            collect_object: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        let back: ExecResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.result_id, r.result_id);
        assert_eq!(back.request_id, r.request_id);
        assert_eq!(back.exec_id.as_deref(), Some("exec-uuid-1"));
        assert_eq!(back.exit_code, r.exit_code);
        assert_eq!(back.stdout, r.stdout);
        assert_eq!(back.started_at, t0);
        assert_eq!(back.finished_at, t1);
        assert_eq!(back.manifest_id.as_deref(), Some("inventory-hw"));
    }

    #[test]
    fn exec_result_without_manifest_id_decodes() {
        // Older agents (pre-0.13) sent ExecResult with no manifest_id field.
        let json = r#"{
            "request_id":"r","pc_id":"x","exit_code":0,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let r: ExecResult = serde_json::from_str(json).unwrap();
        assert_eq!(r.manifest_id, None);
    }

    #[test]
    fn exec_result_without_result_id_decodes_empty() {
        // v0.29 / Issue #19: pre-v0.29 agents don't send `result_id`.
        // `#[serde(default)]` decodes it as the empty string so the
        // projector can detect "legacy payload" and call
        // `stable_result_id()` to derive a deterministic PK.
        let json = r#"{
            "request_id":"r","pc_id":"x","exit_code":0,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let r: ExecResult = serde_json::from_str(json).unwrap();
        assert_eq!(r.result_id, "");
        assert!(r.exec_id.is_none());
    }

    #[test]
    fn stable_result_id_is_deterministic_for_legacy_payload() {
        // Gemini #65 medium fix: legacy redeliveries (same request_id +
        // pc_id) must hash to the SAME result_id so the projector's
        // ON CONFLICT(result_id) DO NOTHING dedupes — otherwise
        // `executions.success_count` double-counts on JetStream ack
        // timeouts.
        let json = r#"{
            "request_id":"r","pc_id":"x","exit_code":0,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let a: ExecResult = serde_json::from_str(json).unwrap();
        let b: ExecResult = serde_json::from_str(json).unwrap();
        assert_eq!(
            a.stable_result_id(),
            b.stable_result_id(),
            "same legacy payload must hash to the same result_id",
        );
    }

    #[test]
    fn stable_result_id_differs_across_pcs_for_broadcast() {
        // The other half: a broadcast Command published to two PCs
        // produces two legacy ExecResults sharing one request_id but
        // with different pc_ids. Each must get its OWN result_id so
        // both rows persist (the whole point of Issue #19).
        let json_a = r#"{
            "request_id":"shared","pc_id":"pc-1","exit_code":0,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let json_b = r#"{
            "request_id":"shared","pc_id":"pc-2","exit_code":0,
            "stdout":"","stderr":"",
            "started_at":"2026-05-16T00:00:00Z",
            "finished_at":"2026-05-16T00:00:00Z"
        }"#;
        let a: ExecResult = serde_json::from_str(json_a).unwrap();
        let b: ExecResult = serde_json::from_str(json_b).unwrap();
        assert_ne!(
            a.stable_result_id(),
            b.stable_result_id(),
            "different pc_id must produce a different result_id",
        );
    }

    #[test]
    fn stable_result_id_passes_through_explicit_value() {
        // v0.29 agents always supply result_id; the helper must
        // return that as-is (no surprise re-hashing).
        let r = ExecResult {
            result_id: "agent-minted-uuid".into(),
            request_id: "r".into(),
            exec_id: None,
            parent_result_id: None,
            pc_id: "x".into(),
            exit_code: 0,
            skipped: Some(false),
            stdout: String::new(),
            stderr: String::new(),
            started_at: chrono::Utc.with_ymd_and_hms(2026, 5, 16, 0, 0, 0).unwrap(),
            finished_at: chrono::Utc.with_ymd_and_hms(2026, 5, 16, 0, 0, 0).unwrap(),
            stdout_object: None,
            stderr_object: None,
            manifest_id: None,
            collect_object: None,
        };
        assert_eq!(r.stable_result_id(), "agent-minted-uuid");
    }

    #[test]
    fn exec_result_collect_object_round_trips_and_omits_when_absent() {
        // #219: collect_object is off the wire when None
        // (skip_serializing_if) so pre-#219 readers stay compatible...
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let mut r = ExecResult {
            result_id: "r1".into(),
            request_id: "req".into(),
            exec_id: None,
            parent_result_id: None,
            pc_id: "PC1".into(),
            exit_code: 0,
            skipped: Some(false),
            stdout: String::new(),
            stderr: String::new(),
            started_at: t0,
            finished_at: t0,
            stdout_object: None,
            stderr_object: None,
            manifest_id: Some("collect-diagnostics".into()),
            collect_object: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(
            !json.contains("collect_object"),
            "collect_object must be absent when None: {json}"
        );
        // ...and a set key survives the round-trip.
        r.collect_object = Some("PC1/collect-diagnostics/20260615T000000Z.zip".into());
        let back: ExecResult = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(
            back.collect_object.as_deref(),
            Some("PC1/collect-diagnostics/20260615T000000Z.zip"),
        );
    }

    #[test]
    fn exec_result_parent_result_id_round_trips_and_omits_when_absent() {
        // #955: a finalize row carries `parent_result_id`; ordinary runs
        // leave it None, and it stays off the wire so pre-#955 readers
        // are unaffected (skip_serializing_if).
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 7, 4, 0, 0, 0).unwrap();
        let mut r = ExecResult {
            result_id: "fin-1".into(),
            request_id: "req__finalize".into(),
            exec_id: None,
            parent_result_id: None,
            pc_id: "PC1".into(),
            exit_code: 0,
            skipped: Some(false),
            stdout: String::new(),
            stderr: String::new(),
            started_at: t0,
            finished_at: t0,
            stdout_object: None,
            stderr_object: None,
            manifest_id: Some("screenshot-collect__finalize".into()),
            collect_object: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(
            !json.contains("parent_result_id"),
            "parent_result_id must be absent when None: {json}"
        );
        r.parent_result_id = Some("parent-run-uuid".into());
        let back: ExecResult = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.parent_result_id.as_deref(), Some("parent-run-uuid"));
    }
}
