//! Opt-in offline Linux admin CLI acceptance harness (SPEC §2.13.8.4 / #1725 / #1730).
//!
//! Kept outside `native_install::tests` (and without `typed` in test names) so
//! `scripts/ci/magi-e2e.py`'s strict `0 ignored` filters never observe the opt-in
//! `#[ignore]` acceptance entrypoints.
//!
//! Trust boundary: official Kanade signed `package.manifest.json` artifacts are not
//! yet published. Both checks sign the **unchanged** archive bytes under isolated
//! test trust; the lifecycle uses `TRUST_SET_ID = "test-only-linux-cli-acceptance"`.
//! Passing these checks verifies offline installer mechanics only — never official
//! publisher trust or production rollout acceptance.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, Permissions};
use std::io::{ErrorKind, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kanade_shared::artifact::{
    ArtifactIdentity, ArtifactIntegrity, ArtifactRole, ArtifactSha256, PackageFormat,
};
use kanade_shared::deploy_plan::{
    CapabilityEvidence, DispatchActor, ExecutionPolicy, GateInput, PLAN_RECORD_VERSION,
    PlanArtifact, PlanContent, PlanRecord, PlanState, Principal, RequestedScope, TargetFacts,
    job_manifest_digest,
};
use kanade_shared::manifest::Manifest;
use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
use kanade_shared::publisher_trust::{
    PublisherEntry, PublisherTrustStore, TrustRoot, TrustStateClaims, WallClock, sign_trust_state,
};
use kanade_shared::typed_operation::{DeployCliSpec, TypedOperation};
use kanade_shared::wire::{
    DeployCapabilities, DeployHandler, OPERATION_DEPLOY_CLI, PROTOCOL_V2, TYPED_DEPLOY_CONTRACT_V1,
};

use super::admit::InstallInputs;
use super::archive;
use super::fs::Owner;
use super::model::{
    Approval, CliTarget, ExecContext, ExecutionObservation, HostInfo, INSTALL_NAME, InstallError,
    InstallOutcome, JournalBody, JournalFile, Phase, Receipt, Roots,
};
use super::tests::linux::verify_legacy_archive_rejection;
use super::txn::{Fault, Faults, Installer, JOURNAL_NAME, Point, RECEIPT_NAME, STAGING_DIR};

const T0: u64 = 1_800_000_000;
const DAY: u64 = 86_400;
const TRUST_SET_ID: &str = "test-only-linux-cli-acceptance";
const BIN_TMP: &str = "kanade.new";
const RCPT_TMP: &str = "cli.receipt.json.tmp";
const OFFLINE_JOB_YAML: &str = "\
id: offline-acceptance-smoke
version: 1.0.0
execute:
  shell: sh
  script: echo ok
  timeout: 30s
";

struct FixedClock;

impl WallClock for FixedClock {
    fn unix_now(&self) -> u64 {
        T0
    }
    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

struct FaultHook(Box<dyn Fn(Point) -> Fault + Send + Sync>);

impl Faults for FaultHook {
    fn at(&self, point: Point) -> Fault {
        (self.0)(point)
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still owned")
    }

    fn take(mut self) -> Child {
        self.0.take().expect("child still owned")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn host_target() -> CliTarget {
    #[cfg(target_arch = "x86_64")]
    {
        CliTarget::LinuxX64
    }
    #[cfg(target_arch = "aarch64")]
    {
        CliTarget::LinuxArm64
    }
}

fn parse_target(arch: &str) -> CliTarget {
    match arch {
        "x86_64" => CliTarget::LinuxX64,
        "aarch64" => CliTarget::LinuxArm64,
        other => panic!("unsupported Linux architecture {other:?}"),
    }
}

fn dev_ino(path: &Path) -> (u64, u64) {
    let meta = std::fs::metadata(path).unwrap_or_else(|e| panic!("stat {}: {e}", path.display()));
    (meta.dev(), meta.ino())
}

fn identity_for(version: &str, target: CliTarget) -> ArtifactIdentity {
    let (os, arch, abi) = target.platform();
    ArtifactIdentity::new(
        ArtifactRole::Cli,
        version.parse().expect("valid semver version"),
        os,
        arch,
        abi,
        PackageFormat::TarGz,
    )
    .expect("valid Linux musl CLI identity")
}

struct SignedArchive {
    version: String,
    archive: Vec<u8>,
    manifest: Vec<u8>,
    op: TypedOperation,
    plan_id: String,
    exec_id: String,
}

impl SignedArchive {
    fn inputs<'a>(&'a self, host: &'a HostInfo) -> InstallInputs<'a> {
        InstallInputs {
            operation: &self.op,
            manifest_bytes: &self.manifest,
            artifact_bytes: &self.archive,
            host,
        }
    }

    fn exec(&self) -> ExecContext {
        ExecContext {
            job_id: "offline-linux-cli-acceptance".into(),
            exec_id: self.exec_id.clone(),
        }
    }

    fn approval(&self) -> Approval {
        let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "offline-linux-cli-acceptance",
            "version": "1.0.0",
            "require_approval": true,
            "execute": {
                "kind": "typed_operation",
                "payload_version": 1,
                "timeout": "1m",
                "run_as": "system",
                "operation": self.op,
            },
            "deploy_authorization": {
                "plan_id": self.plan_id,
                "plan_digest": String::from(ArtifactSha256::of(b"placeholder")),
            }
        }))
        .expect("acceptance manifest json");
        let TypedOperation::DeployCli(spec) = &self.op else {
            unreachable!()
        };
        let content = PlanContent {
            record_version: PLAN_RECORD_VERSION,
            plan_id: self.plan_id.clone(),
            job_id: manifest.id.clone(),
            job_manifest_digest: job_manifest_digest(&manifest).expect("manifest digest"),
            role: ArtifactRole::Cli,
            operation: self.op.clone(),
            artifact: PlanArtifact {
                identity: spec.artifact_identity.clone(),
                integrity: ArtifactIntegrity {
                    sha256: spec.artifact_sha256,
                    size_bytes: spec.artifact_size_bytes,
                },
                manifest_sha256: spec.manifest_sha256,
            },
            targets: vec!["acceptance-host".into()],
            not_before: T0 as i64 - 1,
            expires_at: T0 as i64 + 300,
            execution_policy: ExecutionPolicy::SingleUsePerTarget,
        };
        manifest
            .deploy_authorization
            .as_mut()
            .expect("deploy_authorization")
            .plan_digest = content.digest();
        let plan = PlanRecord {
            stored_digest: content.digest(),
            content,
            state: PlanState::Approved,
            approved_by: Some("acceptance-operator".into()),
            revoked_by: None,
            applied_targets: vec![],
        };
        let os = spec.artifact_identity.os();
        let arch = spec.artifact_identity.arch();
        let facts = TargetFacts {
            pc_id: "acceptance-host".into(),
            registered: true,
            current_agent_version: Some("1.0.0".into()),
            current_os_family: Some(os.as_str().into()),
            current_agent_arch: Some(arch.as_str().into()),
            evidence: CapabilityEvidence {
                capabilities: Some(DeployCapabilities::from_handlers(&[DeployHandler::new(
                    TYPED_DEPLOY_CONTRACT_V1,
                    OPERATION_DEPLOY_CLI,
                    os,
                    arch,
                )])),
                agent_version: Some("1.0.0".into()),
                protocols: Some(vec![PROTOCOL_V2.into()]),
                keys: Some(vec!["test-only-signer".into()]),
                os_family: Some(os.as_str().into()),
                agent_arch: Some(arch.as_str().into()),
                reported_at_ms: Some(T0 as i64 * 1000),
                received_at: Some(T0 as i64),
            },
        };
        let scope = RequestedScope {
            pcs: vec!["acceptance-host".into()],
            ..Default::default()
        };
        Approval::new(
            &GateInput {
                manifest: &manifest,
                plan: Some(&plan),
                actor: &DispatchActor::Operator(Principal {
                    subject: "acceptance-operator".into(),
                    operator: true,
                    exec_feature: true,
                }),
                scope: &scope,
                targets: &[facts],
                signer: Some("test-only-signer"),
                now: T0 as i64,
            },
            "acceptance-host",
            None,
        )
        .expect("acceptance approval")
    }
}

/// Disposable root + isolated test-only publisher trust fixture.
struct AcceptanceFx {
    _tmp: tempfile::TempDir,
    roots: Roots,
    store: PublisherTrustStore,
    root_key: PublisherSigningKey,
    publisher_key: PublisherSigningKey,
    host: HostInfo,
}

impl AcceptanceFx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("create disposable test root");
        let base = tmp.path().canonicalize().expect("canonicalize test root");
        std::fs::set_permissions(&base, Permissions::from_mode(0o755)).expect("chmod test root");
        let root_key = PublisherSigningKey::from_seed([0xA1; 32]);
        let publisher_key = PublisherSigningKey::from_seed([0xB2; 32]);
        let store = PublisherTrustStore::open(base.join("trust"), Arc::new(FixedClock));
        store
            .provision_root(&TrustRoot::from_signing_key(&root_key).to_root_json())
            .expect("provision test-only trust root");
        let fx = Self {
            roots: Roots {
                install_dir: base.join("usr-local-bin"),
                deploy_dir: base.join("deploy"),
                owner: Owner::current(),
            },
            _tmp: tmp,
            store,
            root_key,
            publisher_key,
            host: HostInfo {
                os_version: "6.8.0".into(),
                capabilities: vec![],
            },
        };
        fx.set_trust(&[&fx.publisher_key], &[], 1);
        fx
    }

    fn set_trust(
        &self,
        active: &[&PublisherSigningKey],
        revoked: &[&PublisherSigningKey],
        seq: u64,
    ) {
        let mut publishers: Vec<_> = active
            .iter()
            .map(|k| PublisherEntry::new(k.trusted_key(), T0 - DAY, T0 + 20 * DAY).unwrap())
            .collect();
        publishers.sort_by(|a, b| a.key().key_id().as_str().cmp(b.key().key_id().as_str()));
        let mut revoked_ids: Vec<String> = revoked
            .iter()
            .map(|k| k.trusted_key().key_id().as_str().to_owned())
            .collect();
        revoked_ids.sort();
        let claims = TrustStateClaims::new(
            TRUST_SET_ID.into(),
            seq,
            T0,
            T0 + 30 * DAY,
            publishers,
            revoked_ids,
        )
        .expect("trust state claims");
        self.store
            .apply(&sign_trust_state(&claims, &self.root_key))
            .expect("apply test-only trust state");
    }

    fn sign_unchanged_archive(
        &self,
        target: CliTarget,
        version: &str,
        archive_bytes: Vec<u8>,
        plan_id: &str,
        exec_id: &str,
    ) -> SignedArchive {
        let id = identity_for(version, target);
        let claims = ManifestClaims::new(
            id.clone(),
            "com.kanade.cli".into(),
            "5.4".into(),
            vec![],
            ArtifactIntegrity::of(&archive_bytes),
        )
        .expect("manifest claims");
        let manifest = sign_manifest(claims, &self.publisher_key).to_canonical_bytes();
        let op = TypedOperation::DeployCli(DeployCliSpec {
            package_object_key: id.app_package_key().expect("canonical app package key"),
            artifact_identity: id,
            artifact_sha256: ArtifactSha256::of(&archive_bytes),
            artifact_size_bytes: archive_bytes.len() as u64,
            package_id: "com.kanade.cli".into(),
            manifest_sha256: ArtifactSha256::of(&manifest),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        });
        SignedArchive {
            version: version.into(),
            archive: archive_bytes,
            manifest,
            op,
            plan_id: plan_id.into(),
            exec_id: exec_id.into(),
        }
    }

    fn native_installer(&self) -> Installer {
        Installer::new_linux(self.roots.clone()).with_clock(Box::new(FixedClock))
    }

    fn exe_path(&self) -> PathBuf {
        self.roots.install_dir.join(INSTALL_NAME)
    }

    fn receipt_path(&self) -> PathBuf {
        self.roots.deploy_dir.join(RECEIPT_NAME)
    }

    fn journal(&self) -> JournalBody {
        let raw = std::fs::read(self.roots.deploy_dir.join(JOURNAL_NAME)).expect("read journal");
        JournalFile::parse(&raw).expect("parse journal").body
    }

    fn assert_staging_clean(&self) {
        for path in [
            self.roots.install_dir.join(STAGING_DIR).join(BIN_TMP),
            self.roots.deploy_dir.join(RCPT_TMP),
        ] {
            assert!(
                matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound),
                "leftover staging entry: {}",
                path.display()
            );
        }
    }

    fn snapshot(&self) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.expect("dir entry").path();
                let meta = std::fs::symlink_metadata(&path).expect("lstat");
                if meta.is_dir() {
                    walk(&path, out);
                } else if meta.is_file() && !path.ends_with(JOURNAL_NAME) {
                    out.push((
                        path.to_string_lossy().into_owned(),
                        std::fs::read(&path).expect("read snapshot file"),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.roots.install_dir, &mut out);
        walk(&self.roots.deploy_dir, &mut out);
        out.sort();
        out
    }
}

fn run_installed_version(exe: &Path, expected_version: &str) {
    let output = Command::new(exe)
        .arg("--version")
        .env_clear()
        .env("KANADE_NO_AUTOUPDATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("spawn {} --version: {e}", exe.display()));
    assert!(
        output.status.success(),
        "{} --version failed ({}): stderr={}",
        exe.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), format!("kanade {expected_version}"));
}

fn create_fifo(path: &Path) {
    let cpath = CString::new(path.as_os_str().as_bytes()).expect("fifo path has no NUL");
    // SAFETY: valid NUL-terminated path passed to mkfifo.
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo {} failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn try_open_fifo_writer(path: &Path) -> Result<Option<File>, std::io::Error> {
    let cpath = CString::new(path.as_os_str().as_bytes()).expect("fifo path has no NUL");
    // SAFETY: valid NUL-terminated path; O_WRONLY|O_NONBLOCK returns ENXIO until a reader opens it.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
    if fd >= 0 {
        // SAFETY: fd is a freshly opened owned file descriptor.
        return Ok(Some(unsafe { File::from_raw_fd(fd) }));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENXIO) {
        Ok(None)
    } else {
        Err(err)
    }
}

fn wait_for_old_cli_on_fifo(child: &mut Child, fifo: &Path, expected_exe_id: (u64, u64)) -> File {
    let proc_exe = PathBuf::from(format!("/proc/{}/exe", child.id()));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("poll old CLI") {
            panic!("old CLI exited early before update ({status})");
        }
        let exe_matches = std::fs::metadata(&proc_exe)
            .map(|meta| (meta.dev(), meta.ino()) == expected_exe_id)
            .unwrap_or(false);
        if exe_matches && let Some(writer) = try_open_fifo_writer(fifo).expect("probe FIFO reader")
        {
            return writer;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for old CLI pid {} to map old exe and open FIFO {}",
            child.id(),
            fifo.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_child_success(mut child: Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll old CLI exit") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("reap timed out old CLI");
            panic!(
                "old CLI did not exit after receiving YAML over FIFO; stdout={}, stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = child.wait_with_output().expect("collect old CLI output");
    assert!(
        status.success(),
        "old CLI exited with {status}; stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn verify_offline_lifecycle(
    old_version: &str,
    old_archive: Vec<u8>,
    new_version: &str,
    new_archive: Vec<u8>,
) {
    assert_ne!(
        old_version, new_version,
        "acceptance requires two distinct published versions"
    );
    assert_ne!(
        old_archive, new_archive,
        "acceptance requires two distinct release tarballs"
    );
    let target = host_target();
    let expected_old_bin =
        archive::extract_for_target(&old_archive, true).expect("old archive matches bare `kanade`");
    let expected_new_bin =
        archive::extract_for_target(&new_archive, true).expect("new archive matches bare `kanade`");

    // ---- Disposable root 1: fresh install -> no-op -> update with running old CLI ----
    let fx = AcceptanceFx::new();
    let installer = fx.native_installer();
    let old_pkg = fx.sign_unchanged_archive(
        target,
        old_version,
        old_archive.clone(),
        "plan-old",
        "exec-old-fresh",
    );
    let old_noop_pkg = fx.sign_unchanged_archive(
        target,
        old_version,
        old_archive.clone(),
        "plan-old-noop",
        "exec-old-noop",
    );
    let new_pkg = fx.sign_unchanged_archive(
        target,
        new_version,
        new_archive.clone(),
        "plan-new",
        "exec-new-update",
    );

    let fresh = installer
        .install(
            &fx.store,
            &old_pkg.inputs(&fx.host),
            &old_pkg.approval(),
            &old_pkg.exec(),
        )
        .expect("fresh install of old published tarball");
    assert_eq!(fresh.outcome, InstallOutcome::Installed);
    assert_eq!(fresh.staging_cleanup, None);
    assert_eq!(
        fresh.execution,
        ExecutionObservation::VersionObserved {
            line: format!("kanade {old_version}")
        }
    );
    assert_eq!(
        std::fs::read(fx.exe_path()).expect("read installed old exe"),
        expected_old_bin
    );
    let old_meta = std::fs::metadata(fx.exe_path()).expect("stat installed old exe");
    assert_eq!(
        (old_meta.uid(), old_meta.gid(), old_meta.mode() & 0o7777),
        (fx.roots.owner.uid, fx.roots.owner.gid, 0o755)
    );
    let old_receipt_raw = std::fs::read(fx.receipt_path()).expect("read old receipt");
    let old_receipt = Receipt::parse(&old_receipt_raw).expect("parse old receipt");
    assert_eq!(old_receipt.body.identity.version().as_str(), old_version);
    assert_eq!(old_receipt.body.trust_set_id, TRUST_SET_ID);
    assert_eq!(
        old_receipt.body.artifact_sha256,
        ArtifactSha256::of(&old_archive)
    );
    assert_eq!(
        old_receipt.body.binary_sha256,
        ArtifactSha256::of(&expected_old_bin)
    );
    fx.assert_staging_clean();
    println!("KANADE_ACCEPTANCE_PASS fresh_install");
    run_installed_version(&fx.exe_path(), old_version);
    println!("KANADE_ACCEPTANCE_PASS real_version");

    // Same-version no-op: executable, receipt, and inodes remain unchanged.
    let before_noop = fx.snapshot();
    let old_exe_id = dev_ino(&fx.exe_path());
    let old_receipt_id = dev_ino(&fx.receipt_path());
    let noop = installer
        .install(
            &fx.store,
            &old_noop_pkg.inputs(&fx.host),
            &old_noop_pkg.approval(),
            &old_noop_pkg.exec(),
        )
        .expect("same-version no-op");
    assert_eq!(noop.outcome, InstallOutcome::NoOp);
    assert_eq!(noop.execution, ExecutionObservation::NotObserved);
    assert_eq!(noop.staging_cleanup, None);
    assert_eq!(fx.snapshot(), before_noop);
    assert_eq!(dev_ino(&fx.exe_path()), old_exe_id);
    assert_eq!(dev_ino(&fx.receipt_path()), old_receipt_id);
    assert_eq!(
        std::fs::read(fx.receipt_path()).expect("read receipt after no-op"),
        old_receipt_raw
    );
    println!("KANADE_ACCEPTANCE_PASS same_version_noop");

    // Update while old CLI stays running offline (`job validate <fifo>` with auto-update off).
    let cli_runtime = tempfile::tempdir().expect("create isolated CLI runtime dir");
    let fifo_path = cli_runtime.path().join("job.yaml");
    create_fifo(&fifo_path);
    let mut old_cli = ChildGuard::new(
        Command::new(fx.exe_path())
            .args(["job", "validate"])
            .arg(&fifo_path)
            .env_clear()
            .env("KANADE_NO_AUTOUPDATE", "1")
            .env("HOME", cli_runtime.path())
            .env("XDG_CONFIG_HOME", cli_runtime.path().join("config"))
            .env("XDG_CACHE_HOME", cli_runtime.path().join("cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn old CLI job validate on FIFO"),
    );
    let mut fifo_writer = wait_for_old_cli_on_fifo(old_cli.as_mut(), &fifo_path, old_exe_id);
    let proc_exe = PathBuf::from(format!("/proc/{}/exe", old_cli.as_mut().id()));

    let updated = installer
        .install(
            &fx.store,
            &new_pkg.inputs(&fx.host),
            &new_pkg.approval(),
            &new_pkg.exec(),
        )
        .expect("update from old to new published tarball");
    assert_eq!(updated.outcome, InstallOutcome::Updated);
    assert_eq!(updated.staging_cleanup, None);
    assert_eq!(
        updated.execution,
        ExecutionObservation::VersionObserved {
            line: format!("kanade {new_version}")
        }
    );
    assert_ne!(dev_ino(&fx.exe_path()), old_exe_id);
    assert_eq!(
        std::fs::read(fx.exe_path()).expect("read installed new exe"),
        expected_new_bin
    );
    let new_receipt = Receipt::parse(&std::fs::read(fx.receipt_path()).expect("read new receipt"))
        .expect("parse new receipt");
    assert_eq!(new_receipt.body.identity.version().as_str(), new_version);
    assert_eq!(
        new_receipt.body.artifact_sha256,
        ArtifactSha256::of(&new_archive)
    );
    assert_eq!(
        new_receipt.body.binary_sha256,
        ArtifactSha256::of(&expected_new_bin)
    );
    fx.assert_staging_clean();
    run_installed_version(&fx.exe_path(), new_version);

    // Old CLI must still be alive on its displaced original inode after the swap.
    assert!(
        old_cli
            .as_mut()
            .try_wait()
            .expect("poll old CLI after update")
            .is_none(),
        "old CLI must keep running through the atomic binary update"
    );
    assert_eq!(
        dev_ino(&proc_exe),
        old_exe_id,
        "old CLI /proc/<pid>/exe must still reference the original inode"
    );
    fifo_writer
        .write_all(OFFLINE_JOB_YAML.as_bytes())
        .expect("write valid job YAML to FIFO");
    drop(fifo_writer);
    wait_for_child_success(old_cli.take());
    println!("KANADE_ACCEPTANCE_PASS update_running_old_cli");

    // ---- Disposable root 2: interrupted update (Fault::Crash) + recovery ----
    // Note: deterministic transaction interruption via Fault::Crash, not real SIGKILL/power loss.
    let recovery_fx = AcceptanceFx::new();
    let recovery_installer = recovery_fx.native_installer();
    let base_old = recovery_fx.sign_unchanged_archive(
        target,
        old_version,
        old_archive,
        "plan-recovery-old",
        "exec-recovery-old",
    );
    let interrupted_new = recovery_fx.sign_unchanged_archive(
        target,
        new_version,
        new_archive,
        "plan-recovery-new",
        "exec-recovery-new",
    );
    assert_eq!(
        recovery_installer
            .install(
                &recovery_fx.store,
                &base_old.inputs(&recovery_fx.host),
                &base_old.approval(),
                &base_old.exec(),
            )
            .expect("seed prior release in recovery root")
            .outcome,
        InstallOutcome::Installed
    );
    let prior_exe_bytes = std::fs::read(recovery_fx.exe_path()).expect("read prior exe");
    let prior_receipt_bytes =
        std::fs::read(recovery_fx.receipt_path()).expect("read prior receipt");
    let prior_receipt = Receipt::parse(&prior_receipt_bytes).expect("parse prior receipt");
    assert_eq!(prior_exe_bytes, expected_old_bin);
    assert_eq!(prior_receipt.body.identity, old_receipt.body.identity);
    assert_eq!(prior_receipt.body.trust_set_id, TRUST_SET_ID);
    assert_eq!(
        prior_receipt.body.artifact_sha256,
        old_receipt.body.artifact_sha256
    );
    assert_eq!(
        prior_receipt.body.binary_sha256,
        old_receipt.body.binary_sha256
    );
    let prior_exe_id = dev_ino(&recovery_fx.exe_path());
    let prior_receipt_id = dev_ino(&recovery_fx.receipt_path());

    let crashing = recovery_fx
        .native_installer()
        .with_faults(Box::new(FaultHook(Box::new(|point| {
            if point == Point::AfterPhase(Phase::ReceiptWritten) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        }))));
    assert_eq!(
        crashing.install(
            &recovery_fx.store,
            &interrupted_new.inputs(&recovery_fx.host),
            &interrupted_new.approval(),
            &interrupted_new.exec(),
        ),
        Err(InstallError::Interrupted)
    );
    assert_eq!(recovery_fx.journal().phase, Phase::ReceiptWritten);
    assert_ne!(dev_ino(&recovery_fx.exe_path()), prior_exe_id);
    assert_ne!(dev_ino(&recovery_fx.receipt_path()), prior_receipt_id);
    assert_eq!(
        std::fs::read(recovery_fx.exe_path()).expect("read swapped exe before recovery"),
        expected_new_bin
    );
    let swapped_receipt = Receipt::parse(
        &std::fs::read(recovery_fx.receipt_path()).expect("read swapped receipt before recovery"),
    )
    .expect("parse swapped receipt before recovery");
    assert_eq!(swapped_receipt.body.identity, new_receipt.body.identity);
    assert_eq!(swapped_receipt.body.trust_set_id, TRUST_SET_ID);
    assert_eq!(
        swapped_receipt.body.artifact_sha256,
        new_receipt.body.artifact_sha256
    );
    assert_eq!(
        swapped_receipt.body.binary_sha256,
        new_receipt.body.binary_sha256
    );

    // Revoke the test-only publisher key before recovery to prove restoration
    // does not require renewed approval or active publisher trust.
    recovery_fx.set_trust(&[], &[&recovery_fx.publisher_key], 2);

    let recovered = recovery_fx
        .native_installer()
        .recover_linux()
        .expect("recover interrupted update");
    assert!(recovered.is_some(), "expected rollback recovery summary");
    assert_eq!(recovery_fx.journal().phase, Phase::RolledBack);
    recovery_fx.assert_staging_clean();
    assert_eq!(
        std::fs::read(recovery_fx.exe_path()).expect("read restored exe"),
        prior_exe_bytes
    );
    assert_eq!(
        std::fs::read(recovery_fx.receipt_path()).expect("read restored receipt"),
        prior_receipt_bytes
    );
    assert_eq!(dev_ino(&recovery_fx.exe_path()), prior_exe_id);
    assert_eq!(dev_ino(&recovery_fx.receipt_path()), prior_receipt_id);
    run_installed_version(&recovery_fx.exe_path(), old_version);

    // Re-running recovery after rollback must be an idempotent no-op.
    assert_eq!(
        recovery_fx
            .native_installer()
            .recover_linux()
            .expect("second recovery no-op"),
        None
    );
    assert_eq!(dev_ino(&recovery_fx.exe_path()), prior_exe_id);
    assert_eq!(dev_ino(&recovery_fx.receipt_path()), prior_receipt_id);
    assert_eq!(
        std::fs::read(recovery_fx.exe_path()).expect("read exe after second recovery"),
        prior_exe_bytes
    );
    assert_eq!(
        std::fs::read(recovery_fx.receipt_path()).expect("read receipt after second recovery"),
        prior_receipt_bytes
    );
    println!("KANADE_ACCEPTANCE_PASS receipt_swap_interruption_recovery");
}

#[derive(serde::Deserialize)]
struct ArchivePin {
    tag: String,
    version: String,
    arch: String,
    asset_name: String,
    size: u64,
    sha256: String,
}

impl ArchivePin {
    fn read_verified(&self, cache: &Path) -> Vec<u8> {
        let path = cache.join(format!("{}-{}", self.tag, self.asset_name));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        assert_eq!(
            bytes.len() as u64,
            self.size,
            "{}: pinned size",
            path.display()
        );
        assert_eq!(
            String::from(ArtifactSha256::of(&bytes)),
            self.sha256.to_ascii_lowercase(),
            "{}: pinned SHA-256",
            path.display()
        );
        bytes
    }
}

fn archive_inputs(arch: &str) -> ([ArchivePin; 2], PathBuf) {
    let pins_json = std::env::var_os("KANADE_ACCEPTANCE_PINS_FILE")
        .map(|path| std::fs::read_to_string(path).expect("read KANADE_ACCEPTANCE_PINS_FILE"));
    let mut pins: BTreeMap<String, [ArchivePin; 2]> =
        serde_json::from_str(pins_json.as_deref().unwrap_or(include_str!(
            "../../../../scripts/ci/linux_cli_acceptance_pins.json"
        )))
        .expect("parse release pins");
    let pair = pins.remove(arch).expect("release pins for selected arch");
    assert!(pair.iter().all(|pin| pin.arch == arch), "pin arch mismatch");
    let cache = std::env::var_os("KANADE_ACCEPTANCE_CACHE_DIR")
        .expect("set KANADE_ACCEPTANCE_CACHE_DIR to the tarball cache");
    (pair, PathBuf::from(cache))
}

#[test]
fn acceptance_job_manifest_yaml_validates_offline() {
    let manifest: Manifest =
        kanade_shared::strict::from_yaml_str(OFFLINE_JOB_YAML).expect("strict YAML parse");
    manifest.validate().expect("offline job manifest validates");
}

#[test]
fn legacy_suffixed_member_fixture_is_rejected_without_writes_or_probe() {
    for (target, member) in [
        (CliTarget::LinuxX64, "kanade-x86_64-unknown-linux-musl"),
        (CliTarget::LinuxArm64, "kanade-aarch64-unknown-linux-musl"),
    ] {
        let tarball =
            super::archive::test_support::build(&[(member, b'0', 0o755, "", b"legacy-elf")]);
        verify_legacy_archive_rejection(target, "0.109.0", tarball, member);
    }
}

#[test]
#[ignore = "opt-in offline Linux admin CLI acceptance requiring two compliant published official tarballs"]
fn official_linux_cli_release_lifecycle() {
    let ([old, new], cache) = archive_inputs(std::env::consts::ARCH);
    verify_offline_lifecycle(
        &old.version,
        old.read_verified(&cache),
        &new.version,
        new.read_verified(&cache),
    );
}

#[test]
#[ignore = "opt-in legacy official release rejection evidence for unmodified tarballs"]
fn official_linux_cli_legacy_rejection() {
    let version = std::env::var("KANADE_ACCEPTANCE_REJECT_VERSION")
        .expect("set KANADE_ACCEPTANCE_REJECT_VERSION");
    let arch =
        std::env::var("KANADE_ACCEPTANCE_REJECT_ARCH").expect("set KANADE_ACCEPTANCE_REJECT_ARCH");
    let (pair, cache) = archive_inputs(&arch);
    let pin = pair
        .iter()
        .find(|pin| pin.version == version)
        .expect("release pin for selected version");
    let expected_member = format!("kanade-{arch}-unknown-linux-musl");
    verify_legacy_archive_rejection(
        parse_target(&arch),
        &version,
        pin.read_verified(&cache),
        &expected_member,
    );
}
