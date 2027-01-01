//! Delivery of approved deployment artifacts to Agents over NATS
//! (SPEC §2.13, #1725).
//!
//! Agents speak only NATS and hold no read grant on the committed store
//! (`OBJ_app_packages`). When explicitly enabled, this worker copies the
//! committed, signed record and bytes of every artifact an approved,
//! unexpired plan references into the dedicated `OBJ_deployment_artifacts`
//! store, and removes each copy once no such plan references it. Agents read
//! that store alone, with one exact direct GET grant.
//!
//! The copy is transport, never authority: the Agent re-verifies the signed
//! envelope, the plan, current local publisher trust, the manifest, the
//! digest and the size before installing. Every Agent shares one broker
//! role, so every delivered artifact is readable by every Agent; plan
//! targeting decides who installs it.
//!
//! Invariants:
//!
//! * One canonical ObjectInfo per key is the only completion point. Chunks are
//!   written under a fresh nuid that the SQLite ledger records first; the
//!   ObjectInfo naming them is published once, with an expected last subject
//!   sequence of zero, inside a write transaction that has just re-read the
//!   plans. A revocation therefore lands either before the publication
//!   (nothing is published) or after it (the next pass removes the copy).
//!   The plans are also re-read every `RECHECK_CHUNKS` chunks, so a copy
//!   that lost its plan stops early instead of transferring to the end.
//!   The publication also needs the binding plan to stay valid for longer
//!   than the publication can take, and an expiry observed once it returns
//!   removes the copy before the transaction ends. It goes out on a
//!   dedicated connection that never reconnects, so a request still queued
//!   when the attempt gives up is dropped rather than sent after the write
//!   lock is released.
//! * Removal re-checks that no plan references the key and removes the
//!   ObjectInfo, the chunks and the ledger row inside one write transaction,
//!   so it cannot race an approval into a missing artifact: an approval that
//!   commits first keeps the copy, one that commits later waits for the
//!   removal to finish and is copied on the next pass. An interrupted
//!   removal rolls back and is repeated, or the damaged copy rebuilt.
//! * Every interrupted copy is recorded before it starts, so a restart
//!   finishes it; objects and chunks with no ledger row are removed.
//! * A broker or store error is never taken for damage: only data that was
//!   read and found wrong (missing, malformed or with other bytes) removes a
//!   copy. One key's failure does not stop the others in the same pass.
//! * Only this store is ever written or purged. The committed store is read.
//! * The total size is bounded, counting what the broker stores besides the
//!   bytes (subjects, headers, the ObjectInfo and per-message overhead). A
//!   copy that does not fit is refused with an error; nothing an active plan
//!   needs is evicted to make room.
//!
//! The ledger assumes a single Backend process writes the store. Every
//! broker operation goes through [`Objects`], so the reconciliation runs
//! against an in-memory store in tests as well as against a real broker.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_nats::jetstream::{
    self, Context, ErrorCode,
    object_store::{ObjectInfo, ObjectOptions},
    stream::{DiscardPolicy, Stream},
};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use futures::TryStreamExt;
use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::deploy_plan::PlanArtifact;
use kanade_shared::deployment_artifacts::{
    BUCKET, CHUNK_SIZE, RECORD, ROLES, STREAM, chunk_subject, delivered, meta_subject,
};
use kanade_shared::kv::OBJECT_APP_PACKAGES;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use crate::api::app_artifacts::{admit_plan_artifact, read_object_info};
use crate::api::deploy_plans::{LoadError, approved_artifacts_on, next_approved_expiry};

const ENABLE: &str = "KANADE_DEPLOYMENT_ARTIFACT_DELIVERY";
const MAX_BYTES: &str = "KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES";
const TICK: Duration = Duration::from_secs(60);
/// While copying, the plans are re-read after this many chunks (4 MiB).
const RECHECK_CHUNKS: usize = 32;
const RETRY: Duration = Duration::from_secs(5);
/// Bounds each broker call.
const OP_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds all broker work done while one SQLite write transaction is held
/// (publication, its withdrawal, removal, the first chunk), so a slow broker
/// never keeps other Backend writers waiting until their busy timeout.
const LOCK_BUDGET: Duration = Duration::from_secs(20);
const _: () = assert!(LOCK_BUDGET.as_secs() < crate::shutdown::BUSY_TIMEOUT.as_secs());

static WAKE: Notify = Notify::const_new();

/// Ask the worker for a pass now (after an approval or a revocation). A
/// no-op when delivery is disabled.
pub(crate) fn wake() {
    WAKE.notify_one();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settings {
    pub max_bytes: u64,
}

/// `None` unless `KANADE_DEPLOYMENT_ARTIFACT_DELIVERY=enabled`; then
/// `KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES` is required.
pub(crate) fn settings_from_env() -> Result<Option<Settings>> {
    settings(
        std::env::var(ENABLE).ok().as_deref(),
        std::env::var(MAX_BYTES).ok().as_deref(),
    )
}

fn settings(enable: Option<&str>, max: Option<&str>) -> Result<Option<Settings>> {
    match enable {
        None | Some("" | "disabled") => Ok(None),
        Some("enabled") => max
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n > 0 && i64::try_from(*n).is_ok())
            .map(|max_bytes| Some(Settings { max_bytes }))
            .ok_or_else(|| {
                anyhow!("{MAX_BYTES} must be a positive byte count when {ENABLE}=enabled")
            }),
        Some(_) => bail!("{ENABLE} must be 'enabled' or 'disabled'"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Copying,
    Ready,
    Deleting,
}

#[derive(Debug, Clone)]
struct Row_ {
    key: String,
    state: State,
    nuid: String,
}

/// What one pass did, for logs and tests.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub copied: Vec<String>,
    pub removed: Vec<String>,
    pub refused: Vec<(String, String)>,
}

/// Points between the steps of a copy or a removal (fault injection in tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Recorded,
    ChunksWritten,
    Rechecked,
    Published,
    MarkedDeleting,
    MetadataPurged,
}

#[cfg(test)]
type Hook =
    std::sync::Arc<dyn Fn(Step, &str) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// A readable artifact body.
pub(crate) type Body = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Every broker operation the worker performs. Writes and purges reach the
/// delivery store only; the committed store is only ever read.
pub(crate) trait Objects: Send + Sync {
    /// The committed ObjectInfo in `OBJ_app_packages`.
    fn committed_info(&self, key: &str) -> impl Future<Output = Result<Option<ObjectInfo>>> + Send;
    /// The committed bytes of `key`, provided its ObjectInfo still names `nuid`.
    fn committed_body(&self, key: &str, nuid: &str) -> impl Future<Output = Result<Body>> + Send;
    /// The delivered ObjectInfo, deletion markers included.
    fn info(&self, key: &str) -> impl Future<Output = Result<Option<ObjectInfo>>> + Send;
    /// How many chunk messages of `nuid` are stored.
    fn chunk_count(&self, nuid: &str) -> impl Future<Output = Result<u64>> + Send;
    /// The delivered bytes of `key`, provided its ObjectInfo still names `nuid`.
    fn body(&self, key: &str, nuid: &str) -> impl Future<Output = Result<Body>> + Send;
    /// Store one chunk of `nuid` and wait for its acknowledgement.
    fn write_chunk(&self, nuid: &str, chunk: Vec<u8>) -> impl Future<Output = Result<()>> + Send;
    /// The connection publications and purges go out on, opened before the
    /// write lock is taken.
    type Link: Send + Sync;
    fn link(&self) -> impl Future<Output = Result<Self::Link>> + Send;
    /// Publish `info` only if no ObjectInfo is stored under its key.
    fn publish(
        &self,
        link: &Self::Link,
        info: &ObjectInfo,
    ) -> impl Future<Output = Result<(), Cas>> + Send;
    /// The sequence of the newest message on `subject`.
    fn last_seq(&self, subject: &str) -> impl Future<Output = Result<Option<u64>>> + Send;
    /// Remove the messages on `subject` with a sequence below `before`.
    fn purge(
        &self,
        link: &Self::Link,
        subject: String,
        before: u64,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Every subject that holds a message.
    fn subjects(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
}

/// Opens the connection ObjectInfo publications and purges go out on.
pub(crate) type Connect = std::sync::Arc<
    dyn Fn() -> futures::future::BoxFuture<'static, Result<async_nats::Client>> + Send + Sync,
>;

/// The delivery store on the broker.
pub(crate) struct Nats {
    js: Context,
    stream: Stream,
    /// Must return a client that never reconnects
    /// ([`kanade_shared::nats_client::connect_once`]).
    connect: Connect,
}

pub(crate) struct Worker<O = Nats> {
    objects: O,
    pool: SqlitePool,
    settings: Settings,
    /// Keys whose chunk bytes this process re-hashed against the committed
    /// record. A restart verifies every ready copy once.
    verified: Mutex<BTreeSet<(String, String)>>,
    /// [`LOCK_BUDGET`], shortened in tests.
    lock_budget: Duration,
    #[cfg(test)]
    hook: Option<Hook>,
}

/// Why a conditional ObjectInfo publication did not report success.
pub(crate) enum Cas {
    /// Something already occupied the key; nothing was written.
    Exists,
    /// The outcome is unknown: the broker may have stored it.
    Uncertain,
    /// No connection to publish on; nothing was sent.
    Unsent(anyhow::Error),
}

/// Every plan that wanted the artifact went away while it was being copied.
#[derive(Debug, thiserror::Error)]
#[error("no approved plan binds the artifact any longer")]
struct Withdrawn;

/// A delivered ObjectInfo was read but does not decode: damage, not an
/// unavailable broker.
#[derive(Debug, thiserror::Error)]
#[error("deployment artifact metadata is malformed")]
pub(crate) struct MalformedMeta;

/// A bounded read made no progress: the store may be unavailable, not damaged.
#[derive(Debug, thiserror::Error)]
#[error("artifact chunk read timed out")]
struct ReadTimeout;

/// The delivered ObjectInfo under a key, as read.
enum Meta {
    Absent,
    Malformed,
    Valid(Box<ObjectInfo>),
}

/// A ready copy as found on inspection. Errors reaching the store are not a
/// health verdict and keep the copy.
enum Health {
    Intact,
    Damaged(String),
}

/// The publication must be acknowledged with this much of the binding
/// plan's validity left: it is sent and acknowledged within the lock budget
/// (its connection is opened before the lock is taken).
const PUBLISH_MARGIN_SECS: i64 = LOCK_BUDGET.as_secs() as i64;

/// Upper bound on what the broker's file store counts against `max_bytes`
/// for one message besides its subject, headers and payload (34 bytes in
/// NATS 2.14).
const MESSAGE_OVERHEAD: u64 = 64;
/// Upper bound on the header block of the ObjectInfo publication.
const META_HEADERS: u64 = 128;

/// What a copy occupies in the store as the broker accounts for it: the
/// bytes, every chunk message and the ObjectInfo message, each with a
/// conservative per-message overhead.
fn footprint(info: &ObjectInfo) -> Result<u64> {
    let chunk = MESSAGE_OVERHEAD + chunk_subject(&info.nuid).len() as u64;
    let meta = MESSAGE_OVERHEAD
        + meta_subject(&info.name).len() as u64
        + META_HEADERS
        + serde_json::to_vec(info)?.len() as u64;
    Ok(info.size as u64 + info.chunks as u64 * chunk + meta)
}

/// Start the worker, retrying while the broker is unavailable, then run it.
/// A failed start never leaves an enabled Backend without delivery.
pub(crate) async fn start_and_run(js: Context, url: String, pool: SqlitePool, settings: Settings) {
    let connect: Connect = std::sync::Arc::new(move || {
        let url = url.clone();
        Box::pin(async move {
            kanade_shared::nats_client::connect_once(
                kanade_shared::nats_client::NatsRole::Backend,
                &url,
            )
            .await
        })
    });
    start_with_retry(RETRY, || {
        Worker::start(js.clone(), connect.clone(), pool.clone(), settings)
    })
    .await
    .run()
    .await;
}

async fn start_with_retry<W, Fut>(first_delay: Duration, mut start: impl FnMut() -> Fut) -> W
where
    Fut: Future<Output = Result<W>>,
{
    let mut delay = first_delay;
    loop {
        match start().await {
            Ok(worker) => return worker,
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    retry_in_secs = delay.as_secs(),
                    "deployment artifact delivery not started; retrying"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(TICK);
            }
        }
    }
}

async fn timed<T, E: std::fmt::Display>(
    what: &'static str,
    fut: impl Future<Output = Result<T, E>>,
) -> Result<T> {
    tokio::time::timeout(OP_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow!("{what} timed out"))?
        .map_err(|e| anyhow!("{what}: {e}"))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn plans_error(e: LoadError) -> anyhow::Error {
    anyhow!("deploy plan storage unavailable: {e:?}")
}

/// Create the store if needed and check the retention guarantees the ledger
/// relies on: file storage, no expiry or message limits, discard-new, direct
/// GET for Agents, and the configured size bound.
async fn ensure_store(js: &Context, settings: Settings) -> Result<Stream> {
    let max = i64::try_from(settings.max_bytes).context("store size")?;
    if js.get_stream(STREAM).await.is_err() {
        js.create_object_store(jetstream::object_store::Config {
            bucket: BUCKET.to_owned(),
            description: Some("approved deployment artifacts (read-only for Agents)".into()),
            max_bytes: max,
            storage: jetstream::stream::StorageType::File,
            ..Default::default()
        })
        .await
        .context("create deployment artifact store")?;
    }
    let mut stream = js
        .get_stream(STREAM)
        .await
        .context("deployment artifact store")?;
    let mut config = stream
        .info()
        .await
        .context("deployment artifact store info")?
        .config
        .clone();
    let subjects = [format!("$O.{BUCKET}.C.>"), format!("$O.{BUCKET}.M.>")];
    ensure!(
        config.subjects.len() == 2 && subjects.iter().all(|s| config.subjects.contains(s)),
        "deployment artifact store has unexpected subjects"
    );
    ensure!(
        config.storage == jetstream::stream::StorageType::File
            && config.discard == DiscardPolicy::New
            && config.max_age.is_zero()
            && config.max_messages <= 0
            && config.max_messages_per_subject <= 0
            && config.allow_direct
            && !config.mirror_direct
            && !config.sealed
            && !config.deny_purge
            && config.mirror.is_none()
            && config.sources.as_ref().is_none_or(Vec::is_empty)
            && config.republish.is_none()
            && config.subject_transform.is_none(),
        "deployment artifact store requires file storage, discard-new, no expiry or \
         message limits, direct GET and no forwarding"
    );
    if config.max_bytes != max {
        config.max_bytes = max;
        js.update_stream(&config)
            .await
            .context("apply deployment artifact store size bound")?;
    }
    Ok(stream)
}

impl Objects for Nats {
    async fn committed_info(&self, key: &str) -> Result<Option<ObjectInfo>> {
        read_object_info(&self.js, key)
            .await
            .map_err(|(_, e)| anyhow!(e))
    }

    async fn committed_body(&self, key: &str, nuid: &str) -> Result<Body> {
        let source = self.js.get_object_store(OBJECT_APP_PACKAGES).await?;
        let object = timed("committed artifact read", source.get(key)).await?;
        ensure!(object.info().nuid == nuid, "committed artifact changed");
        Ok(Box::new(object))
    }

    async fn info(&self, key: &str) -> Result<Option<ObjectInfo>> {
        match tokio::time::timeout(
            OP_TIMEOUT,
            self.stream
                .get_last_raw_message_by_subject(&meta_subject(key)),
        )
        .await
        {
            Err(_) => bail!("deployment artifact metadata read timed out"),
            Ok(Ok(message)) => Ok(Some(
                serde_json::from_slice(&message.payload).map_err(|_| MalformedMeta)?,
            )),
            Ok(Err(e))
                if e.kind() == jetstream::stream::LastRawMessageErrorKind::NoMessageFound =>
            {
                Ok(None)
            }
            Ok(Err(e)) => Err(anyhow!("deployment artifact metadata read: {e}")),
        }
    }

    async fn chunk_count(&self, nuid: &str) -> Result<u64> {
        let subject = chunk_subject(nuid);
        let counts: Vec<(String, usize)> = timed("deployment artifact chunk count", async {
            self.stream
                .info_with_subjects(subject.clone())
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await?;
        Ok(counts
            .into_iter()
            .find(|(s, _)| *s == subject)
            .map_or(0, |(_, count)| count as u64))
    }

    async fn body(&self, key: &str, nuid: &str) -> Result<Body> {
        let store = self.js.get_object_store(BUCKET).await?;
        let object = timed("deployment artifact read", store.get(key)).await?;
        ensure!(object.info().nuid == nuid, "delivered metadata changed");
        Ok(Box::new(object))
    }

    async fn write_chunk(&self, nuid: &str, chunk: Vec<u8>) -> Result<()> {
        // A broker-side size rejection (discard-new) is the last defence
        // behind the ledger's bound and lands here too.
        let ack = timed(
            "deployment artifact chunk publish",
            self.js.publish(chunk_subject(nuid), chunk.into()),
        )
        .await?;
        timed(
            "deployment artifact chunk acknowledgement",
            ack.into_future(),
        )
        .await?;
        Ok(())
    }

    // Not the shared client: it keeps a request queued across a reconnect
    // and sends it later, possibly after the plan expired or was revoked, or
    // after a removal gave up and an approval committed. This one never
    // reconnects, so once an attempt returns, a request it has not written
    // is never sent. The caller drops it before releasing the write lock.
    type Link = async_nats::Client;

    async fn link(&self) -> Result<async_nats::Client> {
        timed("deployment artifact store connect", (self.connect)()).await
    }

    async fn publish(&self, link: &async_nats::Client, info: &ObjectInfo) -> Result<(), Cas> {
        use std::error::Error as _;

        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Expected-Last-Subject-Sequence", "0");
        let payload = serde_json::to_vec(info).map_err(|e| Cas::Unsent(e.into()))?;
        let js = jetstream::new(link.clone());
        let ack = tokio::time::timeout(
            OP_TIMEOUT,
            js.publish_with_headers(meta_subject(&info.name), headers, payload.into()),
        )
        .await
        .map_err(|_| Cas::Uncertain)?
        .map_err(|_| Cas::Uncertain)?;
        match tokio::time::timeout(OP_TIMEOUT, ack).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error))
                if error
                    .source()
                    .and_then(|s| s.downcast_ref::<jetstream::Error>())
                    .is_some_and(|e| e.error_code() == ErrorCode::STREAM_WRONG_LAST_SEQUENCE) =>
            {
                Err(Cas::Exists)
            }
            _ => Err(Cas::Uncertain),
        }
    }

    async fn last_seq(&self, subject: &str) -> Result<Option<u64>> {
        match tokio::time::timeout(
            OP_TIMEOUT,
            self.stream.get_last_raw_message_by_subject(subject),
        )
        .await
        {
            Err(_) => bail!("deployment artifact sequence read timed out"),
            Ok(Ok(message)) => Ok(Some(message.sequence)),
            Ok(Err(e))
                if e.kind() == jetstream::stream::LastRawMessageErrorKind::NoMessageFound =>
            {
                Ok(None)
            }
            Ok(Err(e)) => Err(anyhow!("deployment artifact sequence read: {e}")),
        }
    }

    async fn purge(&self, link: &async_nats::Client, subject: String, before: u64) -> Result<()> {
        let stream = jetstream::new(link.clone())
            .get_stream_no_info(STREAM)
            .await
            .context("deployment artifact store")?;
        timed(
            "deployment artifact purge",
            stream
                .purge()
                .filter(subject)
                .sequence(before)
                .into_future(),
        )
        .await?;
        Ok(())
    }

    async fn subjects(&self) -> Result<Vec<String>> {
        let subjects: Vec<(String, usize)> = timed("deployment artifact subject listing", async {
            self.stream
                .info_with_subjects(format!("$O.{BUCKET}.>"))
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await?;
        Ok(subjects.into_iter().map(|(subject, _)| subject).collect())
    }
}

impl Worker {
    pub(crate) async fn start(
        js: Context,
        connect: Connect,
        pool: SqlitePool,
        settings: Settings,
    ) -> Result<Self> {
        let stream = ensure_store(&js, settings).await?;
        Ok(Self::with_objects(
            Nats {
                js,
                stream,
                connect,
            },
            pool,
            settings,
        ))
    }
}

impl<O: Objects> Worker<O> {
    pub(crate) fn with_objects(objects: O, pool: SqlitePool, settings: Settings) -> Self {
        Self {
            objects,
            pool,
            settings,
            verified: Mutex::default(),
            lock_budget: LOCK_BUDGET,
            #[cfg(test)]
            hook: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_lock_budget(mut self, budget: Duration) -> Self {
        self.lock_budget = budget;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_hook(
        mut self,
        hook: impl Fn(Step, &str) -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.hook = Some(std::sync::Arc::new(hook));
        self
    }

    async fn step(&self, step: Step, key: &str) {
        #[cfg(test)]
        if let Some(hook) = &self.hook {
            hook(step, key).await;
        }
        #[cfg(not(test))]
        let _ = (step, key);
    }

    pub(crate) async fn run(self) {
        tracing::info!(
            max_bytes = self.settings.max_bytes,
            "deployment artifact delivery enabled"
        );
        loop {
            let delay = match self.reconcile(now).await {
                Ok(report) => {
                    for key in &report.copied {
                        tracing::info!(%key, "deployment artifact delivered");
                    }
                    for key in &report.removed {
                        tracing::info!(%key, "deployment artifact removed");
                    }
                    for (key, reason) in &report.refused {
                        tracing::error!(%key, %reason, "deployment artifact not delivered");
                    }
                    let current = now();
                    let until_expiry = next_approved_expiry(&self.pool, current).await.map(|at| {
                        Duration::from_secs(u64::try_from(at - current).unwrap_or(0) + 1)
                    });
                    // Refusals (a full store, an unresolved publication) are
                    // retried on the next periodic pass, not in a tight loop.
                    until_expiry.map_or(TICK, |d| d.min(TICK))
                }
                Err(error) => {
                    tracing::error!(error = %format!("{error:#}"), "deployment artifact reconcile failed");
                    RETRY
                }
            };
            tokio::select! {
                () = WAKE.notified() => {}
                () = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn rows(&self) -> Result<Vec<Row_>> {
        let rows = sqlx::query("SELECT object_key, state, nuid FROM deployment_artifacts")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| {
                let state = match r.get::<String, _>("state").as_str() {
                    "copying" => State::Copying,
                    "ready" => State::Ready,
                    "deleting" => State::Deleting,
                    other => bail!("unknown deployment artifact state {other}"),
                };
                Ok(Row_ {
                    key: r.get("object_key"),
                    state,
                    nuid: r.get("nuid"),
                })
            })
            .collect()
    }

    async fn forget(&self, row: &Row_) -> Result<()> {
        sqlx::query("DELETE FROM deployment_artifacts WHERE object_key = ? AND nuid = ?")
            .bind(&row.key)
            .bind(&row.nuid)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The delivered ObjectInfo. Only a failure to reach the store is an error.
    async fn meta(&self, key: &str) -> Result<Meta> {
        match self.objects.info(key).await {
            Ok(None) => Ok(Meta::Absent),
            Ok(Some(info)) => Ok(Meta::Valid(Box::new(info))),
            Err(error) if error.is::<MalformedMeta>() => Ok(Meta::Malformed),
            Err(error) => Err(error),
        }
    }

    /// Purge what `subject` holds now. The purge is fenced at the newest
    /// message present, so a request that reaches the broker late never
    /// removes a generation published after this call.
    async fn purge(&self, subject: String) -> Result<()> {
        let link = self.objects.link().await?;
        self.purge_on(&link, subject).await
    }

    async fn purge_on(&self, link: &O::Link, subject: String) -> Result<()> {
        match self.objects.last_seq(&subject).await? {
            Some(seq) => self.objects.purge(link, subject, seq + 1).await,
            None => Ok(()),
        }
    }

    async fn purge_meta(&self, key: &str) -> Result<()> {
        self.purge(meta_subject(key)).await
    }

    async fn purge_chunks(&self, nuid: &str) -> Result<()> {
        self.purge(chunk_subject(nuid)).await
    }

    /// One full pass. Crash recovery first, then orphans, then removal of
    /// copies nothing references, then copies the approved plans need.
    /// Per-key failures are reported and leave that key for the next pass;
    /// they never stop the other keys.
    pub(crate) async fn reconcile(&self, clock: impl Fn() -> i64) -> Result<Report> {
        let mut report = Report::default();
        let refuse = |report: &mut Report, key: &str, error: anyhow::Error| {
            report.refused.push((key.to_owned(), format!("{error:#}")));
        };
        for row in self.rows().await? {
            let recovered = match row.state {
                State::Deleting => self.finish_delete(&row).await,
                State::Copying => self.recover_copy(&row).await,
                State::Ready => Ok(()),
            };
            if let Err(error) = recovered {
                refuse(&mut report, &row.key, error);
            }
        }
        self.sweep_orphans(&mut report).await?;
        let desired = self.desired(clock()).await?;
        // Keys with a ledger row this pass leaves in place: never copied over.
        let mut kept = BTreeSet::new();
        for row in self.rows().await? {
            if !desired.contains_key(&row.key) {
                match self.remove(&row, &clock).await {
                    Ok(true) => report.removed.push(row.key.clone()),
                    Ok(false) => {}
                    Err(error) => refuse(&mut report, &row.key, error),
                }
                continue;
            }
            if row.state != State::Ready {
                // An unfinished recovery reported above; retried next pass.
                kept.insert(row.key.clone());
                continue;
            }
            match self.health(&row).await {
                Ok(Health::Intact) => {
                    kept.insert(row.key.clone());
                }
                Ok(Health::Damaged(reason)) => {
                    tracing::warn!(key = %row.key, %reason, "deployment artifact copy is damaged; replacing it");
                    if let Err(error) = self.discard(&row).await {
                        kept.insert(row.key.clone());
                        refuse(&mut report, &row.key, error);
                    }
                }
                Err(error) => {
                    // The store could not be read: keep the copy as it is.
                    kept.insert(row.key.clone());
                    refuse(&mut report, &row.key, error);
                }
            }
        }
        for (key, artifacts) in desired {
            if kept.contains(&key) {
                continue;
            }
            match self.copy(&key, &artifacts, &clock).await {
                Ok(true) => report.copied.push(key),
                Ok(false) => {}
                Err(reason) => report.refused.push((key, format!("{reason:#}"))),
            }
        }
        Ok(report)
    }

    async fn desired(&self, now: i64) -> Result<BTreeMap<String, Vec<PlanArtifact>>> {
        let mut conn = self.pool.acquire().await?;
        let mut desired: BTreeMap<String, Vec<PlanArtifact>> = BTreeMap::new();
        for (artifact, _) in approved_artifacts_on(&mut conn, ROLES, now)
            .await
            .map_err(plans_error)?
        {
            let key = artifact.identity.app_package_key()?;
            desired.entry(key).or_default().push(artifact);
        }
        Ok(desired)
    }

    /// Finish an interrupted removal: the ObjectInfo first, so no reader sees
    /// a complete object whose chunks are already gone, then the chunks.
    async fn finish_delete(&self, row: &Row_) -> Result<()> {
        self.purge_meta(&row.key).await?;
        self.step(Step::MetadataPurged, &row.key).await;
        self.purge_chunks(&row.nuid).await?;
        self.forget(row).await
    }

    /// An interrupted copy either published its ObjectInfo (adopt it) or did
    /// not (remove its chunks).
    async fn recover_copy(&self, row: &Row_) -> Result<()> {
        match self.meta(&row.key).await? {
            Meta::Valid(info) if info.nuid == row.nuid && delivered(&info, &row.key).is_ok() => {
                sqlx::query(
                    "UPDATE deployment_artifacts SET state = 'ready', updated_at = ? \
                     WHERE object_key = ? AND nuid = ? AND state = 'copying'",
                )
                .bind(now())
                .bind(&row.key)
                .bind(&row.nuid)
                .execute(&self.pool)
                .await?;
                Ok(())
            }
            Meta::Valid(_) => {
                // Unrecorded metadata under a recorded key is not ours to keep.
                // The chunks it names are not trusted either: they may belong
                // to another copy. The orphan sweep removes them only when no
                // ledger row records them.
                self.purge_meta(&row.key).await?;
                self.purge_chunks(&row.nuid).await?;
                self.forget(row).await
            }
            Meta::Malformed => {
                self.purge_meta(&row.key).await?;
                self.purge_chunks(&row.nuid).await?;
                self.forget(row).await
            }
            Meta::Absent => {
                self.purge_chunks(&row.nuid).await?;
                self.forget(row).await
            }
        }
    }

    /// Remove metadata and chunks the ledger does not record, whatever left
    /// them (a lost database, a manual write, a delayed publication).
    ///
    /// Listing the subjects is all-or-nothing; each purge is not. One
    /// subject that cannot be purged is reported and left for the next pass,
    /// and the others are still removed.
    async fn sweep_orphans(&self, report: &mut Report) -> Result<()> {
        let rows = self.rows().await?;
        let keys: BTreeSet<_> = rows.iter().map(|r| URL_SAFE.encode(&r.key)).collect();
        let nuids: BTreeSet<_> = rows.iter().map(|r| r.nuid.as_str()).collect();
        let meta = format!("$O.{BUCKET}.M.");
        let chunks = format!("$O.{BUCKET}.C.");
        for subject in self.objects.subjects().await? {
            let orphan = if let Some(key) = subject.strip_prefix(&meta) {
                !keys.contains(key)
            } else if let Some(nuid) = subject.strip_prefix(&chunks) {
                !nuids.contains(nuid)
            } else {
                true
            };
            if orphan {
                tracing::warn!(%subject, "removing unrecorded deployment artifact data");
                if let Err(error) = self.purge(subject.clone()).await {
                    report.refused.push((subject, format!("{error:#}")));
                }
            }
        }
        Ok(())
    }

    /// Whether the ready copy still matches the committed record with its
    /// chunks present; the chunk bytes are re-hashed once per process. Only
    /// what was read and found wrong is damage; a failed read is an error.
    async fn health(&self, row: &Row_) -> Result<Health> {
        let damaged = |reason: &str| Ok(Health::Damaged(reason.to_owned()));
        let info = match self.meta(&row.key).await? {
            Meta::Valid(info) => info,
            Meta::Absent => return damaged("delivered metadata is missing"),
            Meta::Malformed => return damaged("delivered metadata is malformed"),
        };
        if info.nuid != row.nuid {
            return damaged("delivered metadata names other chunks");
        }
        if let Err(error) = delivered(&info, &row.key) {
            return damaged(&error.to_string());
        }
        let Some(committed) = self.objects.committed_info(&row.key).await? else {
            return damaged("committed artifact is missing");
        };
        if info.metadata.get(RECORD) != committed.metadata.get(RECORD)
            || info.digest != committed.digest
            || info.size != committed.size
        {
            return damaged("delivered record differs from the committed publication");
        }
        // Counted on every pass, so losing any one chunk is found without
        // re-hashing the bytes.
        match self.objects.chunk_count(&row.nuid).await? {
            0 => return damaged("delivered chunks are missing"),
            n if n != info.chunks as u64 => {
                return damaged(&format!(
                    "delivered chunks are incomplete ({n} of {})",
                    info.chunks
                ));
            }
            _ => {}
        }
        let id = (row.key.clone(), row.nuid.clone());
        if self.verified.lock().expect("verified set").contains(&id) {
            return Ok(Health::Intact);
        }
        let mut object = self.objects.body(&row.key, &row.nuid).await?;
        let (size, digest, _) = match hash_body(&mut object, |_| async { Ok(()) }).await {
            Ok(read) => read,
            // async-nats checks the object digest as it reads.
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::InvalidData) =>
            {
                return damaged(&format!("{error:#}"));
            }
            Err(error) => return Err(error),
        };
        if size != info.size as u64 || Some(digest.to_object_store_digest()) != info.digest {
            return damaged("delivered bytes differ from the committed digest");
        }
        self.verified.lock().expect("verified set").insert(id);
        Ok(Health::Intact)
    }

    async fn discard(&self, row: &Row_) -> Result<()> {
        sqlx::query(
            "UPDATE deployment_artifacts SET state = 'deleting', updated_at = ? \
             WHERE object_key = ? AND nuid = ?",
        )
        .bind(now())
        .bind(&row.key)
        .bind(&row.nuid)
        .execute(&self.pool)
        .await?;
        self.finish_delete(row).await
    }

    /// Remove a copy unless an approved plan references it now. The re-check,
    /// both purges and the ledger deletion share one write transaction, so
    /// an approval commits either before the re-check (the copy stays) or
    /// after the removal (the next pass copies again), never in between.
    /// Interrupted, the transaction rolls back and the next pass repeats the
    /// removal, or rebuilds the copy if a plan wants it by then.
    async fn remove(&self, row: &Row_, clock: &impl Fn() -> i64) -> Result<bool> {
        let link = self.objects.link().await?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let deadline = tokio::time::Instant::now() + self.lock_budget;
        let referenced = approved_artifacts_on(&mut tx, ROLES, clock())
            .await
            .map_err(plans_error)?
            .iter()
            .any(|(a, _)| a.identity.app_package_key().ok().as_deref() == Some(row.key.as_str()));
        if referenced {
            return Ok(false);
        }
        self.step(Step::MarkedDeleting, &row.key).await;
        // The ObjectInfo first, so no reader sees a complete object whose
        // chunks are already gone. A purge cut off by the lock budget is a
        // failed purge that may still reach the broker.
        let purged = tokio::time::timeout_at(deadline, async {
            self.purge_on(&link, meta_subject(&row.key)).await?;
            self.step(Step::MetadataPurged, &row.key).await;
            self.purge_on(&link, chunk_subject(&row.nuid)).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "deployment artifact removal exceeded its lock budget"
            ))
        });
        drop(link);
        if let Err(error) = purged {
            // A purge that failed may still reach the broker. The copy can no
            // longer be trusted to stay, so record it as being deleted before
            // releasing the lock: an approval that commits next gets a fresh
            // copy from the next pass, never a `ready` row whose data a late
            // purge removes. Purges are fenced, so a late one cannot touch
            // that fresh copy.
            sqlx::query(
                "UPDATE deployment_artifacts SET state = 'deleting', updated_at = ? \
                 WHERE object_key = ? AND nuid = ?",
            )
            .bind(clock())
            .bind(&row.key)
            .bind(&row.nuid)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Err(error);
        }
        sqlx::query("DELETE FROM deployment_artifacts WHERE object_key = ? AND nuid = ?")
            .bind(&row.key)
            .bind(&row.nuid)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Copy one committed artifact. `Ok(false)` when every plan that wanted it
    /// went away during the copy.
    async fn copy(
        &self,
        key: &str,
        artifacts: &[PlanArtifact],
        clock: &impl Fn() -> i64,
    ) -> Result<bool> {
        let committed = self.admitted(key, artifacts).await?;
        // `artifacts` comes from the start of the pass; earlier keys may have
        // taken long enough for the last plan to go. Nothing is written to
        // the Agent-readable store for an artifact no plan binds now.
        if !self.still_bound(&committed, clock()).await? {
            return Ok(false);
        }
        let nuid = uuid::Uuid::new_v4().simple().to_string();
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            RECORD.to_owned(),
            committed
                .metadata
                .get(RECORD)
                .cloned()
                .context("committed record")?,
        );
        // Exactly what will be published, so its size counts too.
        let info = ObjectInfo {
            name: key.to_owned(),
            description: None,
            metadata,
            headers: None,
            options: Some(ObjectOptions {
                max_chunk_size: Some(CHUNK_SIZE),
                link: None,
            }),
            bucket: BUCKET.to_owned(),
            nuid: nuid.clone(),
            size: committed.size,
            chunks: (committed.size as u64).div_ceil(CHUNK_SIZE as u64) as usize,
            modified: None,
            digest: committed.digest.clone(),
            deleted: false,
        };
        // `size_bytes` holds each copy's footprint in the store, which the
        // stream's `max_bytes` bounds as well.
        let need = footprint(&info)?;
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM deployment_artifacts WHERE object_key != ?",
        )
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        let used = u64::try_from(used)?;
        if used.saturating_add(need) > self.settings.max_bytes {
            bail!(
                "deployment artifact store full (need {need} bytes, {used} of {} in use); \
                 nothing an approved plan needs is evicted",
                self.settings.max_bytes
            );
        }
        let row = Row_ {
            key: key.to_owned(),
            state: State::Copying,
            nuid: nuid.clone(),
        };
        sqlx::query(
            "INSERT INTO deployment_artifacts (object_key, state, nuid, size_bytes, updated_at) \
             VALUES (?, 'copying', ?, ?, ?)",
        )
        .bind(key)
        .bind(&nuid)
        .bind(i64::try_from(need)?)
        .bind(clock())
        .execute(&self.pool)
        .await?;
        self.step(Step::Recorded, key).await;
        let written = match self.write_chunks(&committed, &nuid, clock).await {
            Ok(chunks) => chunks,
            Err(error) => {
                self.purge_chunks(&nuid).await?;
                self.forget(&row).await?;
                if error.is::<Withdrawn>() {
                    return Ok(false);
                }
                return Err(error);
            }
        };
        if written != info.chunks {
            self.purge_chunks(&nuid).await?;
            self.forget(&row).await?;
            bail!("committed artifact was not read in whole chunks");
        }
        self.step(Step::ChunksWritten, key).await;
        let link = match self.objects.link().await {
            Ok(link) => link,
            Err(error) => {
                self.purge_chunks(&nuid).await?;
                self.forget(&row).await?;
                return Err(error.context("deployment artifact publication not sent"));
            }
        };
        let again = self.admitted(key, artifacts).await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let deadline = tokio::time::Instant::now() + self.lock_budget;
        // The latest expiry among the plans that still bind these bytes. A
        // plan that would lapse before the publication can be acknowledged
        // does not count: the write lock orders revocations, not time.
        let checked_at = clock();
        let valid_until = match &again {
            Ok(info)
                if info.nuid == committed.nuid
                    && info.metadata.get(RECORD) == committed.metadata.get(RECORD) =>
            {
                approved_artifacts_on(&mut tx, ROLES, checked_at)
                    .await
                    .map_err(plans_error)?
                    .iter()
                    .filter(|(a, _)| admit_plan_artifact(a, Some(info)).is_ok())
                    .map(|(_, expires_at)| *expires_at)
                    .max()
                    .filter(|expires_at| *expires_at > checked_at + PUBLISH_MARGIN_SECS)
            }
            _ => None,
        };
        self.step(Step::Rechecked, key).await;
        // Read the clock again immediately before publishing: re-reading the
        // plans and admitting the signed record take time, and the SQLite
        // lock orders revocations but not expiry nor the Agents' direct GETs.
        // The margin covers the bounded publication wait itself.
        let valid_until = valid_until.filter(|until| *until > clock() + PUBLISH_MARGIN_SECS);
        let Some(valid_until) = valid_until else {
            drop(link);
            drop(tx);
            self.purge_chunks(&nuid).await?;
            self.forget(&row).await?;
            return Ok(false);
        };
        // Cut off by the lock budget, the outcome is unknown.
        let published = tokio::time::timeout_at(deadline, self.objects.publish(&link, &info))
            .await
            .unwrap_or(Err(Cas::Uncertain));
        match published {
            Ok(()) if clock() >= valid_until => {
                // Only a clock that jumped by more than the margin during the
                // bounded publication lands here: withdraw it before any
                // revocation or approval can commit. If a purge fails or runs
                // out of the lock budget, the row stays `copying` and the
                // next pass adopts and removes it.
                let withdrawn = tokio::time::timeout_at(deadline, async {
                    self.purge_on(&link, meta_subject(key)).await?;
                    self.purge_on(&link, chunk_subject(&nuid)).await
                })
                .await;
                drop(link);
                withdrawn.map_err(|_| {
                    anyhow!("deployment artifact withdrawal exceeded its lock budget")
                })??;
                drop(tx);
                self.forget(&row).await?;
                Ok(false)
            }
            Ok(()) => {
                drop(link);
                sqlx::query(
                    "UPDATE deployment_artifacts SET state = 'ready', updated_at = ? \
                     WHERE object_key = ? AND nuid = ?",
                )
                .bind(clock())
                .bind(key)
                .bind(&nuid)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                // The chunks were hashed as they were written.
                self.verified
                    .lock()
                    .expect("verified set")
                    .insert((key.to_owned(), nuid));
                self.step(Step::Published, key).await;
                Ok(true)
            }
            Err(Cas::Exists) => {
                drop(link);
                drop(tx);
                // The key was occupied by data the ledger did not record.
                // Remove it and this attempt; the next pass copies again.
                self.purge_meta(key).await?;
                self.purge_chunks(&nuid).await?;
                self.forget(&row).await?;
                bail!("deployment artifact key was occupied by unrecorded metadata; removed")
            }
            // The row stays `copying`: the next pass adopts or removes it.
            Err(Cas::Uncertain) => {
                drop(link);
                bail!("deployment artifact publication outcome unknown")
            }
            Err(Cas::Unsent(error)) => {
                drop(link);
                drop(tx);
                self.purge_chunks(&nuid).await?;
                self.forget(&row).await?;
                Err(error.context("deployment artifact publication not sent"))
            }
        }
    }

    /// The committed ObjectInfo, when at least one of the plans' artifacts is
    /// admissible against it.
    async fn admitted(&self, key: &str, artifacts: &[PlanArtifact]) -> Result<ObjectInfo> {
        let committed = self.objects.committed_info(key).await?;
        let mut refusal = None;
        for artifact in artifacts {
            match admit_plan_artifact(artifact, committed.as_ref()) {
                Ok(_) => return Ok(committed.expect("admitted publication")),
                Err(e) => refusal = Some(e),
            }
        }
        Err(anyhow!(
            "approved plan artifact is not admissible: {}",
            refusal.map_or_else(|| "no plan".to_owned(), |e| e.to_string())
        ))
    }

    /// Whether an approved, unexpired plan still binds `committed`.
    async fn still_bound(&self, committed: &ObjectInfo, now: i64) -> Result<bool> {
        let mut conn = self.pool.acquire().await?;
        bound_on(&mut conn, committed, now).await
    }

    /// Write the committed bytes as chunks of `nuid`, failing with
    /// [`Withdrawn`] when a re-check finds no plan binding them. The first
    /// chunk is written under the write lock that re-checked the plans, so
    /// a revocation that commits before the copy starts gets nothing
    /// written; one that commits later is caught by the periodic re-check
    /// or, at the latest, before the publication.
    async fn write_chunks(
        &self,
        committed: &ObjectInfo,
        nuid: &str,
        clock: &impl Fn() -> i64,
    ) -> Result<usize> {
        let mut object = self
            .objects
            .committed_body(&committed.name, &committed.nuid)
            .await?;
        let mut written = 0usize;
        let (size, digest, chunks) = hash_body(&mut object, |chunk| {
            written += 1;
            let first = written == 1;
            let recheck = written.is_multiple_of(RECHECK_CHUNKS);
            async move {
                if first {
                    let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
                    let deadline = tokio::time::Instant::now() + self.lock_budget;
                    if !bound_on(&mut tx, committed, clock()).await? {
                        return Err(Withdrawn.into());
                    }
                    // The transaction only orders this write against
                    // revocations; it changes nothing and rolls back.
                    return tokio::time::timeout_at(
                        deadline,
                        self.objects.write_chunk(nuid, chunk),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(anyhow!(
                            "first deployment artifact chunk write exceeded its lock budget"
                        ))
                    });
                }
                self.objects.write_chunk(nuid, chunk).await?;
                if recheck && !self.still_bound(committed, clock()).await? {
                    return Err(Withdrawn.into());
                }
                Ok(())
            }
        })
        .await?;
        ensure!(
            size == committed.size as u64
                && Some(digest.to_object_store_digest()) == committed.digest,
            "committed artifact bytes do not match their digest"
        );
        Ok(chunks)
    }
}

/// Whether an approved, unexpired plan binds `committed`, read on `conn`.
async fn bound_on(
    conn: &mut sqlx::SqliteConnection,
    committed: &ObjectInfo,
    now: i64,
) -> Result<bool> {
    Ok(approved_artifacts_on(conn, ROLES, now)
        .await
        .map_err(plans_error)?
        .iter()
        .any(|(a, _)| admit_plan_artifact(a, Some(committed)).is_ok()))
}

/// Stream `reader` in `CHUNK_SIZE` pieces through `each`, hashing as it
/// goes. Every read is bounded so a missing chunk cannot stall forever.
async fn hash_body<F, Fut>(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    mut each: F,
) -> Result<(u64, ArtifactSha256, usize)>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut hash = Sha256::new();
    let (mut size, mut chunks) = (0u64, 0usize);
    loop {
        let mut buf = vec![0; CHUNK_SIZE];
        let mut filled = 0;
        while filled < CHUNK_SIZE {
            let n = tokio::time::timeout(Duration::from_secs(30), reader.read(&mut buf[filled..]))
                .await
                .map_err(|_| ReadTimeout)??;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        buf.truncate(filled);
        hash.update(&buf);
        size += filled as u64;
        chunks += 1;
        each(buf).await?;
    }
    Ok((
        size,
        ArtifactSha256::from_bytes(hash.finalize().into()),
        chunks,
    ))
}

#[cfg(test)]
mod tests;
