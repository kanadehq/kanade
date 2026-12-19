//! Offline lifecycle check using the original official Windows release ZIPs.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::Instant;

use anyhow::{Context, bail};
use serde::Deserialize;
use windows::Win32::Foundation::{
    ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FlushFileBuffers,
    PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
};
use windows::core::{HRESULT, PCWSTR};

use super::super::probe::WindowsProbe;
use super::*;

const TRUST_SET: &str = "test-only-windows-cli-acceptance";
const WAIT: Duration = Duration::from_secs(20);
const JOB: &[u8] = b"id: offline-acceptance-smoke\nversion: 1.0.0\nexecute:\n  shell: powershell\n  script: Write-Output ok\n  timeout: 30s\n";

#[derive(Deserialize)]
struct Pin {
    tag: String,
    asset_name: String,
    size: u64,
    sha256: ArtifactSha256,
}

struct Release {
    version: String,
    zip: Vec<u8>,
    exe: Vec<u8>,
}

impl Release {
    fn load(pin: Pin, cache: &Path) -> Self {
        let zip = fs::read(cache.join(format!("{}-{}", pin.tag, pin.asset_name))).unwrap();
        assert_eq!(zip.len() as u64, pin.size, "{}: ZIP size", pin.tag);
        assert_eq!(
            ArtifactSha256::of(&zip),
            pin.sha256,
            "{}: ZIP SHA-256",
            pin.tag
        );
        let exe = super::super::archive::extract(&zip).expect("canonical AMD64 kanade.exe ZIP");
        Self {
            version: pin.tag.strip_prefix('v').unwrap().into(),
            zip,
            exe,
        }
    }

    fn package(&self, fx: &Fixture) -> Pkg {
        Pkg::new(fx, &self.version, self.zip.clone())
    }

    fn verify_pair(&self, installer: &Installer, pkg: &Pkg) -> (FileId, FileId) {
        let (exe, receipt) = snapshot(installer);
        let (exe_id, exe) = exe.expect("live executable");
        let (receipt_id, receipt) = receipt.expect("live receipt");
        assert!(
            exe == self.exe,
            "live executable differs from official ZIP member"
        );
        let record: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
        let body = &record["body"];
        assert_eq!(
            body["identity"],
            serde_json::to_value(pkg.op.artifact_identity()).unwrap()
        );
        assert_eq!(
            body["artifact"],
            serde_json::to_value(ArtifactIntegrity::of(&self.zip)).unwrap()
        );
        assert_eq!(
            body["manifest_sha256"],
            String::from(*pkg.op.manifest_sha256())
        );
        assert_eq!(body["trust_set_id"], TRUST_SET);
        assert_eq!(body["binary"]["id"], serde_json::to_value(exe_id).unwrap());
        assert_eq!(
            body["binary"]["sha256"],
            String::from(ArtifactSha256::of(&self.exe))
        );
        (exe_id, receipt_id)
    }

    fn verify_version(&self, installer: &Installer) {
        assert_eq!(
            WindowsProbe
                .version_line(&installer.layout.install.path(EXE))
                .unwrap(),
            format!("kanade {}", self.version),
        );
    }
}

fn install(pkg: &Pkg, installer: &Installer, plan: &str, code: &str) {
    let result = installer.apply(&pkg.request(&exec()), || pkg.approval(PC, NOW + 60, plan));
    assert_code(result, code);
}

fn new_fixture(root: &Path, os: &str) -> Fixture {
    Fixture::with_probe(
        tempfile::tempdir_in(root).unwrap(),
        Box::new(WindowsProbe),
        os.into(),
        TRUST_SET,
        rand::random(),
        rand::random(),
    )
}

fn reopen(root: &Path, clock: Arc<Clock>, os: &str) -> Installer {
    Fixture::open_with_probe(
        Layout::isolated(root).unwrap(),
        clock,
        Box::new(WindowsProbe),
        os.into(),
    )
}

#[test]
#[ignore = "requires pinned release ZIPs and an authorized disposable native Windows AMD64 runner"]
fn official_windows_cli_release_lifecycle() {
    assert_eq!(
        env::consts::ARCH,
        "x86_64",
        "Windows CLI acceptance requires an x86_64 test binary"
    );
    let root = PathBuf::from(env::var_os("KANADE_WINDOWS_CLI_ACCEPTANCE_ROOT").unwrap());
    let cache = PathBuf::from(env::var_os("KANADE_WINDOWS_CLI_ACCEPTANCE_CACHE").unwrap());
    let os = env::var("KANADE_WINDOWS_CLI_ACCEPTANCE_OS").unwrap();
    assert!(root.is_absolute() && cache.is_absolute());
    let [old_pin, new_pin]: [Pin; 2] = serde_json::from_str(include_str!(
        "../../../../../../scripts/ci/windows_cli_acceptance_pins.json"
    ))
    .unwrap();
    let old = Release::load(old_pin, &cache);
    let new = Release::load(new_pin, &cache);

    running_update(&root, &os, &old, &new);
    interrupted_update(&root, &os, &old, &new);
}

fn running_update(root: &Path, os: &str, old: &Release, new: &Release) {
    let fx = new_fixture(root, os);
    let old_pkg = old.package(&fx);
    let new_pkg = new.package(&fx);
    install(&old_pkg, &fx.installer, "plan-fresh", "installed");
    let old_ids = old.verify_pair(&fx.installer, &old_pkg);
    println!("KANADE_ACCEPTANCE_PASS fresh_install");
    old.verify_version(&fx.installer);
    println!("KANADE_ACCEPTANCE_PASS real_version");

    let prior = fx.snapshot();
    install(&old_pkg, &fx.installer, "plan-noop", "no_op");
    assert!(
        fx.snapshot() == prior,
        "no-op changed live bytes or FileIds"
    );
    println!("KANADE_ACCEPTANCE_PASS same_version_noop");

    let stage = fx.installer.layout.install.child("stage").unwrap();
    let unrelated = format!("{}.retired.exe", Uuid::new_v4());
    let unrelated_id = stage.write_new(&unrelated, b"not tracked").unwrap();
    let (pipe, name) = manifest_pipe();
    let mut cli = OldCli::start(
        &fx.installer.layout.install.path(EXE),
        fx.temp.path(),
        &name,
    );
    let (ready_tx, ready) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let pid = cli.0.id();
    let writer = thread::spawn(move || serve_manifest(pipe, pid, ready_tx, release_rx));
    ready
        .recv_timeout(WAIT)
        .expect("old CLI must read from the pipe before update");
    assert!(cli.0.try_wait().unwrap().is_none());

    install(&new_pkg, &fx.installer, "plan-update", "updated");
    let new_ids = new.verify_pair(&fx.installer, &new_pkg);
    assert_ne!(new_ids.0, old_ids.0);
    assert_ne!(new_ids.1, old_ids.1);
    new.verify_version(&fx.installer);
    assert!(
        cli.0.try_wait().unwrap().is_none(),
        "update stopped the old CLI"
    );
    let (_, _, journal) = read_journal_json(&fx.installer);
    assert_eq!(journal["body"]["phase"], "committed");
    let retired = format!("{}.retired.exe", journal["body"]["txn"].as_str().unwrap());
    assert!(
        stage.read(&retired, 160 << 20).unwrap() == prior.0,
        "retired image is not the old FileId and bytes"
    );
    release.send(()).unwrap();
    cli.wait_success();
    writer.join().unwrap().unwrap();
    println!("KANADE_ACCEPTANCE_PASS update_running_old_cli");

    let current = fx.snapshot();
    let Fixture {
        installer,
        clock,
        temp,
        ..
    } = fx;
    drop(installer);
    let fresh = reopen(temp.path(), clock, os);
    assert!(fresh.recover().unwrap().is_none());
    assert!(
        stage.open_read(&retired).unwrap().is_none(),
        "retired image was not deleted"
    );
    assert_eq!(
        stage.read(&unrelated, 64).unwrap(),
        Some((unrelated_id, b"not tracked".to_vec()))
    );
    assert!(snapshot(&fresh) == current, "cleanup changed the live pair");
    drop(stage);
    println!("KANADE_ACCEPTANCE_PASS retired_executable_cleanup");
}

fn interrupted_update(root: &Path, os: &str, old: &Release, new: &Release) {
    let mut fx = new_fixture(root, os);
    let old_pkg = old.package(&fx);
    let new_pkg = new.package(&fx);
    install(&old_pkg, &fx.installer, "plan-recovery-base", "installed");
    let old_ids = old.verify_pair(&fx.installer, &old_pkg);
    old.verify_version(&fx.installer);
    let prior = fx.snapshot();

    // Deterministic checkpoint after both live swaps; no process kill or power loss.
    fx.installer.interrupt = Some((Phase::ReceiptWritten, false));
    install(&new_pkg, &fx.installer, "plan-interrupted", "interrupted");
    let (_, _, journal) = read_journal_json(&fx.installer);
    assert_eq!(journal["body"]["phase"], "receipt_written");
    let swapped_ids = new.verify_pair(&fx.installer, &new_pkg);
    assert_ne!(swapped_ids.0, old_ids.0);
    assert_ne!(swapped_ids.1, old_ids.1);
    new.verify_version(&fx.installer);

    fx.installer
        .apply_trust(&fx.signed_state(2, true, NOW + 7200))
        .unwrap();
    fx.clock.0.store(61, Ordering::Relaxed);
    let Fixture {
        installer,
        clock,
        temp,
        ..
    } = fx;
    drop(installer);
    let fresh = reopen(temp.path(), clock, os);
    assert!(matches!(
        fresh.admit(&new_pkg.request(&exec())),
        Err(InstallError::Admission(_))
    ));
    assert!(fresh.recover().unwrap().is_some());
    assert!(
        snapshot(&fresh) == prior,
        "rollback did not restore the prior bytes and FileIds"
    );
    old.verify_version(&fresh);
    assert!(fresh.recover().unwrap().is_none());
    assert!(
        snapshot(&fresh) == prior,
        "second recovery changed the restored pair"
    );
    println!("KANADE_ACCEPTANCE_PASS receipt_swap_interruption_recovery");
}

struct OldCli(Child);

impl OldCli {
    fn start(exe: &Path, home: &Path, pipe: &str) -> Self {
        Self(
            Command::new(exe)
                .args(["job", "validate", pipe])
                .current_dir(home)
                .env_clear()
                .env("KANADE_NO_AUTOUPDATE", "1")
                .env("USERPROFILE", home)
                .env("APPDATA", home)
                .env("LOCALAPPDATA", home)
                .stdin(Stdio::null())
                .spawn()
                .expect("run old CLI offline"),
        )
    }

    fn wait_success(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "old CLI job validate failed: {status}");
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("old CLI did not exit after receiving a valid manifest");
    }
}

impl Drop for OldCli {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn manifest_pipe() -> ([File; 2], String) {
    let name = format!(r"\\.\pipe\kanade-acceptance-{}.yaml", Uuid::new_v4());
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let create = |flags| {
        // SAFETY: NUL-terminated name and default security; transfer the owned handle to File.
        unsafe {
            let handle = CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_OUTBOUND | flags,
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                2,
                4096,
                0,
                0,
                None,
            );
            assert!(
                !handle.is_invalid(),
                "CreateNamedPipeW: {}",
                std::io::Error::last_os_error()
            );
            File::from_raw_handle(handle.0)
        }
    };
    // Keep a second instance available if is_dir opened and closed the first
    // before the server had a chance to reset it.
    (
        [
            create(FILE_FLAG_FIRST_PIPE_INSTANCE),
            create(FILE_FLAGS_AND_ATTRIBUTES(0)),
        ],
        name,
    )
}

#[test]
fn manifest_pipe_waits_for_an_actual_read() {
    use std::os::windows::fs::OpenOptionsExt;

    let (pipes, name) = manifest_pipe();
    let (ready_tx, ready) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let writer =
        thread::spawn(move || serve_manifest(pipes, std::process::id(), ready_tx, release_rx));
    let (content_tx, content) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        drop(File::options().access_mode(0).open(&name).unwrap());
        content_tx.send(fs::read_to_string(name)).unwrap();
    });
    ready
        .recv_timeout(WAIT)
        .expect("actual reader after metadata-only open");
    assert!(matches!(content.try_recv(), Err(mpsc::TryRecvError::Empty)));
    release.send(()).unwrap();
    let text = content.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(
        text.strip_prefix("# offline acceptance\n")
            .unwrap()
            .as_bytes(),
        JOB
    );
    reader.join().unwrap();
    writer.join().unwrap().unwrap();
}

fn serve_manifest(
    mut pipes: [File; 2],
    pid: u32,
    ready: SyncSender<()>,
    release: Receiver<()>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        for pipe in &mut pipes {
            let handle = HANDLE(pipe.as_raw_handle());
            // SAFETY: all calls borrow our live, synchronous pipe handle. Connect is nonblocking.
            match unsafe { ConnectNamedPipe(handle, None) } {
                Ok(()) => {}
                Err(e) if e.code() == HRESULT::from_win32(ERROR_PIPE_CONNECTED.0) => {}
                Err(e) if e.code() == HRESULT::from_win32(ERROR_NO_DATA.0) => {
                    unsafe { DisconnectNamedPipe(handle) }
                        .context("reset closed pipe connection")?;
                    continue;
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_PIPE_LISTENING.0) => continue,
                Err(e) => return Err(e).context("connect manifest pipe"),
            }
            let mut client = 0;
            // A metadata open (is_dir) can connect too. Flush the prefix before signalling:
            // only a client that actually reads the bytes frees them from the pipe buffer.
            if unsafe { GetNamedPipeClientProcessId(handle, &mut client) }.is_err()
                || client != pid
                || pipe.write_all(b"# offline acceptance\n").is_err()
                || unsafe { FlushFileBuffers(handle) }.is_err()
            {
                unsafe { DisconnectNamedPipe(handle) }.context("reset metadata-only connection")?;
                continue;
            }
            ready.send(())?;
            release
                .recv_timeout(WAIT)
                .context("release old CLI after update")?;
            pipe.write_all(JOB)?;
            unsafe { FlushFileBuffers(handle) }.context("old CLI must read the manifest")?;
            return Ok(()); // Close the server handle to deliver EOF to read_to_string.
        }
        thread::sleep(Duration::from_millis(10));
    }
    bail!("old CLI never read from the manifest pipe");
}
