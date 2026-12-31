//! #1725: a real Agent process receives one signed admin CLI deployment
//! through a disposable NATS 2.14.3 broker running the installer-rendered
//! users configuration, fetches the package from the deployment artifact
//! store through its own Agent connection and installs it into a disposable
//! root. The command is built with the shared Manifest → Command conversion
//! and signer, exactly as the Backend dispatch slice will; the Backend itself
//! still publishes none.
//!
//! Linux only: the package carries a native static ELF whose `--version`
//! the real installer probe executes. The Agent is a debug build, the only
//! kind that honours the disposable root and keyring overrides.

use super::*;

use chrono::{TimeDelta, Utc};
use kanade_shared::artifact::{
    ArtifactIdentity, ArtifactIntegrity, ArtifactRole, ArtifactSha256, DistroAbi, PackageFormat,
    TargetArch, TargetOs,
};
use kanade_shared::deploy_evidence::{ApprovalFacts, DeployEvidence};
use kanade_shared::deploy_plan::{
    ExecutionPolicy, PLAN_RECORD_VERSION, PlanArtifact, PlanContent, job_manifest_digest,
};
use kanade_shared::manifest::Manifest;
use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
use kanade_shared::publisher_trust::{
    PublisherEntry, PublisherTrustStore, TrustRoot, TrustStateClaims, sign_trust_state,
};
use kanade_shared::signing::{Signer, encode_public, generate_keypair};
use kanade_shared::typed_operation::{DeployCliSpec, TypedOperation};
use kanade_shared::wire::{
    EXIT_TYPED_ACCEPTED, TypedCommand, TypedCommandRequest, sign_typed_envelope,
};
use std::os::unix::fs::PermissionsExt;

const PC_ID: &str = "typed-host";
const VERSION: &str = "1.0.0";

#[cfg(target_arch = "x86_64")]
const ARCH: TargetArch = TargetArch::X86_64;
#[cfg(target_arch = "aarch64")]
const ARCH: TargetArch = TargetArch::Aarch64;

/// The users configuration the installer renders with the deployment
/// artifact grant enabled. Required in CI; the template stands in locally.
fn users_conf() -> String {
    const MARKER: &str = "# DEPLOYMENT_ARTIFACTS: ";
    if let Some(dir) = std::env::var_os("KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES") {
        let path = PathBuf::from(dir).join("deployment-enabled.conf");
        return std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read installer fixture {}: {e}", path.display()));
    }
    assert!(
        !in_ci(),
        "KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES is required in CI"
    );
    assert_eq!(USERS_CONF.matches(MARKER).count(), 1);
    USERS_CONF.replace(MARKER, "")
}

/// A static ELF that prints `kanade 1.0.0` for any argv and exits 0.
fn native_cli() -> Vec<u8> {
    const CODE: u64 = 176;
    const ADDR: u64 = 0x400000;
    #[cfg(target_arch = "x86_64")]
    let (machine, mut code) = (
        62u16,
        vec![
            0xb8u8, 1, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0x48, 0x8d, 0x35, 0x10, 0, 0, 0, 0xba, 13, 0, 0,
            0, 0x0f, 0x05, 0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05,
        ],
    );
    #[cfg(target_arch = "aarch64")]
    let (machine, mut code) = (
        183u16,
        [
            0xd2800020u32,
            0x100000e1,
            0xd28001a2,
            0xd2800808,
            0xd4000001,
            0xd2800000,
            0xd2800ba8,
            0xd4000001,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<u8>>(),
    );
    code.extend(format!("kanade {VERSION}\n").as_bytes());
    let mut data = vec![0u8; CODE as usize];
    data.extend(code);
    let size = data.len() as u64;
    let put = |data: &mut Vec<u8>, at: usize, bytes: &[u8]| {
        data[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut data, 0, b"\x7fELF\x02\x01\x01");
    put(&mut data, 16, &2u16.to_le_bytes());
    put(&mut data, 18, &machine.to_le_bytes());
    put(&mut data, 20, &1u32.to_le_bytes());
    put(&mut data, 24, &(ADDR + CODE).to_le_bytes());
    put(&mut data, 32, &64u64.to_le_bytes());
    put(&mut data, 52, &64u16.to_le_bytes());
    put(&mut data, 54, &56u16.to_le_bytes());
    put(&mut data, 56, &1u16.to_le_bytes());
    put(&mut data, 64, &1u32.to_le_bytes());
    put(&mut data, 68, &5u32.to_le_bytes());
    put(&mut data, 80, &ADDR.to_le_bytes());
    put(&mut data, 96, &size.to_le_bytes());
    put(&mut data, 104, &size.to_le_bytes());
    put(&mut data, 112, &4096u64.to_le_bytes());
    data
}

/// The release archive shape: one regular executable member, `kanade`.
fn archive(binary: &[u8]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o755);
    header.set_size(binary.len() as u64);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    tar.append_data(&mut header, "kanade", binary).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

struct Package {
    spec: DeployCliSpec,
    manifest: Vec<u8>,
    archive: Vec<u8>,
    binary: Vec<u8>,
    publisher: PublisherSigningKey,
}

fn package() -> Package {
    let identity = ArtifactIdentity::new(
        ArtifactRole::Cli,
        VERSION.parse().unwrap(),
        TargetOs::Linux,
        ARCH,
        DistroAbi::Musl,
        PackageFormat::TarGz,
    )
    .unwrap();
    let binary = native_cli();
    let archive = archive(&binary);
    let integrity = ArtifactIntegrity::of(&archive);
    let publisher = PublisherSigningKey::from_seed([7; 32]);
    let claims = ManifestClaims::new(
        identity.clone(),
        "com.kanade.cli".into(),
        "1.0".into(),
        vec![],
        integrity.clone(),
    )
    .unwrap();
    let manifest = sign_manifest(claims, &publisher).to_canonical_bytes();
    Package {
        spec: DeployCliSpec {
            package_object_key: identity.app_package_key().unwrap(),
            artifact_identity: identity,
            artifact_sha256: integrity.sha256,
            artifact_size_bytes: integrity.size_bytes,
            package_id: "com.kanade.cli".into(),
            manifest_sha256: ArtifactSha256::of(&manifest),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        },
        manifest,
        archive,
        binary,
        publisher,
    }
}

/// The Agent's local publisher trust: a pinned root and a current state
/// that names the package publisher.
fn provision_trust(store_dir: &Path, publisher: &PublisherSigningKey) {
    let root = PublisherSigningKey::from_seed([8; 32]);
    let store = PublisherTrustStore::open_system(store_dir);
    store
        .provision_root(&TrustRoot::from_signing_key(&root).to_root_json())
        .unwrap();
    let now = Utc::now().timestamp() as u64;
    let claims = TrustStateClaims::new(
        "typed-e2e".into(),
        1,
        now - 60,
        now + 86_400,
        vec![PublisherEntry::new(publisher.trusted_key(), now - 60, now + 86_400).unwrap()],
        vec![],
    )
    .unwrap();
    store.apply(&sign_trust_state(&claims, &root)).unwrap();
}

/// One signed, self-contained typed command for this host, as the Backend
/// would build it: approved plan, job and approval inside the signed bytes.
fn signed_command(signer: &Signer, spec: &DeployCliSpec) -> (Vec<u8>, async_nats::HeaderMap) {
    let now = Utc::now();
    let operation = TypedOperation::DeployCli(spec.clone());
    let mut job: Manifest = serde_json::from_value(serde_json::json!({
        "id": "deploy-cli", "version": "1", "require_approval": true,
        "execute": {"kind": "typed_operation", "payload_version": 1, "timeout": "5m",
                    "run_as": "system", "operation": operation},
        "deploy_authorization": {"plan_id": "plan-e2e", "plan_digest": ArtifactSha256::of(b"")}
    }))
    .unwrap();
    let plan = PlanContent {
        record_version: PLAN_RECORD_VERSION,
        plan_id: "plan-e2e".into(),
        job_id: job.id.clone(),
        job_manifest_digest: job_manifest_digest(&job).unwrap(),
        role: operation.expected_role(),
        artifact: PlanArtifact {
            identity: spec.artifact_identity.clone(),
            integrity: ArtifactIntegrity {
                sha256: spec.artifact_sha256,
                size_bytes: spec.artifact_size_bytes,
            },
            manifest_sha256: spec.manifest_sha256,
        },
        operation,
        targets: vec![PC_ID.into()],
        not_before: now.timestamp() - 5,
        expires_at: now.timestamp() + 900,
        execution_policy: ExecutionPolicy::SingleUsePerTarget,
    };
    job.deploy_authorization.as_mut().unwrap().plan_digest = plan.digest();
    let evidence = DeployEvidence {
        job: serde_json::to_value(&job).unwrap(),
        approval: ApprovalFacts {
            approved_by: "e2e-operator".into(),
            revision: 2,
        },
        adoption: None,
        plan,
    };
    let command = TypedCommand::from_manifest(
        &job,
        TypedCommandRequest {
            request_id: "typed-e2e-request".into(),
            exec_id: Some("typed-e2e-exec".into()),
            deadline_at: Some(now + TimeDelta::minutes(10)),
            job_manifest_digest: evidence.plan.job_manifest_digest,
            expected: evidence.plan.artifact.expected(),
        },
    )
    .unwrap()
    .with_evidence(evidence)
    .unwrap();
    let (body, sig) =
        sign_typed_envelope(signer, PC_ID, now + TimeDelta::minutes(15), command, now).unwrap();
    let mut headers = async_nats::HeaderMap::new();
    for (name, value) in [
        (kanade_shared::signing::SIG, sig.sig_b64),
        (kanade_shared::signing::SIG_KID, sig.kid),
        (kanade_shared::signing::SIG_ALG, sig.alg),
        (kanade_shared::signing::SIG_AT, sig.at_ms),
    ] {
        headers.insert(name, value.unwrap().as_str());
    }
    (body, headers)
}

/// A disposable broker with the installer-rendered users configuration and
/// the delivery store, plus the Agent's local state. Agents are spawned
/// from it, so a test can stop one and start another on the same state.
struct Rig {
    broker: Broker,
    backend: RoleClient,
    pkg: Package,
    dir: TempDir,
    signer: Signer,
    root: PathBuf,
    config: PathBuf,
    keyring: PathBuf,
}

impl Rig {
    /// `None`: skipped, outside CI, for want of a `nats-server`.
    async fn start() -> Option<Self> {
        use kanade_shared::deployment_artifacts::{BUCKET, RECORD};

        if !common::nats_server_in_path() {
            assert!(!in_ci(), "nats-server is required in CI");
            eprintln!("skipping: nats-server not in PATH");
            return None;
        }
        let broker = Broker::start_with_users_conf(Auth::Users, &users_conf()).await;
        assert_eq!(broker.monitor("/varz").await["version"], "2.14.3");
        let backend = RoleClient::open_with(&broker.url(), Role::Backend, None, false).await;
        kanade_shared::bootstrap::ensure_jetstream_resources(&backend.js)
            .await
            .unwrap();

        // The delivery store exactly as the opt-in Backend worker lays it out.
        let pkg = package();
        let store = backend
            .js
            .create_object_store(async_nats::jetstream::object_store::Config {
                bucket: BUCKET.into(),
                storage: jetstream::stream::StorageType::File,
                ..Default::default()
            })
            .await
            .unwrap();
        let record = serde_json::json!({
            "identity": pkg.spec.artifact_identity,
            "integrity": {"sha256": pkg.spec.artifact_sha256, "size_bytes": pkg.spec.artifact_size_bytes},
            "signed": {
                "manifest": std::str::from_utf8(&pkg.manifest).unwrap(),
                "manifest_sha256": pkg.spec.manifest_sha256,
                "publisher_key_id": kanade_shared::package_manifest::claimed_key_id(&pkg.manifest).unwrap(),
                "publisher_key": String::from_utf8(pkg.publisher.trusted_key().to_trust_json()).unwrap(),
            }
        });
        let mut meta = object_store::ObjectMetadata {
            name: pkg.spec.package_object_key.clone(),
            ..Default::default()
        };
        meta.metadata.insert(RECORD.into(), record.to_string());
        store.put(meta, &mut &pkg.archive[..]).await.unwrap();

        // The Agent's local state: publisher trust, command keyring, install root.
        let dir = TempDir::new().unwrap();
        let trust_dir = dir.path().join("trust");
        provision_trust(&trust_dir, &pkg.publisher);
        let signer = Signer::new(generate_keypair().unwrap(), "backend-e2e");
        let keyring = dir.path().join("command-keys.json");
        std::fs::write(
            &keyring,
            serde_json::json!([{"kid": signer.kid(), "public_key": encode_public(&signer.verifying_key())}])
                .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o600)).unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let config = dir.path().join("agent.toml");
        std::fs::write(
            &config,
            format!(
                "[agent]\nid = '{PC_ID}'\nnats_url = '{}'\n\
                 [log]\npath = {:?}\nlevel = 'info'\nkeep_days = 0\n\
                 [publisher_trust_sync]\nenabled = false\nstore_dir = {:?}\n\
                 [typed_deploy]\nenabled = true\n",
                broker.url(),
                dir.path().join("agent.log"),
                trust_dir,
            ),
        )
        .unwrap();
        Some(Self {
            broker,
            backend,
            pkg,
            dir,
            signer,
            root,
            config,
            keyring,
        })
    }

    /// A real Agent process on this rig's state, once its gate is installed.
    async fn agent(&self, prefix: &'static str) -> Proc {
        let agent = self.spawn_agent(prefix);
        self.wait_enabled(&agent).await;
        agent
    }

    fn spawn_agent(&self, prefix: &'static str) -> Proc {
        let mut cmd = Command::new(agent_exe());
        cmd.arg("--config")
            .arg(&self.config)
            .env("KANADE_AGENT_DATA_DIR", self.dir.path().join("data"))
            .env("KANADE_KLP_SOCKET_PATH", self.dir.path().join("agent.sock"))
            .env("KANADE_TEST_TYPED_DEPLOY_ROOT", &self.root)
            .env("KANADE_TEST_COMMAND_KEYRING", &self.keyring)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1");
        creds_env(&mut cmd, Role::Agent, false);
        Proc::spawn(cmd, prefix)
    }

    async fn wait_enabled(&self, agent: &Proc) {
        wait_until(
            Waiter::new(
                &AGENT_FIRST_HEARTBEAT,
                "typed deployment enabled",
                self.watch(agent),
            ),
            || async {
                // Logged once the gate is installed, after the command
                // subscriptions and before any intake path runs.
                let log = agent.sentinel.tail();
                if log.contains("typed deployment enabled") {
                    Ok(())
                } else {
                    Err(log)
                }
            },
        )
        .await;
    }

    fn watch(&self, agent: &Proc) -> Vec<Sentinel> {
        vec![self.broker.sentinel.clone(), agent.sentinel.clone()]
    }

    async fn publish(&self, body: &[u8], headers: &async_nats::HeaderMap) {
        self.backend
            .client
            .publish_with_headers(
                kanade_shared::subject::commands_pc(PC_ID),
                headers.clone(),
                body.to_vec().into(),
            )
            .await
            .unwrap();
        self.backend.client.flush().await.unwrap();
    }

    /// Every result the broker durably holds for the command, in order.
    async fn stored_results(&self) -> Result<Vec<ExecResult>, String> {
        let mut stream = self
            .backend
            .js
            .get_stream(kanade_shared::kv::STREAM_RESULTS)
            .await
            .map_err(|e| format!("get RESULTS: {e}"))?;
        let state = stream
            .info()
            .await
            .map_err(|e| format!("RESULTS info: {e}"))?
            .state
            .clone();
        let subject = kanade_shared::subject::results("typed-e2e-request");
        let mut out = Vec::new();
        if state.messages == 0 {
            return Ok(out);
        }
        for seq in state.first_sequence..=state.last_sequence {
            let m = stream
                .get_raw_message(seq)
                .await
                .map_err(|e| format!("RESULTS seq {seq}: {e}"))?;
            if m.subject.as_str() == subject {
                out.push(serde_json::from_slice(&m.payload).map_err(|e| e.to_string())?);
            }
        }
        Ok(out)
    }
}

#[tokio::test]
#[ignore = "requires pinned nats-server 2.14.3 in PATH"]
async fn the_agent_installs_a_signed_cli_deployment_from_the_delivery_store() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let mut agent = rig.agent("[agent-typed]").await;

    let (body, headers) = signed_command(&rig.signer, &rig.pkg.spec);
    let mut results = rig
        .backend
        .client
        .subscribe(kanade_shared::subject::results("typed-e2e-request"))
        .await
        .unwrap();
    rig.backend.client.flush().await.unwrap();
    rig.publish(&body, &headers).await;

    // Accepted first, then the terminal result; only a verified install is 0.
    let mut w = Waiter::new(
        &OPERATION,
        "Accepted, then the terminal result",
        rig.watch(&agent),
    );
    let accepted: ExecResult =
        serde_json::from_slice(&next_message(&mut w, &mut results).await.payload).unwrap();
    assert_eq!(
        accepted.exit_code, EXIT_TYPED_ACCEPTED,
        "{}",
        accepted.stdout
    );
    assert_eq!(accepted.skipped, Some(true));
    let terminal: ExecResult =
        serde_json::from_slice(&next_message(&mut w, &mut results).await.payload).unwrap();
    w.done();
    let report: serde_json::Value = serde_json::from_str(&terminal.stdout).unwrap();
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(terminal.exit_code, 0);
    assert_eq!(report["version"], VERSION);
    assert_eq!(report["execution"], format!("kanade {VERSION}"));
    assert_eq!(terminal.exec_id.as_deref(), Some("typed-e2e-exec"));
    assert_ne!(terminal.result_id, accepted.result_id);
    let installed = rig.root.join("bin").join("kanade");
    assert_eq!(std::fs::read(&installed).unwrap(), rig.pkg.binary);
    assert_eq!(
        std::fs::metadata(&installed).unwrap().permissions().mode() & 0o7777,
        0o755
    );
    assert!(rig.root.join("deploy").join("cli.receipt.json").exists());

    // Redelivered: recognised by the ledger, never installed or reported again.
    let before = std::fs::metadata(&installed).unwrap().modified().unwrap();
    rig.publish(&body, &headers).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), results.next())
            .await
            .is_err(),
        "a redelivered typed command produced another result"
    );
    assert_eq!(
        std::fs::metadata(&installed).unwrap().modified().unwrap(),
        before
    );
    assert!(agent.alive());
    agent.stop().await;
}

#[tokio::test]
#[ignore = "requires pinned nats-server 2.14.3 in PATH"]
async fn a_broker_outage_and_an_agent_restart_neither_lose_nor_repeat_the_reports() {
    let Some(mut rig) = Rig::start().await else {
        return;
    };
    let mut first = rig.agent("[agent-typed]").await;
    let (body, headers) = signed_command(&rig.signer, &rig.pkg.spec);
    rig.publish(&body, &headers).await;
    // A publish is not a delivery: the broker may die before it reaches the
    // Agent or its command stream. Wait until the Agent has admitted the
    // deployment, so the outage below lands on a deployment that is running.
    wait_until(
        Waiter::new(&OPERATION, "typed deployment accepted", rig.watch(&first)),
        || async {
            let log = first.sentinel.tail();
            if log.contains("typed deployment accepted") {
                Ok(())
            } else {
                Err(log)
            }
        },
    )
    .await;

    // The broker goes away while the deployment is in flight, and the Agent
    // is killed and started again before it is back. Whatever stage the run
    // had reached, only the ledger, the result outbox and the retained
    // command carry it across.
    rig.broker.stop().await;
    first.stop().await;
    // Started while the broker is down: it retries its first connect.
    let mut second = rig.spawn_agent("[agent-typed-2]");
    rig.broker.restart(Auth::Users).await;
    rig.wait_enabled(&second).await;

    // Both reports reach the broker's RESULTS stream after the outage.
    let rig_ref = &rig;
    wait_until(
        Waiter::new(
            &OPERATION,
            "Accepted and the terminal result after the outage",
            rig.watch(&second),
        ),
        || async move {
            let stored = rig_ref.stored_results().await?;
            let accepted = stored.iter().any(|r| r.exit_code == EXIT_TYPED_ACCEPTED);
            let terminal = stored.iter().any(|r| r.exit_code != EXIT_TYPED_ACCEPTED);
            if accepted && terminal {
                Ok(())
            } else {
                Err(format!("{} result(s) stored so far", stored.len()))
            }
        },
    )
    .await;
    // Quiet for a while: nothing is reported again, by the restarted Agent's
    // recovery or by the command it replays from the stream.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let stored = rig.stored_results().await.unwrap();

    // Exactly one Accepted and one terminal result. The outbox publishes at
    // least once, so a copy lost in the outage may be published again, but
    // only as the same report under the same id.
    let mut ids: Vec<&str> = stored.iter().map(|r| r.result_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 2, "{stored:#?}");
    for id in &ids {
        let copies: Vec<_> = stored
            .iter()
            .filter(|r| r.result_id == *id)
            .map(|r| (r.exit_code, r.stdout.clone(), r.finished_at))
            .collect();
        assert!(copies.windows(2).all(|w| w[0] == w[1]), "{copies:#?}");
    }
    let accepted: Vec<_> = stored
        .iter()
        .filter(|r| r.exit_code == EXIT_TYPED_ACCEPTED)
        .collect();
    let terminal: Vec<_> = stored
        .iter()
        .filter(|r| r.exit_code != EXIT_TYPED_ACCEPTED)
        .collect();
    assert_ne!(accepted[0].result_id, terminal[0].result_id);
    let report: serde_json::Value = serde_json::from_str(&terminal[0].stdout).unwrap();
    // The outage decides how far the first run got, so the status may be
    // any terminal one; it is a success only if the CLI really is in place.
    assert_ne!(report["status"], "accepted", "{report}");
    let installed = rig.root.join("bin").join("kanade");
    if report["status"] == "installed_verified" {
        assert_eq!(terminal[0].exit_code, 0);
        assert_eq!(std::fs::read(&installed).unwrap(), rig.pkg.binary);
    } else {
        assert_ne!(terminal[0].exit_code, 0, "{report}");
    }
    assert!(second.alive());
    second.stop().await;
}
