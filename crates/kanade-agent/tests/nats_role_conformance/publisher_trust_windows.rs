//! Elevated Windows cases: the real Agent synchronizing a protected local NTFS
//! delivery store from the pinned broker in users mode, with only the exact
//! two-subject Agent grant. Pins and baselines are provisioned through the
//! same library calls as the administrative CLI; the concurrent writer is the
//! real `kanade` CLI in another process.

use super::*;
use kanade_shared::package_manifest::PublisherSigningKey;
use kanade_shared::publisher_trust::{
    MAX_DELIVERY_STATE_BYTES, PublisherEntry, PublisherTrustStore, StateSummary, SystemClock,
    TrustRoot, TrustStateClaims, hold_trust_store_lock_for_test, sign_trust_state,
};

const SYNC: &str = "publisher trust sync";

/// A store under ProgramData, whose ancestors the protected store accepts.
struct NtfsStore(PathBuf);

impl NtfsStore {
    fn new() -> Self {
        let program_data = std::env::var_os("ProgramData").expect("fixture needs ProgramData");
        Self(
            PathBuf::from(program_data)
                .join(format!("kanade-agent-trust-test-{}", uuid::Uuid::new_v4())),
        )
    }

    fn open(&self) -> PublisherTrustStore {
        PublisherTrustStore::open_windows_delivery(
            Some(self.0.clone()),
            Arc::new(SystemClock::new()),
        )
        .unwrap()
    }

    fn provision(&self, signer: &Signer, baseline: &[u8]) {
        let store = self.open();
        store.provision_root(&signer.root_json()).unwrap();
        store.apply(baseline).unwrap();
    }

    /// Reopen and verify the committed state, not a cached observation.
    fn committed(&self) -> StateSummary {
        let status = self.open().status();
        assert_eq!(status.health, "ok", "{status:?}");
        status.state.unwrap()
    }

    fn record(&self) -> Vec<u8> {
        std::fs::read(self.0.join("state.json")).unwrap()
    }

    fn assert_retained(&self, sequence: u64, record: &[u8]) {
        assert_eq!(self.committed().sequence, sequence);
        assert_eq!(self.record(), record, "the committed record changed");
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn icacls(&self, name: &str, args: &[&str]) {
        let out = std::process::Command::new("icacls.exe")
            .arg(self.0.join(name))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

impl Drop for NtfsStore {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not clean test store: {e}");
        }
    }
}

struct Signer {
    root: PublisherSigningKey,
    other_root: PublisherSigningKey,
    publisher: PublisherSigningKey,
    now: u64,
}

impl Signer {
    fn new() -> Self {
        Self {
            root: PublisherSigningKey::from_seed([41; 32]),
            other_root: PublisherSigningKey::from_seed([42; 32]),
            publisher: PublisherSigningKey::from_seed([43; 32]),
            now: chrono::Utc::now().timestamp() as u64,
        }
    }

    fn root_json(&self) -> Vec<u8> {
        TrustRoot::from_signing_key(&self.root).to_root_json()
    }

    fn publisher_id(&self) -> String {
        self.publisher.trusted_key().key_id().as_str().to_owned()
    }

    fn sign(
        &self,
        root: &PublisherSigningKey,
        sequence: u64,
        active: bool,
        revoked: bool,
    ) -> Vec<u8> {
        let active = if active {
            vec![
                PublisherEntry::new(self.publisher.trusted_key(), self.now - 60, self.now + 3600)
                    .unwrap(),
            ]
        } else {
            vec![]
        };
        let revoked = if revoked {
            vec![self.publisher_id()]
        } else {
            vec![]
        };
        let claims = TrustStateClaims::new(
            "fleet".into(),
            sequence,
            self.now - 60,
            self.now + 3600,
            active,
            revoked,
        )
        .unwrap();
        sign_trust_state(&claims, root)
    }

    fn active(&self, sequence: u64) -> Vec<u8> {
        self.sign(&self.root, sequence, true, false)
    }

    fn revoked(&self, sequence: u64) -> Vec<u8> {
        self.sign(&self.root, sequence, false, true)
    }
}

/// The service has no stdout, so every case reads the Agent's file log.
/// `keep_days` must exceed 1: the appender prunes down to `keep_days - 1`
/// existing files when it opens, so 1 deletes the day's file on each start.
fn write_config(dir: &Path, url: &str, store: &Path) -> PathBuf {
    let config = dir.join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "[agent]\nid = 'trust-host'\nnats_url = '{url}'\n\
             [log]\npath = {:?}\nlevel = 'info'\nkeep_days = 7\n\
             [publisher_trust_sync]\nenabled = true\nstore_dir = {:?}\n",
            dir.join("logs").join("agent.log"),
            store,
        ),
    )
    .unwrap();
    config
}

fn start(url: &str, dir: &Path, store: &Path) -> Proc {
    let mut cmd = Command::new(agent_exe());
    cmd.arg("--config")
        .arg(write_config(dir, url, store))
        .env("KANADE_AGENT_DATA_DIR", dir.join("data"))
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1");
    creds_env(&mut cmd, Role::Agent, false);
    Proc::spawn(cmd, "[agent-trust-ntfs]")
}

/// Every worker line, across Agent restarts and daily log files.
fn sync_lines(dir: &Path) -> Vec<String> {
    log_lines(dir, SYNC)
}

fn log_lines(dir: &Path, needle: &str) -> Vec<String> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("logs"))
        .map(|entries| entries.filter_map(|e| Some(e.ok()?.path())).collect())
        .unwrap_or_default();
    files.sort();
    files
        .iter()
        .flat_map(|file| {
            std::fs::read_to_string(file)
                .unwrap_or_default()
                .lines()
                .filter(|line| line.contains(needle))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The value of `key` in a formatted line; the formatter quotes string fields.
fn value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|token| {
        let (name, value) = token.split_once('=')?;
        (name == key).then(|| value.trim_matches('"'))
    })
}

/// `field` is `key=value`, compared after removing the formatter's quotes.
fn has(line: &str, field: &str) -> bool {
    let (key, expected) = field.split_once('=').expect("key=value field");
    value(line, key) == Some(expected)
}

fn volume_flushes(line: &str) -> u64 {
    value(line, "volume_flushes")
        .unwrap_or_else(|| panic!("no volume_flushes in {line}"))
        .parse()
        .unwrap()
}

/// The worker reported a durable commit, advanced or unchanged.
fn reported_durable(line: &str) -> bool {
    matches!(
        value(line, "result"),
        Some("durable_advanced" | "durable_unchanged")
    )
}

/// A delivery staging file (`persist`'s `.state.json.<hex>.tmp`).
fn staging(name: &str) -> bool {
    name.starts_with(".state.json.") && name.ends_with(".tmp")
}

#[test]
fn log_fields_are_read_through_the_formatter_quotes() {
    let durable = "2026-12-31T00:56:33.473327Z  INFO kanade_agent::publisher_trust_sync: \
                   publisher trust sync revision=1 result=\"durable_advanced\" \
                   root=\"ed25519:5684\" trust_set=fleet sequence=2 digest=b04b \
                   not_after=1798682191 volume_flushes=1";
    assert!(reported_durable(durable));
    assert!(reported_durable(
        &durable.replace("durable_advanced", "durable_unchanged")
    ));
    assert!(has(durable, "result=durable_advanced") && has(durable, "sequence=2"));
    assert!(!has(durable, "sequence=20") && !has(durable, "result=durable"));
    assert_eq!(volume_flushes(durable), 1);
    // The formatter never writes the unquoted form a substring check expects.
    assert!(!durable.contains("result=durable"));
    for other in [
        "publisher trust sync revision=1 result=\"fetched\"",
        "publisher trust sync result=\"role_connection_failed\"",
        "publisher trust sync result=\"stopped\"",
    ] {
        assert!(!reported_durable(other), "{other}");
    }
    assert!(staging(".state.json.0123456789abcdef.tmp"));
    assert!(!staging("state.json") && !staging(".root.json.0123456789abcdef.tmp"));
}

/// Waits for a worker line at or after `from` satisfying `matches`; returns
/// the position after it and the line.
async fn next_sync(
    watch: Vec<Sentinel>,
    dir: &Path,
    from: usize,
    step: &str,
    matches: impl Fn(&str) -> bool,
) -> (usize, String) {
    let mut found = None;
    wait_until(Waiter::new(&CATCH_UP, step, watch), || {
        let lines = sync_lines(dir);
        let result = match lines
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, line)| matches(line))
        {
            Some((i, line)) => {
                found = Some((i + 1, line.clone()));
                Ok(())
            }
            None => Err(lines[from.min(lines.len())..].join("\n")),
        };
        std::future::ready(result)
    })
    .await;
    found.unwrap()
}

async fn next_with(
    watch: Vec<Sentinel>,
    dir: &Path,
    from: usize,
    fields: &[&str],
) -> (usize, String) {
    next_sync(watch, dir, from, &fields.join(" "), |line| {
        fields.iter().all(|field| has(line, field))
    })
    .await
}

/// The result logged for the cycle that fetched `revision`.
async fn result_for(
    watch: Vec<Sentinel>,
    dir: &Path,
    from: usize,
    revision: u64,
) -> (usize, String) {
    let revision = format!("revision={revision}");
    let (fetched, _) = next_with(watch.clone(), dir, from, &[&revision, "result=fetched"]).await;
    next_sync(watch, dir, fetched, "result after fetch", |_| true).await
}

/// Publishes and returns the stream revision. The writer may still be
/// reconnecting after a broker restart, so an unacknowledged attempt is
/// retried; a value the stream did take is superseded by the later revision.
async fn publish(writer: &RoleClient, state: &[u8]) -> u64 {
    let revision = std::cell::Cell::new(None);
    wait_until(
        Waiter::new(&OPERATION, "trust value published", vec![]),
        || async {
            let ack = writer
                .js
                .publish(TRUST_KEY, Bytes::copy_from_slice(state))
                .await
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(ack.stream, kanade_shared::publisher_trust_broker::STREAM);
            revision.set(Some(ack.sequence));
            Ok(())
        },
    )
    .await;
    revision.get().unwrap()
}

async fn auxiliary(broker: &Broker) -> Vec<u64> {
    agent_connections(broker, "any")
        .await
        .into_iter()
        .filter_map(|(name, _, cid)| (name == AUXILIARY).then_some(cid))
        .collect()
}

/// Only the authenticated primary connection is open, and no auxiliary
/// connection other than `known` was ever opened.
async fn only_primary(broker: &Broker, agent: &Proc, known: &[u64]) {
    wait_until(
        Waiter::new(
            &OPERATION,
            "only the primary connection open",
            vec![broker.sentinel.clone(), agent.sentinel.clone()],
        ),
        || async {
            let open = agent_connections(broker, "open").await;
            if matches!(open.as_slice(), [(name, user, _)] if name == PRIMARY && user == "agent") {
                Ok(())
            } else {
                Err(format!("{open:?}"))
            }
        },
    )
    .await;
    assert_only_primary(broker, known).await;
}

fn cli_apply(store: &Path, state: &Path) -> Child {
    let cli = exe("kanade");
    assert!(
        cli.exists(),
        "{} is required (cargo build -p kanade)",
        cli.display()
    );
    Command::new(cli)
        .env("KANADE_NO_AUTOUPDATE", "1")
        .env_remove("KANADE_AUTH_TOKEN")
        .args([
            "--server",
            "nats://127.0.0.1:1",
            "--backend-url",
            "http://127.0.0.1:1",
            "app",
            "trust-store-apply",
            "--dir",
        ])
        .arg(store)
        .arg("--state")
        .arg(state)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn agent_synchronizes_the_protected_ntfs_store() {
    let mut broker = Broker::start_with_users_conf(Auth::Users, &trust_sync_users_conf()).await;
    let writer = trust_stream_writer(&broker).await;
    let dir = TempDir::new().unwrap();
    let logs = dir.path();
    let store = NtfsStore::new();
    let signer = Signer::new();
    let url = broker.url();
    let watch =
        |broker: &Broker, agent: &Proc| vec![broker.sentinel.clone(), agent.sentinel.clone()];

    // Missing store and pin: no auxiliary connection, nothing created.
    let mut agent = start(&url, dir.path(), &store.0);
    let (mut mark, _) = next_with(watch(&broker, &agent), logs, 0, &["result=no_pin"]).await;
    only_primary(&broker, &agent, &[]).await;
    assert!(!store.0.exists());
    agent.stop().await;

    // Pin without a baseline: still no connection and no state record.
    store.open().provision_root(&signer.root_json()).unwrap();
    agent = start(&url, dir.path(), &store.0);
    (mark, _) = next_with(watch(&broker, &agent), logs, mark, &["result=no_baseline"]).await;
    only_primary(&broker, &agent, &[]).await;
    assert_eq!(store.names(), ["root.json", "write.lock"]);
    agent.stop().await;

    // First sync from an administrator-provisioned baseline.
    store.open().apply(&signer.active(1)).unwrap();
    publish(&writer, &signer.active(2)).await;
    agent = start(&url, dir.path(), &store.0);
    let line;
    (mark, line) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=durable_advanced", "sequence=2"],
    )
    .await;
    let mut flushes = volume_flushes(&line);
    assert_eq!(flushes, 1, "one volume flush for the first commit");
    let committed = store.committed();
    assert_eq!(committed.sequence, 2);
    assert!(has(&line, &format!("digest={}", committed.digest)));
    let record = store.record();

    // Disconnect and reconnect: the record is kept while the broker is
    // gone, and unchanged confirmations neither rewrite nor flush again.
    broker.stop().await;
    (mark, _) = next_sync(
        watch(&broker, &agent),
        logs,
        mark,
        "broker unreachable",
        |line| {
            [
                "result=role_connection_failed",
                "result=network_timeout",
                "result=broker_read_rejected",
            ]
            .iter()
            .any(|field| has(line, field))
        },
    )
    .await;
    store.assert_retained(2, &record);
    broker.restart(Auth::Users).await;
    for _ in 0..2 {
        let line;
        (mark, line) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=durable_unchanged", "sequence=2"],
        )
        .await;
        assert_eq!(volume_flushes(&line), flushes, "unchanged poll flushed");
        store.assert_retained(2, &record);
        broker.restart(Auth::Users).await;
    }

    // Successor, then revocation: one flush per durable replacement.
    for (sequence, state) in [(3, signer.active(3)), (4, signer.revoked(4))] {
        publish(&writer, &state).await;
        let line;
        (mark, line) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=durable_advanced", &format!("sequence={sequence}")],
        )
        .await;
        flushes += 1;
        assert_eq!(volume_flushes(&line), flushes);
        assert_eq!(store.committed().sequence, sequence);
    }
    assert_eq!(store.committed().revoked, [signer.publisher_id()]);
    let record = store.record();

    // Rejected candidates leave the committed state and pin untouched.
    let pin = std::fs::read(store.0.join("root.json")).unwrap();
    let mut tampered = signer.revoked(5);
    let field = b"\"signature\":\"";
    let index = tampered
        .windows(field.len())
        .position(|part| part == field)
        .unwrap()
        + field.len();
    tampered[index] = if tampered[index] == b'A' { b'B' } else { b'A' };
    for (case, reason, candidate) in [
        ("tampered", "invalid_signature", tampered),
        (
            "wrong root",
            "root_mismatch",
            signer.sign(&signer.other_root, 5, false, true),
        ),
        ("lower sequence", "rollback", signer.active(3)),
        (
            "dropped revocation",
            "conflict",
            signer.sign(&signer.root, 5, false, false),
        ),
    ] {
        let revision = publish(&writer, &candidate).await;
        let line;
        (mark, line) = result_for(watch(&broker, &agent), logs, mark, revision).await;
        assert!(has(&line, &format!("result={reason}")), "{case}: {line}");
        store.assert_retained(4, &record);
        assert_eq!(std::fs::read(store.0.join("root.json")).unwrap(), pin);
    }
    // The transport refuses an oversized value before logging `fetched`.
    publish(&writer, &vec![b'x'; MAX_DELIVERY_STATE_BYTES + 1]).await;
    (mark, _) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=broker_read_rejected"],
    )
    .await;
    store.assert_retained(4, &record);
    publish(&writer, &signer.revoked(4)).await;
    let line;
    (mark, line) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=durable_unchanged", "sequence=4"],
    )
    .await;
    assert_eq!(volume_flushes(&line), flushes);

    // Missing baseline, then missing pin, while running: the sync stops
    // without a connection or a write, and resumes once restored.
    for (name, reason) in [("state.json", "no_baseline"), ("root.json", "no_pin")] {
        let known = auxiliary(&broker).await;
        let saved = store.0.join(format!("saved-{name}"));
        std::fs::rename(store.0.join(name), &saved).unwrap();
        (mark, _) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &[&format!("result={reason}")],
        )
        .await;
        only_primary(&broker, &agent, &known).await;
        std::fs::rename(&saved, store.0.join(name)).unwrap();
        store.assert_retained(4, &record);
        (mark, _) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=durable_unchanged", "sequence=4"],
        )
        .await;
    }

    // Unsafe DACL, then an unsafe owner: refused without repair or write.
    let me = std::process::Command::new("whoami.exe").output().unwrap();
    assert!(me.status.success());
    let me = String::from_utf8_lossy(&me.stdout).trim().to_owned();
    for (unsafe_change, restore) in [
        (
            vec!["/grant", "*S-1-5-32-545:(W)"],
            vec!["/remove:g", "*S-1-5-32-545"],
        ),
        (
            vec!["/setowner", me.as_str()],
            vec!["/setowner", "*S-1-5-32-544"],
        ),
    ] {
        let known = auxiliary(&broker).await;
        store.icacls("state.json", &unsafe_change);
        (mark, _) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=invalid_store"],
        )
        .await;
        only_primary(&broker, &agent, &known).await;
        assert_eq!(store.record(), record);
        store.icacls("state.json", &restore);
        let line;
        (mark, line) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=durable_unchanged", "sequence=4"],
        )
        .await;
        assert_eq!(volume_flushes(&line), flushes);
    }

    // A missing, then an unsafe, write.lock is refused before any connection
    // and is neither recreated nor repaired.
    let lock_file = store.0.join("write.lock");
    let saved_lock = store.0.join("saved-write.lock");
    let known = auxiliary(&broker).await;
    std::fs::rename(&lock_file, &saved_lock).unwrap();
    (mark, _) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=invalid_store"],
    )
    .await;
    only_primary(&broker, &agent, &known).await;
    assert_eq!(
        store.names(),
        ["root.json", "saved-write.lock", "state.json"]
    );
    std::fs::rename(&saved_lock, &lock_file).unwrap();
    (mark, _) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=durable_unchanged", "sequence=4"],
    )
    .await;
    let known = auxiliary(&broker).await;
    store.icacls("write.lock", &["/grant", "*S-1-5-32-545:(R)"]);
    (mark, _) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=invalid_store"],
    )
    .await;
    only_primary(&broker, &agent, &known).await;
    assert_eq!(store.record(), record);
    store.icacls("write.lock", &["/remove:g", "*S-1-5-32-545"]);
    let line;
    (mark, line) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=durable_unchanged", "sequence=4"],
    )
    .await;
    assert_eq!(volume_flushes(&line), flushes);

    // Concurrent CLI apply while the Agent waits on the writer lock. Ping
    // and command handling stay responsive meanwhile.
    let lock = hold_trust_store_lock_for_test(&store.0).unwrap();
    let revision = publish(&writer, &signer.revoked(5)).await;
    let (fetched, _) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &[&format!("revision={revision}"), "result=fetched"],
    )
    .await;
    let cli_state = dir.path().join("sequence-6.json");
    std::fs::write(&cli_state, signer.revoked(6)).unwrap();
    let mut cli = cli_apply(&store.0, &cli_state);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        cli.try_wait().unwrap().is_none(),
        "CLI did not wait for the lock"
    );
    let operator = RoleClient::open_fast(&url, Role::Backend).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        operator
            .client
            .request(kanade_shared::subject::ping("trust-host"), Bytes::new()),
    )
    .await
    .expect("ping unanswered while the trust worker waits")
    .expect("ping");
    assert_eq!(store.committed().sequence, 4);
    drop(lock);
    let output = tokio::time::timeout(Duration::from_secs(30), cli.wait_with_output())
        .await
        .expect("CLI apply did not finish")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line;
    (mark, line) = next_sync(
        watch(&broker, &agent),
        logs,
        fetched,
        "result after the lock",
        |_| true,
    )
    .await;
    if has(&line, "result=durable_advanced") {
        assert!(has(&line, "sequence=5"), "{line}");
        flushes += 1;
        assert_eq!(volume_flushes(&line), flushes);
    } else {
        assert!(has(&line, "result=rollback"), "{line}");
    }
    // The later CLI value is never overwritten by the Agent.
    assert_eq!(store.committed().sequence, 6);
    publish(&writer, &signer.revoked(6)).await;
    let line;
    (mark, line) = next_with(
        watch(&broker, &agent),
        logs,
        mark,
        &["result=durable_unchanged", "sequence=6"],
    )
    .await;
    // The CLI installed a different file, which is confirmed once.
    flushes += 1;
    assert_eq!(volume_flushes(&line), flushes);
    let record = store.record();

    // Restart while disconnected: the committed value survives, then the
    // new process confirms it once when the broker returns.
    broker.stop().await;
    agent.stop().await;
    let started = log_lines(logs, "starting kanade-agent").len();
    agent = start(&url, dir.path(), &store.0);
    wait_until(
        Waiter::new(&OPERATION, "offline Agent started", watch(&broker, &agent)),
        || {
            std::future::ready(
                if log_lines(logs, "starting kanade-agent").len() > started {
                    Ok(())
                } else {
                    Err("no startup line yet".to_owned())
                },
            )
        },
    )
    .await;
    // Give the offline worker time for at least one attempt.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        !sync_lines(logs)[mark..]
            .iter()
            .any(|line| reported_durable(line)),
        "a commit was reported without the broker"
    );
    store.assert_retained(6, &record);
    broker.restart(Auth::Users).await;
    for expected in [1, 1] {
        let line;
        (mark, line) = next_with(
            watch(&broker, &agent),
            logs,
            mark,
            &["result=durable_unchanged", "sequence=6"],
        )
        .await;
        assert_eq!(volume_flushes(&line), expected);
        broker.restart(Auth::Users).await;
    }
    agent.stop().await;
    broker.stop().await;
    store.assert_retained(6, &record);
    assert_eq!(store.names(), ["root.json", "state.json", "write.lock"]);
}

// ─────────────────────────── real SCM stop ───────────────────────────

fn sc(args: &[&str]) -> std::process::Output {
    std::process::Command::new("sc.exe")
        .args(args)
        .output()
        .unwrap()
}

/// A temporary own-process service running the Agent as LocalSystem.
struct Service(String);

impl Service {
    fn install(dir: &Path, config: &Path) -> Self {
        let name = format!("kanade-trust-test-{}", uuid::Uuid::new_v4().simple());
        let bin = format!(
            "\"{}\" --config \"{}\"",
            agent_exe().display(),
            config.display()
        );
        let out = sc(&["create", &name, "binPath=", &bin, "start=", "demand"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let service = Self(name);
        let environment = [
            format!("KANADE_NATS_USER={}", Role::Agent.user()),
            format!("KANADE_NATS_PASSWORD={}", Role::Agent.password()),
            format!("KANADE_AGENT_DATA_DIR={}", dir.join("data").display()),
            "RUST_LOG=info".to_owned(),
            "NO_COLOR=1".to_owned(),
        ]
        .join("\\0");
        let out = std::process::Command::new("reg.exe")
            .args([
                "add",
                &format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{}", service.0),
                "/v",
                "Environment",
                "/t",
                "REG_MULTI_SZ",
                "/d",
                &environment,
                "/f",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        service
    }

    fn start(&self) {
        let out = sc(&["start", &self.0]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    fn query(&self) -> String {
        String::from_utf8_lossy(&sc(&["queryex", &self.0]).stdout).into_owned()
    }

    fn pid(&self) -> u32 {
        self.query()
            .lines()
            .find_map(|line| line.trim().strip_prefix("PID"))
            .and_then(|rest| rest.trim().trim_start_matches(':').trim().parse().ok())
            .expect("service PID")
    }

    /// Sends Stop and returns how long the SCM took to report Stopped.
    fn stop(&self) -> Duration {
        let started = Instant::now();
        let out = sc(&["stop", &self.0]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        while !self.query().contains("STOPPED") {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "service did not stop: {}",
                self.query()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        started.elapsed()
    }

    /// `WIN32_EXIT_CODE` of the last run: 0 is a deliberate stop, anything
    /// else is what the SCM recovery actions treat as a failure.
    fn exit_code(&self) -> u32 {
        self.query()
            .lines()
            .find_map(|line| line.trim().strip_prefix("WIN32_EXIT_CODE"))
            .and_then(|rest| {
                let rest = rest.trim().trim_start_matches(':').trim();
                rest.split_whitespace().next()?.parse().ok()
            })
            .expect("service exit code")
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = sc(&["stop", &self.0]);
        let _ = sc(&["delete", &self.0]);
    }
}

fn process_exited(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist.exe")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .unwrap();
    !String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn scm_stop_during_a_commit_keeps_one_complete_record() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;

    let broker = Broker::start_with_users_conf(Auth::Users, &trust_sync_users_conf()).await;
    let writer = trust_stream_writer(&broker).await;
    let dir = TempDir::new().unwrap();
    let logs = dir.path();
    let store = NtfsStore::new();
    let signer = Signer::new();
    store.provision(&signer, &signer.active(1));
    publish(&writer, &signer.active(2)).await;
    let service = Service::install(
        dir.path(),
        &write_config(dir.path(), &broker.url(), &store.0),
    );
    let watch = || vec![broker.sentinel.clone()];

    service.start();
    let (mark, _) = next_with(watch(), logs, 0, &["result=durable_advanced", "sequence=2"]).await;
    let record = store.record();

    // A reader that does not share delete keeps the installed record open,
    // as another process might. The service stages the successor and then
    // retries the replacement for its bounded sharing budget, outside the
    // writer-lock wait. The stop is sent while the staging file exists.
    let blocker = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(store.0.join("state.json"))
        .unwrap();
    let revision = publish(&writer, &signer.active(3)).await;
    wait_until(Waiter::new(&CATCH_UP, "successor staged", watch()), || {
        let names = store.names();
        std::future::ready(if names.iter().any(|name| staging(name)) {
            Ok(())
        } else {
            Err(format!("{names:?}"))
        })
    })
    .await;
    let pid = service.pid();
    let stopped = service.stop();
    eprintln!("SCM reported Stopped {stopped:?} after the stop request, during a commit");
    assert!(
        stopped < Duration::from_secs(5),
        "the stop overran its 5 s budget: {stopped:?}"
    );
    let exit = Instant::now();
    while !process_exited(pid) {
        assert!(
            exit.elapsed() < Duration::from_secs(10),
            "service process still running"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The worker ended by itself: the cycle that fetched the successor
    // reported `stopped`, which only a joined worker can log. A teardown
    // that cancelled it instead would leave no such line.
    let lines = sync_lines(logs);
    let at = lines[mark..]
        .iter()
        .position(|line| has(line, "result=stopped"))
        .map(|i| mark + i)
        .unwrap_or_else(|| {
            panic!(
                "no stopped line: the worker was not joined\n{}",
                lines[mark..].join("\n")
            )
        });
    let fetched = &lines[at - 1];
    assert!(
        has(fetched, &format!("revision={revision}")) && has(fetched, "result=fetched"),
        "the stopped cycle is not the successor's: {fetched}"
    );
    // No earlier attempt ran out of its sharing budget first: the stop hit
    // the attempt whose staging file was observed.
    assert!(
        !lines[mark..at]
            .iter()
            .any(|line| has(line, "result=storage_unconfirmed")),
        "{}",
        lines[mark..at].join("\n")
    );
    store.assert_retained(2, &record);
    assert_eq!(store.names(), ["root.json", "state.json", "write.lock"]);
    drop(blocker);

    // The restarted service commits the same successor durably.
    service.start();
    next_with(
        watch(),
        logs,
        at,
        &["result=durable_advanced", "sequence=3"],
    )
    .await;
    service.stop();
    assert_eq!(store.committed().sequence, 3);
    assert_eq!(store.names(), ["root.json", "state.json", "write.lock"]);
}

/// A stop that reaches the Agent before its final wait — here with no
/// broker to connect to — has no worker drain announced, so the service
/// cancels `run_agent` at once and the runtime teardown keeps its budget.
#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn scm_stop_with_an_unreachable_broker_is_prompt_and_clean() {
    let dir = TempDir::new().unwrap();
    let logs = dir.path();
    let store = NtfsStore::new();
    let signer = Signer::new();
    store.provision(&signer, &signer.active(1));
    let record = store.record();
    // Nothing listens on the discard port: every connect is refused.
    let service = Service::install(
        dir.path(),
        &write_config(dir.path(), "nats://127.0.0.1:9", &store.0),
    );
    service.start();
    wait_until(Waiter::new(&CATCH_UP, "agent started", Vec::new()), || {
        std::future::ready(if log_lines(logs, "starting kanade-agent").is_empty() {
            Err("no start line".to_owned())
        } else {
            Ok(())
        })
    })
    .await;
    let stopped = service.stop();
    eprintln!("SCM reported Stopped {stopped:?} after the stop request, broker unreachable");
    assert!(
        stopped < Duration::from_secs(3),
        "the stop waited on the drain budget: {stopped:?}"
    );
    assert_eq!(service.exit_code(), 0, "a deliberate stop must exit 0");
    store.assert_retained(1, &record);
    assert_eq!(store.names(), ["root.json", "state.json", "write.lock"]);
}

/// With the opt-in absent the stop path has nothing to drain: the SCM stop
/// cancels `run_agent`, repeated Stop controls are harmless, and the exit
/// stays a deliberate one.
#[tokio::test]
#[ignore = "requires elevated Windows on real local NTFS and pinned nats-server 2.14.3 in PATH"]
async fn scm_stop_with_sync_disabled_is_prompt_and_clean() {
    let broker = Broker::start_with_users_conf(Auth::Users, &trust_sync_users_conf()).await;
    let dir = TempDir::new().unwrap();
    let logs = dir.path();
    let store = NtfsStore::new();
    let config = write_config(dir.path(), &broker.url(), &store.0);
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("enabled = true", "enabled = false")).unwrap();
    let service = Service::install(dir.path(), &config);
    service.start();
    wait_until(
        Waiter::new(&CATCH_UP, "agent subscribed", vec![broker.sentinel.clone()]),
        || {
            std::future::ready(if log_lines(logs, "subscribed").is_empty() {
                Err("no subscribed line".to_owned())
            } else {
                Ok(())
            })
        },
    )
    .await;
    let started = Instant::now();
    let out = sc(&["stop", &service.0]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    // A second Stop while the first is in progress must not change the
    // outcome; the SCM may refuse it, which is fine.
    let _ = sc(&["stop", &service.0]);
    while !service.query().contains("STOPPED") {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "service did not stop: {}",
            service.query()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let stopped = started.elapsed();
    eprintln!("SCM reported Stopped {stopped:?} after the stop request, sync disabled");
    assert!(stopped < Duration::from_secs(3), "{stopped:?}");
    assert_eq!(service.exit_code(), 0, "a deliberate stop must exit 0");
    assert!(sync_lines(logs).is_empty(), "{:?}", sync_lines(logs));
    assert!(!store.0.exists(), "the disabled Agent created the store");
}
