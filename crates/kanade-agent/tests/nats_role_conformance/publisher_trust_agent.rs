use super::*;

pub(super) const PRIMARY: &str = "kanade-agent/trust-host";
pub(super) const AUXILIARY: &str = "kanade-agent";
const SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
));

#[cfg(windows)]
#[path = "publisher_trust_windows.rs"]
mod windows;

pub(super) fn start_agent(url: &str, dir: &Path, store: &Path, enabled: bool) -> Proc {
    start_named_agent("trust-host", url, dir, store, enabled)
}

pub(super) fn start_named_agent(
    id: &str,
    url: &str,
    dir: &Path,
    store: &Path,
    enabled: bool,
) -> Proc {
    let config = dir.join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "[agent]\nid = '{id}'\nnats_url = '{url}'\n\
             [log]\npath = {:?}\nlevel = 'info'\nkeep_days = 0\n\
             [publisher_trust_sync]\nenabled = {enabled}\nstore_dir = {:?}\n",
            dir.join("agent.log"),
            store,
        ),
    )
    .unwrap();
    let mut cmd = Command::new(agent_exe());
    cmd.arg("--config")
        .arg(config)
        .env("KANADE_AGENT_DATA_DIR", dir.join("data"))
        .env("KANADE_KLP_SOCKET_PATH", dir.join("agent.sock"))
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1");
    creds_env(&mut cmd, Role::Agent, false);
    Proc::spawn(cmd, "[agent-trust]")
}

async fn wait_for_log(broker: &Broker, agent: &Proc, fields: &[&str]) {
    wait_until(
        Waiter::new(
            &OPERATION,
            &fields.join(" "),
            vec![broker.sentinel.clone(), agent.sentinel.clone()],
        ),
        || async {
            let log = agent.sentinel.tail();
            if log
                .lines()
                .any(|line| fields.iter().all(|field| line.contains(field)))
            {
                Ok(())
            } else {
                Err(log)
            }
        },
    )
    .await;
}

pub(super) async fn agent_connections(broker: &Broker, state: &str) -> Vec<(String, String, u64)> {
    broker
        .monitor(&format!("/connz?auth=1&state={state}"))
        .await["connections"]
        .as_array()
        .expect("broker connection list")
        .iter()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            name.starts_with("kanade-agent").then(|| {
                (
                    name.to_owned(),
                    row["authorized_user"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    row["cid"].as_u64().unwrap(),
                )
            })
        })
        .collect()
}

pub(super) async fn assert_only_primary(broker: &Broker, previous_auxiliary: &[u64]) -> u64 {
    let open = agent_connections(broker, "open").await;
    assert!(
        matches!(open.as_slice(), [(name, user, _)] if name == PRIMARY && user == "agent"),
        "expected only the authenticated primary connection: {open:?}"
    );
    // Include closed sockets: a failed or short-lived read must not disappear
    // from the observation by closing its auxiliary connection.
    for (name, _, cid) in agent_connections(broker, "any").await {
        assert!(
            name == PRIMARY || previous_auxiliary.contains(&cid),
            "unexpected auxiliary connection: {name} (cid={cid})"
        );
    }
    open[0].2
}

#[tokio::test]
#[ignore = "requires pinned nats-server 2.14.3 in PATH"]
async fn disabled_or_unsupported_leaves_only_the_primary_connection() {
    let broker = Broker::start_with_users_conf(Auth::Users, &trust_sync_users_conf()).await;
    let _writer = trust_stream_writer(&broker).await;
    let dir = TempDir::new().unwrap();
    let store = dir.path().join("unprovisioned");
    let mut agent = start_agent(&broker.url(), dir.path(), &store, !SUPPORTED);
    // With no script bucket, this command loop log is emitted after the
    // publisher-trust startup decision, unlike the first heartbeat.
    wait_for_log(&broker, &agent, &["version-pinning skipped"]).await;
    if !SUPPORTED {
        wait_for_log(&broker, &agent, &["unsupported_platform"]).await;
    }
    assert_only_primary(&broker, &[]).await;
    agent.stop().await;
    assert!(!store.exists());
    assert!(
        !agent
            .sentinel
            .tail()
            .lines()
            .any(|line| { line.contains("publisher trust sync") && line.contains("result=") })
    );
    assert!(
        !agent_connections(&broker, "any")
            .await
            .iter()
            .any(|(name, _, _)| name == AUXILIARY)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use kanade_shared::package_manifest::PublisherSigningKey;
    use kanade_shared::publisher_trust::{
        PublisherTrustStore, TrustRoot, TrustStateClaims, sign_trust_state,
    };
    use std::os::unix::fs::PermissionsExt;

    async fn publish(writer: &RoleClient, state: &[u8]) {
        let ack = writer
            .js
            .publish(TRUST_KEY, Bytes::copy_from_slice(state))
            .await
            .unwrap()
            .await
            .unwrap();
        assert_eq!(ack.stream, kanade_shared::publisher_trust_broker::STREAM);
    }

    fn assert_readback(path: &Path, sequence: u64, expected: &[u8]) {
        let snapshot = PublisherTrustStore::open_system(path)
            .publication_snapshot()
            .unwrap();
        assert_eq!(snapshot.sequence, sequence);
        assert_eq!(snapshot.canonical_bytes, expected);
    }

    async fn wait_for_new_primary(broker: &Broker, agent: &Proc, old: u64) {
        wait_until(
            Waiter::new(
                &RECONNECT,
                "new primary connection after proxy cut",
                vec![broker.sentinel.clone(), agent.sentinel.clone()],
            ),
            || async {
                let rows = agent_connections(broker, "open").await;
                if rows
                    .iter()
                    .any(|(name, user, cid)| name == PRIMARY && user == "agent" && *cid != old)
                {
                    Ok(())
                } else {
                    Err(format!(
                        "old primary {old}, open agent connections: {rows:?}"
                    ))
                }
            },
        )
        .await;
    }

    async fn connection_ids(broker: &Broker) -> (u64, u64) {
        let mut rows = agent_connections(broker, "open").await;
        rows.sort_unstable();
        let [
            (auxiliary, aux_user, auxiliary_cid),
            (primary, primary_user, primary_cid),
        ] = rows.as_slice()
        else {
            panic!("expected a primary and an auxiliary connection: {rows:?}");
        };
        assert_eq!(
            (auxiliary.as_str(), aux_user.as_str()),
            (AUXILIARY, "agent")
        );
        assert_eq!(
            (primary.as_str(), primary_user.as_str()),
            (PRIMARY, "agent")
        );
        (*primary_cid, *auxiliary_cid)
    }

    #[tokio::test]
    #[ignore = "requires pinned nats-server 2.14.3 in PATH"]
    async fn reconnect_checks_the_store_and_commits_without_backend() {
        let mut broker = Broker::start_with_users_conf(Auth::Users, &trust_sync_users_conf()).await;
        let writer = trust_stream_writer(&broker).await;
        let proxy = Proxy::start(broker.port).await;
        let dir = TempDir::new().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().canonicalize().unwrap().join("trust");
        let store = PublisherTrustStore::open_system(&path);
        let key = PublisherSigningKey::from_seed([9; 32]);
        let root = TrustRoot::from_signing_key(&key).to_root_json();
        let now = chrono::Utc::now().timestamp() as u64;
        let signed = |sequence| {
            let claims = TrustStateClaims::new(
                "fixture".into(),
                sequence,
                now - 60,
                now + 3600,
                vec![],
                vec![],
            )
            .unwrap();
            sign_trust_state(&claims, &key)
        };
        let next = signed(2);
        publish(&writer, &next).await;

        let agent = start_agent(
            &format!("nats://127.0.0.1:{}", proxy.port),
            dir.path(),
            &path,
            true,
        );
        wait_for_log(&broker, &agent, &["publisher trust sync", "no_pin"]).await;
        let primary = assert_only_primary(&broker, &[]).await;
        assert!(!path.exists());

        store.provision_root(&root).unwrap();
        store.apply(&signed(1)).unwrap();
        proxy.cut();
        wait_for_new_primary(&broker, &agent, primary).await;
        wait_for_log(&broker, &agent, &["durable_advanced", "sequence=2"]).await;
        assert_readback(&path, 2, &next);
        let (primary, auxiliary) = connection_ids(&broker).await;

        // Leave a valid successor available throughout both faults, then
        // disconnect the fixture writer before asking the Agent to recover.
        let latest = signed(3);
        publish(&writer, &latest).await;
        writer.client.drain().await.unwrap();
        drop(writer);

        let pin = path.join("root.json");
        let baseline = path.join("state.json");
        let saved = path.join("saved-state.json");
        let committed = std::fs::read(&baseline).unwrap();
        std::fs::write(&pin, b"invalid pin").unwrap();
        proxy.cut();
        wait_for_new_primary(&broker, &agent, primary).await;
        wait_for_log(&broker, &agent, &["publisher trust sync", "invalid_store"]).await;
        let primary = assert_only_primary(&broker, &[auxiliary]).await;
        assert_eq!(std::fs::read(&baseline).unwrap(), committed);
        assert_eq!(std::fs::read(&pin).unwrap(), b"invalid pin");

        std::fs::rename(&baseline, &saved).unwrap();
        std::fs::write(&pin, &root).unwrap();
        proxy.cut();
        wait_for_new_primary(&broker, &agent, primary).await;
        wait_for_log(&broker, &agent, &["publisher trust sync", "no_baseline"]).await;
        let primary = assert_only_primary(&broker, &[auxiliary]).await;
        assert!(!baseline.exists());

        std::fs::rename(&saved, &baseline).unwrap();
        proxy.cut();
        wait_for_new_primary(&broker, &agent, primary).await;
        wait_for_log(&broker, &agent, &["durable_advanced", "sequence=3"]).await;
        assert_ne!(connection_ids(&broker).await.1, auxiliary);
        // Let the worker drain and the instrumented Agent flush its profile.
        let mut child = agent.sentinel.take().expect("running trust Agent");
        let pid = child.id().expect("trust Agent pid") as libc::pid_t;
        // SAFETY: the child handle keeps the PID assigned until it is reaped.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("trust Agent did not shut down")
            .expect("wait for trust Agent");
        assert!(status.success(), "trust Agent exited with {status}");
        broker.stop().await;
        assert_readback(&path, 3, &latest);
    }
}
