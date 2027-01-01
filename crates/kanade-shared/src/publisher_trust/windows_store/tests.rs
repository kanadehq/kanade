use std::cell::Cell;
use std::io::{BufRead, BufReader, Read};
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
    static SHARING_RETRIED: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn checkpoint(stage: u8) -> Result<(), TrustError> {
    if PAUSE.get() == stage {
        println!("RENAME CHECKPOINT {stage}");
        io::stdout().flush().unwrap();
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
    }
    if stage == 3 {
        SHARING_RETRIED.set(true);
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
    let error = replacement_guard(&parent, STATE_FILE).unwrap_err();
    assert!(is_error(&error, ERROR_SHARING_VIOLATION.0));
    assert_eq!(std::fs::read(&target).unwrap(), b"old record");
    drop(scanner);
    let mut reader = File::options()
        .read(true)
        .share_mode(ALL_SHARE.0)
        .open(&target)
        .unwrap();
    let guard = replacement_guard(&parent, STATE_FILE).unwrap().unwrap();
    rename(&source, &parent, STATE_FILE, true).unwrap();
    drop(guard);
    drop(source);
    let mut old = Vec::new();
    reader.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"old record");
    drop(reader);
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
fn native_writer_waits_past_the_sharing_budget_on_ntfs() {
    let defaults = Store::new(None).unwrap();
    let fixture = tempfile::tempdir_in(&defaults.program_data).unwrap();
    Volume::walk_start(fixture.path()).unwrap();
    let path = fixture.path().join(LOCK_FILE);
    let first = File::create(&path).unwrap();
    let second = File::options()
        .read(true)
        .write(true)
        .share_mode(PIN_SHARE.0)
        .open(path)
        .unwrap();
    lock_writer(&first).unwrap();
    let (started, ready) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        started.send(()).unwrap();
        finished.send(lock_writer(&second)).unwrap();
    });
    ready.recv_timeout(WAIT).unwrap();
    let while_held = result.recv_timeout(WAIT + INTERVAL * 10);
    drop(first);
    assert!(matches!(while_held, Err(mpsc::RecvTimeoutError::Timeout)));
    result.recv_timeout(WAIT * 3).unwrap().unwrap();
    waiter.join().unwrap();
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn delivery_reads_do_not_open_the_private_installer_directory() {
    let fixture = Fixture::new();
    let parent = Store::new(Some(fixture.0.clone()))
        .unwrap()
        .directory(false)
        .unwrap()
        .unwrap();
    let kanade = parent
        .child(OsStr::new("Kanade"), true, false, &|_| Ok(()))
        .unwrap()
        .unwrap();
    let delivery = fixture.0.join("Kanade").join("publisher-trust-delivery");
    let deploy = fixture.0.join("Kanade").join("deploy");
    let open = |path| {
        let mut driver = Store::new(Some(path)).unwrap();
        driver.program_data = fixture.0.clone();
        PublisherTrustStore::with_storage(
            StoreStorage::WindowsDelivery(Box::new(driver)),
            Arc::new(Clock(BASE)),
        )
    };
    let s = open(delivery.clone());
    s.provision_root(&TrustRoot::from_signing_key(&root()).to_root_json())
        .unwrap();
    s.apply(&signed(1, false)).unwrap();
    drop(s);

    // An exclusive handle makes deploy inaccessible to a second directory
    // open, independent of the elevated test runner's token.
    let descriptor = creation_descriptor(Area::Lock).unwrap();
    let private = open_relative(
        &kanade.file,
        OsStr::new("deploy"),
        DIR_ACCESS,
        FILE_SHARE_MODE(0),
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
        Some(&descriptor),
    )
    .unwrap();
    let blocked = open_relative(
        &kanade.file,
        OsStr::new("deploy"),
        DIR_ACCESS,
        PIN_SHARE,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
        None,
    )
    .unwrap_err();
    assert!(is_error(&blocked, ERROR_SHARING_VIOLATION.0));

    let s = open(delivery);
    assert_eq!(s.status().health, "ok");
    assert!(
        s.authorize(publisher().trusted_key().key_id().as_str())
            .is_ok()
    );
    drop(private);
    assert!(
        matches!(open(deploy).load_root(), Err(TrustError::Broken(message))
        if message.contains("separate from installer"))
    );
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
        let mut reader = driver.open_record(STATE_FILE).unwrap().unwrap();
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
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, old);
    });
    f.read(2, BASE + 20);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn successor_expiring_during_sharing_retry_checkpoints_the_baseline() {
    const DEADLINE: u64 = BASE + 150;

    struct RetryClock(Mutex<Option<File>>);

    impl WallClock for RetryClock {
        fn unix_now(&self) -> u64 {
            if SHARING_RETRIED.get() {
                drop(self.0.lock().unwrap().take());
                DEADLINE
            } else {
                DEADLINE - 30
            }
        }

        fn monotonic(&self) -> Duration {
            Duration::ZERO
        }
    }

    let f = Fixture::new();
    let old: Record = serde_json::from_slice(&f.read(1, BASE)).unwrap();
    let scanner = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(f.0.join(STATE_FILE))
        .unwrap();
    let s = PublisherTrustStore::open_windows_delivery(
        Some(f.0.clone()),
        Arc::new(RetryClock(Mutex::new(Some(scanner)))),
    )
    .unwrap();
    let revoked = publisher().trusted_key().key_id().as_str().to_owned();
    let claims =
        TrustStateClaims::new("fleet".into(), 2, BASE, DEADLINE, vec![], vec![revoked]).unwrap();
    let candidate = sign_trust_state(&claims, &root());
    assert_eq!(
        s.apply_synchronized(&candidate).unwrap_err(),
        TrustError::Expired
    );
    assert!(SHARING_RETRIED.get());
    let checkpoint: Record = serde_json::from_slice(&f.read(1, DEADLINE)).unwrap();
    assert_eq!(checkpoint.state, old.state);
    // Reopen with a wall clock just before the deadline. The saved
    // observation still bars the candidate, not the unexpired baseline.
    assert_eq!(
        store(&f.0, DEADLINE - 1)
            .apply_synchronized(&candidate)
            .unwrap_err(),
        TrustError::Expired
    );
    f.read(1, DEADLINE);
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
        let reader = wait_for_checkpoint(&mut child.0, stage);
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

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn confirmed_unchanged_records_are_not_flushed_again() {
    let f = Fixture::new();
    let s = store(&f.0, BASE);
    let next = signed(2, false);
    let sync = |s: &PublisherTrustStore, state: &[u8], outcome| {
        assert_eq!(s.apply_synchronized(state).unwrap().outcome, outcome);
    };
    sync(&s, &next, ApplyOutcome::Advanced);
    assert_eq!(s.delivery_volume_flushes(), 1);
    for _ in 0..3 {
        sync(&s, &next, ApplyOutcome::Unchanged);
    }
    assert_eq!(s.delivery_volume_flushes(), 1);
    // A new instance, as after a restart, confirms the visible record once.
    let restarted = store(&f.0, BASE);
    for _ in 0..3 {
        sync(&restarted, &next, ApplyOutcome::Unchanged);
    }
    assert_eq!(restarted.delivery_volume_flushes(), 1);
    // A replacement refused before rename leaves the same file installed and
    // keeps its confirmation.
    let blocked = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(f.0.join(STATE_FILE))
        .unwrap();
    let err = s.apply_synchronized(&signed(3, false)).unwrap_err();
    assert!(err.to_string().contains("previous value retained"), "{err}");
    drop(blocked);
    sync(&s, &next, ApplyOutcome::Unchanged);
    assert_eq!(s.delivery_volume_flushes(), 1);
    // Another writer's replacement is a different file and is confirmed again.
    let third = signed(3, false);
    assert_eq!(
        store(&f.0, BASE).apply(&third).unwrap(),
        ApplyOutcome::Advanced
    );
    for _ in 0..2 {
        sync(&s, &third, ApplyOutcome::Unchanged);
    }
    assert_eq!(s.delivery_volume_flushes(), 2);
    f.read(3, BASE);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn stopped_writer_abandons_the_lock_wait_and_does_not_start_a_commit() {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    // Clock reads: 0 at open, 1 under the writer lock, 2 just before rename
    // (after staging). Raises the stop flag on the chosen read.
    struct StopClock(Arc<AtomicBool>, AtomicU8, u8);
    impl WallClock for StopClock {
        fn unix_now(&self) -> u64 {
            if self.1.fetch_add(1, Ordering::SeqCst) == self.2 {
                self.0.store(true, Ordering::SeqCst);
            }
            BASE
        }
        fn monotonic(&self) -> Duration {
            Duration::ZERO
        }
    }

    let f = Fixture::new();
    let old = f.read(1, BASE);
    let flag = Arc::new(AtomicBool::new(false));
    let stop = flag.clone();
    let s = PublisherTrustStore::open_windows_delivery_with_stop(
        f.0.clone(),
        Arc::new(Clock(BASE)),
        Arc::new(move || stop.load(Ordering::SeqCst)),
    )
    .unwrap();
    let held = Store::new(Some(f.0.clone())).unwrap().lock(false).unwrap();
    let (send, receive) = mpsc::channel();
    let writer = std::thread::spawn(move || send.send(s.apply_synchronized(&signed(2, false))));
    assert!(matches!(
        receive.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    flag.store(true, Ordering::SeqCst);
    let result = receive.recv_timeout(WAIT).unwrap();
    assert!(matches!(result, Err(TrustError::Storage(_))), "{result:?}");
    writer.join().unwrap().unwrap();
    drop(held);
    assert_eq!(f.read(1, BASE), old);

    // Stop under the lock (no staging), after staging (before rename), and
    // before an unconfirmed unchanged record would be volume-flushed.
    for (state, trigger) in [
        (signed(2, false), 1),
        (signed(2, false), 2),
        (signed(1, false), 1),
    ] {
        let flag = Arc::new(AtomicBool::new(false));
        let stop = flag.clone();
        let s = PublisherTrustStore::open_windows_delivery_with_stop(
            f.0.clone(),
            Arc::new(StopClock(flag, AtomicU8::new(0), trigger)),
            Arc::new(move || stop.load(Ordering::SeqCst)),
        )
        .unwrap();
        let result = s.apply_synchronized(&state);
        assert!(
            matches!(result, Err(TrustError::Storage(_))),
            "{trigger}: {result:?}"
        );
        assert_eq!(s.delivery_volume_flushes(), 0);
        assert_eq!(f.read(1, BASE), old);
        let mut names: Vec<_> = std::fs::read_dir(&f.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [ROOT_FILE, STATE_FILE, LOCK_FILE]);
    }
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn synchronization_refuses_a_missing_or_unsafe_lock_without_repair() {
    let f = Fixture::new();
    let s = store(&f.0, BASE);
    s.synchronization_ready().unwrap();
    let lock = f.0.join(LOCK_FILE);
    let saved = f.0.join("saved-lock");
    std::fs::rename(&lock, &saved).unwrap();
    assert!(matches!(
        s.synchronization_ready(),
        Err(TrustError::Broken(_))
    ));
    assert!(!lock.exists(), "the probe recreated write.lock");
    std::fs::rename(&saved, &lock).unwrap();
    s.synchronization_ready().unwrap();
    let icacls = |args: &[&str]| {
        let o = Command::new("icacls.exe")
            .arg(&lock)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    };
    icacls(&["/grant", "*S-1-5-32-545:(R)"]);
    assert!(matches!(
        s.synchronization_ready(),
        Err(TrustError::Broken(_))
    ));
    icacls(&["/remove:g", "*S-1-5-32-545"]);
    s.synchronization_ready().unwrap();
}

#[test]
fn artifact_setting_empty_invalid_and_overlap() {
    let dir = Store::new(None)
        .unwrap()
        .program_data
        .join(format!("kanade-trust-test-{}", uuid::Uuid::new_v4()));
    for (case, value) in [
        ("empty", OsStr::new("")),
        ("invalid", OsStr::new("relative-artifact-directory")),
        ("overlap", dir.as_os_str()),
    ] {
        let output = helper(&dir)
            .env("KANADE_TEST_TRUST_ARTIFACT_CASE", case)
            .env(ARTIFACT_TRUST_DIR_ENV, value)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{case}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!dir.exists());
    }
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn artifact_alias_created_during_lock_acquisition_blocks_writer() {
    let f = Fixture::new();
    let old = f.read(1, BASE);
    let alias = f.0.with_extension("alias");
    let mut child = ChildGuard(
        helper(&f.0)
            .env("KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR", &alias)
            .env("KANADE_TEST_TRUST_PAUSE", "4")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let reader = wait_for_checkpoint(&mut child.0, 4);
    std::os::windows::fs::symlink_dir(&f.0, &alias).unwrap();
    drop(child.0.stdin.take()); // Resume the child after installing the alias.
    let result = child.0.wait();
    std::fs::remove_dir(&alias).unwrap();
    reader.join().unwrap();
    assert!(result.unwrap().success());
    assert_eq!(f.read(1, BASE), old);
}

fn wait_for_checkpoint(child: &mut Child, stage: u8) -> std::thread::JoinHandle<()> {
    let stdout = child.stdout.take().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let checkpoint = format!("RENAME CHECKPOINT {stage}");
        let mut lines = BufReader::new(stdout).lines();
        for line in lines.by_ref() {
            if line.unwrap() == checkpoint {
                send.send(()).unwrap();
                break;
            }
        }
        for line in lines {
            eprintln!("{}", line.unwrap());
        }
    });
    receive.recv_timeout(Duration::from_secs(15)).unwrap();
    reader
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
#[ignore = "child of the Windows trust store process tests"]
fn process_helper() {
    let path = std::env::var_os("KANADE_TEST_TRUST_PATH").expect("missing parent test fixture");
    if let Ok(case) = std::env::var("KANADE_TEST_TRUST_ARTIFACT_CASE") {
        let s = store(Path::new(&path), BASE);
        if case == "empty" {
            assert_eq!(s.load_root().unwrap_err(), TrustError::NoRoot);
            assert_eq!(s.status().health, "no-root");
        } else {
            let error = s
                .provision_root(&TrustRoot::from_signing_key(&root()).to_root_json())
                .unwrap_err()
                .to_string();
            let reason = match case.as_str() {
                "invalid" => "must be absolute",
                "overlap" => "must be separate",
                _ => panic!("unexpected artifact case"),
            };
            assert!(
                error.contains(ARTIFACT_TRUST_DIR_ENV) && error.contains(reason),
                "{error}"
            );
        }
        return;
    }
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
    if PAUSE.get() == 4 {
        let driver = Store::new(Some(PathBuf::from(path))).unwrap();
        assert!(matches!(
            driver.lock(false),
            Err(TrustError::Broken(_) | TrustError::Storage(_))
        ));
    } else {
        store(Path::new(&path), BASE + 3601)
            .apply_synchronized(&signed(2, false))
            .unwrap();
    }
}

fn publication(path: &Path, artifact: Option<PathBuf>, now: u64) -> PublisherTrustStore {
    PublisherTrustStore::open_windows_publication(
        path.to_owned(),
        artifact,
        Arc::new(Clock(now)),
        Arc::new(|| false),
    )
    .unwrap()
}

fn names(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn publication_snapshot_flushes_only_new_records_and_checkpoints() {
    use crate::publisher_trust::{CLOCK_TOLERANCE_SECS, HIGH_WATER_PERSIST_SECS};

    let f = Fixture::new();
    let canonical = |sequence| {
        verify_trust_state(
            &signed(sequence, false),
            &TrustRoot::from_signing_key(&root()),
        )
        .unwrap()
    };
    // First confirmation after open flushes once; unchanged snapshots,
    // including the pre-CAS retake, do not.
    let s = publication(&f.0, None, BASE + 10);
    for _ in 0..4 {
        let (snapshot, pin) = s.publication_snapshot_with_pin().unwrap();
        assert_eq!(pin, TrustRoot::from_signing_key(&root()));
        assert_eq!(snapshot.sequence, 1);
        assert_eq!(snapshot.canonical_bytes, canonical(1).canonical_bytes());
        assert_eq!(snapshot.digest, canonical(1).digest_hex());
    }
    assert_eq!(s.delivery_volume_flushes(), 1);
    f.read(1, BASE);

    // A CLI replacement is a new file and is confirmed once.
    assert_eq!(
        store(&f.0, BASE + 10).apply(&signed(2, false)).unwrap(),
        ApplyOutcome::Advanced
    );
    for _ in 0..3 {
        assert_eq!(s.publication_snapshot().unwrap().sequence, 2);
    }
    assert_eq!(s.delivery_volume_flushes(), 2);

    // The hourly checkpoint persists and flushes once; the checkpointed
    // record is then already confirmed.
    let hourly = BASE + 10 + HIGH_WATER_PERSIST_SECS;
    let s = publication(&f.0, None, hourly);
    for _ in 0..3 {
        assert_eq!(s.publication_snapshot().unwrap().sequence, 2);
    }
    assert_eq!(s.delivery_volume_flushes(), 1);
    f.read(2, hourly);

    // The first observed expiry is checkpointed durably and never returned.
    let expired = EXPIRES + 1;
    let s = publication(&f.0, None, expired);
    for _ in 0..3 {
        assert_eq!(s.publication_snapshot().unwrap_err(), TrustError::Expired);
    }
    assert_eq!(s.delivery_volume_flushes(), 1);
    let record = f.read(2, expired);

    // A clock moved backwards: beyond the tolerance it is uncertain, within
    // it the persisted high-water mark still expires the state.
    let s = publication(&f.0, None, expired - CLOCK_TOLERANCE_SECS - 1);
    assert!(matches!(
        s.publication_snapshot(),
        Err(TrustError::ClockUncertain(_))
    ));
    let s = publication(&f.0, None, expired - CLOCK_TOLERANCE_SECS + 1);
    assert_eq!(s.publication_snapshot().unwrap_err(), TrustError::Expired);
    assert_eq!(f.read(2, expired), record);
    assert_eq!(names(&f.0), [ROOT_FILE, STATE_FILE, LOCK_FILE]);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn publication_source_refuses_other_operations_and_stops_waiting() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let f = Fixture::new();
    let old = f.read(1, BASE);
    let s = publication(&f.0, None, BASE);
    assert!(matches!(
        s.apply(&signed(2, false)),
        Err(TrustError::Broken(_))
    ));
    assert!(matches!(
        s.apply_synchronized(&signed(2, false)),
        Err(TrustError::Broken(_))
    ));
    assert!(matches!(
        s.provision_root(&TrustRoot::from_signing_key(&root()).to_root_json()),
        Err(TrustError::Broken(_))
    ));
    assert!(matches!(
        s.synchronization_ready(),
        Err(TrustError::Broken(_))
    ));
    assert_eq!(s.status().health, "broken");
    // A synchronization store never serves publication.
    assert!(matches!(
        store(&f.0, BASE).publication_snapshot(),
        Err(TrustError::Broken(_))
    ));
    assert_eq!(s.delivery_volume_flushes(), 0);
    assert_eq!(f.read(1, BASE), old);

    // A stop abandons the writer-lock wait without touching the record.
    let flag = Arc::new(AtomicBool::new(false));
    let stop = flag.clone();
    let s = PublisherTrustStore::open_windows_publication(
        f.0.clone(),
        None,
        Arc::new(Clock(BASE)),
        Arc::new(move || stop.load(Ordering::SeqCst)),
    )
    .unwrap();
    let held = Store::new(Some(f.0.clone())).unwrap().lock(false).unwrap();
    let (send, receive) = mpsc::channel();
    let waiter = std::thread::spawn(move || send.send(s.publication_snapshot()));
    assert!(matches!(
        receive.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    flag.store(true, Ordering::SeqCst);
    let result = receive.recv_timeout(WAIT).unwrap();
    assert!(matches!(result, Err(TrustError::Storage(_))), "{result:?}");
    waiter.join().unwrap().unwrap();
    drop(held);
    assert_eq!(f.read(1, BASE), old);

    // Missing write.lock is refused and not recreated.
    let lock = f.0.join(LOCK_FILE);
    let saved = f.0.join("saved-lock");
    std::fs::rename(&lock, &saved).unwrap();
    let s = publication(&f.0, None, BASE);
    assert!(matches!(
        s.publication_snapshot(),
        Err(TrustError::Broken(_))
    ));
    assert!(
        !lock.exists(),
        "the publication source recreated write.lock"
    );
    std::fs::rename(&saved, &lock).unwrap();
    assert_eq!(f.read(1, BASE), old);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn publication_source_proves_separation_by_handle_identity() {
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    let f = Fixture::new();
    let old = f.read(1, BASE);
    // A reparse point in the artifact path is refused by the checked walk,
    // which reports it as a storage error naming the artifact setting.
    let refused_as = |artifact: PathBuf, case: &str, reparse: bool| {
        let s = publication(&f.0, Some(artifact), BASE + 10);
        let result = s.publication_snapshot();
        let reason = match &result {
            Err(TrustError::Broken(_)) => !reparse,
            Err(TrustError::Storage(e)) => reparse && e.contains(ARTIFACT_TRUST_DIR_ENV),
            _ => false,
        };
        assert!(reason, "{case}: {result:?}");
        assert_eq!(s.delivery_volume_flushes(), 0, "{case}");
        assert_eq!(f.read(1, BASE), old, "{case}");
        assert_eq!(names(&f.0), [ROOT_FILE, STATE_FILE, LOCK_FILE], "{case}");
    };
    let refused = |artifact: PathBuf, case: &str| refused_as(artifact, case, false);
    refused(f.0.clone(), "same path");
    let upper = PathBuf::from(f.0.to_string_lossy().to_uppercase());
    refused(upper, "different letter case");
    refused(f.0.parent().unwrap().to_owned(), "ancestor");
    refused(f.0.with_extension("missing"), "missing artifact directory");
    let alias = f.0.with_extension("alias");
    std::os::windows::fs::symlink_dir(&f.0, &alias).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        refused_as(alias.clone(), "directory symbolic link", true)
    }));
    std::fs::remove_dir(&alias).unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    // An 8.3 alias names the same directory without any reparse point; only
    // the handle identity can tell. Volumes without short names skip it.
    let wide = wide_z(f.0.as_os_str());
    let mut short = vec![0u16; 1024];
    // SAFETY: NUL-terminated input and a writable output buffer.
    let len = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut short)) } as usize;
    let short = PathBuf::from(OsString::from_wide(&short[..len]));
    if len > 0 && short != f.0 {
        refused(short, "8.3 short name");
    } else {
        eprintln!("8.3 names unavailable on this volume; short-name alias not exercised");
    }

    // A separate protected artifact store does not stop the mirror.
    let artifact = Fixture::new();
    let s = publication(&f.0, Some(artifact.0.clone()), BASE + 10);
    assert_eq!(s.publication_snapshot().unwrap().sequence, 1);
    assert_eq!(s.delivery_volume_flushes(), 1);
    // The artifact store is never written by the publication source.
    artifact.read(1, BASE);
}

/// A disposable stand-in for ProgramData, protected like the real one, so
/// the installer area `<root>\Kanade\deploy` can be exercised without
/// touching the real `%ProgramData%\Kanade`.
struct ProgramDataRoot(PathBuf);

impl ProgramDataRoot {
    fn new() -> Self {
        let root = Self(
            Store::new(None)
                .unwrap()
                .program_data
                .join(format!("kanade-trust-test-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir(&root.0).unwrap();
        for args in [
            &["/setowner", "*S-1-5-32-544"][..],
            &[
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                "*S-1-5-32-545:(OI)(CI)RX",
            ],
        ] {
            let out = Command::new("icacls.exe")
                .arg(&root.0)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        root
    }

    /// The publication source as the Backend opens it, with this root in
    /// place of the ProgramData known folder.
    fn source(&self, dir: &Path) -> Store {
        let mut source = Store::new(Some(dir.to_owned()))
            .unwrap()
            .with_stop(Arc::new(|| false))
            .for_publication(None);
        source.program_data = self.0.clone();
        source
    }

    fn publication(&self, dir: &Path) -> PublisherTrustStore {
        PublisherTrustStore::with_storage(
            StoreStorage::WindowsDelivery(Box::new(self.source(dir))),
            Arc::new(Clock(BASE + 10)),
        )
    }
}

impl Drop for ProgramDataRoot {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("could not clean test directory: {e}");
        }
    }
}

fn provision(dir: &Path) {
    let s = store(dir, BASE);
    s.provision_root(&TrustRoot::from_signing_key(&root()).to_root_json())
        .unwrap();
    assert_eq!(s.apply(&signed(1, false)).unwrap(), ApplyOutcome::Advanced);
}

#[test]
#[ignore = "requires elevated Windows on real local NTFS"]
fn publication_source_is_separate_from_the_installer_area() {
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    let inside = ProgramDataRoot::new();
    let deploy = inside.0.join("Kanade").join("deploy");
    std::fs::create_dir_all(&deploy).unwrap();
    let nested = deploy.join("delivery");
    provision(&nested);
    // The delivery store itself named `Kanade`, so it contains the installer.
    let containing = ProgramDataRoot::new();
    let kanade = containing.0.join("Kanade");
    provision(&kanade);
    std::fs::create_dir(kanade.join("deploy")).unwrap();

    let wide = wide_z(nested.as_os_str());
    let mut short = vec![0u16; 1024];
    // SAFETY: NUL-terminated input and a writable output buffer.
    let len = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut short)) } as usize;
    let short = PathBuf::from(OsString::from_wide(&short[..len]));
    let mut cases = vec![
        (&inside, nested.clone(), "inside the installer directory"),
        (
            &inside,
            PathBuf::from(nested.to_string_lossy().to_uppercase()),
            "inside it, other letter case",
        ),
        (
            &containing,
            kanade.clone(),
            "containing the installer directory",
        ),
    ];
    if len > 0 && short != nested {
        cases.push((&inside, short, "inside it, 8.3 short name"));
    } else {
        eprintln!("8.3 names unavailable on this volume; short-name alias not exercised");
    }
    for (root, path, case) in cases {
        let real = if root.0 == inside.0 { &nested } else { &kanade };
        let record = std::fs::read(real.join(STATE_FILE)).unwrap();
        let before = names(real);
        // The handle-identity check on its own, without the name check that
        // runs before it in `directory()`.
        let (dir, missing) = walk_existing(&path).unwrap();
        assert!(!missing, "{case}");
        let error = root.source(&path).check_identity(&dir).unwrap_err();
        assert!(
            matches!(&error, TrustError::Broken(m) if m.contains("installer")),
            "{case}: {error:?}"
        );
        drop(dir);
        // The whole publication source: refused, and nothing is written.
        let s = root.publication(&path);
        let result = s.publication_snapshot();
        assert!(
            matches!(&result, Err(TrustError::Broken(m)) if m.contains("installer")),
            "{case}: {result:?}"
        );
        assert_eq!(s.delivery_volume_flushes(), 0, "{case}");
        assert_eq!(
            std::fs::read(real.join(STATE_FILE)).unwrap(),
            record,
            "{case}"
        );
        assert_eq!(names(real), before, "{case}");
    }

    // Control: a sibling of the installer area under the same root.
    let sibling = inside.0.join("delivery");
    provision(&sibling);
    let (dir, _) = walk_existing(&sibling).unwrap();
    inside.source(&sibling).check_identity(&dir).unwrap();
    drop(dir);
    let s = inside.publication(&sibling);
    assert_eq!(s.publication_snapshot().unwrap().sequence, 1);
    assert_eq!(s.delivery_volume_flushes(), 1);
}
