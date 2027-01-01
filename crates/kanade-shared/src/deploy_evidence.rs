//! Deployment evidence carried **inside** a signed typed command (#1724 /
//! #1725, SPEC §2.13.5.6 and §2.13.6.2).
//!
//! An Agent only talks to NATS, so it cannot read a plan or its approval from
//! the Backend. Instead the Backend copies the approved plan content, the job
//! manifest the plan approved and the approval facts into the
//! `kanade.command.v2` bytes it signs. The Agent recomputes the plan and job
//! digests from those bytes and compares them with `deploy_authorization`.
//!
//! Two kinds of fact are kept apart on purpose:
//!
//! * **checked by the Agent** ([`verify_signed_evidence`]): the plan's
//!   structure and digest, the job's binding to the plan and to the command,
//!   the plan's validity window, and that this host's own `pc_id` is a target;
//! * **asserted by the Backend signature**: that the plan is approved and not
//!   revoked, that the dispatching operator was authorized, the per-target
//!   capability preflight and the single-use ledger. The Agent cannot observe
//!   any of those itself and never re-evaluates the Backend gate with
//!   invented inputs. A plan revoked after the command was signed stays
//!   executable until the envelope or the plan expires, unless the Agent has
//!   received the existing revocation or kill signal.

use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactSha256;
use crate::deploy_plan::{PlanContent, canonical_json, job_manifest_digest};
use crate::manifest::Manifest;
use crate::typed_operation::{TypedOperation, parse_typed_timeout};
use crate::wire::TypedCommand;

/// Longest approver identity carried in the evidence.
pub const MAX_APPROVER_LEN: usize = 256;

/// Facts about a pre-existing, unmanaged executable that an operator approved
/// for adoption. Compared exactly against what is observed at apply time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExistingObservation {
    pub sha256: ArtifactSha256,
    pub version: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl ExistingObservation {
    /// The digest a `DeployCliSpec.adoption_observation_sha256` names.
    pub fn digest(&self) -> ArtifactSha256 {
        let mut bytes = b"kanade/cli-adoption/v1\0".to_vec();
        bytes.extend(canonical_json(
            &serde_json::to_value(self).expect("observation serializes"),
        ));
        ArtifactSha256::of(&bytes)
    }
}

/// What the Backend recorded when the plan was approved. Asserted by the
/// command signature; the Agent checks only that it is present and well formed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ApprovalFacts {
    /// The authenticated approver, as the Backend recorded it.
    pub approved_by: String,
    /// The plan revision the approval was bound to.
    pub revision: u64,
}

/// The self-contained authorization evidence of one typed command.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeployEvidence {
    /// The full approved plan content; its digest is recomputed.
    pub plan: PlanContent,
    /// The typed job manifest exactly as serialized by the Backend. Kept as a
    /// JSON value so the bytes the digest covers are the ones that were signed;
    /// [`DeployEvidence::job_manifest`] refuses anything that does not survive
    /// a strict round trip.
    pub job: serde_json::Value,
    pub approval: ApprovalFacts,
    /// The approved adoption observation, only for an adopting CLI plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<ExistingObservation>,
    /// Per-target telemetry key pinned by the dispatch. Absent in older envelopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_key: Option<[u8; 32]>,
}

/// Why signed evidence was not accepted. Each has a fixed reason code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvidenceError {
    #[error("the typed command carries no deployment evidence")]
    Missing,
    #[error("the deployment evidence does not bind the command: {0}")]
    Binding(String),
    #[error("the plan is not valid yet")]
    NotYetValid,
    #[error("the plan expired")]
    Expired,
    #[error("this host is not a target of the plan")]
    NotTargeted,
    #[error("the typed command names no exec id")]
    NoExecId,
}

impl EvidenceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "evidence_missing",
            Self::Binding(_) => "evidence_mismatch",
            Self::NotYetValid => "plan_not_yet_valid",
            Self::Expired => "plan_expired",
            Self::NotTargeted => "not_a_plan_target",
            Self::NoExecId => "evidence_mismatch",
        }
    }
}

impl DeployEvidence {
    /// Decode the carried job strictly: the decoded manifest must serialize
    /// back to exactly the carried value, so no field is dropped or defaulted
    /// on the way to the digest.
    pub fn job_manifest(&self) -> Result<Manifest, String> {
        let job: Manifest = serde_json::from_value(self.job.clone())
            .map_err(|_| "the carried job manifest does not decode".to_string())?;
        let back = serde_json::to_value(&job).map_err(|e| e.to_string())?;
        if back != self.job {
            return Err("the carried job manifest is not in its serialized form".into());
        }
        Ok(job)
    }

    /// Clock-free binding of the evidence to `cmd`: plan structure and digest,
    /// job digest and plan binding, and every field the command copies from
    /// the job. Run by the signer (through [`TypedCommand::validate`]) and
    /// again by the Agent over the bytes it received.
    pub fn verify_binding(&self, cmd: &TypedCommand) -> Result<(), String> {
        let plan = &self.plan;
        plan.validate()?;
        let auth = &cmd.deploy_authorization;
        if auth.plan_id != plan.plan_id {
            return Err("the command names a different plan".into());
        }
        if auth.plan_digest != plan.digest() {
            return Err("the plan digest does not match the carried plan".into());
        }
        let job = self.job_manifest()?;
        let job_digest = job_manifest_digest(&job)?;
        if job_digest != auth.manifest_digest || job_digest != plan.job_manifest_digest {
            return Err("the job manifest digest does not match".into());
        }
        plan.verify_job(&job)?;
        let typed = job
            .execute
            .typed()
            .ok_or("the carried job is not a typed_operation job")?;
        let timeout = parse_typed_timeout(&typed.timeout)?;
        if cmd.id != job.id
            || cmd.version != job.version
            || cmd.payload_version != typed.payload_version
            || cmd.run_as != typed.run_as
            || cmd.timeout_secs != timeout.as_secs()
            || cmd.operation != typed.operation
        {
            return Err("the command differs from the approved job".into());
        }
        let approver = &self.approval.approved_by;
        if approver.is_empty()
            || approver.len() > MAX_APPROVER_LEN
            || approver.chars().any(char::is_control)
        {
            return Err("the approval names no valid approver".into());
        }
        let expected_adoption = match &cmd.operation {
            TypedOperation::DeployCli(spec) => spec.adoption_observation_sha256,
            _ => None,
        };
        if self.adoption.as_ref().map(ExistingObservation::digest) != expected_adoption {
            return Err("the adoption observation does not match the operation".into());
        }
        Ok(())
    }
}

/// Everything the Agent checks itself about a signed typed command, against
/// its own exact `pc_id` and clock. The signature must already have been
/// verified over the received bytes (`verify_typed_envelope`). Nothing here
/// evaluates principal, scope, preflight, other hosts' facts or the applied
/// ledger: those remain facts the Backend signature asserts.
pub fn verify_signed_evidence<'a>(
    cmd: &'a TypedCommand,
    target: &str,
    now: i64,
) -> Result<&'a DeployEvidence, EvidenceError> {
    let evidence = cmd.deploy_evidence.as_ref().ok_or(EvidenceError::Missing)?;
    evidence
        .verify_binding(cmd)
        .map_err(EvidenceError::Binding)?;
    if cmd.exec_id.is_none() {
        return Err(EvidenceError::NoExecId);
    }
    if now < evidence.plan.not_before {
        return Err(EvidenceError::NotYetValid);
    }
    if now >= evidence.plan.expires_at {
        return Err(EvidenceError::Expired);
    }
    // Exact, case-preserving comparison, as for the envelope recipient.
    if !evidence.plan.targets.iter().any(|t| t == target) {
        return Err(EvidenceError::NotTargeted);
    }
    Ok(evidence)
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::artifact::{
        ArtifactIdentity, ArtifactIntegrity, ArtifactRole, DistroAbi, PackageFormat, TargetArch,
        TargetOs,
    };
    use crate::deploy_plan::{ExecutionPolicy, PLAN_RECORD_VERSION, PlanArtifact};
    use crate::typed_operation::DeployCliSpec;
    use crate::wire::TypedCommandRequest;

    pub(crate) const PC: &str = "PC-A";
    pub(crate) const NOW: i64 = 1_800_000_000;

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

    /// A consistent plan, job and evidence-bearing command for `PC`.
    pub(crate) fn signed_parts() -> (TypedCommand, DeployEvidence) {
        signed_parts_described(None)
    }

    /// As [`signed_parts`], with a job description (to grow the evidence).
    pub(crate) fn signed_parts_described(
        description: Option<String>,
    ) -> (TypedCommand, DeployEvidence) {
        let operation = cli_operation();
        let mut manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "job-1", "version": "1.0.0", "require_approval": true,
            "description": description,
            "execute": {"kind":"typed_operation", "payload_version":1, "timeout":"1m",
                        "run_as":"system", "operation": operation},
            "deploy_authorization": {"plan_id":"plan-1", "plan_digest": ArtifactSha256::of(b"")}
        }))
        .unwrap();
        let plan = PlanContent {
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
            targets: vec![PC.into(), "PC-Z".into()],
            not_before: NOW - 1,
            expires_at: NOW + 240,
            execution_policy: ExecutionPolicy::SingleUsePerTarget,
        };
        manifest.deploy_authorization.as_mut().unwrap().plan_digest = plan.digest();
        let evidence = DeployEvidence {
            job: serde_json::to_value(&manifest).unwrap(),
            approval: ApprovalFacts {
                approved_by: "operator".into(),
                revision: 2,
            },
            adoption: None,
            result_key: None,
            plan,
        };
        let cmd = TypedCommand::from_manifest(
            &manifest,
            TypedCommandRequest {
                request_id: "req-1".into(),
                exec_id: Some("exec-1".into()),
                deadline_at: None,
                job_manifest_digest: evidence.plan.job_manifest_digest,
                expected: evidence.plan.artifact.expected(),
            },
        )
        .unwrap()
        .with_evidence(evidence.clone())
        .unwrap();
        (cmd, evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::*;
    use super::*;

    #[test]
    fn the_agent_checks_only_what_it_can_observe() {
        let (cmd, evidence) = signed_parts();
        assert_eq!(verify_signed_evidence(&cmd, PC, NOW).unwrap(), &evidence);
        // Exact recipient match, and the plan's half-open window.
        for (target, now, code) in [
            ("pc-a", NOW, "not_a_plan_target"),
            ("PC-B", NOW, "not_a_plan_target"),
            (PC, NOW - 2, "plan_not_yet_valid"),
            (PC, NOW + 240, "plan_expired"),
        ] {
            assert_eq!(
                verify_signed_evidence(&cmd, target, now)
                    .unwrap_err()
                    .code(),
                code,
                "{target} at {now}"
            );
        }
        assert!(verify_signed_evidence(&cmd, PC, NOW + 239).is_ok());
        let mut bare = cmd.clone();
        bare.deploy_evidence = None;
        assert_eq!(
            verify_signed_evidence(&bare, PC, NOW).unwrap_err(),
            EvidenceError::Missing
        );
        let mut no_exec = cmd;
        no_exec.exec_id = None;
        assert_eq!(
            verify_signed_evidence(&no_exec, PC, NOW).unwrap_err(),
            EvidenceError::NoExecId
        );
    }

    #[test]
    fn every_inconsistency_between_evidence_and_command_is_refused() {
        let (cmd, evidence) = signed_parts();
        let mut cases: Vec<(&str, TypedCommand)> = Vec::new();
        let mut c = cmd.clone();
        c.deploy_authorization.plan_digest = ArtifactSha256::of(b"other");
        cases.push(("plan digest", c));
        let mut c = cmd.clone();
        c.deploy_authorization.manifest_digest = ArtifactSha256::of(b"other");
        cases.push(("manifest digest", c));
        let mut c = cmd.clone();
        c.deploy_authorization.plan_id = "plan-2".into();
        cases.push(("plan id", c));
        let mut c = cmd.clone();
        c.version = "9.9.9".into();
        cases.push(("version", c));
        let mut c = cmd.clone();
        c.timeout_secs = 5;
        cases.push(("timeout", c));
        let mut c = cmd.clone();
        c.id = "other".into();
        cases.push(("job id", c));
        let mut c = cmd.clone();
        let ev = c.deploy_evidence.as_mut().unwrap();
        ev.plan.targets.push("PC-ZZ".into());
        cases.push(("plan content", c));
        let mut c = cmd.clone();
        c.deploy_evidence.as_mut().unwrap().job["version"] = "2.0.0".into();
        cases.push(("job content", c));
        let mut c = cmd.clone();
        c.deploy_evidence.as_mut().unwrap().job["surprise"] = 1.into();
        cases.push(("job unknown field", c));
        let mut c = cmd.clone();
        c.deploy_evidence.as_mut().unwrap().approval.approved_by = String::new();
        cases.push(("approver", c));
        let mut c = cmd.clone();
        c.deploy_evidence.as_mut().unwrap().adoption = Some(ExistingObservation {
            sha256: ArtifactSha256::of(b"x"),
            version: "0.1.0".into(),
            uid: 0,
            gid: 0,
            mode: 0o755,
        });
        cases.push(("adoption", c));
        for (name, c) in cases {
            assert!(
                matches!(
                    verify_signed_evidence(&c, PC, NOW),
                    Err(EvidenceError::Binding(_))
                ),
                "{name}"
            );
            assert!(c.validate().is_err(), "{name}: the signer must refuse it");
        }
        // The untouched evidence still binds.
        evidence.verify_binding(&cmd).unwrap();
    }

    #[test]
    fn the_job_digest_survives_a_serde_round_trip_of_the_evidence() {
        let (cmd, evidence) = signed_parts();
        let bytes = serde_json::to_vec(&cmd).unwrap();
        let back: TypedCommand = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back, cmd);
        let job = back.deploy_evidence.unwrap().job_manifest().unwrap();
        assert_eq!(
            job_manifest_digest(&job).unwrap(),
            evidence.plan.job_manifest_digest
        );
        assert_eq!(serde_json::to_value(&job).unwrap(), evidence.job);
    }
}
