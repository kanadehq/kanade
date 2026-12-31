//! Read-only broker delivery into an independently provisioned local trust store.

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_nats::Client;
use kanade_shared::{
    nats_client::{NatsRole, connect_role_user_once},
    publisher_trust::{ApplyOutcome, PublisherTrustStore, SynchronizationCommit, TrustError},
    publisher_trust_broker::{StreamEpoch, read_current},
};
use tokio::{sync::watch, task::JoinHandle};

use crate::staleness::Tracker;

const NETWORK_BUDGET: Duration = Duration::from_secs(5);

pub(crate) struct Worker {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Worker {
    pub(crate) async fn shutdown(self) {
        self.stop.send_replace(true);
        if self.task.await.is_err() {
            tracing::error!(result = "worker_failed", "publisher trust sync stopped");
        }
    }
}

pub(crate) fn spawn(url: String, dir: PathBuf, tracker: Tracker) -> Worker {
    let (stop, rx) = watch::channel(false);
    let reconnect = tracker.connection_generation();
    let task = tokio::spawn(async move {
        let store = match open_store(dir, &rx) {
            Ok(store) => Arc::new(store),
            Err(err) => {
                tracing::warn!(result = reason(err), "publisher trust sync");
                return;
            }
        };
        run(store, reconnect, rx, || {
            connect_role_user_once(NatsRole::Agent, &url, |_| std::future::ready(()))
        })
        .await;
    });
    Worker { stop, task }
}

#[cfg(not(windows))]
fn open_store(
    dir: PathBuf,
    _stop: &watch::Receiver<bool>,
) -> Result<PublisherTrustStore, TrustError> {
    Ok(PublisherTrustStore::open_system(dir))
}

/// Opens the protected NTFS delivery store; nothing is created or read here.
/// A stop (or a dropped worker) abandons a writer-lock wait and any commit
/// that has not reached rename.
#[cfg(windows)]
fn open_store(
    dir: PathBuf,
    stop: &watch::Receiver<bool>,
) -> Result<PublisherTrustStore, TrustError> {
    let stop = stop.clone();
    PublisherTrustStore::open_windows_delivery_with_stop(
        dir,
        Arc::new(kanade_shared::publisher_trust::SystemClock::new()),
        Arc::new(move || stopped(&stop)),
    )
}

fn stopped(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow() || stop.has_changed().is_err()
}

fn reason(err: TrustError) -> &'static str {
    match err {
        TrustError::NoRoot => "no_pin",
        TrustError::NoState => "no_baseline",
        TrustError::Broken(_) => "invalid_store",
        TrustError::Storage(_) => "storage_unconfirmed",
        TrustError::Rollback(_) => "rollback",
        TrustError::Conflict(_) => "conflict",
        TrustError::RootMismatch => "root_mismatch",
        TrustError::SignatureInvalid => "invalid_signature",
        TrustError::ClockUncertain(_) => "clock_uncertain",
        TrustError::Expired => "expired",
        TrustError::NotYetValid(_) => "not_yet_valid",
        _ => "invalid_state",
    }
}

// Do not cancel a blocking task once submitted. Even if a stop arrives during
// fsync/rename, shutdown joins this cycle before relinquishing the store. On
// Windows the store itself abandons a writer-lock wait, or a commit before
// rename, once stopped; that outcome is reported as `stopped`.
async fn local<T: Send + 'static>(
    store: &Arc<PublisherTrustStore>,
    stop: &watch::Receiver<bool>,
    f: impl FnOnce(&PublisherTrustStore) -> Result<T, TrustError> + Send + 'static,
) -> Result<T, &'static str> {
    let store = Arc::clone(store);
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || {
        if stopped(&stop) {
            return Err("stopped");
        }
        f(&store).map_err(|err| {
            #[cfg(windows)]
            if stopped(&stop) {
                return "stopped";
            }
            reason(err)
        })
    })
    .await
    .map_err(|_| "local_task_failed")?
}

#[derive(Default)]
struct Session {
    client: Option<Client>,
    epoch: StreamEpoch,
}

async fn cycle<Fut: Future<Output = anyhow::Result<Client>>>(
    store: &Arc<PublisherTrustStore>,
    stop: &mut watch::Receiver<bool>,
    session: &mut Session,
    connect: &impl Fn() -> Fut,
) -> Result<SynchronizationCommit, &'static str> {
    if let Err(reason) = local(store, stop, PublisherTrustStore::synchronization_ready).await {
        session.client = None;
        return Err(reason);
    }
    if stopped(stop) {
        return Err("stopped");
    }
    let current = tokio::select! {
        biased;
        _ = stop.changed() => return Err("stopped"),
        result = tokio::time::timeout(NETWORK_BUDGET, async {
            if !session.client.as_ref().is_some_and(|c| c.connection_state() == async_nats::connection::State::Connected) {
                session.client = Some(connect().await.map_err(|_| "role_connection_failed")?);
            }
            let client = session.client.as_ref().expect("connected role client");
            read_current(client, &mut session.epoch).await.map_err(|_| "broker_read_rejected")?.1.ok_or("no_current")
        }) => result.unwrap_or(Err("network_timeout")),
    };
    let current = current.inspect_err(|_| session.client = None)?;
    let revision = current.revision;
    tracing::info!(revision, result = "fetched", "publisher trust sync");
    let commit = local(store, stop, move |s| {
        s.apply_synchronized(current.payload())
    })
    .await?;
    // Cumulative for this store; absent from the line on Unix.
    #[cfg(windows)]
    let volume_flushes = store.delivery_volume_flushes();
    #[cfg(not(windows))]
    let volume_flushes = tracing::field::Empty;
    tracing::info!(
        revision,
        result = match commit.outcome {
            ApplyOutcome::Advanced => "durable_advanced",
            ApplyOutcome::Unchanged => "durable_unchanged",
        },
        root = commit.root_key_id.as_str(), trust_set = %commit.trust_set_id,
        sequence = commit.sequence, digest = %commit.digest, not_after = commit.not_after,
        volume_flushes, "publisher trust sync"
    );
    Ok(commit)
}

trait SyncCycle {
    fn sync(
        &mut self,
        stop: &mut watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(), &'static str>> + Send;
}

struct RoleSync<Connect> {
    store: Arc<PublisherTrustStore>,
    session: Session,
    connect: Connect,
}

impl<Connect, Fut> SyncCycle for RoleSync<Connect>
where
    Connect: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = anyhow::Result<Client>> + Send,
{
    async fn sync(&mut self, stop: &mut watch::Receiver<bool>) -> Result<(), &'static str> {
        cycle(&self.store, stop, &mut self.session, &self.connect)
            .await
            .map(|_| ())
    }
}

async fn run<Fut: Future<Output = anyhow::Result<Client>> + Send>(
    store: Arc<PublisherTrustStore>,
    reconnect: watch::Receiver<u64>,
    stop: watch::Receiver<bool>,
    connect: impl Fn() -> Fut + Send + Sync,
) {
    run_cycles(
        reconnect,
        stop,
        RoleSync {
            store,
            session: Session::default(),
            connect,
        },
    )
    .await;
}

async fn run_cycles(
    mut reconnect: watch::Receiver<u64>,
    mut stop: watch::Receiver<bool>,
    mut cycle: impl SyncCycle,
) {
    let mut ceiling = 4;
    while !stopped(&stop) {
        // Cover connection events up to the start of this cycle, including
        // events during reconnect jitter. Events during sync stay pending.
        reconnect.borrow_and_update();
        let delay = match cycle.sync(&mut stop).await {
            Ok(_) => {
                ceiling = 4;
                Duration::from_secs(rand::random_range(25..=35))
            }
            Err("stopped") => {
                // An SCM stop joins this worker: the line records a cycle,
                // possibly mid-commit, that the worker ended by itself.
                #[cfg(windows)]
                tracing::info!(result = "stopped", "publisher trust sync");
                break;
            }
            Err(reason) => {
                tracing::warn!(result = reason, "publisher trust sync");
                let delay = Duration::from_secs(rand::random_range(ceiling / 2..=ceiling));
                ceiling = (ceiling * 2).min(60);
                delay
            }
        };
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = async {
                if reconnect.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => {
                ceiling = 4;
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(rand::random_range(0..=1000))) => {},
                }
            }
            _ = tokio::time::sleep(delay) => {},
        }
    }
}

// Unix filesystem fixtures; the Windows store runs in the elevated conformance
// cases (`publisher_trust_agent::windows`).
#[cfg(all(test, unix))]
mod tests;
