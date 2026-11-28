//! Passive metadata observations, never a reclamation authorization.
use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::object_store::ObjectInfo;
use kanade_shared::deploy_plan::PlanArtifact;
use sqlx::SqlitePool;

use super::{Publication, RECORD, record};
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
        return if record(info).is_ok() && !info.nuid.is_empty() {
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
    missing_plans: Vec<&'a str>,
    conflicting_plans: Vec<&'a str>,
}

fn classify<'a>(
    objects: impl IntoIterator<Item = &'a ObjectInfo>,
    plans: impl IntoIterator<Item = (&'a str, &'a PlanArtifact)>,
) -> Inventory<'a> {
    let mut result = Inventory::default();
    let mut declarations = BTreeSet::new();
    let mut committed = BTreeMap::new();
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
                committed.insert(info.name.as_str(), record(info).expect("classified record"));
            }
            Kind::Inconsistent => result.inconsistent.push(&info.name),
            Kind::Legacy => result.legacy += 1,
            Kind::Staging => result.staging += 1,
            Kind::Unknown => result.unknown.push(&info.name),
        }
    }
    for (id, artifact) in plans {
        match artifact
            .identity
            .app_package_key()
            .ok()
            .and_then(|key| committed.get(key.as_str()))
        {
            None => result.missing_plans.push(id),
            Some(p) if p.integrity != artifact.integrity => result.conflicting_plans.push(id),
            Some(_) => {}
        }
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
        let result = classify([&info, &stage, &orphan, &legacy], []);
        assert_eq!((result.committed, result.staging, result.legacy), (1, 2, 1));
        assert!(result.shared_nuids.contains(&"committed"));
        assert_eq!(
            result.retained_nuids,
            BTreeSet::from(["committed", "uncertain"])
        );
    }

    #[test]
    fn referenced_artifacts_retained_even_with_conflicting_or_missing_metadata() {
        let (info, p) = object();
        let mut plan = PlanArtifact {
            identity: p.identity,
            manifest_sha256: p.integrity.sha256.clone(),
            integrity: p.integrity,
        };
        let matching = plan.clone();
        plan.integrity = ArtifactIntegrity::of(b"different");
        let mut missing = plan.clone();
        missing.identity =
            ArtifactIdentity::from_app_package_key("cli/1.2.4/linux-x86_64-musl.tar_gz").unwrap();
        let result = classify(
            [&info],
            [
                ("expired", &matching),
                ("conflict", &plan),
                ("missing", &missing),
            ],
        );
        assert_eq!(result.conflicting_plans, ["conflict"]);
        assert_eq!(result.missing_plans, ["missing"]);
        assert!(result.retained_nuids.contains("committed"));
    }
}
