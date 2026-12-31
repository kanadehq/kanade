//! Windows Service Control Manager (SCM) integration.
//!
//! Without this, running the agent under `sc.exe create … binPath=
//! "<exe>"` boots the process but never calls
//! `StartServiceCtrlDispatcher`, so SCM times out after 30 s and
//! marks the service "did not respond" (Event ID 7009). With it,
//! the agent registers a control handler, transitions to Running,
//! and blocks until SCM sends Stop / Shutdown — at which point the
//! tokio runtime is signalled, the agent shuts down, and we report
//! Stopped back to SCM.
//!
//! Self-update's `std::process::exit(64)` still works because
//! `sc.exe failure` + `failureflag 1` (configured by
//! deploy-agent.ps1) treat any non-zero exit — including those
//! that bypass the status-Stopped transition — as a recoverable
//! failure and restart the service. The atomic swap from
//! self_update.rs places the new binary at the same path SCM uses,
//! so the restart runs the new build.

#![cfg(target_os = "windows")]

use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use windows_service::define_windows_service;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
    ServiceType, SessionChangeReason,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;

const SERVICE_NAME: &str = "KanadeAgent";
const SERVICE_TYPE: ServiceType = ServiceType::OWN_PROCESS;
/// #500: the whole stop, from the SCM request to Stopped, so a stop never
/// takes longer than before.
const STOP_BUDGET: Duration = Duration::from_secs(5);
/// The share of `STOP_BUDGET` that `run_agent` may spend draining the
/// publisher trust worker; the runtime teardown keeps the rest.
const DRAIN_BUDGET: Duration = Duration::from_secs(3);

static STOP: AtomicBool = AtomicBool::new(false);
static STOP_NOTIFY: Notify = Notify::const_new();
static DRAINING: AtomicBool = AtomicBool::new(false);

/// Called by `run_agent` right before it joins the publisher trust worker.
/// Without it — sync disabled, or a stop that arrives before `run_agent`
/// reaches its final wait — the SCM stop cancels `run_agent` at once.
pub(crate) fn draining() {
    DRAINING.store(true, Ordering::SeqCst);
}

/// Resolves once the SCM has asked this service to stop; never in console
/// mode. The control handler runs on the SCM dispatcher thread, which only
/// sets the flag and wakes the waiters.
pub(crate) async fn stop_requested() {
    loop {
        let notified = STOP_NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if STOP.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Try connecting to SCM. Returns `Ok(())` after a clean Service
/// dispatcher round-trip (service started, SCM sent Stop, we
/// returned). Returns `Err` with `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT`
/// (Win32 1063) when we're not running under SCM at all — callers
/// take that as a signal to fall back to console mode.
pub fn try_run_as_service() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

/// Best-effort classifier for the "we're not under SCM" case so
/// main.rs can fall back to console mode without panicking on
/// other errors (which usually indicate a real misconfig).
pub fn is_not_under_scm(err: &windows_service::Error) -> bool {
    match err {
        windows_service::Error::Winapi(io) => io.raw_os_error() == Some(1063),
        _ => false,
    }
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service() {
        // No stdout/stderr reaches the operator under SCM; the
        // best we can do is record into the existing tracing
        // subscriber if it's already up.
        tracing::error!(error = %e, "service_main exited with error");
    }
}

fn run_service() -> windows_service::Result<()> {
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                STOP.store(true, Ordering::SeqCst);
                STOP_NOTIFY.notify_waiters();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            // #418 event triggers: map the relevant WTS session-change
            // reasons to `on:` triggers and signal the local scheduler.
            // `SessionLogon` is an interactive-session user logon (console
            // / RDP / auto-logon; NOT service / network / batch — those
            // create no WTS session); `SessionLock` / `SessionUnlock` are
            // the workstation lock / unlock. Other reasons
            // (Connect/Disconnect/...) are intentionally ignored here but
            // acknowledged (NoError) so the SCM stays happy.
            ServiceControl::SessionChange(param) => {
                use kanade_shared::manifest::OnTrigger;
                let trigger = match param.reason {
                    SessionChangeReason::SessionLogon => Some(OnTrigger::Logon),
                    SessionChangeReason::SessionLock => Some(OnTrigger::Lock),
                    SessionChangeReason::SessionUnlock => Some(OnTrigger::Unlock),
                    _ => None,
                };
                if let Some(t) = trigger {
                    crate::local_scheduler::notify_session_event(t);
                    // #647: re-surface an emergency that arrived while no user
                    // was signed in, now that someone has logged on. `OnTrigger`
                    // is `Copy`, so the scheduler signal above still owns its
                    // value.
                    crate::klp::emergency_notify::on_session_event(t);
                }
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;

    status_handle.set_service_status(ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    // Build a multi-thread tokio runtime and drive run_agent against the
    // stop request. `agent` is polled first, so when a stop wakes both,
    // run_agent has already announced a drain if it has one. Then it is
    // awaited for at most DRAIN_BUDGET; otherwise it is cancelled at once.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            tracing::error!(error = %e, "build tokio runtime");
            windows_service::Error::Winapi(e)
        })?;

    let (failed, deadline) = runtime.block_on(async {
        let agent = crate::run_agent();
        tokio::pin!(agent);
        let (result, deadline) = tokio::select! {
            biased;
            result = &mut agent => (result, Instant::now() + STOP_BUDGET),
            () = stop_requested() => {
                tracing::info!("SCM stop received; agent shutting down");
                let stopped = Instant::now();
                let result = if DRAINING.load(Ordering::SeqCst) {
                    tokio::time::timeout(DRAIN_BUDGET, &mut agent)
                        .await
                        .unwrap_or(Ok(()))
                } else {
                    Ok(())
                };
                (result, stopped + STOP_BUDGET)
            }
        };
        let failed = match result {
            Err(e) => {
                tracing::error!(error = %e, "run_agent exited with error");
                true
            }
            Ok(()) => false,
        };
        (failed, deadline)
    });

    // #500: bound the runtime teardown. `Runtime::drop` blocks until
    // spawn_blocking tasks finish — a `run_as: user` child parked in
    // WaitForSingleObject(..., INFINITE) (process_as_user.rs's
    // blocking reader/waiter threads) would otherwise hang the SCM
    // stop transition indefinitely. The rest of the stop budget gives
    // in-flight DB/NATS writes a fair chance; stragglers are abandoned
    // to process exit.
    runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));

    status_handle.set_service_status(ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        // #500: a run_agent failure must exit NON-zero — the whole
        // recovery story is `sc.exe failure` + `failureflag 1`
        // restarting the service on failure exits (that's how
        // self-update's exit(64) works). Win32(0) reads as an
        // intentional stop, so a config/boot-path error silently
        // left the endpoint agent-less until a human intervened.
        exit_code: if failed {
            ServiceExitCode::ServiceSpecific(1)
        } else {
            ServiceExitCode::Win32(0)
        },
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    Ok(())
}
