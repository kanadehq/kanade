//! #1726: a real **release** Agent, running as root, installs, updates and
//! recovers the admin CLI in the real production roots (`/usr/local/bin/kanade`
//! and the platform's state and lock directories), through a disposable NATS
//! 2.14.3 broker with the installer-rendered users configuration and test-only
//! keys. The packages carry two unmodified official CLI releases, pinned and
//! verified by the harness (`KANADE_E2E_CLI_{OLD,NEW}_{ARCHIVE,VERSION}`); only
//! the publisher signature over them is test-only.
//!
//! These tests change the host, so they refuse to run anywhere that is not a
//! GitHub-hosted disposable runner. `scripts/ci/typed-deploy-production.py`
//! is the only caller: it checks the runner, builds the release Agent, makes
//! the broker's fixtures, runs them with `--ignored --test-threads=1`, insists
//! that every test ran, and removes what they left. Nothing here is a
//! production host, key or broker, and the Backend still publishes no typed
//! command.

use super::typed_deploy::{Package, Placement, Rig, package_from, signed_command_for};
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
const RUNTIME: &str = "/run/kanade";
#[cfg(target_os = "linux")]
const LOCK: &str = "/run/kanade/deploy.lock";
#[cfg(target_os = "macos")]
const STATE: &str = "/Library/Application Support/Kanade/deploy";
#[cfg(target_os = "macos")]
const RECEIPT: &str = "/Library/Application Support/Kanade/deploy/cli.receipt.json";
#[cfg(target_os = "macos")]
const JOURNAL: &str = "/Library/Application Support/Kanade/deploy/cli.journal.json";
#[cfg(target_os = "macos")]
const RUNTIME: &str = "/var/run/kanade";
#[cfg(target_os = "macos")]
const LOCK: &str = "/var/run/kanade/deploy.lock";

/// One pinned official CLI release, as the harness downloaded and verified it.
struct Release {
    pkg: Package,
    version: String,
}

/// The older and the newer pinned release.
fn releases() -> (Release, Release) {
    let load = |which: &str| {
        let var = |what: &str| {
            let name = format!("KANADE_E2E_CLI_{which}_{what}");
            std::env::var(&name).unwrap_or_else(|_| panic!("{name} is set by the harness"))
        };
        let (path, version) = (var("ARCHIVE"), var("VERSION"));
        let archive = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        // The release shape: exactly one regular member, the bare `kanade`.
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]));
        let mut binary = None;
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            assert_eq!(entry.path().unwrap().to_str(), Some("kanade"), "{path}");
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut out).unwrap();
            assert!(binary.replace(out).is_none(), "{path}: one member only");
        }
        let binary = binary.unwrap_or_else(|| panic!("{path}: no kanade member"));
        Release {
            pkg: package_from(&version, archive, binary),
            version,
        }
    };
    let (old, new) = (load("OLD"), load("NEW"));
    assert_ne!(old.pkg.binary, new.pkg.binary, "two different releases");
    (old, new)
}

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
        // The runtime directory too: the recovery test empties it as a reboot
        // would, which is only safe for a directory this run made.
        for path in [INSTALL, STAGING, STATE, RECEIPT, RUNTIME] {
            assert!(
                std::fs::symlink_metadata(path).is_err(),
                "{path} exists: not a clean disposable host"
            );
        }
        // The data directory the real service unit and setup script make.
        #[cfg(target_os = "linux")]
        let data = (!Path::new("/var/lib/kanade-agent").exists()).then(|| {
            std::fs::create_dir("/var/lib/kanade-agent").unwrap();
            std::fs::set_permissions(
                "/var/lib/kanade-agent",
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            PathBuf::from("/var/lib/kanade-agent")
        });
        #[cfg(not(target_os = "linux"))]
        let data = None;
        Self {
            created: std::iter::once(PathBuf::from(RUNTIME))
                .chain(data)
                .collect(),
        }
    }

    /// An unmanaged executable, as the native install script or a package
    /// manager would have left it, owned by root and group `gid`.
    fn plant(&mut self, bytes: &[u8], gid: u32) {
        if !Path::new("/usr/local/bin").exists() {
            std::fs::create_dir_all("/usr/local/bin").unwrap();
            self.created.push(PathBuf::from("/usr/local/bin"));
        }
        std::fs::write(INSTALL, bytes).unwrap();
        std::os::unix::fs::chown(INSTALL, Some(0), Some(gid)).unwrap();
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

/// A production rig whose delivery store holds both releases; `rig.pkg` is
/// the older one.
async fn rig(old: Package, new: &Package) -> Rig {
    let rig = Rig::start_with(Placement::Production, old)
        .await
        .expect("the production rig needs nats-server");
    rig.put(new).await;
    rig
}

fn runs(version: &str) {
    let out = std::process::Command::new(INSTALL)
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "the live CLI does not run");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("kanade {version}")
    );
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

/// Kanade's own files and directories are root's, group included (gid 0:
/// `wheel` on macOS, `root` on Linux), even where the directory they are
/// made in has another group: on macOS a new file takes its directory's
/// group, and the runner's `/usr/local/bin` (like `/Library/Application
/// Support`) is `admin`'s. A later update, no-op or recovery must never
/// refuse Kanade's own installation as `foreign_path`.
fn assert_kanade_owned() {
    let mut paths = vec![
        PathBuf::from(INSTALL),
        PathBuf::from(RECEIPT),
        PathBuf::from(STATE),
    ];
    if let Ok(staging) = std::fs::read_dir(STAGING) {
        paths.push(PathBuf::from(STAGING));
        paths.extend(staging.map(|e| e.unwrap().path()));
    }
    for path in paths {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (0, 0), "{}", path.display());
    }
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
    let (old, new) = releases();
    let rig = rig(old.pkg, &new.pkg).await;
    let mut agent = rig.agent("[agent-production]").await;

    let (done, report) = deploy(&rig, &agent, &rig.pkg, "install").await;
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(done.exit_code, 0);
    assert_eq!(report["version"], old.version.as_str());
    assert_eq!(live(), rig.pkg.binary);
    runs(&old.version);
    let meta = std::fs::metadata(INSTALL).unwrap();
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (0, 0o755));
    assert_kanade_owned();
    assert_eq!(receipt_binary(), sha(&rig.pkg.binary));
    assert_eq!(
        std::fs::metadata(LOCK).unwrap().mode() & 0o7777,
        0o600,
        "the production lock exists once a deployment ran"
    );

    // A running old CLI keeps its inode; the update replaces the name only.
    let old_inode = meta.ino();
    let (done, report) = deploy(&rig, &agent, &new.pkg, "update").await;
    assert_eq!(report["status"], "installed_verified", "{report}");
    assert_eq!(done.exit_code, 0);
    assert_eq!(report["version"], new.version.as_str());
    assert_eq!(live(), new.pkg.binary);
    assert_eq!(receipt_binary(), sha(&new.pkg.binary));
    assert_ne!(std::fs::metadata(INSTALL).unwrap().ino(), old_inode);
    runs(&new.version);
    assert_kanade_owned();

    agent.stop().await;
}

/// A group no installation of Kanade's own ever has: `admin` on macOS, which
/// a file copied into the runner's `/usr/local/bin` by root takes from the
/// directory, and `daemon` on Linux.
#[cfg(target_os = "macos")]
const FOREIGN_GID: u32 = 80;
#[cfg(target_os = "linux")]
const FOREIGN_GID: u32 = 1;

#[tokio::test]
#[ignore = "changes the host: run by scripts/ci/typed-deploy-production.py on a hosted runner"]
async fn an_unmanaged_cli_is_refused_and_left_byte_for_byte() {
    let mut host = Host::claim();
    let theirs = b"a CLI the native install script put here".to_vec();
    let (old, new) = releases();
    let rig = rig(old.pkg, &new.pkg).await;
    let mut agent = rig.agent("[agent-production]").await;

    // Owned like Kanade's own (root, group 0) but without a receipt: an
    // unmanaged CLI. Any other group: not the installer principal's file.
    for (gid, code, tag) in [
        (0, "unmanaged_existing", "unmanaged"),
        (FOREIGN_GID, "foreign_path", "unmanaged-foreign-group"),
    ] {
        host.plant(&theirs, gid);
        let before = std::fs::metadata(INSTALL).unwrap();
        let (done, report) = deploy(&rig, &agent, &rig.pkg, tag).await;
        assert_eq!(report["status"], "refused", "{report}");
        assert_eq!(report["code"], code, "{report}");
        assert_ne!(done.exit_code, 0);
        assert_eq!(live(), theirs);
        let after = std::fs::metadata(INSTALL).unwrap();
        assert_eq!(
            (
                before.ino(),
                before.mode(),
                before.uid(),
                before.gid(),
                before.mtime(),
                before.mtime_nsec()
            ),
            (
                after.ino(),
                after.mode(),
                after.uid(),
                after.gid(),
                after.mtime(),
                after.mtime_nsec()
            ),
            "the unmanaged file was touched"
        );
        assert_eq!(after.gid(), gid);
        assert!(
            std::fs::symlink_metadata(RECEIPT).is_err(),
            "no receipt may exist"
        );
        // Planted by this test, so removed by it before the next case.
        std::fs::remove_file(INSTALL).unwrap();
    }

    agent.stop().await;
}

#[tokio::test]
#[ignore = "changes the host: run by scripts/ci/typed-deploy-production.py on a hosted runner"]
async fn a_killed_agent_leaves_a_whole_pair_and_the_ledger_reports_the_real_outcome() {
    let _host = Host::claim();
    let (old, new) = releases();
    let rig = rig(old.pkg, &new.pkg).await;
    let mut agent = rig.agent("[agent-production]").await;
    let (_, report) = deploy(&rig, &agent, &rig.pkg, "first").await;
    assert_eq!(report["status"], "installed_verified", "{report}");

    // SIGKILL the Agent the moment its journal shows a transaction, empty the
    // runtime directory as a reboot would, then start it again. A kill that
    // arrives after the transaction ended proves nothing, so another update is
    // tried, always to the release that is not live.
    let mut previous = (rig.pkg.binary.clone(), old.version.clone());
    for n in 1..=9 {
        let tag = format!("kill{n}");
        let exec_id = format!("typed-{tag}-exec");
        let (pkg, version) = if previous.0 == rig.pkg.binary {
            (&new.pkg, &new.version)
        } else {
            (&rig.pkg, &old.version)
        };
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
        // A reboot empties the runtime directory; the lock must come back.
        let _ = std::fs::remove_dir_all(RUNTIME);
        agent = rig.spawn_agent("[agent-production-2]");
        rig.wait_enabled(&agent).await;
        let (done, report) = terminal(&rig, &agent, &tag).await;
        match report["status"].as_str().unwrap() {
            "installed_verified" => {
                assert_eq!(live(), pkg.binary, "{report}");
                assert_eq!(receipt_binary(), sha(&pkg.binary));
                assert_eq!(done.exit_code, 0);
                previous = (pkg.binary.clone(), version.clone());
            }
            // `rolled_back`: the swap had happened and was undone. `interrupted`:
            // the kill came before the install path was touched. Either way
            // the whole old pair is live.
            "rolled_back" | "interrupted" => {
                assert_eq!(live(), previous.0, "{report}");
                assert_eq!(receipt_binary(), sha(&previous.0));
                assert_ne!(done.exit_code, 0);
            }
            other => panic!("expected a proven outcome, the ledger says {other}: {report}"),
        }
        runs(&previous.1);
        assert_kanade_owned();
        if caught {
            // Settling the interrupted transaction took the production lock
            // again, in a runtime directory recreated with its fixed shape.
            let run = std::fs::metadata(RUNTIME).unwrap();
            assert!(run.is_dir() && run.uid() == 0 && run.mode() & 0o022 == 0);
            assert_eq!(std::fs::metadata(LOCK).unwrap().mode() & 0o7777, 0o600);
            agent.stop().await;
            return;
        }
    }
    panic!("no kill ever landed inside a transaction; nothing was proven");
}
