//! Passive metadata observations, never a reclamation authorization.
use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::object_store::ObjectInfo;
use kanade_shared::deploy_plan::PlanArtifact;
use sqlx::SqlitePool;

use super::{Publication, RECORD, committed_publication};
use crate::api::{app_packages::legacy_pair, deploy_plans::load_record};

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Committed,
    Inconsistent,
    Legacy,
    Staging,
    Unknown,
}

fn kind(info: &ObjectInfo) -> Kind {
    if info.metadata.contains_key(RECORD)
        || kanade_shared::artifact::ArtifactIdentity::from_app_package_key(&info.name).is_ok()
    {
        return if committed_publication(info).is_ok() {
            Kind::Committed
        } else {
            Kind::Inconsistent
        };
    }
    if legacy_pair(&info.name).is_some() {
        return Kind::Legacy;
    }
    if let Some(id) = info
        .name
        .strip_prefix("__uploads/app/")
        .and_then(|s| s.strip_suffix("/bytes"))
        && uuid::Uuid::parse_str(id).is_ok()
    {
        return Kind::Staging;
    }
    Kind::Unknown
}

#[derive(Debug, PartialEq, Eq)]
enum ReferenceProblem<'a> {
    Missing(&'a str),
    IntegrityMismatch(&'a str),
    Inconsistent(&'a str),
}

#[derive(Debug, Default)]
struct Inventory<'a> {
    committed: usize,
    legacy: usize,
    staging: usize,
    inconsistent: Vec<&'a str>,
    unknown: Vec<&'a str>,
    duplicate_identities: Vec<String>,
    shared_nuids: Vec<&'a str>,
    // Every observed chunk reference is retained, even if its metadata is invalid.
    retained_nuids: BTreeSet<&'a str>,
    reference_problems: Vec<ReferenceProblem<'a>>,
}

fn classify<'a>(
    objects: impl IntoIterator<Item = &'a ObjectInfo>,
    plans: impl IntoIterator<Item = (&'a str, &'a PlanArtifact)>,
) -> Inventory<'a> {
    let mut result = Inventory::default();
    let mut declarations = BTreeSet::new();
    let mut committed = BTreeMap::new();
    let mut inconsistent = BTreeSet::new();
    for info in objects {
        if info.deleted {
            continue;
        }
        if !info.nuid.is_empty() && !result.retained_nuids.insert(info.nuid.as_str()) {
            result.shared_nuids.push(&info.nuid);
        }
        if let Some(p) = info
            .metadata
            .get(RECORD)
            .and_then(|raw| serde_json::from_str::<Publication>(raw).ok())
            && let Ok(key) = p.identity.app_package_key()
            && !declarations.insert(key.clone())
        {
            result.duplicate_identities.push(key);
        }
        match kind(info) {
            Kind::Committed => {
                result.committed += 1;
                committed.insert(
                    info.name.as_str(),
                    committed_publication(info).expect("classified record"),
                );
            }
            Kind::Inconsistent => {
                inconsistent.insert(info.name.as_str());
                result.inconsistent.push(&info.name);
            }
            Kind::Legacy => result.legacy += 1,
            Kind::Staging => result.staging += 1,
            Kind::Unknown => result.unknown.push(&info.name),
        }
    }
    for (id, artifact) in plans {
        let problem = match artifact.identity.app_package_key() {
            Ok(key) if inconsistent.contains(key.as_str()) => ReferenceProblem::Inconsistent(id),
            Ok(key) => match committed.get(key.as_str()) {
                Some(p) if p.integrity == artifact.integrity => continue,
                Some(_) => ReferenceProblem::IntegrityMismatch(id),
                None => ReferenceProblem::Missing(id),
            },
            Err(_) => ReferenceProblem::Missing(id),
        };
        result.reference_problems.push(problem);
    }
    result
}

pub(crate) async fn observe(pool: &SqlitePool, objects: &BTreeMap<String, ObjectInfo>) {
    let ids: Vec<String> = match sqlx::query_scalar(
        "SELECT plan_id FROM deploy_plans ORDER BY plan_id",
    )
    .fetch_all(pool)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "artifact inventory: plan observations unavailable; retain all");
            return;
        }
    };
    let mut plans = Vec::new();
    for id in ids {
        match load_record(pool, &id).await {
            Ok(record) => plans.push((id, record.content.artifact)),
            Err(e) => {
                tracing::warn!(plan_id = %id, error = ?e, "artifact inventory: unreadable plan; retain all")
            }
        }
    }
    let observation = classify(
        objects.values(),
        plans.iter().map(|(id, artifact)| (id.as_str(), artifact)),
    );
    tracing::info!(
        ?observation,
        "artifact inventory: observed metadata only; bytes and retention safety unverified"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity};
    use kanade_shared::kv::OBJECT_APP_PACKAGES;

    fn object() -> (ObjectInfo, Publication) {
        let p = Publication {
            identity: ArtifactIdentity::from_app_package_key("cli/1.2.3/linux-x86_64-musl.tar_gz")
                .unwrap(),
            integrity: ArtifactIntegrity::of(b"payload"),
            signed: None,
        };
        let info = serde_json::from_value(serde_json::json!({
            "name": p.identity.app_package_key().unwrap(),
            "bucket": OBJECT_APP_PACKAGES,
            "nuid": "committed",
            "size": p.integrity.size_bytes,
            "chunks": 1,
            "digest": p.integrity.sha256.to_object_store_digest(),
            "metadata": { RECORD: serde_json::to_string(&p).unwrap() }
        }))
        .unwrap();
        (info, p)
    }

    #[test]
    fn duplicate_and_conflicting_metadata() {
        let (info, _) = object();
        let mut alias = info.clone();
        alias.name = "cli/1.2.4/linux-x86_64-musl.tar_gz".into();
        let mut bad = info.clone();
        bad.digest = None;
        let result = classify([&info, &alias, &bad], []);
        assert_eq!(result.committed, 1);
        assert_eq!(result.inconsistent, [&alias.name, &bad.name]);
        assert_eq!(result.duplicate_identities.len(), 2);
        assert!(result.retained_nuids.contains("committed"));
    }

    #[test]
    fn individual_metadata_conflicts_are_retained() {
        let (good, mut other) = object();
        let mut missing = good.clone();
        missing.metadata.clear();
        let mut digest = good.clone();
        digest.digest = Some(
            ArtifactIntegrity::of(b"changed")
                .sha256
                .to_object_store_digest(),
        );
        let mut size = good.clone();
        size.size += 1;
        other.identity =
            ArtifactIdentity::from_app_package_key("cli/1.2.4/linux-x86_64-musl.tar_gz").unwrap();
        let mut identity = good.clone();
        identity
            .metadata
            .insert(RECORD.into(), serde_json::to_string(&other).unwrap());
        for (case, bad) in [
            ("missing record", missing),
            ("digest mismatch", digest),
            ("size mismatch", size),
            ("different identity", identity),
        ] {
            let result = classify([&bad], []);
            assert_eq!(result.committed, 0, "{case}");
            assert_eq!(result.inconsistent, [&bad.name], "{case}");
            assert_eq!(
                result.retained_nuids,
                BTreeSet::from([bad.nuid.as_str()]),
                "{case}"
            );
        }
        assert_eq!(kind(&good), Kind::Committed);
    }

    #[test]
    fn signed_publication_is_committed_but_tampered_manifest_remains_inconsistent() {
        use kanade_shared::{
            artifact::ArtifactSha256,
            package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest},
        };

        let (mut info, mut publication) = object();
        let signer = PublisherSigningKey::from_seed([8; 32]);
        let key = signer.trusted_key();
        let claims = ManifestClaims::new(
            publication.identity.clone(),
            "cli.test".into(),
            "14".into(),
            vec![],
            publication.integrity.clone(),
        )
        .unwrap();
        let manifest =
            String::from_utf8(sign_manifest(claims, &signer).to_canonical_bytes()).unwrap();
        let signed = publication.signed.insert(super::super::SignedPublication {
            manifest_sha256: ArtifactSha256::of(manifest.as_bytes()),
            manifest,
            publisher_key_id: key.key_id().as_str().into(),
            publisher_key: String::from_utf8(key.to_trust_json()).unwrap(),
        });
        let mut tampered = signed.clone();
        tampered.manifest = tampered.manifest.replace("cli.test", "cli.other");
        tampered.manifest_sha256 = ArtifactSha256::of(tampered.manifest.as_bytes());
        info.metadata
            .insert(RECORD.into(), serde_json::to_string(&publication).unwrap());
        let mut bad = info.clone();
        publication.signed = Some(tampered);
        bad.metadata
            .insert(RECORD.into(), serde_json::to_string(&publication).unwrap());

        assert_eq!(kind(&info), Kind::Committed);
        let result = classify([&bad], []);
        assert_eq!(result.committed, 0);
        assert_eq!(result.inconsistent, [&bad.name]);
        assert_eq!(result.retained_nuids, BTreeSet::from([bad.nuid.as_str()]));
    }

    #[test]
    fn interrupted_storage_and_legacy_are_not_promoted_or_reclaimed() {
        let (info, _) = object();
        let mut stage = info.clone();
        stage.name = "__uploads/app/00000000-0000-0000-0000-000000000001/bytes".into();
        stage.metadata.clear();
        let mut orphan = stage.clone();
        orphan.nuid = "uncertain".into();
        orphan.name = "__uploads/app/00000000-0000-0000-0000-000000000002/bytes".into();
        let mut legacy = orphan.clone();
        legacy.name = "cli/1.2.3".into();
        legacy.digest = None;
        legacy.nuid = "legacy".into();
        let result = classify([&info, &stage, &orphan, &legacy], []);
        assert_eq!((result.committed, result.staging, result.legacy), (1, 2, 1));
        assert_eq!(result.shared_nuids, ["committed"]);
        assert_eq!(
            result.retained_nuids,
            BTreeSet::from(["committed", "legacy", "uncertain"])
        );
    }

    #[test]
    fn referenced_artifacts_retained_even_with_conflicting_or_missing_metadata() {
        let (info, p) = object();
        let mut plan = PlanArtifact {
            identity: p.identity,
            manifest_sha256: p.integrity.sha256,
            integrity: p.integrity,
        };
        let matching = plan.clone();
        plan.integrity = ArtifactIntegrity::of(b"different");
        let mut missing = plan.clone();
        missing.identity =
            ArtifactIdentity::from_app_package_key("cli/1.2.4/linux-x86_64-musl.tar_gz").unwrap();
        let mut broken = info.clone();
        broken.name = "cli/1.2.5/linux-x86_64-musl.tar_gz".into();
        broken.nuid = "broken".into();
        broken.metadata.clear();
        let mut inconsistent = matching.clone();
        inconsistent.identity = ArtifactIdentity::from_app_package_key(&broken.name).unwrap();
        let result = classify(
            [&info, &broken],
            [
                ("expired", &matching),
                ("conflict", &plan),
                ("missing", &missing),
                ("inconsistent", &inconsistent),
            ],
        );
        assert_eq!(
            result.reference_problems,
            [
                ReferenceProblem::IntegrityMismatch("conflict"),
                ReferenceProblem::Missing("missing"),
                ReferenceProblem::Inconsistent("inconsistent"),
            ]
        );
        assert_eq!(
            result.retained_nuids,
            BTreeSet::from(["broken", "committed"])
        );
    }
}
