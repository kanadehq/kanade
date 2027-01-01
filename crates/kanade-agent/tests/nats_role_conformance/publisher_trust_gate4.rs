use super::super::publisher_trust_agent::AUXILIARY;
#[cfg(unix)]
use super::super::publisher_trust_agent::start_named_agent;
#[cfg(windows)]
use super::windows::{run_root, start_mirror, start_named_agent};
use super::*;
use ::kanade_shared as shared;
use shared::package_admission::AdmissionError;
use shared::publisher_trust::{PublisherEntry, TrustError};

#[path = "../../../kanade-shared/tests/common/package_admission_fixture.rs"]
mod admission_fixture;
#[path = "publisher_trust_root_switchover.rs"]
mod switchover;

const OUTPUT: &str = "KANADE_GATE4_CASES";

#[cfg(unix)]
async fn start_mirror(fleet: &mut Fleet, config: &str) {
    fleet
        .start_backend_command(fleet.backend_command(config))
        .await;
}

fn admin_dir(fleet: &Fleet) -> PathBuf {
    #[cfg(unix)]
    {
        fleet.backend_dir.path().canonicalize().unwrap()
    }
    #[cfg(windows)]
    {
        assert!(fleet.backend_dir.path().starts_with(run_root()));
        run_root()
    }
}

struct Host {
    id: &'static str,
    _dir: TempDir,
    store: PathBuf,
    proxy: Proxy,
    process: Option<Proc>,
}

impl Host {
    async fn new(id: &'static str, broker: &Broker) -> Self {
        #[cfg(windows)]
        let dir = TempDir::with_prefix("gate4-agent-").unwrap();
        #[cfg(unix)]
        let dir = TempDir::new().unwrap();
        #[cfg(unix)]
        let store = dir.path().canonicalize().unwrap().join("trust");
        #[cfg(windows)]
        let store = run_root().join(format!("{id}-trust"));
        Self {
            id,
            store,
            _dir: dir,
            proxy: Proxy::start(broker.port).await,
            process: None,
        }
    }

    fn start(&mut self) {
        #[cfg(unix)]
        let dir = self.store.parent().unwrap();
        #[cfg(windows)]
        let dir = self._dir.path();
        self.process = Some(start_named_agent(
            self.id,
            &format!("nats://127.0.0.1:{}", self.proxy.port),
            dir,
            &self.store,
            true,
        ));
    }

    fn select_new_store(&mut self) {
        #[cfg(unix)]
        let name = "new-trust";
        #[cfg(windows)]
        let name = format!("{}-new-trust", self.id);
        self.store.set_file_name(name);
    }

    fn process(&self) -> &Proc {
        self.process.as_ref().unwrap()
    }

    async fn stop(&mut self) {
        stop(self.process.take().unwrap()).await;
    }

    async fn commit(
        &self,
        fleet: &Fleet,
        deadline: Instant,
        state: &State,
        rev: u64,
        result: &str,
    ) -> Instant {
        let mut fields = state.log_fields(rev).to_vec();
        fields.push(format!("result={result}"));
        wait_log(fleet, self.process(), deadline, SYNC, &fields).await;
        state.readback(&self.store);
        let end = Instant::now();
        assert!(end <= deadline, "durable readback exceeded its deadline");
        end
    }

    fn primary(&self, rows: &[(String, String, u64)]) -> Option<u64> {
        let primary = format!("kanade-agent/{}", self.id);
        rows.iter()
            .find_map(|(name, user, cid)| (name == &primary && user == "agent").then_some(*cid))
    }
}

async fn primaries<const N: usize>(
    fleet: &Fleet,
    hosts: &[Host; N],
    expected: [bool; N],
) -> [Option<u64>; N] {
    poll(
        fleet,
        Instant::now() + OPERATION.bound(),
        "authenticated Agent topology",
        || async {
            assert!(hosts.iter().all(|host| host.process().alive()));
            let rows = agent_connections(&fleet.broker, "open").await;
            let cids = hosts.each_ref().map(|host| host.primary(&rows));
            let count = expected.into_iter().filter(|online| *online).count();
            // Only named primary connections identify hosts. The auxiliary count
            // also ensures no sync connection survives the proxy cut.
            (cids.map(|cid| cid.is_some()) == expected
                && rows.len() == count * 2
                && rows
                    .iter()
                    .filter(|(name, user, _)| name == AUXILIARY && user == "agent")
                    .count()
                    == count)
                .then_some(cids)
        },
    )
    .await
}

async fn apply(source: &Path, staged: &Path, state: &State) {
    std::fs::write(staged, &state.bytes).unwrap();
    let output = trust_command(
        Command::new(exe("kanade"))
            .args(["app", "trust-store-apply", "--dir"])
            .arg(source)
            .arg("--state")
            .arg(staged),
    )
    .await;
    assert!(output.status.success() && stdout_of(&output).contains("Applied trust state"));
    state.readback(source);
}

async fn reject(fleet: &Fleet, host: &Host, deadline: Instant, revision: u64, reason: &str) {
    let fetched = [format!("revision={revision}"), "result=fetched".into()];
    let rejected = [format!("result={reason}")];
    poll(
        fleet,
        deadline,
        "Agent rejects fetched trust revision",
        || async {
            assert!(host.process().alive());
            let log = host.process().sentinel.tail();
            // One worker logs the result before fetching another revision.
            let mut results = log.lines().filter(|line| line.contains(SYNC));
            (results.any(|line| logged(line, SYNC, &fetched))
                && results
                    .next()
                    .is_some_and(|line| logged(line, SYNC, &rejected)))
            .then_some(())
        },
    )
    .await;
}

async fn wait_offline(fleet: &Fleet, host: &Host, deadline: Instant) {
    let offline_results =
        ["result=role_connection_failed", "result=network_timeout"].map(str::to_owned);
    // The sync worker reports these only after reading the protected baseline
    // and attempting network I/O. The primary's boot is not proof.
    poll(fleet, deadline, "offline trust sync attempt", || async {
        assert!(host.process().alive());
        host.process()
            .sentinel
            .tail()
            .lines()
            .any(|line| {
                offline_results
                    .iter()
                    .any(|result| logged(line, SYNC, std::slice::from_ref(result)))
            })
            .then_some(())
    })
    .await;
    assert!(!host.process().sentinel.tail().lines().any(|line| logged(
        line,
        SYNC,
        &["result=fetched".into()]
    )));
}

fn record(case: &str, details: Value) {
    write_evidence(OUTPUT, case, details);
}

#[tokio::test]
#[ignore = "use magi-e2e.py --publisher-trust-gate4"]
async fn rotation_canary() {
    use admission_fixture::{BYTES, admit, identity, manifest, policy};

    assert!(std::env::var_os(OUTPUT).is_some(), "use the Gate 4 runner");
    let (broker, admin) = start_trust_broker().await;
    let mut hosts = [
        Host::new("rotation-a", &broker).await,
        Host::new("rotation-b", &broker).await,
    ];
    let mut fleet = Fleet::with_broker(broker, false, None);
    let backend_dir = admin_dir(&fleet);
    let source = backend_dir.join("trust");
    let staged = backend_dir.join("successor.json");
    let config = format!("\n[publisher_trust_mirror]\nenabled = true\nstore_dir = {source:?}\n");
    let [signer, old, new] =
        std::array::from_fn(|_| PublisherSigningKey::from_seed(rand::random()));
    let root = TrustRoot::from_signing_key(&signer);
    let now = chrono::Utc::now().timestamp() as u64;
    let old_id = old.trusted_key().key_id().as_str().to_owned();
    let signed = |sequence, active: &[&PublisherSigningKey], revoked: Vec<String>| {
        let mut publishers: Vec<_> = active
            .iter()
            .map(|key| PublisherEntry::new(key.trusted_key(), now - 60, now + 86_400).unwrap())
            .collect();
        publishers.sort_by(|a, b| a.key().key_id().as_str().cmp(b.key().key_id().as_str()));
        let claims = TrustStateClaims::new(
            SET.into(),
            sequence,
            now - 60,
            now + 86_400,
            publishers,
            revoked,
        )
        .unwrap();
        State::new(sign_trust_state(&claims, &signer), &root, sequence)
    };
    let baseline = signed(1, &[&old], vec![]);
    let overlap = signed(2, &[&old, &new], vec![]);
    let revoked = signed(3, &[&new], vec![old_id]);
    let dirs = [&source, &hosts[0].store, &hosts[1].store];
    #[cfg(unix)]
    for dir in dirs {
        let store = local_store(dir);
        store.provision_root(&root.to_root_json()).unwrap();
        store.apply(&baseline.bytes).unwrap();
        baseline.readback(dir);
    }
    #[cfg(windows)]
    {
        let root_file = backend_dir.join("administrative-root.json");
        std::fs::write(&root_file, root.to_root_json()).unwrap();
        for dir in dirs {
            switchover::provision(dir, &root_file, &staged, &baseline).await;
        }
    }
    let pins = dirs.map(|dir| file_stamp(&dir.join("root.json")));
    initialize(&fleet, &config, &admin, &baseline).await;
    start_mirror(&mut fleet, &config).await;
    let deadline = || Instant::now() + OPERATION.bound();
    for host in &mut hosts {
        host.start();
    }
    let original = primaries(&fleet, &hosts, [true, true]).await;
    for host in &hosts {
        host.commit(&fleet, deadline(), &baseline, 1, "durable_unchanged")
            .await;
    }

    // Reuse exactly the same signed packages before and after the cutover.
    let id = identity("1.2.3");
    let policy = policy("14.2.1", &["a_cap"]);
    let old_manifest = manifest(&old, id.clone(), BYTES);
    let new_manifest = manifest(&new, id.clone(), BYTES);
    let admission = |host: &Host, state: &State, old_revoked: bool| {
        let store = local_store(&host.store);
        let check = |signed| admit(&store, signed, BYTES, &id, &policy);
        let old_result = check(old_manifest.as_slice());
        if old_revoked {
            assert_eq!(
                old_result.unwrap_err(),
                AdmissionError::Trust(TrustError::PublisherRevoked)
            );
        } else {
            let accepted = old_result.unwrap();
            assert_eq!(accepted.trust_sequence(), state.sequence);
            assert_eq!(accepted.publisher(), old.trusted_key().key_id());
        }
        let accepted = check(new_manifest.as_slice()).unwrap();
        assert_eq!(accepted.trust_sequence(), state.sequence);
        assert_eq!(accepted.publisher(), new.trusted_key().key_id());
    };

    apply(&source, &staged, &overlap).await;
    let (overlap_rev, published) = mirror_commit(&fleet, &admin.client, deadline(), &overlap).await;
    let mut times = [0; 2];
    for (slot, host) in hosts.iter().enumerate() {
        let end = host
            .commit(
                &fleet,
                published + WINDOW,
                &overlap,
                overlap_rev,
                "durable_advanced",
            )
            .await;
        times[slot] = end.duration_since(published).as_millis();
        admission(host, &overlap, false);
    }
    assert_eq!(primaries(&fleet, &hosts, [true, true]).await, original);
    record(
        "overlap_confirmed",
        json!({"state": overlap.identity(overlap_rev), "hosts": {
            "a": {"old": "accepted", "new": "accepted", "readback_ms": times[0]},
            "b": {"old": "accepted", "new": "accepted", "readback_ms": times[1]}
        }}),
    );

    hosts[1].proxy.disconnect(true);
    assert_eq!(
        primaries(&fleet, &hosts, [true, false]).await,
        [original[0], None]
    );
    let overlap_stamp = file_stamp(&hosts[1].store.join("state.json"));
    apply(&source, &staged, &revoked).await;
    let (revoked_rev, published) = mirror_commit(&fleet, &admin.client, deadline(), &revoked).await;
    let end = hosts[0]
        .commit(
            &fleet,
            published + WINDOW,
            &revoked,
            revoked_rev,
            "durable_advanced",
        )
        .await;
    admission(&hosts[0], &revoked, true);
    assert_eq!(
        primaries(&fleet, &hosts, [true, false]).await,
        [original[0], None]
    );
    overlap.readback(&hosts[1].store);
    admission(&hosts[1], &overlap, false);
    assert!(file_stamp(&hosts[1].store.join("state.json")) == overlap_stamp);
    record(
        "revocation_with_offline_host",
        json!({"state": revoked.identity(revoked_rev), "updated_hosts": 1, "hosts": {
        "a": {"status": "updated", "old": "revoked", "new": "accepted", "readback_ms": end.duration_since(published).as_millis()},
        "b": {"status": "not_yet_updated", "retained": overlap.identity(overlap_rev), "old": "accepted", "new": "accepted"}
    }, "notice": "Revocation is not immediate for a disconnected host."}),
    );

    stop(fleet.backend.take().unwrap()).await;
    broker_has(&admin.client, revoked_rev, &revoked.bytes).await;
    overlap.readback(&hosts[1].store);
    assert!(file_stamp(&hosts[1].store.join("state.json")) == overlap_stamp);
    hosts[1].proxy.disconnect(false);
    let (b_cid, observed) = poll(
        &fleet,
        deadline(),
        "authenticated reconnect without Backend",
        || async {
            assert!(hosts[1].process().alive());
            let rows = agent_connections(&fleet.broker, "open").await;
            hosts[1]
                .primary(&rows)
                .filter(|cid| Some(*cid) != original[1])
                .map(|cid| (cid, Instant::now()))
        },
    )
    .await;
    let end = hosts[1]
        .commit(
            &fleet,
            observed + WINDOW,
            &revoked,
            revoked_rev,
            "durable_advanced",
        )
        .await;
    admission(&hosts[1], &revoked, true);
    let connected = [original[0], Some(b_cid)];
    assert_eq!(primaries(&fleet, &hosts, [true, true]).await, connected);
    record(
        "reconnect_backend_stopped",
        json!({"state": revoked.identity(revoked_rev), "updated_hosts": 2, "hosts": {
            "b": {"old": "revoked", "new": "accepted", "readback_ms": end.duration_since(observed).as_millis()}
        }}),
    );

    let committed = hosts
        .each_ref()
        .map(|host| file_stamp(&host.store.join("state.json")));
    let retained = |hosts: &[Host; 2]| {
        revoked.readback(&source);
        assert!(file_stamp(&source.join("root.json")) == pins[0]);
        for (slot, host) in hosts.iter().enumerate() {
            revoked.readback(&host.store);
            admission(host, &revoked, true);
            assert!(file_stamp(&host.store.join("state.json")) == committed[slot]);
            assert!(file_stamp(&host.store.join("root.json")) == pins[slot + 1]);
        }
    };
    for host in &hosts {
        host.proxy.disconnect(true);
    }
    primaries(&fleet, &hosts, [false, false]).await;
    for host in &mut hosts {
        host.stop().await;
    }
    for host in &mut hosts {
        host.start();
    }
    let restart_deadline = deadline();
    for host in &hosts {
        wait_offline(&fleet, host, restart_deadline).await;
    }
    primaries(&fleet, &hosts, [false, false]).await;
    retained(&hosts);
    let decision =
        json!({"old": "revoked", "new": "accepted", "offline_sync": "broker_unreachable"});
    record(
        "offline_restart_retains_revocation",
        json!({"retained": revoked.identity(revoked_rev), "hosts": {"a": decision, "b": decision}}),
    );

    for host in &hosts {
        host.proxy.disconnect(false);
    }
    let restarted = primaries(&fleet, &hosts, [true, true]).await;
    for (current, previous) in restarted.into_iter().zip(connected) {
        assert_ne!(current, previous);
    }
    for (case, candidate) in [
        ("dropped_revocation_refused", signed(4, &[&new], vec![])),
        ("reactivated_key_refused", signed(5, &[&old, &new], vec![])),
    ] {
        let revision = publish(&admin, &candidate.bytes).await;
        let rejected_by = Instant::now() + Duration::from_secs(90);
        for host in &hosts {
            reject(&fleet, host, rejected_by, revision, "conflict").await;
        }
        broker_has(&admin.client, revision, &candidate.bytes).await;
        assert_eq!(primaries(&fleet, &hosts, [true, true]).await, restarted);
        retained(&hosts);
        record(
            case,
            json!({"candidate": candidate.identity(revision), "retained": revoked.identity(revoked_rev),
            "hosts": {"a": "conflict", "b": "conflict"}}),
        );
    }
    for host in &mut hosts {
        host.stop().await;
    }
    fleet.broker.stop().await;
}
