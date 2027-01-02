//! #1726: a real **release** Agent, running as root, installs, updates and
//! recovers the admin CLI in the real production roots (`/usr/local/bin/kanade`
//! and the platform's state and lock directories), through a disposable NATS
//! 2.14.3 broker with the installer-rendered users configuration and test-only
//! keys. The packages carry two unmodified official CLI releases, pinned and
//! verified by the harness (`KANADE_E2E_CLI_{OLD,NEW}_{ARCHIVE,VERSION}`); only
//! the command-signing key that approves them is test-only.
//!
//! These tests change the host, so they refuse to run anywhere that is not a
//! GitHub-hosted disposable runner. `scripts/ci/typed_deploy_production.py`
//! checks the runner and runs them with `--ignored --test-threads=1`, insists
//! that every required test ran, and removes what they left. On Linux x86_64
//! and macOS arm64 the release Backend also drives a signed API deployment
//! using that same broker configuration, dispatched by the real
//! `kanade deploy apply` binary. Nothing here is a production host, key or
//! broker.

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
    let ((old, _), (new, _)) = (load_release("OLD"), load_release("NEW"));
    assert_ne!(old.pkg.binary, new.pkg.binary, "two different releases");
    (old, new)
}

fn load_release(which: &str) -> (Release, String) {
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
    (
        Release {
            pkg: package_from(&version, archive, binary),
            version,
        },
        path,
    )
}

/// The host for one test: proven disposable, and cleaned again afterwards.
struct Host {
    created: Vec<PathBuf>,
}

impl Host {
    fn claim() -> Self {
        if cfg!(debug_assertions) {
            panic!("this test needs a release Agent");
        }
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

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), target_os = "macos"))]
mod api {
    use super::super::typed_deploy::{
        PRODUCTION_KEYRING, PRODUCTION_SCRATCH, cli_plan, production_data_parent, users_conf,
    };
    use super::*;
    use kanade_shared::deployment_artifacts::{delivered, read_info};
    use kanade_shared::signing::{encode_secret, generate_keypair, keyring_entry};
    use serde_json::{Value, json};
    use std::os::unix::fs::OpenOptionsExt;

    const ELIGIBLE: &str = "typed-api-eligible";
    const INCAPABLE: &str = "typed-api-incapable";
    const KEYLESS: &str = "typed-api-keyless";
    const KID: &str = "backend-production-api";

    /// The release Agent reads the fixed keyring. Never overwrite an existing
    /// file, and remove only the file this test created.
    struct CommandKeyring;

    impl CommandKeyring {
        fn provision(key: &ed25519_dalek::VerifyingKey) -> Self {
            let path = Path::new(PRODUCTION_KEYRING);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(path)
                .expect("this hosted runner must not have a command keyring");
            let cleanup = Self;
            serde_json::to_writer(file, &json!([keyring_entry(KID, key, "hosted fixture")]))
                .unwrap();
            cleanup
        }
    }

    impl Drop for CommandKeyring {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(PRODUCTION_KEYRING);
        }
    }

    async fn api_json(
        fleet: &Fleet,
        method: &str,
        path: &str,
        body: Option<&Value>,
        expected: u16,
    ) -> Value {
        let (status, response) = match body {
            Some(body) => {
                fleet
                    .api(method, path, Some("application/json"), &body.to_string())
                    .await
            }
            None => fleet.api(method, path, None, "").await,
        };
        assert_eq!(status, expected, "{method} {path}: {response}");
        serde_json::from_str(&response).expect("expected API JSON response")
    }

    async fn publish_artifact(fleet: &Fleet, dir: &Path, pkg: &Package, archive: &str) {
        let manifest = dir.join("manifest.json");
        std::fs::write(&manifest, &pkg.manifest).unwrap();
        let metadata = json!({
            "identity": pkg.spec.artifact_identity,
            "integrity": {
                "sha256": pkg.spec.artifact_sha256,
                "size_bytes": pkg.spec.artifact_size_bytes
            },
        });
        let mut curl = Command::new("curl");
        curl.args(["--disable", "--silent", "--show-error", "--noproxy", "*"])
            .args([
                "--header",
                &format!(
                    "Authorization: Bearer {}",
                    fleet.api_token.as_deref().unwrap()
                ),
            ])
            .args(["--write-out", "\n%{http_code}"])
            .args(["--form-string", &format!("metadata={metadata}")])
            .args(["--form", &format!("manifest=@{}", manifest.display())])
            .args(["--form", &format!("file=@{archive}")])
            .arg(format!(
                "http://127.0.0.1:{}/api/app-artifacts",
                fleet.http_port
            ))
            .kill_on_drop(true);
        let out = guarded(
            &OPERATION,
            "publish the release archive through HTTP",
            fleet.watch(),
            curl.output(),
        )
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let (body, status) = stdout.rsplit_once('\n').unwrap();
        assert_eq!(status, "200", "artifact publication: {body}");
        let published: Value = serde_json::from_str(body).unwrap();
        assert_eq!(published["integrity"], metadata["integrity"]);
        assert_eq!(
            published["manifest_sha256"],
            json!(pkg.spec.manifest_sha256)
        );
        // The exact registered bytes are read back through the public API.
        let (status, document) = fleet
            .api(
                "GET",
                &format!(
                    "/api/app-artifacts/{}/manifest",
                    pkg.spec.package_object_key
                ),
                None,
                "",
            )
            .await;
        assert_eq!(status, 200, "artifact manifest: {document}");
        assert_eq!(document.as_bytes(), pkg.manifest.as_slice());
    }

    /// How a target Agent is expected to come up.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Target {
        /// Holds the command key, no `[typed_deploy]` section: advertises.
        Keyed,
        /// Holds the command key, `[typed_deploy] enabled = false`: refuses.
        Disabled,
        /// No command key, no `[typed_deploy]` section: refuses.
        Keyless,
    }

    async fn start_target(fleet: &mut Fleet, work: &Path, data: &Path, pc: &str, target: Target) {
        let dir = work.join(pc);
        let config = dir.join("agent.toml");
        let section = match target {
            Target::Disabled => "[typed_deploy]\nenabled = false\n",
            Target::Keyed | Target::Keyless => "",
        };
        std::fs::write(
            &config,
            format!(
                "[agent]\nid = '{pc}'\nnats_url = '{}'\n\
                 [log]\npath = {:?}\nlevel = 'info'\nkeep_days = 0\n{section}",
                fleet.dial_url,
                dir.join("agent.log"),
            ),
        )
        .unwrap();
        let mut cmd = Command::new(agent_exe());
        cmd.arg("--config")
            .arg(config)
            .env("KANADE_AGENT_DATA_DIR", data.join(pc))
            .env("KANADE_KLP_SOCKET_PATH", dir.join("agent.sock"))
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1");
        creds_env(&mut cmd, Role::Agent, false);
        assert!(fleet.agent.is_none());
        fleet.agent = Some(Proc::spawn(cmd, "[agent-production-api]"));

        // Each case is told apart by what its Agent logs and reports: the
        // disabled one never installs the gate, the keyless one does but
        // reports no typed command key, so neither advertises a handler.
        let (logged, keyed) = match target {
            Target::Keyed => ("typed deployment enabled", true),
            Target::Disabled => ("typed deployment disabled by configuration", true),
            Target::Keyless => ("typed deployment enabled", false),
        };
        let path = format!("/api/agents/{pc}");
        let seen = std::cell::Cell::new(false);
        wait_until(
            Waiter::new(&CATCH_UP, "project target heartbeat", fleet.watch()),
            || async {
                if fleet
                    .agent
                    .as_ref()
                    .unwrap()
                    .sentinel
                    .tail()
                    .contains(logged)
                {
                    seen.set(true);
                }
                if !seen.get() {
                    return Err(format!("agent log lacks {logged:?}"));
                }
                let (status, body) = fleet.api("GET", &path, None, "").await;
                if status == 200 {
                    let view: Value = serde_json::from_str(&body).unwrap();
                    let capabilities = &view["deploy_capabilities"];
                    let keys = capabilities["typed_command_keys"].as_array();
                    let handlers = capabilities["handlers"].as_array();
                    if view["pc_id"] == pc
                        && view["last_heartbeat"].is_string()
                        && keys.is_some_and(|keys| keys.is_empty() != keyed)
                        && handlers.is_some_and(|h| h.is_empty() != (target == Target::Keyed))
                    {
                        return Ok(());
                    }
                }
                Err(format!("GET {path}: {status} {body}"))
            },
        )
        .await;
    }

    /// Dispatching an approved plan to a target that does not advertise is
    /// refused before anything is sent: the plan is left as it was.
    async fn assert_refused(fleet: &Fleet, plan_id: &str, target: &str, plan: &Value) {
        let path = format!("/api/deploy-plans/{plan_id}");
        let (status, body) = fleet
            .api(
                "POST",
                &format!("{path}/dispatch"),
                Some("application/json"),
                &dispatch_request(plan, target).to_string(),
            )
            .await;
        assert_eq!(status, 422, "{target} must be refused: {body}");
        let after = api_json(fleet, "GET", &path, None, 200).await;
        assert_eq!(after["state"], "approved");
        assert_eq!(after["revision"], plan["revision"]);
        assert_eq!(after["applied_targets"], json!([]));
        assert!(after["dispatch"].is_null(), "{after}");
        assert!(!Path::new(INSTALL).exists());
    }

    async fn approve(fleet: &Fleet, plan_id: &str, target: &str, pkg: &Package) -> Value {
        let now = chrono::Utc::now().timestamp();
        let (job, plan) = cli_plan(&pkg.spec, plan_id, target, now);
        let digest = job.deploy_authorization.as_ref().unwrap().plan_digest;
        let created = api_json(
            fleet,
            "POST",
            "/api/deploy-plans",
            Some(&json!({
                "plan_id": plan_id, "plan_digest": digest, "job": job,
                "artifact": plan.artifact, "targets": plan.targets,
                "not_before": plan.not_before, "expires_at": plan.expires_at,
                "execution_policy": plan.execution_policy,
            })),
            201,
        )
        .await;
        assert_eq!(created["state"], "pending");
        assert_eq!(created["plan_digest"], json!(digest));
        let approved = api_json(
            fleet,
            "POST",
            &format!("/api/deploy-plans/{plan_id}/approve"),
            Some(&json!({"plan_digest": digest, "revision": created["revision"]})),
            200,
        )
        .await;
        assert_eq!(approved["state"], "approved");
        approved
    }

    fn dispatch_request(plan: &Value, pc: &str) -> Value {
        json!({"plan_digest": plan["plan_digest"], "revision": plan["revision"], "targets": [pc]})
    }

    /// `kanade deploy apply --yes --json` as the operator, through the CLI
    /// binary this workspace built — never the `kanade` the deployment
    /// installs into `/usr/local/bin`.
    async fn cli_apply(fleet: &Fleet, plan_id: &str) -> std::process::Output {
        let mut cmd = Command::new(exe("kanade"));
        cmd.args(["deploy", "apply", plan_id, "--yes", "--json"])
            .env(
                "KANADE_BACKEND_URL",
                format!("http://127.0.0.1:{}", fleet.http_port),
            )
            .env("KANADE_AUTH_TOKEN", fleet.api_token.as_deref().unwrap())
            .env("KANADE_NO_AUTOUPDATE", "1")
            .env("RUST_LOG", "error")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        guarded(
            &CATCH_UP,
            "kanade deploy apply to report the installation result",
            fleet.watch(),
            cmd.output(),
        )
        .await
        .expect("run kanade deploy apply")
    }

    #[tokio::test]
    #[ignore = "changes the host: run by scripts/ci/typed_deploy_production.py on a hosted runner"]
    async fn the_release_api_refuses_an_incapable_target_and_verifies_a_real_install() {
        let _host = Host::claim();
        let (release, archive) = load_release("NEW");
        let pkg = &release.pkg;
        let work = TempDir::new_in(PRODUCTION_SCRATCH).unwrap();
        let data = production_data_parent();
        let dir = work.path();

        for pc in [ELIGIBLE, INCAPABLE, KEYLESS] {
            std::fs::create_dir(dir.join(pc)).unwrap();
        }

        let command_key = generate_keypair().unwrap();
        let broker =
            Broker::start_with_users_conf(Auth::Users, &users_conf(Placement::Production)).await;
        assert_eq!(broker.monitor("/varz").await["version"], "2.14.3");
        let mut fleet = Fleet::with_broker(broker, false, None).with_pc_id(ELIGIBLE);
        fleet.api_token = Some(uuid::Uuid::new_v4().to_string());
        let mut backend = fleet.backend_command("");
        backend
            .env("KANADE_COMMAND_SIGNING_KEY", encode_secret(&command_key))
            .env("KANADE_COMMAND_SIGNING_KID", KID)
            .env("KANADE_TYPED_DEPLOY_DISPATCH", "enabled")
            .env("KANADE_APP_ARTIFACT_PUBLICATION", "backend-exclusive")
            .env("KANADE_DEPLOYMENT_ARTIFACT_DELIVERY", "enabled")
            .env("KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES", "67108864");
        fleet.start_backend_command(backend).await;
        publish_artifact(&fleet, dir, pkg, &archive).await;

        // A live release Agent without any command key: it reports no typed
        // command key and advertises no handler. Its approved plan is also
        // what gives the delivery worker a reason to copy the artifact.
        start_target(&mut fleet, dir, data.path(), KEYLESS, Target::Keyless).await;
        let keyless = approve(&fleet, "keyless-cli", KEYLESS, pkg).await;

        // Prove delivery is ready before testing the target refusals: a
        // missing artifact must not satisfy the expected 422. This is the
        // real worker's copy from the API publication, not a fixture seed.
        let backend_role = fleet.role(Role::Backend).await;
        let key = &pkg.spec.package_object_key;
        wait_until(
            Waiter::new(
                &CATCH_UP,
                "approved release is ready for Agent delivery",
                fleet.watch(),
            ),
            || async {
                let info = read_info(&backend_role.client, key)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or("no delivered object")?;
                let record = delivered(&info, key).map_err(|e| e.to_string())?;
                if record.manifest.sha256 != pkg.spec.manifest_sha256 {
                    return Err("incorrect delivered manifest digest".into());
                }
                Ok(())
            },
        )
        .await;

        assert_refused(&fleet, "keyless-cli", KEYLESS, &keyless).await;
        fleet.stop_agent().await;

        // With the command key, `[typed_deploy] enabled = false` still
        // refuses on the host.
        let _keyring = CommandKeyring::provision(&command_key.verifying_key());
        start_target(&mut fleet, dir, data.path(), INCAPABLE, Target::Disabled).await;
        let disabled = approve(&fleet, "refused-cli", INCAPABLE, pkg).await;
        assert_refused(&fleet, "refused-cli", INCAPABLE, &disabled).await;
        fleet.stop_agent().await;

        // The command key and no configuration: accepted.
        start_target(&mut fleet, dir, data.path(), ELIGIBLE, Target::Keyed).await;
        let eligible_id = "eligible-cli";
        let eligible_path = format!("/api/deploy-plans/{eligible_id}");
        let eligible = approve(&fleet, eligible_id, ELIGIBLE, pkg).await;

        let dispatch_path = format!("{eligible_path}/dispatch");
        let request = dispatch_request(&eligible, ELIGIBLE);
        assert_eq!(
            http_request(
                fleet.http_port,
                "POST",
                &dispatch_path,
                Some("application/json"),
                &request.to_string()
            )
            .await
            .0,
            401
        );
        // The real CLI dispatches the approved plan and waits for the result
        // while a concurrent API dispatch of the same plan races it; both
        // must name the same execution.
        let (cli, concurrent) = tokio::join!(
            cli_apply(&fleet, eligible_id),
            api_json(&fleet, "POST", &dispatch_path, Some(&request), 202),
        );
        assert!(
            cli.status.success(),
            "kanade deploy apply failed: {}\n{}",
            String::from_utf8_lossy(&cli.stderr),
            String::from_utf8_lossy(&cli.stdout)
        );
        let applied_by_cli: Value =
            serde_json::from_slice(&cli.stdout).expect("one JSON document on stdout");
        assert_eq!(applied_by_cli["apply"]["outcome"], "installed_verified");
        assert_eq!(applied_by_cli["apply"]["approved_by_this_run"], false);
        assert_eq!(applied_by_cli["dispatch"]["status"], "installed_verified");
        assert_eq!(applied_by_cli["deployment_verified"], true);
        assert_eq!(applied_by_cli["apply"]["exec_id"], concurrent["exec_id"]);
        assert_eq!(applied_by_cli["dispatch"]["exec_id"], concurrent["exec_id"]);
        let exec_id = concurrent["exec_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap();
        let execution_path = format!("/api/executions/{exec_id}");
        let expected_binary = sha(&pkg.binary);
        wait_until(
            Waiter::new(&CATCH_UP, "on-time installation result", fleet.watch()),
            || async {
                let (status, body) = fleet.api("GET", &execution_path, None, "").await;
                if status != 200 {
                    return Err(format!("GET {execution_path}: {status} {body}"));
                }
                let execution: Value = serde_json::from_str(&body).unwrap();
                let dispatch = &execution["dispatch"];
                match dispatch["status"].as_str() {
                    Some("installed_verified") => {}
                    Some("failed" | "revoked") => panic!("deployment did not succeed: {dispatch}"),
                    _ => return Err(dispatch.to_string()),
                }
                assert_eq!(dispatch["exec_id"], exec_id);
                let targets = dispatch["targets"].as_array().unwrap();
                assert_eq!(targets.len(), 1);
                let target = &targets[0];
                assert_eq!(target["pc_id"], ELIGIBLE);
                assert_eq!(target["no_answer_before_deadline"], false);
                let terminal = &target["terminal"];
                assert_eq!(terminal["status"], "installed_verified");
                assert_eq!(terminal["late"], false);
                assert_eq!(terminal["version"], release.version.as_str());
                assert_eq!(terminal["binary_sha256"], expected_binary.as_str());
                assert!(
                    terminal["recorded_at"].as_i64().unwrap()
                        < 1000 * dispatch["deadline"].as_i64().unwrap(),
                    "{dispatch}"
                );
                Ok(())
            },
        )
        .await;

        let applied = api_json(&fleet, "GET", &eligible_path, None, 200).await;
        assert_eq!(applied["applied_targets"], json!([ELIGIBLE]));
        assert_eq!(applied["dispatch"]["status"], "installed_verified");
        let repeated = api_json(&fleet, "POST", &dispatch_path, Some(&request), 202).await;
        assert_eq!(repeated["exec_id"], exec_id);
        for (plan_id, refused) in [("keyless-cli", &keyless), ("refused-cli", &disabled)] {
            let path = format!("/api/deploy-plans/{plan_id}");
            let denied = api_json(&fleet, "GET", &path, None, 200).await;
            assert_eq!(denied["applied_targets"], json!([]));
            assert_eq!(denied["revision"], refused["revision"]);
        }
        assert_eq!(live(), pkg.binary);
        assert_eq!(receipt_binary(), expected_binary);
        runs(&release.version);
        assert_kanade_owned();
        fleet.stop_agent().await;
    }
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
