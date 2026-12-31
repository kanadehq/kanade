//! A disposable JetStream broker for tests.
//!
//! Startup readiness is decided by events, not by a wall-clock deadline:
//! the broker is ready once its own PID's ports file announces a port and a
//! client connects, and it has failed once the child exits or logs an
//! error (NATS reports every path that leaves the ports file unwritten with
//! an `[ERR]` line and keeps running). A loaded host
//! can stall a healthy broker for seconds before it binds, so any fixed
//! startup budget turns scheduler latency into a test failure; a broker that
//! truly hangs is left to the outer test-run time limit.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::sync::Mutex;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct TestBroker {
    child: Child,
    dir: tempfile::TempDir,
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
            .arg("--ports_file_dir")
            .arg(dir.path())
            .stdout(log.try_clone().expect("clone broker log handle"))
            .stderr(log)
            .spawn()
            .expect("spawn nats-server (is it in PATH?)");
        let mut broker = Self { child, dir };
        let pid = broker.child.id();
        let port_suffix = format!("_{pid}.ports");
        let ready: anyhow::Result<_> = tokio::select! {
            result = async {
                let url = announced_url(broker.dir.path(), &port_suffix).await;
                let client = connect(&url).await.context("connect to the broker's announced port")?;
                Ok((client, url))
            } => result,
            line = logged_error(&log_path) => {
                Err(anyhow::anyhow!("broker logged an error before ready: {line}"))
            }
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

async fn logged_error(log_path: &Path) -> String {
    loop {
        if let Some(line) = fs::read(log_path)
            .ok()
            .and_then(|log| first_error_line(&String::from_utf8_lossy(&log)))
        {
            return line;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn first_error_line(log: &str) -> Option<String> {
    log.lines()
        // `[pid] date time [LEVEL] message`: match the level field only.
        .find(|line| line.split_whitespace().nth(3) == Some("[ERR]"))
        .map(str::to_owned)
}

async fn announced_url(dir: &Path, suffix: &str) -> String {
    loop {
        if let Some(port) = announced_port(dir, suffix) {
            return format!("nats://127.0.0.1:{port}");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn announced_port(dir: &Path, suffix: &str) -> Option<u16> {
    #[derive(serde::Deserialize)]
    struct Ports {
        nats: Vec<String>,
    }

    fs::read_dir(dir).ok()?.find_map(|entry| {
        let entry = entry.ok()?;
        // The executable basename can include .exe. Only this child's
        // announcement counts, and it may be visible before the write ends.
        if !entry.file_name().to_str()?.ends_with(suffix) {
            return None;
        }
        let ports: Ports = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
        ports
            .nats
            .first()?
            .parse::<hyper::Uri>()
            .ok()?
            .port_u16()
            .filter(|port| *port != 0)
    })
}

#[test]
fn announced_port_requires_the_child_pid_and_a_complete_nonzero_port() {
    let dir = tempfile::tempdir().unwrap();
    let ports = br#"{"nats":["nats://127.0.0.1:41351"]}"#;
    let suffix = "_42.ports";
    fs::write(dir.path().join("nats-server_142.ports"), ports).unwrap();
    assert_eq!(announced_port(dir.path(), suffix), None);

    let path = dir.path().join("nats-server.exe_42.ports");
    fs::write(&path, br#"{"nats":["nats://127.0.0.1:41351"]"#).unwrap();
    assert_eq!(announced_port(dir.path(), suffix), None);
    fs::write(&path, br#"{"nats":["nats://127.0.0.1:0"]}"#).unwrap();
    assert_eq!(announced_port(dir.path(), suffix), None);
    fs::write(path, ports).unwrap();
    assert_eq!(announced_port(dir.path(), suffix), Some(41351));
}

#[test]
fn first_error_line_finds_only_error_level_lines() {
    let healthy = "[6128] 2026/12/31 08:49:02.908254 [INF] Starting nats-server\n\
                   [6128] 2026/12/31 08:49:06.103225 [INF] ] [ERR] in a message\n";
    assert_eq!(first_error_line(healthy), None);

    let failed = format!(
        "{healthy}[6128] 2026/12/31 08:49:07.000000 [ERR] Error writing ports file (x): denied\n"
    );
    assert_eq!(
        first_error_line(&failed).as_deref(),
        Some("[6128] 2026/12/31 08:49:07.000000 [ERR] Error writing ports file (x): denied")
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
