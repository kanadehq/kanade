#[cfg(unix)]
use super::publisher_trust_agent::AUXILIARY;
use super::publisher_trust_agent::agent_connections;
#[cfg(unix)]
use super::publisher_trust_agent::{PRIMARY, assert_only_primary, start_agent};
use super::*;
use kanade_shared::package_manifest::PublisherSigningKey;
#[cfg(unix)]
use kanade_shared::publisher_trust::MAX_DELIVERY_STATE_BYTES;
use kanade_shared::publisher_trust::{
    PublisherTrustStore, TrustRoot, TrustStateClaims, sign_trust_state, verify_trust_state,
};
use kanade_shared::publisher_trust_broker::{STREAM, StreamEpoch, read_current};
use serde_json::{Value, json};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(windows)]
#[path = "publisher_trust_gate4_windows.rs"]
pub(super) mod windows;
#[cfg(windows)]
use windows::{file_stamp, local_store, stop};

#[path = "publisher_trust_gate4.rs"]
mod gate4;

const SET: &str = "gate3-fixture";
const WINDOW: Duration = Duration::from_secs(120);
const MIRROR: &str = "publisher trust broker current verified";
const SYNC: &str = "publisher trust sync";

struct State {
    bytes: Vec<u8>,
    root: String,
    sequence: u64,
    digest: String,
}

impl State {
    fn new(bytes: Vec<u8>, root: &TrustRoot, sequence: u64) -> Self {
        let digest = verify_trust_state(&bytes, root).unwrap().digest_hex();
        Self {
            bytes,
            root: root.key_id().as_str().into(),
            sequence,
            digest,
        }
    }

    fn readback(&self, path: &Path) {
        let status = local_store(path).status();
        assert_eq!(status.health, "ok");
        assert_eq!(status.root_key_id.as_deref(), Some(self.root.as_str()));
        let saved = status.state.unwrap();
        assert_eq!(saved.trust_set_id, SET);
        assert_eq!(saved.sequence, self.sequence);
        assert_eq!(saved.digest, self.digest);
    }

    fn identity(&self, revision: u64) -> Value {
        json!({"root_id": self.root, "trust_set": SET, "sequence": self.sequence,
               "canonical_digest": self.digest, "revision": revision})
    }

    fn log_fields(&self, revision: u64) -> [String; 5] {
        [
            format!("revision={revision}"),
            format!("root={}", self.root),
            format!("trust_set={SET}"),
            format!("sequence={}", self.sequence),
            format!("digest={}", self.digest),
        ]
    }
}

#[cfg(unix)]
fn evidence(case: &str, details: Value) {
    write_evidence("KANADE_GATE3_CASES", case, details);
}

fn write_evidence(output: &str, case: &str, details: Value) {
    let path = std::env::var_os(output).expect("run through magi-e2e.py");
    let mut out = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        out,
        "{}",
        json!({"case": case, "passed": true, "details": details})
    )
    .unwrap();
}

#[cfg(unix)]
fn file_stamp(path: &Path) -> (Vec<u8>, u64, u64, i64, i64) {
    let md = path.metadata().unwrap();
    (
        std::fs::read(path).unwrap(),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec(),
    )
}

#[cfg(unix)]
fn local_store(path: &Path) -> PublisherTrustStore {
    PublisherTrustStore::open_system(path)
}

fn logged(line: &str, message: &str, fields: &[String]) -> bool {
    if !line.contains(message) {
        return false;
    }
    // The console formatter may quote string fields or color their names.
    let mut segments = line.split("\x1b[");
    let mut plain = segments.next().unwrap_or_default().to_owned();
    for segment in segments {
        if let Some((_, rest)) = segment.split_once('m') {
            plain.push_str(rest);
        }
    }
    fields.iter().all(|field| {
        let (key, expected) = field.split_once('=').unwrap();
        plain.split_ascii_whitespace().any(|word| {
            word.split_once('=')
                .is_some_and(|(name, value)| name == key && value.trim_matches('"') == expected)
        })
    })
}

async fn poll<T, F, Fut>(fleet: &Fleet, deadline: Instant, stage: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout_at(deadline.into(), async {
        loop {
            for process in fleet.watch() {
                assert!(process.alive(), "child exited during {stage}");
            }
            if let Some(value) = probe().await {
                return value;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out during {stage}"))
}

async fn wait_log(
    fleet: &Fleet,
    proc: &Proc,
    deadline: Instant,
    message: &str,
    fields: &[String],
) -> Instant {
    poll(fleet, deadline, message, || async {
        assert!(proc.alive(), "log source exited during {message}");
        proc.sentinel
            .tail()
            .lines()
            .any(|line| logged(line, message, fields))
            .then(Instant::now)
    })
    .await
}

#[cfg(unix)]
async fn agent_commit(
    fleet: &Fleet,
    deadline: Instant,
    state: &State,
    revision: u64,
    outcome: &str,
) {
    let mut fields = state.log_fields(revision).to_vec();
    fields.push(format!("result={outcome}"));
    wait_log(
        fleet,
        fleet.agent.as_ref().unwrap(),
        deadline,
        SYNC,
        &fields,
    )
    .await;
}

async fn mirror_commit(
    fleet: &Fleet,
    broker: &Client,
    deadline: Instant,
    state: &State,
) -> (u64, Instant) {
    poll(fleet, deadline, MIRROR, || async {
        let (_, current) = read_current(broker, &mut StreamEpoch::default())
            .await
            .unwrap();
        let current = current.unwrap();
        if current.payload() != state.bytes {
            return None;
        }
        let log = fleet.backend.as_ref().unwrap().sentinel.tail();
        log.lines()
            .any(|line| logged(line, MIRROR, &state.log_fields(current.revision)))
            .then(|| (current.revision, Instant::now()))
    })
    .await
}

async fn broker_has(broker: &Client, revision: u64, bytes: &[u8]) {
    // Use the exact direct route but not the production payload limit: the
    // oversized negative control must actually be in the stream.
    let msg = broker.request(TRUST_GET, Bytes::new()).await.unwrap();
    assert!(msg.status.is_none());
    assert_eq!(
        msg.headers
            .unwrap()
            .get("Nats-Sequence")
            .unwrap()
            .as_str()
            .parse(),
        Ok(revision)
    );
    assert!(msg.payload == bytes, "broker readback payload differs");
}

async fn publish(writer: &RoleClient, bytes: &[u8]) -> u64 {
    let ack = writer
        .js
        .publish(TRUST_KEY, Bytes::copy_from_slice(bytes))
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(ack.stream, STREAM);
    broker_has(&writer.client, ack.sequence, bytes).await;
    ack.sequence
}

#[cfg(unix)]
async fn stop(proc: Proc) {
    let mut child = proc.sentinel.take().expect("running child");
    let pid = child.id().unwrap() as libc::pid_t;
    // SAFETY: this is our unreaped child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let status = tokio::time::timeout(Duration::from_secs(35), child.wait())
        .await
        .expect("child did not shut down")
        .unwrap();
    assert!(status.success(), "child shutdown failed: {status}");
}

#[cfg(unix)]
async fn agent_pair(fleet: &Fleet, deadline: Instant, previous: Option<(u64, u64)>) -> (u64, u64) {
    poll(
        fleet,
        deadline,
        "users-authenticated Agent connections",
        || async {
            let rows = agent_connections(&fleet.broker, "open").await;
            let cid = |name: &str, old| {
                rows.iter().find_map(|(n, user, id)| {
                    (n == name && user == "agent" && Some(*id) != old).then_some(*id)
                })
            };
            Some((
                cid(PRIMARY, previous.map(|p| p.0))?,
                cid(AUXILIARY, previous.map(|p| p.1))?,
            ))
        },
    )
    .await
}

#[cfg(unix)]
async fn agent_isolated(fleet: &Fleet) {
    poll(
        fleet,
        Instant::now() + OPERATION.bound(),
        "Agent disconnected",
        || async {
            agent_connections(&fleet.broker, "open")
                .await
                .is_empty()
                .then_some(())
        },
    )
    .await;
}

#[cfg(unix)]
fn window_evidence(
    case: &str,
    state: &State,
    rev: u64,
    attempted: Instant,
    observed: Instant,
    end: Instant,
) {
    assert!(
        end.duration_since(observed) <= WINDOW,
        "{case} exceeded 120 seconds"
    );
    evidence(
        case,
        json!({"state": state.identity(rev),
        "attempt_to_readback_ms": end.duration_since(attempted).as_millis(),
        "observed_start_to_readback_ms": end.duration_since(observed).as_millis()}),
    );
}

#[cfg(target_os = "macos")]
fn exercise_protected_store(path: &Path, baseline: &State) {
    use kanade_shared::publisher_trust::TrustError;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let snapshot = || {
        use kanade_shared::publisher_trust::SystemClock;
        use std::sync::Arc;
        PublisherTrustStore::open_for_publication(
            path.to_path_buf(),
            None,
            Arc::new(SystemClock::default()),
        )?
        .publication_snapshot()
    };
    let healthy = || {
        baseline.readback(path);
        snapshot().unwrap();
    };
    let rejected = |check: &str| {
        let status = PublisherTrustStore::open_system(path).status();
        assert_eq!(status.health, "broken", "{check}");
        assert!(status.state.is_none(), "{check}");
        assert!(snapshot().is_err(), "{check}");
    };
    let mode =
        |file: &Path, bits| fs::set_permissions(file, fs::Permissions::from_mode(bits)).unwrap();
    let pin = path.join("root.json");
    let ancestor = path.parent().unwrap();
    healthy();

    let chown = |uid: u32| {
        assert!(
            std::process::Command::new("/usr/bin/sudo")
                .args(["-n", "/usr/sbin/chown", &uid.to_string()])
                .arg(&pin)
                .status()
                .unwrap()
                .success()
        );
    };
    let owner = pin.metadata().unwrap().uid();
    assert_ne!(owner, 0, "run the canary as an unprivileged user");
    chown(0);
    assert_eq!(pin.metadata().unwrap().uid(), 0);
    assert_eq!(pin.metadata().unwrap().mode() & 0o777, 0o600);
    let owner_rejection = |error| {
        assert!(matches!(
            error,
            TrustError::Broken(reason)
                if reason == "trust storage requires private, owned, singly linked files"
        ));
    };
    let local = PublisherTrustStore::open_system(path);
    owner_rejection(local.load_root().expect_err("local pin accepted"));
    assert_eq!(local.status().health, "broken");

    // Publication opens the file before checking its owner. Give the test
    // pin read access without changing its mode so open cannot mask that check.
    let pin_acl = |flag| {
        assert!(
            std::process::Command::new("/usr/bin/sudo")
                .args(["-n", "/bin/chmod", flag, "everyone allow read"])
                .arg(&pin)
                .status()
                .unwrap()
                .success()
        );
    };
    pin_acl("+a");
    assert_eq!(pin.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(pin.metadata().unwrap().nlink(), 1);
    fs::File::open(&pin).expect("foreign pin must be readable for the publication probe");
    owner_rejection(snapshot().expect_err("foreign publication pin accepted"));
    pin_acl("-a");
    chown(owner);
    healthy();

    mode(ancestor, 0o777);
    rejected("non-sticky writable ancestor");
    mode(ancestor, 0o700);
    healthy();

    mode(&pin, 0o644);
    rejected("non-private mode");
    mode(&pin, 0o600);
    healthy();

    let alternate = path.join("alternate-root");
    fs::hard_link(&pin, &alternate).unwrap();
    rejected("hard link");
    fs::remove_file(&alternate).unwrap();
    healthy();
    fs::rename(&pin, &alternate).unwrap();
    symlink(&alternate, &pin).unwrap();
    rejected("symlink");
    fs::remove_file(&pin).unwrap();
    fs::rename(&alternate, &pin).unwrap();
    healthy();

    for (inode, permission) in [
        (pin.as_path(), "everyone allow read"),
        (path, "everyone allow list"),
        (ancestor, "everyone allow list"),
    ] {
        let acl = |flag| {
            assert!(
                std::process::Command::new("/bin/chmod")
                    .args([flag, permission])
                    .arg(inode)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        let before = inode.metadata().unwrap().mode();
        acl("+a");
        assert_eq!(inode.metadata().unwrap().mode(), before);
        rejected("extended ACL without mode drift");
        acl("-a");
        healthy();
    }
}

async fn start_trust_broker() -> (Broker, RoleClient) {
    assert!(prerequisites());
    let fixtures =
        PathBuf::from(std::env::var_os("KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES").unwrap());
    let acl = std::fs::read_to_string(fixtures.join("enabled.conf")).unwrap();
    assert_trust_acl_delta("enabled", true, &acl, &active_users_conf(USERS_CONF));
    let broker = Broker::start_with_users_conf(Auth::Users, &acl).await;
    let admin = trust_stream_writer(&broker).await;
    let (info, current) = read_current(&admin.client, &mut StreamEpoch::default())
        .await
        .unwrap();
    assert!(current.is_none());
    assert_eq!((info.state.messages, info.state.last_sequence), (0, 0));
    (broker, admin)
}

async fn initialize(fleet: &Fleet, config: &str, admin: &RoleClient, baseline: &State) {
    let mut init = fleet.backend_command(config);
    #[cfg(windows)]
    init.env_remove("KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR")
        .env_remove("KANADE_BACKEND_CONFIG");
    let result = trust_command(init.arg("publisher-trust-init")).await;
    assert!(
        result.status.success() && stdout_of(&result).contains("Verified current:"),
        "explicit initialization failed"
    );
    broker_has(&admin.client, 1, &baseline.bytes).await;
}

async fn trust_command(command: &mut Command) -> std::process::Output {
    tokio::time::timeout(OPERATION.bound(), command.kill_on_drop(true).output())
        .await
        .unwrap()
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "use magi-e2e.py --publisher-trust-gate3"]
async fn delivery_canary() {
    assert!(
        std::env::var_os("KANADE_GATE3_CASES").is_some(),
        "use the Gate 3 runner"
    );
    let (broker, admin) = start_trust_broker().await;
    let proxy = Proxy::start(broker.port).await;
    let agent_url = format!("nats://127.0.0.1:{}", proxy.port);
    let mut fleet = Fleet::with_broker(broker, false, None).with_pc_id("trust-host");
    let source = fleet
        .backend_dir
        .path()
        .canonicalize()
        .unwrap()
        .join("trust");
    let agent_dir = fleet.agent_dir.path().canonicalize().unwrap();
    let saved = agent_dir.join("trust");
    let config = format!(
        "\n[publisher_trust_mirror]\nenabled = true\nstore_dir = {:?}\n",
        source
    );
    let key = PublisherSigningKey::from_seed(rand::random());
    let other_key = PublisherSigningKey::from_seed(rand::random());
    let root = TrustRoot::from_signing_key(&key);
    let now = chrono::Utc::now().timestamp() as u64;
    let signed = |signer: &PublisherSigningKey, set: &str, sequence, issued, expires| {
        let claims =
            TrustStateClaims::new(set.into(), sequence, issued, expires, vec![], vec![]).unwrap();
        sign_trust_state(&claims, signer)
    };
    let valid = |seq| State::new(signed(&key, SET, seq, now - 60, now + 172_800), &root, seq);
    let (baseline, second, third, fourth) = (valid(1), valid(2), valid(3), valid(4));
    let store = PublisherTrustStore::open_system(&source);
    for dir in [&source, &saved] {
        let local = PublisherTrustStore::open_system(dir);
        local.provision_root(&root.to_root_json()).unwrap();
        local.apply(&baseline.bytes).unwrap();
        baseline.readback(dir);
    }
    #[cfg(target_os = "macos")]
    exercise_protected_store(&source, &baseline);
    let pin = file_stamp(&saved.join("root.json"));
    let state_file = saved.join("state.json");
    initialize(&fleet, &config, &admin, &baseline).await;
    evidence(
        "independent_baseline_and_explicit_init",
        baseline.identity(1),
    );
    fleet
        .start_backend_command(fleet.backend_command(&config))
        .await;
    fleet.agent = Some(start_agent(&agent_url, &agent_dir, &saved, true));
    agent_commit(
        &fleet,
        Instant::now() + OPERATION.bound(),
        &baseline,
        1,
        "durable_unchanged",
    )
    .await;
    let deadline = || Instant::now() + OPERATION.bound();
    let old = agent_pair(&fleet, deadline(), None).await;

    let apply_started = Instant::now();
    store.apply(&second.bytes).unwrap();
    let (rev2, confirmed) = mirror_commit(&fleet, &admin.client, deadline(), &second).await;
    agent_commit(
        &fleet,
        confirmed + WINDOW,
        &second,
        rev2,
        "durable_advanced",
    )
    .await;
    second.readback(&saved);
    let readback = Instant::now();
    assert_eq!(agent_pair(&fleet, deadline(), None).await, old);
    window_evidence(
        "connected",
        &second,
        rev2,
        apply_started,
        confirmed,
        readback,
    );

    proxy.disconnect(true);
    agent_isolated(&fleet).await;
    second.readback(&saved);
    store.apply(&third.bytes).unwrap();
    let (rev3, _) = mirror_commit(&fleet, &admin.client, deadline(), &third).await;
    stop(fleet.backend.take().unwrap()).await;
    broker_has(&admin.client, rev3, &third.bytes).await;
    agent_isolated(&fleet).await;
    second.readback(&saved);
    let reconnect_started = Instant::now();
    proxy.disconnect(false);
    let reconnected = poll(
        &fleet,
        deadline(),
        "authenticated primary reconnect",
        || async {
            agent_connections(&fleet.broker, "open")
                .await
                .into_iter()
                .any(|(name, user, cid)| name == PRIMARY && user == "agent" && cid != old.0)
                .then(Instant::now)
        },
    )
    .await;
    agent_commit(
        &fleet,
        reconnected + WINDOW,
        &third,
        rev3,
        "durable_advanced",
    )
    .await;
    third.readback(&saved);
    let readback = Instant::now();
    let new = agent_pair(&fleet, deadline(), Some(old)).await;
    window_evidence(
        "reconnect_backend_stopped",
        &third,
        rev3,
        reconnect_started,
        reconnected,
        readback,
    );
    evidence(
        "authenticated_reconnect_ids",
        json!({"old": old, "new": new}),
    );

    let committed = file_stamp(&state_file);
    agent_commit(&fleet, deadline(), &third, rev3, "durable_unchanged").await;
    assert!(
        file_stamp(&state_file) == committed,
        "no-op rewrote the record"
    );
    evidence("same_revision_no_write", third.identity(rev3));

    proxy.disconnect(true);
    stop(fleet.agent.take().unwrap()).await;
    fleet.agent = Some(start_agent(&agent_url, &agent_dir, &saved, true));
    wait_log(
        &fleet,
        fleet.agent.as_ref().unwrap(),
        deadline(),
        "starting kanade-agent",
        &[],
    )
    .await;
    agent_isolated(&fleet).await;
    third.readback(&saved);
    assert!(
        file_stamp(&state_file) == committed,
        "offline restart changed record"
    );
    evidence("offline_restart_readback", third.identity(rev3));
    proxy.disconnect(false);
    agent_commit(&fleet, deadline(), &third, rev3, "durable_unchanged").await;

    let mut bad_signature = fourth.bytes.clone();
    let field = b"\"signature\":\"";
    let index = bad_signature
        .windows(field.len())
        .position(|part| part == field)
        .unwrap()
        + field.len();
    bad_signature[index] = if bad_signature[index] == b'A' {
        b'B'
    } else {
        b'A'
    };
    for (case, reason, candidate) in [
        ("bad_signature", "invalid_signature", bad_signature),
        (
            "other_root",
            "root_mismatch",
            signed(&other_key, SET, 4, now - 60, now + 3600),
        ),
        (
            "other_set",
            "conflict",
            signed(&key, "other-set", 4, now - 60, now + 3600),
        ),
        ("older_sequence", "rollback", second.bytes.clone()),
        (
            "same_sequence_conflict",
            "conflict",
            signed(&key, SET, 3, now - 60, now + 3600),
        ),
        (
            "future",
            "not_yet_valid",
            signed(&key, SET, 4, now + 1800, now + 3600),
        ),
        (
            "expired",
            "expired",
            signed(&key, SET, 4, now - 60, now - 1),
        ),
    ] {
        let revision = publish(&admin, &candidate).await;
        poll(
            &fleet,
            Instant::now() + Duration::from_secs(90),
            case,
            || async {
                let log = fleet.agent.as_ref().unwrap().sentinel.tail();
                let mut results = log.lines().filter(|line| line.contains(SYNC));
                // A single worker logs its result after the fetched revision and before its next GET.
                let found = results.any(|line| {
                    logged(
                        line,
                        SYNC,
                        &[format!("revision={revision}"), "result=fetched".into()],
                    )
                });
                (found
                    && results
                        .next()
                        .is_some_and(|line| logged(line, SYNC, &[format!("result={reason}")])))
                .then_some(())
            },
        )
        .await;
        broker_has(&admin.client, revision, &candidate).await;
        third.readback(&saved);
        assert!(
            file_stamp(&state_file) == committed && file_stamp(&saved.join("root.json")) == pin
        );
        evidence(
            case,
            json!({"rejected_revision": revision, "reason": reason, "retained": third.identity(rev3)}),
        );
    }

    // The transport rejects size before logging `fetched`. Start a new Agent
    // with only the ACKed oversize revision available, and verify that the
    // same direct GET still returns it after the rejection.
    stop(fleet.agent.take().unwrap()).await;
    let oversized = vec![b'x'; MAX_DELIVERY_STATE_BYTES + 1];
    let rejected = publish(&admin, &oversized).await;
    let parsed = read_current(&admin.client, &mut StreamEpoch::default()).await;
    assert_eq!(
        parsed.err().unwrap().to_string(),
        "publisher trust current has invalid payload size"
    );
    fleet.agent = Some(start_agent(&agent_url, &agent_dir, &saved, true));
    wait_log(
        &fleet,
        fleet.agent.as_ref().unwrap(),
        deadline(),
        SYNC,
        &["result=broker_read_rejected".into()],
    )
    .await;
    broker_has(&admin.client, rejected, &oversized).await;
    third.readback(&saved);
    assert!(file_stamp(&state_file) == committed && file_stamp(&saved.join("root.json")) == pin);
    evidence(
        "oversized",
        json!({"rejected_revision": rejected, "reason": "broker_read_rejected", "retained": third.identity(rev3)}),
    );

    proxy.disconnect(true);
    stop(fleet.agent.take().unwrap()).await;
    let prior_aux = agent_connections(&fleet.broker, "any")
        .await
        .into_iter()
        .filter_map(|(name, _, cid)| (name == AUXILIARY).then_some(cid))
        .collect::<Vec<_>>();
    publish(&admin, &third.bytes).await;
    store.apply(&fourth.bytes).unwrap();
    fleet
        .start_backend_command(fleet.backend_command(&config))
        .await;
    let (rev4, _) = mirror_commit(&fleet, &admin.client, deadline(), &fourth).await;
    let (observer, mut heartbeats) = observe(&fleet.broker.url(), &fleet.pc_id, Auth::Users)
        .await
        .unwrap();
    observer.flush().await.unwrap();
    proxy.disconnect(false);
    fleet.agent = Some(start_agent(&agent_url, &agent_dir, &saved, false));
    fleet
        .heartbeat(
            &mut heartbeats,
            &AGENT_FIRST_HEARTBEAT,
            "disabled Agent heartbeat",
            Instant::now(),
        )
        .await;
    let marker = "gate3-normal-job";
    assert_cli_ok(&fleet.cli_run_echo(marker, 15).await, marker);
    assert_only_primary(&fleet.broker, &prior_aux).await;
    assert!(!fleet.agent.as_ref().unwrap().sentinel.tail().contains(SYNC));
    broker_has(&admin.client, rev4, &fourth.bytes).await;
    stop(fleet.agent.take().unwrap()).await;
    assert!(
        agent_connections(&fleet.broker, "any")
            .await
            .iter()
            .all(|(name, _, cid)| name == PRIMARY || prior_aux.contains(cid))
    );
    third.readback(&saved);
    assert!(file_stamp(&state_file) == committed && file_stamp(&saved.join("root.json")) == pin);
    evidence(
        "delivery_disabled_normal_agent",
        json!({"retained": third.identity(rev3), "available": fourth.identity(rev4), "heartbeat": true, "command_round_trip": true}),
    );
    stop(fleet.backend.take().unwrap()).await;
    fleet.broker.stop().await;
}
