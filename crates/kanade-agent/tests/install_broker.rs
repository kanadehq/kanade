use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tempfile::TempDir;
use tokio::process::Command;

const OLD: &str = "[agent]\nnats_url = 'nats://127.0.0.1:4222'\n";
const NEW_URL: &str = "nats://remote-broker.example:4222";
const NEW: &str = "[agent]\nnats_url = 'nats://remote-broker.example:4222'\n";
const PRIVATE: &str = "never_print_this_fixture_value";

struct Fixture {
    dir: TempDir,
    installed: PathBuf,
    bundled: PathBuf,
}

impl Fixture {
    fn new(installed: &str, bundled: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let installed_path = dir.path().join("agent.toml");
        let bundled_path = dir.path().join("bundled.toml");
        fs::write(&installed_path, installed).unwrap();
        fs::write(&bundled_path, bundled).unwrap();
        Self {
            dir,
            installed: installed_path,
            bundled: bundled_path,
        }
    }

    async fn run(&self, installed: Option<&Path>, check_only: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kanade-agent"));
        command
            .arg("--install-broker-from")
            .arg(&self.bundled)
            .current_dir(self.dir.path())
            .env("KANADE_AGENT_CONFIG", &self.installed)
            .env("KANADE_AGENT_DATA_DIR", self.dir.path().join("data"))
            .kill_on_drop(true);
        if check_only {
            command.arg("--check-install-broker");
        }
        if let Some(installed) = installed {
            command.arg("--config").arg(installed);
        }
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .expect("offline broker update did not exit")
            .unwrap();
        assert!(
            !self.dir.path().join("data").exists(),
            "agent state was created"
        );
        output
    }

    async fn repair(&self) -> Output {
        self.run(Some(&self.installed), false).await
    }

    async fn preflight(&self) -> Output {
        self.run(Some(&self.installed), true).await
    }

    fn contents(&self) -> String {
        fs::read_to_string(&self.installed).unwrap()
    }
}

fn assert_safe_failure(output: Output) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.starts_with("install broker update failed:"));
    assert!(!diagnostic.contains(PRIVATE));
    assert!(!diagnostic.contains(NEW_URL));
}

#[tokio::test]
async fn changes_only_the_installed_broker_string() {
    let installed = concat!(
        "\u{feff}# ローカル設定\r\n",
        "[vars]\r\n",
        "base = '''{% if is_windows() %}{{ env(name=\"ProgramData\") }}\\Kanade{% else %}/opt/agent{% endif %}'''\r\n",
        "hostname = '{{ system.host }}'\r\n",
        "[agent]\r\n",
        "id = '{{ vars.hostname }}'\r\n",
        "  nats_url  =  \"nats://127.0.0.1:4222\"   # old endpoint\r\n",
        "[log]\r\n",
        "path = '{{ vars.base }}/local.log'\r\n",
        "level = 'debug'\r\n",
        "[other]\r\n",
        "nats_url = 'nats://127.0.0.1:4222' # not the agent setting",
    );
    let bundled =
        include_str!("../../../configs/agent.toml").replace("nats://127.0.0.1:4222", NEW_URL);
    let fixture = Fixture::new(installed, &format!("\u{feff}{bundled}"));
    let output = fixture.repair().await;
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(
        fixture.contents(),
        installed.replace(
            "\"nats://127.0.0.1:4222\"",
            "'nats://remote-broker.example:4222'"
        )
    );
}

#[tokio::test]
async fn repairs_the_loopback_aliases_reported_by_the_connection_check() {
    for host in ["localhost.", "[::ffff:127.0.0.1]"] {
        let installed = OLD.replace("127.0.0.1", host);
        let fixture = Fixture::new(&installed, NEW);
        assert!(fixture.repair().await.status.success(), "{host}");
        assert_eq!(fixture.contents(), NEW);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn competing_repairs_cannot_overwrite_the_winning_broker() {
    let other_url = "nats://another-broker.example:4222";
    let first = Fixture::new(OLD, NEW);
    let second = Fixture::new(OLD, &NEW.replace(NEW_URL, other_url));
    let (a, b) = tokio::join!(first.repair(), second.run(Some(&first.installed), false));
    assert_ne!(a.status.success(), b.status.success());
    let winner = if a.status.success() {
        NEW_URL
    } else {
        other_url
    };
    assert_eq!(
        first.contents(),
        OLD.replace("nats://127.0.0.1:4222", winner)
    );
}

#[test]
fn installer_can_detect_repair_support_in_the_release_binary() {
    let exe = fs::read(env!("CARGO_BIN_EXE_kanade-agent")).unwrap();
    let flag = kanade_shared::agent_metadata::CHECK_INSTALL_BROKER_FLAG.as_bytes();
    assert!(exe.windows(flag.len()).any(|window| window == flag));
}

#[tokio::test]
async fn preflight_checks_the_candidate_without_replacing_the_installed_config() {
    let valid = Fixture::new(OLD, NEW);
    let output = valid.preflight().await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(valid.contents(), OLD);
    assert_eq!(fs::read_dir(valid.dir.path()).unwrap().count(), 2);

    let invalid = Fixture::new(OLD, "[agent]\nnats_url = 'https://broker.example'\n");
    assert_safe_failure(invalid.preflight().await);
    assert_eq!(invalid.contents(), OLD);
}

#[tokio::test]
async fn broker_query_with_a_space_can_be_applied_and_retried() {
    let bundled = "[agent]\nnats_url = 'wss://broker.example/nats?label=two words'\n";
    let fixture = Fixture::new(OLD, bundled);
    let output = fixture.repair().await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.contents(), bundled);

    let installed = bundled.replace('\'', "\"");
    fs::write(&fixture.installed, &installed).unwrap();
    let output = fixture.repair().await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.contents(), installed);
}

#[tokio::test]
async fn requires_explicit_config_even_when_the_env_resolves_it() {
    let fixture = Fixture::new(OLD, NEW);
    let output = fixture.run(None, false).await;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--config"));
    assert_eq!(fixture.contents(), OLD);
}

#[tokio::test]
async fn equal_broker_is_a_noop_even_with_different_toml_spelling() {
    let installed = "[agent]\nnats_url = \"nats://remote-broker.example:\\u0034222\"\n";
    let fixture = Fixture::new(installed, NEW);
    #[cfg(windows)]
    let _locked = hold_without_delete_sharing(&fixture.installed);
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let original_inode = fs::metadata(&fixture.installed).unwrap().ino();
    let output = fixture.repair().await;
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(fixture.contents(), installed);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&fixture.installed).unwrap().ino(),
        original_inode
    );
}

#[tokio::test]
async fn invalid_bundled_config_does_not_touch_the_installed_config() {
    for bundled in [
        "[other]\nnats_url = 'nats://remote-broker.example:4222'\n[agent]\nid = 'local'\n",
        "[agent]\nnats_url = 4222\n",
        "[agent]\nnats_url = 'http://never_print_this_fixture_value'\n",
        "[agent]\nnats_url = 'nats://never_print_this_fixture_value@broker.example:4222'\n",
        "[agent]\nnats_url = 'nats://{{ vars.broker }}'\n",
        "[agent]\nnats_url = 'nats://remote-broker.example:4222'\n[local\nnever_print_this_fixture_value",
    ] {
        let fixture = Fixture::new(OLD, bundled);
        assert_safe_failure(fixture.repair().await);
        assert_eq!(fixture.contents(), OLD);
    }
}

#[tokio::test]
async fn malformed_or_missing_installed_setting_is_not_rewritten() {
    for installed in [
        "[agent]\nnats_url = 'nats://another-managed-broker.example:4222'\n",
        "[agent]\nnats_url = 'nats://127.0.0.1:4222'\n[local\nnever_print_this_fixture_value",
        "[agent]\nid = 'local'\n[other]\nnats_url = 'nats://127.0.0.1:4222'\n",
        "[agent]\nnats_url = ['nats://127.0.0.1:4222']\n",
    ] {
        let fixture = Fixture::new(installed, NEW);
        assert_safe_failure(fixture.repair().await);
        assert_eq!(fixture.contents(), installed);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn preserves_unix_owner_and_safe_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fixture = Fixture::new(OLD, NEW);
    fs::set_permissions(&fixture.installed, fs::Permissions::from_mode(0o640)).unwrap();
    let old = fs::metadata(&fixture.installed).unwrap();
    let output = fixture.repair().await;
    assert!(output.status.success(), "{:?}", output);
    let new = fs::metadata(&fixture.installed).unwrap();
    assert_eq!(
        (new.uid(), new.gid(), new.mode()),
        (old.uid(), old.gid(), old.mode())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_destination_symlink_even_when_the_broker_matches() {
    let fixture = Fixture::new(NEW, NEW);
    let symlink = fixture.dir.path().join("symlink.toml");
    std::os::unix::fs::symlink(&fixture.installed, &symlink).unwrap();
    assert_safe_failure(fixture.run(Some(&symlink), false).await);
    assert!(fs::symlink_metadata(symlink).unwrap().is_symlink());
    assert_eq!(fixture.contents(), NEW);
}

#[cfg(windows)]
fn hold_without_delete_sharing(path: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
#[tokio::test]
async fn replacement_failure_keeps_the_locked_install_unchanged() {
    let fixture = Fixture::new(OLD, NEW);
    let _locked = hold_without_delete_sharing(&fixture.installed);
    assert_safe_failure(fixture.preflight().await);
    assert_safe_failure(fixture.repair().await);
    assert_eq!(fixture.contents(), OLD);
    assert_eq!(fs::read_dir(fixture.dir.path()).unwrap().count(), 2);
}

#[cfg(windows)]
#[tokio::test]
async fn replacement_keeps_the_installed_dacl() {
    let fixture = Fixture::new(OLD, NEW);
    let icacls = |args: &[&str]| {
        let output = std::process::Command::new("icacls.exe")
            .arg(&fixture.installed)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    // Convert inherited permissions to explicit ones, so the installer
    // cannot pass this test by simply inheriting from the staging directory.
    icacls(&["/inheritancelevel:d"]);
    let before = icacls(&[]);
    let output = fixture.repair().await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.contents(), NEW);
    assert_eq!(icacls(&[]), before);
}
