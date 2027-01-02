//! #1721: the built-in command-key distribution job, end to end. A real debug
//! Agent holding no command key receives the job as the Backend scheduler
//! sends it (an ordinary signed command on its own subject) through a broker
//! running the users configuration, merges the key into its keyring, and its
//! next heartbeat reports the key. The same process throughout: no restart.
//!
//! The Agent's keyring is the debug-only `KANADE_TEST_COMMAND_KEYRING` file,
//! which the Agent reads and the job writes instead of the registry or
//! `/etc/kanade`, so the test needs neither root nor elevation.

use super::*;

use kanade_shared::command_key_distribution::{
    DistributedKey, JOB_ID, Readiness, classify, script_for, version_for,
};
use kanade_shared::signing::{Signer, fingerprint, generate_keypair, keyring_entry};
use kanade_shared::wire::Heartbeat;

const PC_ID: &str = "key-distribution-host";

/// The next heartbeat whose readiness for `signer`'s key is `want`.
async fn heartbeat_reaching(
    w: &mut Waiter,
    sub: &mut async_nats::Subscriber,
    signer: &Signer,
    want: Readiness,
) -> Heartbeat {
    let fp = fingerprint(&signer.verifying_key());
    loop {
        let m = next_message(w, sub).await;
        let hb: Heartbeat = serde_json::from_slice(&m.payload).expect("heartbeat decodes");
        let got = classify(hb.command_keys.as_deref(), signer.kid(), &fp);
        if got == want {
            return hb;
        }
        w.observed(format!("command_keys {:?} ({got:?})", hb.command_keys));
    }
}

#[tokio::test]
#[ignore = "requires nats-server in PATH"]
async fn an_agent_without_a_key_takes_the_distributed_key_without_a_restart() {
    if !common::nats_server_in_path() {
        assert!(!in_ci(), "nats-server is required in CI");
        eprintln!("skipping: nats-server not in PATH");
        return;
    }
    let broker = Broker::start(Auth::Users).await;
    let backend = RoleClient::open_with(&broker.url(), Role::Backend, None, false).await;
    kanade_shared::bootstrap::ensure_jetstream_resources(&backend.js)
        .await
        .unwrap();
    // A fast heartbeat so "the next heartbeat" is seconds away.
    backend
        .js
        .get_key_value("agent_config")
        .await
        .unwrap()
        .put(
            "global",
            Bytes::from_static(br#"{"heartbeat_interval":"1s"}"#),
        )
        .await
        .unwrap();

    let dir = TempDir::new().unwrap();
    // Absent: the Agent holds no key.
    let keyring = dir.path().join("command-keys.json");
    let config = dir.path().join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "[agent]\nid = '{PC_ID}'\nnats_url = '{}'\n\
             [log]\npath = '{}'\nlevel = 'info'\nkeep_days = 0\n",
            broker.url(),
            toml_path(&dir.path().join("agent.log")),
        ),
    )
    .unwrap();
    let mut heartbeats = backend
        .client
        .subscribe(format!("heartbeat.{PC_ID}"))
        .await
        .unwrap();
    backend.client.flush().await.unwrap();

    let mut cmd = Command::new(agent_exe());
    cmd.arg("--config")
        .arg(&config)
        .env("KANADE_AGENT_DATA_DIR", dir.path().join("data"))
        .env("KANADE_KLP_SOCKET_PATH", dir.path().join("agent.sock"))
        .env("KANADE_TEST_COMMAND_KEYRING", &keyring)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1");
    creds_env(&mut cmd, Role::Agent, false);
    let mut agent = Proc::spawn(cmd, "[agent-key]");
    let watch = || vec![broker.sentinel.clone(), agent.sentinel.clone()];

    let signer = Signer::new(generate_keypair().unwrap(), "backend-e2e");
    let mut w = Waiter::new(
        &AGENT_FIRST_HEARTBEAT,
        "a heartbeat holding no key",
        watch(),
    );
    heartbeat_reaching(&mut w, &mut heartbeats, &signer, Readiness::NoKey).await;
    w.done();

    // The job exactly as the Backend builds it, signed as the Backend signs
    // every command.
    let key: DistributedKey = serde_json::from_value(keyring_entry(
        signer.kid(),
        &signer.verifying_key(),
        "backend",
    ))
    .unwrap();
    let request_id = "key-distribution-request";
    let command: kanade_shared::Command = serde_json::from_value(serde_json::json!({
        "id": JOB_ID,
        "version": version_for(signer.kid(), &fingerprint(&signer.verifying_key())),
        "request_id": request_id,
        "exec_id": "key-distribution-exec",
        "shell": "powershell",
        "script": script_for(&key),
        "timeout_secs": 300,
        "jitter_secs": null,
    }))
    .unwrap();
    let body = serde_json::to_vec(&command).unwrap();
    let sig = signer.headers(&body, chrono::Utc::now().timestamp_millis());
    let mut headers = async_nats::HeaderMap::new();
    for (name, value) in [
        (kanade_shared::signing::SIG, sig.sig_b64),
        (kanade_shared::signing::SIG_KID, sig.kid),
        (kanade_shared::signing::SIG_ALG, sig.alg),
        (kanade_shared::signing::SIG_AT, sig.at_ms),
    ] {
        headers.insert(name, value.unwrap().as_str());
    }
    let mut results = backend
        .client
        .subscribe(kanade_shared::subject::results(request_id))
        .await
        .unwrap();
    backend.client.flush().await.unwrap();
    backend
        .client
        .publish_with_headers(
            kanade_shared::subject::commands_pc(PC_ID),
            headers,
            body.into(),
        )
        .await
        .unwrap();
    backend.client.flush().await.unwrap();

    let mut w = Waiter::new(&OPERATION, "the job's result", watch());
    let result: ExecResult =
        serde_json::from_slice(&next_message(&mut w, &mut results).await.payload).unwrap();
    w.done();
    assert_eq!(result.exit_code, 0, "{}\n{}", result.stdout, result.stderr);
    assert!(result.stdout.contains("added to"), "{}", result.stdout);

    let raw = std::fs::read_to_string(&keyring).unwrap();
    let ring: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
    assert_eq!(ring, vec![serde_json::to_value(&key).unwrap()]);

    let mut w = Waiter::new(&HEARTBEAT_CADENCE, "a heartbeat holding the key", watch());
    let hb = heartbeat_reaching(&mut w, &mut heartbeats, &signer, Readiness::Ready).await;
    w.done();
    assert_eq!(
        hb.command_keys,
        Some(vec![version_for(
            signer.kid(),
            &fingerprint(&signer.verifying_key())
        )])
    );
    assert!(agent.alive(), "the Agent restarted or died");
    agent.stop().await;
}
