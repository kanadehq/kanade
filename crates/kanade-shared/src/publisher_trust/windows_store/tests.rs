use std::cell::Cell;
use std::io::{BufRead, BufReader};
use std::os::windows::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

use super::*;
use crate::package_manifest::PublisherSigningKey;
use crate::publisher_trust::{
    ApplyOutcome, PublisherEntry, PublisherTrustStore, Record, StoreStorage, TrustRoot,
    TrustStateClaims, WallClock, sign_trust_state, verify_trust_state,
};

const BASE: u64 = 1_800_000_000;
const EXPIRES: u64 = BASE + 7200;

thread_local! {
    static PAUSE: Cell<u8> = const { Cell::new(0) };
    static FAIL_FLUSH: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn checkpoint(stage: u8) -> Result<(), TrustError> {
    if PAUSE.get() == stage {
        println!("RENAME CHECKPOINT {stage}");
        io::stdout().flush().unwrap();
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
    }
    if stage == 2 && FAIL_FLUSH.replace(false) {
        return Err(storage(
            "delivery replacement outcome uncertain",
            "injected volume flush failure",
        ));
    }
    Ok(())
}

struct Clock(u64);

impl WallClock for Clock {
    fn unix_now(&self) -> u64 {
        self.0
    }
    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

fn store(path: &Path, now: u64) -> PublisherTrustStore {
    PublisherTrustStore::open_windows_delivery(Some(path.to_owned()), Arc::new(Clock(now))).unwrap()
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = Store::new(None)
            .unwrap()
            .program_data
            .join(format!("kanade-trust-test-{}", uuid::Uuid::new_v4()));
        let fixture = Self(path);
        let store = store(&fixture.0, BASE);
        store
            .provision_root(&TrustRoot::from_signing_key(&root()).to_root_json())
            .unwrap();
        assert_eq!(
            store.apply(&signed(1, false)).unwrap(),
            ApplyOutcome::Advanced
        );
        fixture
    }

    fn read(&self, sequence: u64, high_water: u64) -> Vec<u8> {
        // Reopen the protected directory and verify the signed record, not a
        // cached status. Then inspect the same envelope's persisted clock.
        let store = store(&self.0, BASE);
        let state = store.status().state.unwrap();
        assert_eq!(state.sequence, sequence);
        let bytes = store.storage.read(STATE_FILE).unwrap().unwrap();
        let record: Record = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(record.high_water, high_water);
        bytes
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("could not clean test directory: {e}");
        }
    }
}

fn root() -> PublisherSigningKey {
    PublisherSigningKey::from_seed([1; 32])
}
fn publisher() -> PublisherSigningKey {
    PublisherSigningKey::from_seed([2; 32])
}

fn signed(sequence: u64, revoked: bool) -> Vec<u8> {
    let publisher = publisher().trusted_key();
    let (active, revoked) = if revoked {
        (vec![], vec![publisher.key_id().as_str().to_owned()])
    } else {
        (
            vec![PublisherEntry::new(publisher, BASE, EXPIRES).unwrap()],
            vec![],
        )
    };
    let claims =
        TrustStateClaims::new("fleet".into(), sequence, BASE, EXPIRES, active, revoked).unwrap();
    sign_trust_state(&claims, &root())
}

#[test]
fn local_ntfs_path_checks_run_without_elevation() {
    let defaults = Store::new(None).unwrap();
    assert_eq!(
        defaults.path,
        defaults
            .program_data
            .join("Kanade/publisher-trust-delivery")
    );
    let (root, _) = Volume::walk_start(&defaults.program_data).unwrap();
    assert!(root.parent.is_none());
    let missing = defaults
        .program_data
        .join(format!("kanade-missing-{}", uuid::Uuid::new_v4()));
    let s = store(&missing, BASE);
    assert_eq!(s.apply(&signed(1, false)).unwrap_err(), TrustError::NoRoot);
    assert_eq!(s.status().health, "no-root");
    assert!(!missing.exists());
    for path in [
        Path::new("relative"),
        Path::new(r"\\host\share\trust"),
        Path::new(r"C:\bad:stream\trust"),
    ] {
        assert!(matches!(
            store(path, BASE).load_root(),
            Err(TrustError::Broken(_))
        ));
    }
}

#[test]
fn native_relative_replace_and_handle_checks_on_ntfs() {
    let defaults = Store::new(None).unwrap();
    let fixture = tempfile::tempdir_in(&defaults.program_data).unwrap();
    let path = fixture.path();
    Volume::walk_start(path).unwrap();
    let parent = File::options()
        .access_mode(DIR_ACCESS.0)
        .share_mode(PIN_SHARE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)
        .unwrap();
    let target = path.join(STATE_FILE);
    std::fs::write(&target, b"old record").unwrap();
    let mut source = open_relative(
        &parent,
        OsStr::new("stage"),
        FILE_GENERIC_WRITE | DELETE | CHECK,
        FILE_SHARE_READ,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
        None,
    )
    .unwrap();
    source.write_all(b"whole new record").unwrap();
    source.sync_all().unwrap();
    assert!(rename(&source, &parent, STATE_FILE, false).is_err());
    let scanner = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&target)
        .unwrap();
    let error = rename(&source, &parent, STATE_FILE, true).unwrap_err();
    assert!(is_error(&error, ERROR_ACCESS_DENIED.0) || is_error(&error, ERROR_SHARING_VIOLATION.0));
    assert_eq!(std::fs::read(&target).unwrap(), b"old record");
    drop(scanner);
    rename(&source, &parent, STATE_FILE, true).unwrap();
    drop(source);
    assert!(!path.join("stage").exists());
    assert_eq!(std::fs::read(&target).unwrap(), b"whole new record");

    let link = path.join("linked");
    std::fs::hard_link(&target, &link).unwrap();
    assert!(matches!(
        kind(&File::open(&target).unwrap(), Area::File),
        Err(TrustError::Broken(_))
    ));
    std::fs::remove_file(&link).unwrap();
    assert_eq!(kind(&File::open(&target).unwrap(), Area::File), Ok(()));
    // The same bytes in an ordinary user-created directory must not be
    // accepted by the protected store even when the native rename works.
    assert!(matches!(
        store(path, BASE).load_root(),
        Err(TrustError::Broken(_))
    ));
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn sharing_contention_is_bounded_and_preserves_the_record() {
    let f = Fixture::new();
    let old = f.read(1, BASE);
    let s = store(&f.0, BASE + 20);
    let blocked = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(f.0.join(STATE_FILE))
        .unwrap();
    let start = Instant::now();
    let err = s.apply_synchronized(&signed(2, false)).unwrap_err();
    assert!(err.to_string().contains("previous value retained"), "{err}");
    assert!(start.elapsed() < WAIT * 3);
    assert_eq!(f.read(1, BASE), old);
    let (send, receive) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            receive.recv_timeout(WAIT).unwrap();
            std::thread::sleep(INTERVAL * 4);
            drop(blocked);
        });
        let mut passes = 0;
        let StoreStorage::WindowsDelivery(driver) = &s.storage else {
            unreachable!()
        };
        let _lock = driver.lock(false).unwrap();
        let new = verify_trust_state(&signed(2, false), &s.load_root().unwrap()).unwrap();
        let record = PublisherTrustStore::record_bytes(&new, BASE + 20);
        driver
            .persist(STATE_FILE, &record, true, || {
                passes += 1;
                if passes == 2 {
                    send.send(()).unwrap();
                }
                Ok(())
            })
            .unwrap();
        assert!(passes >= 2);
    });
    f.read(2, BASE + 20);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn indeterminate_commit_resynchronizes_and_retains_trust_rules() {
    let f = Fixture::new();
    let now = BASE + 3601;
    let s = store(&f.0, now);
    let next = signed(2, true);
    FAIL_FLUSH.set(true);
    let e = s.apply_synchronized(&next).unwrap_err();
    assert!(e.to_string().contains("outcome uncertain"), "{e}");
    let new = f.read(2, now);
    assert_eq!(s.apply(&next).unwrap(), ApplyOutcome::Unchanged);
    assert_eq!(
        s.apply_synchronized(&next).unwrap().outcome,
        ApplyOutcome::Unchanged
    );
    assert_eq!(f.read(2, now), new);
    assert!(matches!(
        s.apply(&signed(1, false)),
        Err(TrustError::Rollback(_))
    ));
    assert!(matches!(
        s.apply(&signed(3, false)),
        Err(TrustError::Conflict(_))
    ));
    let key = publisher().trusted_key();
    let key = key.key_id().as_str();
    assert_eq!(s.authorize(key).unwrap_err(), TrustError::PublisherRevoked);
    assert!(matches!(
        store(&f.0, BASE).authorize(key),
        Err(TrustError::ClockUncertain(_))
    ));
    assert_eq!(
        store(&f.0, EXPIRES).authorize(key).unwrap_err(),
        TrustError::Expired
    );
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn unsafe_owner_dacl_reparse_and_hard_links_are_refused() {
    let f = Fixture::new();
    let state = f.0.join(STATE_FILE);
    let link = f.0.join("hard-link");
    std::fs::hard_link(&state, &link).unwrap();
    assert_eq!(store(&f.0, BASE).status().health, "broken");
    std::fs::remove_file(&link).unwrap();
    let actual = f.0.join("original");
    std::fs::rename(&state, &actual).unwrap();
    std::os::windows::fs::symlink_file(&actual, &state).unwrap();
    assert_eq!(store(&f.0, BASE).status().health, "broken");
    std::fs::remove_file(&state).unwrap();
    std::fs::rename(&actual, &state).unwrap();
    f.read(1, BASE);

    let icacls = |args: &[&str]| {
        let o = Command::new("icacls.exe")
            .arg(&state)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    };
    icacls(&["/grant", "*S-1-5-32-545:(W)"]);
    assert_eq!(store(&f.0, BASE).status().health, "broken");
    assert!(store(&f.0, BASE).apply(&signed(2, false)).is_err());
    icacls(&["/remove:g", "*S-1-5-32-545"]);
    f.read(1, BASE);
    let me = Command::new("whoami.exe").output().unwrap();
    assert!(me.status.success());
    let me = String::from_utf8_lossy(&me.stdout);
    icacls(&["/setowner", me.trim()]);
    assert_eq!(store(&f.0, BASE).status().health, "broken");

    let unsafe_parent = tempfile::tempdir_in(&f.0).unwrap();
    assert!(
        Command::new("icacls.exe")
            .arg(unsafe_parent.path())
            .args(["/grant", "*S-1-5-32-545:(DE,DC)"])
            .status()
            .unwrap()
            .success()
    );
    assert!(matches!(
        store(&unsafe_parent.path().join("child"), BASE).load_root(),
        Err(TrustError::Broken(_))
    ));
    let alias = f.0.join("alias");
    std::os::windows::fs::symlink_dir(unsafe_parent.path(), &alias).unwrap();
    assert!(store(&alias.join("child"), BASE).load_root().is_err());
    std::fs::remove_dir(&alias).unwrap();
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn process_termination_before_and_after_rename_leaves_complete_records() {
    let f = Fixture::new();
    for (stage, sequence, high_water) in [(1, 1, BASE), (2, 2, BASE + 3601)] {
        let mut child = ChildGuard(
            helper(&f.0)
                .env("KANADE_TEST_TRUST_PAUSE", stage.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if line.unwrap() == format!("RENAME CHECKPOINT {stage}") {
                    send.send(()).unwrap();
                    break;
                }
            }
        });
        receive.recv_timeout(Duration::from_secs(15)).unwrap();
        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());
        reader.join().unwrap();
        let reopened = helper(&f.0)
            .env("KANADE_TEST_TRUST_READ", format!("{sequence}:{high_water}"))
            .output()
            .unwrap();
        assert!(
            reopened.status.success(),
            "{}",
            String::from_utf8_lossy(&reopened.stdout)
        );
    }
}

fn helper(path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "publisher_trust::windows_store::tests::process_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("KANADE_TEST_TRUST_PATH", path);
    command
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "child of process_termination_before_and_after_rename_leaves_complete_records"]
fn process_helper() {
    let path = std::env::var_os("KANADE_TEST_TRUST_PATH").expect("missing parent test fixture");
    if let Ok(expected) = std::env::var("KANADE_TEST_TRUST_READ") {
        let (sequence, high_water) = expected.split_once(':').unwrap();
        let s = store(Path::new(&path), BASE + 3601);
        let sequence = sequence.parse().unwrap();
        assert_eq!(s.status().state.unwrap().sequence, sequence);
        let bytes = s.storage.read(STATE_FILE).unwrap().unwrap();
        let record: Record = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(record.high_water, high_water.parse::<u64>().unwrap());
        // Termination releases the byte lock; same-state resync must not
        // rewrite the visible record or require deleting a stale lease.
        assert_eq!(
            s.apply_synchronized(&signed(sequence, false))
                .unwrap()
                .outcome,
            ApplyOutcome::Unchanged
        );
        assert_eq!(s.storage.read(STATE_FILE).unwrap().unwrap(), bytes);
        return;
    }
    PAUSE.set(
        std::env::var("KANADE_TEST_TRUST_PAUSE")
            .unwrap()
            .parse()
            .unwrap(),
    );
    store(Path::new(&path), BASE + 3601)
        .apply_synchronized(&signed(2, false))
        .unwrap();
}
