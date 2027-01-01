//! #1725: a real Agent process receives one signed admin CLI deployment
//! through a disposable NATS 2.14.3 broker running the installer-rendered
//! users configuration, fetches the package from the deployment artifact
//! store through its own Agent connection and installs it into a disposable
//! root. This rig builds the command with the shared Manifest → Command
//! conversion and signer, without spawning the Backend.
//!
//! The package carries a native executable whose `--version` the real
//! installer probe executes: a static ELF built here (Linux only). The Agent
//! of the tests below is a debug build, the only kind that honours the
//! disposable root and keyring overrides. `typed_deploy_production` runs the
//! same rig against a release Agent in the fixed production roots, with two
//! unmodified official CLI releases instead ([`package_from`]).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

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
use kanade_shared::signing::{Signer, encode_public, encode_secret, generate_keypair};
use kanade_shared::typed_operation::{DeployCliSpec, TypedOperation};
#[cfg(target_os = "linux")]
use kanade_shared::wire::EXIT_TYPED_ACCEPTED;
use kanade_shared::wire::{TypedCommand, TypedCommandRequest, sign_typed_envelope};
use std::os::unix::fs::PermissionsExt;

pub(super) const PC_ID: &str = "typed-host";
pub(super) const VERSION: &str = "1.0.0";

#[cfg(target_os = "linux")]
const OS: TargetOs = TargetOs::Linux;
#[cfg(target_os = "linux")]
const ABI: DistroAbi = DistroAbi::Musl;
#[cfg(target_os = "macos")]
const OS: TargetOs = TargetOs::Macos;
#[cfg(target_os = "macos")]
const ABI: DistroAbi = DistroAbi::Darwin;

#[cfg(target_arch = "x86_64")]
const ARCH: TargetArch = TargetArch::X86_64;
#[cfg(target_arch = "aarch64")]
const ARCH: TargetArch = TargetArch::Aarch64;

/// The users configuration the installer renders with the deployment artifact
/// grant enabled. A local template may stand in only for a disposable-root
/// debug run outside CI.
pub(super) fn users_conf(placement: Placement) -> String {
    const MARKER: &str = "# DEPLOYMENT_ARTIFACTS: ";
    if let Some(dir) = std::env::var_os("KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES") {
        let path = PathBuf::from(dir).join("deployment-enabled.conf");
        return std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read installer fixture {}: {e}", path.display()));
    }
    assert!(
        placement == Placement::Disposable && !in_ci(),
        "KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES is required in CI and production-root tests"
    );
    assert_eq!(USERS_CONF.matches(MARKER).count(), 1);
    USERS_CONF.replace(MARKER, "")
}

/// A static ELF that prints `kanade <version>` for any argv and exits 0.
#[cfg(target_os = "linux")]
fn native_cli(version: &str) -> Vec<u8> {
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
    // The code writes exactly 13 bytes, so the version is five characters.
    let line = format!("kanade {version}\n");
    assert_eq!(line.len(), 13, "{line:?} does not fit the fixture's line");
    code.extend(line.as_bytes());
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
#[cfg(target_os = "linux")]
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

pub(super) struct Package {
    pub(super) spec: DeployCliSpec,
    pub(super) manifest: Vec<u8>,
    archive: Vec<u8>,
    pub(super) binary: Vec<u8>,
    pub(super) publisher: PublisherSigningKey,
}

#[cfg(target_os = "linux")]
fn package() -> Package {
    package_of(VERSION)
}

#[cfg(target_os = "linux")]
fn package_of(version: &str) -> Package {
    let binary = native_cli(version);
    package_from(version, archive(&binary), binary)
}

/// A package of `archive` (whose single `kanade` member is `binary`) at
/// `version`, signed by the test publisher the rig trusts.
pub(super) fn package_from(version: &str, archive: Vec<u8>, binary: Vec<u8>) -> Package {
    let identity = ArtifactIdentity::new(
        ArtifactRole::Cli,
        version.parse().unwrap(),
        OS,
        ARCH,
        ABI,
        PackageFormat::TarGz,
    )
    .unwrap();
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
pub(super) fn provision_trust(store_dir: &Path, publisher: &PublisherSigningKey) {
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
    signed_command_for(signer, spec, "e2e")
}

/// Create the digest-bound job and plan shared by the local command and API
/// fixtures. The Backend independently checks the bindings at registration.
pub(super) fn cli_plan(
    spec: &DeployCliSpec,
    plan_id: &str,
    target: &str,
    now: i64,
) -> (Manifest, PlanContent) {
    let operation = TypedOperation::DeployCli(spec.clone());
    let mut job: Manifest = serde_json::from_value(serde_json::json!({
        "id": "deploy-cli", "version": "1", "require_approval": true,
        "execute": {"kind": "typed_operation", "payload_version": 1, "timeout": "5m",
                    "run_as": "system", "operation": operation},
        "deploy_authorization": {"plan_id": plan_id, "plan_digest": ArtifactSha256::of(b"")}
    }))
    .unwrap();
    let plan = PlanContent {
        record_version: PLAN_RECORD_VERSION,
        plan_id: plan_id.into(),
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
        targets: vec![target.into()],
        not_before: now - 5,
        expires_at: now + 900,
        execution_policy: ExecutionPolicy::SingleUsePerTarget,
    };
    job.deploy_authorization.as_mut().unwrap().plan_digest = plan.digest();
    (job, plan)
}

/// As [`signed_command`], with its plan, request and exec ids made from `tag`.
pub(super) fn signed_command_for(
    signer: &Signer,
    spec: &DeployCliSpec,
    tag: &str,
) -> (Vec<u8>, async_nats::HeaderMap) {
    let now = Utc::now();
    let (job, plan) = cli_plan(spec, &format!("plan-{tag}"), PC_ID, now.timestamp());
    let evidence = DeployEvidence {
        job: serde_json::to_value(&job).unwrap(),
        approval: ApprovalFacts {
            approved_by: "e2e-operator".into(),
            revision: 2,
        },
        adoption: None,
        result_key: None,
        plan,
    };
    let command = TypedCommand::from_manifest(
        &job,
        TypedCommandRequest {
            request_id: format!("typed-{tag}-request"),
            exec_id: Some(format!("typed-{tag}-exec")),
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
pub(super) struct Rig {
    pub(super) broker: Broker,
    pub(super) backend: RoleClient,
    pub(super) pkg: Package,
    dir: TempDir,
    /// The Agent's `KANADE_AGENT_DATA_DIR`, and for a production rig the
    /// directory that holds it.
    data_dir: PathBuf,
    _data: Option<TempDir>,
    pub(super) signer: Signer,
    root: PathBuf,
    config: PathBuf,
    keyring: PathBuf,
    placement: Placement,
}

/// The keyring a production rig wrote at its fixed place goes with the rig,
/// including when a test fails.
impl Drop for Rig {
    fn drop(&mut self) {
        if self.placement == Placement::Production {
            let _ = std::fs::remove_file(&self.keyring);
        }
    }
}

/// Where the Agent of a rig installs and which keyring it trusts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    /// A debug Agent, a disposable root and a keyring in the rig's directory.
    Disposable,
    /// A release Agent as root: the fixed production roots, and the keyring at
    /// its fixed place. No test override is set.
    Production,
}

/// The fixed command keyring path a release Agent reads.
pub(super) const PRODUCTION_KEYRING: &str = "/etc/kanade/command-keys.json";

/// Where a production rig keeps its own state (trust store, config, log).
/// The publisher trust store refuses an ancestor that is neither root's nor
/// sticky, and a root process started through `sudo -E` on macOS inherits the
/// runner account's `TMPDIR` under `/var/folders`, which is the runner's own.
/// The system scratch directory is root's and sticky on both platforms;
/// macOS names it without the `/tmp` link, which the store also refuses.
#[cfg(target_os = "macos")]
pub(super) const PRODUCTION_SCRATCH: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
pub(super) const PRODUCTION_SCRATCH: &str = "/tmp";

/// A production Agent's data dir parent. A real macOS install names
/// `/var/lib/kanade-agent`, below the `/var -> private/var` link, and the
/// Agent must reach its own staging directory through that link; so the
/// macOS data dir is named through `/var`, never by its real path.
#[cfg(target_os = "macos")]
const PRODUCTION_DATA_PARENT: &str = "/var/tmp";
#[cfg(not(target_os = "macos"))]
const PRODUCTION_DATA_PARENT: &str = PRODUCTION_SCRATCH;

/// A directory to hold production Agent data dirs, named as a real install
/// names its data dir.
pub(super) fn production_data_parent() -> TempDir {
    let dir = TempDir::new_in(PRODUCTION_DATA_PARENT).unwrap();
    if cfg!(target_os = "macos") {
        let real = std::fs::canonicalize(dir.path()).unwrap();
        assert!(
            dir.path().starts_with("/var/") && real != dir.path(),
            "{} must be reached through the /var link (real path {})",
            dir.path().display(),
            real.display()
        );
    }
    dir
}

/// Write a disposable Agent's telemetry seed and return the corresponding
/// public key for provisioning on the Backend.
pub(super) fn provision_telemetry_identity(path: &Path) -> String {
    use std::os::unix::fs::OpenOptionsExt;

    let key = generate_keypair().unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    std::io::Write::write_all(&mut file, encode_secret(&key).as_bytes()).unwrap();
    encode_public(&key.verifying_key())
}

/// Store `pkg` in the delivery store exactly as the opt-in Backend worker lays
/// it out.
async fn put_package(store: &object_store::ObjectStore, pkg: &Package) {
    use kanade_shared::deployment_artifacts::RECORD;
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
}

impl Rig {
    /// `None`: skipped, outside CI, for want of a `nats-server`.
    #[cfg(target_os = "linux")]
    async fn start() -> Option<Self> {
        Self::start_with(Placement::Disposable, package()).await
    }

    /// Another package in the delivery store, signed by the trusted publisher.
    pub(super) async fn put(&self, pkg: &Package) {
        use kanade_shared::deployment_artifacts::BUCKET;
        let store = self.backend.js.get_object_store(BUCKET).await.unwrap();
        put_package(&store, pkg).await;
    }

    /// A rig whose delivery store holds `pkg`. `None`: skipped, outside CI,
    /// for want of a `nats-server`.
    pub(super) async fn start_with(placement: Placement, pkg: Package) -> Option<Self> {
        use kanade_shared::deployment_artifacts::BUCKET;

        if !common::nats_server_in_path() {
            assert!(!in_ci(), "nats-server is required in CI");
            eprintln!("skipping: nats-server not in PATH");
            return None;
        }
        let broker = Broker::start_with_users_conf(Auth::Users, &users_conf(placement)).await;
        assert_eq!(broker.monitor("/varz").await["version"], "2.14.3");
        let backend = RoleClient::open_with(&broker.url(), Role::Backend, None, false).await;
        kanade_shared::bootstrap::ensure_jetstream_resources(&backend.js)
            .await
            .unwrap();

        // The delivery store exactly as the opt-in Backend worker lays it out.
        let store = backend
            .js
            .create_object_store(async_nats::jetstream::object_store::Config {
                bucket: BUCKET.into(),
                storage: jetstream::stream::StorageType::File,
                ..Default::default()
            })
            .await
            .unwrap();
        put_package(&store, &pkg).await;

        // The Agent's local state: publisher trust, command keyring, install root.
        let dir = match placement {
            Placement::Disposable => TempDir::new(),
            Placement::Production => TempDir::new_in(PRODUCTION_SCRATCH),
        }
        .unwrap();
        let trust_dir = dir.path().join("trust");
        provision_trust(&trust_dir, &pkg.publisher);
        if placement == Placement::Production {
            provision_telemetry_identity(&dir.path().join("telemetry.key"));
        }
        let signer = Signer::new(generate_keypair().unwrap(), "backend-e2e");
        let keyring = match placement {
            Placement::Disposable => dir.path().join("command-keys.json"),
            Placement::Production => PathBuf::from(PRODUCTION_KEYRING),
        };
        if placement == Placement::Production {
            // A disposable host has none; an existing one is not ours to replace.
            assert!(
                !keyring.exists(),
                "{PRODUCTION_KEYRING} exists: this is not a disposable host"
            );
            std::fs::create_dir_all(keyring.parent().unwrap()).unwrap();
        }
        std::fs::write(
            &keyring,
            serde_json::json!([{"kid": signer.kid(), "public_key": encode_public(&signer.verifying_key())}])
                .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&keyring, std::fs::Permissions::from_mode(0o600)).unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let (data_dir, data) = match placement {
            Placement::Disposable => (dir.path().join("data"), None),
            Placement::Production => {
                let parent = production_data_parent();
                (parent.path().join("data"), Some(parent))
            }
        };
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
            data_dir,
            _data: data,
            signer,
            root,
            config,
            keyring,
            placement,
        })
    }

    /// A real Agent process on this rig's state, once its gate is installed.
    pub(super) async fn agent(&self, prefix: &'static str) -> Proc {
        let agent = self.spawn_agent(prefix);
        self.wait_enabled(&agent).await;
        agent
    }

    pub(super) fn spawn_agent(&self, prefix: &'static str) -> Proc {
        self.spawn_agent_held(prefix, None)
    }

    /// With `hold`, a debug Agent keeps its terminal outcome back until that
    /// path exists (`KANADE_TEST_TYPED_DEPLOY_HOLD`).
    fn spawn_agent_held(&self, prefix: &'static str, hold: Option<&Path>) -> Proc {
        let mut cmd = Command::new(agent_exe());
        if let Some(hold) = hold {
            cmd.env("KANADE_TEST_TYPED_DEPLOY_HOLD", hold);
        }
        cmd.arg("--config")
            .arg(&self.config)
            .env("KANADE_AGENT_DATA_DIR", &self.data_dir)
            .env("KANADE_KLP_SOCKET_PATH", self.dir.path().join("agent.sock"));
        if self.placement == Placement::Disposable {
            cmd.env("KANADE_TEST_TYPED_DEPLOY_ROOT", &self.root)
                .env("KANADE_TEST_COMMAND_KEYRING", &self.keyring);
        } else {
            cmd.env(
                "KANADE_TYPED_DEPLOY_IDENTITY",
                self.dir.path().join("telemetry.key"),
            );
        }
        cmd.env("RUST_LOG", "info").env("NO_COLOR", "1");
        creds_env(&mut cmd, Role::Agent, false);
        Proc::spawn(cmd, prefix)
    }

    pub(super) async fn wait_enabled(&self, agent: &Proc) {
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

    pub(super) fn watch(&self, agent: &Proc) -> Vec<Sentinel> {
        vec![self.broker.sentinel.clone(), agent.sentinel.clone()]
    }

    pub(super) async fn publish(&self, body: &[u8], headers: &async_nats::HeaderMap) {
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
        self.stored_results_of("e2e").await
    }

    /// As [`Rig::stored_results`], for the command made from `tag`.
    pub(super) async fn stored_results_of(&self, tag: &str) -> Result<Vec<ExecResult>, String> {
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
        let subject = kanade_shared::subject::results(&format!("typed-{tag}-request"));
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires pinned nats-server 2.14.3 in PATH"]
async fn a_broker_outage_and_an_agent_restart_neither_lose_nor_repeat_the_reports() {
    use std::os::unix::fs::MetadataExt;
    let Some(mut rig) = Rig::start().await else {
        return;
    };
    // The terminal outcome is held back until the broker is down, so it can
    // only have been delivered after the outage.
    let hold = rig.dir.path().join("release-terminal");
    let mut first = rig.spawn_agent_held("[agent-typed]", Some(&hold));
    rig.wait_enabled(&first).await;
    let (body, headers) = signed_command(&rig.signer, &rig.pkg.spec);
    rig.publish(&body, &headers).await;
    // A publish is not a delivery, and admission is not the end of the
    // broker's part: the package is fetched from the delivery store after it.
    // Wait until the worker is at the hold point, with the install done and
    // only its terminal outcome left, before taking the broker away.
    wait_until(
        Waiter::new(
            &OPERATION,
            "typed deployment outcome held",
            rig.watch(&first),
        ),
        || async {
            let log = first.sentinel.tail();
            if log.contains("typed deployment outcome held") {
                Ok(())
            } else {
                Err(log)
            }
        },
    )
    .await;
    let installed = rig.root.join("bin").join("kanade");
    let receipt = rig.root.join("deploy").join("cli.receipt.json");
    let installation = || {
        let meta = std::fs::metadata(&installed).unwrap();
        (
            meta.ino(),
            meta.modified().unwrap(),
            std::fs::read(&receipt).unwrap(),
        )
    };
    let first_installation = installation();

    // Accepted is delivered; the terminal result does not exist yet.
    let rig_ref = &rig;
    wait_until(
        Waiter::new(&OPERATION, "Accepted delivered", rig.watch(&first)),
        || async move {
            let stored = rig_ref.stored_results().await?;
            if stored.iter().any(|r| r.exit_code == EXIT_TYPED_ACCEPTED) {
                Ok(())
            } else {
                Err(format!("{} result(s) stored so far", stored.len()))
            }
        },
    )
    .await;

    // The broker goes away with the terminal result undelivered (the last
    // look at the stream is the moment before), then the outcome is released:
    // it can reach only the ledger and the result outbox.
    let before = rig.stored_results().await.unwrap();
    rig.broker.stop().await;
    assert!(
        before.iter().all(|r| r.exit_code == EXIT_TYPED_ACCEPTED),
        "the terminal result was delivered before the outage: {before:#?}"
    );
    std::fs::write(&hold, b"").unwrap();
    wait_until(
        Waiter::new(
            &OPERATION,
            "terminal outcome durable during the outage",
            vec![first.sentinel.clone()],
        ),
        || async {
            let log = first.sentinel.tail();
            if log.contains("typed deployment finished") {
                Ok(())
            } else {
                Err(log)
            }
        },
    )
    .await;

    // The Agent is killed and started again before the broker is back.
    // Only the ledger, the result outbox and the retained command carry the
    // outcome across.
    first.stop().await;
    // Started while the broker is down: it retries its first connect.
    let mut second = rig.spawn_agent("[agent-typed-2]");
    rig.broker.restart(Auth::Users).await;
    rig.wait_enabled(&second).await;

    // The terminal result reaches the broker's RESULTS stream after it.
    let rig_ref = &rig;
    wait_until(
        Waiter::new(
            &OPERATION,
            "the terminal result after the outage",
            rig.watch(&second),
        ),
        || async move {
            let stored = rig_ref.stored_results().await?;
            if stored.iter().any(|r| r.exit_code != EXIT_TYPED_ACCEPTED) {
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

    // Results are delivered at least once, so copies may repeat; what must
    // not is a second report: one Accepted and one terminal result by
    // result id, every copy of each the same.
    let distinct = |accepted: bool| {
        let mut ids: Vec<&ExecResult> = stored
            .iter()
            .filter(|r| (r.exit_code == EXIT_TYPED_ACCEPTED) == accepted)
            .collect();
        assert!(
            ids.iter()
                .all(|r| r.result_id == ids[0].result_id && r.stdout == ids[0].stdout),
            "{stored:#?}"
        );
        ids.dedup_by(|a, b| a.result_id == b.result_id);
        ids
    };
    let (accepted, terminal) = (distinct(true), distinct(false));
    assert_eq!((accepted.len(), terminal.len()), (1, 1), "{stored:#?}");
    assert_ne!(accepted[0].result_id, terminal[0].result_id);
    let report: serde_json::Value = serde_json::from_str(&terminal[0].stdout).unwrap();
    // The install finished while the terminal outcome was held back.
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(terminal[0].exit_code, 0);
    // Exactly one installation: neither the restarted Agent's recovery nor
    // the replayed command installed again.
    assert_eq!(std::fs::read(&installed).unwrap(), rig.pkg.binary);
    assert_eq!(installation(), first_installation);
    assert!(second.alive());
    second.stop().await;
}
