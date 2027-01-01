//! Process-level tests for the managed publisher-trust CLI: real temporary
//! keys, a real temporary trust directory, real exit codes. No backend or NATS
//! is reachable (closed ports), proving the commands are local.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use base64::Engine;

fn seed() -> String {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).unwrap();
    base64::engine::general_purpose::STANDARD.encode(seed)
}

fn spawn_cli(args: &[&str]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_kanade"))
        .env("KANADE_NO_AUTOUPDATE", "1")
        .env_remove("KANADE_AUTH_TOKEN")
        .args([
            "--server",
            "nats://127.0.0.1:1",
            "--backend-url",
            "http://127.0.0.1:1",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn run(args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = spawn_cli(args);
    {
        let mut si = child.stdin.take().unwrap();
        if let Some(s) = stdin {
            si.write_all(s.as_bytes()).unwrap();
        }
    }
    child.wait_with_output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Fx {
    dir: tempfile::TempDir,
    root_secret: String,
    #[cfg(windows)]
    ntfs_store: Option<std::path::PathBuf>,
}

impl Fx {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            root_secret: seed(),
            #[cfg(windows)]
            ntfs_store: None,
        }
    }
    #[cfg(windows)]
    fn ntfs() -> Self {
        let mut fx = Self::new();
        let program_data = std::env::var_os("ProgramData").expect("fixture needs ProgramData");
        fx.ntfs_store = Some(
            std::path::PathBuf::from(program_data)
                .join(format!("kanade-cli-trust-test-{}", uuid::Uuid::new_v4())),
        );
        fx
    }
    fn p(&self, name: &str) -> String {
        self.dir
            .path()
            .canonicalize()
            .unwrap()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }
    fn store(&self) -> String {
        #[cfg(windows)]
        if let Some(path) = &self.ntfs_store {
            return path.to_str().unwrap().to_owned();
        }
        self.p("store")
    }
    fn root_record(&self) {
        let o = run(
            &["app", "trust-root-record", "--secret-stdin"],
            Some(&format!("{}\n", self.root_secret)),
        );
        assert!(o.status.success(), "{}", text(&o.stderr));
        std::fs::write(self.p("root.json"), o.stdout).unwrap();
    }
    /// Returns the publisher's JSON entry for a draft.
    fn publisher(&self, secret: &str) -> serde_json::Value {
        let o = run(
            &["app", "publisher-trust", "--secret-stdin"],
            Some(&format!("{secret}\n")),
        );
        assert!(o.status.success());
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        serde_json::json!({
            "key_id": v["key_id"], "public_key": v["public_key"],
            "not_before": now() - 3600, "not_after": now() + 86400 * 10
        })
    }
    fn sign_state(
        &self,
        name: &str,
        seq: u64,
        pubs: &[serde_json::Value],
        revoked: &[&str],
    ) -> Output {
        let draft = serde_json::json!({
            "trust_set_id": "fleet", "sequence": seq,
            "issued_at": now(), "not_after": now() + 86400 * 20,
            "publishers": pubs, "revoked": revoked
        });
        std::fs::write(self.p(&format!("{name}.draft")), draft.to_string()).unwrap();
        run(
            &[
                "app",
                "trust-state-sign",
                "--draft",
                &self.p(&format!("{name}.draft")),
                "--out",
                &self.p(name),
                "--secret-stdin",
            ],
            Some(&format!("{}\n", self.root_secret)),
        )
    }
    #[cfg(any(unix, windows))]
    fn apply(&self, name: &str) -> Output {
        run(
            &[
                "app",
                "trust-store-apply",
                "--dir",
                &self.store(),
                "--state",
                &self.p(name),
            ],
            None,
        )
    }
    #[cfg(any(unix, windows))]
    fn status(&self) -> String {
        let o = run(&["app", "trust-store-status", "--dir", &self.store()], None);
        assert!(o.status.success());
        text(&o.stdout)
    }
}

#[cfg(windows)]
impl Drop for Fx {
    fn drop(&mut self) {
        if let Some(path) = &self.ntfs_store
            && let Err(e) = std::fs::remove_dir_all(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not clean test directory: {e}");
        }
    }
}

#[cfg(windows)]
mod ntfs_contention {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::process::Child;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use kanade_shared::publisher_trust::{PublisherTrustStore, WallClock};

    struct ServiceClock {
        wall: u64,
        start: Instant,
        opened: AtomicBool,
    }

    impl WallClock for ServiceClock {
        fn unix_now(&self) -> u64 {
            if self.opened.swap(true, Ordering::Relaxed) {
                println!("WRITER LOCK HELD");
                wait_for_cli();
            }
            self.wall + self.start.elapsed().as_secs()
        }

        fn monotonic(&self) -> Duration {
            self.start.elapsed()
        }
    }

    fn wait_for_cli() {
        std::io::stdout().flush().unwrap();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "continue");
    }

    #[test]
    #[ignore = "child of cli_and_long_lived_process_share_the_writer_lock"]
    fn service_process() {
        let dir =
            std::env::var_os("KANADE_TEST_SERVICE_TRUST").expect("missing parent test fixture");
        let state = std::fs::read(std::env::var_os("KANADE_TEST_SERVICE_STATE").unwrap()).unwrap();
        let clock = Arc::new(ServiceClock {
            wall: now(),
            start: Instant::now(),
            opened: AtomicBool::new(false),
        });
        let store =
            PublisherTrustStore::open_windows_delivery(Some(PathBuf::from(dir)), clock).unwrap();
        assert_eq!(store.apply_synchronized(&state).unwrap().sequence, 2);
        println!("SERVICE COMMITTED");
        wait_for_cli();
        assert_eq!(store.status().state.unwrap().sequence, 3);
    }

    // Cleanup also terminates a child if a failed assertion leaves it waiting on stdin.
    struct TestProcess(Child);
    impl Drop for TestProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "requires elevated Windows on real local NTFS"]
    fn cli_and_long_lived_process_share_the_writer_lock() {
        let fx = Fx::ntfs();
        fx.root_record();
        let output = run(
            &[
                "app",
                "trust-store-provision",
                "--dir",
                &fx.store(),
                "--root-record",
                &fx.p("root.json"),
            ],
            None,
        );
        assert!(output.status.success(), "{}", text(&output.stderr));
        let publisher = fx.publisher(&seed());
        for (name, seq) in [("s1", 1), ("s2", 2), ("s3", 3)] {
            assert!(
                fx.sign_state(name, seq, std::slice::from_ref(&publisher), &[])
                    .status
                    .success()
            );
        }
        assert!(fx.apply("s1").status.success());

        let mut service = TestProcess(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ntfs_contention::service_process",
                    "--ignored",
                    "--nocapture",
                ])
                .env("KANADE_TEST_SERVICE_TRUST", fx.store())
                .env("KANADE_TEST_SERVICE_STATE", fx.p("s2"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let output = service.0.stdout.take().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let observe = |message: &str| {
            let end = Instant::now() + Duration::from_secs(15);
            loop {
                let line = receive
                    .recv_timeout(end.saturating_duration_since(Instant::now()))
                    .unwrap();
                if line == message {
                    break;
                }
            }
        };
        // Synchronization checks time once under the lock and once just
        // before rename. The parent controls both boundaries.
        observe("WRITER LOCK HELD");
        let mut cli = TestProcess(spawn_cli(&[
            "app",
            "trust-store-apply",
            "--dir",
            &fx.store(),
            "--state",
            &fx.p("s3"),
        ]));
        // Hold past the previous writer deadline; the first CLI must still
        // be waiting, not exit and require the operator to retry.
        std::thread::sleep(Duration::from_secs(3));
        assert!(cli.0.try_wait().unwrap().is_none());
        assert!(fx.status().contains("sequence 1"));
        writeln!(service.0.stdin.as_mut().unwrap(), "continue").unwrap();
        observe("WRITER LOCK HELD");
        writeln!(service.0.stdin.as_mut().unwrap(), "continue").unwrap();
        observe("SERVICE COMMITTED");
        assert!(cli.0.wait().unwrap().success());
        // The service's status rereads the CLI update; let its status clock run.
        writeln!(service.0.stdin.as_mut().unwrap(), "continue\ncontinue").unwrap();
        assert!(service.0.wait().unwrap().success());
        reader.join().unwrap();
        assert!(fx.status().contains("sequence 3"));
    }
}

#[cfg(windows)]
#[test]
fn provision_rejects_relative_paths_without_creating_storage() {
    let fx = Fx::new();
    fx.root_record();
    let dir = format!("kanade-relative-test-{}", uuid::Uuid::new_v4());
    let output = run(
        &[
            "app",
            "trust-store-provision",
            "--dir",
            &dir,
            "--root-record",
            &fx.p("root.json"),
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("delivery path must be absolute"));
    assert!(!std::path::Path::new(&dir).exists());
}

#[cfg(not(any(unix, windows)))]
#[test]
fn unsupported_store_provision_fails_without_creating_storage() {
    let fx = Fx::new();
    fx.root_record();
    let output = run(
        &[
            "app",
            "trust-store-provision",
            "--dir",
            &fx.store(),
            "--root-record",
            &fx.p("root.json"),
        ],
        None,
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("unsupported on this platform"));
    assert!(!std::path::Path::new(&fx.store()).exists());
}

#[cfg(any(unix, windows))]
#[cfg_attr(windows, ignore = "requires elevated Windows on real local NTFS")]
#[test]
fn provision_apply_status_and_rollback_refusal() {
    #[cfg(unix)]
    let fx = Fx::new();
    #[cfg(windows)]
    let fx = Fx::ntfs();
    let (pa, pb) = (seed(), seed());
    let (ea, eb) = (fx.publisher(&pa), fx.publisher(&pb));

    // Nothing pinned yet: apply must refuse, not bootstrap from the state.
    assert!(
        fx.sign_state("s1", 1, std::slice::from_ref(&ea), &[])
            .status
            .success()
    );
    let o = fx.apply("s1");
    assert_eq!(o.status.code(), Some(1));
    assert!(fx.status().contains("health:  no-root"));

    fx.root_record();
    let prov = |dir: &str| {
        run(
            &[
                "app",
                "trust-store-provision",
                "--dir",
                dir,
                "--root-record",
                &fx.p("root.json"),
            ],
            None,
        )
    };
    let o = prov(&fx.store());
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        prov(&fx.store()).status.success(),
        "identical re-pin is idempotent"
    );

    // A different root cannot replace the pinned one.
    let other = Fx::new();
    other.root_record();
    let o = run(
        &[
            "app",
            "trust-store-provision",
            "--dir",
            &fx.store(),
            "--root-record",
            &other.p("root.json"),
        ],
        None,
    );
    assert_eq!(o.status.code(), Some(1));

    assert!(fx.apply("s1").status.success());
    let st = fx.status();
    assert!(st.contains("health:  ok"), "{st}");
    assert!(st.contains(ea["key_id"].as_str().unwrap()));

    // Rotate: both active, then revoke the old key.
    assert!(
        fx.sign_state("s2", 2, &[ea.clone(), eb.clone()], &[])
            .status
            .success()
    );
    assert!(fx.apply("s2").status.success());
    let revoked = ea["key_id"].as_str().unwrap().to_owned();
    assert!(
        fx.sign_state("s3", 3, std::slice::from_ref(&eb), &[&revoked])
            .status
            .success()
    );
    assert!(fx.apply("s3").status.success());
    assert!(fx.status().contains(&format!("revoked: {revoked}")));

    // Replaying older states is rejected and changes nothing.
    assert_eq!(fx.apply("s2").status.code(), Some(1));
    assert_eq!(fx.apply("s1").status.code(), Some(1));
    assert!(fx.status().contains("sequence 3"));

    // A state signed by a different root key is not accepted.
    let forger = Fx::new();
    let draft = serde_json::json!({
        "trust_set_id":"fleet","sequence":9,"issued_at":now(),"not_after":now()+86400,
        "publishers":[ea],"revoked":[]
    });
    std::fs::write(fx.p("f.draft"), draft.to_string()).unwrap();
    let o = run(
        &[
            "app",
            "trust-state-sign",
            "--draft",
            &fx.p("f.draft"),
            "--out",
            &fx.p("forged"),
            "--secret-stdin",
        ],
        Some(&format!("{}\n", forger.root_secret)),
    );
    assert!(o.status.success());
    assert_eq!(fx.apply("forged").status.code(), Some(1));
    assert!(fx.status().contains("sequence 3"));

    // No secret ever shows up in any output.
    for s in [&pa, &pb, &fx.root_secret] {
        assert!(!fx.status().contains(s.as_str()));
    }
}

#[test]
fn sign_refuses_overwrite_and_bad_drafts() {
    let fx = Fx::new();
    let e = fx.publisher(&seed());
    assert!(
        fx.sign_state("s1", 1, std::slice::from_ref(&e), &[])
            .status
            .success()
    );
    assert_eq!(
        fx.sign_state("s1", 1, std::slice::from_ref(&e), &[])
            .status
            .code(),
        Some(1)
    );
    // Duplicate publisher and sequence 0 are rejected before any key is read.
    assert_eq!(
        fx.sign_state("d", 1, &[e.clone(), e.clone()], &[])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(fx.sign_state("z", 0, &[e], &[]).status.code(), Some(1));
}
