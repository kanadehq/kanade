use std::sync::Arc;

use async_nats::connection::State;
use kanade_shared::subject;
use kanade_shared::wire::{EffectiveConfig, Heartbeat};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

/// `COMPUTERNAME` on Windows, `HOSTNAME` on Unix-likes. Best-effort —
/// the heartbeat baseline is happier with `Some("PC-01")` than with
/// a panic when the env var is missing, so we shrug it off as
/// `None` and the backend backfills via inventory later.
fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
}

/// Most-recently signed-in account on this host, as
/// `(account_name, display_name)`. Read from the Windows `LogonUI`
/// registry key — `LastLoggedOnUser` is the `DOMAIN\sam` login name
/// the sign-in screen last used, `LastLoggedOnDisplayName` its
/// friendly name. Both survive logoff, so they stay populated even
/// when no one is signed in.
///
/// Unlike `hostname` / `os_family` (read once at startup), this is
/// re-read every tick: the signed-in user can change while the agent
/// runs and we want the heartbeat to track it. The cost is two
/// `RegQueryValue` calls — microseconds, far cheaper than the sysinfo
/// snapshot already taken each tick.
///
/// `read_hklm_value` returns `None` for missing values and on
/// non-Windows targets (where it's a stub), so both fields are simply
/// `None` off-Windows. See #655 for the Linux/macOS follow-up.
fn last_logon() -> (Option<String>, Option<String>) {
    const LOGON_UI: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\LogonUI";
    (
        kanade_shared::secrets::read_hklm_value(LOGON_UI, "LastLoggedOnUser"),
        kanade_shared::secrets::read_hklm_value(LOGON_UI, "LastLoggedOnDisplayName"),
    )
}

/// Per-process self-perf snapshot at this heartbeat tick. All `i64`
/// because sysinfo returns u64 but the wire schema (and the SQLite
/// columns the backend persists into) are i64 — clamped to i64::MAX
/// before serialisation so a wildly large value can't wrap.
#[derive(Default)]
struct SelfPerf {
    cpu_pct: Option<f64>,
    rss_bytes: Option<i64>,
    disk_read_bytes: Option<i64>,
    disk_written_bytes: Option<i64>,
}

/// Refresh self-process metrics via sysinfo and return the values
/// we care about.
///
/// On Windows the underlying APIs sysinfo reaches for are
/// `CreateToolhelp32Snapshot` + per-process `GetProcessMemoryInfo` /
/// `GetProcessIoCounters` (NOT WMI / NOT `NtQuerySystemInformation`).
/// Per-tick cost on a typical endpoint with a few hundred processes
/// is single-digit milliseconds; on hosts with thousands of processes
/// (Citrix / RDS) the Toolhelp snapshot itself scales with the
/// process table so the upper bound grows.
///
/// `is_first_tick` lets the caller suppress the always-zero CPU
/// sample sysinfo emits before it has two consecutive measurements
/// to diff: returning `cpu_pct: None` keeps the SPA's "no data yet"
/// dash for the first 30 s after agent restart instead of rendering
/// a misleading "0.0%" that looks like the agent is wedged.
/// `rss_bytes` / `disk_*_bytes` are valid from the first sample so
/// they get populated either way.
///
/// `disk_read_bytes` / `disk_written_bytes` are cumulative bytes
/// since process start. The wire schema serves them as absolute
/// values; clients that want a rate diff successive snapshots
/// themselves (the projector + API currently just store and
/// expose the absolute count).
fn refresh_self_perf(sys: &mut System, is_first_tick: bool) -> SelfPerf {
    let pid = Pid::from_u32(std::process::id());
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage(),
    );
    let Some(proc) = sys.process(pid) else {
        return SelfPerf::default();
    };
    let disk = proc.disk_usage();
    SelfPerf {
        cpu_pct: if is_first_tick {
            None
        } else {
            Some(proc.cpu_usage() as f64)
        },
        rss_bytes: Some(proc.memory().min(i64::MAX as u64) as i64),
        disk_read_bytes: Some(disk.total_read_bytes.min(i64::MAX as u64) as i64),
        disk_written_bytes: Some(disk.total_written_bytes.min(i64::MAX as u64) as i64),
    }
}

/// What this tick advertises for typed deployment: the handler only while the
/// worker and receiver are ready **and** the ring read for this tick holds a
/// key that verifies typed commands, so a key that arrives or leaves while the
/// Agent runs changes the advertisement at the next heartbeat.
fn deploy_capabilities(
    ready: bool,
    typed_command_keys: Vec<String>,
) -> kanade_shared::wire::DeployCapabilities {
    let mut capabilities =
        crate::deploy_handlers::capabilities(ready && !typed_command_keys.is_empty());
    capabilities.typed_command_keys = Some(typed_command_keys);
    capabilities
}

/// Heartbeat publisher loop. Cadence is taken from
/// [`EffectiveConfig::heartbeat_duration`] and updates live the
/// moment the config_supervisor pushes a new value on the watch
/// channel.
pub(crate) async fn heartbeat_loop(
    client: async_nats::Client,
    pc_id: String,
    agent_version: String,
    mut cfg_rx: watch::Receiver<EffectiveConfig>,
    // #1165: read once per tick for the trusted-key report. Shared with the
    // command paths so the heartbeat describes the ring those paths actually
    // use, including any reload they triggered.
    verifier: Arc<crate::command_verify::Verifier>,
    mut readiness: watch::Receiver<crate::deploy_handlers::State>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut cfg_open = true;
    let mut readiness_open = true;
    let mut current_dur = cfg_rx.borrow().heartbeat_duration();
    let mut ticker = tokio::time::interval(current_dur);
    // Read once at startup — neither hostname nor OS family changes
    // over the lifetime of an agent process.
    let hostname = hostname();
    let os_family = Some(std::env::consts::OS.to_string());
    // v0.37 Part 2: long-lived sysinfo System struct so the second-
    // and-subsequent CPU% reads are correctly diffed against the
    // prior sample (sysinfo computes CPU% from cumulative ticks —
    // a fresh System each tick would always report 0). The first
    // tick's CPU% is suppressed via `is_first_tick` so the SPA
    // doesn't show a fake "0.0%" between agent boot and the second
    // heartbeat 30 s later.
    let mut sys = System::new();
    let mut is_first_tick = true;
    // #582 Phase 2: read this PC's boot-sentinel quarantine once.
    // It's static over a healthy agent's lifetime — a rollback that
    // adds to it is performed by a DIFFERENT (crashing) binary that
    // isn't the one sending heartbeats — so a single startup read is
    // enough; any change lands on the next agent restart's first beat.
    let quarantined_versions = std::env::current_exe()
        .ok()
        .map(|exe| {
            kanade_shared::boot_sentinel::BootSentinel::new(
                &kanade_shared::default_paths::data_dir(),
                exe,
                agent_version.clone(),
            )
            .quarantined_versions()
        })
        .unwrap_or_default();
    info!(
        ?current_dur,
        ?hostname,
        ?os_family,
        ?quarantined_versions,
        "heartbeat loop scheduled",
    );

    loop {
        let next_report = async {
            tokio::select! {
                biased;
                _ = &mut stop => true,
                changed = readiness.changed(), if readiness_open => {
                    readiness_open = changed.is_ok();
                    false
                }
                _ = ticker.tick() => false,
            }
        };
        tokio::select! {
            stopping = next_report => {
                if stopping && client.connection_state() != State::Connected {
                    return;
                }
                let perf = refresh_self_perf(&mut sys, is_first_tick);
                is_first_tick = false;
                let (last_logon_user, last_logon_display_name) = last_logon();
                let keys = verifier.refresh_and_report();
                let deploy_ready = !stopping
                    && client.connection_state() == State::Connected
                    && readiness.borrow_and_update().ready();
                let capabilities = deploy_capabilities(deploy_ready, keys.typed_command_keys);
                let hb = Heartbeat {
                    agent_arch: Some(std::env::consts::ARCH.into()),
                    remote_viewing: Some(crate::remote_viewing_available()),
                    pc_id: pc_id.clone(),
                    at: chrono::Utc::now(),
                    agent_version: agent_version.clone(),
                    hostname: hostname.clone(),
                    os_family: os_family.clone(),
                    agent_cpu_pct: perf.cpu_pct,
                    agent_rss_bytes: perf.rss_bytes,
                    agent_disk_read_bytes: perf.disk_read_bytes,
                    agent_disk_written_bytes: perf.disk_written_bytes,
                    quarantined_versions: quarantined_versions.clone(),
                    last_logon_user,
                    last_logon_display_name,
                    // Always `Some`, even when empty / false: those are the
                    // states an operator has to act on, and omitting them would
                    // make them arrive looking like an agent too old to report.
                    // Refresh-then-report, not just report. The command path
                    // only re-reads the store when a command names a key it
                    // lacks, which never happens for a key that was *removed*
                    // — so without this, a revoked key would keep verifying
                    // until the agent restarted. See `refresh_and_report`; this
                    // interval is what bounds revocation latency.
                    //
                    // Report shell and typed key trust from one ring snapshot.
                    command_keys: Some(keys.command_keys),
                    enforcing: Some(keys.enforcing),
                    command_protocols: Some(kanade_shared::wire::supported_command_protocols()),
                    // An explicit empty report withdraws support and stays
                    // distinct from an agent too old to report capabilities.
                    deploy_capabilities: Some(capabilities),
                };
                let payload = match serde_json::to_vec(&hb) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(error = %e, "serialize heartbeat");
                        if stopping {
                            return;
                        }
                        continue;
                    }
                };
                if let Err(e) = client
                    .publish(subject::heartbeat(&pc_id), payload.into())
                    .await
                {
                    warn!(error = %e, "publish heartbeat");
                }
                if stopping {
                    if let Err(e) = client.flush().await {
                        warn!(error = %e, "flush deployment capability withdrawal");
                    }
                    return;
                }
            }
            res = cfg_rx.changed(), if cfg_open => {
                if res.is_err() {
                    cfg_open = false;
                    continue;
                }
                let new_dur = cfg_rx.borrow().heartbeat_duration();
                if new_dur != current_dur {
                    info!(
                        old = ?current_dur,
                        new = ?new_dur,
                        "heartbeat interval changed; rescheduling ticker",
                    );
                    current_dur = new_dur;
                    ticker = tokio::time::interval(current_dur);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_shared::wire::OPERATION_DEPLOY_CLI;

    #[test]
    fn typed_deployment_is_advertised_only_with_a_typed_command_key() {
        let obs = tempfile::tempdir().unwrap();
        let (signer, _) = crate::native_install::acquire::binding::test_support::backend_signer();
        let keyed = crate::command_verify::Verifier::trusting_for_test(
            "PC1",
            obs.path().to_path_buf(),
            signer.kid(),
            &signer.verifying_key(),
            true,
        );
        let keyless = crate::command_verify::Verifier::from_raw_ring_for_test(
            "PC1",
            obs.path().to_path_buf(),
            "[]".into(),
            true,
        );
        let none = deploy_capabilities(true, keyless.refresh_and_report().typed_command_keys);
        assert!(none.handlers.is_empty());
        assert_eq!(none.typed_command_keys, Some(vec![]));

        let keys = keyed.refresh_and_report().typed_command_keys;
        assert_eq!(keys.len(), 1);
        assert!(deploy_capabilities(false, keys.clone()).handlers.is_empty());
        let advertised = deploy_capabilities(true, keys.clone());
        assert_eq!(advertised.typed_command_keys, Some(keys));
        match crate::native_install::acquire::host_target() {
            Some(host) => {
                let (os, arch, _) = host.platform();
                assert!(advertised.supports(OPERATION_DEPLOY_CLI, os, arch));
            }
            None => assert!(advertised.handlers.is_empty()),
        }
    }
}
