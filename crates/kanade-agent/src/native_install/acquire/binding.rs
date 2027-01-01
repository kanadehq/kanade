//! Bind a deployment to the actual signed v2 bytes. Everything the installer
//! needs comes out of those bytes: the plan, the job and the approval facts
//! travel inside the signed command (`DeployEvidence`), and the digests are
//! recomputed here against this host's exact pc_id and clock.
//! `VerifiedTypedEnvelope` alone is not an input: its fields are public and it
//! does not retain the verified recipient. [`SignedDeployment::verify`]
//! re-verifies the bytes, under the command keys trusted at that moment, at
//! every handoff.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use kanade_shared::deploy_evidence::{EvidenceError, verify_signed_evidence};
use kanade_shared::signing::{KeyRing, SigHeaders};
use kanade_shared::typed_operation::{DeployCliSpec, TypedOperation};
use kanade_shared::wire::{EnvelopeError, TypedCommand, verify_typed_envelope};

use crate::native_install::model::{Approval, CliTarget, ExecContext};

/// The command-signing keys trusted **now**. Read at every verification, so a
/// key removed from the local keyring stops a deployment that has not reached
/// the installer yet.
pub(crate) trait CommandKeys: Sync {
    fn current(&self) -> KeyRing;
}

impl CommandKeys for KeyRing {
    fn current(&self) -> KeyRing {
        self.clone()
    }
}

pub(crate) struct SignedDeployment<'a> {
    keys: &'a dyn CommandKeys,
    /// The local agent's exact registered PC id, not a value parsed from `body`.
    target: &'a str,
    body: &'a [u8],
    headers: &'a SigHeaders,
    approval: Approval,
    exec: ExecContext,
}

impl std::fmt::Debug for SignedDeployment<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedDeployment")
            .field("target", &self.target)
            .field("exec", &self.exec)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindingError {
    Envelope,
    Clock,
    Expired,
    NotYetValid,
    EvidenceMissing,
    NotTargeted,
    Authorization,
    Unsupported,
    /// Signed by an audited (break-glass) key, which never approves a
    /// deployment: only the Backend's ordinary command key does.
    AuditedKey,
}

impl BindingError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Envelope => "invalid_envelope",
            Self::Clock => "clock_uncertain",
            Self::Expired => "authorization_expired",
            Self::NotYetValid => "plan_not_yet_valid",
            Self::EvidenceMissing => "evidence_missing",
            Self::NotTargeted => "not_a_plan_target",
            Self::Authorization => "authorization_mismatch",
            Self::Unsupported => "unsupported_platform",
            Self::AuditedKey => "audited_key_refused",
        }
    }
}

#[derive(Debug)]
pub(crate) struct BoundCli {
    operation: TypedOperation,
    start_deadline: DateTime<Utc>,
    plan_expires_at: i64,
    checked_at: DateTime<Utc>,
    timeout: Duration,
}

impl BoundCli {
    /// The signed job timeout. It bounds acquisition and every handoff check
    /// up to the installer's journal; a transaction already under way is
    /// completed or rolled back by the installer, never abandoned.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn operation(&self) -> &TypedOperation {
        &self.operation
    }

    pub(crate) fn spec(&self) -> &DeployCliSpec {
        match &self.operation {
            TypedOperation::DeployCli(spec) => spec,
            _ => unreachable!("only constructed for a bound CLI operation"),
        }
    }

    pub(crate) fn start_deadline(&self) -> DateTime<Utc> {
        self.start_deadline
    }

    pub(crate) fn plan_expired(&self, now: DateTime<Utc>, elapsed: Duration) -> bool {
        TimeDelta::from_std(elapsed)
            .ok()
            .and_then(|elapsed| self.checked_at.checked_add_signed(elapsed))
            .is_none_or(|projected| now.max(projected).timestamp() >= self.plan_expires_at)
    }
}

/// The CLI platforms this build installs. Windows and every other role are
/// refused before any fetch or write.
const CLI_TARGETS: [CliTarget; 3] = [
    CliTarget::MacosArm64,
    CliTarget::LinuxX64,
    CliTarget::LinuxArm64,
];

/// Verify a received typed envelope and its carried evidence for `target`.
/// Pure: no state is read but `keys` and nothing is written.
pub(crate) fn verify_command(
    keys: &dyn CommandKeys,
    target: &str,
    body: &[u8],
    headers: &SigHeaders,
    now: DateTime<Utc>,
) -> Result<(TypedCommand, DateTime<Utc>), BindingError> {
    use BindingError as E;
    let ring = keys.current();
    let verified =
        verify_typed_envelope(&ring, body, headers, target, now).map_err(|e| match e {
            EnvelopeError::Expired { .. } | EnvelopeError::KeyAgeExceeded { .. } => E::Expired,
            EnvelopeError::ClockAhead { .. } => E::Clock,
            _ => E::Envelope,
        })?;
    if ring
        .get(&verified.kid)
        .is_none_or(|(_, _, policy)| policy.audit_every_use)
    {
        return Err(E::AuditedKey);
    }
    check_command(&verified.command, target, now)?;
    Ok((verified.command, verified.start_deadline))
}

/// The checks on an already signature-verified typed command: a CLI
/// operation for a supported platform, and evidence that binds it and names
/// this host inside the plan's window.
pub(crate) fn check_command(
    command: &TypedCommand,
    target: &str,
    now: DateTime<Utc>,
) -> Result<(), BindingError> {
    use BindingError as E;
    let TypedOperation::DeployCli(spec) = &command.operation else {
        return Err(E::Unsupported);
    };
    if !CLI_TARGETS
        .into_iter()
        .any(|t| t.matches(&spec.artifact_identity))
    {
        return Err(E::Unsupported);
    }
    verify_signed_evidence(command, target, now.timestamp()).map_err(|e| match e {
        EvidenceError::Missing => E::EvidenceMissing,
        EvidenceError::Expired => E::Expired,
        EvidenceError::NotYetValid => E::NotYetValid,
        EvidenceError::NotTargeted => E::NotTargeted,
        EvidenceError::Binding(_) | EvidenceError::NoExecId => E::Authorization,
    })?;
    Ok(())
}

impl<'a> SignedDeployment<'a> {
    /// Verify the bytes once and keep the approval and exec ids they carry.
    pub(crate) fn open(
        keys: &'a dyn CommandKeys,
        target: &'a str,
        body: &'a [u8],
        headers: &'a SigHeaders,
        now: DateTime<Utc>,
    ) -> Result<Self, BindingError> {
        let (command, _) = verify_command(keys, target, body, headers, now)?;
        let exec = ExecContext {
            job_id: command.id.clone(),
            exec_id: command.exec_id.clone().ok_or(BindingError::Authorization)?,
        };
        exec.validate().map_err(|_| BindingError::Authorization)?;
        let evidence = command
            .deploy_evidence
            .as_ref()
            .ok_or(BindingError::EvidenceMissing)?;
        let approval = Approval::from_signed(evidence, target, now.timestamp())
            .map_err(|_| BindingError::Authorization)?;
        Ok(Self {
            keys,
            target,
            body,
            headers,
            approval,
            exec,
        })
    }

    pub(crate) fn approval(&self) -> &Approval {
        &self.approval
    }

    pub(crate) fn exec(&self) -> &ExecContext {
        &self.exec
    }

    /// Re-run with the current clock and keys at handoff, including after
    /// waiting for the installer lock. Envelope expiry is inclusive; plan
    /// expiry is not.
    pub(crate) fn verify(&self, now: DateTime<Utc>) -> Result<BoundCli, BindingError> {
        let (command, start_deadline) =
            verify_command(self.keys, self.target, self.body, self.headers, now)?;
        // The bytes are the ones `open` read; the ids cannot differ, but the
        // check costs nothing and keeps the receipt honest.
        if command.id != self.exec.job_id
            || command.exec_id.as_deref() != Some(self.exec.exec_id.as_str())
            || self.approval.target() != self.target
        {
            return Err(BindingError::Authorization);
        }
        let plan_expires_at = command
            .deploy_evidence
            .as_ref()
            .map(|e| e.plan.expires_at)
            .ok_or(BindingError::EvidenceMissing)?;
        Ok(BoundCli {
            operation: command.operation,
            start_deadline,
            plan_expires_at,
            checked_at: now,
            timeout: Duration::from_secs(command.timeout_secs),
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use kanade_shared::artifact::{
        ArtifactIdentity, ArtifactIntegrity, ArtifactRole, ArtifactSha256, DistroAbi,
        PackageFormat, TargetArch, TargetOs,
    };
    use kanade_shared::deploy_evidence::{ApprovalFacts, DeployEvidence};
    use kanade_shared::deploy_plan::{
        ExecutionPolicy, PLAN_RECORD_VERSION, PlanArtifact, PlanContent, job_manifest_digest,
    };
    use kanade_shared::manifest::Manifest;
    use kanade_shared::signing::{KeyPolicy, Signer, generate_keypair};
    use kanade_shared::wire::{TypedCommandRequest, sign_typed_envelope};

    pub(crate) const PC: &str = "PC-a";

    pub(crate) fn cli_operation() -> TypedOperation {
        let id = ArtifactIdentity::new(
            ArtifactRole::Cli,
            "1.2.3".parse().unwrap(),
            TargetOs::Linux,
            TargetArch::X86_64,
            DistroAbi::Musl,
            PackageFormat::TarGz,
        )
        .unwrap();
        TypedOperation::DeployCli(DeployCliSpec {
            package_object_key: id.app_package_key().unwrap(),
            artifact_identity: id,
            package_id: "com.kanade.cli".into(),
            artifact_sha256: ArtifactSha256::of(b"archive"),
            artifact_size_bytes: 7,
            manifest_sha256: ArtifactSha256::of(b"package manifest"),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        })
    }

    /// A CLI operation for `target` (Linux x86_64 when `None`), version
    /// `version`, for archive bytes the caller does not need to supply.
    pub(crate) fn operation_for(target: Option<CliTarget>, version: &str) -> TypedOperation {
        let (os, arch, abi) = target.unwrap_or(CliTarget::LinuxX64).platform();
        let id = ArtifactIdentity::new(
            ArtifactRole::Cli,
            version.parse().unwrap(),
            os,
            arch,
            abi,
            PackageFormat::TarGz,
        )
        .unwrap();
        let TypedOperation::DeployCli(spec) = cli_operation() else {
            unreachable!()
        };
        TypedOperation::DeployCli(DeployCliSpec {
            package_object_key: id.app_package_key().unwrap(),
            artifact_identity: id,
            ..spec
        })
    }

    /// Sign `c` for `pc_id` with `signer`.
    pub(crate) fn sign(
        signer: &Signer,
        pc_id: &str,
        c: Command,
        now: DateTime<Utc>,
    ) -> (Vec<u8>, SigHeaders) {
        sign_typed_envelope(signer, pc_id, c.envelope_expires_at, c.command, now).unwrap()
    }

    /// The parts of one signed typed command, built as the Backend would:
    /// the shared Manifest → Command conversion plus carried evidence.
    pub(crate) struct Command {
        pub(crate) command: TypedCommand,
        pub(crate) envelope_expires_at: DateTime<Utc>,
    }

    /// A consistent job, plan and evidence-bearing command for `targets`.
    pub(crate) fn command(
        operation: TypedOperation,
        now: DateTime<Utc>,
        plan_expires_at: i64,
        request_id: &str,
        exec_id: &str,
        plan_id: &str,
        targets: &[&str],
    ) -> Command {
        timed_command(
            operation,
            now,
            plan_expires_at,
            request_id,
            exec_id,
            plan_id,
            targets,
            "5m",
        )
    }

    /// [`command`] with the job's signed `timeout`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn timed_command(
        operation: TypedOperation,
        now: DateTime<Utc>,
        plan_expires_at: i64,
        request_id: &str,
        exec_id: &str,
        plan_id: &str,
        targets: &[&str],
        timeout: &str,
    ) -> Command {
        let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "job-1", "version": "1.0.0", "require_approval": true,
            "execute": {"kind":"typed_operation", "payload_version":1, "timeout": timeout,
                        "run_as":"system", "operation": operation},
            "deploy_authorization": {"plan_id": plan_id, "plan_digest": ArtifactSha256::of(b"")}
        }))
        .unwrap();
        let mut targets: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
        targets.sort();
        let content = PlanContent {
            record_version: PLAN_RECORD_VERSION,
            plan_id: plan_id.into(),
            job_id: manifest.id.clone(),
            job_manifest_digest: job_manifest_digest(&manifest).unwrap(),
            role: operation.expected_role(),
            artifact: PlanArtifact {
                identity: operation.artifact_identity().clone(),
                integrity: ArtifactIntegrity {
                    sha256: *operation.artifact_sha256(),
                    size_bytes: operation.artifact_size_bytes(),
                },
                manifest_sha256: *operation.manifest_sha256(),
            },
            operation,
            targets,
            not_before: now.timestamp() - 1,
            expires_at: plan_expires_at,
            execution_policy: ExecutionPolicy::SingleUsePerTarget,
        };
        manifest.deploy_authorization.as_mut().unwrap().plan_digest = content.digest();
        let evidence = DeployEvidence {
            job: serde_json::to_value(&manifest).unwrap(),
            approval: ApprovalFacts {
                approved_by: "operator".into(),
                revision: 2,
            },
            adoption: None,
            result_key: None,
            plan: content,
        };
        let command = TypedCommand::from_manifest(
            &manifest,
            TypedCommandRequest {
                request_id: request_id.into(),
                exec_id: Some(exec_id.into()),
                deadline_at: Some(now + TimeDelta::minutes(2)),
                job_manifest_digest: evidence.plan.job_manifest_digest,
                expected: evidence.plan.artifact.expected(),
            },
        )
        .unwrap()
        .with_evidence(evidence)
        .unwrap();
        Command {
            command,
            envelope_expires_at: now + TimeDelta::minutes(5),
        }
    }

    pub(crate) fn backend_signer() -> (Signer, KeyRing) {
        let signer = Signer::new(generate_keypair().unwrap(), "backend");
        let mut ring = KeyRing::new();
        ring.insert(
            signer.kid(),
            signer.verifying_key(),
            KeyPolicy::backend("test"),
        );
        (signer, ring)
    }

    /// A disposable signer and a real wire signature over a self-contained
    /// typed command for an offline CLI package.
    pub(crate) struct Evidence {
        pub(crate) ring: KeyRing,
        pub(crate) signer: Signer,
        pub(crate) body: Vec<u8>,
        pub(crate) headers: SigHeaders,
        pub(crate) now: DateTime<Utc>,
    }

    impl Evidence {
        pub(crate) fn new(operation: TypedOperation, now: DateTime<Utc>) -> Self {
            Self::with_plan_expiry(operation, now, now.timestamp() + 240)
        }

        pub(crate) fn with_plan_expiry(
            operation: TypedOperation,
            now: DateTime<Utc>,
            expires_at: i64,
        ) -> Self {
            let (signer, ring) = backend_signer();
            let c = command(
                operation,
                now,
                expires_at,
                "req-1",
                "exec-1",
                "plan-1",
                &[PC],
            );
            let (body, headers) =
                sign_typed_envelope(&signer, PC, c.envelope_expires_at, c.command, now).unwrap();
            Self {
                ring,
                signer,
                body,
                headers,
                now,
            }
        }

        pub(crate) fn signed(&self) -> SignedDeployment<'_> {
            SignedDeployment::open(&self.ring, PC, &self.body, &self.headers, self.now).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Evidence, PC, backend_signer, cli_operation, command};
    use super::*;
    use kanade_shared::artifact::ArtifactSha256;
    use kanade_shared::signing::{KeyPolicy, Signer, generate_keypair};
    use kanade_shared::wire::sign_typed_envelope;
    use serde_json::{Value, json};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    #[test]
    fn only_returns_the_approved_cli_and_respects_the_signed_start_deadline() {
        let op = cli_operation();
        let evidence = Evidence::new(op.clone(), now());
        let deadline = now() + TimeDelta::minutes(2);
        let signed = evidence.signed();
        let bound = signed.verify(deadline).unwrap();
        assert_eq!(bound.operation(), &op);
        assert_eq!(bound.spec().manifest_sha256, *op.manifest_sha256());
        assert_eq!(bound.start_deadline(), deadline);
        assert_eq!(signed.exec().job_id, "job-1");
        assert_eq!(signed.exec().exec_id, "exec-1");
        assert_eq!(signed.approval().plan_id(), "plan-1");
        assert_eq!(
            signed
                .verify(deadline + TimeDelta::milliseconds(1))
                .unwrap_err(),
            BindingError::Expired
        );
    }

    #[test]
    fn even_a_genuine_signature_cannot_substitute_another_job_plan_or_package() {
        let op = cli_operation();
        let evidence = Evidence::new(op.clone(), now());
        let template: Value = serde_json::from_slice(&evidence.body).unwrap();
        for (field, replacement) in [
            ("/command/id", json!("other")),
            ("/command/version", json!("9.9.9")),
            ("/command/exec_id", Value::Null),
            ("/command/timeout_secs", json!(5)),
            ("/command/deploy_authorization/plan_id", json!("plan-2")),
            (
                "/command/deploy_authorization/plan_digest",
                json!(ArtifactSha256::of(b"other")),
            ),
            (
                "/command/deploy_authorization/manifest_digest",
                json!(op.manifest_sha256()),
            ),
            (
                "/command/operation/spec/package_id",
                json!("com.kanade.other"),
            ),
            ("/command/deploy_evidence/plan/expires_at", json!(1)),
            ("/command/deploy_evidence/job/version", json!("2.0.0")),
            ("/command/deploy_evidence/approval/approved_by", json!("")),
        ] {
            let mut envelope = template.clone();
            *envelope.pointer_mut(field).unwrap() = replacement;
            let body = serde_json::to_vec(&envelope).unwrap();
            let headers = evidence.signer.headers(&body, now().timestamp_millis());
            let err =
                SignedDeployment::open(&evidence.ring, PC, &body, &headers, now()).unwrap_err();
            assert!(
                matches!(err, BindingError::Envelope | BindingError::Authorization),
                "{field}: {err:?}"
            );
        }
        // Evidence removed entirely: a genuine command without it never runs.
        let mut envelope = template;
        envelope["command"]
            .as_object_mut()
            .unwrap()
            .remove("deploy_evidence");
        let body = serde_json::to_vec(&envelope).unwrap();
        let headers = evidence.signer.headers(&body, now().timestamp_millis());
        assert_eq!(
            SignedDeployment::open(&evidence.ring, PC, &body, &headers, now()).unwrap_err(),
            BindingError::EvidenceMissing
        );
    }

    #[test]
    fn verified_recipient_must_be_this_host_and_a_plan_target() {
        let evidence = Evidence::new(cli_operation(), now());
        let mut envelope: Value = serde_json::from_slice(&evidence.body).unwrap();
        envelope["target_pc_id"] = json!(PC.to_ascii_lowercase());
        let body = serde_json::to_vec(&envelope).unwrap();
        let headers = evidence.signer.headers(&body, now().timestamp_millis());
        assert_eq!(
            SignedDeployment::open(&evidence.ring, PC, &body, &headers, now()).unwrap_err(),
            BindingError::Envelope
        );
        assert_eq!(
            SignedDeployment::open(&evidence.ring, "pc-a", &body, &headers, now()).unwrap_err(),
            BindingError::NotTargeted
        );

        // Addressed to this host, signed, but for a plan naming someone else.
        let (signer, ring) = backend_signer();
        let c = command(
            cli_operation(),
            now(),
            now().timestamp() + 240,
            "r",
            "e",
            "plan-1",
            &["other-PC"],
        );
        let (body, headers) =
            sign_typed_envelope(&signer, PC, c.envelope_expires_at, c.command, now()).unwrap();
        assert_eq!(
            SignedDeployment::open(&ring, PC, &body, &headers, now()).unwrap_err(),
            BindingError::NotTargeted
        );
    }

    #[test]
    fn an_audited_break_glass_key_never_approves_a_deployment() {
        let evidence = Evidence::new(cli_operation(), now());
        let mut ring = KeyRing::new();
        ring.insert(
            evidence.signer.kid(),
            evidence.signer.verifying_key(),
            KeyPolicy::break_glass("break-glass", Duration::from_secs(3600)),
        );
        assert_eq!(
            SignedDeployment::open(&ring, PC, &evidence.body, &evidence.headers, now())
                .unwrap_err(),
            BindingError::AuditedKey
        );
    }

    #[test]
    fn requires_a_trusted_key_and_a_valid_signature_over_the_received_bytes() {
        let mut evidence = Evidence::new(cli_operation(), now());
        let signed_once = evidence.body.clone();
        evidence.body.push(b' ');
        assert_eq!(
            SignedDeployment::open(&evidence.ring, PC, &evidence.body, &evidence.headers, now())
                .unwrap_err(),
            BindingError::Envelope
        );
        // Same kid, different key: not the trusted signer.
        let other = Signer::new(generate_keypair().unwrap(), evidence.signer.kid());
        let headers = other.headers(&signed_once, now().timestamp_millis());
        assert_eq!(
            SignedDeployment::open(&evidence.ring, PC, &signed_once, &headers, now()).unwrap_err(),
            BindingError::Envelope
        );
        // A key removed from the ring after `open` stops the next handoff.
        struct Swappable(std::sync::Mutex<KeyRing>);
        impl CommandKeys for Swappable {
            fn current(&self) -> KeyRing {
                self.0.lock().unwrap().clone()
            }
        }
        let keys = Swappable(std::sync::Mutex::new(evidence.ring.clone()));
        let signed =
            SignedDeployment::open(&keys, PC, &signed_once, &evidence.headers, now()).unwrap();
        signed.verify(now()).unwrap();
        let mut rotated = KeyRing::new();
        rotated.insert(
            other.kid(),
            other.verifying_key(),
            KeyPolicy::backend("other"),
        );
        *keys.0.lock().unwrap() = rotated;
        assert_eq!(signed.verify(now()).unwrap_err(), BindingError::Envelope);
    }

    #[test]
    fn other_roles_and_platforms_are_unsupported() {
        use kanade_shared::artifact::{
            ArtifactIdentity, ArtifactRole, DistroAbi, PackageFormat, TargetArch, TargetOs,
        };
        let windows = ArtifactIdentity::new(
            ArtifactRole::Cli,
            "1.2.3".parse().unwrap(),
            TargetOs::Windows,
            TargetArch::X86_64,
            DistroAbi::Msvc,
            PackageFormat::Zip,
        )
        .unwrap();
        let TypedOperation::DeployCli(mut spec) = cli_operation() else {
            unreachable!()
        };
        spec.package_object_key = windows.app_package_key().unwrap();
        spec.artifact_identity = windows;
        let (signer, ring) = backend_signer();
        let c = command(
            TypedOperation::DeployCli(spec),
            now(),
            now().timestamp() + 240,
            "r",
            "e",
            "plan-1",
            &[PC],
        );
        let (body, headers) =
            sign_typed_envelope(&signer, PC, c.envelope_expires_at, c.command, now()).unwrap();
        assert_eq!(
            SignedDeployment::open(&ring, PC, &body, &headers, now()).unwrap_err(),
            BindingError::Unsupported
        );
    }

    #[test]
    fn plan_expiry_cannot_be_extended_by_rewinding_the_wall_clock() {
        let start = now() + TimeDelta::milliseconds(250);
        let expires_at = now().timestamp() + 10;
        let evidence = Evidence::with_plan_expiry(cli_operation(), start, expires_at);
        let bound = evidence.signed().verify(start).unwrap();
        let rewound = now() + TimeDelta::seconds(9);
        assert!(!bound.plan_expired(rewound, Duration::from_millis(9_749)));
        assert!(bound.plan_expired(rewound, Duration::from_millis(9_750)));
        assert!(bound.plan_expired(rewound, Duration::from_secs(11)));
        let wall_expiry = now() + TimeDelta::seconds(10);
        assert!(bound.plan_expired(wall_expiry, Duration::from_secs(9)));
    }

    #[test]
    fn rechecks_exclusive_plan_expiry_even_if_envelope_is_still_current() {
        let mut evidence = Evidence::new(cli_operation(), now());
        let mut envelope: Value = serde_json::from_slice(&evidence.body).unwrap();
        envelope["command"]["deadline_at"] = Value::Null;
        evidence.body = serde_json::to_vec(&envelope).unwrap();
        evidence.headers = evidence
            .signer
            .headers(&evidence.body, now().timestamp_millis());
        let expires = now() + TimeDelta::minutes(4);
        let signed = evidence.signed();
        assert!(signed.verify(expires - TimeDelta::milliseconds(1)).is_ok());
        assert_eq!(signed.verify(expires).unwrap_err(), BindingError::Expired);
    }
}
