//! Distributing this Backend's command-signing public key to every existing
//! PC with one action, and how far it has got (#1721, docs/deploy-operations.md
//! §2).
//!
//! The action writes one built-in job and one schedule: `per_pc:
//! once_per_version` at `target: all`, fired by the Backend scheduler so every
//! command is signed like any other. PCs that are offline now, or registered
//! later, receive it when they are next alive; a PC that succeeded is not run
//! again; a failed one is retried by the ordinary scheduler rules. The job
//! version is the key's `kid:fingerprint`, so repeating the action for the same
//! key changes nothing and a rotated key is distributed again. The Agent does
//! the merge itself (`kanade-agent/src/command_key_merge.rs`).
//!
//! Progress is read from what Agents last reported in `command_keys`, with
//! one SQL classification ([`push_readiness`]) shared by the counts and the
//! Agents list filter, so a count and the list it links to cannot disagree.

use axum::http::StatusCode;
use kanade_shared::command_key_distribution::{
    DistributedKey, JOB_ID, Readiness, SCHEDULE_ID, script_for, version_for,
};
use kanade_shared::kv::{
    BUCKET_JOBS, BUCKET_SCHEDULES, BUCKET_SCRIPT_STATUS, SCRIPT_STATUS_ACTIVE,
    SCRIPT_STATUS_REVOKED,
};
use kanade_shared::manifest::{Manifest, Schedule};
use serde::Serialize;
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};

use crate::api::AppState;
use crate::audit::Caller;
use crate::command_key::BackupState;

/// The generic job and schedule endpoints must not write the built-ins:
/// their content is derived from the key, and an edited copy would be
/// overwritten (or, worse, run under this job's in-process handling).
pub(crate) fn refuse_reserved(id: &str) -> Result<(), (StatusCode, String)> {
    if id == JOB_ID || id == SCHEDULE_ID {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "`{id}` is reserved for the built-in command-signing key distribution; use \
                 Settings → Command-signing key or `kanade command-key distribute`"
            ),
        ));
    }
    Ok(())
}

/// Why the key cannot be distributed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoKey,
    NotBackedUp,
}

impl Refusal {
    pub(crate) fn message(&self) -> String {
        match self {
            Refusal::NoKey => "this Backend has no command-signing key, so there is nothing to \
                               distribute. Create one with `kanade-backend command-key-generate`."
                .into(),
            Refusal::NotBackedUp => format!(
                "the command-signing key has not been backed up. Distributing it makes Agents \
                 depend on a key that would be lost with this host. Back it up first: `{}`",
                crate::command_key::EXPORT_COMMAND
            ),
        }
    }
}

/// The key as the distribution needs it.
pub(crate) struct CurrentKey {
    pub(crate) kid: String,
    pub(crate) fingerprint: String,
    pub(crate) entry: DistributedKey,
}

impl CurrentKey {
    pub(crate) fn of(st: &AppState) -> Option<Self> {
        let (kid, fingerprint) = st.commands.identity_parts()?;
        let entry = serde_json::from_value(st.commands.keyring_entry()?).ok()?;
        Some(Self {
            kid: kid.to_string(),
            fingerprint,
            entry,
        })
    }
}

/// The built-in job and schedule for `key`, or why there are none.
pub(crate) fn definitions(
    key: Option<&CurrentKey>,
    backup: &BackupState,
) -> Result<(Manifest, Schedule), Refusal> {
    let key = key.ok_or(Refusal::NoKey)?;
    match backup {
        BackupState::BackedUp => {}
        BackupState::NoKey => return Err(Refusal::NoKey),
        BackupState::NotBackedUp => return Err(Refusal::NotBackedUp),
    }
    let job: Manifest = serde_json::from_value(serde_json::json!({
        "id": JOB_ID,
        "version": version_for(&key.kid, &key.fingerprint),
        "description": "Built-in: adds this Backend's command-signing public key to each PC's \
                        command keyring. Managed from Settings → Command-signing key.",
        "execute": {
            "shell": "powershell",
            "script": script_for(&key.entry),
            "timeout": "5m",
        },
    }))
    .expect("the built-in job is a valid manifest");
    let schedule: Schedule = serde_json::from_value(serde_json::json!({
        "id": SCHEDULE_ID,
        "when": {"per_pc": "once_per_version"},
        "job_id": JOB_ID,
        "target": {"all": true},
        "runs_on": "backend",
        "enabled": true,
    }))
    .expect("the built-in schedule is a valid schedule");
    Ok((job, schedule))
}

/// What [`apply`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Created,
    Updated,
    Unchanged,
}

async fn stored(
    st: &AppState,
    bucket: &str,
    id: &str,
) -> Result<Option<serde_json::Value>, String> {
    let Ok(kv) = st.jetstream.get_key_value(bucket).await else {
        return Ok(None);
    };
    match kv
        .get(id)
        .await
        .map_err(|e| format!("{bucket} get {id}: {e}"))?
    {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("{bucket} {id}: {e}")),
        None => Ok(None),
    }
}

fn as_value<T: Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).expect("catalog entries serialize")
}

/// Whether the built-in job is revoked (`kanade revoke`, or a job delete),
/// which makes every Agent skip it while the schedule keeps firing.
async fn revoked(st: &AppState) -> Result<bool, String> {
    let Ok(kv) = st.jetstream.get_key_value(BUCKET_SCRIPT_STATUS).await else {
        return Ok(false);
    };
    let status = kv
        .get(JOB_ID)
        .await
        .map_err(|e| format!("{BUCKET_SCRIPT_STATUS} get {JOB_ID}: {e}"))?;
    Ok(status.is_some_and(|s| &s[..] == SCRIPT_STATUS_REVOKED.as_bytes()))
}

/// The key identity (`kid:fingerprint`) a job version names. A version is the
/// identity plus `@<distribution time in ms>`, so distributing a key that was
/// distributed before, after another key with the same id replaced it, is a
/// new version: `once_per_version` does not skip PCs on the strength of an
/// earlier run of the same key.
pub(crate) fn identity_of_version(version: &str) -> &str {
    match version.rsplit_once('@') {
        Some((identity, stamp))
            if !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()) =>
        {
            identity
        }
        _ => version,
    }
}

/// Give `job` its version: the stored one while the stored job names the
/// same key (so a repeat is a no-op), otherwise a fresh generation.
fn assign_version(job: &mut Manifest, stored: Option<&serde_json::Value>, now_ms: i64) {
    let identity = job.version.clone();
    if let Some(v) = stored
        .and_then(|s| s.get("version"))
        .and_then(|v| v.as_str())
        && identity_of_version(v) == identity
    {
        job.version = v.to_string();
    } else {
        job.version = format!("{identity}@{now_ms}");
    }
}

/// `Some(reason)` when a dispatch of the built-in job must not go out: the
/// job's key is not the key this Backend signs with now (no key any more, or
/// a different one since the last Distribute). Without this the stored
/// schedule keeps sending a key the Settings page no longer shows, unsigned
/// when the signer is gone. Other jobs pass.
pub(crate) fn dispatch_refusal(
    job_id: &str,
    version: &str,
    signing_identity: Option<&str>,
) -> Option<String> {
    if job_id != JOB_ID || signing_identity == Some(identity_of_version(version)) {
        return None;
    }
    Some(match signing_identity {
        None => "the built-in command-key job is not sent while this Backend has no \
                 command-signing key"
            .to_string(),
        Some(current) => format!(
            "the built-in command-key job carries key {} but this Backend signs with {current}; \
             distribute the current key from Settings or `kanade command-key distribute`",
            identity_of_version(version)
        ),
    })
}

/// Whether the stored job and schedule are exactly these, and the job is live.
pub(crate) async fn is_current(st: &AppState, job: &Manifest, schedule: &Schedule) -> bool {
    let stored_job = stored(st, BUCKET_JOBS, JOB_ID).await.ok().flatten();
    let mut job = job.clone();
    assign_version(&mut job, stored_job.as_ref(), 0);
    stored_job.is_some_and(|v| v == as_value(&job))
        && matches!(stored(st, BUCKET_SCHEDULES, SCHEDULE_ID).await, Ok(Some(v)) if v == as_value(schedule))
        && matches!(revoked(st).await, Ok(false))
}

/// Write the job and schedule where they differ from what is stored, through
/// the same upserts as the generic endpoints (catalog, `script_current`, YAML
/// mirror, audit). Identical definitions write nothing.
pub(crate) async fn apply(
    st: &AppState,
    caller: &Caller,
    mut job: Manifest,
    schedule: Schedule,
) -> Result<Outcome, (StatusCode, String)> {
    let internal = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    let old_job = stored(st, BUCKET_JOBS, JOB_ID).await.map_err(internal)?;
    assign_version(
        &mut job,
        old_job.as_ref(),
        chrono::Utc::now().timestamp_millis(),
    );
    let old_schedule = stored(st, BUCKET_SCHEDULES, SCHEDULE_ID)
        .await
        .map_err(internal)?;
    let created = old_job.is_none() && old_schedule.is_none();
    let mut changed = false;
    // The job first: the schedule upsert refuses a job_id the catalog lacks.
    if old_job.as_ref() != Some(&as_value(&job)) {
        crate::api::jobs::upsert(st, caller, job, None).await?;
        changed = true;
    }
    if old_schedule.as_ref() != Some(&as_value(&schedule)) {
        crate::api::schedules::upsert(st, caller, schedule, None).await?;
        changed = true;
    }
    // Pressing Distribute means "distribute": a revoked job (an emergency
    // stop, or a delete that left its REVOKED mark) is made live again, or
    // every Agent would keep skipping it and never record a completion.
    if revoked(st).await.map_err(internal)? {
        let kv = st
            .jetstream
            .get_key_value(BUCKET_SCRIPT_STATUS)
            .await
            .map_err(|e| internal(format!("{BUCKET_SCRIPT_STATUS}: {e}")))?;
        kv.put(JOB_ID, SCRIPT_STATUS_ACTIVE.as_bytes().to_vec().into())
            .await
            .map_err(|e| internal(format!("{BUCKET_SCRIPT_STATUS} put {JOB_ID}: {e}")))?;
        changed = true;
    }
    Ok(match (changed, created) {
        (false, _) => Outcome::Unchanged,
        (true, true) => Outcome::Created,
        (true, false) => Outcome::Updated,
    })
}

/// Push the readiness of the `agents` row in scope as one SQL expression
/// yielding [`Readiness::as_str`]. The SQL twin of
/// [`kanade_shared::command_key_distribution::classify`]: a NULL or
/// unreadable `command_keys` is `too_old` (the Agents API reads a malformed
/// blob as "never reported" too).
pub(crate) fn push_readiness(qb: &mut QueryBuilder<Sqlite>, kid: &str, fingerprint: &str) {
    // CASE arms are evaluated in order, so the JSON functions only ever see
    // valid JSON.
    qb.push(
        "(CASE WHEN agents.command_keys IS NULL THEN 'too_old' \
         WHEN json_valid(agents.command_keys) = 0 THEN 'too_old' \
         WHEN json_type(agents.command_keys) <> 'array' THEN 'too_old' \
         WHEN json_array_length(agents.command_keys) = 0 THEN 'no_key' \
         WHEN EXISTS (SELECT 1 FROM json_each(agents.command_keys) AS k WHERE k.value IN (",
    )
    .push_bind(version_for(kid, fingerprint))
    .push(", ")
    .push_bind(kid.to_string())
    .push(")) THEN 'ready' ELSE 'other_keys' END)");
}

/// The four counts, one per [`Readiness`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Counts {
    pub(crate) ready: i64,
    pub(crate) no_key: i64,
    pub(crate) other_keys: i64,
    pub(crate) too_old: i64,
}

/// Count every Agent by readiness for this key, in one query.
pub(crate) async fn counts(
    pool: &SqlitePool,
    kid: &str,
    fingerprint: &str,
) -> sqlx::Result<Counts> {
    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT ");
    push_readiness(&mut qb, kid, fingerprint);
    qb.push(" AS readiness, COUNT(*) AS n FROM agents GROUP BY 1");
    let mut out = Counts::default();
    for row in qb.build().fetch_all(pool).await? {
        let n: i64 = row.try_get("n")?;
        let class: String = row.try_get("readiness")?;
        match Readiness::parse(&class) {
            Some(Readiness::Ready) => out.ready = n,
            Some(Readiness::NoKey) => out.no_key = n,
            Some(Readiness::OtherKeys) => out.other_keys = n,
            Some(Readiness::TooOld) => out.too_old = n,
            None => unreachable!("push_readiness yields only readiness names"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_broker::TestBroker;
    use kanade_shared::command_key_distribution::{classify, parse_script};
    use kanade_shared::signing::{Signer, encode_secret, fingerprint, generate_keypair};

    fn key_of(signer: &Signer) -> CurrentKey {
        CurrentKey {
            kid: signer.kid().to_string(),
            fingerprint: fingerprint(&signer.verifying_key()),
            entry: serde_json::from_value(kanade_shared::signing::keyring_entry(
                signer.kid(),
                &signer.verifying_key(),
                "backend",
            ))
            .unwrap(),
        }
    }

    fn signer(kid: &str) -> Signer {
        Signer::from_secret(&encode_secret(&generate_keypair().unwrap()), kid).unwrap()
    }

    #[test]
    fn refused_without_a_key_or_a_backup() {
        let key = key_of(&signer("backend-1"));
        assert_eq!(
            definitions(None, &BackupState::BackedUp).unwrap_err(),
            Refusal::NoKey
        );
        assert_eq!(
            definitions(Some(&key), &BackupState::NotBackedUp).unwrap_err(),
            Refusal::NotBackedUp
        );
        assert!(
            Refusal::NotBackedUp
                .message()
                .contains(crate::command_key::EXPORT_COMMAND)
        );
        let (job, schedule) = definitions(Some(&key), &BackupState::BackedUp).unwrap();
        job.validate().unwrap();
        schedule.validate().unwrap();
        let shell = job.execute.shell().unwrap();
        assert_eq!(
            parse_script(shell.script.as_deref().unwrap()).unwrap(),
            key.entry
        );
        assert_eq!(job.version, format!("{}:{}", key.kid, key.fingerprint));
        assert!(schedule.plan.target.all);
        assert_eq!(schedule.job_id, JOB_ID);
    }

    #[test]
    fn the_generic_endpoints_refuse_the_built_in_ids() {
        assert_eq!(refuse_reserved(JOB_ID).unwrap_err().0, StatusCode::CONFLICT);
        assert!(refuse_reserved("inventory-hw").is_ok());
    }

    async fn state(nats: async_nats::Client) -> AppState {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        AppState {
            typed_dispatch: None,
            passkeys: Default::default(),
            pool: pool.clone(),
            query_pool: pool,
            commands: std::sync::Arc::new(crate::command_publisher::CommandPublisher::new(
                nats.clone(),
                None,
            )),
            jetstream: async_nats::jetstream::new(nats.clone()),
            nats,
            explode_spec_cache: Default::default(),
            sql_view_cache: crate::api::view_sql::new_cache(),
            group_cache: crate::api::group_sql::new_cache(),
            mailer: None,
            public_url: None,
            nats_url: String::new(),
            login_throttle: Default::default(),
            app_artifact_publisher_trust: None,
        }
    }

    #[test]
    fn the_job_only_goes_out_with_the_key_being_signed_with() {
        let v = "backend-1:aa@1700000000000";
        assert_eq!(identity_of_version(v), "backend-1:aa");
        assert_eq!(identity_of_version("backend-1:aa"), "backend-1:aa");
        assert_eq!(dispatch_refusal(JOB_ID, v, Some("backend-1:aa")), None);
        assert!(dispatch_refusal(JOB_ID, v, None).is_some());
        assert!(dispatch_refusal(JOB_ID, v, Some("backend-2:bb")).is_some());
        assert_eq!(dispatch_refusal("inventory-hw", v, None), None);
    }

    #[test]
    fn a_key_distributed_again_after_another_is_a_new_version() {
        let a = key_of(&signer("backend-1"));
        let (mut job, _) = definitions(Some(&a), &BackupState::BackedUp).unwrap();
        let identity = job.version.clone();
        assign_version(&mut job, None, 1);
        assert_eq!(job.version, format!("{identity}@1"));
        // Same key stored: the stored generation is kept (a repeat is a no-op).
        let stored = as_value(&job);
        let (mut again, _) = definitions(Some(&a), &BackupState::BackedUp).unwrap();
        assign_version(&mut again, Some(&stored), 2);
        assert_eq!(again.version, job.version);
        // Another key with the same id in between, then the first key again:
        // a fresh generation, so earlier successes of the first do not count.
        let mut b_stored = stored.clone();
        b_stored["version"] = serde_json::json!("backend-1:ffff@2");
        let (mut restored, _) = definitions(Some(&a), &BackupState::BackedUp).unwrap();
        assign_version(&mut restored, Some(&b_stored), 3);
        assert_eq!(restored.version, format!("{identity}@3"));
        assert_ne!(restored.version, job.version);
    }

    #[tokio::test]
    #[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
    async fn repeating_is_a_no_op_and_a_rotation_distributes_again() {
        let (nats, _broker) = TestBroker::start().await;
        let st = state(nats).await;
        kanade_shared::bootstrap::ensure_jetstream_resources(&st.jetstream)
            .await
            .unwrap();
        let caller = Caller::default();
        let first = key_of(&signer("backend-1"));
        let (job, schedule) = definitions(Some(&first), &BackupState::BackedUp).unwrap();
        assert!(!is_current(&st, &job, &schedule).await);
        assert_eq!(
            apply(&st, &caller, job.clone(), schedule.clone())
                .await
                .unwrap(),
            Outcome::Created
        );
        assert!(is_current(&st, &job, &schedule).await);
        let revision = |st: &AppState| {
            let js = st.jetstream.clone();
            async move {
                let kv = js.get_key_value(BUCKET_JOBS).await.unwrap();
                kv.entry(JOB_ID).await.unwrap().unwrap().revision
            }
        };
        let before = revision(&st).await;
        assert_eq!(
            apply(&st, &caller, job.clone(), schedule.clone())
                .await
                .unwrap(),
            Outcome::Unchanged
        );
        assert_eq!(revision(&st).await, before, "a repeat wrote the catalog");

        // A rotated key is a new job version: PCs that succeeded for the old
        // key fire again under `once_per_version`.
        let rotated = key_of(&signer("backend-2"));
        let (job2, schedule2) = definitions(Some(&rotated), &BackupState::BackedUp).unwrap();
        assert_ne!(job2.version, job.version);
        assert_eq!(
            apply(&st, &caller, job2.clone(), schedule2.clone())
                .await
                .unwrap(),
            Outcome::Updated
        );
        let stored_job = crate::api::jobs::fetch(&st.jetstream, JOB_ID)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(identity_of_version(&stored_job.version), job2.version);
        let current = st
            .jetstream
            .get_key_value(kanade_shared::kv::BUCKET_SCRIPT_CURRENT)
            .await
            .unwrap()
            .get(JOB_ID)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&current[..], stored_job.version.as_bytes());

        // A disabled schedule is re-armed by the action.
        let mut paused = schedule2.clone();
        paused.enabled = false;
        crate::api::schedules::upsert(&st, &caller, paused, None)
            .await
            .unwrap();
        assert_eq!(
            apply(&st, &caller, job2.clone(), schedule2.clone())
                .await
                .unwrap(),
            Outcome::Updated
        );

        // So is a revoked job: otherwise every Agent skips it forever.
        let status = st
            .jetstream
            .get_key_value(BUCKET_SCRIPT_STATUS)
            .await
            .unwrap();
        status
            .put(JOB_ID, SCRIPT_STATUS_REVOKED.as_bytes().to_vec().into())
            .await
            .unwrap();
        assert!(!is_current(&st, &job2, &schedule2).await);
        assert_eq!(
            apply(&st, &caller, job2.clone(), schedule2.clone())
                .await
                .unwrap(),
            Outcome::Updated
        );
        assert_eq!(
            &status.get(JOB_ID).await.unwrap().unwrap()[..],
            SCRIPT_STATUS_ACTIVE.as_bytes()
        );
        assert!(is_current(&st, &job2, &schedule2).await);
        assert_eq!(
            apply(&st, &caller, job2, schedule2).await.unwrap(),
            Outcome::Unchanged
        );
    }

    #[tokio::test]
    async fn the_four_counts_match_the_classifier() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let rows: [(&str, Option<&str>); 9] = [
            ("never", None),
            ("garbled", Some("not json")),
            ("object", Some("{}")),
            ("empty", Some("[]")),
            ("ready", Some(r#"["old:11","backend-1:aa"]"#)),
            ("bare", Some(r#"["backend-1"]"#)),
            ("other-fp", Some(r#"["backend-1:bb"]"#)),
            ("other", Some(r#"["old:11"]"#)),
            ("empty-2", Some("[]")),
        ];
        for (pc, keys) in rows {
            sqlx::query("INSERT INTO agents (pc_id, hostname, command_keys) VALUES (?, ?, ?)")
                .bind(pc)
                .bind(pc)
                .bind(keys)
                .execute(&pool)
                .await
                .unwrap();
        }
        let got = counts(&pool, "backend-1", "aa").await.unwrap();
        assert_eq!(
            got,
            Counts {
                ready: 2,
                no_key: 2,
                other_keys: 2,
                too_old: 3,
            }
        );
        // Row by row, SQL and the shared classifier agree.
        for (pc, keys) in rows {
            let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT ");
            push_readiness(&mut qb, "backend-1", "aa");
            qb.push(" AS r FROM agents WHERE pc_id = ").push_bind(pc);
            let sql: String = qb.build().fetch_one(&pool).await.unwrap().get("r");
            let parsed = keys.and_then(|k| serde_json::from_str::<Vec<String>>(k).ok());
            assert_eq!(
                sql,
                classify(parsed.as_deref(), "backend-1", "aa").as_str(),
                "{pc}"
            );
        }
    }
}
