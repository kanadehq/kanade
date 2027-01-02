//! The reconciliation over an in-memory store and a real SQLite ledger. It
//! needs no broker, so it always runs, and it injects broker faults the real
//! broker cannot be made to produce on demand: a publication stored with its
//! acknowledgement lost, a publication that never arrived, a failed chunk
//! write.
use std::collections::BTreeMap;

use anyhow::Context as _;
use futures::future::BoxFuture;
use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity};

use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Publish {
    #[default]
    Normal,
    /// The broker stores the ObjectInfo but its acknowledgement is lost.
    LostAck,
    /// The request fails before the broker stores anything.
    Dropped,
    /// The request is sent but held in flight; `deliver_held` lets it arrive.
    Held,
}

/// A broker operation that never answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stall {
    FirstWrite,
    Publish,
    Purge,
}

type OnWrite = Arc<dyn Fn(usize) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Default)]
struct State {
    committed: BTreeMap<String, (ObjectInfo, Vec<u8>)>,
    /// The delivery store: every message, by subject.
    stored: BTreeMap<String, Vec<Vec<u8>>>,
    publish: Publish,
    /// Fail the write attempt with this (1-based) number.
    fail_write: Option<usize>,
    writes: usize,
    publications: usize,
    /// Runs after each stored chunk, with the number of writes so far.
    on_write: Option<OnWrite>,
    /// Reading the committed store fails, as a broker timeout would.
    committed_unavailable: bool,
    /// Counting delivered chunks fails, as a broker timeout would.
    chunk_count_unavailable: bool,
    /// Runs after a publication is stored, before it is acknowledged.
    on_publish: Option<Arc<dyn Fn() + Send + Sync>>,
    /// A publication sent but still in flight.
    held: Option<(String, Vec<u8>)>,
    /// This operation hangs, after notifying.
    stall: Option<(Stall, Arc<tokio::sync::Notify>)>,
    /// Purging this one subject fails, as a broker error would.
    fail_purge: Option<String>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    /// The delivered bytes of `key`, checked as an Agent would.
    fn read(&self, key: &str) -> Option<Vec<u8>> {
        self.with(|s| {
            let info: ObjectInfo =
                serde_json::from_slice(s.stored.get(&meta_subject(key))?.last()?).unwrap();
            delivered(&info, key).unwrap();
            let chunks = &s.stored[&chunk_subject(&info.nuid)];
            assert_eq!(chunks.len(), info.chunks);
            Some(chunks.concat())
        })
    }

    fn subjects(&self) -> Vec<String> {
        self.with(|s| s.stored.keys().cloned().collect())
    }

    fn committed(&self) -> BTreeMap<String, (ObjectInfo, Vec<u8>)> {
        self.with(|s| s.committed.clone())
    }

    /// The held publication reaches the broker, which checks it against
    /// what the subject holds now.
    fn deliver_held(&self) {
        self.with(|s| {
            let (subject, payload) = s.held.take().expect("a held publication");
            s.stored.entry(subject).or_insert_with(|| vec![payload]);
        });
    }

    /// Hang forever if `op` is the stalled operation.
    async fn stall(&self, op: Stall) {
        let stalled = self.with(|s| {
            s.stall
                .as_ref()
                .filter(|(o, _)| *o == op)
                .map(|(_, n)| n.clone())
        });
        if let Some(reached) = stalled {
            reached.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

fn body(bytes: Vec<u8>) -> Body {
    Box::new(std::io::Cursor::new(bytes))
}

impl Objects for Fake {
    async fn committed_info(&self, key: &str) -> Result<Option<ObjectInfo>> {
        self.with(|s| {
            ensure!(
                !s.committed_unavailable,
                "committed artifact read timed out"
            );
            Ok(s.committed.get(key).map(|(info, _)| info.clone()))
        })
    }

    async fn committed_body(&self, key: &str, nuid: &str) -> Result<Body> {
        let bytes = self.with(|s| {
            s.committed
                .get(key)
                .filter(|(info, _)| info.nuid == nuid)
                .map(|(_, bytes)| bytes.clone())
        });
        Ok(body(bytes.context("committed artifact changed")?))
    }

    async fn info(&self, key: &str) -> Result<Option<ObjectInfo>> {
        self.with(|s| {
            s.stored
                .get(&meta_subject(key))
                .and_then(|messages| messages.last())
                .map(|payload| {
                    serde_json::from_slice(payload).map_err(|_| anyhow::Error::new(MalformedMeta))
                })
                .transpose()
        })
    }

    async fn chunk_count(&self, nuid: &str) -> Result<u64> {
        self.with(|s| {
            ensure!(
                !s.chunk_count_unavailable,
                "deployment artifact chunk count timed out"
            );
            Ok(s.stored
                .get(&chunk_subject(nuid))
                .map_or(0, |chunks| chunks.len() as u64))
        })
    }

    async fn body(&self, key: &str, nuid: &str) -> Result<Body> {
        let info = self
            .info(key)
            .await?
            .context("delivered metadata is missing")?;
        ensure!(info.nuid == nuid, "delivered metadata changed");
        Ok(body(self.with(|s| {
            s.stored
                .get(&chunk_subject(nuid))
                .map(|chunks| chunks.concat())
                .unwrap_or_default()
        })))
    }

    async fn write_chunk(&self, nuid: &str, chunk: Vec<u8>) -> Result<()> {
        if self.with(|s| s.writes) == 0 {
            self.stall(Stall::FirstWrite).await;
        }
        let (hook, written) = self.with(|s| {
            s.writes += 1;
            if s.fail_write == Some(s.writes) {
                bail!("injected chunk write failure");
            }
            s.stored.entry(chunk_subject(nuid)).or_default().push(chunk);
            Ok((s.on_write.clone(), s.writes))
        })?;
        if let Some(hook) = hook {
            hook(written).await;
        }
        Ok(())
    }

    type Link = ();

    async fn link(&self) -> Result<()> {
        Ok(())
    }

    async fn publish(&self, (): &(), info: &ObjectInfo) -> Result<(), Cas> {
        self.stall(Stall::Publish).await;
        self.with(|s| {
            if s.publish == Publish::Dropped {
                return Err(Cas::Uncertain);
            }
            let subject = meta_subject(&info.name);
            if s.publish == Publish::Held {
                s.held = Some((subject, serde_json::to_vec(info).unwrap()));
                return Err(Cas::Uncertain);
            }
            if s.stored.contains_key(&subject) {
                return Err(Cas::Exists);
            }
            s.stored
                .insert(subject, vec![serde_json::to_vec(info).unwrap()]);
            s.publications += 1;
            if let Some(hook) = &s.on_publish {
                hook();
            }
            match s.publish {
                Publish::LostAck => Err(Cas::Uncertain),
                _ => Ok(()),
            }
        })
    }

    /// Per-subject positions stand in for stream sequences: the fake never
    /// delays a purge, so a fence always lands right after the newest message.
    async fn last_seq(&self, subject: &str) -> Result<Option<u64>> {
        Ok(self.with(|s| s.stored.get(subject).map(|m| m.len() as u64)))
    }

    async fn purge(&self, (): &(), subject: String, before: u64) -> Result<()> {
        self.stall(Stall::Purge).await;
        ensure!(
            self.with(|s| s.fail_purge.as_deref() != Some(subject.as_str())),
            "purge of {subject} failed"
        );
        self.with(|s| {
            if let Some(messages) = s.stored.get_mut(&subject) {
                let n = usize::try_from(before.saturating_sub(1))
                    .unwrap_or(usize::MAX)
                    .min(messages.len());
                messages.drain(..n);
                if messages.is_empty() {
                    s.stored.remove(&subject);
                }
            }
        });
        Ok(())
    }

    async fn subjects(&self) -> Result<Vec<String>> {
        Ok(Fake::subjects(self))
    }
}

struct Env {
    fake: Fake,
    pool: SqlitePool,
    _db: tempfile::TempDir,
    clock: Arc<AtomicI64>,
}

impl Env {
    async fn new() -> Self {
        let (pool, db) = ledger_pool().await;
        Self {
            fake: Fake::default(),
            pool,
            _db: db,
            clock: Arc::new(AtomicI64::new(NOW)),
        }
    }

    fn clock(&self) -> impl Fn() -> i64 + use<> {
        let clock = self.clock.clone();
        move || clock.load(Ordering::SeqCst)
    }

    /// A fresh worker over the same store and ledger: a restart.
    fn worker(&self, max_bytes: u64) -> Worker<Fake> {
        Worker::with_objects(self.fake.clone(), self.pool.clone(), Settings { max_bytes })
    }

    /// Commit a CLI publication with a manifest to the committed store.
    fn commit(&self, version: &str, len: usize) -> (PlanArtifact, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 + version.len()) as u8).collect();
        let identity = ArtifactIdentity::from_app_package_key(&format!(
            "cli/{version}/linux-x86_64-musl.tar_gz"
        ))
        .unwrap();
        let nuid = format!("committed{}", version.replace('.', ""));
        let (artifact, info) = plan_fixture(identity, ArtifactIntegrity::of(&bytes), &nuid);
        self.fake
            .with(|s| s.committed.insert(info.name.clone(), (info, bytes.clone())));
        (artifact, bytes)
    }

    async fn approve(&self, plan_id: &str, artifact: &PlanArtifact, expires_at: i64) {
        let catalog = ArtifactCatalog::fixed(self.fake.committed().into_values().map(|(i, _)| i));
        approve(&self.pool, &catalog, plan_id, artifact, expires_at).await;
    }

    async fn revoke(&self, plan_id: &str) {
        deploy_plans::revoke_plan(&self.pool, plan_id, "op", None, NOW)
            .await
            .unwrap();
    }

    async fn ledger(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT object_key, state FROM deployment_artifacts ORDER BY object_key")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    fn counts(&self) -> (usize, usize) {
        self.fake.with(|s| (s.writes, s.publications))
    }
}

#[tokio::test]
async fn approved_artifacts_are_copied_shared_and_removed_with_the_last_plan() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    let committed = env.fake.committed();
    let worker = env.worker(MIB);

    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(report.copied.is_empty() && report.refused.is_empty());
    assert!(env.fake.subjects().is_empty(), "no plan, no copy");

    env.approve("p1", &artifact, NOW + 600).await;
    env.approve("p2", &artifact, NOW + 1200).await;
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
    assert_eq!(env.ledger().await, [(k.clone(), "ready".into())]);
    let copied = env.counts();
    assert_eq!(copied, (3, 1), "one chunk set and one publication");

    // Idempotent: another pass and a restarted worker (which re-hashes the
    // copy) keep the one copy without writing anything.
    for worker in [&worker, &env.worker(MIB)] {
        let report = worker.reconcile(env.clock()).await.unwrap();
        assert!(
            report.copied.is_empty() && report.removed.is_empty() && report.refused.is_empty(),
            "{report:?}"
        );
    }
    assert_eq!(env.counts(), copied);

    // Revoking one of two plans keeps the shared artifact.
    env.revoke("p1").await;
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(env.fake.read(&k).is_some());

    // The other plan's expiry removes it, and nothing else.
    env.clock.store(NOW + 1200, Ordering::SeqCst);
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.removed, vec![k.clone()], "{report:?}");
    assert!(env.fake.subjects().is_empty());
    assert!(env.ledger().await.is_empty());
    assert_eq!(env.fake.committed(), committed, "committed store untouched");
}

#[tokio::test]
async fn a_withdrawn_plan_stops_the_copy_at_the_next_recheck() {
    let env = Env::new().await;
    let len = 5 * MIB as usize;
    let (artifact, _) = env.commit("1.0.0", len);
    assert!(len.div_ceil(CHUNK_SIZE) > RECHECK_CHUNKS);

    // Revoked or expired before the copy starts: nothing is written.
    env.approve("p-before", &artifact, NOW + 600).await;
    env.revoke("p-before").await;
    let report = env.worker(8 * MIB).reconcile(env.clock()).await.unwrap();
    assert!(report.copied.is_empty() && report.refused.is_empty());
    assert_eq!(env.counts(), (0, 0));

    for case in ["revoke", "expire"] {
        let plan = format!("p-{case}");
        env.approve(&plan, &artifact, NOW + 600).await;
        let (pool, clock) = (env.pool.clone(), env.clock.clone());
        env.fake.with(|s| {
            s.writes = 0;
            s.on_write = Some(Arc::new(move |n: usize| -> BoxFuture<'static, ()> {
                let (pool, clock, plan) = (pool.clone(), clock.clone(), plan.clone());
                Box::pin(async move {
                    if n != 3 {
                        return;
                    }
                    if case == "revoke" {
                        deploy_plans::revoke_plan(&pool, &plan, "op", None, NOW)
                            .await
                            .unwrap();
                    } else {
                        clock.store(NOW + 600, Ordering::SeqCst);
                    }
                })
            }));
        });
        let report = env.worker(8 * MIB).reconcile(env.clock()).await.unwrap();
        assert!(
            report.copied.is_empty() && report.refused.is_empty(),
            "{case}: {report:?}"
        );
        assert_eq!(
            env.counts(),
            (RECHECK_CHUNKS, 0),
            "{case}: stopped at the first re-check, not after the whole transfer"
        );
        assert!(env.fake.subjects().is_empty(), "{case}: chunks discarded");
        assert!(env.ledger().await.is_empty(), "{case}");
        env.fake.with(|s| s.on_write = None);
        env.clock.store(NOW, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn a_lost_publication_ack_adopts_the_stored_generation() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;

    env.fake.with(|s| s.publish = Publish::LostAck);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(report.copied.is_empty(), "{report:?}");
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &k);
    assert!(reason.contains("outcome unknown"), "{reason}");
    // The row stays `copying`: the outcome is decided by what the store holds.
    assert_eq!(env.ledger().await, [(k.clone(), "copying".into())]);
    let stored = env.counts();
    assert_eq!(stored.1, 1);

    env.fake.with(|s| s.publish = Publish::Normal);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "adopted, not copied again: {report:?}"
    );
    assert_eq!(env.counts(), stored, "nothing written or published again");
    assert_eq!(env.ledger().await, [(k.clone(), "ready".into())]);
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
    assert_eq!(env.fake.subjects().len(), 2);
}

#[tokio::test]
async fn failed_publications_and_chunk_writes_leave_nothing_behind() {
    let env = Env::new().await;
    let (first, first_bytes) = env.commit("1.0.0", 300_000);
    let k = key(&first);
    env.approve("p1", &first, NOW + 600).await;

    // A publication that never reached the store: the generation is removed
    // and copied afresh.
    env.fake.with(|s| s.publish = Publish::Dropped);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert_eq!(env.ledger().await, [(k.clone(), "copying".into())]);
    assert_eq!(env.fake.read(&k), None, "nothing is visible as complete");
    env.fake.with(|s| s.publish = Publish::Normal);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&first_bytes[..]));
    assert_eq!(
        env.fake.subjects().len(),
        2,
        "the abandoned chunks are gone"
    );

    // A failed chunk write discards what was written and refuses the copy.
    let (second, second_bytes) = env.commit("2.0.0", 300_000);
    env.approve("p2", &second, NOW + 600).await;
    env.fake.with(|s| s.fail_write = Some(s.writes + 2));
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &key(&second));
    assert!(reason.contains("injected chunk write failure"), "{reason}");
    assert_eq!(env.ledger().await, [(k.clone(), "ready".into())]);
    assert_eq!(env.fake.subjects().len(), 2);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, [key(&second)], "{report:?}");
    assert_eq!(
        env.fake.read(&key(&second)).as_deref(),
        Some(&second_bytes[..])
    );
}

#[tokio::test]
async fn restarts_finish_interrupted_copies_and_removals() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    let mut plan = "p1".to_owned();
    env.approve(&plan, &artifact, NOW + 600).await;

    for at in [
        Step::Recorded,
        Step::ChunksWritten,
        Step::Rechecked,
        Step::Published,
    ] {
        let (hook, reached) = crash_at(at, k.clone());
        crash(env.worker(MIB).with_hook(hook), env.clock(), reached).await;
        // Nothing half-copied is ever visible as complete.
        match env.fake.read(&k) {
            None => assert_ne!(at, Step::Published),
            Some(found) => assert_eq!(found, bytes, "{at:?}"),
        }
        let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
        assert!(report.refused.is_empty(), "{at:?}: {report:?}");
        assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]), "{at:?}");
        assert_eq!(env.ledger().await, [(k.clone(), "ready".into())], "{at:?}");
        assert_eq!(env.fake.subjects().len(), 2, "{at:?}");
        if at != Step::Published {
            env.revoke(&plan).await;
            env.worker(MIB).reconcile(env.clock()).await.unwrap();
            assert!(env.fake.subjects().is_empty(), "{at:?}");
            plan = format!("p1-{at:?}");
            env.approve(&plan, &artifact, NOW + 600).await;
        }
    }

    env.clock.store(NOW + 600, Ordering::SeqCst);
    for at in [Step::MarkedDeleting, Step::MetadataPurged] {
        let (hook, reached) = crash_at(at, k.clone());
        crash(env.worker(MIB).with_hook(hook), env.clock(), reached).await;
        assert_eq!(env.ledger().await, [(k.clone(), "ready".into())], "{at:?}");
        if at == Step::MetadataPurged {
            assert_eq!(env.fake.read(&k), None);
        }
        env.worker(MIB).reconcile(env.clock()).await.unwrap();
        assert!(env.ledger().await.is_empty(), "{at:?}");
        assert!(env.fake.subjects().is_empty(), "{at:?}");
        if at == Step::MarkedDeleting {
            env.clock.store(NOW, Ordering::SeqCst);
            env.worker(MIB).reconcile(env.clock()).await.unwrap();
            env.clock.store(NOW + 600, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn a_full_store_refuses_without_evicting_what_plans_need() {
    let env = Env::new().await;
    let (first, first_bytes) = env.commit("1.0.0", 300_000);
    let (second, _) = env.commit("2.0.0", 300_000);
    env.approve("p1", &first, NOW + 600).await;
    let worker = env.worker(500_000);
    worker.reconcile(env.clock()).await.unwrap();
    env.approve("p2", &second, NOW + 600).await;
    let report = worker.reconcile(env.clock()).await.unwrap();
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &key(&second));
    assert!(
        reason.contains("deployment artifact store full"),
        "{reason}"
    );
    assert_eq!(
        env.fake.read(&key(&first)).as_deref(),
        Some(&first_bytes[..])
    );
    assert_eq!(env.fake.read(&key(&second)), None);
    env.revoke("p1").await;
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.removed, [key(&first)]);
    assert_eq!(report.copied, [key(&second)]);
}

#[tokio::test]
async fn tampered_missing_and_unrecorded_data_is_replaced_or_removed() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;
    let worker = env.worker(MIB);
    worker.reconcile(env.clock()).await.unwrap();
    let nuid = || worker_nuid(&env.fake, &k);

    // Changed chunk bytes are found when a restarted worker re-hashes.
    let original = nuid();
    env.fake.with(|s| {
        s.stored.get_mut(&chunk_subject(&original)).unwrap()[0][1] ^= 1;
    });
    assert!(
        worker
            .reconcile(env.clock())
            .await
            .unwrap()
            .copied
            .is_empty(),
        "the running worker already hashed this copy"
    );
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
    assert_ne!(nuid(), original);

    // Missing chunks, and data the ledger never recorded.
    let current = nuid();
    env.fake.with(|s| {
        s.stored.remove(&chunk_subject(&current));
        s.stored
            .insert(chunk_subject("0123456789abcdef"), vec![b"x".to_vec()]);
        s.stored.insert(
            meta_subject("cli/9.9.9/linux-x86_64-musl.tar_gz"),
            vec![b"{}".to_vec()],
        );
    });
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
    assert_eq!(env.fake.subjects().len(), 2);

    // The committed artifact going missing stops delivery.
    env.fake.with(|s| s.committed.clear());
    let report = worker.reconcile(env.clock()).await.unwrap();
    let [(refused, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert_eq!(refused, &k);
    assert!(reason.contains("not admissible"), "{reason}");
    assert!(env.fake.subjects().is_empty());
}

#[tokio::test]
async fn a_removal_is_never_interleaved_with_an_approval() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;
    env.worker(MIB).reconcile(env.clock()).await.unwrap();
    env.revoke("p1").await;
    let (pool, committed) = (env.pool.clone(), env.fake.committed());
    let approval = Arc::new(Mutex::new(None));
    let started = approval.clone();
    let worker = env
        .worker(MIB)
        .with_hook(move |step, _| -> BoxFuture<'static, ()> {
            let (pool, committed, started) = (pool.clone(), committed.clone(), started.clone());
            let a = artifact.clone();
            Box::pin(async move {
                if step != Step::MarkedDeleting {
                    return;
                }
                let task = tokio::spawn(async move {
                    let catalog = ArtifactCatalog::fixed(committed.into_values().map(|(i, _)| i));
                    approve(&pool, &catalog, "p2", &a, NOW + 600).await;
                });
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(!task.is_finished(), "the approval waits for the removal");
                *started.lock().unwrap() = Some(task);
            })
        });
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.removed, vec![k.clone()], "{report:?}");
    // The approval committed after the removal finished, so nothing it saw
    // is removed afterwards: the next pass copies the artifact again.
    let task = approval.lock().unwrap().take().unwrap();
    task.await.unwrap();
    assert_eq!(env.fake.read(&k), None);
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![k.clone()], "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
}

#[tokio::test]
async fn nothing_is_published_past_the_last_expiry() {
    let env = Env::new().await;
    let (artifact, _) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);

    // Too little validity left to acknowledge a publication: not published.
    env.approve("p-short", &artifact, NOW + PUBLISH_MARGIN_SECS)
        .await;
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "{report:?}"
    );
    assert_eq!(env.counts().1, 0, "no publication");
    assert!(env.fake.subjects().is_empty() && env.ledger().await.is_empty());

    // The clock moves after the plans were re-read: into the margin, or
    // past the expiry. The clock is read again before publishing, so
    // nothing becomes visible to an Agent.
    env.revoke("p-short").await;
    env.approve("p-long", &artifact, NOW + 600).await;
    for moved_to in [NOW + 600 - PUBLISH_MARGIN_SECS, NOW + 600] {
        let clock = env.clock.clone();
        let worker = env
            .worker(MIB)
            .with_hook(move |step, _| -> BoxFuture<'static, ()> {
                if step == Step::Rechecked {
                    clock.store(moved_to, Ordering::SeqCst);
                }
                Box::pin(std::future::ready(()))
            });
        let report = worker.reconcile(env.clock()).await.unwrap();
        assert!(
            report.copied.is_empty() && report.refused.is_empty(),
            "{report:?}"
        );
        assert_eq!(env.counts().1, 0, "never published");
        assert_eq!(env.fake.read(&k), None);
        assert!(env.fake.subjects().is_empty() && env.ledger().await.is_empty());
        env.clock.store(NOW, Ordering::SeqCst);
    }

    // A clock that jumps past the expiry during the bounded publication
    // itself: the publication is withdrawn before the pass returns.
    let clock = env.clock.clone();
    env.fake.with(|s| {
        s.on_publish = Some(Arc::new(move || clock.store(NOW + 600, Ordering::SeqCst)));
    });
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "{report:?}"
    );
    assert_eq!(env.counts().1, 1, "published once, then withdrawn");
    assert_eq!(env.fake.read(&k), None);
    assert!(env.fake.subjects().is_empty() && env.ledger().await.is_empty());
}

#[tokio::test]
async fn an_unreachable_store_never_removes_a_healthy_copy() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;
    env.worker(MIB).reconcile(env.clock()).await.unwrap();
    let copied = env.counts();

    env.fake.with(|s| s.committed_unavailable = true);
    // A restarted worker that has not re-hashed the copy yet, too.
    for worker in [env.worker(MIB), env.worker(MIB)] {
        let report = worker.reconcile(env.clock()).await.unwrap();
        let [(refused, reason)] = &report.refused[..] else {
            panic!("{report:?}")
        };
        assert_eq!(refused, &k);
        assert!(reason.contains("timed out"), "{reason}");
        assert!(report.removed.is_empty() && report.copied.is_empty());
        assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
        assert_eq!(env.ledger().await, [(k.clone(), "ready".into())]);
    }
    env.fake.with(|s| s.committed_unavailable = false);
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(
        report.refused.is_empty() && report.copied.is_empty(),
        "{report:?}"
    );
    assert_eq!(env.counts(), copied, "nothing rewritten");
}

#[tokio::test]
async fn malformed_metadata_of_one_key_does_not_stop_the_others() {
    let env = Env::new().await;
    let (first, first_bytes) = env.commit("1.0.0", 300_000);
    let (second, second_bytes) = env.commit("2.0.0", 300_000);
    env.approve("p1", &first, NOW + 600).await;
    // A lost acknowledgement leaves the row `copying`; the stored ObjectInfo
    // is then damaged before the restart.
    env.fake.with(|s| s.publish = Publish::LostAck);
    env.worker(MIB).reconcile(env.clock()).await.unwrap();
    env.fake.with(|s| {
        s.publish = Publish::Normal;
        s.stored
            .insert(meta_subject(&key(&first)), vec![b"{}".to_vec()]);
    });
    assert_eq!(env.ledger().await, [(key(&first), "copying".into())]);
    env.approve("p2", &second, NOW + 600).await;
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert!(report.refused.is_empty(), "{report:?}");
    assert_eq!(report.copied, vec![key(&first), key(&second)], "{report:?}");
    assert_eq!(
        env.fake.read(&key(&first)).as_deref(),
        Some(&first_bytes[..])
    );
    assert_eq!(
        env.fake.read(&key(&second)).as_deref(),
        Some(&second_bytes[..])
    );
    assert_eq!(env.fake.subjects().len(), 4);
}

#[tokio::test]
async fn a_failed_start_is_retried_until_the_broker_answers() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let started = start_with_retry(Duration::from_millis(1), || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        async move {
            ensure!(n >= 3, "broker unavailable");
            Ok(n)
        }
    })
    .await;
    assert_eq!(started, 3);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

fn worker_nuid(fake: &Fake, key: &str) -> String {
    fake.with(|s| {
        let info: ObjectInfo =
            serde_json::from_slice(s.stored[&meta_subject(key)].last().unwrap()).unwrap();
        info.nuid
    })
}

#[tokio::test]
async fn losing_any_one_chunk_is_found_without_a_restart() {
    let env = Env::new().await;
    // Three chunks.
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;
    let worker = env.worker(MIB);
    worker.reconcile(env.clock()).await.unwrap();
    for lost in [0, 1] {
        let nuid = worker_nuid(&env.fake, &k);
        env.fake.with(|s| {
            s.stored
                .get_mut(&chunk_subject(&nuid))
                .unwrap()
                .remove(lost);
            s.chunk_count_unavailable = true;
        });
        // A count that cannot be read is not damage: the copy stays.
        let report = worker.reconcile(env.clock()).await.unwrap();
        let [(refused, reason)] = &report.refused[..] else {
            panic!("{report:?}")
        };
        assert_eq!(refused, &k);
        assert!(reason.contains("timed out"), "{reason}");
        assert!(report.copied.is_empty() && report.removed.is_empty());
        assert_eq!(worker_nuid(&env.fake, &k), nuid);

        // Counted, the loss is found by the worker that already hashed it.
        env.fake.with(|s| s.chunk_count_unavailable = false);
        let report = worker.reconcile(env.clock()).await.unwrap();
        assert_eq!(report.copied, vec![k.clone()], "chunk {lost}: {report:?}");
        assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
        assert_ne!(worker_nuid(&env.fake, &k), nuid);
    }
}

#[tokio::test]
async fn the_size_bound_counts_more_than_the_bytes() {
    let env = Env::new().await;
    let (artifact, _) = env.commit("1.0.0", 300_000);
    env.approve("p1", &artifact, NOW + 600).await;
    let report = env
        .worker(300_000 + 100)
        .reconcile(env.clock())
        .await
        .unwrap();
    let [(_, reason)] = &report.refused[..] else {
        panic!("{report:?}")
    };
    assert!(
        reason.contains("deployment artifact store full"),
        "{reason}"
    );
    assert_eq!(env.counts(), (0, 0), "refused before anything is written");
    assert!(env.ledger().await.is_empty());
}

#[tokio::test]
async fn a_plan_withdrawn_while_earlier_keys_copy_gets_nothing_written() {
    let env = Env::new().await;
    let (first, first_bytes) = env.commit("1.0.0", 300_000);
    let (second, _) = env.commit("2.0.0", 300_000);
    env.approve("p1", &first, NOW + 600).await;
    env.approve("p2", &second, NOW + 600).await;
    // Both are in the pass's list; the second loses its plan while the
    // first is copied.
    let pool = env.pool.clone();
    let first_key = key(&first);
    let worker = env
        .worker(MIB)
        .with_hook(move |step, k| -> BoxFuture<'static, ()> {
            if step == Step::Published && k == first_key {
                let pool = pool.clone();
                Box::pin(async move {
                    deploy_plans::revoke_plan(&pool, "p2", "op", None, NOW)
                        .await
                        .unwrap();
                })
            } else {
                Box::pin(std::future::ready(()))
            }
        });
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![key(&first)], "{report:?}");
    assert_eq!(env.counts(), (3, 1), "only the first artifact's chunks");
    assert_eq!(
        env.fake.read(&key(&first)).as_deref(),
        Some(&first_bytes[..])
    );
    assert_eq!(env.fake.subjects().len(), 2);
    assert_eq!(env.ledger().await, [(key(&first), "ready".into())]);
}

#[tokio::test]
async fn recovery_never_removes_chunks_another_copy_records() {
    let env = Env::new().await;
    let (first, first_bytes) = env.commit("1.0.0", 300_000);
    let (second, second_bytes) = env.commit("2.0.0", 300_000);
    env.approve("p2", &second, NOW + 600).await;
    env.worker(MIB).reconcile(env.clock()).await.unwrap();
    let second_nuid = worker_nuid(&env.fake, &key(&second));
    // An interrupted copy of the first whose ObjectInfo, still decodable,
    // names the second's chunks.
    env.approve("p1", &first, NOW + 600).await;
    env.fake.with(|s| s.publish = Publish::LostAck);
    env.worker(MIB).reconcile(env.clock()).await.unwrap();
    env.fake.with(|s| {
        s.publish = Publish::Normal;
        let subject = meta_subject(&key(&first));
        let mut info: ObjectInfo = serde_json::from_slice(&s.stored[&subject][0]).unwrap();
        info.nuid = second_nuid.clone();
        s.stored
            .insert(subject, vec![serde_json::to_vec(&info).unwrap()]);
    });
    assert_eq!(
        env.ledger().await,
        [
            (key(&first), "copying".into()),
            (key(&second), "ready".into())
        ]
    );
    let report = env.worker(MIB).reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, vec![key(&first)], "{report:?}");
    assert_eq!(worker_nuid(&env.fake, &key(&second)), second_nuid);
    assert_eq!(
        env.fake.read(&key(&second)).as_deref(),
        Some(&second_bytes[..])
    );
    assert_eq!(
        env.fake.read(&key(&first)).as_deref(),
        Some(&first_bytes[..])
    );
}

#[tokio::test]
async fn a_revocation_before_the_first_chunk_gets_nothing_written() {
    let env = Env::new().await;
    let (artifact, _) = env.commit("1.0.0", 300_000);
    env.approve("p1", &artifact, NOW + 600).await;
    // After the copy's first re-check, before any chunk is written.
    let pool = env.pool.clone();
    let worker = env
        .worker(MIB)
        .with_hook(move |step, _| -> BoxFuture<'static, ()> {
            if step == Step::Recorded {
                let pool = pool.clone();
                Box::pin(async move {
                    deploy_plans::revoke_plan(&pool, "p1", "op", None, NOW)
                        .await
                        .unwrap();
                })
            } else {
                Box::pin(std::future::ready(()))
            }
        });
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(
        report.copied.is_empty() && report.refused.is_empty(),
        "{report:?}"
    );
    assert_eq!(
        env.counts(),
        (0, 0),
        "no chunk written after the revocation"
    );
    assert!(env.fake.subjects().is_empty() && env.ledger().await.is_empty());
}

#[tokio::test]
async fn a_stalled_broker_never_holds_the_write_lock_past_other_writers() {
    // Another Backend writer with a busy timeout well above the lock budget
    // (the production pair is 20 s within 30 s). Without the budget, a
    // broker that never answers keeps the lock until that writer fails.
    let budget = std::time::Duration::from_millis(500);
    let busy = std::time::Duration::from_secs(3);
    for stall in [Stall::FirstWrite, Stall::Publish, Stall::Purge] {
        let env = Env::new().await;
        let (artifact, bytes) = env.commit("1.0.0", 300_000);
        let k = key(&artifact);
        env.approve("p1", &artifact, NOW + 600).await;
        let worker = env.worker(MIB).with_lock_budget(budget);
        if stall == Stall::Purge {
            worker.reconcile(env.clock()).await.unwrap();
            env.revoke("p1").await;
        }
        let (other, _) = env.commit("2.0.0", 1000);
        let catalog = ArtifactCatalog::fixed(env.fake.committed().into_values().map(|(i, _)| i));
        let path = env._db.path().join("kanade.db");
        let writer = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                crate::shutdown::sqlite_options(path.to_str().unwrap())
                    .unwrap()
                    .busy_timeout(busy),
            )
            .await
            .unwrap();
        let reached = Arc::new(tokio::sync::Notify::new());
        env.fake.with(|s| s.stall = Some((stall, reached.clone())));

        let (report, ()) = tokio::join!(worker.reconcile(env.clock()), async {
            // The worker holds the write lock, waiting on the broker.
            reached.notified().await;
            approve(&writer, &catalog, "unrelated", &other, NOW + 600).await;
        });
        let report = report.unwrap();
        let [(refused, reason)] = &report.refused[..] else {
            panic!("{report:?}")
        };
        assert_eq!(refused, &k);
        let row = || async {
            env.ledger()
                .await
                .into_iter()
                .find(|(key, _)| *key == k)
                .map(|(_, state)| state)
        };
        match stall {
            Stall::FirstWrite => {
                assert!(reason.contains("lock budget"), "{reason}");
                assert_eq!(row().await, None);
            }
            Stall::Publish => {
                assert!(reason.contains("outcome unknown"), "{reason}");
                assert_eq!(row().await.as_deref(), Some("copying"));
            }
            Stall::Purge => {
                assert!(reason.contains("lock budget"), "{reason}");
                assert_eq!(row().await.as_deref(), Some("deleting"));
            }
        }

        // The broker answers again: the next pass settles the key.
        env.fake.with(|s| s.stall = None);
        let report = worker.reconcile(env.clock()).await.unwrap();
        assert!(report.refused.is_empty(), "{report:?}");
        if stall == Stall::Purge {
            assert_eq!(row().await, None);
            assert!(env.fake.read(&k).is_none());
        } else {
            assert!(report.copied.contains(&k), "{report:?}");
            assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
        }
    }
}

#[tokio::test]
async fn a_publication_arriving_after_recovery_is_swept_and_a_later_approval_is_copied() {
    let env = Env::new().await;
    let (artifact, bytes) = env.commit("1.0.0", 300_000);
    let k = key(&artifact);
    env.approve("p1", &artifact, NOW + 600).await;
    let worker = env.worker(MIB);

    // The publication is sent but delayed past its wait.
    env.fake.with(|s| s.publish = Publish::Held);
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(
        report.refused[0].1.contains("outcome unknown"),
        "{report:?}"
    );
    env.fake.with(|s| s.publish = Publish::Normal);

    // Revoked meanwhile: recovery finds no ObjectInfo and removes the chunks.
    env.revoke("p1").await;
    worker.reconcile(env.clock()).await.unwrap();
    assert!(env.ledger().await.is_empty() && env.fake.subjects().is_empty());

    // Then the delayed publication arrives: complete metadata, no chunks,
    // which an Agent cannot install.
    env.fake.deliver_held();
    assert_eq!(env.fake.subjects(), [meta_subject(&k)]);

    // The orphan sweep removes it.
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(report.refused.is_empty(), "{report:?}");
    assert!(env.fake.subjects().is_empty());

    // A later approval gets a working copy.
    env.approve("p2", &artifact, NOW + 600).await;
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.copied, std::slice::from_ref(&k), "{report:?}");
    assert_eq!(env.fake.read(&k).as_deref(), Some(&bytes[..]));
}

#[tokio::test]
async fn one_orphan_that_cannot_be_purged_does_not_stop_the_others() {
    let env = Env::new().await;
    let worker = env.worker(MIB);
    let stuck = format!("$O.{BUCKET}.C.AAAA");
    let loose = format!("$O.{BUCKET}.C.BBBB");
    env.fake.with(|s| {
        s.stored.insert(stuck.clone(), vec![vec![1]]);
        s.stored.insert(loose.clone(), vec![vec![2]]);
        s.fail_purge = Some(stuck.clone());
    });

    let report = worker.reconcile(env.clock()).await.unwrap();
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert_eq!(report.refused[0].0, stuck);
    assert_eq!(env.fake.subjects(), std::slice::from_ref(&stuck));

    env.fake.with(|s| s.fail_purge = None);
    let report = worker.reconcile(env.clock()).await.unwrap();
    assert!(report.refused.is_empty(), "{report:?}");
    assert!(env.fake.subjects().is_empty());
}
