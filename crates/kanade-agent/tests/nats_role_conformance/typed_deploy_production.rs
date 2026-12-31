//! #1726: a real **release** Agent, running as root, installs, updates and
//! recovers the admin CLI in the real production roots (`/usr/local/bin/kanade`
//! and the platform's state and lock directories), through a disposable NATS
//! 2.14.3 broker with the installer-rendered users configuration and test-only
//! keys.
//!
//! These tests change the host, so they refuse to run anywhere that is not a
//! GitHub-hosted disposable runner. `scripts/ci/typed-deploy-production.py`
//! is the only caller: it checks the runner, builds the release Agent, makes
//! the broker's fixtures, runs them with `--ignored --test-threads=1`, insists
//! that every test ran, and removes what they left. Nothing here is a
//! production host, key or broker, and the Backend still publishes no typed
//! command.

use super::typed_deploy::{Package, Placement, Rig, signed_command_for};
use super::*;

use kanade_shared::artifact::ArtifactSha256;
use kanade_shared::wire::EXIT_TYPED_ACCEPTED;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const INSTALL: &str = "/usr/local/bin/kanade";
const STAGING: &str = "/usr/local/bin/.kanade-deploy-staging";
#[cfg(target_os = "linux")]
const STATE: &str = "/var/lib/kanade-agent/deploy";
#[cfg(target_os = "linux")]
const RECEIPT: &str = "/var/lib/kanade-agent/deploy/cli/cli.receipt.json";
#[cfg(target_os = "linux")]
const JOURNAL: &str = "/var/lib/kanade-agent/deploy/cli/cli.journal.json";
#[cfg(target_os = "linux")]
const LOCK: &str = "/run/kanade/deploy.lock";
#[cfg(target_os = "macos")]
const STATE: &str = "/Library/Application Support/Kanade/deploy";
#[cfg(target_os = "macos")]
const RECEIPT: &str = "/Library/Application Support/Kanade/deploy/cli.receipt.json";
#[cfg(target_os = "macos")]
const JOURNAL: &str = "/Library/Application Support/Kanade/deploy/cli.journal.json";
#[cfg(target_os = "macos")]
const LOCK: &str = "/var/run/kanade/deploy.lock";

/// The host for one test: proven disposable, and cleaned again afterwards.
struct Host {
    created: Vec<PathBuf>,
}

impl Host {
    fn claim() -> Self {
        assert_eq!(
            std::env::var("KANADE_E2E_DISPOSABLE_HOST").as_deref(),
            Ok("github-hosted"),
            "this test changes the host: only the hosted CI harness may run it"
        );
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        assert_eq!(
            std::env::var("RUNNER_ENVIRONMENT").as_deref(),
            Ok("github-hosted")
        );
        // SAFETY: geteuid has no preconditions and cannot fail.
        assert_eq!(unsafe { libc::geteuid() }, 0, "the Agent must run as root");
        for path in [INSTALL, STAGING, STATE, RECEIPT] {
            assert!(
                std::fs::symlink_metadata(path).is_err(),
                "{path} exists: not a clean disposable host"
            );
        }
        let mut created = Vec::new();
        // The data directory the real service unit and setup script make.
        #[cfg(target_os = "linux")]
        if !Path::new("/var/lib/kanade-agent").exists() {
            std::fs::create_dir("/var/lib/kanade-agent").unwrap();
            std::fs::set_permissions(
                "/var/lib/kanade-agent",
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            created.push(PathBuf::from("/var/lib/kanade-agent"));
        }
        Self { created }
    }

    /// An unmanaged executable, as the native install script or a package
    /// manager would have left it.
    fn plant(&mut self, bytes: &[u8]) {
        if !Path::new("/usr/local/bin").exists() {
            std::fs::create_dir_all("/usr/local/bin").unwrap();
            self.created.push(PathBuf::from("/usr/local/bin"));
        }
        std::fs::write(INSTALL, bytes).unwrap();
        std::fs::set_permissions(INSTALL, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(INSTALL);
        let _ = std::fs::remove_dir_all(STAGING);
        let _ = std::fs::remove_dir_all(STATE);
        let _ = std::fs::remove_file(LOCK);
        for path in self.created.iter().rev() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

async fn rig() -> Rig {
    Rig::start_in(Placement::Production)
        .await
        .expect("the production rig needs nats-server")
}

/// Publish the command made from `tag` and wait for its terminal report.
async fn deploy(
    rig: &Rig,
    agent: &Proc,
    pkg: &Package,
    tag: &str,
) -> (ExecResult, serde_json::Value) {
    let (body, headers) = signed_command_for(&rig.signer, &pkg.spec, tag);
    rig.publish(&body, &headers).await;
    terminal(rig, agent, tag).await
}

/// The terminal report of the command made from `tag`, once the broker holds it.
async fn terminal(rig: &Rig, agent: &Proc, tag: &str) -> (ExecResult, serde_json::Value) {
    wait_until(
        Waiter::new(
            &OPERATION,
            "the terminal report of a production deployment",
            rig.watch(agent),
        ),
        || async move {
            let stored = rig.stored_results_of(tag).await?;
            if stored.iter().any(|r| r.exit_code != EXIT_TYPED_ACCEPTED) {
                Ok(())
            } else {
                Err(format!("{} report(s), none terminal", stored.len()))
            }
        },
    )
    .await;
    let done = rig
        .stored_results_of(tag)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.exit_code != EXIT_TYPED_ACCEPTED)
        .unwrap();
    let report = serde_json::from_str(&done.stdout).unwrap();
    (done, report)
}

fn live() -> Vec<u8> {
    std::fs::read(INSTALL).unwrap()
}

fn receipt_binary() -> String {
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(RECEIPT).unwrap()).unwrap();
    receipt["body"]["binary_sha256"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn sha(bytes: &[u8]) -> String {
    serde_json::to_value(ArtifactSha256::of(bytes))
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

/// The phase of the journal's transaction, if it is this execution's.
fn journal_phase(exec_id: &str) -> Option<String> {
    let raw = std::fs::read(JOURNAL).ok()?;
    let journal: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    if journal["body"]["exec_id"] != exec_id {
        return None;
    }
    journal["body"]["phase"].as_str().map(str::to_owned)
}

fn terminal_phase(phase: &str) -> bool {
    matches!(
        phase,
        "committed" | "rolled_back" | "abandoned" | "recovery_required"
    )
}

#[tokio::test]
#[ignore = "changes the host: run by scripts/ci/typed-deploy-production.py on a hosted runner"]
async fn a_release_agent_installs_and_updates_the_real_cli() {
    let _host = Host::claim();
    let rig = rig().await;
    let mut agent = rig.agent("[agent-production]").await;

    let (done, report) = deploy(&rig, &agent, &rig.pkg, "install").await;
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(done.exit_code, 0);
    assert_eq!(live(), rig.pkg.binary);
    let meta = std::fs::metadata(INSTALL).unwrap();
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (0, 0o755));
    assert_eq!(receipt_binary(), sha(&rig.pkg.binary));
    assert_eq!(
        std::fs::metadata(LOCK).unwrap().mode() & 0o7777,
        0o600,
        "the production lock exists once a deployment ran"
    );

    // A running old CLI keeps its inode; the update replaces the name only.
    let old_inode = meta.ino();
    let next = rig.add_package("1.1.0").await;
    let (done, report) = deploy(&rig, &agent, &next, "update").await;
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(done.exit_code, 0);
    assert_eq!(report["version"], "1.1.0");
    assert_eq!(live(), next.binary);
    assert_eq!(receipt_binary(), sha(&next.binary));
    assert_ne!(std::fs::metadata(INSTALL).unwrap().ino(), old_inode);
    let out = std::process::Command::new(INSTALL)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "kanade 1.1.0");

    agent.stop().await;
}

#[tokio::test]
#[ignore = "changes the host: run by scripts/ci/typed-deploy-production.py on a hosted runner"]
async fn an_unmanaged_cli_is_refused_and_left_byte_for_byte() {
    let mut host = Host::claim();
    let theirs = b"a CLI the native install script put here".to_vec();
    host.plant(&theirs);
    let before = std::fs::metadata(INSTALL).unwrap();
    let rig = rig().await;
    let mut agent = rig.agent("[agent-production]").await;

    let (done, report) = deploy(&rig, &agent, &rig.pkg, "unmanaged").await;
    assert_eq!(report["status"], "refused", "{report}");
    assert_eq!(report["code"], "unmanaged_existing", "{report}");
    assert_ne!(done.exit_code, 0);
    assert_eq!(live(), theirs);
    let after = std::fs::metadata(INSTALL).unwrap();
    assert_eq!(
        (
            before.ino(),
            before.mode(),
            before.mtime(),
            before.mtime_nsec()
        ),
        (after.ino(), after.mode(), after.mtime(), after.mtime_nsec()),
        "the unmanaged file was touched"
    );
    assert!(
        std::fs::symlink_metadata(RECEIPT).is_err(),
        "no receipt may exist"
    );

    agent.stop().await;
}

#[tokio::test]
#[ignore = "changes the host: run by scripts/ci/typed-deploy-production.py on a hosted runner"]
async fn a_killed_agent_leaves_a_whole_pair_and_the_ledger_reports_the_real_outcome() {
    let _host = Host::claim();
    let rig = rig().await;
    let mut agent = rig.agent("[agent-production]").await;
    let (_, report) = deploy(&rig, &agent, &rig.pkg, "first").await;
    assert_eq!(report["status"], "installed_verified", "{report}");

    // SIGKILL the Agent the moment its journal shows a transaction, then start
    // it again. A kill that arrives after the transaction ended proves nothing,
    // so another update is tried (versions 1.1.0 to 1.9.0).
    let mut previous = rig.pkg.binary.clone();
    for n in 1..=9 {
        let tag = format!("kill{n}");
        let exec_id = format!("typed-{tag}-exec");
        let pkg = rig.add_package(&format!("1.{n}.0")).await;
        let (body, headers) = signed_command_for(&rig.signer, &pkg.spec, &tag);
        rig.publish(&body, &headers).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            match journal_phase(&exec_id) {
                Some(phase) if !terminal_phase(&phase) => break,
                _ => tokio::time::sleep(Duration::from_micros(200)).await,
            }
        }
        agent.stop().await;

        let caught = journal_phase(&exec_id).is_some_and(|phase| !terminal_phase(&phase));
        agent = rig.spawn_agent("[agent-production-2]");
        rig.wait_enabled(&agent).await;
        let (done, report) = terminal(&rig, &agent, &tag).await;
        match report["status"].as_str().unwrap() {
            "installed_verified" => {
                assert_eq!(live(), pkg.binary, "{report}");
                assert_eq!(receipt_binary(), sha(&pkg.binary));
                assert_eq!(done.exit_code, 0);
                previous = pkg.binary.clone();
            }
            // `rolled_back`: the swap had happened and was undone. `interrupted`:
            // the kill came before the install path was touched. Either way
            // the whole old pair is live.
            "rolled_back" | "interrupted" => {
                assert_eq!(live(), previous, "{report}");
                assert_eq!(receipt_binary(), sha(&previous));
                assert_ne!(done.exit_code, 0);
            }
            other => panic!("expected a proven outcome, the ledger says {other}: {report}"),
        }
        let out = std::process::Command::new(INSTALL)
            .arg("--version")
            .output()
            .unwrap();
        assert!(out.status.success(), "the live CLI does not run");
        if caught {
            agent.stop().await;
            return;
        }
    }
    panic!("no kill ever landed inside a transaction; nothing was proven");
}
