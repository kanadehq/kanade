//! Typed deployment intake, ledger and reporting. The installer runs are in
//! `native_install::tests::typed_deploy`, beside its fixtures.

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use kanade_shared::config::{PublisherTrustDeliverySection, TypedDeploySection};
use kanade_shared::signing::{SigHeaders, Signer};
use kanade_shared::typed_operation::TypedOperation;
use kanade_shared::wire::{EXIT_TYPED_ACCEPTED, ExecResult, MAX_TYPED_ENVELOPE_BYTES};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::admission_ledger::tests_support::Fixture;
use crate::admission_ledger::{
    AdmitOutcome, Ledger, LedgerError, NewTypedAdmission, Ticket, TypedReportIdentity,
};
use crate::command_intake::{Delivery, Intake, NoAck, Settled, process_delivery_with};
use crate::command_verify::Verifier;
use crate::native_install::acquire::binding::test_support::{
    backend_signer, command, operation_for, sign,
};
use crate::native_install::acquire::host_target;
use crate::native_install::model::CliTarget;
#[cfg(unix)]
use crate::typed_deploy::prepare_stage_dir;

/// `Fixture` opens its ledger for this pc_id.
const PC: &str = "PC1";

struct World {
    fx: Fixture,
    ledger: Arc<Ledger>,
    verifier: Verifier,
    signer: Signer,
    gate: Gate,
    rx: UnboundedReceiver<Job>,
}

fn world(enforce: bool) -> World {
    let fx = Fixture::new();
    let ledger = fx.open();
    let (signer, _) = backend_signer();
    let verifier = Verifier::trusting_for_test(
        PC,
        fx.obs_dir(),
        signer.kid(),
        &signer.verifying_key(),
        enforce,
    );
    let (gate, rx) = Gate::for_test();
    World {
        fx,
        ledger,
        verifier,
        signer,
        gate,
        rx,
    }
}

/// A valid command for this host's own CLI platform, signed at `at`.
#[allow(clippy::too_many_arguments)]
fn envelope_at(
    w: &World,
    op: TypedOperation,
    at: DateTime<Utc>,
    plan_expires_at: i64,
    request_id: &str,
    plan_id: &str,
    targets: &[&str],
    recipient: &str,
) -> (Vec<u8>, SigHeaders) {
    let c = command(
        op,
        at,
        plan_expires_at,
        request_id,
        "exec-1",
        plan_id,
        targets,
    );
    sign(&w.signer, recipient, c, at)
}

fn envelope(w: &World, request_id: &str, plan_id: &str) -> (Vec<u8>, SigHeaders) {
    let now = Utc::now();
    envelope_at(
        w,
        operation_for(host_target(), "1.2.3"),
        now,
        now.timestamp() + 240,
        request_id,
        plan_id,
        &[PC],
        PC,
    )
}

/// [`envelope`] under its own `exec_id`. A test that triggers a local kill
/// needs one: the kill registry is process-wide, so a kill for the shared
/// `exec-1` also reaches every concurrently running test's admitted job and
/// writes a stray `cancelled` outcome into that test's outbox.
fn envelope_for_exec(
    w: &World,
    request_id: &str,
    plan_id: &str,
    exec_id: &str,
) -> (Vec<u8>, SigHeaders) {
    let now = Utc::now();
    let c = command(
        operation_for(host_target(), "1.2.3"),
        now,
        now.timestamp() + 240,
        request_id,
        exec_id,
        plan_id,
        &[PC],
    );
    sign(&w.signer, PC, c, now)
}

fn resign(w: &World, v: &Value) -> (Vec<u8>, SigHeaders) {
    let body = serde_json::to_vec(v).unwrap();
    let headers = w.signer.headers(&body, Utc::now().timestamp_millis());
    (body, headers)
}

async fn deliver(w: &World, body: &[u8], headers: &SigHeaders, gate: Option<&Gate>) -> Intake {
    process_delivery_with(
        &Delivery {
            subject: "commands.pc.PC1",
            payload: body,
            headers: headers.clone(),
            addressed: true,
        },
        &w.verifier,
        &w.ledger,
        &NoAck,
        gate,
    )
    .await
}

fn settled(i: Intake) -> Settled {
    match i {
        Intake::Settled(s) => s,
        Intake::Launch(_) => panic!("a typed envelope reached the shell launcher"),
        Intake::Held => panic!("held"),
    }
}

fn nothing_recorded(w: &mut World, name: &str) {
    assert_eq!(w.ledger.record_count_on_disk(), 0, "{name}: ledger");
    assert!(w.fx.outbox_files().is_empty(), "{name}: outbox");
    assert!(
        !w.fx.ledger_dir().join("typed-plans").exists(),
        "{name}: plan claim"
    );
    assert!(w.rx.try_recv().is_err(), "{name}: worker");
}

#[tokio::test]
async fn with_the_opt_in_off_every_typed_envelope_is_refused_and_nothing_is_recorded() {
    for enforce in [false, true] {
        let mut w = world(enforce);
        let (body, headers) = envelope(&w, "req-1", "plan-1");
        assert_eq!(
            settled(deliver(&w, &body, &headers, None).await),
            Settled::Refused,
            "enforce={enforce}"
        );
        nothing_recorded(&mut w, "opt-in off");
    }
}

#[tokio::test]
async fn typed_deploy_refuses_broadcasts_and_wrong_pc_subjects() {
    let mut w = world(false);
    let (body, headers) = envelope(&w, "req-1", "plan-1");
    for subject in ["commands.all", "commands.group.ops", "commands.pc.pc1"] {
        let result = process_delivery_with(
            &Delivery {
                subject,
                payload: &body,
                headers: headers.clone(),
                addressed: true,
            },
            &w.verifier,
            &w.ledger,
            &NoAck,
            Some(&w.gate),
        )
        .await;
        assert_eq!(settled(result), Settled::Refused);
        nothing_recorded(&mut w, subject);
    }
}

#[tokio::test]
async fn a_break_glass_key_never_approves_a_deployment() {
    let mut w = world(false);
    let raw = serde_json::to_string(&[kanade_shared::signing::break_glass_keyring_entry(
        w.signer.kid(),
        &w.signer.verifying_key(),
        "break-glass",
        std::time::Duration::from_secs(3600),
    )])
    .unwrap();
    w.verifier = Verifier::from_raw_ring_for_test(PC, w.fx.obs_dir(), raw, false);
    let (body, headers) = envelope(&w, "req-1", "plan-1");
    let s = settled(deliver(&w, &body, &headers, Some(&w.gate)).await);
    assert_eq!(s, Settled::Refused);
    nothing_recorded(&mut w, "break-glass");
}

#[tokio::test]
async fn every_unacceptable_typed_input_is_refused_before_anything_is_recorded() {
    for enforce in [false, true] {
        let mut w = world(enforce);
        let now = Utc::now();
        let host_op = operation_for(host_target(), "1.2.3");
        let (good, good_headers) = envelope(&w, "req-1", "plan-1");
        let template: Value = serde_json::from_slice(&good).unwrap();
        let mut cases: Vec<(&str, Vec<u8>, SigHeaders)> = Vec::new();

        cases.push(("unsigned", good.clone(), SigHeaders::default()));
        let tampered = String::from_utf8(good.clone())
            .unwrap()
            .replacen("exec-1", "exec-2", 1)
            .into_bytes();
        cases.push(("tampered", tampered, good_headers.clone()));
        let (b, h) = envelope_at(
            &w,
            host_op.clone(),
            now - TimeDelta::minutes(10),
            now.timestamp() + 60,
            "req-2",
            "plan-2",
            &[PC],
            PC,
        );
        cases.push(("expired envelope", b, h));
        let (b, h) = envelope_at(
            &w,
            host_op.clone(),
            now,
            now.timestamp() + 240,
            "req-3",
            "plan-3",
            &[PC, "PC2"],
            "PC2",
        );
        cases.push(("addressed to another host", b, h));
        let (b, h) = envelope_at(
            &w,
            host_op.clone(),
            now,
            now.timestamp() + 240,
            "req-4",
            "plan-4",
            &["PC2"],
            PC,
        );
        cases.push(("not a plan target", b, h));
        let (b, h) = envelope_at(
            &w,
            host_op.clone(),
            now - TimeDelta::seconds(90),
            now.timestamp() - 30,
            "req-5",
            "plan-5",
            &[PC],
            PC,
        );
        cases.push(("plan expired", b, h));
        let mut v = template.clone();
        v["command"]
            .as_object_mut()
            .unwrap()
            .remove("deploy_evidence");
        let (b, h) = resign(&w, &v);
        cases.push(("evidence missing", b, h));
        let mut v = template.clone();
        v["command"]["operation"]["type"] = "deploy_all".into();
        let (b, h) = resign(&w, &v);
        cases.push(("unknown operation", b, h));
        let mut v = template.clone();
        v["command"]["padding"] = "x".repeat(MAX_TYPED_ENVELOPE_BYTES).into();
        let (b, h) = resign(&w, &v);
        cases.push(("oversized", b, h));
        // A Windows CLI is never installed here, and neither is another
        // platform's.
        let windows = {
            use kanade_shared::artifact::*;
            let id = ArtifactIdentity::new(
                ArtifactRole::Cli,
                "1.2.3".parse().unwrap(),
                TargetOs::Windows,
                TargetArch::X86_64,
                DistroAbi::Msvc,
                PackageFormat::Zip,
            )
            .unwrap();
            let TypedOperation::DeployCli(mut spec) = host_op.clone() else {
                unreachable!()
            };
            spec.package_object_key = id.app_package_key().unwrap();
            spec.artifact_identity = id;
            TypedOperation::DeployCli(spec)
        };
        let (b, h) = envelope_at(
            &w,
            windows,
            now,
            now.timestamp() + 240,
            "req-6",
            "plan-6",
            &[PC],
            PC,
        );
        cases.push(("windows", b, h));
        let other = [
            CliTarget::LinuxX64,
            CliTarget::LinuxArm64,
            CliTarget::MacosArm64,
        ]
        .into_iter()
        .find(|t| Some(*t) != host_target());
        let (b, h) = envelope_at(
            &w,
            operation_for(other, "1.2.3"),
            now,
            now.timestamp() + 240,
            "req-7",
            "plan-7",
            &[PC],
            PC,
        );
        cases.push(("another platform", b, h));
        // The legacy form: the bare typed command, genuinely signed.
        let bare = serde_json::to_vec(&template["command"]).unwrap();
        let bare_headers = w.signer.headers(&bare, now.timestamp_millis());
        cases.push(("legacy bare", bare, bare_headers));

        for (name, body, headers) in cases {
            let gate = &w.gate;
            let s = settled(deliver(&w, &body, &headers, Some(gate)).await);
            assert!(
                matches!(s, Settled::Refused | Settled::Undecodable),
                "{name} (enforce={enforce}): {s:?}"
            );
            nothing_recorded(&mut w, name);
        }
    }
}

/// What the Linux / macOS CLI hosts accept.
#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "macos", target_arch = "aarch64")
))]
mod accepted {
    use super::*;

    fn accepted_reports(fx: &Fixture) -> Vec<ExecResult> {
        fx.outbox_files()
            .into_iter()
            .filter(|r| r.exit_code == EXIT_TYPED_ACCEPTED)
            .collect()
    }

    #[tokio::test]
    async fn a_valid_command_is_admitted_once_reported_accepted_and_queued() {
        // Signature enforcement for ordinary commands is irrelevant.
        let mut w = world(false);
        let (body, headers) = envelope_for_exec(&w, "req-1", "plan-1", "exec-kill-admitted");
        assert_eq!(
            settled(deliver(&w, &body, &headers, Some(&w.gate)).await),
            Settled::Typed
        );
        let job = w.rx.try_recv().unwrap();
        assert!(!job.launched);
        // The kill listener is armed at admission: a kill sent while the job
        // waits behind another deployment is recorded, then taken.
        let cancel = job.cancel.as_ref().expect("armed at admission");
        assert!(!cancel.is_taken());
        assert!(crate::kill::trigger_local("exec-kill-admitted"));
        taken(cancel).await;
        assert_eq!(
            (job.job_id.as_str(), job.exec_id.as_str()),
            ("job-1", "exec-kill-admitted")
        );
        let accepted = accepted_reports(&w.fx);
        assert_eq!(accepted.len(), 1);
        let a = &accepted[0];
        assert_eq!(a.skipped, Some(true));
        assert_eq!(
            a.result_id,
            kanade_shared::wire::typed_accepted_result_id("req-1", PC)
        );
        assert_ne!(a.result_id, job.ticket.result_id());
        let stdout: Value = serde_json::from_str(&a.stdout).unwrap();
        assert_eq!(stdout["status"], "accepted");
        assert_eq!(stdout["schema"], RESULT_SCHEMA);

        // Redelivered: recognised, never queued again.
        assert_eq!(
            settled(deliver(&w, &body, &headers, Some(&w.gate)).await),
            Settled::Duplicate
        );
        assert!(w.rx.try_recv().is_err());

        // The same plan under another request id never installs twice.
        let (again, again_headers) = envelope(&w, "req-2", "plan-1");
        assert_eq!(
            settled(deliver(&w, &again, &again_headers, Some(&w.gate)).await),
            Settled::Conflict
        );
        assert!(w.rx.try_recv().is_err());
        assert_eq!(w.ledger.record_count_on_disk(), 1);
        assert_eq!(accepted_reports(&w.fx).len(), 1);
    }

    #[tokio::test]
    async fn a_failed_admission_write_is_redelivered_into_one_admission() {
        let mut w = world(true);
        let (body, headers) = envelope(&w, "req-f", "plan-f");
        // Neither recorded nor acknowledged, so the broker redelivers it.
        w.ledger.set_fault(true);
        assert!(matches!(
            deliver(&w, &body, &headers, Some(&w.gate)).await,
            Intake::Held
        ));
        assert!(w.rx.try_recv().is_err());
        assert!(w.fx.outbox_files().is_empty());
        // The directory sync after the rename fails: still not an admission.
        w.ledger.set_fault(false);
        w.ledger.fail_sync_of(Some(w.fx.ledger_dir()));
        assert!(matches!(
            deliver(&w, &body, &headers, Some(&w.gate)).await,
            Intake::Held
        ));
        assert!(w.rx.try_recv().is_err());
        assert!(w.fx.outbox_files().is_empty());
        w.ledger.fail_sync_of(None);
        for expected in [Settled::Typed, Settled::Duplicate, Settled::Duplicate] {
            assert_eq!(
                settled(deliver(&w, &body, &headers, Some(&w.gate)).await),
                expected
            );
        }
        // One job for the worker, so one install, and one Accepted report.
        assert!(w.rx.try_recv().is_ok());
        assert!(w.rx.try_recv().is_err());
        assert_eq!(accepted_reports(&w.fx).len(), 1);
        assert_eq!(w.fx.outbox_files().len(), 1);
        assert_eq!(w.ledger.record_count_on_disk(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_delivery_admits_exactly_once() {
        let mut w = world(true);
        let (body, headers) = envelope(&w, "req-c", "plan-c");
        let all =
            futures::future::join_all((0..8).map(|_| deliver(&w, &body, &headers, Some(&w.gate))))
                .await;
        let typed = all
            .into_iter()
            .map(settled)
            .filter(|s| *s == Settled::Typed)
            .count();
        assert_eq!(typed, 1);
        assert!(w.rx.try_recv().is_ok());
        assert!(w.rx.try_recv().is_err());
        assert_eq!(w.ledger.record_count_on_disk(), 1);
    }

    #[tokio::test]
    async fn a_crash_between_the_plan_claim_and_the_record_is_completed_by_redelivery() {
        let mut w = world(true);
        let (body, headers) = envelope(&w, "req-1", "plan-1");
        settled(deliver(&w, &body, &headers, Some(&w.gate)).await);
        w.rx.try_recv().unwrap();
        w.ledger.forget_record_for_test("req-1");
        // The claim names this very request: the redelivery completes it.
        assert_eq!(
            settled(deliver(&w, &body, &headers, Some(&w.gate)).await),
            Settled::Typed
        );
        assert!(w.rx.try_recv().is_ok());
    }
}

fn admission(request_id: &str, plan_id: &str, payload: &[u8]) -> NewTypedAdmission {
    NewTypedAdmission {
        result_key: None,
        request_id: request_id.into(),
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
        plan_id: plan_id.into(),
        plan_digest: "0".repeat(64),
        envelope_deadline: None,
        subject: "commands.pc.PC1".into(),
        payload: payload.to_vec(),
        headers: SigHeaders::default(),
    }
}

fn admit(ledger: &Arc<Ledger>, request_id: &str, plan_id: &str) -> Ticket {
    match ledger
        .admit_typed(admission(request_id, plan_id, request_id.as_bytes()))
        .unwrap()
    {
        AdmitOutcome::Admitted(t) => t,
        _ => panic!("not admitted"),
    }
}

fn stdout(r: &ExecResult) -> Value {
    serde_json::from_str(&r.stdout).unwrap()
}

async fn taken(cancel: &Cancel) {
    tokio::time::timeout(std::time::Duration::from_secs(20), cancel.taken())
        .await
        .expect("the kill was not taken");
}

fn job_for(ticket: Ticket, exec_id: &str) -> Job {
    Job {
        ticket,
        payload: vec![],
        headers: SigHeaders::default(),
        job_id: "job-1".into(),
        exec_id: exec_id.into(),
        plan_digest: "0".repeat(64),
        launched: false,
        cancel: None,
    }
}

/// Terminal (non-Accepted) reports in the outbox, as `(status, code)`.
fn terminal_reports(fx: &Fixture) -> Vec<(String, String)> {
    fx.outbox_files()
        .into_iter()
        .filter(|r| r.exit_code != EXIT_TYPED_ACCEPTED)
        .map(|r| {
            let v = stdout(&r);
            (
                v["status"].as_str().unwrap().to_owned(),
                v["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_kill_for_a_queued_deployment_is_durable_before_it_is_taken() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-k", "plan-k");
    let job = job_for(ticket, "exec-kill-queued");
    let kill = crate::kill::KillSwitch::arm(None, Some("exec-kill-queued")).await;
    ledger.set_fault(true);
    let cancel = Cancel::watch(kill, &job);
    assert!(crate::kill::trigger_local("exec-kill-queued"));
    // The ledger cannot record it: the kill is not taken, nothing is
    // reported, and a crash now still finds the record pending.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!cancel.is_taken());
    assert!(terminal_reports(&fx).is_empty());
    assert!(!fx.open().recover().typed[0].launched);
    // Received but not durable: the worker may not enter the installer.
    assert!(matches!(
        job.ticket.mark_launching(),
        Err(crate::admission_ledger::LedgerError::KillPending)
    ));
    // Once it is recorded the kill is taken and reported...
    ledger.set_fault(false);
    taken(&cancel).await;
    assert_eq!(
        terminal_reports(&fx),
        [("cancelled".to_owned(), "cancelled".to_owned())]
    );
    // ...and a crash after that never runs the deployment again.
    drop((cancel, job));
    let after = fx.open().recover();
    assert!(after.typed.is_empty());
    assert_eq!(terminal_reports(&fx).len(), 1);
}

#[tokio::test]
async fn a_kill_waits_for_a_failed_directory_sync_to_be_repeated() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-s", "plan-s");
    let job = job_for(ticket, "exec-kill-sync");
    let kill = crate::kill::KillSwitch::arm(None, Some("exec-kill-sync")).await;
    ledger.fail_sync_of(Some(fx.ledger_dir()));
    let cancel = Cancel::watch(kill, &job);
    assert!(crate::kill::trigger_local("exec-kill-sync"));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Renamed into place but not synced: neither taken nor reported.
    assert!(!cancel.is_taken());
    assert!(terminal_reports(&fx).is_empty());
    ledger.fail_sync_of(None);
    taken(&cancel).await;
    assert_eq!(
        terminal_reports(&fx),
        [("cancelled".to_owned(), "cancelled".to_owned())]
    );
}

#[tokio::test]
async fn a_kill_after_launch_is_taken_without_writing_an_outcome() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-l", "plan-l");
    ticket.mark_launching().unwrap();
    let job = job_for(ticket, "exec-kill-launched");
    let kill = crate::kill::KillSwitch::arm(None, Some("exec-kill-launched")).await;
    let cancel = Cancel::watch(kill, &job);
    assert!(crate::kill::trigger_local("exec-kill-launched"));
    // The installer's handoff checks take it; the outcome comes from the
    // journal, so the record stays `Launching`.
    taken(&cancel).await;
    assert!(terminal_reports(&fx).is_empty());
    assert!(fx.open().recover().typed[0].launched);
}

#[test]
fn a_transition_whose_directory_sync_failed_is_not_taken_as_done_on_retry() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-1", "plan-1");
    let job = job_for(ticket.clone(), "exec-1");
    let records = fx.ledger_dir();

    // `Launching`: renamed, not synced. Not a licence to start, and the
    // retry does not read the unsynced state back as already launched.
    ledger.fail_sync_of(Some(records.clone()));
    assert!(ticket.mark_launching().is_err());
    assert!(ticket.mark_launching().is_err());
    ledger.fail_sync_of(None);
    // Synced now: `Launching` is durable, and still never a second launch.
    assert!(ticket.mark_launching().is_err());

    // The outcome: renamed, not synced. Nothing is reported, and a retry
    // while the sync still fails is not taken as already finished.
    let now = Utc::now();
    let result = render(&job, &Outcome::code("ledger_unavailable"), now, now);
    ledger.fail_sync_of(Some(records));
    assert!(ticket.finish_durable(result.clone()).is_err());
    assert!(ticket.finish_durable(result.clone()).is_err());
    assert!(terminal_reports(&fx).is_empty());
    // Once a later sync succeeds it is durable, and reported then.
    ledger.fail_sync_of(None);
    ticket.finish_durable(result).unwrap();
    assert_eq!(
        terminal_reports(&fx),
        [("failed".to_owned(), "ledger_unavailable".to_owned())]
    );
}

#[test]
fn a_restart_reports_nothing_before_a_first_directory_sync_and_strands_nothing() {
    let fx = Fixture::new();
    let ledger = fx.open();
    admit(&ledger, "req-p", "plan-p");
    let finished = admit(&ledger, "req-f", "plan-f");
    // An outcome recorded while the outbox was down: durable, not queued.
    std::fs::remove_dir_all(fx.outbox_dir()).unwrap();
    std::fs::write(fx.outbox_dir(), b"down").unwrap();
    let job = job_for(finished.clone(), "exec-1");
    let now = Utc::now();
    finished
        .finish_durable(render(&job, &Outcome::code("trust_revoked"), now, now))
        .unwrap();
    std::fs::remove_file(fx.outbox_dir()).unwrap();
    drop((job, finished, ledger));

    // A previous process may have died between a rename and its sync. While
    // the first sync fails, nothing read back is reported...
    let restarted = fx.open();
    restarted.fail_sync_of(Some(fx.ledger_dir()));
    let recovered = restarted.recover();
    assert!(fx.outbox_files().is_empty());
    // ...but the record without an outcome is still handed back, and it
    // cannot launch until the sync succeeds.
    let typed: Vec<_> = recovered
        .typed
        .iter()
        .map(|t| (t.ticket.request_id().to_owned(), t.launched))
        .collect();
    assert_eq!(typed, [("req-p".to_owned(), false)]);
    let ticket = &recovered.typed[0].ticket;
    assert!(ticket.mark_launching().is_err());
    // Once the storage recovers, maintenance reports the queued outcome and
    // the handed-back record launches: nothing waits for the next restart.
    restarted.fail_sync_of(None);
    assert_eq!(restarted.requeue_unsent(), 1);
    assert_eq!(
        terminal_reports(&fx),
        [("refused".to_owned(), "trust_revoked".to_owned())]
    );
    ticket.mark_launching().unwrap();
}

#[test]
fn an_admission_waits_for_its_plan_claim_to_be_synced() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let claims = fx.ledger_dir().join("typed-plans");
    ledger.fail_sync_of(Some(claims.clone()));
    let new = || admission("req-1", "plan-1", b"req-1");
    assert!(ledger.admit_typed(new()).is_err());
    // The claim was renamed into place. While its sync still fails, a
    // redelivery does not take that claim as made.
    assert!(claims.read_dir().unwrap().next().is_some());
    assert!(ledger.admit_typed(new()).is_err());
    assert_eq!(ledger.record_count_on_disk(), 0);
    assert!(fx.outbox_files().is_empty());
    ledger.fail_sync_of(None);
    assert!(matches!(
        ledger.admit_typed(new()).unwrap(),
        AdmitOutcome::Admitted(_)
    ));
    assert_eq!(fx.outbox_files().len(), 1);
}

#[test]
fn recovery_never_turns_a_typed_record_into_outcome_unknown() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let pending = admit(&ledger, "req-p", "plan-p");
    let launched = admit(&ledger, "req-l", "plan-l");
    launched.mark_launching().unwrap();
    drop((pending, launched));

    let recovery = fx.open().recover();
    assert_eq!(recovery.unknown_reported, 0);
    assert!(recovery.pending.is_empty());
    // In run order: the older pending record comes after the interrupted
    // installation, whose journal must be read before anything overwrites it.
    let typed: Vec<_> = recovery
        .typed
        .iter()
        .map(|t| (t.ticket.request_id().to_owned(), t.launched))
        .collect();
    assert_eq!(
        typed,
        [("req-l".to_owned(), true), ("req-p".to_owned(), false)]
    );
    // Nothing but the two Accepted reports is queued: no outcome is invented.
    let queued = fx.outbox_files();
    assert_eq!(queued.len(), 2);
    assert!(queued.iter().all(|r| r.exit_code == EXIT_TYPED_ACCEPTED));
}

#[test]
fn an_outcome_is_reported_only_once_it_is_durable_in_the_ledger() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-1", "plan-1");
    let job = Job {
        ticket: ticket.clone(),
        payload: vec![],
        headers: SigHeaders::default(),
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
        plan_digest: "0".repeat(64),
        launched: false,
        cancel: None,
    };
    let now = Utc::now();
    let cancelled = render(&job, &Outcome::code("cancelled"), now, now);
    let terminal = |fx: &Fixture| {
        fx.outbox_files()
            .into_iter()
            .filter(|r| r.exit_code != EXIT_TYPED_ACCEPTED)
            .count()
    };
    // The ledger cannot take it: nothing is reported, so a restart that
    // re-runs the still-pending record never contradicts a delivered result.
    ledger.set_fault(true);
    assert!(ticket.finish_durable(cancelled.clone()).is_err());
    assert_eq!(terminal(&fx), 0);
    assert!(!fx.open().recover().typed[0].launched);
    // Once durable it is reported, and the record never runs again even
    // after the queued file has been published and removed.
    ledger.set_fault(false);
    ticket.finish_durable(cancelled.clone()).unwrap();
    assert_eq!(terminal(&fx), 1);
    std::fs::remove_dir_all(fx.outbox_dir()).unwrap();
    assert!(fx.open().recover().typed.is_empty());
    // A second finish of the same record is a no-op, not an error.
    ticket.finish_durable(cancelled).unwrap();
}

#[test]
fn a_finish_that_could_not_be_queued_is_still_durable_and_requeued() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-1", "plan-1");
    let job = Job {
        ticket: ticket.clone(),
        payload: vec![],
        headers: SigHeaders::default(),
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
        plan_digest: "0".repeat(64),
        launched: false,
        cancel: None,
    };
    std::fs::remove_dir_all(fx.outbox_dir()).unwrap();
    std::fs::write(fx.outbox_dir(), b"down").unwrap();
    let now = Utc::now();
    ticket
        .finish_durable(render(&job, &Outcome::code("trust_revoked"), now, now))
        .unwrap();
    std::fs::remove_file(fx.outbox_dir()).unwrap();
    assert_eq!(ledger.requeue_unsent(), 1);
    assert!(fx.open().recover().typed.is_empty());
}

#[test]
fn an_agent_that_predates_typed_records_holds_them_instead_of_reading_them() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct FrozenRecord {
        request_id: String,
        command: Value,
    }
    let fx = Fixture::new();
    let ledger = fx.open();
    admit(&ledger, "req-1", "plan-1");
    let err = serde_json::from_slice::<FrozenRecord>(&ledger.record_bytes_for_test("req-1"))
        .err()
        .expect("the old decoder must fail");
    assert!(err.to_string().contains("command"), "{err}");
    // A shell record carries no typed key, so its bytes are as before.
    ledger
        .admit(crate::admission_ledger::tests_support::admission(
            "req-s", b"shell",
        ))
        .unwrap();
    let shell = String::from_utf8(ledger.record_bytes_for_test("req-s")).unwrap();
    assert!(!shell.contains("\"typed\""), "{shell}");
    assert!(shell.contains("\"command\""), "{shell}");
}

#[test]
fn accepted_and_terminal_reports_survive_an_unwritable_outbox() {
    let fx = Fixture::new();
    // The outbox path is a file: every enqueue fails, as on a full disk.
    std::fs::write(fx.outbox_dir(), b"not a directory").unwrap();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-1", "plan-1");
    std::fs::remove_file(fx.outbox_dir()).unwrap();
    assert!(fx.outbox_files().is_empty());

    // Recovery queues the Accepted report it could not queue at admission.
    let recovered = fx.open().recover();
    assert_eq!(recovered.typed.len(), 1);
    let queued = fx.outbox_files();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].exit_code, EXIT_TYPED_ACCEPTED);

    // The Accepted report drains; then the outbox goes down, and the
    // terminal result waits in the ledger...
    std::fs::remove_dir_all(fx.outbox_dir()).unwrap();
    std::fs::write(fx.outbox_dir(), b"down").unwrap();
    let job = Job {
        ticket: ticket.clone(),
        payload: vec![],
        headers: SigHeaders::default(),
        job_id: "job-1".into(),
        exec_id: "exec-1".into(),
        plan_digest: "0".repeat(64),
        launched: false,
        cancel: None,
    };
    let now = Utc::now();
    let outcome = Outcome::code("trust_revoked");
    assert!(ticket.finish(render(&job, &outcome, now, now)).is_err());
    // ...and is queued once it is back, without a second Accepted report.
    std::fs::remove_file(fx.outbox_dir()).unwrap();
    assert_eq!(ledger.requeue_unsent(), 1);
    let files = fx.outbox_files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].exit_code, EXIT_NOT_INSTALLED);
    assert_eq!(stdout(&files[0])["status"], "refused");
    assert_eq!(stdout(&files[0])["code"], "trust_revoked");
    assert_eq!(files[0].result_id, ticket.result_id());
}

#[test]
fn recovered_typed_reports_keep_their_original_signatures_after_rotation() {
    use kanade_shared::deploy_identity::{HEADER, sign, verify};

    let old = Arc::new(SigningKey::from_bytes(&[24; 32]));
    let new = Arc::new(SigningKey::from_bytes(&[25; 32]));
    let files = ["req-1.accepted.json", "req-1.json"];
    for interrupted_enqueue in [false, true] {
        let fx = Fixture::new();
        if interrupted_enqueue {
            std::fs::write(fx.outbox_dir(), b"not a directory").unwrap();
        }
        let ledger = fx.open_with_identity(TypedReportIdentity::Signed(old.clone()));
        let job = job_for(admit(&ledger, "req-1", "plan-1"), "exec-1");
        let now = Utc::now();
        job.ticket
            .finish_durable(render(&job, &Outcome::code("trust_revoked"), now, now))
            .unwrap();
        let before = if interrupted_enqueue {
            assert!(fx.outbox_files().is_empty());
            std::fs::remove_file(fx.outbox_dir()).unwrap();
            None
        } else {
            Some(files.map(|file| {
                let bytes = std::fs::read(fx.outbox_dir().join(file)).unwrap();
                ledger
                    .typed_report_headers(&serde_json::from_slice(&bytes).unwrap(), &bytes)
                    .unwrap()
                    .unwrap()
            }))
        };
        drop((job, ledger));

        let restarted = fx.open_with_identity(TypedReportIdentity::Signed(new.clone()));
        let recovery = restarted.recover();
        assert!(!recovery.typed_blocked);
        assert_eq!(recovery.requeued, if interrupted_enqueue { 1 } else { 0 });
        for (index, file) in files.into_iter().enumerate() {
            let bytes = std::fs::read(fx.outbox_dir().join(file)).unwrap();
            let mut result: ExecResult = serde_json::from_slice(&bytes).unwrap();
            let headers = restarted
                .typed_report_headers(&result, &bytes)
                .unwrap()
                .unwrap();
            let signature = headers.get(HEADER).unwrap().as_str();
            assert!(signature == sign(&old, Domain::Result, &bytes));
            if let Some(before) = &before {
                assert!(signature == before[index].get(HEADER).unwrap().as_str());
            }
            assert!(verify(
                old.verifying_key().as_bytes(),
                Domain::Result,
                &bytes,
                signature
            ));
            assert!(!verify(
                new.verifying_key().as_bytes(),
                Domain::Result,
                &bytes,
                signature
            ));

            // A different report with the same ids is held, while an
            // ordinary script copying typed stdout gets no identity header.
            result.exit_code = 7;
            let tampered = serde_json::to_vec(&result).unwrap();
            assert!(matches!(
                restarted.typed_report_headers(&result, &tampered),
                Err(LedgerError::TypedIdentity(_))
            ));
            result.request_id = "ordinary-script".into();
            let copied = serde_json::to_vec(&result).unwrap();
            assert!(
                restarted
                    .typed_report_headers(&result, &copied)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[test]
fn a_command_waiting_in_the_broker_cannot_admit_under_a_rotated_result_key() {
    let mut w = world(false);
    let old = Arc::new(SigningKey::from_bytes(&[24; 32]));
    let rotated = Arc::new(SigningKey::from_bytes(&[25; 32]));
    let (body, _) = envelope(&w, "req-1", "plan-1");
    let mut wire: Value = serde_json::from_slice(&body).unwrap();
    wire["command"]["deploy_evidence"]["result_key"] =
        serde_json::json!(old.verifying_key().to_bytes());
    let (body, headers) = resign(&w, &wire);
    let verified = w
        .verifier
        .admit_typed(&body, &headers, "commands.pc.PC1", Utc::now())
        .unwrap();
    let make_admission = || NewTypedAdmission {
        result_key: verified
            .command
            .deploy_evidence
            .as_ref()
            .unwrap()
            .result_key,
        headers: headers.clone(),
        ..admission("req-1", "plan-1", &body)
    };

    w.ledger =
        w.fx.open_with_identity(TypedReportIdentity::Signed(rotated));
    assert!(matches!(
        w.ledger.admit_typed(make_admission()),
        Err(LedgerError::TypedIdentity(_))
    ));
    nothing_recorded(&mut w, "telemetry key rotated before delivery");

    w.ledger =
        w.fx.open_with_identity(TypedReportIdentity::Signed(old.clone()));
    let AdmitOutcome::Admitted(ticket) = w.ledger.admit_typed(make_admission()).unwrap() else {
        panic!("matching telemetry identity did not admit");
    };
    let job = job_for(ticket, "exec-1");
    let now = Utc::now();
    job.ticket
        .finish_durable(render(&job, &Outcome::code("trust_revoked"), now, now))
        .unwrap();
    for file in ["req-1.accepted.json", "req-1.json"] {
        let bytes = std::fs::read(w.fx.outbox_dir().join(file)).unwrap();
        let headers = w
            .ledger
            .typed_report_headers(&serde_json::from_slice(&bytes).unwrap(), &bytes)
            .unwrap()
            .unwrap();
        assert!(deploy_identity::verify(
            old.verifying_key().as_bytes(),
            Domain::Result,
            &bytes,
            headers.get(deploy_identity::HEADER).unwrap().as_str()
        ));
    }
}

#[test]
fn active_typed_plans_are_held_until_the_admission_key_is_restored() {
    let fx = Fixture::new();
    let old = Arc::new(SigningKey::from_bytes(&[24; 32]));
    let ledger = fx.open_with_identity(TypedReportIdentity::Signed(old.clone()));
    admit(&ledger, "req-p", "plan-p");
    admit(&ledger, "req-l", "plan-l").mark_launching().unwrap();
    drop(ledger);

    let new = Arc::new(SigningKey::from_bytes(&[25; 32]));
    let rotated = fx.open_with_identity(TypedReportIdentity::Signed(new));
    let held = rotated.recover();
    assert!(held.typed_blocked);
    assert!(held.typed.is_empty());
    assert!(terminal_reports(&fx).is_empty());
    drop(rotated);

    let restored = fx.open_with_identity(TypedReportIdentity::Signed(old.clone()));
    let recovered = restored.recover();
    assert!(!recovered.typed_blocked);
    assert_eq!(recovered.typed.len(), 2);
    for record in recovered.typed {
        let launched = record.launched;
        let job = Job::from(record);
        let now = Utc::now();
        let report = render(&job, &Outcome::code("cancelled"), now, now);
        if launched {
            job.ticket.finish_durable(report).unwrap();
        } else {
            assert!(job.ticket.cancel_pending(report).unwrap());
        }
        let file = fx
            .outbox_dir()
            .join(format!("{}.json", job.ticket.request_id()));
        let bytes = std::fs::read(file).unwrap();
        let headers = restored
            .typed_report_headers(&serde_json::from_slice(&bytes).unwrap(), &bytes)
            .unwrap()
            .unwrap();
        assert!(deploy_identity::verify(
            old.verifying_key().as_bytes(),
            Domain::Result,
            &bytes,
            headers.get(deploy_identity::HEADER).unwrap().as_str()
        ));
    }
}

#[test]
fn legacy_queued_typed_reports_are_held_instead_of_signed_with_the_current_key() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let job = job_for(admit(&ledger, "req-1", "plan-1"), "exec-1");
    let now = Utc::now();
    job.ticket
        .finish_durable(render(&job, &Outcome::code("trust_revoked"), now, now))
        .unwrap();
    let mut legacy: Value = serde_json::from_slice(&ledger.record_bytes_for_test("req-1")).unwrap();
    legacy["typed"]
        .as_object_mut()
        .unwrap()
        .remove("authentication");
    drop((job, ledger));
    let path = std::fs::read_dir(fx.ledger_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    std::fs::write(path, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let key = Arc::new(SigningKey::from_bytes(&[25; 32]));
    let restarted = fx.open_with_identity(TypedReportIdentity::Signed(key));
    assert!(!restarted.recover().typed_blocked);
    for file in ["req-1.accepted.json", "req-1.json"] {
        let bytes = std::fs::read(fx.outbox_dir().join(file)).unwrap();
        assert!(matches!(
            restarted.typed_report_headers(&serde_json::from_slice(&bytes).unwrap(), &bytes),
            Err(LedgerError::TypedIdentity(_))
        ));
    }
}

#[test]
fn with_the_opt_in_turned_off_leftover_records_are_settled_without_success() {
    let fx = Fixture::new();
    let ledger = fx.open();
    admit(&ledger, "req-p", "plan-p");
    admit(&ledger, "req-l", "plan-l").mark_launching().unwrap();
    settle_disabled(fx.open().recover().typed);
    let terminal: Vec<_> = fx
        .outbox_files()
        .into_iter()
        .filter(|r| r.exit_code != EXIT_TYPED_ACCEPTED)
        .map(|r| {
            let v = stdout(&r);
            (
                r.request_id.clone(),
                r.exit_code,
                v["status"].as_str().unwrap().to_owned(),
                v["code"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut terminal = terminal;
    terminal.sort();
    assert_eq!(
        terminal,
        [
            (
                "req-l".to_owned(),
                EXIT_NOT_INSTALLED,
                "recovery_required".to_owned(),
                "disabled_after_launch".to_owned()
            ),
            (
                "req-p".to_owned(),
                EXIT_NOT_INSTALLED,
                "refused".to_owned(),
                "typed_deploy_disabled".to_owned()
            ),
        ]
    );
}

#[test]
fn only_a_verified_installation_reports_success() {
    let fx = Fixture::new();
    let ledger = fx.open();
    let ticket = admit(&ledger, "req-1", "plan-1");
    let job = job_for(ticket, "exec-1");
    let now = Utc::now();
    // Every code the Agent reports, with its one status. The Backend relies
    // on this mapping: a code never stands for two statuses.
    for (code, status) in [
        ("installed", Status::InstalledVerified),
        ("updated", Status::InstalledVerified),
        ("adopted", Status::InstalledVerified),
        ("no_op_not_observed", Status::Unverified),
        ("trust_revoked", Status::Refused),
        ("approval_refused", Status::Refused),
        ("typed_deploy_disabled", Status::Refused),
        ("lock_timeout", Status::Deferred),
        ("package_fetch_busy", Status::Deferred),
        ("package_transport", Status::Failed),
        ("ledger_unavailable", Status::Failed),
        ("package_timeout", Status::Timeout),
        ("start_deadline_passed", Status::Timeout),
        ("cancelled", Status::Cancelled),
        ("revoked", Status::Cancelled),
        ("rolled_back", Status::RolledBack),
        ("interrupted", Status::Interrupted),
        ("recovery_required", Status::RecoveryRequired),
        ("journal_corrupt", Status::RecoveryRequired),
        ("disabled_after_launch", Status::RecoveryRequired),
    ] {
        let outcome = Outcome::code(code);
        assert_eq!(outcome.status, status, "{code}");
        let r = render(&job, &outcome, now, now);
        let v = stdout(&r);
        let success = status == Status::InstalledVerified;
        assert_eq!(r.exit_code == 0, success, "{code}");
        assert_eq!(v["installed_verified"], success, "{code}");
        assert_eq!(v["status"], status.as_str());
        assert_eq!(v["code"], code);
        assert_eq!(r.skipped, Some(false));
        // Fixed codes only: no free-form error text.
        assert_eq!(r.stderr, if success { "" } else { code });
    }
}

#[test]
fn startup_eligibility_fails_closed() {
    type Section = Result<TypedDeploySection, ()>;
    type Trust = Result<PublisherTrustDeliverySection, ()>;
    let on: Section = Ok(TypedDeploySection { enabled: true });
    let store = |dir: &str| -> Trust {
        Ok(PublisherTrustDeliverySection {
            enabled: false,
            store_dir: Some(dir.into()),
        })
    };
    let abs = if cfg!(windows) { r"C:\trust" } else { "/trust" };
    let root = || {
        Some(PathBuf::from(if cfg!(windows) {
            r"C:\root"
        } else {
            "/tmp/root"
        }))
    };
    assert_eq!(
        eligibility(
            &Ok::<_, ()>(TypedDeploySection::default()),
            &store(abs),
            true,
            root(),
            true
        ),
        Ok(None)
    );
    for (section, trust, supported, root, reason) in [
        (Err(()), store(abs), true, root(), "invalid_settings"),
        (
            on.clone(),
            store(abs),
            false,
            root(),
            "unsupported_platform",
        ),
        (
            on.clone(),
            Ok(Default::default()),
            true,
            root(),
            "trust_store_required",
        ),
        (
            on.clone(),
            store("trust"),
            true,
            root(),
            "trust_store_required",
        ),
        (on.clone(), Err(()), true, root(), "trust_store_required"),
        (
            on.clone(),
            store(abs),
            true,
            Some(PathBuf::from("rel")),
            "absolute_root_required",
        ),
    ] {
        assert_eq!(
            eligibility(&section, &trust, supported, root, true),
            Err(reason)
        );
    }
    assert!(
        eligibility(&on, &store(abs), true, root(), true)
            .unwrap()
            .is_some()
    );
    // No disposable root means the fixed production roots, for root only.
    assert_eq!(
        eligibility(&on, &store(abs), true, None, true)
            .unwrap()
            .unwrap()
            .root,
        Root::Production
    );
    assert_eq!(
        eligibility(&on, &store(abs), true, None, false),
        Err("root_required")
    );
}

#[cfg(unix)]
#[test]
fn host_versions_are_reduced_to_the_manifest_syntax() {
    for (raw, want) in [
        ("6.8.0-45-generic", "6.8.0"),
        ("6.6.87.2-microsoft-standard-WSL2", "6.6.87.2"),
        ("14.5", "14.5"),
        ("1.2.3.4.5", "1.2.3.4"),
        ("rolling", "0"),
        ("", "0"),
    ] {
        assert_eq!(numeric_version(raw), want, "{raw}");
    }
}

/// The documented macOS data dir `/var/lib/kanade-agent` is reached through
/// the `/var` link; the stage directory must still open without following one.
#[cfg(unix)]
#[test]
fn the_stage_dir_is_resolved_through_a_linked_data_dir() {
    use crate::native_install::fs::{Dir, Owner};
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let stage = prepare_stage_dir(&link.join("data")).unwrap();
    let want = std::fs::canonicalize(real.join("data").join("typed-deploy")).unwrap();
    assert_eq!(stage, want);
    let mode = std::fs::metadata(&stage).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);
    Dir::open_absolute(&stage, None, Owner::current()).unwrap();
    // The unresolved path is what the source refused before (package_staging).
    let unresolved = link.join("data").join("typed-deploy");
    assert!(Dir::open_absolute(&unresolved, None, Owner::current()).is_err());

    // A stage directory that is itself a link is refused, not followed.
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let data = tmp.path().join("data2");
    std::fs::create_dir(&data).unwrap();
    std::os::unix::fs::symlink(&elsewhere, data.join("typed-deploy")).unwrap();
    let err = prepare_stage_dir(&data).unwrap_err();
    assert_eq!(err.step, "stat");
}

#[test]
fn the_disposable_root_override_exists_only_in_debug_builds() {
    // SAFETY: no other test reads this variable.
    unsafe { std::env::set_var(TEST_ROOT_ENV, "/tmp/kanade-typed-root") };
    let root = test_root();
    unsafe { std::env::remove_var(TEST_ROOT_ENV) };
    assert_eq!(root.is_some(), cfg!(debug_assertions));
}
