#![cfg(target_os = "windows")]

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

struct Sensor {
    _child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Sensor {
    fn start(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kanade-agent"))
            .arg("--session-agent")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("launch the actual session-agent child");
        Self {
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            _child: child,
        }
    }

    async fn until(&mut self, timeout: Duration, matches: impl Fn(&Value) -> bool) {
        tokio::time::timeout(timeout, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("sensor stopped");
                let frame: Value = serde_json::from_str(&line).expect("invalid sensor frame");
                assert!(frame.get("idle_ms").is_some(), "missing idle frame field");
                if matches(&frame) {
                    break;
                }
            }
        })
        .await
        .expect("expected sensor frame did not arrive");
    }
}

#[tokio::test]
async fn running_sensor_emits_no_usage_by_default_or_for_a_different_sid() {
    for args in [
        &[][..],
        &[
            "--session-usage-sid",
            "S-1-5-21-0-0-0-0",
            "--session-usage-title",
        ],
    ] {
        Sensor::start(args)
            .until(Duration::from_secs(10), |frame| {
                assert!(frame.get("usage").is_none(), "unapproved foreground frame");
                true
            })
            .await;
    }
}

#[tokio::test]
#[ignore = "interactive; requires an isolated Windows VM, a disposable local account and manual lock/unlock"]
async fn running_console_sensor_reads_caption_changes_and_stops_on_lock() {
    use kanade_shared::app_usage::is_account_sid;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetForegroundWindow, MB_OK, MB_SETFOREGROUND, MessageBoxW, PostMessageW,
        SetWindowTextW, WM_CLOSE,
    };
    use windows::core::{PCWSTR, w};

    assert_eq!(
        std::env::var("KANADE_ISOLATED_CONSOLE_TEST").as_deref(),
        Ok("1"),
        "run only in an isolated VM with no private windows or accounts"
    );
    let result = Command::new("whoami.exe")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .await
        .expect("read local test account SID");
    assert!(result.status.success());
    let csv = String::from_utf8_lossy(&result.stdout);
    let sid = csv.rsplit_once(',').unwrap().1.trim().trim_matches('"');
    assert!(
        is_account_sid(sid),
        "test requires a disposable Windows account"
    );

    let caption = w!("Synthetic sensor fixture A");
    std::thread::spawn(|| unsafe {
        MessageBoxW(
            None,
            w!("Synthetic fixture. Keep this window open."),
            w!("Synthetic sensor fixture A"),
            MB_OK | MB_SETFOREGROUND,
        );
    });
    struct Fixture(HWND);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = unsafe { PostMessageW(Some(self.0), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }
    let fixture = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(window) = unsafe { FindWindowW(PCWSTR::null(), caption) } {
                break Fixture(window);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("synthetic fixture did not open");
    eprintln!("Focus the synthetic fixture on the VM console.");
    tokio::time::timeout(Duration::from_secs(30), async {
        while unsafe { GetForegroundWindow() } != fixture.0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("fixture did not become foreground");
    let test_exe = std::env::current_exe().unwrap();
    let app = test_exe
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    let is_fixture = |frame: &Value| frame["usage"]["foreground"]["App"]["app"] == app;
    let mut app_only = Sensor::start(&["--session-usage-sid", sid]);
    app_only
        .until(Duration::from_secs(10), |frame| {
            if !is_fixture(frame) {
                return false;
            }
            assert!(frame["usage"]["foreground"]["App"].get("title").is_none());
            true
        })
        .await;
    drop(app_only);

    let mut sensor = Sensor::start(&["--session-usage-sid", sid, "--session-usage-title"]);
    let caption_is = |frame: &Value, title: &str| {
        is_fixture(frame) && frame["usage"]["foreground"]["App"]["title"] == title
    };
    sensor
        .until(Duration::from_secs(10), |f| {
            caption_is(f, "Synthetic sensor fixture A")
        })
        .await;
    unsafe { SetWindowTextW(fixture.0, w!("Synthetic sensor fixture B")) }.unwrap();
    sensor
        .until(Duration::from_secs(10), |f| {
            caption_is(f, "Synthetic sensor fixture B")
        })
        .await;
    assert!(
        unsafe { GetForegroundWindow() } == fixture.0,
        "fixture HWND changed"
    );

    eprintln!(
        "Lock the VM console now. Keep it locked for at least five seconds, then unlock and focus the synthetic fixture."
    );
    sensor
        .until(Duration::from_secs(120), |f| {
            console_is_locked() && f["usage"]["foreground"] == "Unknown"
        })
        .await;
    sensor
        .until(Duration::from_secs(120), |f| {
            !console_is_locked() && caption_is(f, "Synthetic sensor fixture B")
        })
        .await;
}

fn console_is_locked() -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW,
        WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    use windows::core::PWSTR;

    let mut buf = PWSTR::null();
    let mut size = 0;
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buf,
            &mut size,
        )
        .expect("read the physical console lock state");
        assert!(!buf.is_null() && size as usize >= std::mem::size_of::<WTSINFOEXW>());
        let info = buf.as_ptr().cast::<WTSINFOEXW>().read_unaligned();
        WTSFreeMemory(buf.as_ptr().cast());
        assert_eq!(info.Level, 1);
        info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
    }
}
