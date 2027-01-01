//! Opt-in publisher trust delivery. The local clock checkpoint is independent
//! of broker availability; only reconciliation needs a connected client.
//! Unix and Windows share this worker; only the publication store differs.

mod broker;
#[cfg(all(test, windows))]
mod windows;

use std::{
    future::{pending, ready},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use async_nats::{Client, Event};
use kanade_shared::{
    config::{BackendConfig, load_backend_config},
    default_paths,
    nats_client::{NatsRole, connect_role_user_once},
    publisher_trust::{
        PublisherTrustStore, SystemClock, TrustError, TrustPublicationSnapshot, TrustRoot,
        WallClock,
    },
};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use kanade_shared::nats_client::{NatsCredentials, connect_role_user_once_for_test};
#[cfg(test)]
use tokio::sync::watch;

const NETWORK_BUDGET: Duration = Duration::from_secs(5);

pub(crate) struct Worker {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Worker {
    pub(crate) fn stop(self) -> JoinHandle<()> {
        self.stop.cancel();
        self.task
    }
}

pub(crate) fn start(cfg: &BackendConfig, artifact_dir: Option<&Path>) -> Option<Worker> {
    let settings = match &cfg.publisher_trust_mirror {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(%error, "publisher trust mirror disabled");
            return None;
        }
    };
    if !settings.enabled {
        return None;
    }
    let Some(dir) = settings.store_dir.clone() else {
        tracing::warn!("publisher trust mirror requires publisher_trust_mirror.store_dir");
        return None;
    };
    let source = Source::new(
        dir,
        artifact_dir.map(Path::to_path_buf),
        Arc::new(SystemClock::new()),
    );
    let stop = source.stop.clone();
    let url = cfg.nats.url.clone();
    let task = tokio::spawn(async move {
        run(
            source,
            || connect(&url),
            || Duration::from_secs(rand::random_range(25..=35)),
        )
        .await;
    });
    Some(Worker { stop, task })
}

#[cfg(test)]
pub(crate) fn start_offline_for_test(
    dir: PathBuf,
    artifact_dir: PathBuf,
    clock: Arc<dyn WallClock>,
    url: String,
    credentials: NatsCredentials,
) -> (Worker, watch::Receiver<()>) {
    let source = Source::new(dir, Some(artifact_dir), clock);
    let stop = source.stop.clone();
    let (checkpoint, checkpoints) = watch::channel(());
    let task = tokio::spawn(async move {
        run(
            source,
            || {
                let url = url.clone();
                let credentials = credentials.clone();
                async move {
                    let disconnected = CancellationToken::new();
                    let client = connect_role_user_once_for_test(
                        NatsRole::Backend,
                        &url,
                        credentials,
                        disconnect_callback(disconnected.clone()),
                    )
                    .await?;
                    Ok((client, disconnected))
                }
            },
            || {
                checkpoint.send_replace(());
                Duration::from_millis(20)
            },
        )
        .await;
    });
    (Worker { stop, task }, checkpoints)
}

#[cfg(all(test, unix))]
pub(crate) async fn create_stream_for_test(
    client: &Client,
) -> async_nats::jetstream::stream::Stream {
    broker::tests::stream(client).await
}

#[cfg(all(test, unix))]
pub(crate) async fn reconcile_for_test(
    client: &Client,
    dir: PathBuf,
    artifact_dir: PathBuf,
    clock: Arc<dyn WallClock>,
) -> Result<()> {
    let source = Source::new(dir, Some(artifact_dir), clock);
    reconcile(
        client,
        &CancellationToken::new(),
        false,
        &mut broker::StreamEpoch::default(),
        &source,
    )
    .await
    .map(|_| ())
}

pub(crate) fn initialize(config: Option<&Path>) -> Result<()> {
    let path = default_paths::find_config(config, "KANADE_BACKEND_CONFIG", "backend.toml")?;
    let cfg = load_backend_config(&path)?;
    let settings = cfg.publisher_trust_mirror?;
    anyhow::ensure!(settings.enabled, "publisher trust delivery is disabled");
    let dir = settings
        .store_dir
        .context("missing publisher_trust_mirror.store_dir")?;
    // Before any broker connection or store I/O: protected Windows storage
    // needs an elevated token to lock the store and flush its volume.
    #[cfg(windows)]
    anyhow::ensure!(
        kanade_shared::publisher_trust::windows_process_is_elevated()?,
        "publisher-trust-init must run from an elevated administrator prompt on Windows"
    );
    let source = Source::new(
        dir,
        crate::api::app_artifacts::publisher_trust_dir(),
        Arc::new(SystemClock::new()),
    );
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async {
        source.snapshot().await.context("publisher trust source is not ready")?;
        let result = tokio::time::timeout(NETWORK_BUDGET, async {
            let (client, disconnected) = connect(&cfg.nats.url).await?;
            let mut epoch = broker::StreamEpoch::default();
            reconcile(&client, &disconnected, true, &mut epoch, &source).await
        }).await;
        source.finish_local_io().await;
        let seen = result.context("publisher trust initialization timed out; outcome not confirmed")??;
        let state = seen.snapshot;
        println!(
            "Verified current: revision={} root={} trust_set={} sequence={} digest={} not_after={}",
            seen.revision, state.root_key_id.as_str(), state.trust_set_id, state.sequence, state.digest, state.not_after
        );
        Ok(())
    })
}

type Snapshot = (TrustPublicationSnapshot, TrustRoot);

struct Source {
    dir: PathBuf,
    artifact_dir: Option<PathBuf>,
    clock: Arc<dyn WallClock>,
    store: Arc<Mutex<Option<PublisherTrustStore>>>,
    stop: CancellationToken,
    in_flight: tokio::sync::Mutex<Option<JoinHandle<Result<Snapshot>>>>,
}

impl Source {
    fn new(dir: PathBuf, artifact_dir: Option<PathBuf>, clock: Arc<dyn WallClock>) -> Self {
        Self {
            dir,
            artifact_dir,
            clock,
            store: Arc::default(),
            stop: CancellationToken::new(),
            in_flight: tokio::sync::Mutex::default(),
        }
    }

    async fn snapshot(&self) -> Result<Snapshot> {
        let mut in_flight = self.in_flight.lock().await;
        // A cancelled reconcile may have left a snapshot running. Join it,
        // but never reuse it as the snapshot for a later CAS.
        if let Some(old) = in_flight.as_mut() {
            let _ = old.await;
            in_flight.take();
        }
        anyhow::ensure!(!self.stop.is_cancelled(), "publisher trust mirror stopped");
        let (dir, artifact_dir, clock, store, stop) = (
            self.dir.clone(),
            self.artifact_dir.clone(),
            self.clock.clone(),
            self.store.clone(),
            self.stop.clone(),
        );
        let task = in_flight.insert(tokio::task::spawn_blocking(move || {
            anyhow::ensure!(!stop.is_cancelled(), "publisher trust mirror stopped");
            let mut store = store.lock().expect("publisher trust store mutex");
            if store.is_none() {
                #[cfg(unix)]
                let opened = PublisherTrustStore::open_for_publication(dir, artifact_dir, clock);
                // A stop abandons a writer-lock wait and any checkpoint
                // that has not reached rename.
                #[cfg(windows)]
                let opened = PublisherTrustStore::open_windows_publication(
                    dir,
                    artifact_dir,
                    clock,
                    Arc::new(move || stop.is_cancelled()),
                );
                *store = Some(opened?);
            }
            // Parse errors can contain raw input. Only expose fixed categories.
            store
                .as_ref()
                .expect("opened store")
                .publication_snapshot_with_pin()
                .map_err(|error| {
                    #[cfg(windows)]
                    if let Some(stage) = kanade_shared::publisher_trust::windows_stop_stage(&error)
                    {
                        return anyhow::Error::new(StoppedLocalIo(stage));
                    }
                    anyhow::anyhow!(
                        "publisher trust snapshot: {}",
                        match error {
                            TrustError::NoRoot => "missing local pin",
                            TrustError::NoState => "missing local baseline",
                            TrustError::Expired => "local state expired",
                            TrustError::ClockUncertain(_) => "local clock uncertain",
                            TrustError::NotYetValid(_) => "local state not yet valid",
                            TrustError::Storage(_) => "local storage verification or sync failed",
                            _ => "local store invalid or separation no longer verified",
                        }
                    )
                })
        }));
        let result = task.await;
        in_flight.take();
        result.context("publisher trust snapshot task failed")?
    }

    async fn finish_local_io(&self) {
        let Some(task) = self.in_flight.lock().await.take() else {
            return;
        };
        match task.await {
            Err(error) => tracing::error!(%error, "publisher trust snapshot task failed"),
            // Windows: the stop hook interrupted this snapshot's lock wait,
            // or refused to start or continue its commit or volume flush.
            #[cfg(windows)]
            Ok(Err(error)) => {
                if let Some(StoppedLocalIo(stage)) = error.downcast_ref() {
                    tracing::info!(
                        result = "stopped",
                        stage = *stage,
                        "publisher trust mirror local I/O stopped"
                    );
                }
            }
            Ok(_) => {}
        }
    }
}

/// A snapshot ended by the Windows stop hook, with the interrupted stage.
#[cfg(windows)]
#[derive(Debug)]
struct StoppedLocalIo(&'static str);

#[cfg(windows)]
impl std::fmt::Display for StoppedLocalIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "publisher trust snapshot stopped during {}", self.0)
    }
}

#[cfg(windows)]
impl std::error::Error for StoppedLocalIo {}

fn disconnect_callback(notice: CancellationToken) -> impl Fn(Event) -> std::future::Ready<()> {
    move |event| {
        if matches!(event, Event::Disconnected | Event::Closed) {
            notice.cancel();
        }
        ready(())
    }
}

async fn connect(url: &str) -> Result<(Client, CancellationToken)> {
    let disconnected = CancellationToken::new();
    let client = connect_role_user_once(
        NatsRole::Backend,
        url,
        disconnect_callback(disconnected.clone()),
    )
    .await?;
    Ok((client, disconnected))
}

async fn reconcile(
    client: &Client,
    disconnected: &CancellationToken,
    initialize: bool,
    stream_epoch: &mut broker::StreamEpoch,
    source: &Source,
) -> Result<broker::Observation> {
    tokio::select! {
        biased;
        _ = disconnected.cancelled() => anyhow::bail!("publisher trust broker disconnected"),
        result = broker::reconcile(client, initialize, stream_epoch, || source.snapshot()) => result,
    }
}

async fn wait_disconnected(connection: Option<&(Client, CancellationToken)>) {
    match connection {
        Some((_, disconnected)) => disconnected.cancelled().await,
        None => pending().await,
    }
}

async fn run<Fut>(source: Source, connect: impl Fn() -> Fut, cadence: impl Fn() -> Duration)
where
    Fut: Future<Output = Result<(Client, CancellationToken)>>,
{
    let mut connection = None;
    let mut stream_epoch = broker::StreamEpoch::default();
    let mut local_at = Instant::now();
    let mut network_at = local_at;
    let mut local_ready = false;
    let mut backoff = 1;
    loop {
        tokio::select! {
            biased;
            _ = source.stop.cancelled() => break,
            _ = tokio::time::sleep_until(local_at) => {
                let result = tokio::select! {
                    biased;
                    _ = source.stop.cancelled() => break,
                    result = source.snapshot() => result,
                };
                if let Err(error) = &result {
                    tracing::warn!(error = %format_args!("{error:#}"), "publisher trust source unavailable");
                } else if !local_ready {
                    network_at = Instant::now();
                }
                local_ready = result.is_ok();
                local_at = Instant::now() + cadence();
            }
            _ = wait_disconnected(connection.as_ref()) => {
                connection = None;
                network_at = Instant::now();
            }
            _ = tokio::time::sleep_until(network_at), if local_ready => {
                let result = tokio::select! {
                    biased;
                    _ = source.stop.cancelled() => break,
                    result = tokio::time::timeout(NETWORK_BUDGET, async {
                        if connection.is_none() {
                            connection = Some(connect().await?);
                        }
                        let (client, disconnected) = connection.as_ref().expect("connected");
                        reconcile(client, disconnected, false, &mut stream_epoch, &source).await
                    }) => result,
                };
                match result {
                    Ok(Ok(seen)) => {
                        let state = seen.snapshot;
                        let near_expiry = state.not_after.saturating_sub(source.clock.unix_now()) < 86_400;
                        tracing::info!(
                            revision = seen.revision, root = state.root_key_id.as_str(),
                            trust_set = %state.trust_set_id, sequence = state.sequence,
                            digest = %state.digest, not_after = state.not_after, near_expiry,
                            "publisher trust broker current verified"
                        );
                        backoff = 1;
                        network_at = Instant::now() + cadence();
                    }
                    failure => {
                        match failure {
                            Ok(Err(error)) => tracing::warn!(error = %format_args!("{error:#}"), "publisher trust reconciliation not confirmed"),
                            Err(_) => {
                                connection = None;
                                tracing::warn!("publisher trust reconciliation timed out; outcome not confirmed");
                            }
                            Ok(Ok(_)) => unreachable!(),
                        }
                        if connection.as_ref().is_some_and(|(_, notice)| notice.is_cancelled()) {
                            connection = None;
                        }
                        network_at = Instant::now() + Duration::from_millis(rand::random_range(backoff * 500..=backoff * 1000));
                        backoff = (backoff * 2).min(60);
                    }
                }
            }
        }
    }
    drop(connection);
    source.finish_local_io().await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use kanade_shared::{
        package_manifest::PublisherSigningKey,
        publisher_trust::{TrustStateClaims, hold_trust_store_lock_for_test, sign_trust_state},
    };

    #[tokio::test]
    async fn contended_store_does_not_delay_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap().join("delivery");
        let clock = Arc::new(SystemClock::new());
        let admin = PublisherTrustStore::open(&dir, clock.clone());
        let key = PublisherSigningKey::from_seed([7; 32]);
        admin
            .provision_root(&TrustRoot::from_signing_key(&key).to_root_json())
            .unwrap();
        let now = clock.unix_now();
        let claims =
            TrustStateClaims::new("test".into(), 1, now, now + 60, vec![], vec![]).unwrap();
        admin.apply(&sign_trust_state(&claims, &key)).unwrap();

        let lock = hold_trust_store_lock_for_test(&dir).unwrap();
        let source = Source::new(dir, None, clock);
        let stop = source.stop.clone();
        let attempted = Arc::new(tokio::sync::Notify::new());
        let notice = attempted.clone();
        let task = tokio::spawn(run(
            source,
            || connect("invalid"),
            move || {
                notice.notify_one();
                Duration::from_secs(30)
            },
        ));
        let mut resources = crate::shutdown::BackendResources::default();
        resources.publisher_trust_mirror = Some(Worker { stop, task });
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            attempted.notified().await;
            resources.close().await;
        })
        .await;
        drop(lock);
        outcome.expect("snapshot and Backend shutdown must finish while the CLI holds the lock");
    }
}
