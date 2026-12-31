//! Windows-only spawn path for `run_as: user` / `run_as: system_gui`
//! (v0.21). The default `system` path stays on tokio::process — only
//! when the operator opts in does the agent walk the WTS token dance
//! below.
//!
//! Flow:
//!
//! 1. Pick the active console session via `WTSGetActiveConsoleSessionId`.
//!    No console user → fail fast with a clear error.
//! 2. Acquire a primary token:
//!    * `RunAs::User` → `WTSQueryUserToken(session)` — the user's
//!      filtered (UAC-LIM when they're admin) primary token.
//!    * `RunAs::SystemGui` → `OpenProcessToken(GetCurrentProcess())`
//!      (= the agent's LocalSystem token) → `DuplicateTokenEx` →
//!      `SetTokenInformation(TokenSessionId, ...)` so the spawned
//!      process lives in the user's session while keeping SYSTEM
//!      privileges. PsExec `-i -s` pattern.
//! 3. Create stdout/stderr pipes with the child-end inheritable.
//! 4. Build a user-environment block via `CreateEnvironmentBlock`.
//! 5. `CreateProcessAsUserW` with the token + STARTUPINFOEX carrying
//!    an explicit handle list (no cross-job pipe inheritance).
//! 6. Close the parent's copy of the child-end handles so EOF
//!    propagates when the child exits.
//! 7. Poll pipes on dedicated threads, reading only available bytes;
//!    stop capture after the host exits plus a bounded drain grace.
//! 8. Poll `WaitForSingleObject` on another thread; the outer async
//!    layer races it against kill + timeout and terminates the Job tree.
//!
//! Every `unsafe` is concentrated here so the rest of the agent
//! stays plain Rust.

#![cfg(target_os = "windows")]

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use kanade_shared::wire::{Command, RunAs, Shell};
use tokio::sync::oneshot;
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityImpersonation, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::ReadFile;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    DETACHED_PROCESS, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::System::Threading::{
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTUPINFOEXW,
    UpdateProcThreadAttribute,
};
use windows::core::PWSTR;

use crate::job_object::JobObject;
use crate::live_tail::LiveTail;
use crate::output_cap::{CappedOutput, MAX_CAPTURE_BYTES};
use crate::process::ExecOutcome;

pub async fn run_command_in_user_session(
    cmd: &Command,
    run_as: RunAs,
    timeout: Duration,
    mut kill: oneshot::Receiver<()>,
    live: Option<Arc<LiveTail>>,
    start_deadline: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<ExecOutcome> {
    debug_assert!(matches!(run_as, RunAs::User | RunAs::SystemGui));

    let (cmd_line, _launch) = build_command_line(cmd)?;
    let cwd = cmd.cwd.clone();
    // 1) Spawn on a blocking thread (Win32 dance is sync).
    //    `_launch` (if any) stays in scope here until this fn
    //    returns; PowerShell parses both staged files at spawn
    //    time so they only need to live across `spawn_native`.
    let SpawnHandles {
        process,
        job,
        stdout_read,
        stderr_read,
    } = tokio::task::spawn_blocking(move || {
        spawn_native(&cmd_line, run_as, cwd.as_deref(), start_deadline)
    })
    .await
    .map_err(|e| anyhow!("spawn-blocking join: {e}"))??;
    let process = Arc::new(process);

    // 2) Pipe drain on dedicated threads (anonymous pipes are
    //    blocking-only on Windows). Each chunk is mirrored to the
    //    live-tail ring (when present) as it's read, so the
    //    `job.tail.<pc_id>` handler can serve a running user-session
    //    job's output just like the default `system` path.
    let (capture_stop, stop) = tokio::sync::watch::channel(false);
    let out_stop = stop.clone();
    let live_out = live.clone();
    let stdout_task = tokio::task::spawn_blocking(move || {
        read_to_string(stdout_read, live_out, Stream::Stdout, out_stop)
    });
    let live_err = live.clone();
    let stderr_task = tokio::task::spawn_blocking(move || {
        read_to_string(stderr_read, live_err, Stream::Stderr, stop)
    });

    // 3) Poll for completion on a dedicated thread. The stop channel
    //    also releases this worker if termination fails or the caller drops.
    let process_for_wait = process.clone();
    let (wait_stop, wait_rx) = tokio::sync::watch::channel(false);
    let mut wait =
        tokio::task::spawn_blocking(move || wait_native(process_for_wait.raw(), wait_rx));

    let wait_outcome: WaitOutcome = tokio::select! {
        biased;
        _ = &mut kill => {
            info!(target: "kanade_agent::process_as_user", "kill arm fired — terminating job tree");
            terminate_tree(&job, process.raw());
            // wait should return imminently; if not we still record Killed.
            let _ = wait_stop.send(true);
            let _ = (&mut wait).await;
            WaitOutcome::Killed
        }
        _ = tokio::time::sleep(timeout) => {
            info!(target: "kanade_agent::process_as_user", "timeout arm fired — terminating job tree");
            terminate_tree(&job, process.raw());
            let _ = wait_stop.send(true);
            let _ = (&mut wait).await;
            WaitOutcome::Timeout
        }
        res = &mut wait => {
            res.map_err(|e| anyhow!("wait spawn-blocking join: {e}"))??
        }
    };

    let (stdout, stderr) =
        crate::process::finish_capture(stdout_task, stderr_task, capture_stop).await?;

    Ok(match wait_outcome {
        WaitOutcome::Completed(code) => ExecOutcome::Completed {
            exit_code: code,
            stdout,
            stderr,
        },
        WaitOutcome::Killed => ExecOutcome::Killed { stdout, stderr },
        WaitOutcome::Timeout => ExecOutcome::Timeout { stdout, stderr },
    })
}

// ── Internal types ────────────────────────────────────────────────

struct SpawnHandles {
    process: SafeHandle,
    /// The Job the host + its descendants were assigned to. `None`
    /// when Job creation/assignment failed — the caller then falls
    /// back to single-process `TerminateProcess`.
    job: Option<JobObject>,
    stdout_read: OwnedHandle,
    stderr_read: OwnedHandle,
}

enum WaitOutcome {
    Completed(i32),
    Killed,
    Timeout,
}

/// RAII HANDLE that CloseHandle's on drop. Use only for Win32
/// process / token handles — pipe handles go through `OwnedHandle`
/// (std-compat) so we can write to them as files.
pub(crate) struct SafeHandle(HANDLE);
impl SafeHandle {
    pub(crate) fn new(h: HANDLE) -> Self {
        Self(h)
    }
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}
impl Drop for SafeHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = INVALID_HANDLE_VALUE;
        }
    }
}
// SAFETY: HANDLE is a kernel-table index, safe to use across threads.
// SafeHandle wraps it with an exclusive owner via Arc / Drop, so
// double-close is impossible.
unsafe impl Send for SafeHandle {}
unsafe impl Sync for SafeHandle {}

// ── Synchronous Win32 building blocks ─────────────────────────────

fn spawn_native(
    cmd_line: &[u16],
    run_as: RunAs,
    cwd: Option<&str>,
    start_deadline: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<SpawnHandles> {
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            bail!("no active console session — run_as: user / system_gui needs a logged-in user");
        }

        let token = acquire_token(run_as, session)?;

        let (stdout_read, stdout_write) = make_inheritable_pipe()?;
        let (stderr_read, stderr_write) = make_inheritable_pipe()?;

        let mut env_block: *mut core::ffi::c_void = std::ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env_block, Some(token.raw()), false).is_ok();
        if !env_ok {
            warn!(
                target: "kanade_agent::process_as_user",
                "CreateEnvironmentBlock failed; child inherits the agent's env",
            );
        }
        let env_guard = EnvBlockGuard(if env_ok {
            env_block
        } else {
            std::ptr::null_mut()
        });

        let handles = [
            HANDLE(stdout_write.as_raw_handle_value()),
            HANDLE(stderr_write.as_raw_handle_value()),
        ];
        let attributes = InheritedHandles::new(&handles)?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdOutput = handles[0];
        si.StartupInfo.hStdError = handles[1];
        si.lpAttributeList = attributes.raw();

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let mut cmd_buf: Vec<u16> = cmd_line.to_vec();
        // CREATE_SUSPENDED so we can assign the process to a Job
        // Object BEFORE it runs a single instruction — that makes the
        // Job capture race-free (no descendant can be spawned, and
        // thus escape the Job, until we ResumeThread below).
        let flags = CREATE_UNICODE_ENVIRONMENT
            | CREATE_NO_WINDOW
            | CREATE_SUSPENDED
            | EXTENDED_STARTUPINFO_PRESENT;

        // CreateProcessAsUserW's lpCurrentDirectory wants a
        // NUL-terminated wide string or NULL (= inherit parent's cwd).
        // v0.21.2: expand `~` / `%FOO%` against the user's token so
        // operators can write `~\src\foo` and get `C:\Users\<user>\
        // src\foo`. Failure to expand falls back to the raw string
        // with a warning — better than refusing to spawn.
        let cwd_expanded: Option<String> = cwd.filter(|s| !s.is_empty()).map(|s| {
            match crate::cwd_expand::expand(s, token.raw()) {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        target: "kanade_agent::process_as_user",
                        error = %e,
                        raw_cwd = %s,
                        "cwd expansion failed; using raw value",
                    );
                    s.to_string()
                }
            }
        });
        let cwd_wide: Option<Vec<u16>> = cwd_expanded.as_deref().map(|s| {
            let mut v: Vec<u16> = s.encode_utf16().collect();
            v.push(0);
            v
        });
        let cwd_pwstr = match &cwd_wide {
            Some(v) => PWSTR(v.as_ptr() as *mut _),
            None => PWSTR::null(),
        };

        // The last point before the process exists. Waiting for a blocking
        // thread, acquiring the token, building the environment and expanding
        // the cwd can each take long enough to carry a command past its start
        // deadline, so it is checked here and not earlier. The guards above
        // release everything on this early return.
        crate::process::ensure_start_deadline(start_deadline)?;

        let result = CreateProcessAsUserW(
            Some(token.raw()),
            PWSTR::null(),
            Some(PWSTR(cmd_buf.as_mut_ptr())),
            None,
            None,
            true,
            flags,
            Some(env_guard.0 as *const _ as _),
            cwd_pwstr,
            &si.StartupInfo,
            &mut pi,
        );
        if let Err(e) = result {
            bail!(
                "CreateProcessAsUserW failed: {e:?} (Win32 err {:?})",
                GetLastError(),
            );
        }

        // Assign the (still-suspended) process to a Job Object so a
        // later kill/timeout can terminate the whole tree at once. A
        // failure here degrades to single-process TerminateProcess
        // (job = None) rather than refusing to spawn — better a
        // narrower kill than no run at all.
        let job = match JobObject::assign_handle(pi.hProcess) {
            Ok(j) => Some(j),
            Err(e) => {
                warn!(
                    target: "kanade_agent::process_as_user",
                    error = %e,
                    "job object assign failed; kill falls back to single-process terminate",
                );
                None
            }
        };

        // Release the suspended main thread now that the Job is in
        // place. ResumeThread returns (DWORD)-1 on failure; if that
        // ever happens the child would be wedged suspended forever, so
        // tear down whatever we created and bail rather than leak a
        // frozen process + its pipes.
        if ResumeThread(pi.hThread) == u32::MAX {
            let err = GetLastError();
            let _ = CloseHandle(pi.hThread);
            if let Some(j) = &job {
                j.terminate();
            } else {
                let _ = TerminateProcess(pi.hProcess, 1);
            }
            let _ = CloseHandle(pi.hProcess);
            bail!("ResumeThread failed (Win32 err {err:?})");
        }
        let _ = CloseHandle(pi.hThread);

        // Drop parent's copy of child-end handles so the child's exit
        // closes the pipe and our ReadFile returns 0 bytes (EOF).
        drop(stdout_write);
        drop(stderr_write);

        Ok(SpawnHandles {
            process: SafeHandle::new(pi.hProcess),
            job,
            stdout_read,
            stderr_read,
        })
    }
}

unsafe fn acquire_token(run_as: RunAs, session: u32) -> Result<SafeHandle> {
    unsafe {
        match run_as {
            RunAs::User => {
                let mut tok = HANDLE::default();
                WTSQueryUserToken(session, &mut tok).map_err(|e| {
                    anyhow!(
                        "WTSQueryUserToken(session={session}) failed: {e:?} — \
                     run_as: user usually needs the agent running as LocalSystem"
                    )
                })?;
                Ok(SafeHandle::new(tok))
            }
            RunAs::SystemGui => {
                let mut self_tok = HANDLE::default();
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE
                        | TOKEN_ASSIGN_PRIMARY
                        | TOKEN_QUERY
                        | TOKEN_ADJUST_DEFAULT
                        | TOKEN_ADJUST_SESSIONID
                        | TOKEN_ADJUST_PRIVILEGES,
                    &mut self_tok,
                )
                .map_err(|e| anyhow!("OpenProcessToken (self) failed: {e:?}"))?;
                let self_tok = SafeHandle::new(self_tok);

                let mut dup = HANDLE::default();
                DuplicateTokenEx(
                    self_tok.raw(),
                    TOKEN_ASSIGN_PRIMARY
                        | TOKEN_DUPLICATE
                        | TOKEN_QUERY
                        | TOKEN_ADJUST_DEFAULT
                        | TOKEN_ADJUST_SESSIONID
                        | TOKEN_ADJUST_PRIVILEGES,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut dup,
                )
                .map_err(|e| anyhow!("DuplicateTokenEx failed: {e:?}"))?;
                let dup = SafeHandle::new(dup);

                let session_arg = session;
                SetTokenInformation(
                    dup.raw(),
                    TokenSessionId,
                    &session_arg as *const _ as _,
                    std::mem::size_of::<u32>() as u32,
                )
                .map_err(|e| {
                    anyhow!(
                        "SetTokenInformation(TokenSessionId={session_arg}) failed: {e:?} — \
                     run_as: system_gui needs LocalSystem privileges (SE_TCB_NAME), \
                     which the agent only has when running as the prod KanadeAgent service"
                    )
                })?;
                Ok(dup)
            }
            RunAs::System => unreachable!("System variant should never reach this module"),
        }
    }
}

/// Restrict each concurrent launch to its own write handles. With blanket
/// inheritance, launcher A can inherit B's pipes while B is spawning; clearing
/// inheritance on A's STDOUT/STDERR later cannot repair those unrelated handles.
/// The referenced handles must outlive this attribute list.
struct InheritedHandles<'a> {
    storage: Vec<usize>,
    _handles: &'a [HANDLE],
}

impl<'a> InheritedHandles<'a> {
    fn new(handles: &'a [HANDLE]) -> Result<Self> {
        unsafe {
            let mut size = 0;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
            if size == 0 {
                bail!("InitializeProcThreadAttributeList returned no allocation size");
            }
            let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
            let raw = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(raw), 1, None, &mut size)?;
            let list = Self {
                storage,
                _handles: handles,
            };
            UpdateProcThreadAttribute(
                list.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                std::mem::size_of_val(handles),
                None,
                None,
            )?;
            Ok(list)
        }
    }

    fn raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_ptr().cast_mut().cast())
    }
}

impl Drop for InheritedHandles<'_> {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.raw());
        }
    }
}

fn make_inheritable_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    unsafe {
        let mut sa: SECURITY_ATTRIBUTES = std::mem::zeroed();
        sa.nLength = std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32;
        sa.bInheritHandle = true.into();
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        CreatePipe(&mut read, &mut write, Some(&sa), 0)
            .map_err(|e| anyhow!("CreatePipe failed: {e:?}"))?;
        let read = OwnedHandle::from_raw_handle(read.0 as _);
        let write = OwnedHandle::from_raw_handle(write.0 as _);
        // Only the parent may consume output.
        SetHandleInformation(
            HANDLE(read.as_raw_handle_value()),
            HANDLE_FLAG_INHERIT.0,
            Default::default(),
        )?;
        Ok((read, write))
    }
}

trait HandleAsRaw {
    fn as_raw_handle_value(&self) -> *mut core::ffi::c_void;
}
impl HandleAsRaw for OwnedHandle {
    fn as_raw_handle_value(&self) -> *mut core::ffi::c_void {
        use std::os::windows::io::AsRawHandle;
        self.as_raw_handle()
    }
}

/// Which captured stream a chunk belongs to — selects the live-tail
/// ring it gets mirrored into.
#[derive(Clone, Copy, Debug)]
enum Stream {
    Stdout,
    Stderr,
}

/// Drain a child pipe to a `String`, mirroring each chunk to the live
/// ring as it arrives. Returns `(decoded, partial_error)` with the same
/// contract as `process.rs::drain_to_string`: a non-EOF `ReadFile`
/// failure (broken child, partial read) keeps the bytes read so far and
/// surfaces the error so the caller can warn + annotate stderr, instead
/// of dropping it silently.
fn read_to_string(
    handle: OwnedHandle,
    live: Option<Arc<LiveTail>>,
    stream: Stream,
    stop: tokio::sync::watch::Receiver<bool>,
) -> (String, Option<anyhow::Error>) {
    // Bounded exactly as `process.rs::drain_to_string` is — same rule, one
    // implementation, so the two capture paths cannot drift on what a run is
    // allowed to produce (#1320).
    let mut buf = CappedOutput::new(MAX_CAPTURE_BYTES);
    let mut chunk = [0u8; 4096];
    let mut err: Option<anyhow::Error> = None;
    let raw = handle.as_raw_handle_value();
    loop {
        if stop.has_changed().unwrap_or(true) {
            err = Some(anyhow!(
                "output drain deadline reached; a descendant may still hold the pipe"
            ));
            break;
        }
        // This handle has exactly one reader. Read only available bytes:
        // aborting spawn_blocking cannot cancel a blocked ReadFile.
        let mut available = 0;
        if let Err(e) =
            unsafe { PeekNamedPipe(HANDLE(raw), None, 0, None, Some(&mut available), None) }
        {
            if unsafe { GetLastError() } != ERROR_BROKEN_PIPE {
                err = Some(anyhow!("PeekNamedPipe failed: {e}"));
            }
            break;
        }
        if available == 0 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let count = (available as usize).min(chunk.len());
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                HANDLE(raw),
                Some(&mut chunk[..count]),
                Some(&mut read),
                None,
            )
        };
        if let Err(e) = ok {
            // ERROR_BROKEN_PIPE is the normal EOF once the child closes
            // its write end of the anonymous pipe — not a failure.
            // Anything else (e.g. a partial read on a crashed child) is
            // real: keep the partial capture and report it.
            let code = unsafe { GetLastError() };
            if code != ERROR_BROKEN_PIPE {
                err = Some(anyhow!("ReadFile failed: {e} (Win32 {code:?})"));
            }
            break;
        }
        if read == 0 {
            break;
        }
        let slice = &chunk[..read as usize];
        buf.push(slice);
        // Mirror to the live ring as the bytes arrive (the final
        // `from_utf8_lossy` of the whole buffer below is unchanged).
        if let Some(lt) = &live {
            match stream {
                Stream::Stdout => lt.push_stdout(slice),
                Stream::Stderr => lt.push_stderr(slice),
            }
        }
    }
    if buf.truncated() {
        warn!(
            stream = ?stream,
            bytes_written = buf.total(),
            kept = MAX_CAPTURE_BYTES,
            "output exceeded the capture cap and was truncated"
        );
    }
    (buf.finish(), err)
}

fn wait_native(process: HANDLE, stop: tokio::sync::watch::Receiver<bool>) -> Result<WaitOutcome> {
    unsafe {
        let r = loop {
            let r = WaitForSingleObject(process, 50);
            if r != windows::Win32::Foundation::WAIT_TIMEOUT {
                break r;
            }
            if stop.has_changed().unwrap_or(true) {
                bail!("process wait cancelled");
            }
        };
        if r == WAIT_OBJECT_0 {
            let mut code: u32 = 0;
            GetExitCodeProcess(process, &mut code)
                .map_err(|e| anyhow!("GetExitCodeProcess failed: {e:?}"))?;
            Ok(WaitOutcome::Completed(code as i32))
        } else {
            Err(anyhow!(
                "WaitForSingleObject returned {r:?} (Win32 err {:?})",
                GetLastError()
            ))
        }
    }
}

/// Kill the child on kill/timeout. Prefers the Job Object (whole
/// tree — host + every descendant) so an orphaned grandchild can't
/// keep the stdout/stderr pipes open and wedge the drain. Falls back
/// to single-process `TerminateProcess` only when no Job was assigned.
fn terminate_tree(job: &Option<JobObject>, process: HANDLE) {
    if let Some(j) = job {
        j.terminate();
    } else {
        terminate(process);
    }
}

fn terminate(process: HANDLE) {
    unsafe {
        if let Err(e) = TerminateProcess(process, 1) {
            warn!(
                target: "kanade_agent::process_as_user",
                "TerminateProcess failed: {e:?}",
            );
        }
    }
}

struct EnvBlockGuard(*mut core::ffi::c_void);
impl Drop for EnvBlockGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

fn build_command_line(
    cmd: &Command,
) -> Result<(Vec<u16>, Option<crate::process::TempPowerShellLaunch>)> {
    // PowerShell launcher pattern (see
    // `crate::process::TempPowerShellLaunch` for the rationale):
    // - The launcher carries the UTF-8 console-encoding prelude
    //   (#43, ja-JP / DE / KR / CN users get clean stdout instead
    //   of CP932 / OEM bytes).
    // - The launcher invokes the user script via `&` so the user
    //   script's `[CmdletBinding()] / param(...)` headers stay at
    //   the top of their physical file (PowerShell rejects them
    //   anywhere else).
    // - Staging dir is `%ProgramData%/Kanade/agent-scripts-<uuid>/`
    //   which inherits "Users: Read & execute" — important here
    //   because the agent (LocalSystem) writes the file but the
    //   child runs as the user, and `C:\Windows\Temp` would block
    //   the child's read.
    let mut launch: Option<crate::process::TempPowerShellLaunch> = None;
    let path_owned: String;
    let (program, args): (&str, Vec<&str>) = match cmd.shell {
        Shell::Powershell => {
            let staged = crate::process::TempPowerShellLaunch::stage(&cmd.script)?;
            path_owned = staged.launcher_path().to_string_lossy().into_owned();
            launch = Some(staged);
            (
                "powershell.exe",
                vec![
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    path_owned.as_str(),
                ],
            )
        }
        Shell::Cmd => ("cmd.exe", vec!["/C", &cmd.script]),
        Shell::Pwsh => {
            // PowerShell 7 in the user session. Same launcher as
            // Windows PowerShell; only the host binary differs. This is
            // the Windows path, so `-ExecutionPolicy Bypass` still
            // applies (pwsh honors execution policy on Windows).
            let staged = crate::process::TempPowerShellLaunch::stage(&cmd.script)?;
            path_owned = staged.launcher_path().to_string_lossy().into_owned();
            launch = Some(staged);
            (
                "pwsh.exe",
                vec![
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    path_owned.as_str(),
                ],
            )
        }
        // `sh` in an interactive Windows user session is an unusual but
        // valid combination (e.g. a git-bash `sh.exe` on PATH). Inline
        // like Cmd; if `sh.exe` isn't present the spawn fails with a
        // clear error, same as any missing host.
        Shell::Sh => ("sh.exe", vec!["-c", &cmd.script]),
    };
    let mut full = OsString::from(program);
    for a in args {
        full.push(" ");
        full.push("\"");
        let escaped = a.replace('"', "\\\"");
        full.push(&escaped);
        full.push("\"");
    }
    let mut wide: Vec<u16> = full.encode_wide().collect();
    wide.push(0);
    Ok((wide, launch))
}

/// Launch a GUI process **detached** in the active console session, as
/// the logged-in user (Phase E emergency fallback, #102). Fire-and-forget:
/// no stdio pipes, no wait, no job object — the agent only needs to
/// *start* the Client App (which then shows its own toast and stays
/// hidden until clicked); it doesn't capture output or manage the
/// child's lifetime.
///
/// Mirrors the `RunAs::User` token path of [`run_command_in_user_session`]
/// but strips everything that path needs for capture / kill / timeout,
/// leaving the minimal "start it in the user's interactive session"
/// core. `DETACHED_PROCESS` + `lpDesktop = winsta0\\default` so the
/// child belongs to the interactive desktop (its window can appear when
/// the user clicks the toast) without the agent owning a console.
///
/// Errors when there's no console user or the spawn fails; the caller
/// logs and moves on (a missing fallback must not break anything).
pub(crate) fn launch_detached_in_user_session(
    exe: &std::path::Path,
    args: &[&str],
) -> anyhow::Result<()> {
    // SAFETY: every Win32 call is checked; the token / env block are
    // freed via RAII; the command-line and desktop buffers outlive the
    // CreateProcessAsUserW call; both returned handles are closed.
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            bail!("no active console session (no logged-in user)");
        }
        let token = acquire_token(RunAs::User, session)?;

        // Mutable, NUL-terminated wide command line. Each token is quoted
        // and escaped per `CommandLineToArgvW` rules: a run of N
        // backslashes before a `"` becomes 2N+1 (so the quote is
        // literal), and a trailing run before the closing quote becomes
        // 2N (so a path like `C:\dir\` doesn't escape the quote). Our only
        // args today are an exe path + a UUID, but the helper is general.
        let mut cmd = String::new();
        push_quoted_arg(&mut cmd, &exe.to_string_lossy());
        for a in args {
            cmd.push(' ');
            push_quoted_arg(&mut cmd, a);
        }
        let mut cmd_buf: Vec<u16> = cmd.encode_utf16().collect();
        cmd_buf.push(0);

        let mut env_block: *mut core::ffi::c_void = std::ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env_block, Some(token.raw()), false).is_ok();
        if !env_ok {
            warn!(
                target: "kanade_agent::process_as_user",
                "CreateEnvironmentBlock failed; client inherits the agent's env",
            );
        }
        // Reuse the file-level RAII guard (identical to a local one).
        let env_guard = EnvBlockGuard(if env_ok {
            env_block
        } else {
            std::ptr::null_mut()
        });

        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().collect();
        desktop.push(0);
        si.lpDesktop = PWSTR(desktop.as_mut_ptr());

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let flags = CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS;
        let env_ptr = if env_guard.0.is_null() {
            None
        } else {
            Some(env_guard.0 as *const _ as _)
        };

        CreateProcessAsUserW(
            Some(token.raw()),
            PWSTR::null(),
            Some(PWSTR(cmd_buf.as_mut_ptr())),
            None,
            None,
            false, // bInheritHandles = FALSE — no pipes to inherit.
            flags,
            env_ptr,
            PWSTR::null(), // inherit the agent's cwd (irrelevant for a GUI app)
            &si,
            &mut pi,
        )
        .map_err(|e| {
            anyhow!(
                "CreateProcessAsUserW(client) failed: {e:?} (Win32 {:?})",
                GetLastError(),
            )
        })?;

        // Fire-and-forget: drop both handles, never wait on the GUI.
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
        Ok(())
    }
}

/// Append one argument to a Windows command line, quoted and escaped per
/// the `CommandLineToArgvW` rules: a run of N backslashes immediately
/// before a `"` is doubled and a `\` added (2N+1) so the quote is
/// literal, and a trailing run before the closing quote is doubled (2N)
/// so a value like `C:\dir\` doesn't escape it.
fn push_quoted_arg(cmd: &mut String, arg: &str) {
    cmd.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    cmd.push('\\');
                }
                cmd.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    cmd.push('\\');
                }
                cmd.push(c);
                backslashes = 0;
            }
        }
    }
    for _ in 0..backslashes * 2 {
        cmd.push('\\');
    }
    cmd.push('"');
}

// ── #855 session-agent: spawn the resident in-session idle reader ──────────

/// A spawned `--session-agent` child running in the user's console session.
/// The Job is `KILL_ON_JOB_CLOSE`, so when this struct (and thus the agent
/// process) drops, the child dies with it — no orphan across self-update /
/// crash. `terminate()` kills it eagerly (logoff / session switch).
pub(crate) struct SessionAgentChild {
    process: SafeHandle,
    job: Option<JobObject>,
    stdout_read: Option<OwnedHandle>,
}

impl SessionAgentChild {
    /// Take the child's stdout handle to hand to a blocking line reader.
    pub(crate) fn take_stdout(&mut self) -> Option<OwnedHandle> {
        self.stdout_read.take()
    }
    /// Kill the child (whole tree) eagerly — used on logoff / session switch.
    pub(crate) fn terminate(&self) {
        terminate_tree(&self.job, self.process.raw());
    }
}

/// The active physical console session id, or `None` when none is attached
/// (headless / logged out). The session supervisor (#855) polls this as the
/// source of truth for whether a session-agent should be running.
pub(crate) fn active_console_session() -> Option<u32> {
    // SAFETY: no args; returns the console session id, or u32::MAX for none.
    let s = unsafe { WTSGetActiveConsoleSessionId() };
    if s == u32::MAX { None } else { Some(s) }
}

/// Spawn the idle sensor, enabling foreground sampling only for the
/// explicitly approved token and session.
pub(crate) fn spawn_session_agent_child(
    exe: &std::path::Path,
    session: u32,
    usage_sid: Option<&str>,
    allow_title: bool,
) -> Result<SessionAgentChild> {
    if let Some(sid) = usage_sid {
        anyhow::ensure!(
            kanade_shared::app_usage::is_account_sid(sid),
            "invalid usage account SID"
        );
        let mut args = vec!["--session-agent", "--session-usage-sid", sid];
        if allow_title {
            args.push("--session-usage-title");
        }
        spawn_session_child_inner(exe, &args, session, Some(sid))
    } else {
        spawn_session_child_inner(exe, &["--session-agent"], session, None)
    }
}

/// Spawn `"<exe>" <args...>` as the logged-in user, capturing its stdout.
///
/// Reuses the `RunAs::User` token / env-block / `CreateProcessAsUserW` dance,
/// but: only stdout is piped, the Job is `KILL_ON_JOB_CLOSE`, and there is no
/// timeout/script — it's a long-lived child read by [`read_lines`] (NDJSON)
/// or by a binary frame reader.
///
/// `args` are appended verbatim after the quoted exe path: only internal
/// flags and validated single-token values are accepted from callers.
pub(crate) fn spawn_session_child(
    exe: &std::path::Path,
    args: &[&str],
) -> Result<SessionAgentChild> {
    let session = active_console_session().ok_or_else(|| {
        anyhow!("no active console session — an in-session child needs a logged-in user")
    })?;
    spawn_session_child_inner(exe, args, session, None)
}

fn spawn_session_child_inner(
    exe: &std::path::Path,
    args: &[&str],
    session: u32,
    usage_sid: Option<&str>,
) -> Result<SessionAgentChild> {
    unsafe {
        anyhow::ensure!(
            active_console_session() == Some(session),
            "console session changed before spawn"
        );
        let token = acquire_token(RunAs::User, session)?;
        if let Some(sid) = usage_sid {
            anyhow::ensure!(
                crate::session_sensor::token_sid(token.raw())? == sid
                    && crate::session_sensor::console_access(session)
                        == crate::session_sensor::Access::Ready,
                "foreground usage requires the approved physical console account"
            );
        }

        let (stdout_read, stdout_write) = make_inheritable_pipe()?;

        let mut env_block: *mut core::ffi::c_void = std::ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env_block, Some(token.raw()), false).is_ok();
        if !env_ok {
            warn!(
                target: "kanade_agent::process_as_user",
                "CreateEnvironmentBlock failed; session-agent inherits the agent's env",
            );
        }
        let env_guard = EnvBlockGuard(if env_ok {
            env_block
        } else {
            std::ptr::null_mut()
        });

        // The flags and any validated SID are safe single-token arguments.
        let mut cmd = String::new();
        push_quoted_arg(&mut cmd, &exe.to_string_lossy());
        for a in args {
            cmd.push(' ');
            cmd.push_str(a);
        }
        let mut cmd_buf: Vec<u16> = cmd.encode_utf16().collect();
        cmd_buf.push(0);

        let handles = [HANDLE(stdout_write.as_raw_handle_value())];
        let attributes = InheritedHandles::new(&handles)?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdOutput = handles[0];
        let mut desktop: Vec<u16> = Vec::new();
        if usage_sid.is_some() {
            desktop.extend("winsta0\\default\0".encode_utf16());
            si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        }
        si.lpAttributeList = attributes.raw();

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let flags = CREATE_UNICODE_ENVIRONMENT
            | CREATE_NO_WINDOW
            | CREATE_SUSPENDED
            | EXTENDED_STARTUPINFO_PRESENT;
        let env_ptr = if env_guard.0.is_null() {
            None
        } else {
            Some(env_guard.0 as *const _ as _)
        };

        CreateProcessAsUserW(
            Some(token.raw()),
            PWSTR::null(),
            Some(PWSTR(cmd_buf.as_mut_ptr())),
            None,
            None,
            true, // bInheritHandles — the stdout pipe write end
            flags,
            env_ptr,
            PWSTR::null(),
            &si.StartupInfo,
            &mut pi,
        )
        // The `windows` crate already captured GetLastError() into `e` at the
        // failure point; calling it again here could read a stale TLS slot.
        .map_err(|e| anyhow!("CreateProcessAsUserW(session-agent) failed: {e:?}"))?;

        // KILL_ON_JOB_CLOSE so the child can never outlive this agent process
        // (self-update swaps the binary then exits; a plain assign would leak
        // the old session-agent). Assigned while suspended → race-free capture.
        let job = match JobObject::assign_handle_kill_on_close(pi.hProcess) {
            Ok(j) => Some(j),
            Err(e) => {
                warn!(
                    target: "kanade_agent::process_as_user",
                    error = %e,
                    "session-agent job assign failed; kill falls back to single-process terminate",
                );
                None
            }
        };

        if ResumeThread(pi.hThread) == u32::MAX {
            let err = GetLastError();
            let _ = CloseHandle(pi.hThread);
            if let Some(j) = &job {
                j.terminate();
            } else {
                let _ = TerminateProcess(pi.hProcess, 1);
            }
            let _ = CloseHandle(pi.hProcess);
            bail!("ResumeThread(session-agent) failed (Win32 err {err:?})");
        }
        let _ = CloseHandle(pi.hThread);
        drop(stdout_write); // child holds the only write end now → EOF on exit

        Ok(SessionAgentChild {
            process: SafeHandle::new(pi.hProcess),
            job,
            stdout_read: Some(stdout_read),
        })
    }
}

/// Blocking read loop over the session-agent's stdout: split into lines
/// (handling `\r\n` and chunk boundaries) and call `on_line` per complete
/// line. Returns when the pipe hits EOF / breaks (child exited / was killed).
/// Run on a `spawn_blocking` thread — Win32 anonymous pipes are blocking-only.
pub(crate) fn read_lines(handle: OwnedHandle, mut on_line: impl FnMut(&str)) {
    const MAX_LINE: usize = 64 * 1024; // guard a misbehaving child
    let raw = handle.as_raw_handle_value();
    let mut chunk = [0u8; 4096];
    let mut line = Vec::<u8>::new();
    let mut discard_line = false;
    loop {
        let mut read: u32 = 0;
        let ok = unsafe { ReadFile(HANDLE(raw), Some(&mut chunk), Some(&mut read), None) };
        // Err (incl. ERROR_BROKEN_PIPE) or 0 bytes = EOF: the child is gone.
        if ok.is_err() || read == 0 {
            break;
        }
        for &b in &chunk[..read as usize] {
            if b == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if !discard_line {
                    on_line(std::str::from_utf8(&line).unwrap_or_default());
                }
                line.clear();
                discard_line = false;
            } else if !discard_line {
                if line.len() < MAX_LINE {
                    line.push(b);
                } else {
                    // Never accept the suffix of an oversized frame.
                    discard_line = true;
                    on_line("");
                    line.clear();
                }
            }
        }
    }
}

#[cfg(test)]
mod launch_tests {
    use super::push_quoted_arg;

    fn quoted(arg: &str) -> String {
        let mut s = String::new();
        push_quoted_arg(&mut s, arg);
        s
    }

    #[test]
    fn plain_arg_is_just_quoted() {
        assert_eq!(quoted("--show-notification"), "\"--show-notification\"");
        assert_eq!(quoted("notif-9f3a"), "\"notif-9f3a\"");
    }

    #[test]
    fn trailing_backslashes_are_doubled() {
        // `C:\dir\` → `"C:\dir\\"` so the closing quote isn't escaped.
        assert_eq!(quoted(r"C:\dir\"), "\"C:\\dir\\\\\"");
    }

    #[test]
    fn embedded_quote_is_escaped() {
        // `a"b` → `"a\"b"`.
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
        // `\"` → backslash then quote → `"\\\"" ` (2*1+1 = 3 backslashes).
        assert_eq!(quoted("\\\""), "\"\\\\\\\"\"");
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn launch_handle_list_excludes_other_jobs_pipes() {
        // Other tests may launch processes with blanket handle inheritance.
        // Run the pipe lifetime assertion in its own test process so only
        // the launch under test can inherit the unrelated writer.
        const ISOLATED: &str = "KANADE_TEST_ISOLATED_HANDLE_LIST";
        if std::env::var_os(ISOLATED).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process_as_user::capture_tests::launch_handle_list_excludes_other_jobs_pipes",
                    "--nocapture",
                ])
                .env(ISOLATED, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "isolated handle list test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        use windows::Win32::System::Threading::CreateProcessW;
        let (_out_read, out_write) = make_inheritable_pipe().unwrap();
        let (other_read, other_write) = make_inheritable_pipe().unwrap();
        let handles = [HANDLE(out_write.as_raw_handle_value())];
        let attributes = InheritedHandles::new(&handles).unwrap();
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdOutput = handles[0];
        si.StartupInfo.hStdError = handles[0];
        si.lpAttributeList = attributes.raw();
        let mut command: Vec<u16> = "cmd.exe /d /c exit 0\0".encode_utf16().collect();
        let mut pi = PROCESS_INFORMATION::default();
        // Suspended: the process holds inherited handles but cannot exit or
        // spawn anything, so absence of another job's writer is deterministic.
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                None,
                None,
                &si.StartupInfo,
                &mut pi,
            )
            .unwrap();
            let _ = CloseHandle(pi.hThread);
        }
        struct ChildGuard(SafeHandle);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                terminate(self.0.raw());
            }
        }
        let _child = ChildGuard(SafeHandle::new(pi.hProcess));
        drop(other_write);
        let peek = unsafe {
            PeekNamedPipe(
                HANDLE(other_read.as_raw_handle_value()),
                None,
                0,
                None,
                None,
                None,
            )
        };
        assert!(peek.is_err(), "unrelated pipe writer must not be inherited");
        assert_eq!(unsafe { GetLastError() }, ERROR_BROKEN_PIPE);
    }

    #[tokio::test]
    async fn native_capture_releases_reader_even_with_a_live_writer() {
        use std::io::Write;
        let (read, write) = make_inheritable_pipe().unwrap();
        let mut writer = std::fs::File::from(write);
        writer.write_all(b"native launcher done").unwrap();
        let (stop, rx) = tokio::sync::watch::channel(false);
        let out =
            tokio::task::spawn_blocking(move || read_to_string(read, None, Stream::Stdout, rx));
        let err = tokio::spawn(async { (String::new(), None) });
        let (stdout, stderr) = tokio::time::timeout(
            Duration::from_secs(5),
            crate::process::finish_capture(out, err, stop),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(stdout, "native launcher done");
        assert!(stderr.contains("stdout capture ended early"));
        assert!(writer.write_all(b"reader has closed").is_err());
    }
}
