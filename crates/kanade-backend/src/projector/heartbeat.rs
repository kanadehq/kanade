//! Heartbeat → agents-row baseline projector.
//!
//! Heartbeats are core NATS publishes (no JetStream stream — they're
//! cheap liveness signals on a 30 s cadence, not part of the durable
//! event log). The projector subscribes to `heartbeat.>` directly and
//! upserts a minimal row into `agents` so:
//!
//!   * a freshly-deployed agent shows up in the SPA within one
//!     heartbeat interval (~30 s), without needing inventory to
//!     succeed first;
//!   * hosts where WMI is broken still surface as "alive" agents in
//!     the UI, with the user able to see `last_heartbeat` ticking
//!     even when `last_inventory` stays NULL.
//!
//! The upsert uses COALESCE so a later inventory snapshot doesn't get
//! overwritten by the next heartbeat (heartbeat only fills fields
//! that are still NULL).

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt;
use kanade_shared::wire::Heartbeat;
use sqlx::SqlitePool;
use tracing::{info, warn};

/// #488: micro-batch window. At 3,000 agents × 30 s cadence the old
/// one-transaction-per-heartbeat shape was ~100 write transactions/s
/// perpetually competing for SQLite's single writer lock with the
/// results/events projectors and cleanup DELETEs. Buffering for 1 s
/// and flushing every buffered PC's NEWEST heartbeat in ONE
/// transaction cuts that to ≤1 tx/s with no semantic change — a
/// heartbeat is a liveness sample, and within a 1 s window only the
/// latest per PC matters.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Backstop so a reconnect-storm burst (whole fleet re-heartbeating
/// at once) can't grow the buffer unboundedly within one window.
const FLUSH_MAX_BUFFERED: usize = 1000;

pub async fn run(
    client: async_nats::Client,
    pool: SqlitePool,
    settings: Option<std::sync::Arc<crate::deploy_dispatch::Settings>>,
) -> Result<()> {
    let mut sub = client
        .subscribe("heartbeat.>")
        .await
        .context("subscribe heartbeat.>")?;
    info!("heartbeat projector started (subject: heartbeat.>)");

    // Newest heartbeat per pc_id within the current window.
    let mut buf: HashMap<String, Heartbeat> = HashMap::new();
    let mut reports = Vec::new();
    let mut tick = tokio::time::interval(FLUSH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe = sub.next() => match maybe {
                Some(msg) => {
                    match serde_json::from_slice::<Heartbeat>(&msg.payload) {
                        Ok(hb) => {
                            if let Some(settings) = &settings {
                                let seen_at = chrono::Utc::now().timestamp();
                                if let Some(key) = settings.capability_report_key(&hb, &msg, seen_at) {
                                    reports.push((hb.clone(), key, seen_at));
                                }
                            }
                            buf.insert(hb.pc_id.clone(), hb);
                            if buf.len().max(reports.len()) >= FLUSH_MAX_BUFFERED {
                                flush(&pool, &mut buf, &mut reports).await;
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, subject = %msg.subject, "decode Heartbeat");
                        }
                    }
                }
                None => {
                    flush(&pool, &mut buf, &mut reports).await;
                    return Ok(());
                }
            },
            // No `if !buf.is_empty()` guard on the branch: disabling
            // it stops polling the interval, so the first message
            // after an idle period would re-enable a long-overdue
            // tick and flush solo — defeating the batching exactly
            // when a burst starts (review PR #553, gemini). Poll the
            // tick unconditionally; skip the no-op flush inside.
            _ = tick.tick() => {
                if !buf.is_empty() {
                    flush(&pool, &mut buf, &mut reports).await;
                }
            }
        }
    }
}

type CapabilityReport = (Heartbeat, [u8; 32], i64);

/// Write every buffered heartbeat in one transaction. Heartbeats are
/// lossy by design (core NATS, no JetStream durability), so a failed
/// flush warns and drops the window — the next 30 s cadence delivers
/// fresher data anyway.
async fn flush(
    pool: &SqlitePool,
    buf: &mut HashMap<String, Heartbeat>,
    reports: &mut Vec<CapabilityReport>,
) {
    if buf.is_empty() {
        return;
    }
    let n = buf.len();
    let res = async {
        let mut tx = pool.begin().await.context("begin heartbeat flush tx")?;
        for hb in buf.values() {
            upsert_baseline(&mut *tx, hb).await?;
        }
        // Preserve receipt order: the Agent's clock can go backwards.
        for (hb, key, seen_at) in reports.iter() {
            crate::deploy_dispatch::record_capability(&mut tx, hb, key, *seen_at).await?;
        }
        tx.commit().await.context("commit heartbeat flush tx")
    }
    .await;
    if let Err(e) = res {
        warn!(error = %e, buffered = n, "heartbeat flush failed; dropping window");
    }
    buf.clear();
    reports.clear();
}

#[cfg(test)]
#[tokio::test]
async fn a_withdrawal_wins_the_same_millisecond_in_either_batch_order() {
    let pool = crate::api::deploy_plans::test_support::pool().await;
    let mut advertised: Heartbeat = serde_json::from_value(serde_json::json!({
        "pc_id": "PC-a", "agent_version": "1.0.0", "at": "2026-01-01T00:00:00.123999Z",
        "deploy_capabilities": crate::deploy_gate::tests::supporting()
    }))
    .unwrap();
    let mut withdrawn = advertised.clone();
    withdrawn.at -= chrono::Duration::microseconds(999);
    withdrawn.deploy_capabilities = None;
    for reverse in [false, true] {
        let mut baseline = HashMap::from([(advertised.pc_id.clone(), advertised.clone())]);
        let order = if reverse {
            [&withdrawn, &advertised]
        } else {
            [&advertised, &withdrawn]
        };
        let mut reports = order
            .into_iter()
            .map(|report| (report.clone(), [1; 32], 1))
            .collect();
        flush(&pool, &mut baseline, &mut reports).await;
        let stored: String =
            sqlx::query_scalar("SELECT heartbeat FROM deploy_capability_reports WHERE pc_id = ?")
                .bind(&advertised.pc_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let stored: Heartbeat = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored.at, withdrawn.at);
        assert!(stored.deploy_capabilities.is_none());
        advertised.at += chrono::Duration::milliseconds(1);
        withdrawn.at += chrono::Duration::milliseconds(1);
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_rollback_withdrawal_keeps_the_advertisement_replay_watermark() {
    let pool = crate::api::deploy_plans::test_support::pool().await;
    let advertised: Heartbeat = serde_json::from_value(serde_json::json!({
        "pc_id": "PC-a", "agent_version": "1.0.0", "at": "2026-01-01T00:00:10Z",
        "deploy_capabilities": crate::deploy_gate::tests::supporting()
    }))
    .unwrap();
    let mut withdrawn = advertised.clone();
    withdrawn.at -= chrono::Duration::seconds(1);
    withdrawn.deploy_capabilities =
        Some(kanade_shared::wire::DeployCapabilities::from_handlers(&[]));
    let mut baseline = HashMap::from([(advertised.pc_id.clone(), advertised.clone())]);
    let mut reports = vec![
        (advertised.clone(), [1; 32], 10),
        (withdrawn, [1; 32], 11),
        (advertised.clone(), [1; 32], 12),
    ];
    flush(&pool, &mut baseline, &mut reports).await;
    let (watermark, seen, raw): (i64, i64, String) = sqlx::query_as(
        "SELECT report_at, seen_at, heartbeat FROM deploy_capability_reports WHERE pc_id = 'PC-a'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(watermark, advertised.at.timestamp_millis());
    assert_eq!(seen, 11);
    assert!(crate::deploy_dispatch::capability_withdrawn(
        &serde_json::from_str(&raw).unwrap()
    ));
}

/// `agent_version` of a heartbeat that carries capability evidence; `None`
/// otherwise so the evidence-version column is untouched.
fn deploy_caps_json_version(hb: &Heartbeat) -> Option<&str> {
    hb.deploy_capabilities
        .as_ref()
        .map(|_| hb.agent_version.as_str())
}

pub(crate) async fn upsert_baseline<'e, E>(executor: E, hb: &Heartbeat) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    // COALESCE on existing values so the inventory projector's
    // richer fill (full os_name / os_version / cpu / ram / disks)
    // isn't clobbered when a heartbeat arrives between inventory
    // cycles.
    // v0.37 Part 2: persist self-perf metrics into the agents row.
    // Heartbeat fields are Option, so a heartbeat that didn't carry
    // them (older agent, sysinfo error path) overwrites with NULL —
    // SPA renders that as blank, matching the "metric isn't being
    // reported" state. We DO replace rather than COALESCE here:
    // perf is intentionally a live signal, not a sticky one.
    // #582 Phase 2: store the agent's boot-sentinel quarantine list as
    // a JSON array (NULL when empty). Replaced (not COALESCE'd) like
    // the perf fields — it's a live signal: a version leaving quarantine
    // must clear from the row.
    let quarantined_json = if hb.quarantined_versions.is_empty() {
        None
    } else {
        // Serialising a `Vec<String>` is infallible; a previous `"[]"`
        // fallback would have silently CLEARED the agent's quarantine
        // from the DB (REPLACE semantics) on an impossible error.
        Some(
            serde_json::to_string(&hb.quarantined_versions)
                .expect("serialising Vec<String> is infallible"),
        )
    };
    // #1165: the command-signing keys this agent trusts, as a JSON array.
    //
    // An empty ring stores `"[]"`, NOT NULL — the opposite of
    // `quarantined_versions` above, and deliberately so. NULL has to keep
    // meaning "this agent did not tell us" (a ping reply, or a build that
    // predates the field), because the COALESCE below relies on it. If an
    // empty ring also stored NULL, the machine that most needs provisioning
    // would be indistinguishable from one that simply has not reported yet —
    // and the whole point of this column is to make that set enumerable.
    let command_keys_json = hb
        .command_keys
        .as_ref()
        .map(|kids| serde_json::to_string(kids).expect("serialising Vec<String> is infallible"));
    // The command protocols the agent can verify. Same storage rule as
    // `command_keys`: an empty set stores `"[]"`, NOT NULL, so "reports and
    // verifies nothing" stays apart from "did not say" (a ping reply, or a
    // build that predates the field), which is what the COALESCE below keeps.
    let command_protocols_json = hb.command_protocols.as_ref().map(|protocols| {
        serde_json::to_string(protocols).expect("serialising Vec<String> is infallible")
    });
    // Typed-deployment capability evidence (SPEC §2.13.6.3). Written ONLY by a
    // heartbeat that carries `deploy_capabilities`, and then as one unit taken
    // from that same heartbeat — the capability set together with the agent
    // version, protocols, keys, os and architecture it was reported alongside, plus the
    // report and backend receipt times used for freshness. A heartbeat that omits
    // the field (ping reply, older agent) leaves every evidence column exactly
    // as it was: it can neither refresh the evidence nor invent any. An empty
    // handler list is stored as such (`"handlers":[]`), NOT NULL, so "reports
    // nothing supported" stays distinct from "never reported". A report whose
    // heartbeat time is older than the stored one is ignored, so a reordered
    // delivery cannot roll the evidence back.
    let deploy_caps_json = hb
        .deploy_capabilities
        .as_ref()
        .map(|c| serde_json::to_string(c).expect("serialising capabilities is infallible"));
    let evidence_reported_ms = deploy_caps_json.as_ref().map(|_| hb.at.timestamp_millis());
    let evidence_received_s = deploy_caps_json
        .as_ref()
        .map(|_| chrono::Utc::now().timestamp());
    let evidence_protocols_json = hb
        .command_protocols
        .as_ref()
        .map(|p| serde_json::to_string(p).expect("serialising Vec<String> is infallible"));
    let evidence_keys_json = hb
        .command_keys
        .as_ref()
        .map(|k| serde_json::to_string(k).expect("serialising Vec<String> is infallible"));
    // #655: last signed-in account. COALESCE(excluded, agents) — the
    // OPPOSITE precedence to hostname/os_family below: a non-NULL value
    // the agent reports WINS, so a user switch is reflected on the next
    // heartbeat. But a NULL (a ping reply, or a pre-#655 / non-Windows
    // agent that doesn't report it) keeps whatever an earlier heartbeat
    // stored rather than clearing it — so the column doesn't flap to
    // blank between a real heartbeat and a cheap ping.
    sqlx::query(
        "INSERT INTO agents (
             pc_id, hostname, os_family, agent_version,
             last_heartbeat,
             agent_cpu_pct, agent_rss_bytes,
             agent_disk_read_bytes, agent_disk_written_bytes,
             quarantined_versions,
             last_logon_user, last_logon_display_name,
             command_keys, enforcing, command_protocols,
             deploy_capabilities, deploy_evidence_reported_at, deploy_evidence_received_at,
             deploy_evidence_agent_version, deploy_evidence_protocols, deploy_evidence_keys,
             deploy_evidence_os_family, agent_arch, deploy_evidence_agent_arch,
             updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(pc_id) DO UPDATE SET
             hostname                  = COALESCE(agents.hostname, excluded.hostname),
             os_family                 = COALESCE(agents.os_family, excluded.os_family),
             agent_version             = excluded.agent_version,
             last_heartbeat            = excluded.last_heartbeat,
             agent_cpu_pct             = excluded.agent_cpu_pct,
             agent_rss_bytes           = excluded.agent_rss_bytes,
             agent_disk_read_bytes     = excluded.agent_disk_read_bytes,
             agent_disk_written_bytes  = excluded.agent_disk_written_bytes,
             quarantined_versions      = excluded.quarantined_versions,
             last_logon_user           = COALESCE(excluded.last_logon_user, agents.last_logon_user),
             -- #655 follow-up: keep the display name PAIRED with the
             -- user. COALESCE'ing it independently would keep the
             -- PREVIOUS user's name when a new user with no display name
             -- signs in (claude #661). Update it whenever this beat
             -- reported a user (a real logon beat, not a ping) — even to
             -- NULL — and keep the stored value otherwise.
             last_logon_display_name   = CASE
                 WHEN excluded.last_logon_user IS NOT NULL
                     THEN excluded.last_logon_display_name
                 ELSE agents.last_logon_display_name
             END,
             -- COALESCE(excluded, agents), same precedence as last_logon_user:
             -- a ping reply reports NULL and must not erase what the last real
             -- heartbeat said. An empty ring arrives as an empty JSON array,
             -- which is not NULL, so revoking every key still overwrites --
             -- the one case where a cleared value has to survive.
             command_keys              = COALESCE(excluded.command_keys, agents.command_keys),
             -- #1250: same precedence, same reason. A ping reply reports NULL
             -- and must not erase it. `false` arrives as 0, which is not NULL,
             -- so a host that STOPS enforcing still overwrites -- the case that
             -- has to survive, because was-enforcing-now-is-not is what an
             -- emergency disable looks like, and what a wiped ring looks like.
             enforcing                 = COALESCE(excluded.enforcing, agents.enforcing),
             -- Same precedence: a ping reply reports NULL and must not erase
             -- the set the last real heartbeat reported.
             command_protocols         = COALESCE(excluded.command_protocols, agents.command_protocols),
             -- Evidence columns move together or not at all (see above).
             deploy_capabilities = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_capabilities ELSE agents.deploy_capabilities END,
             deploy_evidence_reported_at = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_reported_at ELSE agents.deploy_evidence_reported_at END,
             deploy_evidence_received_at = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_received_at ELSE agents.deploy_evidence_received_at END,
             deploy_evidence_agent_version = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_agent_version ELSE agents.deploy_evidence_agent_version END,
             deploy_evidence_protocols = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_protocols ELSE agents.deploy_evidence_protocols END,
             deploy_evidence_keys = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_keys ELSE agents.deploy_evidence_keys END,
             deploy_evidence_os_family = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_os_family ELSE agents.deploy_evidence_os_family END,
             agent_arch = COALESCE(excluded.agent_arch, agents.agent_arch),
             deploy_evidence_agent_arch = CASE WHEN excluded.deploy_capabilities IS NOT NULL AND (agents.deploy_evidence_reported_at IS NULL OR excluded.deploy_evidence_reported_at >= agents.deploy_evidence_reported_at) THEN excluded.deploy_evidence_agent_arch ELSE agents.deploy_evidence_agent_arch END,
             updated_at                = CURRENT_TIMESTAMP",
    )
    .bind(&hb.pc_id)
    .bind(&hb.hostname)
    .bind(&hb.os_family)
    .bind(&hb.agent_version)
    .bind(hb.at)
    .bind(hb.agent_cpu_pct)
    .bind(hb.agent_rss_bytes)
    .bind(hb.agent_disk_read_bytes)
    .bind(hb.agent_disk_written_bytes)
    .bind(quarantined_json)
    // #655 follow-up: bind the raw values (no ''→NULL here). The CASE
    // above pairs display with user; the API read-side normalises ''→
    // None for the display name so a no-display-name account falls back
    // to the login name without making the stored value sticky.
    .bind(&hb.last_logon_user)
    .bind(&hb.last_logon_display_name)
    .bind(command_keys_json)
    .bind(hb.enforcing)
    .bind(command_protocols_json)
    .bind(deploy_caps_json)
    .bind(evidence_reported_ms)
    .bind(evidence_received_s)
    .bind(deploy_caps_json_version(hb))
    .bind(evidence_protocols_json)
    .bind(evidence_keys_json)
    .bind(hb.deploy_capabilities.as_ref().and(hb.os_family.as_deref()))
    .bind(&hb.agent_arch)
    .bind(hb.deploy_capabilities.as_ref().and(hb.agent_arch.as_deref()))
    .execute(executor)
    .await?;
    Ok(())
}
