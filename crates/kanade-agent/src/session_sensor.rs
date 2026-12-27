//! Win32 half of the session sensor. Only the opted-in child can query a
//! foreground window; the service independently checks the console identity.

use std::ffi::c_void;
use std::io::Write;
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::time::Duration;

use anyhow::{Context, Result};
use kanade_shared::app_usage::{clean_title, is_account_sid, valid_app};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HANDLE, HLOCAL, HWND, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_INFO_CLASS, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSActive, WTSClientProtocolType, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
    WTSQueryUserToken, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
    GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::{GetTickCount, GetTickCount64};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

use crate::app_usage::{Foreground, Mark, Sample};
use crate::env_gate::SESSION_IDLE_SAMPLE_INTERVAL;
use crate::process_as_user::{SafeHandle, active_console_session};

#[derive(Deserialize, Serialize)]
pub(crate) struct Reading {
    pub idle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Sample>,
}

pub(crate) fn now() -> Mark {
    Mark {
        at_ms: chrono::Utc::now().timestamp_millis(),
        tick_ms: unsafe { GetTickCount64() },
    }
}

pub(crate) fn run(expected_sid: Option<&str>, allow_title: bool) -> Result<()> {
    let session = expected_sid.and_then(|expected| {
        if !is_account_sid(expected) {
            return None;
        }
        let mut token = HANDLE::default();
        let mut session = 0;
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
            let token = SafeHandle::new(token);
            if token_sid(token.raw()).ok()?.as_str() != expected {
                return None;
            }
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session).ok()?;
        }
        (session != 0).then_some(session)
    });

    let mut out = std::io::stdout().lock();
    let mut line = Vec::new();
    loop {
        let usage = session.map(|session| {
            let start = now();
            let foreground = observe(session, allow_title);
            let mark = now();
            // A sample started before a long stall is not a confirmation
            // made after it, even if the same window is still foreground.
            let foreground = if mark.follows(start) && mark.tick_ms - start.tick_ms < 1000 {
                foreground
            } else {
                Foreground::Unknown
            };
            Sample { mark, foreground }
        });
        line.clear();
        serde_json::to_writer(
            &mut line,
            &Reading {
                idle_ms: read_idle(),
                usage,
            },
        )?;
        if send_line(&mut out, &line).is_err() {
            break;
        }
        std::thread::sleep(if session.is_some() {
            Duration::from_secs(1)
        } else {
            SESSION_IDLE_SAMPLE_INTERVAL
        });
    }
    Ok(())
}

fn send_line(out: &mut impl Write, line: &[u8]) -> std::io::Result<()> {
    out.write_all(line)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn read_idle() -> Option<u64> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // Both values are DWORD milliseconds since boot.
    unsafe {
        GetLastInputInfo(&mut info)
            .as_bool()
            .then(|| u64::from(GetTickCount().wrapping_sub(info.dwTime)))
    }
}

pub(crate) fn console_account(session: u32) -> Option<String> {
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut token) }.ok()?;
    let token = SafeHandle::new(token);
    let sid = token_sid(token.raw()).ok()?;
    is_account_sid(&sid).then_some(sid)
}

pub(crate) fn token_sid(token: HANDLE) -> Result<String> {
    // TOKEN_USER contains its own pointer into the supplied buffer. A SID
    // has at most 15 32-bit subauthorities and an 8-byte header.
    #[repr(C)]
    struct UserBuffer {
        user: TOKEN_USER,
        sid: [u8; 68],
    }
    let mut buffer = MaybeUninit::<UserBuffer>::uninit();
    let mut size = 0;
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of::<UserBuffer>() as u32,
            &mut size,
        )?;
        let sid = (*buffer.as_ptr()).user.User.Sid;
        let mut raw = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut raw)?;
        let result = raw.to_string().context("invalid UTF-16 in token SID");
        let _ = LocalFree(Some(HLOCAL(raw.as_ptr().cast())));
        result
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum Access {
    Ready,
    Unavailable,
    Unknown,
}

pub(crate) fn console_access(session: u32) -> Access {
    if session == 0 || active_console_session() != Some(session) {
        return Access::Unavailable;
    }
    // The physical session ID can be reused by an RDP reconnect. Protocol
    // type 0 explicitly means local console, rather than just "active".
    match wts::<u16>(session, WTSClientProtocolType) {
        Some(0) => (),
        Some(_) => return Access::Unavailable,
        None => return Access::Unknown,
    }
    let Some(info) = wts::<WTSINFOEXW>(session, WTSSessionInfoEx) else {
        return Access::Unknown;
    };
    if info.Level != 1 {
        return Access::Unknown;
    }
    let info = unsafe { info.Data.WTSInfoExLevel1 };
    if info.SessionId != session {
        return Access::Unknown;
    }
    if info.SessionState != WTSActive || info.SessionFlags == WTS_SESSIONSTATE_LOCK as i32 {
        return Access::Unavailable;
    }
    if info.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32 {
        Access::Ready
    } else {
        Access::Unknown
    }
}

// These callers read only types for which the Windows API's binary response
// is valid and whose representation accepts all bit patterns.
fn wts<T: Copy>(session: u32, class: WTS_INFO_CLASS) -> Option<T> {
    let mut buffer = PWSTR::null();
    let mut size = 0;
    unsafe {
        WTSQuerySessionInformationW(None, session, class, &mut buffer, &mut size).ok()?;
        let result = (!buffer.is_null() && size as usize >= size_of::<T>())
            .then(|| buffer.as_ptr().cast::<T>().read_unaligned());
        WTSFreeMemory(buffer.as_ptr().cast());
        result
    }
}

fn desktop_access(session: u32) -> Access {
    let console = console_access(session);
    if console != Access::Ready {
        return console;
    }
    unsafe {
        let Ok(station) = GetProcessWindowStation() else {
            return Access::Unknown;
        };
        if object_name_is(HANDLE(station.0), "WinSta0") != Some(true) {
            return Access::Unknown;
        }
        let Ok(desktop) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
        else {
            return Access::Unknown;
        };
        let name = object_name_is(HANDLE(desktop.0), "Default");
        let _ = CloseDesktop(desktop);
        match name {
            Some(true) => Access::Ready,
            Some(false) => Access::Unavailable,
            None => Access::Unknown,
        }
    }
}

fn object_name_is(object: HANDLE, name: &str) -> Option<bool> {
    let mut buffer = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            size_of_val(&buffer) as u32,
            None,
        )
        .ok()?;
    }
    let end = buffer.iter().position(|&ch| ch == 0)?;
    let bytes = name.as_bytes();
    Some(
        end == bytes.len()
            && buffer[..end].iter().zip(bytes).all(|(&wide, expected)| {
                u8::try_from(wide).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
            }),
    )
}

fn observe(session: u32, allow_title: bool) -> Foreground {
    if desktop_access(session) != Access::Ready {
        return Foreground::Unknown;
    }
    let Some((window, pid)) = foreground_window() else {
        return Foreground::Unknown;
    };
    let Some(app) = executable_basename(session, pid) else {
        return Foreground::Unknown;
    };
    // Read on each opted-in poll, even if HWND and PID did not change: a
    // tab or document switch often only changes the caption.
    let title = allow_title.then(|| window_title(window)).flatten();
    match desktop_access(session) {
        Access::Ready if foreground_window() == Some((window, pid)) => {
            Foreground::App { app, title }
        }
        _ => Foreground::Unknown,
    }
}

fn foreground_window() -> Option<(HWND, u32)> {
    let mut pid = 0;
    let window = unsafe { GetForegroundWindow() };
    if window.0.is_null()
        || unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) } == 0
        || pid == 0
    {
        None
    } else {
        Some((window, pid))
    }
}

fn executable_basename(session: u32, pid: u32) -> Option<String> {
    let process = SafeHandle::new(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?,
    );
    let mut window_session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut window_session) }.ok()?;
    if session != window_session {
        return None;
    }
    let mut path = [0u16; 32_768];
    let mut len = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.raw(),
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    let filename = path[..len as usize]
        .rsplit(|ch| *ch == b'\\' as u16)
        .next()?;
    let mut app = String::from_utf16(filename).ok()?;
    if app.is_ascii() {
        app.make_ascii_lowercase();
    } else if app.chars().any(char::is_uppercase) {
        app = app.to_lowercase();
    }
    valid_app(&app).then_some(app)
}

fn window_title(window: HWND) -> Option<String> {
    // Room for a surrogate pair per accepted character, plus a sentinel
    // and NUL so a truncated path/URL can never pass the cleaner.
    let mut buffer = [0u16; kanade_shared::app_usage::MAX_TITLE_CHARS * 2 + 2];
    let len = unsafe { GetWindowTextW(window, &mut buffer) } as usize;
    if len == 0 || len >= buffer.len() - 1 {
        return None;
    }
    clean_title(&String::from_utf16(&buffer[..len]).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_changed_caption_on_the_same_native_window() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowTextW, WINDOW_EX_STYLE, WS_POPUP,
        };
        use windows::core::w;

        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }

        // This window stays hidden; no existing window is inspected or activated.
        let window = Window(
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("Synthetic caption A"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("create hidden caption fixture"),
        );
        assert_eq!(
            window_title(window.0).as_deref(),
            Some("Synthetic caption A")
        );
        unsafe { SetWindowTextW(window.0, w!("Synthetic caption B")) }.unwrap();
        assert_eq!(
            window_title(window.0).as_deref(),
            Some("Synthetic caption B")
        );
        unsafe { SetWindowTextW(window.0, w!("data:,")) }.unwrap();
        assert!(window_title(window.0).is_none());
    }
}
