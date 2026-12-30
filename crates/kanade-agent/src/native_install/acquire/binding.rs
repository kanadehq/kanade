//! Bind the local approval and backend decision to the actual signed v2 bytes.
//! `VerifiedTypedEnvelope` alone is not an input: its fields are public and it
//! does not retain the verified recipient. Verify here against the local PC.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use kanade_shared::deploy_plan::{AuthorizedDeployment, DeployRefusal, evaluate};
use kanade_shared::signing::{KeyRing, SigHeaders, fingerprint};
use kanade_shared::typed_operation::{DeployCliSpec, TypedOperation, parse_typed_timeout};
use kanade_shared::wire::{EnvelopeError, verify_typed_envelope};

use crate::native_install::model::{Approval, CliTarget, ExecContext, ExistingObservation};

pub(crate) struct SignedDeployment<'a> {
    pub(crate) authorized: &'a AuthorizedDeployment,
    pub(crate) approval: &'a Approval,
    pub(crate) exec: &'a ExecContext,
    /// The local agent's exact registered PC id, not a value parsed from `body`.
    pub(crate) target: &'a str,
    pub(crate) ring: &'a KeyRing,
    pub(crate) body: &'a [u8],
    pub(crate) headers: &'a SigHeaders,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindingError {
    Envelope,
    Clock,
    Expired,
    Authorization,
    Unsupported,
}

impl BindingError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Envelope => "invalid_envelope",
            Self::Clock => "clock_uncertain",
            Self::Expired => "authorization_expired",
            Self::Authorization => "authorization_mismatch",
            Self::Unsupported => "unsupported_platform",
        }
    }
}

#[derive(Debug)]
pub(crate) struct BoundCli {
    operation: TypedOperation,
    start_deadline: DateTime<Utc>,
    plan_expires_at: i64,
    checked_at: DateTime<Utc>,
}

impl BoundCli {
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

impl SignedDeployment<'_> {
    /// Re-run with the current clock at handoff, including after waiting for
    /// the installer lock. Envelope expiry is inclusive; plan expiry is not.
    pub(crate) fn verify(&self, now: DateTime<Utc>) -> Result<BoundCli, BindingError> {
        use BindingError as E;
        let verified = verify_typed_envelope(self.ring, self.body, self.headers, self.target, now)
            .map_err(|e| match e {
                EnvelopeError::Expired { .. } | EnvelopeError::KeyAgeExceeded { .. } => E::Expired,
                EnvelopeError::ClockAhead { .. } => E::Clock,
                _ => E::Envelope,
            })?;
        let command = verified.command;
        self.exec.validate().map_err(|_| E::Authorization)?;
        let gate = self.approval.gate_at(now.timestamp());
        let authorized = evaluate(&gate).map_err(|e| match e {
            DeployRefusal::Expired => E::Expired,
            _ => E::Authorization,
        })?;
        let plan = &gate.plan.ok_or(E::Authorization)?.content;
        let job = gate.manifest.execute.typed().ok_or(E::Authorization)?;
        let auth = &command.deploy_authorization;
        let (kid, key, _) = self.ring.get(&verified.kid).ok_or(E::Envelope)?;
        let signer = gate.signer.and_then(|s| s.rsplit_once(':'));
        if !signer.is_some_and(|(id, fp)| id == kid && fp == fingerprint(key))
            || &authorized != self.authorized
            || self.approval.target() != self.target
            || !authorized.targets.iter().any(|t| t == self.target)
            || auth.plan_id != authorized.plan_id
            || auth.plan_digest != authorized.plan_digest
            || auth.manifest_digest != plan.job_manifest_digest
            || command.id != self.exec.job_id
            || command.id != plan.job_id
            || command.version != gate.manifest.version
            || command.exec_id.as_deref() != Some(self.exec.exec_id.as_str())
            || command.timeout_secs
                != parse_typed_timeout(&job.timeout)
                    .map_err(|_| E::Authorization)?
                    .as_secs()
            || command.operation != plan.operation
        {
            return Err(E::Authorization);
        }
        let TypedOperation::DeployCli(spec) = &command.operation else {
            return Err(E::Unsupported);
        };
        if ![
            CliTarget::MacosArm64,
            CliTarget::LinuxX64,
            CliTarget::LinuxArm64,
        ]
        .into_iter()
        .any(|t| t.matches(&spec.artifact_identity))
        {
            return Err(E::Unsupported);
        }
        if spec.adoption_observation_sha256
            != self.approval.adoption().map(ExistingObservation::digest)
        {
            return Err(E::Authorization);
        }
        Ok(BoundCli {
            operation: command.operation,
            start_deadline: verified.start_deadline,
            plan_expires_at: plan.expires_at,
            checked_at: now,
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
    use kanade_shared::deploy_plan::{
        CapabilityEvidence, DispatchActor, ExecutionPolicy, GateInput, PLAN_RECORD_VERSION,
        PlanArtifact, PlanContent, PlanRecord, PlanState, Principal, RequestedScope, TargetFacts,
        job_manifest_digest,
    };
    use kanade_shared::manifest::Manifest;
    use kanade_shared::signing::{KeyPolicy, Signer, generate_keypair};
    use kanade_shared::wire::{
        DeployCapabilities, DeployHandler, OPERATION_DEPLOY_CLI, PROTOCOL_V2,
        TYPED_DEPLOY_CONTRACT_V1, TypedCommand, TypedCommandRequest, sign_typed_envelope,
    };

    pub(super) const PC: &str = "PC-a";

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

    /// A disposable approval and real wire signature for an offline CLI package.
    pub(crate) struct Evidence {
        pub(super) authorized: AuthorizedDeployment,
        approval: Approval,
        exec: ExecContext,
        pub(super) ring: KeyRing,
        pub(super) signer: Signer,
        pub(super) body: Vec<u8>,
        pub(super) headers: SigHeaders,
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
            let signer = Signer::new(generate_keypair().unwrap(), "backend");
            let mut ring = KeyRing::new();
            ring.insert(
                signer.kid(),
                signer.verifying_key(),
                KeyPolicy::backend("test"),
            );
            let key_id = ring.kid_fingerprints().next().unwrap();
            let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
                "id": "job-1", "version": "1.0.0", "require_approval": true,
                "execute": {"kind":"typed_operation", "payload_version":1, "timeout":"1m",
                            "run_as":"system", "operation": operation},
                "deploy_authorization": {"plan_id":"plan-1", "plan_digest": ArtifactSha256::of(b"")}
            }))
            .unwrap();
            let os = operation.artifact_identity().os();
            let arch = operation.artifact_identity().arch();
            let content = PlanContent {
                record_version: PLAN_RECORD_VERSION,
                plan_id: "plan-1".into(),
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
                targets: vec![PC.into()],
                not_before: now.timestamp() - 1,
                expires_at,
                execution_policy: ExecutionPolicy::SingleUsePerTarget,
            };
            let digest = content.digest();
            manifest.deploy_authorization.as_mut().unwrap().plan_digest = digest;
            let command = TypedCommand::from_manifest(
                &manifest,
                TypedCommandRequest {
                    request_id: "req-1".into(),
                    exec_id: Some("exec-1".into()),
                    deadline_at: Some(now + TimeDelta::minutes(2)),
                    job_manifest_digest: content.job_manifest_digest,
                    expected: content.artifact.expected(),
                },
            )
            .unwrap();
            let exec = ExecContext {
                job_id: command.id.clone(),
                exec_id: command.exec_id.clone().unwrap(),
            };
            let (body, headers) =
                sign_typed_envelope(&signer, PC, now + TimeDelta::minutes(5), command, now)
                    .unwrap();
            let plan = PlanRecord {
                stored_digest: digest,
                content,
                state: PlanState::Approved,
                approved_by: Some("operator".into()),
                revoked_by: None,
                applied_targets: vec![],
            };
            let facts = TargetFacts {
                pc_id: PC.into(),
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
                    protocols: Some(vec![PROTOCOL_V2.into()]),
                    keys: Some(vec![key_id.clone()]),
                    agent_version: Some("1.0.0".into()),
                    os_family: Some(os.as_str().into()),
                    agent_arch: Some(arch.as_str().into()),
                    reported_at_ms: Some(now.timestamp_millis()),
                    received_at: Some(now.timestamp()),
                },
            };
            let gate = GateInput {
                manifest: &manifest,
                plan: Some(&plan),
                actor: &DispatchActor::Operator(Principal {
                    subject: "operator".into(),
                    operator: true,
                    exec_feature: true,
                }),
                scope: &RequestedScope {
                    pcs: vec![PC.into()],
                    ..Default::default()
                },
                targets: &[facts],
                signer: Some(&key_id),
                now: now.timestamp(),
            };
            let authorized = evaluate(&gate).unwrap();
            let approval = Approval::new(&gate, PC, None).unwrap();
            Self {
                authorized,
                approval,
                exec,
                ring,
                signer,
                body,
                headers,
            }
        }

        pub(crate) fn signed(&self) -> SignedDeployment<'_> {
            SignedDeployment {
                authorized: &self.authorized,
                approval: &self.approval,
                exec: &self.exec,
                target: PC,
                ring: &self.ring,
                body: &self.body,
                headers: &self.headers,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Evidence, PC, cli_operation};
    use super::*;
    use kanade_shared::artifact::ArtifactSha256;
    use kanade_shared::signing::{KeyPolicy, Signer, generate_keypair};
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
        assert_eq!(
            signed
                .verify(deadline + TimeDelta::milliseconds(1))
                .unwrap_err(),
            BindingError::Expired
        );
    }

    #[test]
    fn even_a_genuine_signature_cannot_substitute_another_job_plan_exec_or_package() {
        let op = cli_operation();
        let evidence = Evidence::new(op.clone(), now());
        let template: Value = serde_json::from_slice(&evidence.body).unwrap();
        for (field, replacement) in [
            ("/command/id", json!("other")),
            ("/command/version", json!("9.9.9")),
            ("/command/exec_id", Value::Null),
            ("/command/exec_id", json!("exec-2")),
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
        ] {
            let mut envelope = template.clone();
            *envelope.pointer_mut(field).unwrap() = replacement;
            let body = serde_json::to_vec(&envelope).unwrap();
            let headers = evidence.signer.headers(&body, now().timestamp_millis());
            let signed = SignedDeployment {
                body: &body,
                headers: &headers,
                ..evidence.signed()
            };
            assert_eq!(
                signed.verify(now()).unwrap_err(),
                BindingError::Authorization,
                "{field}"
            );
        }
    }

    #[test]
    fn verified_recipient_must_equal_the_local_approval_and_exact_backend_decision() {
        let mut evidence = Evidence::new(cli_operation(), now());
        let mut envelope: Value = serde_json::from_slice(&evidence.body).unwrap();
        envelope["target_pc_id"] = json!(PC.to_ascii_lowercase());
        let body = serde_json::to_vec(&envelope).unwrap();
        let headers = evidence.signer.headers(&body, now().timestamp_millis());
        let mut signed = SignedDeployment {
            body: &body,
            headers: &headers,
            ..evidence.signed()
        };
        assert_eq!(signed.verify(now()).unwrap_err(), BindingError::Envelope);
        signed.target = "pc-a";
        assert_eq!(
            signed.verify(now()).unwrap_err(),
            BindingError::Authorization
        );

        evidence.authorized.targets.push("other-PC".into());
        assert_eq!(
            evidence.signed().verify(now()).unwrap_err(),
            BindingError::Authorization
        );
    }

    #[test]
    fn requires_the_preflighted_key_and_a_valid_signature_over_the_received_bytes() {
        let mut evidence = Evidence::new(cli_operation(), now());
        evidence.body.push(b' ');
        assert_eq!(
            evidence.signed().verify(now()).unwrap_err(),
            BindingError::Envelope
        );
        // Even the same kid in a trusted ring does not make a different key the preflighted signer.
        let other = Signer::new(generate_keypair().unwrap(), evidence.signer.kid());
        evidence.ring.insert(
            other.kid(),
            other.verifying_key(),
            KeyPolicy::backend("other"),
        );
        evidence.headers = other.headers(&evidence.body, now().timestamp_millis());
        assert_eq!(
            evidence.signed().verify(now()).unwrap_err(),
            BindingError::Authorization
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
