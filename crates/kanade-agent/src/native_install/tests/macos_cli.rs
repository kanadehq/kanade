//! Native lifecycle of unchanged official tarballs with isolated test-only trust.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Deserialize;

use super::super::probe::{RealProbe, expected_line};
use super::*;

const TRUST_SET: &str = "test-only-macos-cli-acceptance";
const DEADLINE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);
const JOB: &[u8] = b"id: offline-acceptance-smoke\nversion: 1.0.0\nexecute:\n  shell: sh\n  script: echo ok\n  timeout: 30s\n";

#[derive(Deserialize)]
struct Pin {
    tag: String,
    asset_name: String,
    size: u64,
    sha256: String,
}

fn package(fx: &Fx, cache: &Path, pin: &Pin) -> Pkg {
    let archive = std::fs::read(cache.join(format!("{}-{}", pin.tag, pin.asset_name)))
        .expect("read preflighted official tarball");
    assert_eq!(archive.len() as u64, pin.size);
    assert_eq!(ArtifactSha256::of(&archive).to_string(), pin.sha256);
    let binary = archive::extract_cli_member(&archive).expect("canonical executable member");
    let mut builder = B::new(fx, pin.tag.strip_prefix('v').expect("release tag")).archive(archive);
    builder.payload = Some(binary);
    builder.build()
}

fn fixture(owned: &Path, os: &str) -> Fx {
    let temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(owned)
        .expect("create disposable installer root");
    Fx::new_in(temp, os, TRUST_SET)
}

fn installer(fx: &Fx) -> Installer {
    Installer::new(fx.roots.clone(), Box::new(RealProbe::default())).with_clock(Box::new(Clock))
}

fn check_pair(fx: &Fx, pkg: &Pkg) -> Receipt {
    let receipt = fx.receipt().expect("read back live receipt");
    let TypedOperation::DeployCli(spec) = &pkg.op else {
        unreachable!()
    };
    assert_eq!(receipt.body.identity, spec.artifact_identity);
    assert_eq!(receipt.body.artifact_sha256, spec.artifact_sha256);
    assert_eq!(receipt.body.artifact_size_bytes, spec.artifact_size_bytes);
    assert_eq!(receipt.body.manifest_sha256, spec.manifest_sha256);
    assert_eq!(receipt.body.trust_set_id, TRUST_SET);
    assert_eq!(receipt.body.trust_sequence, 1);
    assert_eq!(receipt.body.binary_size_bytes, pkg.binary.len() as u64);
    assert_eq!(receipt.body.binary_sha256, ArtifactSha256::of(&pkg.binary));
    assert_eq!(fx.exe().expect("read installed executable"), pkg.binary);
    receipt
}

fn check_install(fx: &Fx, pkg: &Pkg, report: InstallReport, outcome: InstallOutcome) {
    assert_eq!(report.outcome, outcome);
    assert_eq!(report.recovered, None);
    assert_eq!(report.staging_cleanup, None);
    let line = expected_line(&pkg.version);
    assert_eq!(
        report.execution,
        ExecutionObservation::VersionObserved { line: line.clone() }
    );
    assert_eq!(report.receipt, check_pair(fx, pkg));
    assert_eq!(fx.journal().unwrap().phase, Phase::Committed);
    println!("Observed installed executable version: {line}");
}

type FileId = (u32, u64);

fn file_id(path: &Path) -> FileId {
    let meta = std::fs::metadata(path).expect("stat installed file");
    (meta.dev() as u32, meta.ino())
}

// Darwin's sys/proc_info.h, PROC_PIDREGIONPATHINFO (8). libc 0.2.189 has
// vnode_info_path but not the preceding proc_regioninfo layout.
#[repr(C)]
struct RegionWithPath {
    protection: u32,
    _flags: [u32; 3],
    _offset: u64,
    _counters: [u32; 14],
    address: u64,
    size: u64,
    vnode: libc::vnode_info_path,
}

fn region(pid: u32, address: u64) -> io::Result<RegionWithPath> {
    let pid = i32::try_from(pid).expect("valid Darwin PID");
    // SAFETY: the SDK layout contains only integers, so all-zero is valid.
    let mut info: RegionWithPath = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    const PROC_PIDREGIONPATHINFO: i32 = 8;
    // SAFETY: this is a writable buffer of the exact size for the selected flavor.
    let count = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDREGIONPATHINFO,
            address,
            (&mut info as *mut RegionWithPath).cast(),
            size,
        )
    };
    if count != size {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn executable_region(info: &RegionWithPath, id: FileId) -> bool {
    let stat = &info.vnode.vip_vi.vi_stat;
    info.protection & libc::VM_PROT_EXECUTE as u32 != 0 && (stat.vst_dev, stat.vst_ino) == id
}

fn locate_old_image(pid: u32, id: FileId) -> u64 {
    let mut address = 0;
    for _ in 0..4096 {
        let info = region(pid, address).expect("read old CLI's mapped executable vnode");
        if executable_region(&info, id) {
            return info.address;
        }
        let next = info
            .address
            .checked_add(info.size)
            .expect("valid VM region end");
        assert!(next > address, "proc_pidinfo did not advance");
        address = next;
    }
    panic!("old CLI does not have a mapped executable vnode matching its original dev/inode");
}

struct OldCli(Child);

impl Drop for OldCli {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_old_cli(fx: &Fx) -> (OldCli, File, PathBuf) {
    let fifo = fx.base.join("job.yaml");
    let name = CString::new(fifo.as_os_str().as_bytes()).expect("FIFO path contains no NUL");
    // SAFETY: name is a valid NUL-terminated path within the disposable root.
    assert_eq!(
        unsafe { libc::mkfifo(name.as_ptr(), 0o600) },
        0,
        "mkfifo: {}",
        io::Error::last_os_error()
    );
    let stderr = fx.base.join("old-cli.stderr");
    let mut child = OldCli(
        Command::new(fx.exe_path())
            .args(["job", "validate"])
            .arg(&fifo)
            .current_dir(&fx.base)
            .env_clear()
            .env("HOME", &fx.base)
            .env("XDG_CONFIG_HOME", fx.base.join("config"))
            .env("XDG_CACHE_HOME", fx.base.join("cache"))
            .env("KANADE_NO_AUTOUPDATE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .expect("start installed v0.112.4 CLI"),
    );
    let deadline = Instant::now() + DEADLINE;
    while Instant::now() < deadline {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "old CLI exited before FIFO rendezvous: {}",
            std::fs::read_to_string(&stderr).unwrap()
        );
        // SAFETY: name is live; a nonblocking writer succeeds only once a reader opens it.
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: successful open returned a fresh owned descriptor.
            return (child, unsafe { File::from_raw_fd(fd) }, stderr);
        }
        let error = io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ENXIO),
            "open FIFO writer: {error}"
        );
        std::thread::sleep(POLL);
    }
    panic!("old CLI did not connect to the FIFO before deadline");
}

fn check_running_update(fx: &Fx, inst: &Installer, new: &Pkg, old_id: FileId) {
    let (mut child, mut writer, stderr) = start_old_cli(fx);
    let pid = child.0.id();
    let address = locate_old_image(pid, old_id);

    check_install(fx, new, fx.run(inst, new).unwrap(), InstallOutcome::Updated);
    assert_ne!(file_id(&fx.exe_path()), old_id);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "old CLI exited during update"
    );
    let mapped = region(pid, address).expect("query original executable mapping after swap");
    assert_eq!(mapped.address, address);
    assert!(
        executable_region(&mapped, old_id),
        "same child must still map the old executable dev/inode"
    );
    println!(
        "Old CLI PID {pid} kept executable mapping dev={} inode={} across swap",
        old_id.0, old_id.1
    );
    writer.write_all(JOB).expect("send valid job YAML");
    drop(writer);
    let deadline = Instant::now() + DEADLINE;
    while Instant::now() < deadline {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(
                status.success(),
                "old CLI validation failed ({status}): {}",
                std::fs::read_to_string(stderr).unwrap()
            );
            return;
        }
        std::thread::sleep(POLL);
    }
    panic!("old CLI did not finish job validation before deadline");
}

pub(in crate::native_install) fn run() {
    let owned = PathBuf::from(
        std::env::var_os("KANADE_MACOS_CLI_ACCEPTANCE_ROOT").expect("use the acceptance driver"),
    );
    let cache = PathBuf::from(
        std::env::var_os("KANADE_MACOS_CLI_ACCEPTANCE_CACHE").expect("use the acceptance driver"),
    );
    let os = std::env::var("KANADE_MACOS_CLI_ACCEPTANCE_OS").expect("use the acceptance driver");
    let meta = std::fs::symlink_metadata(&owned).expect("stat disposable scratch root");
    assert!(owned.is_absolute() && meta.is_dir());
    assert_eq!(meta.uid(), Owner::current().uid);
    assert_eq!(meta.mode() & 0o777, 0o700);
    let [old_pin, new_pin]: [Pin; 2] = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/ci/macos_cli_acceptance_pins.json"
    )))
    .expect("two pinned release tarballs");

    println!("KANADE_ACCEPTANCE_BEGIN fresh_install");
    let fx = fixture(&owned, &os);
    let old = package(&fx, &cache, &old_pin);
    let inst = installer(&fx);
    check_install(
        &fx,
        &old,
        fx.run(&inst, &old).unwrap(),
        InstallOutcome::Installed,
    );
    println!("KANADE_ACCEPTANCE_PASS fresh_install");

    println!("KANADE_ACCEPTANCE_BEGIN same_version_noop");
    let exe = fx.exe_path();
    let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
    let old_exe_id = file_id(&exe);
    let old_receipt_id = file_id(&receipt);
    let old_receipt = fx.receipt_raw().unwrap();
    let noop = fx.run(&inst, &old).expect("verified same-version no-op");
    assert_eq!(noop.outcome, InstallOutcome::NoOp);
    assert_eq!(noop.execution, ExecutionObservation::NotObserved);
    assert_eq!(noop.recovered, None);
    assert_eq!(noop.staging_cleanup, None);
    assert_eq!(noop.receipt, check_pair(&fx, &old));
    assert_eq!(fx.receipt_raw().unwrap(), old_receipt);
    assert_eq!(file_id(&exe), old_exe_id);
    assert_eq!(file_id(&receipt), old_receipt_id);
    println!("KANADE_ACCEPTANCE_PASS same_version_noop");

    println!("KANADE_ACCEPTANCE_BEGIN update_running_old_cli");
    let new = package(&fx, &cache, &new_pin);
    check_running_update(&fx, &inst, &new, old_exe_id);
    println!("KANADE_ACCEPTANCE_PASS update_running_old_cli");

    println!("KANADE_ACCEPTANCE_BEGIN interrupt_rollback");
    let recovery = fixture(&owned, &os);
    // Each root provisions the same fixture keys in its own trust store.
    check_install(
        &recovery,
        &old,
        recovery.run(&installer(&recovery), &old).unwrap(),
        InstallOutcome::Installed,
    );
    let prior_receipt = recovery.receipt_raw().unwrap();
    let journal_path = recovery.roots.deploy_dir.join(JOURNAL_NAME);
    let commit_fault = AtomicBool::new(false);
    let interrupted = installer(&recovery).with_faults(Box::new(Hook(Box::new(move |point| {
        match point {
            Point::BeforePhase(Phase::Committed) => {
                let raw = std::fs::read(&journal_path).expect("read journal before commit");
                assert_eq!(JournalFile::parse(&raw).unwrap().body.phase, Phase::ReceiptWritten);
                commit_fault.store(true, Ordering::Relaxed);
                println!("Injecting EIO at BeforePhase(Committed), after receipt read-back and ReceiptWritten");
                Fault::Errno(libc::EIO)
            }
            Point::AfterPhase(Phase::RollingBack) if commit_fault.load(Ordering::Relaxed) => {
                println!("Injecting synthetic Crash at AfterPhase(RollingBack), before restoration");
                Fault::Crash
            }
            _ => Fault::Pass,
        }
    }))));
    assert!(matches!(
        recovery.run(&interrupted, &new),
        Err(InstallError::Interrupted)
    ));
    drop(interrupted);
    let journal = recovery
        .journal()
        .expect("durable interrupted rollback journal");
    assert_eq!(journal.phase, Phase::RollingBack);
    assert_eq!(journal.new_receipt, check_pair(&recovery, &new).body);
    println!("KANADE_ACCEPTANCE_PASS interrupt_rollback");

    println!("KANADE_ACCEPTANCE_BEGIN recover_prior_pair");
    let recovered = recovery
        .run(&installer(&recovery), &old)
        .expect("recover with a fresh unhooked installer");
    assert_eq!(recovered.outcome, InstallOutcome::NoOp);
    assert!(recovered.recovered.is_some(), "no-op must report recovery");
    assert_eq!(recovered.staging_cleanup, None);
    assert_eq!(recovery.journal().unwrap().phase, Phase::RolledBack);
    assert_eq!(recovered.receipt, check_pair(&recovery, &old));
    assert_eq!(recovery.receipt_raw().unwrap(), prior_receipt);
    let line = RealProbe::default()
        .version_line(&recovery.exe_path())
        .expect("execute restored CLI");
    assert_eq!(line, expected_line(&old.version));
    println!("Observed restored executable version: {line}");
    println!("KANADE_ACCEPTANCE_PASS recover_prior_pair");
}
