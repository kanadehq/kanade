use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kanade_shared::artifact::{ArtifactIdentity, ArtifactSha256};
use kanade_shared::deploy_plan::*;
use kanade_shared::manifest::Manifest;
use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
use kanade_shared::publisher_trust::{
    PublisherEntry, TrustRoot, TrustStateClaims, sign_trust_state,
};
use kanade_shared::typed_operation::DeployCliSpec;
use kanade_shared::wire::{
    DeployCapabilities, DeployHandler, OPERATION_DEPLOY_CLI, PROTOCOL_V2, TYPED_DEPLOY_CONTRACT_V1,
};

use super::super::model::ResultStatus;
use super::archive::test_support::{amd64, amd64_code, zip};
use super::fs::failed_write_for_test;
use super::transaction::{EXE, JOURNAL, MAX_RETIRED_BINARIES, Phase, RECEIPT};
use super::*;

mod acceptance;

const NOW: u64 = 1_800_000_000;
const PC: &str = "windows-pc";

#[derive(Default)]
struct Clock(AtomicU64);
impl WallClock for Clock {
    fn unix_now(&self) -> u64 {
        NOW + self.0.load(Ordering::Relaxed)
    }
    fn monotonic(&self) -> Duration {
        Duration::from_secs(self.0.load(Ordering::Relaxed))
    }
}

struct MarkerProbe;
impl VersionProbe for MarkerProbe {
    fn version_line(&self, path: &Path) -> Result<String, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        let version = text
            .rsplit_once("VERSION=")
            .ok_or("missing version marker")?
            .1;
        Ok(format!("kanade {version}"))
    }
}

struct Fixture {
    installer: Installer,
    clock: Arc<Clock>,
    root: PublisherSigningKey,
    publisher: PublisherSigningKey,
    trust_set: &'static str,
    temp: tempfile::TempDir,
}

type Snapshot = (Option<(FileId, Vec<u8>)>, Option<(FileId, Vec<u8>)>);

impl Fixture {
    fn open(path: &Path, clock: Arc<Clock>) -> Installer {
        Self::open_layout(Layout::isolated(path).unwrap(), clock)
    }

    fn open_layout(layout: Layout, clock: Arc<Clock>) -> Installer {
        Self::open_with_probe(layout, clock, Box::new(MarkerProbe), "10.0.26300".into())
    }

    fn open_with_probe(
        layout: Layout,
        clock: Arc<Clock>,
        probe: Box<dyn VersionProbe>,
        os_version: String,
    ) -> Installer {
        Installer::open(
            layout,
            PC.into(),
            HostInfo {
                os_version,
                capabilities: vec![],
            },
            clock,
            probe,
        )
        .unwrap()
    }

    fn new() -> Self {
        Self::with_probe(
            tempfile::tempdir().unwrap(),
            Box::new(MarkerProbe),
            "10.0.26300".into(),
            "windows-fleet",
            [1; 32],
            [2; 32],
        )
    }

    fn with_probe(
        temp: tempfile::TempDir,
        probe: Box<dyn VersionProbe>,
        os_version: String,
        trust_set: &'static str,
        root_seed: [u8; 32],
        publisher_seed: [u8; 32],
    ) -> Self {
        let clock = Arc::new(Clock::default());
        let installer = Self::open_with_probe(
            Layout::isolated(temp.path()).unwrap(),
            clock.clone(),
            probe,
            os_version,
        );
        let root = PublisherSigningKey::from_seed(root_seed);
        let publisher = PublisherSigningKey::from_seed(publisher_seed);
        installer
            .pin_root(&TrustRoot::from_signing_key(&root).to_root_json())
            .unwrap();
        let this = Self {
            temp,
            installer,
            clock,
            root,
            publisher,
            trust_set,
        };
        this.installer
            .apply_trust(&this.signed_state(1, false, NOW + 7200))
            .unwrap();
        this
    }

    fn signed_state(&self, seq: u64, revoked: bool, expiry: u64) -> Vec<u8> {
        let (publishers, revoked) = if revoked {
            (
                vec![],
                vec![self.publisher.trusted_key().key_id().as_str().into()],
            )
        } else {
            (
                vec![PublisherEntry::new(self.publisher.trusted_key(), NOW - 60, expiry).unwrap()],
                vec![],
            )
        };
        let claims =
            TrustStateClaims::new(self.trust_set.into(), seq, NOW, expiry, publishers, revoked)
                .unwrap();
        sign_trust_state(&claims, &self.root)
    }

    fn reopen(&self) -> Installer {
        Self::open(self.temp.path(), self.clock.clone())
    }

    fn snapshot(&self) -> Snapshot {
        snapshot(&self.installer)
    }

    fn pkg(&self, version: &str) -> Pkg {
        Pkg::new(
            self,
            version,
            zip(&amd64(format!("VERSION={version}").as_bytes())),
        )
    }
}

fn snapshot(installer: &Installer) -> Snapshot {
    (
        installer.layout.install.read(EXE, 160 << 20).unwrap(),
        installer.layout.state.read(RECEIPT, 64 << 10).unwrap(),
    )
}

struct Pkg {
    artifact: Vec<u8>,
    manifest: Vec<u8>,
    op: TypedOperation,
}

impl Pkg {
    fn new(fx: &Fixture, version: &str, artifact: Vec<u8>) -> Self {
        let id = ArtifactIdentity::new(
            ArtifactRole::Cli,
            version.parse().unwrap(),
            TargetOs::Windows,
            TargetArch::X86_64,
            DistroAbi::Msvc,
            PackageFormat::Zip,
        )
        .unwrap();
        let integrity = ArtifactIntegrity::of(&artifact);
        let manifest = manifest(&fx.publisher, &id, &integrity, "10.0");
        let op = TypedOperation::DeployCli(DeployCliSpec {
            package_object_key: id.app_package_key().unwrap(),
            artifact_identity: id,
            artifact_sha256: integrity.sha256,
            artifact_size_bytes: integrity.size_bytes,
            package_id: "com.kanade.cli".into(),
            manifest_sha256: ArtifactSha256::of(&manifest),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        });
        Self {
            artifact,
            manifest,
            op,
        }
    }

    fn request<'a>(&'a self, exec: &'a ExecContext) -> Request<'a> {
        Request {
            operation: &self.op,
            manifest: &self.manifest,
            artifact: &self.artifact,
            exec,
        }
    }

    fn approval(&self, pc: &str, expiry: u64, plan_id: &str) -> Result<Approval, InstallError> {
        let mut job: Manifest = serde_json::from_value(serde_json::json!({
            "id":"windows-cli", "version":"1.0.0", "require_approval":true,
            "execute":{"kind":"typed_operation","payload_version":1,"timeout":"1m","run_as":"system","operation":self.op},
            "deploy_authorization":{"plan_id":plan_id,"plan_digest":String::from(ArtifactSha256::of(b"placeholder"))}
        })).unwrap();
        let content = PlanContent {
            record_version: PLAN_RECORD_VERSION,
            plan_id: plan_id.into(),
            job_id: job.id.clone(),
            job_manifest_digest: job_manifest_digest(&job).unwrap(),
            role: ArtifactRole::Cli,
            operation: self.op.clone(),
            artifact: PlanArtifact {
                identity: self.op.artifact_identity().clone(),
                integrity: ArtifactIntegrity::of(&self.artifact),
                manifest_sha256: *self.op.manifest_sha256(),
            },
            targets: vec![pc.into()],
            not_before: NOW as i64 - 1,
            expires_at: expiry as i64,
            execution_policy: ExecutionPolicy::SingleUsePerTarget,
        };
        let digest = content.digest();
        job.deploy_authorization.as_mut().unwrap().plan_digest = digest;
        let plan = PlanRecord {
            content,
            stored_digest: digest,
            state: PlanState::Approved,
            approved_by: Some("operator".into()),
            revoked_by: None,
            applied_targets: vec![],
        };
        let facts = TargetFacts {
            pc_id: pc.into(),
            registered: true,
            current_agent_version: Some("1.0.0".into()),
            current_os_family: Some("windows".into()),
            current_agent_arch: Some("x86_64".into()),
            evidence: CapabilityEvidence {
                capabilities: Some(DeployCapabilities::from_handlers(&[DeployHandler::new(
                    TYPED_DEPLOY_CONTRACT_V1,
                    OPERATION_DEPLOY_CLI,
                    TargetOs::Windows,
                    TargetArch::X86_64,
                )])),
                agent_version: Some("1.0.0".into()),
                protocols: Some(vec![PROTOCOL_V2.into()]),
                keys: Some(vec!["signer".into()]),
                os_family: Some("windows".into()),
                agent_arch: Some("x86_64".into()),
                reported_at_ms: Some(NOW as i64 * 1000),
                received_at: Some(NOW as i64),
            },
        };
        Approval::new(
            &GateInput {
                manifest: &job,
                plan: Some(&plan),
                actor: &DispatchActor::Operator(Principal {
                    subject: "operator".into(),
                    operator: true,
                    exec_feature: true,
                }),
                scope: &RequestedScope {
                    pcs: vec![pc.into()],
                    ..Default::default()
                },
                targets: &[facts],
                signer: Some("signer"),
                now: NOW as i64,
            },
            pc,
            None,
        )
    }

    fn apply(&self, installer: &Installer) -> ResultRecord {
        installer.apply(&self.request(&exec()), || {
            self.approval(PC, NOW + 60, "plan")
        })
    }
}

fn manifest(
    key: &PublisherSigningKey,
    id: &ArtifactIdentity,
    integrity: &ArtifactIntegrity,
    os_version: &str,
) -> Vec<u8> {
    let claims = ManifestClaims::new(
        id.clone(),
        "com.kanade.cli".into(),
        os_version.into(),
        vec![],
        integrity.clone(),
    )
    .unwrap();
    sign_manifest(claims, key).to_canonical_bytes()
}

fn exec() -> ExecContext {
    ExecContext {
        job_id: "windows-cli".into(),
        exec_id: "exec".into(),
    }
}

fn assert_code(result: ResultRecord, code: &str) {
    assert_eq!(result.code, code, "{result:?}");
}

#[test]
fn fresh_update_verified_no_op_and_immutable_receipt() {
    let f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    let installed = one.apply(&f.installer);
    assert_eq!(
        installed.status,
        ResultStatus::InstalledVerified,
        "{installed:?}"
    );
    assert_eq!(installed.version.as_deref(), Some("1.0.0"));
    assert!(
        serde_json::to_value(installed)
            .unwrap()
            .get("staging_cleanup")
            .is_none()
    );
    let before = f.snapshot();
    assert_code(one.apply(&f.reopen()), "no_op");
    assert_eq!(f.snapshot(), before);
    assert_code(two.apply(&f.installer), "updated");
    let after = f.snapshot();
    assert_ne!(after.0.as_ref().unwrap().0, before.0.unwrap().0);
    let receipt: serde_json::Value = serde_json::from_slice(&after.1.as_ref().unwrap().1).unwrap();
    let digest = two
        .approval(PC, NOW + 60, "plan")
        .unwrap()
        .plan_digest()
        .to_owned();
    assert_eq!(receipt["body"]["plan_digest"], String::from(digest));
    let (_, journal) = f
        .installer
        .layout
        .state
        .read(JOURNAL, 64 << 10)
        .unwrap()
        .unwrap();
    let journal: serde_json::Value = serde_json::from_slice(&journal).unwrap();
    assert_eq!(journal["body"]["new"]["plan_digest"], String::from(digest));
    assert_code(two.apply(&f.reopen()), "no_op");
    assert_eq!(f.snapshot(), after);
}

#[test]
fn refuses_unmanaged_or_drifted_executable_without_adopting() {
    let f = Fixture::new();
    let one = f.pkg("1.0.0");
    let dir = &f.installer.layout.install;
    let id = dir
        .write_new(EXE, b"existing script-managed binary")
        .unwrap();
    let before = f.snapshot();
    assert_code(one.apply(&f.installer), "foreign_path");
    assert_eq!(f.snapshot(), before);
    dir.remove(EXE, id).unwrap();
    assert_code(one.apply(&f.installer), "installed");
    let (id, original) = dir.read(EXE, 160 << 20).unwrap().unwrap();
    dir.rename(EXE, id, dir, "external.exe", None).unwrap();
    dir.write_new(EXE, &original).unwrap();
    assert_code(one.apply(&f.installer), "recovery_required");
    assert_eq!(
        dir.read("external.exe", 160 << 20).unwrap().unwrap().1,
        original
    );
}

#[test]
fn rejects_wrong_job_target_plan_and_expired_approval() {
    let f = Fixture::new();
    let pkg = f.pkg("1.0.0");
    let wrong_job = ExecContext {
        job_id: "other-job".into(),
        exec_id: "exec".into(),
    };
    let request = pkg.request(&wrong_job);
    assert_code(
        f.installer
            .apply(&request, || pkg.approval(PC, NOW + 60, "plan")),
        "approval_refused",
    );
    let exec = exec();
    let request = pkg.request(&exec);
    assert_code(
        f.installer
            .apply(&request, || pkg.approval("other-pc", NOW + 60, "plan")),
        "approval_refused",
    );
    let other = f.pkg("2.0.0");
    assert_code(
        f.installer
            .apply(&request, || other.approval(PC, NOW + 60, "plan")),
        "approval_refused",
    );
    let calls = std::cell::Cell::new(0);
    assert_code(
        f.installer.apply(&request, || {
            let n = calls.replace(calls.get() + 1);
            pkg.approval(PC, NOW + 60, if n == 0 { "plan" } else { "different-plan" })
        }),
        "approval_refused",
    );
    f.clock.0.store(60, Ordering::Relaxed);
    assert_code(pkg.apply(&f.installer), "approval_refused");
    assert_eq!(f.snapshot(), (None, None));
}

#[test]
fn rejects_changed_artifact_signature_manifest_and_pe() {
    let f = Fixture::new();
    let pkg = f.pkg("1.0.0");
    let exec = exec();
    let mut tampered = pkg.artifact.clone();
    tampered[0] ^= 1;
    let req = Request {
        artifact: &tampered,
        ..pkg.request(&exec)
    };
    assert_code(
        f.installer
            .apply(&req, || pkg.approval(PC, NOW + 60, "plan")),
        "admission_refused",
    );
    let integrity = ArtifactIntegrity::of(&pkg.artifact);
    let raw = manifest(
        &f.publisher,
        pkg.op.artifact_identity(),
        &integrity,
        "10.0.0",
    );
    let req = Request {
        manifest: &raw,
        ..pkg.request(&exec)
    };
    assert_code(
        f.installer
            .apply(&req, || pkg.approval(PC, NOW + 60, "plan")),
        "admission_refused",
    );
    let mut forged = f.pkg("1.0.0");
    let json: serde_json::Value = serde_json::from_slice(&forged.manifest).unwrap();
    let sig = json["publisher"]["signature"].as_str().unwrap();
    let (first, rest) = sig.split_at(1);
    let altered = format!("{}{rest}", if first == "A" { "B" } else { "A" });
    // Mutate only the signature, preserving canonical JSON order and encoding.
    forged.manifest = std::str::from_utf8(&forged.manifest)
        .unwrap()
        .replace(sig, &altered)
        .into_bytes();
    let TypedOperation::DeployCli(spec) = &mut forged.op else {
        unreachable!()
    };
    spec.manifest_sha256 = ArtifactSha256::of(&forged.manifest);
    let rejected = forged.apply(&f.installer);
    assert_eq!(rejected.code, "admission_refused");
    assert!(rejected.detail.contains("signature"), "{rejected:?}");
    let bad_zip = Pkg::new(&f, "1.0.0", b"not ZIP".to_vec());
    assert_code(bad_zip.apply(&f.installer), "admission_refused");
    let bad_pe = Pkg::new(&f, "1.0.0", zip(b"not PE"));
    assert_code(bad_pe.apply(&f.installer), "admission_refused");
    assert_eq!(f.snapshot(), (None, None));
}

#[test]
fn trust_pin_revocation_and_anti_rollback_survive_reopen() {
    let f = Fixture::new();
    let pkg = f.pkg("1.0.0");
    assert_eq!(
        f.installer
            .apply_trust(&f.signed_state(1, false, NOW + 7200))
            .unwrap(),
        ApplyOutcome::Unchanged
    );
    f.installer
        .apply_trust(&f.signed_state(2, true, NOW + 7200))
        .unwrap();
    let reopened = f.reopen();
    let replacement =
        TrustRoot::from_signing_key(&PublisherSigningKey::from_seed([5; 32])).to_root_json();
    assert!(matches!(
        reopened.pin_root(&replacement).unwrap_err().downcast_ref(),
        Some(TrustError::RootAlreadyPinned)
    ));
    assert!(matches!(
        reopened
            .apply_trust(&f.signed_state(1, false, NOW + 7200))
            .unwrap_err()
            .downcast_ref(),
        Some(TrustError::Rollback(_))
    ));
    assert!(matches!(
        reopened
            .apply_trust(&f.signed_state(3, false, NOW + 7200))
            .unwrap_err()
            .downcast_ref(),
        Some(TrustError::Conflict(_))
    ));
    assert_code(pkg.apply(&reopened), "admission_refused");
    assert_eq!(f.snapshot(), (None, None));
}

#[test]
fn checks_publisher_expiry_immediately_before_mutation() {
    let f = Fixture::new();
    let pkg = f.pkg("1.0.0");
    f.installer
        .apply_trust(&f.signed_state(2, false, NOW + 10))
        .unwrap();
    let calls = std::cell::Cell::new(0);
    let exec = exec();
    assert_code(
        f.installer.apply(&pkg.request(&exec), || {
            if calls.replace(calls.get() + 1) == 1 {
                f.clock.0.store(10, Ordering::Relaxed);
            }
            pkg.approval(PC, NOW + 60, "plan")
        }),
        "admission_refused",
    );
    assert_eq!(f.snapshot(), (None, None));
}

#[test]
fn recovers_update_boundaries_without_fresh_approval_or_publisher_trust() {
    for (phase, before_record) in [
        (Phase::Prepared, false),
        (Phase::Retired, true),
        (Phase::Retired, false),
        (Phase::Promoted, true),
        (Phase::Promoted, false),
        (Phase::ReceiptRetired, true),
        (Phase::ReceiptRetired, false),
        (Phase::ReceiptWritten, true),
        (Phase::ReceiptWritten, false),
        (Phase::Committed, true),
    ] {
        let mut f = Fixture::new();
        let one = f.pkg("1.0.0");
        let two = f.pkg("2.0.0");
        assert_code(one.apply(&f.installer), "installed");
        let old = f.snapshot();
        f.installer.interrupt = Some((phase, before_record));
        assert_code(two.apply(&f.installer), "interrupted");
        if phase == Phase::Retired {
            assert!(f.snapshot().0.is_none());
        }
        if phase == Phase::ReceiptRetired {
            assert!(f.snapshot().1.is_none());
        }
        f.clock.0.store(61, Ordering::Relaxed);
        f.installer
            .apply_trust(&f.signed_state(2, true, NOW + 7200))
            .unwrap();
        let reopened = f.reopen();
        assert!(reopened.recover().unwrap().is_some(), "{phase:?}");
        assert_eq!(f.snapshot(), old, "{phase:?}");
        assert!(reopened.recover().unwrap().is_none());
        assert_code(two.apply(&reopened), "approval_refused");
        assert_eq!(f.snapshot(), old);
    }
}

#[test]
fn fresh_rollback_and_committed_restart_have_different_outcomes() {
    let mut f = Fixture::new();
    let one = f.pkg("1.0.0");
    f.installer.interrupt = Some((Phase::ReceiptWritten, false));
    assert_code(one.apply(&f.installer), "interrupted");
    assert!(f.reopen().recover().unwrap().is_some());
    assert_eq!(f.snapshot(), (None, None));
    f.installer.interrupt = Some((Phase::Committed, false));
    assert_code(one.apply(&f.installer), "interrupted");
    let committed = f.snapshot();
    let reopened = f.reopen();
    assert!(reopened.recover().unwrap().is_none());
    assert_eq!(f.snapshot(), committed);
    assert_code(one.apply(&reopened), "no_op");
}

#[test]
fn failed_version_observation_restores_the_original_binary_and_receipt() {
    let f = Fixture::new();
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let before = f.snapshot();
    let bad = Pkg::new(&f, "2.0.0", zip(&amd64(b"VERSION=wrong")));
    let result = bad.apply(&f.installer);
    assert_eq!(result.status, ResultStatus::RolledBack, "{result:?}");
    assert_eq!(f.snapshot(), before);
}

#[test]
fn running_cli_is_never_killed_and_sharing_conflicts_leave_the_pair_intact() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::{Child, Command, Stdio};

    use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let f = Fixture::new();
    let one = Pkg::new(
        &f,
        "1.0.0",
        zip(&amd64_code(&[0xeb, 0xfe], b"VERSION=1.0.0")),
    );
    assert_code(one.apply(&f.installer), "installed");
    let old = f.snapshot();
    let mut running = Running(
        Command::new(f.installer.layout.install.path(EXE))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(running.0.try_wait().unwrap().is_none());
    let update = f.pkg("2.0.0");
    let sharing_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .open(f.installer.layout.install.path(EXE))
        .unwrap();
    let blocked = update.apply(&f.installer);
    assert_eq!(blocked.status, ResultStatus::Rejected, "{blocked:?}");
    assert!(
        blocked.detail.contains("retire previous CLI"),
        "{blocked:?}"
    );
    assert_eq!(f.snapshot(), old);
    drop(sharing_lock);
    let result = update.apply(&f.installer);
    assert!(
        running.0.try_wait().unwrap().is_none(),
        "updating must not terminate the old CLI"
    );
    if result.status == ResultStatus::Rejected {
        assert!(result.detail.contains("retire previous CLI"), "{result:?}");
        assert_eq!(f.snapshot(), old);
        drop(running);
        assert_code(update.apply(&f.installer), "updated");
    } else {
        assert_code(result, "updated");
        assert_ne!(f.snapshot(), old);
        drop(running);
        f.reopen().recover().unwrap();
    }
}

#[test]
fn interruption_after_rollback_intent_resumes_under_a_new_lease() {
    let mut f = Fixture::new();
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let before = f.snapshot();
    f.installer.interrupt = Some((Phase::Promoted, false));
    assert_code(f.pkg("2.0.0").apply(&f.installer), "interrupted");
    f.installer.interrupt = Some((Phase::RollingBack, false));
    assert!(matches!(
        f.installer.recover(),
        Err(InstallError::Interrupted)
    ));
    assert_ne!(f.snapshot(), before);
    assert!(f.reopen().recover().unwrap().is_some());
    assert_eq!(f.snapshot(), before);
}

#[test]
fn rollback_resumes_after_promoted_image_releases_delete_sharing() {
    let mut f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    assert_code(one.apply(&f.installer), "installed");
    let old = f.snapshot();
    f.installer.interrupt = Some((Phase::Promoted, false));
    assert_code(two.apply(&f.installer), "interrupted");
    let promoted = f.snapshot();
    assert_ne!(promoted.0, old.0);
    assert_eq!(promoted.1, old.1);
    let (_, running) = f.installer.layout.install.open_read(EXE).unwrap().unwrap();

    let reopened = f.reopen();
    let blocked = reopened.recover().unwrap_err();
    assert!(
        matches!(blocked, InstallError::RecoveryRequired(_)),
        "{blocked}"
    );
    assert!(
        blocked
            .to_string()
            .contains("recovery deferred by file sharing"),
        "{blocked}"
    );
    let result = two.apply(&reopened);
    assert_eq!(result.status, ResultStatus::RecoveryRequired, "{result:?}");
    assert!(!result.installed_verified);
    assert_code(result, "recovery_required");
    assert_eq!(f.snapshot(), promoted);

    drop(running);
    assert!(f.reopen().recover().unwrap().is_some());
    assert_eq!(f.snapshot(), old);
}

fn assert_journal_recovery_pending(result: ResultRecord, step: &str) {
    assert_eq!(result.status, ResultStatus::RecoveryRequired, "{result:?}");
    assert!(!result.installed_verified);
    assert!(result.detail.contains("sharing"), "{result:?}");
    assert!(result.detail.contains(step), "{result:?}");
    assert_code(result, "recovery_required");
}

#[test]
fn rollback_retries_when_journal_denies_delete_sharing() {
    for phase in [Phase::RollingBack, Phase::RolledBack] {
        let mut f = Fixture::new();
        let two = f.pkg("2.0.0");
        assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
        let old = f.snapshot();
        f.installer.interrupt = Some((Phase::Promoted, false));
        assert_code(two.apply(&f.installer), "interrupted");
        let promoted = f.snapshot();
        assert_ne!(promoted.0, old.0);
        assert_eq!(promoted.1, old.1);

        if phase == Phase::RolledBack {
            f.installer.interrupt = Some((Phase::RollingBack, false));
            assert!(matches!(
                f.installer.recover(),
                Err(InstallError::Interrupted)
            ));
        }
        let state = &f.installer.layout.state;
        let journal = state.read(JOURNAL, 64 << 10).unwrap().unwrap();
        let record: serde_json::Value = serde_json::from_slice(&journal.1).unwrap();
        let txn = record["body"]["txn"].as_str().unwrap();
        let (_, held) = state.open_read(JOURNAL).unwrap().unwrap();

        assert_journal_recovery_pending(two.apply(&f.reopen()), &format!("record {phase:?}"));
        if phase == Phase::RollingBack {
            assert_eq!(f.snapshot(), promoted);
        } else {
            assert_eq!(f.snapshot(), old);
        }
        assert_eq!(state.read(JOURNAL, 64 << 10).unwrap(), Some(journal));
        for (dir, name, max, original, key) in [
            (
                &f.installer.layout.install,
                format!("{txn}.backup.exe"),
                160 << 20,
                &old.0,
                "binary_copy",
            ),
            (
                state,
                format!("{txn}.backup.json"),
                64 << 10,
                &old.1,
                "receipt_copy",
            ),
        ] {
            let stage = dir.child("stage").unwrap();
            let (id, bytes) = stage.read(&name, max).unwrap().unwrap();
            assert_eq!(bytes, original.as_ref().unwrap().1);
            assert_eq!(
                serde_json::to_value(id).unwrap(),
                record["body"]["previous"][key]["id"]
            );
        }

        drop(held);
        assert_eq!(f.reopen().recover().unwrap().as_deref(), Some(txn));
        assert_eq!(f.snapshot(), old);
        assert!(f.reopen().recover().unwrap().is_none());
    }
}

#[test]
fn unreadable_journal_after_promotion_preserves_failure_and_allows_retry() {
    use std::cell::{Cell, RefCell};
    use std::os::windows::fs::OpenOptionsExt;

    let f = Fixture::new();
    let two = f.pkg("2.0.0");
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let old = f.snapshot();
    let calls = Cell::new(0);
    let held = RefCell::new(None);
    let result = f.installer.apply(&two.request(&exec()), || {
        // The fourth approval check runs after promotion and before receipt retirement.
        if calls.replace(calls.get() + 1) == 3 {
            *held.borrow_mut() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(f.installer.layout.state.path(JOURNAL))
                    .unwrap(),
            );
            return Err(InstallError::Approval("withdrawn after promotion".into()));
        }
        two.approval(PC, NOW + 60, "plan")
    });
    assert!(
        result.detail.contains("withdrawn after promotion"),
        "{result:?}"
    );
    assert_journal_recovery_pending(result, "cannot reload transaction journal");
    let promoted = f.snapshot();
    assert_ne!(promoted.0, old.0);
    assert_eq!(promoted.1, old.1);
    assert_journal_recovery_pending(two.apply(&f.reopen()), "read journal");
    assert_eq!(f.snapshot(), promoted);

    drop(held.into_inner().unwrap());
    assert!(f.reopen().recover().unwrap().is_some());
    assert_eq!(f.snapshot(), old);
}

#[test]
fn journal_sharing_before_prepared_is_a_rejection() {
    use std::cell::RefCell;
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let f = Fixture::new();
    let two = f.pkg("2.0.0");
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let old = f.snapshot();
    let state = &f.installer.layout.state;
    let journal = state.read(JOURNAL, 64 << 10).unwrap();
    let unrelated = state.write_new("unrelated.tmp", b"keep").unwrap();
    for (share_mode, step) in [(0, "read journal"), (FILE_SHARE_READ.0, "persist journal")] {
        let held = RefCell::new(None);
        let result = f.installer.apply(&two.request(&exec()), || {
            // Recovery has already verified the committed pair under this lease.
            *held.borrow_mut() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(share_mode)
                    .open(state.path(JOURNAL))
                    .unwrap(),
            );
            two.approval(PC, NOW + 60, "plan")
        });
        assert_eq!(result.status, ResultStatus::Rejected, "{result:?}");
        assert!(result.detail.contains(step), "{result:?}");
        assert_code(result, "io_error");
        for dir in [&f.installer.layout.install, state] {
            assert!(dir_entries(&dir.path("stage")).is_empty());
        }
        let temps: Vec<_> = dir_entries(state.dir_path())
            .into_iter()
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert_eq!(temps, ["unrelated.tmp"]);
        assert_eq!(
            state.read("unrelated.tmp", 4).unwrap(),
            Some((unrelated, b"keep".to_vec()))
        );
        drop(held.into_inner().unwrap());
        assert_eq!(f.snapshot(), old);
        assert_eq!(state.read(JOURNAL, 64 << 10).unwrap(), journal);
    }
}

#[test]
fn exclusive_reader_arriving_during_staging_does_not_strand_unpublished_files() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::Mutex;

    let f = Fixture::new();
    let two = f.pkg("2.0.0");
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let old = f.snapshot();
    let state = &f.installer.layout.state;
    let journal = state.read(JOURNAL, 64 << 10).unwrap();
    let journal_path = state.path(JOURNAL);
    let held = Arc::new(Mutex::new(None));
    let mut layout = Layout::isolated(f.temp.path()).unwrap();
    let reader = Arc::clone(&held);
    layout.set_writer_for_test(move |_, name, _| {
        if name.ends_with(".backup.json") {
            // This is the last staging write, after the old journal was read.
            *reader.lock().unwrap() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&journal_path)
                    .unwrap(),
            );
        }
        None
    });

    let installer = Fixture::open_layout(layout, f.clock.clone());
    let result = two.apply(&installer);
    assert_eq!(result.status, ResultStatus::Rejected, "{result:?}");
    assert!(result.detail.contains("persist journal"), "{result:?}");
    assert_code(result, "io_error");
    assert!(dir_entries(&installer.layout.install.path("stage")).is_empty());
    assert!(dir_entries(&state.path("stage")).is_empty());
    assert!(
        !dir_entries(state.dir_path())
            .iter()
            .any(|name| name.ends_with(".tmp"))
    );
    drop(held.lock().unwrap().take().unwrap());

    assert_eq!(state.read(JOURNAL, 64 << 10).unwrap(), journal);
    assert_eq!(f.snapshot(), old);
    assert_code(two.apply(&f.reopen()), "updated");
}

#[test]
fn busy_retired_image_does_not_block_no_op_or_next_update() {
    let mut f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    let three = f.pkg("3.0.0");
    assert_code(one.apply(&f.installer), "installed");
    let original = f.snapshot().0.unwrap();
    f.installer.interrupt = Some((Phase::Committed, false));
    assert_code(two.apply(&f.installer), "interrupted");
    let current = f.snapshot();
    let stage = f.installer.layout.install.child("stage").unwrap();
    let (_, bytes) = f
        .installer
        .layout
        .state
        .read(JOURNAL, 64 << 10)
        .unwrap()
        .unwrap();
    let journal: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let retired = format!("{}.retired.exe", journal["body"]["txn"].as_str().unwrap());
    let (id, running) = stage.open_read(&retired).unwrap().unwrap();
    assert_eq!(id, original.0);
    let reopened = f.reopen();
    assert_code(two.apply(&reopened), "no_op");
    assert_eq!(f.snapshot(), current);
    assert_code(three.apply(&reopened), "updated");
    assert_ne!(f.snapshot(), current);
    assert_eq!(stage.read(&retired, 160 << 20).unwrap(), Some(original));
    drop(running);
}

#[test]
fn recovery_does_not_open_unusable_trust_storage() {
    let mut f = Fixture::new();
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let before = f.snapshot();
    f.installer.interrupt = Some((Phase::Retired, false));
    assert_code(f.pkg("2.0.0").apply(&f.installer), "interrupted");
    let state = &f.installer.layout.state;
    std::fs::remove_dir_all(state.path("publisher-trust")).unwrap();
    state
        .write_new("publisher-trust", b"not a directory")
        .unwrap();
    let reopened = f.reopen();
    assert!(reopened.recover().unwrap().is_some());
    assert_eq!(f.snapshot(), before);
    assert_code(f.pkg("2.0.0").apply(&reopened), "admission_refused");
}

#[test]
fn unknown_destination_freezes_recovery_and_preserves_both_backups() {
    let mut f = Fixture::new();
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let before = f.snapshot();
    f.installer.interrupt = Some((Phase::Retired, false));
    assert_code(f.pkg("2.0.0").apply(&f.installer), "interrupted");
    let install = &f.installer.layout.install;
    let foreign = install.write_new(EXE, b"foreign").unwrap();
    let reopened = f.reopen();
    assert!(matches!(
        reopened.recover(),
        Err(InstallError::RecoveryRequired(_))
    ));
    assert_eq!(f.snapshot().0, Some((foreign, b"foreign".to_vec())));
    let backup = |dir: &Dir, extension: &str| {
        let path = std::fs::read_dir(dir.path("stage"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with(extension)
            })
            .unwrap();
        std::fs::read(path).unwrap()
    };
    assert_eq!(backup(install, ".backup.exe"), before.0.unwrap().1);
    assert_eq!(
        backup(&f.installer.layout.state, ".backup.json"),
        before.1.unwrap().1
    );
    install.remove(EXE, foreign).unwrap();
    assert!(matches!(
        f.reopen().recover(),
        Err(InstallError::RecoveryRequired(_))
    ));
    assert!(f.snapshot().0.is_none());
}

fn dir_entries(path: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn read_journal_json(installer: &Installer) -> (FileId, Vec<u8>, serde_json::Value) {
    let (id, bytes) = installer
        .layout
        .state
        .read(JOURNAL, 64 << 10)
        .unwrap()
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap();
    (id, bytes, json)
}

#[test]
fn inline_rollback_reports_recovery_required_when_journal_denies_delete_sharing() {
    use std::cell::{Cell, RefCell};
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let f = Fixture::new();
    let two = f.pkg("2.0.0");
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let old = f.snapshot();
    let state = &f.installer.layout.state;
    let calls = Cell::new(0);
    let held = RefCell::new(None);

    let result = f.installer.apply(&two.request(&exec()), || {
        // The fourth approval check runs after promotion and before receipt retirement.
        if calls.replace(calls.get() + 1) == 3 {
            *held.borrow_mut() = Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ.0)
                    .open(state.path(JOURNAL))
                    .unwrap(),
            );
            return Err(InstallError::Approval("withdrawn after promotion".into()));
        }
        two.approval(PC, NOW + 60, "plan")
    });

    assert!(
        result.detail.contains("withdrawn after promotion"),
        "{result:?}"
    );
    assert_journal_recovery_pending(result, "record RollingBack");
    let promoted = f.snapshot();
    assert_ne!(promoted.0, old.0);
    assert_eq!(promoted.1, old.1);

    let (jid, jbytes, record) = read_journal_json(&f.installer);
    let txn = record["body"]["txn"].as_str().unwrap().to_owned();
    assert_eq!(record["body"]["phase"], "promoted");
    for (dir, name, max, original, key) in [
        (
            &f.installer.layout.install,
            format!("{txn}.backup.exe"),
            160 << 20,
            &old.0,
            "binary_copy",
        ),
        (
            state,
            format!("{txn}.backup.json"),
            64 << 10,
            &old.1,
            "receipt_copy",
        ),
    ] {
        let stage = dir.child("stage").unwrap();
        let (id, bytes) = stage.read(&name, max).unwrap().unwrap();
        assert_eq!(bytes, original.as_ref().unwrap().1);
        assert_eq!(
            serde_json::to_value(id).unwrap(),
            record["body"]["previous"][key]["id"]
        );
    }

    // Retry while reader still holds the journal must remain RecoveryRequired and preserve evidence.
    assert_journal_recovery_pending(two.apply(&f.reopen()), "record RollingBack");
    assert_eq!(f.snapshot(), promoted);
    assert_eq!(state.read(JOURNAL, 64 << 10).unwrap(), Some((jid, jbytes)));

    drop(held.into_inner().unwrap());
    assert_eq!(f.reopen().recover().unwrap().as_deref(), Some(txn.as_str()));
    assert_eq!(f.snapshot(), old);
    assert!(f.reopen().recover().unwrap().is_none());
}

#[test]
fn staging_partial_write_and_flush_failures_leave_no_abandoned_files() {
    let f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    assert_code(one.apply(&f.installer), "installed");
    let old = f.snapshot();
    let journal_before = f.installer.layout.state.read(JOURNAL, 64 << 10).unwrap();

    for (suffix, partial, expected) in [
        (".new.exe", true, "write CLI deployment file"),
        (".new.json", false, "flush CLI deployment file"),
        (".backup.exe", true, "write CLI deployment file"),
        (".tmp", false, "flush CLI deployment file"),
    ] {
        let mut layout = Layout::isolated(f.temp.path()).unwrap();
        layout.set_writer_for_test(move |dir, name, bytes| {
            name.ends_with(suffix)
                .then(|| failed_write_for_test(dir, name, bytes, partial, false))
        });
        let installer = Fixture::open_layout(layout, f.clock.clone());
        let result = two.apply(&installer);
        assert_eq!(
            result.status,
            ResultStatus::Rejected,
            "{suffix}: {result:?}"
        );
        assert_eq!(result.code, "io_error", "{suffix}: {result:?}");
        assert!(result.detail.contains(expected), "{suffix}: {result:?}");
        assert!(result.detail.contains(suffix), "{suffix}: {result:?}");
        assert_eq!(f.snapshot(), old, "{suffix}");
        assert_eq!(
            f.installer.layout.state.read(JOURNAL, 64 << 10).unwrap(),
            journal_before,
            "{suffix}"
        );
        assert!(
            dir_entries(&f.installer.layout.install.path("stage")).is_empty(),
            "abandoned binary staging files after {suffix}"
        );
        assert!(
            dir_entries(&f.installer.layout.state.path("stage")).is_empty(),
            "abandoned state staging files after {suffix}"
        );
        assert!(
            !dir_entries(f.installer.layout.state.dir_path())
                .iter()
                .any(|name| name.ends_with(".tmp")),
            "abandoned temp file in state dir after {suffix}"
        );
    }

    assert_code(two.apply(&f.installer), "updated");
    assert!(dir_entries(&f.installer.layout.install.path("stage")).is_empty());
    assert!(dir_entries(&f.installer.layout.state.path("stage")).is_empty());
}

#[test]
fn recovery_in_fresh_process_retries_failed_abort_deletion() {
    const ROOT: &str = "KANADE_TEST_ABORTED_WRITE_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let installer = Fixture::open(Path::new(&root), Arc::new(Clock::default()));
        assert!(installer.recover().unwrap().is_none());
        return;
    }

    let recover_in_child = |root: &Path| {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_install::windows_cli::tests::recovery_in_fresh_process_retries_failed_abort_deletion",
                "--nocapture",
            ])
            .env(ROOT, root)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "child recovery did not pass: {stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };

    let f = Fixture::new();
    let two = f.pkg("2.0.0");
    assert_code(f.pkg("1.0.0").apply(&f.installer), "installed");
    let old = f.snapshot();
    let state = &f.installer.layout.state;
    let journal = state.read(JOURNAL, 64 << 10).unwrap();
    let unrelated = state.write_new("unrelated.tmp", b"keep").unwrap();
    let bin_stage = f.installer.layout.install.child("stage").unwrap();
    let state_stage = state.child("stage").unwrap();

    for (suffix, partial, dir, replace) in [
        (".backup.exe", true, &bin_stage, false),
        (".backup.json", false, &state_stage, false),
        (".tmp", true, state, false),
        (".tmp", false, state, false),
        (".backup.exe", true, &bin_stage, true),
    ] {
        let mut layout = Layout::isolated(f.temp.path()).unwrap();
        layout.set_writer_for_test(move |dir, name, bytes| {
            name.ends_with(suffix)
                .then(|| failed_write_for_test(dir, name, bytes, partial, true))
        });
        let installer = Fixture::open_layout(layout, f.clock.clone());
        let result = two.apply(&installer);
        assert_eq!(result.status, ResultStatus::Rejected, "{result:?}");
        assert!(
            result.detail.contains(if partial {
                "write CLI deployment file"
            } else {
                "flush CLI deployment file"
            }),
            "{result:?}"
        );
        assert_code(result, "io_error");
        drop(installer);

        let pending: Vec<_> = dir_entries(dir.dir_path())
            .into_iter()
            .filter(|name| name.ends_with(suffix) && name != "unrelated.tmp")
            .collect();
        assert_eq!(pending.len(), 1, "{suffix}: {pending:?}");
        assert_eq!(f.snapshot(), old);
        assert_eq!(state.read(JOURNAL, 64 << 10).unwrap(), journal);

        let name = &pending[0];
        let (id, held) = dir.open_read(name).unwrap().unwrap();
        if replace {
            drop(held);
            dir.remove(name, id).unwrap();
            let replacement = dir
                .write_new(name, b"not owned by the failed write")
                .unwrap();
            assert_ne!(replacement, id);
            recover_in_child(f.temp.path());
            assert_eq!(
                dir.read(name, 64).unwrap(),
                Some((replacement, b"not owned by the failed write".to_vec()))
            );
            dir.remove(name, replacement).unwrap();
        } else {
            // Another process must keep the cleanup record while deletion is
            // blocked, then the next process must pick it up after close.
            recover_in_child(f.temp.path());
            assert_eq!(dir.open_read(name).unwrap().unwrap().0, id);
            drop(held);
            recover_in_child(f.temp.path());
            assert!(dir.open_read(name).unwrap().is_none());
        }
        assert!(dir_entries(bin_stage.dir_path()).is_empty());
        assert!(dir_entries(state_stage.dir_path()).is_empty());
        assert_eq!(
            state.read("unrelated.tmp", 64).unwrap(),
            Some((unrelated, b"keep".to_vec()))
        );
    }

    assert_code(two.apply(&f.reopen()), "updated");
}

#[test]
fn busy_retired_images_are_tracked_across_updates_and_cleaned_after_exit() {
    use std::process::{Child, Command, Stdio};

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let f = Fixture::new();
    let one = Pkg::new(
        &f,
        "1.0.0",
        zip(&amd64_code(&[0xeb, 0xfe], b"VERSION=1.0.0")),
    );
    let two = Pkg::new(
        &f,
        "2.0.0",
        zip(&amd64_code(&[0xeb, 0xfe], b"VERSION=2.0.0")),
    );
    let three = f.pkg("3.0.0");
    let four = f.pkg("4.0.0");

    assert_code(one.apply(&f.installer), "installed");
    let v1_snap = f.snapshot().0.unwrap();
    let mut running_v1 = Running(
        Command::new(f.installer.layout.install.path(EXE))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(running_v1.0.try_wait().unwrap().is_none());

    assert_code(two.apply(&f.installer), "updated");
    assert!(
        running_v1.0.try_wait().unwrap().is_none(),
        "update to 2.0.0 must not stop running 1.0.0"
    );
    let (_, _, j2) = read_journal_json(&f.installer);
    let txn2 = j2["body"]["txn"].as_str().unwrap().to_owned();
    let retired_v1 = format!("{txn2}.retired.exe");

    let v2_snap = f.snapshot().0.unwrap();
    let mut running_v2 = Running(
        Command::new(f.installer.layout.install.path(EXE))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(running_v2.0.try_wait().unwrap().is_none());

    let stage = f.installer.layout.install.child("stage").unwrap();
    let stray_id = stage
        .write_new("unrecognized.exe", b"do not delete")
        .unwrap();
    let fake_retired_name = format!("{}.retired.exe", Uuid::new_v4());
    let fake_retired_id = stage
        .write_new(&fake_retired_name, b"unrelated retired-looking file")
        .unwrap();

    assert_code(three.apply(&f.installer), "updated");
    assert!(
        running_v1.0.try_wait().unwrap().is_none(),
        "update to 3.0.0 must not stop running 1.0.0"
    );
    assert!(
        running_v2.0.try_wait().unwrap().is_none(),
        "update to 3.0.0 must not stop running 2.0.0"
    );

    let (j3_id, j3_bytes, j3) = read_journal_json(&f.installer);
    let txn3 = j3["body"]["txn"].as_str().unwrap().to_owned();
    let retired_v2 = format!("{txn3}.retired.exe");
    let tracked = j3["body"]["retired_binaries"].as_array().unwrap();
    assert_eq!(tracked.len(), 1);
    assert_eq!(tracked[0]["txn"], txn2);
    assert_eq!(stage.read(&retired_v1, 160 << 20).unwrap(), Some(v1_snap));
    assert_eq!(
        stage.read(&retired_v2, 160 << 20).unwrap(),
        Some(v2_snap.clone())
    );

    // Stopping only the older process cleans its retired image on recover without rewriting journal.
    drop(running_v1);
    assert!(f.reopen().recover().unwrap().is_none());
    assert!(stage.read(&retired_v1, 160 << 20).unwrap().is_none());
    assert_eq!(stage.read(&retired_v2, 160 << 20).unwrap(), Some(v2_snap));
    assert_eq!(
        f.installer.layout.state.read(JOURNAL, 64 << 10).unwrap(),
        Some((j3_id, j3_bytes.clone()))
    );

    // Stopping the second process cleans its retired image on no-op without rewriting journal.
    drop(running_v2);
    assert_code(three.apply(&f.reopen()), "no_op");
    assert!(stage.read(&retired_v2, 160 << 20).unwrap().is_none());
    assert_eq!(
        f.installer.layout.state.read(JOURNAL, 64 << 10).unwrap(),
        Some((j3_id, j3_bytes))
    );

    // Next update omits empty retired_binaries and leaves unrecognized files intact.
    assert_code(four.apply(&f.installer), "updated");
    let (_, _, j4) = read_journal_json(&f.installer);
    assert!(
        j4["body"].get("retired_binaries").is_none(),
        "empty retired_binaries must be omitted for digest compatibility: {j4}"
    );
    assert_eq!(
        stage.read("unrecognized.exe", 64).unwrap(),
        Some((stray_id, b"do not delete".to_vec()))
    );
    assert_eq!(
        stage.read(&fake_retired_name, 64).unwrap(),
        Some((fake_retired_id, b"unrelated retired-looking file".to_vec()))
    );
}

#[test]
fn retired_binary_tracking_survives_rollback_and_preserves_replaced_files() {
    let mut f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    let three = f.pkg("3.0.0");
    let bad_four = Pkg::new(&f, "4.0.0", zip(&amd64(b"VERSION=wrong")));
    let five = f.pkg("5.0.0");

    assert_code(one.apply(&f.installer), "installed");
    let v1_snap = f.snapshot().0.unwrap();
    f.installer.interrupt = Some((Phase::Committed, false));
    assert_code(two.apply(&f.installer), "interrupted");
    let (_, _, j2) = read_journal_json(&f.installer);
    let txn2 = j2["body"]["txn"].as_str().unwrap().to_owned();
    let retired_v1 = format!("{txn2}.retired.exe");
    let stage = f.installer.layout.install.child("stage").unwrap();
    let (_, hold_v1) = stage.open_read(&retired_v1).unwrap().unwrap();

    let v2_snap = f.snapshot().0.unwrap();
    f.installer.interrupt = Some((Phase::Committed, false));
    assert_code(three.apply(&f.installer), "interrupted");
    let (_, _, j3) = read_journal_json(&f.installer);
    let txn3 = j3["body"]["txn"].as_str().unwrap().to_owned();
    let retired_v2 = format!("{txn3}.retired.exe");
    let (_, hold_v2) = stage.open_read(&retired_v2).unwrap().unwrap();
    f.installer.interrupt = None;

    // A rolled-back update must keep tracking both older retired images.
    let v3_pair = f.snapshot();
    let rolled_back = bad_four.apply(&f.installer);
    assert_eq!(
        rolled_back.status,
        ResultStatus::RolledBack,
        "{rolled_back:?}"
    );
    assert_eq!(f.snapshot(), v3_pair);
    let (_, _, j4) = read_journal_json(&f.installer);
    assert_eq!(j4["body"]["phase"], "rolled_back");
    let tracked = j4["body"]["retired_binaries"].as_array().unwrap();
    assert_eq!(tracked.len(), 2);
    assert_eq!(tracked[0]["txn"], txn2);
    assert_eq!(tracked[1]["txn"], txn3);

    // Replace retired_v1 after closing its handle with a same-name, same-bytes, different-FileId file.
    drop(hold_v1);
    stage.remove(&retired_v1, v1_snap.0).unwrap();
    let imposter_id = stage.write_new(&retired_v1, &v1_snap.1).unwrap();
    assert_ne!(imposter_id, v1_snap.0);

    // Close hold_v2 so retired_v2 is eligible for deletion on recover.
    drop(hold_v2);
    assert!(f.reopen().recover().unwrap().is_none());
    assert!(stage.read(&retired_v2, 160 << 20).unwrap().is_none());
    assert_eq!(
        stage.read(&retired_v1, 160 << 20).unwrap(),
        Some((imposter_id, v1_snap.1.clone()))
    );

    // Also verify a file with an unprotected/untrusted ACL at a tracked retired path is left untouched.
    let acl_txn = Uuid::new_v4();
    let acl_name = format!("{acl_txn}.retired.exe");
    let acl_orig_id = stage.write_new(&acl_name, b"retired-acl").unwrap();
    f.installer
        .append_retired_for_test(&[(acl_txn, acl_orig_id, b"retired-acl")])
        .unwrap();
    stage.remove(&acl_name, acl_orig_id).unwrap();
    std::fs::write(stage.path(&acl_name), b"unprotected-acl-file").unwrap();

    assert_code(five.apply(&f.installer), "updated");
    let (_, _, j5) = read_journal_json(&f.installer);
    assert!(
        j5["body"].get("retired_binaries").is_none(),
        "mismatched and deleted entries must not be carried forward: {j5}"
    );
    assert_eq!(
        stage.read(&retired_v1, 160 << 20).unwrap(),
        Some((imposter_id, v1_snap.1))
    );
    assert_eq!(
        std::fs::read(stage.path(&acl_name)).unwrap(),
        b"unprotected-acl-file"
    );
    assert_ne!(v2_snap.0, imposter_id);
}

#[test]
fn legacy_journal_digest_compatibility_and_retired_binary_limit() {
    let f = Fixture::new();
    let one = f.pkg("1.0.0");
    let two = f.pkg("2.0.0");
    let three = f.pkg("3.0.0");

    assert_code(one.apply(&f.installer), "installed");
    assert_code(two.apply(&f.installer), "updated");
    let (jid, jbytes, j2) = read_journal_json(&f.installer);
    assert!(
        j2["body"].get("retired_binaries").is_none(),
        "clean update must keep legacy journal JSON shape: {j2}"
    );
    assert!(f.reopen().recover().unwrap().is_none());
    assert_code(two.apply(&f.reopen()), "no_op");
    assert_eq!(
        f.installer.layout.state.read(JOURNAL, 64 << 10).unwrap(),
        Some((jid, jbytes))
    );

    // Create MAX_RETIRED_BINARIES + 1 busy retired binaries tracked in the current journal
    // and verify the update rejects before mutating live state or leaving staged files.
    let stage = f.installer.layout.install.child("stage").unwrap();
    let mut held = Vec::with_capacity(MAX_RETIRED_BINARIES + 1);
    let mut payloads = Vec::with_capacity(MAX_RETIRED_BINARIES + 1);
    for i in 0..=MAX_RETIRED_BINARIES {
        let txn = Uuid::new_v4();
        let name = format!("{txn}.retired.exe");
        let payload = format!("retired-{i}").into_bytes();
        let id = stage.write_new(&name, &payload).unwrap();
        let (_, handle) = stage.open_read(&name).unwrap().unwrap();
        held.push((name, handle));
        payloads.push((txn, id, payload));
    }

    let refs: Vec<(Uuid, FileId, &[u8])> = payloads
        .iter()
        .map(|(txn, id, bytes)| (*txn, *id, bytes.as_slice()))
        .collect();
    let custom_jid = f.installer.append_retired_for_test(&refs).unwrap();
    let state = &f.installer.layout.state;
    let (_, record) = state.read(JOURNAL, 64 << 10).unwrap().unwrap();

    let before = f.snapshot();
    let rejected = three.apply(&f.installer);
    assert_eq!(rejected.status, ResultStatus::Rejected, "{rejected:?}");
    assert_eq!(rejected.code, "io_error", "{rejected:?}");
    assert!(
        rejected
            .detail
            .contains("too many busy retired CLI binaries"),
        "{rejected:?}"
    );
    assert_eq!(f.snapshot(), before);
    assert_eq!(
        state.read(JOURNAL, 64 << 10).unwrap(),
        Some((custom_jid, record))
    );
    assert!(
        dir_entries(&state.path("stage")).is_empty(),
        "rejected limit check must not leave state staging files"
    );

    // Releasing one busy retired binary brings the count back within MAX_RETIRED_BINARIES.
    let (released_name, released_handle) = held.pop().unwrap();
    drop(released_handle);
    assert_code(three.apply(&f.installer), "updated");
    assert!(stage.read(&released_name, 64).unwrap().is_none());

    // Releasing all remaining handles cleans every tracked retired file on recover.
    let remaining_names: Vec<String> = held.into_iter().map(|(name, _)| name).collect();
    assert!(f.reopen().recover().unwrap().is_none());
    for name in remaining_names {
        assert!(
            stage.read(&name, 64).unwrap().is_none(),
            "{name} was not cleaned"
        );
    }
}
