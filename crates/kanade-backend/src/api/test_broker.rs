//! A disposable JetStream broker for tests.
//!
//! Startup readiness is decided by events, not by a wall-clock deadline:
//! the broker is ready once its own log announces the bound client port and
//! a client connects, and it has failed once the child exits. A loaded host
//! can stall a healthy broker for seconds before it binds, so any fixed
//! startup budget turns scheduler latency into a test failure; a broker that
//! truly hangs is left to the outer test-run time limit.
//!
//! The port comes from the `Listening for client connections on` line,
//! which NATS logs synchronously right after binding. The ports file is not
//! used: NATS writes it from a goroutine started before the accept loop that
//! gives up after its own five seconds, which reintroduces the deadline.

use std::fs::{self, File};
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::sync::Mutex;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct TestBroker {
    child: Child,
    // Holds the broker's log and JetStream store until the broker is reaped.
    _dir: tempfile::TempDir,
}

impl TestBroker {
    pub(crate) async fn start() -> (async_nats::Client, Self) {
        Self::start_with(Command::new("nats-server"))
            .await
            .unwrap_or_else(|err| panic!("{err:#}"))
    }

    pub(crate) async fn start_with(command: Command) -> anyhow::Result<(async_nats::Client, Self)> {
        let (client, broker, _) =
            Self::start_with_connector(command, async |url| Ok(async_nats::connect(url).await?))
                .await?;
        Ok((client, broker))
    }

    pub(crate) async fn start_with_connector(
        mut command: Command,
        connect: impl AsyncFn(&str) -> anyhow::Result<async_nats::Client>,
    ) -> anyhow::Result<(async_nats::Client, Self, String)> {
        // A burst of child launches from libtest threads can starve the
        // brokers during startup. Serialize startup, not the live tests.
        static STARTING: Mutex<()> = Mutex::const_new(());
        let _startup = STARTING.lock().await;
        let dir = tempfile::tempdir().expect("broker tempdir");
        let log_path = dir.path().join("nats.log");
        let log = File::create(&log_path).expect("create broker log");
        // NATS must bind the socket itself: picking a port and dropping the
        // listener before spawn leaves it available to another process.
        let child = command
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
            .arg(dir.path().join("jetstream"))
            .stdout(log.try_clone().expect("clone broker log handle"))
            .stderr(log)
            .spawn()
            .expect("spawn nats-server (is it in PATH?)");
        let mut broker = Self { child, _dir: dir };
        let ready: anyhow::Result<_> = tokio::select! {
            result = async {
                let url = announced_url(&log_path).await;
                let client = connect(&url).await.context("connect to the broker's announced port")?;
                Ok((client, url))
            } => result,
            result = wait_for_exit(&mut broker.child) => match result {
                Ok(status) => Err(anyhow::anyhow!("broker exited before ready: {status}")),
                Err(err) => Err(anyhow::Error::new(err).context("poll broker exit status")),
            },
        };
        let failure = match ready {
            Ok((client, url)) => return Ok((client, broker, url)),
            Err(err) => format!("{err:#}"),
        };
        let exit = broker.stop();
        let log = fs::read_to_string(log_path)
            .unwrap_or_else(|err| format!("could not read broker log: {err}"));
        bail!("nats-server startup failed: {failure}; child status: {exit:?}\n{log}");
    }

    pub(super) fn stop(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.child.try_wait()? {
            return Ok(status);
        }
        self.child.kill()?;
        self.child.wait()
    }
}

impl Drop for TestBroker {
    fn drop(&mut self) {
        // Reap the child before TempDir removes files the broker still holds.
        let _ = self.stop();
    }
}

async fn wait_for_exit(child: &mut Child) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn announced_url(log_path: &Path) -> String {
    loop {
        if let Some(addr) = fs::read(log_path)
            .ok()
            .and_then(|log| announced_addr(&String::from_utf8_lossy(&log)))
        {
            return format!("nats://{addr}");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn announced_addr(log: &str) -> Option<SocketAddr> {
    const LISTENING: &str = "[INF] Listening for client connections on ";
    log.split_inclusive('\n')
        // The last line may still be mid-write, port digits included.
        .filter(|line| line.ends_with('\n'))
        .find_map(|line| line.split_once(LISTENING))
        .and_then(|(_, addr)| addr.trim_end().parse::<SocketAddr>().ok())
        .filter(|addr| addr.port() != 0)
}

#[test]
fn announced_addr_requires_a_complete_nonzero_listening_line() {
    let start = "[6128] 2026/12/31 08:49:02.908254 [INF] Starting nats-server\n";
    let listening = "[6128] 2026/12/31 08:49:06.103225 [INF] Listening for client connections on";
    assert_eq!(announced_addr(start), None);
    assert_eq!(
        announced_addr(&format!("{start}{listening} 127.0.0.1:413")),
        None
    );
    assert_eq!(
        announced_addr(&format!("{start}{listening} 127.0.0.1:0\n")),
        None
    );
    assert_eq!(
        announced_addr(&format!("{start}{listening} 127.0.0.1:41351\r\n")),
        Some("127.0.0.1:41351".parse().unwrap())
    );
}

#[tokio::test]
#[ignore = "requires nats-server in PATH; cargo test -- --ignored"]
async fn startup_failure_reports_broker_exit_and_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new("nats-server");
    command
        .arg("-c")
        .arg(dir.path().join("missing-broker.conf"));

    let Err(error) = TestBroker::start_with(command).await else {
        panic!("broker accepted a missing configuration file");
    };
    let diagnostic = error.to_string();
    assert!(
        diagnostic.contains("broker exited before ready"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("missing-broker.conf"), "{diagnostic}");
}
