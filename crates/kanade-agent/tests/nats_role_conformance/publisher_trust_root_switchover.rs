use super::*;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[cfg(windows)]
use super::super::windows::{publication_snapshot, sync_admin_directory};
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::oneshot;

const OUTPUT: &str = "KANADE_GATE4_SWITCHOVER_CASES";
const RECONCILIATION_FAILED: &str = "publisher trust reconciliation not confirmed";
const CURRENT_MISSING: &str = "publisher trust current is missing; initialization is not automatic";

fn evidence(case: &str, details: Value) {
    write_evidence(OUTPUT, case, details);
}

fn identity_at(state: &State, generation: u8, revision: u64) -> Value {
    let mut identity = state.identity(revision);
    identity["generation"] = json!(generation);
    identity
}

// Relay complete NATS frames. A successful ACK on the precise reply subject
// for the one armed CAS is the only frame not forwarded. Freeze that socket
// at the loss so the writer cannot race its reread against the refusal check.
async fn relay_frames(
    from: impl AsyncBufRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    mut withhold: impl FnMut(&str, &[u8]) -> bool,
) -> io::Result<bool> {
    let mut from = from;
    let mut line = String::new();
    let mut body = Vec::new();
    loop {
        line.clear();
        if from.read_line(&mut line).await? == 0 {
            return Ok(false);
        }
        body.clear();
        if matches!(
            line.split_ascii_whitespace().next(),
            Some("PUB" | "HPUB" | "MSG" | "HMSG")
        ) {
            let size = line
                .split_ascii_whitespace()
                .next_back()
                .and_then(|field| field.parse::<usize>().ok())
                .filter(|size| *size <= 1024 * 1024)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid NATS frame size")
                })?;
            body.resize(size + 2, 0);
            from.read_exact(&mut body).await?;
            assert!(body.ends_with(b"\r\n"));
        }
        if withhold(&line, body.strip_suffix(b"\r\n").unwrap_or(&body)) {
            return Ok(true);
        }
        to.write_all(line.as_bytes()).await?;
        to.write_all(&body).await?;
    }
}

async fn proxy_losing_cas_ack(
    target: u16,
    expected: u64,
    candidate: &[u8],
) -> (Proxy, oneshot::Receiver<u64>) {
    let (signal, lost) = oneshot::channel();
    let signal = Arc::new(Mutex::new(Some(signal)));
    let candidate = Bytes::copy_from_slice(candidate);
    let proxy = Proxy::start_with(target, move |mut upstream, mut broker| {
        let signal = signal.clone();
        let candidate = candidate.clone();
        async move {
            let (from_writer, to_writer) = upstream.split();
            let (from_broker, to_broker) = broker.split();
            let reply_subject = Mutex::new(None::<String>);
            let expected_str = expected.to_string();
            let request = relay_frames(BufReader::new(from_writer), to_broker, |line, bytes| {
                let mut fields = line.split_ascii_whitespace();
                if fields.next() != Some("HPUB") || fields.next() != Some(TRUST_KEY) {
                    return false;
                }
                let reply = fields.next().unwrap();
                let header_len: usize = fields.next().unwrap().parse().unwrap();
                let (headers, payload) = bytes.split_at(header_len);
                if payload == candidate.as_ref() {
                    let headers = std::str::from_utf8(headers).unwrap();
                    for (name, value) in [
                        ("Nats-Expected-Stream", STREAM),
                        ("Nats-Expected-Last-Sequence", expected_str.as_str()),
                        ("Nats-Expected-Last-Subject-Sequence", expected_str.as_str()),
                    ] {
                        assert!(
                            headers
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .any(|(key, actual)| key.eq_ignore_ascii_case(name)
                                    && actual.trim() == value)
                        );
                    }
                    assert!(
                        reply_subject
                            .lock()
                            .unwrap()
                            .replace(reply.into())
                            .is_none()
                    );
                }
                false
            });
            let mut writer_cid = None;
            let response = relay_frames(BufReader::new(from_broker), to_writer, |line, body| {
                if let Some(info) = line.strip_prefix("INFO ") {
                    let info: Value = serde_json::from_str(info).unwrap();
                    if let Some(cid) = info["client_id"].as_u64() {
                        writer_cid.get_or_insert(cid);
                    }
                    return false;
                }
                let mut fields = line.split_ascii_whitespace();
                if fields.next() != Some("MSG")
                    || fields.next() != reply_subject.lock().unwrap().as_deref()
                {
                    return false;
                }
                let Ok(ack) = serde_json::from_slice::<Value>(body) else {
                    return false;
                };
                ack["stream"] == STREAM && ack["seq"] == expected + 1 && ack.get("error").is_none()
            });
            let withheld = tokio::select! {
                _ = request => false,
                result = response => matches!(result, Ok(true)),
            };
            if withheld {
                let cid = writer_cid.expect("CAS socket has a broker connection ID");
                signal.lock().unwrap().take().unwrap().send(cid).unwrap();
                std::future::pending::<()>().await;
            }
        }
    })
    .await;
    (proxy, lost)
}

async fn verify_current(
    admin: &RoleClient,
    epoch: &mut StreamEpoch,
    root: &TrustRoot,
    state: &State,
    revision: u64,
) {
    let (_, current) = read_current(&admin.client, epoch).await.unwrap();
    let current = current.unwrap();
    assert_eq!(current.revision, revision);
    let verified = current.verify(root).unwrap();
    assert_eq!(verified.claims().trust_set_id(), SET);
    assert_eq!(verified.claims().sequence(), state.sequence);
    assert_eq!(verified.digest_hex(), state.digest);
    assert!(verified.canonical_bytes() == state.bytes);
}

// Only the independent read after the stopped writer has been fenced can
// produce the receipt accepted by the administrative replacement operation.
struct FencedCurrent<'a> {
    epoch: &'a mut StreamEpoch,
    revision: u64,
}

async fn observe_cas_writer(broker: &Broker, state: &str, cid: u64) -> bool {
    let report = broker
        .monitor(&format!("/connz?auth=1&state={state}&cid={cid}"))
        .await;
    // A null connections list is permitted for an absent CID, but not a
    // failed monitor request.
    assert!(
        report["server_id"].is_string(),
        "broker did not return connz"
    );
    report["connections"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["cid"] == cid && row["authorized_user"] == "backend")
    })
}

async fn confirm_fenced_current<'a>(
    fleet: &Fleet,
    admin: &RoleClient,
    writer_cid: u64,
    epoch: &'a mut StreamEpoch,
    root: &TrustRoot,
    state: &State,
    revision: u64,
) -> Result<FencedCurrent<'a>, &'static str> {
    if observe_cas_writer(&fleet.broker, "open", writer_cid).await {
        return Err("unresolved CAS writer is still connected");
    }
    if fleet.backend.is_some() || !observe_cas_writer(&fleet.broker, "closed", writer_cid).await {
        return Err("old CAS writer fence is unconfirmed");
    }
    verify_current(admin, epoch, root, state, revision).await;
    Ok(FencedCurrent { epoch, revision })
}

async fn retire_stream(
    admin: &RoleClient,
    broker: &Broker,
    receipt: FencedCurrent<'_>,
) -> RoleClient {
    let FencedCurrent { epoch, revision } = receipt;
    let (info, current) = read_current(&admin.client, epoch).await.unwrap();
    assert!(current.is_none());
    assert_eq!(
        (info.state.messages, info.state.last_sequence),
        (0, revision)
    );
    admin.js.delete_stream(STREAM).await.unwrap();
    let writer = trust_stream_writer(broker).await;
    assert_eq!(
        read_current(&writer.client, epoch)
            .await
            .err()
            .unwrap()
            .to_string(),
        "publisher trust stream was replaced; stop delivery, review broker state, and restart"
    );
    writer
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AdministrativeRecord {
    trust_set: String,
    max_sequence: u64,
    max_issued_at: u64,
    revoked: Vec<String>,
}

impl AdministrativeRecord {
    fn save(&self, path: &Path) {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(path).unwrap();
        serde_json::to_writer(&file, self).unwrap();
        file.sync_all().unwrap();
        #[cfg(unix)]
        std::fs::File::open(path.parent().unwrap())
            .unwrap()
            .sync_all()
            .unwrap();
        #[cfg(windows)]
        sync_admin_directory(path);
    }

    fn reopen(path: &Path) -> Self {
        serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path).unwrap()))
            .unwrap()
    }
}

#[cfg(unix)]
fn publication_snapshot(path: &Path) -> kanade_shared::publisher_trust::TrustPublicationSnapshot {
    local_store(path).publication_snapshot().unwrap()
}

async fn initialize_recorded_baseline(
    fleet: &Fleet,
    config: &str,
    admin: &RoleClient,
    record_path: &Path,
    source: &Path,
    root: &TrustRoot,
    baseline: &State,
) -> Result<(), &'static str> {
    let record = AdministrativeRecord::reopen(record_path);
    let snapshot = publication_snapshot(source);
    assert_eq!(snapshot.canonical_bytes, baseline.bytes);
    let verified = verify_trust_state(&snapshot.canonical_bytes, root).unwrap();
    let claims = verified.claims();
    assert_eq!(claims.trust_set_id(), record.trust_set);
    if claims.sequence() <= record.max_sequence {
        return Err("sequence_not_above_floor");
    }
    if claims.issued_at() < record.max_issued_at {
        return Err("issued_at_below_floor");
    }
    if record
        .revoked
        .iter()
        .any(|key| claims.revoked().binary_search(key).is_err())
    {
        return Err("missing_observed_revocation");
    }
    initialize(fleet, config, admin, baseline).await;
    Ok(())
}

pub(super) async fn provision(dir: &Path, root_file: &Path, staged: &Path, state: &State) {
    let output = trust_command(
        Command::new(exe("kanade"))
            .args(["app", "trust-store-provision", "--dir"])
            .arg(dir)
            .arg("--root-record")
            .arg(root_file),
    )
    .await;
    assert!(
        output.status.success(),
        "administrative root provisioning failed"
    );
    apply(dir, staged, state).await;
}

async fn mirror_refuses(fleet: &Fleet, reason: &str) {
    let backend = fleet.backend.as_ref().unwrap();
    poll(
        fleet,
        Instant::now() + OPERATION.bound(),
        reason,
        || async {
            let log = backend.sentinel.tail();
            assert!(
                !log.contains(MIRROR),
                "blocked mirror confirmed a publication"
            );
            log.lines()
                .any(|line| line.contains(RECONCILIATION_FAILED) && line.contains(reason))
                .then_some(())
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "use magi-e2e.py --publisher-trust-gate4-switchover"]
async fn root_switchover_canary() {
    use admission_fixture::{BYTES, admit, identity, manifest, policy};

    assert!(
        std::env::var_os(OUTPUT).is_some(),
        "use the Gate 4 switchover runner"
    );
    let (broker, admin) = start_trust_broker().await;
    let mut hosts = [
        Host::new("switchover-a", &broker).await,
        Host::new("switchover-b", &broker).await,
        Host::new("switchover-c", &broker).await,
    ];
    let [old_signer, new_signer, active, revoked_a, revoked_b] =
        std::array::from_fn(|_| PublisherSigningKey::from_seed(rand::random()));
    let old_root = TrustRoot::from_signing_key(&old_signer);
    let new_root = TrustRoot::from_signing_key(&new_signer);
    assert_ne!(old_root.key_id(), new_root.key_id());
    let now = chrono::Utc::now().timestamp() as u64;
    let a_id = revoked_a.trusted_key().key_id().as_str().to_owned();
    let b_id = revoked_b.trusted_key().key_id().as_str().to_owned();
    let revoked_both: Vec<_> = BTreeSet::from([a_id.clone(), b_id.clone()])
        .into_iter()
        .collect();
    let signed = |signer: &PublisherSigningKey, root: &TrustRoot, sequence, issued_at, revoked| {
        let publishers =
            vec![PublisherEntry::new(active.trusted_key(), now - 120, now + 86_400).unwrap()];
        let claims = TrustStateClaims::new(
            SET.into(),
            sequence,
            issued_at,
            now + 86_400,
            publishers,
            revoked,
        )
        .unwrap();
        State::new(sign_trust_state(&claims, signer), root, sequence)
    };
    let old_initial = signed(&old_signer, &old_root, 2, now - 90, vec![]);
    let latest_time = signed(&old_signer, &old_root, 3, now - 15, vec![]);
    let extra_revocation = signed(&old_signer, &old_root, 3, now - 70, vec![b_id]);
    let old_next = signed(&old_signer, &old_root, 4, now - 60, vec![a_id]);
    let (old_proxy, lost) = proxy_losing_cas_ack(broker.port, 1, &old_next.bytes).await;
    let mut fleet = Fleet::with_broker(broker, false, None);
    let admin_dir = admin_dir(&fleet);
    let old_source = admin_dir.join("old-trust");
    let new_source = admin_dir.join("new-trust");
    let staged = admin_dir.join("candidate.json");
    let root_file = admin_dir.join("administrative-root.json");
    let config = |source: &Path| {
        format!("\n[publisher_trust_mirror]\nenabled = true\nstore_dir = {source:?}\n")
    };
    let old_config = config(&old_source);
    let new_config = config(&new_source);
    let deadline = || Instant::now() + OPERATION.bound();

    std::fs::write(&root_file, old_root.to_root_json()).unwrap();
    provision(&old_source, &root_file, &staged, &old_initial).await;
    for host in &hosts {
        provision(&host.store, &root_file, &staged, &old_initial).await;
    }
    initialize(&fleet, &old_config, &admin, &old_initial).await;
    let mut old_epoch = StreamEpoch::default();
    verify_current(&admin, &mut old_epoch, &old_root, &old_initial, 1).await;
    for host in &mut hosts {
        host.start();
    }
    let old_agents = primaries(&fleet, &hosts, [true; 3]).await;
    for host in &hosts {
        host.commit(&fleet, deadline(), &old_initial, 1, "durable_unchanged")
            .await;
        host.proxy.disconnect(true);
    }
    primaries(&fleet, &hosts, [false; 3]).await;
    for host in &mut hosts {
        host.stop().await;
    }
    let old_c_state = file_stamp(&hosts[2].store.join("state.json"));
    let old_c_pin = file_stamp(&hosts[2].store.join("root.json"));
    apply(&hosts[0].store, &staged, &latest_time).await;
    apply(&hosts[1].store, &staged, &extra_revocation).await;

    let before_backend = kanade_cids(&fleet.broker).await;
    fleet.dial_url = format!("nats://127.0.0.1:{}", old_proxy.port);
    start_mirror(&mut fleet, &old_config).await;
    mirror_commit(&fleet, &admin.client, deadline(), &old_initial).await;
    apply(&old_source, &staged, &old_next).await;
    let writer_cid = tokio::time::timeout_at(deadline().into(), lost)
        .await
        .unwrap()
        .unwrap();
    assert!(!before_backend.contains(&writer_cid));
    assert_eq!(
        confirm_fenced_current(
            &fleet,
            &admin,
            writer_cid,
            &mut old_epoch,
            &old_root,
            &old_next,
            2
        )
        .await
        .err(),
        Some("unresolved CAS writer is still connected")
    );
    verify_current(&admin, &mut old_epoch, &old_root, &old_next, 2).await;
    assert!(
        !fleet
            .backend
            .as_ref()
            .unwrap()
            .sentinel
            .tail()
            .lines()
            .any(|line| logged(line, MIRROR, &old_next.log_fields(2)))
    );
    let old_identity = identity_at(&old_next, 1, 2);
    evidence(
        "old_cas_unresolved",
        json!({"current": old_identity, "decision": "blocked"}),
    );

    // Close every route from the old process, wait for broker-side closure,
    // then check the actual winner; the intercepted ACK is not the receipt.
    old_proxy.disconnect(true);
    stop(fleet.backend.take().unwrap()).await;
    poll(
        &fleet,
        deadline(),
        "old writer closed at broker",
        || async {
            kanade_cids(&fleet.broker)
                .await
                .is_subset(&before_backend)
                .then_some(())
        },
    )
    .await;
    let receipt = confirm_fenced_current(
        &fleet,
        &admin,
        writer_cid,
        &mut old_epoch,
        &old_root,
        &old_next,
        2,
    )
    .await
    .unwrap();
    evidence(
        "old_writer_fenced",
        json!({"current": old_identity, "decision": "broker_readback_after_fence"}),
    );

    // Keep the old protected stores intact and archive the confirmed signed
    // current before deleting anything. Derive the baseline from all observed
    // claims: no single store has the sequence, time and revocation maxima.
    let archive = admin_dir.join("retired-current.json");
    let (_, current) = read_current(&admin.client, receipt.epoch).await.unwrap();
    let current = current.unwrap();
    assert_eq!(current.revision, receipt.revision);
    assert!(current.payload() == old_next.bytes);
    std::fs::write(&archive, current.payload()).unwrap();
    #[cfg(windows)]
    sync_admin_directory(&archive);
    let mut observed = vec![std::fs::read(&archive).unwrap()];
    for dir in std::iter::once(&old_source).chain(hosts.iter().map(|host| &host.store)) {
        observed.push(publication_snapshot(dir).canonical_bytes);
    }
    let mut max_sequence = 0;
    let mut max_issued_at = 0;
    let mut revocations = BTreeSet::new();
    for bytes in &observed {
        let observed = verify_trust_state(bytes, &old_root).unwrap();
        let claims = observed.claims();
        assert_eq!(claims.trust_set_id(), SET);
        max_sequence = max_sequence.max(claims.sequence());
        max_issued_at = max_issued_at.max(claims.issued_at());
        revocations.extend(claims.revoked().iter().cloned());
    }
    let revocations: Vec<_> = revocations.into_iter().collect();
    assert_eq!((max_sequence, max_issued_at), (4, now - 15));
    assert_eq!(revocations, revoked_both);
    let record_path = admin_dir.join("administrative-record.json");
    AdministrativeRecord {
        trust_set: SET.into(),
        max_sequence,
        max_issued_at,
        revoked: revocations,
    }
    .save(&record_path);
    let record = AdministrativeRecord::reopen(&record_path);
    let baseline = signed(
        &new_signer,
        &new_root,
        record.max_sequence + 1,
        record.max_issued_at,
        record.revoked.clone(),
    );
    let successor = signed(
        &new_signer,
        &new_root,
        baseline.sequence + 1,
        now,
        record.revoked.clone(),
    );
    std::fs::write(&root_file, new_root.to_root_json()).unwrap();
    provision(&new_source, &root_file, &staged, &baseline).await;
    for host in &mut hosts[..2] {
        host.select_new_store();
        provision(&host.store, &root_file, &staged, &baseline).await;
    }
    let pins = [
        file_stamp(&new_source.join("root.json")),
        file_stamp(&hosts[0].store.join("root.json")),
        file_stamp(&hosts[1].store.join("root.json")),
    ];
    let prepared = [
        file_stamp(&hosts[0].store.join("state.json")),
        file_stamp(&hosts[1].store.join("state.json")),
    ];

    // These negative probes deliberately reconnect only in the disposable
    // fixture. Stop them again before retiring the stream.
    fleet.dial_url = fleet.broker.url();
    start_mirror(&mut fleet, &new_config).await;
    for host in &mut hosts[..2] {
        host.proxy.disconnect(false);
        host.start();
    }
    mirror_refuses(&fleet, "publisher trust current has invalid signed state").await;
    let rejection_deadline = deadline();
    for (slot, host) in hosts[..2].iter().enumerate() {
        reject(&fleet, host, rejection_deadline, 2, "root_mismatch").await;
        baseline.readback(&host.store);
        assert!(file_stamp(&host.store.join("state.json")) == prepared[slot]);
        assert!(file_stamp(&host.store.join("root.json")) == pins[slot + 1]);
    }
    verify_current(&admin, receipt.epoch, &old_root, &old_next, 2).await;
    evidence(
        "stale_current_refused",
        json!({"current": old_identity, "hosts": {"a": "root_mismatch", "b": "root_mismatch"}, "mirror": "verification_failed"}),
    );
    for host in &mut hosts[..2] {
        host.proxy.disconnect(true);
        host.stop().await;
    }
    assert!(
        admin
            .js
            .get_stream(STREAM)
            .await
            .unwrap()
            .delete_message(2)
            .await
            .unwrap()
    );
    mirror_refuses(&fleet, CURRENT_MISSING).await;
    let mut init = fleet.backend_command(&new_config);
    let output = trust_command(init.arg("publisher-trust-init")).await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("publisher trust stream is not pristine; initialization refused")
    );
    let (info, current) = read_current(&admin.client, receipt.epoch).await.unwrap();
    assert!(current.is_none());
    assert_eq!((info.state.messages, info.state.last_sequence), (0, 2));
    stop(fleet.backend.take().unwrap()).await;
    poll(
        &fleet,
        deadline(),
        "negative probe writer closed at broker",
        || async {
            kanade_cids(&fleet.broker)
                .await
                .is_subset(&before_backend)
                .then_some(())
        },
    )
    .await;
    evidence(
        "key_only_deletion_refused",
        json!({"generation": 1, "last_sequence": info.state.last_sequence, "messages": info.state.messages, "mirror": "current_missing", "initialize": "not_pristine"}),
    );

    let admin = retire_stream(&admin, &fleet.broker, receipt).await;
    let mut new_epoch = StreamEpoch::default();
    let (pristine, current) = read_current(&admin.client, &mut new_epoch).await.unwrap();
    assert!(current.is_none());
    assert_eq!(
        (pristine.state.messages, pristine.state.last_sequence),
        (0, 0)
    );
    // Each signed candidate is suitable for local provisioning, but falls
    // short of exactly one administrative constraint. No CLI initialization
    // may run until the reopened record accepts the actual Backend snapshot.
    let refused = [
        (
            "sequence_not_above_floor",
            record.max_sequence,
            record.max_issued_at,
            record.revoked.as_slice(),
        ),
        (
            "issued_at_below_floor",
            baseline.sequence,
            record.max_issued_at - 1,
            record.revoked.as_slice(),
        ),
        (
            "missing_observed_revocation",
            baseline.sequence,
            record.max_issued_at,
            &record.revoked[1..],
        ),
    ];
    let mut reasons = Vec::new();
    for (index, (reason, sequence, issued_at, revoked)) in refused.into_iter().enumerate() {
        let candidate = signed(
            &new_signer,
            &new_root,
            sequence,
            issued_at,
            revoked.to_vec(),
        );
        let source = admin_dir.join(format!("insufficient-{index}"));
        provision(&source, &root_file, &staged, &candidate).await;
        let error = initialize_recorded_baseline(
            &fleet,
            &config(&source),
            &admin,
            &record_path,
            &source,
            &new_root,
            &candidate,
        )
        .await
        .unwrap_err();
        assert_eq!(error, reason);
        let (empty, current) = read_current(&admin.client, &mut new_epoch).await.unwrap();
        assert!(current.is_none());
        assert_eq!((empty.state.messages, empty.state.last_sequence), (0, 0));
        reasons.push(error);
    }
    evidence(
        "administrative_baseline_refused",
        json!({"generation": 2, "messages": 0, "last_sequence": 0, "reasons": reasons}),
    );
    initialize_recorded_baseline(
        &fleet,
        &new_config,
        &admin,
        &record_path,
        &new_source,
        &new_root,
        &baseline,
    )
    .await
    .unwrap();
    verify_current(&admin, &mut new_epoch, &new_root, &baseline, 1).await;
    for dir in [&new_source, &hosts[0].store, &hosts[1].store] {
        baseline.readback(dir);
    }
    evidence(
        "new_generation_initialized",
        json!({"state": identity_at(&baseline, 2, 1), "prior_messages": pristine.state.messages, "prior_last_sequence": pristine.state.last_sequence}),
    );

    start_mirror(&mut fleet, &new_config).await;
    for host in &mut hosts {
        host.proxy.disconnect(false);
        host.start();
    }
    let reconnected = primaries(&fleet, &hosts, [true; 3]).await;
    for (fresh, old) in reconnected.into_iter().zip(old_agents) {
        assert_ne!(fresh, old);
    }
    let agent_deadline = deadline();
    for host in &hosts[..2] {
        host.commit(&fleet, agent_deadline, &baseline, 1, "durable_unchanged")
            .await;
    }
    reject(&fleet, &hosts[2], agent_deadline, 1, "root_mismatch").await;
    apply(&new_source, &staged, &successor).await;
    let (revision, published) = mirror_commit(&fleet, &admin.client, deadline(), &successor).await;
    assert_eq!(revision, 2);
    verify_current(&admin, &mut new_epoch, &new_root, &successor, revision).await;
    let mut times = [0; 2];
    for (slot, host) in hosts[..2].iter().enumerate() {
        let end = host
            .commit(
                &fleet,
                published + WINDOW,
                &successor,
                revision,
                "durable_advanced",
            )
            .await;
        times[slot] = end.duration_since(published).as_millis();
    }
    reject(
        &fleet,
        &hosts[2],
        published + WINDOW,
        revision,
        "root_mismatch",
    )
    .await;
    old_initial.readback(&hosts[2].store);
    assert!(file_stamp(&hosts[2].store.join("state.json")) == old_c_state);
    assert!(file_stamp(&hosts[2].store.join("root.json")) == old_c_pin);
    assert_eq!(primaries(&fleet, &hosts, [true; 3]).await, reconnected);
    #[cfg(windows)]
    {
        // Keep the unprepared host on its old pin. A separate Agent has an
        // intact baseline and lock but no pin, with the successor available.
        let mut unpinned = Host::new("switchover-no-pin", &fleet.broker).await;
        provision(&unpinned.store, &root_file, &staged, &baseline).await;
        let pin = unpinned.store.join("root.json");
        let state = unpinned.store.join("state.json");
        let lock = unpinned.store.join("write.lock");
        let (state_before, lock_before) = (file_stamp(&state), file_stamp(&lock));
        std::fs::remove_file(&pin).unwrap();
        unpinned.start();
        wait_log(
            &fleet,
            unpinned.process(),
            deadline(),
            SYNC,
            &["result=no_pin".into()],
        )
        .await;
        poll(
            &fleet,
            deadline(),
            "authenticated Agent without a pin",
            || async {
                assert!(unpinned.process().alive());
                unpinned.primary(&agent_connections(&fleet.broker, "open").await)
            },
        )
        .await;
        unpinned.stop().await;
        assert!(matches!(pin.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound));
        assert!(file_stamp(&state) == state_before);
        assert!(file_stamp(&lock) == lock_before);
    }
    let retained_identity = identity_at(&successor, 2, revision);
    evidence(
        "prepared_hosts_resumed",
        json!({"state": retained_identity, "hosts": {
            "a": {"status": "switched", "readback_ms": times[0]},
            "b": {"status": "switched", "readback_ms": times[1]},
            "c": {"status": "not_switched", "reason": "root_mismatch", "retained": identity_at(&old_initial, 1, 1)}
        }}),
    );

    stop(fleet.backend.take().unwrap()).await;
    for host in &hosts {
        host.proxy.disconnect(true);
    }
    primaries(&fleet, &hosts, [false; 3]).await;
    for host in &mut hosts {
        host.stop().await;
    }
    let stamps = [
        file_stamp(&hosts[0].store.join("state.json")),
        file_stamp(&hosts[1].store.join("state.json")),
    ];
    let package_id = identity("1.2.3");
    let policy = policy("14.2.1", &["a_cap"]);
    let revoked_manifests =
        [&revoked_a, &revoked_b].map(|key| manifest(key, package_id.clone(), BYTES));
    let active_manifest = manifest(&active, package_id.clone(), BYTES);
    let retained = |hosts: &[Host; 3]| {
        successor.readback(&new_source);
        assert!(file_stamp(&new_source.join("root.json")) == pins[0]);
        for (slot, host) in hosts[..2].iter().enumerate() {
            successor.readback(&host.store);
            let store = local_store(&host.store);
            for manifest in &revoked_manifests {
                assert_eq!(
                    admit(&store, manifest, BYTES, &package_id, &policy).unwrap_err(),
                    AdmissionError::Trust(TrustError::PublisherRevoked)
                );
            }
            let accepted = admit(&store, &active_manifest, BYTES, &package_id, &policy).unwrap();
            assert_eq!(accepted.trust_sequence(), successor.sequence);
            assert_eq!(accepted.publisher(), active.trusted_key().key_id());
            assert!(file_stamp(&host.store.join("state.json")) == stamps[slot]);
            assert!(file_stamp(&host.store.join("root.json")) == pins[slot + 1]);
        }
    };
    for host in &mut hosts[..2] {
        host.start();
    }
    let offline_deadline = deadline();
    for host in &hosts[..2] {
        wait_offline(&fleet, host, offline_deadline).await;
    }
    assert!(agent_connections(&fleet.broker, "open").await.is_empty());
    retained(&hosts);
    let decision =
        json!({"offline_sync": "broker_unreachable", "revoked": "refused", "active": "accepted"});
    evidence(
        "offline_restart",
        json!({"retained": retained_identity, "hosts": {"a": decision, "b": decision}}),
    );

    for host in &hosts[..2] {
        host.proxy.disconnect(false);
    }
    let restarted = primaries(&fleet, hosts.first_chunk::<2>().unwrap(), [true; 2]).await;
    for (fresh, prior) in restarted.into_iter().zip(reconnected) {
        assert_ne!(fresh, prior);
    }
    for host in &hosts[..2] {
        host.commit(
            &fleet,
            deadline(),
            &successor,
            revision,
            "durable_unchanged",
        )
        .await;
    }
    let revocations = record.revoked;
    let old_signed = signed(&old_signer, &old_root, 7, now, revocations.clone());
    // Match the confirmed successor's issued_at and revocations so only the
    // lower sequence can account for the rollback rejection.
    let lower_sequence = signed(&new_signer, &new_root, baseline.sequence, now, revocations);
    let dropped_revocation = signed(&new_signer, &new_root, 8, now, vec![]);
    for (case, candidate, root, reason, expected_revision) in [
        (
            "old_root_refused",
            &old_signed,
            &old_root,
            "root_mismatch",
            3,
        ),
        (
            "lower_sequence_refused",
            &lower_sequence,
            &new_root,
            "rollback",
            4,
        ),
        (
            "dropped_revocation_refused",
            &dropped_revocation,
            &new_root,
            "conflict",
            5,
        ),
    ] {
        let revision = publish(&admin, &candidate.bytes).await;
        assert_eq!(revision, expected_revision);
        let rejected_by = Instant::now() + Duration::from_secs(90);
        for host in &hosts[..2] {
            reject(&fleet, host, rejected_by, revision, reason).await;
        }
        verify_current(&admin, &mut new_epoch, root, candidate, revision).await;
        retained(&hosts);
        evidence(
            case,
            json!({"candidate": identity_at(candidate, 2, revision), "retained": retained_identity, "hosts": {"a": reason, "b": reason}}),
        );
    }
    for host in &mut hosts[..2] {
        host.stop().await;
    }
    fleet.broker.stop().await;
}
