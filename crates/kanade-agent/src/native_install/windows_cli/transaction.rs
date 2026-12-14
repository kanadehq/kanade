use std::io::Read;

use anyhow::{Result, bail, ensure};
use kanade_shared::artifact::{ArtifactIdentity, ArtifactIntegrity, ArtifactSha256};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::super::archive::MAX_MEMBER_BYTES;
use super::super::model::{ExecutionObservation, FailureClass, ResultStatus};
use super::super::probe::expected_line;
use super::fs::{OpenDelete, contention, permission_denied};
use super::{
    Approval, Dir, FileId, InstallError, Installer, NotPublished, Request, ResultRecord, archive,
    persist,
};

pub(super) const EXE: &str = "kanade.exe";
pub(super) const RECEIPT: &str = "receipt.json";
pub(super) const JOURNAL: &str = "journal.json";
const MAX_RECORD: u64 = 64 * 1024;
pub(super) const MAX_RETIRED_BINARIES: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Stamp {
    id: FileId,
    sha256: ArtifactSha256,
    size: u64,
}

impl Stamp {
    fn new(id: FileId, bytes: &[u8]) -> Self {
        let integrity = ArtifactIntegrity::of(bytes);
        Self {
            id,
            sha256: integrity.sha256,
            size: integrity.size_bytes,
        }
    }

    fn read(dir: &Dir, name: &str, limit: u64) -> Result<Option<Self>> {
        let Some((id, file)) = dir.open_read(name)? else {
            return Ok(None);
        };
        let (sha256, size) = hash_file(file, limit, name)?;
        Ok(Some(Self { id, sha256, size }))
    }

    fn verify(self, dir: &Dir, name: &str, limit: u64) -> Result<()> {
        ensure!(
            Self::read(dir, name, limit)? == Some(self),
            "{name} no longer matches its recorded identity and digest"
        );
        Ok(())
    }
}

fn hash_file(file: impl Read, limit: u64, name: &str) -> Result<(ArtifactSha256, u64)> {
    let mut input = file.take(limit.saturating_add(1));
    let mut hash = Sha256::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    let size = limit.saturating_add(1) - input.limit();
    ensure!(size <= limit, "{name} exceeds its size limit");
    Ok((ArtifactSha256::from_bytes(hash.finalize().into()), size))
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    identity: ArtifactIdentity,
    artifact: ArtifactIntegrity,
    manifest_sha256: ArtifactSha256,
    package_id: String,
    publisher_key_id: String,
    trust_set_id: String,
    trust_sequence: u64,
    binary: Stamp,
    plan_id: String,
    plan_digest: ArtifactSha256,
    target: String,
    job_id: String,
    exec_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    schema: u32,
    body: T,
    digest: ArtifactSha256,
}

fn encode<T: Serialize>(body: &T) -> Result<Vec<u8>> {
    let digest = ArtifactSha256::of(&serde_json::to_vec(body)?);
    Ok(serde_json::to_vec(&Record {
        schema: 1,
        body,
        digest,
    })?)
}

fn decode<T: DeserializeOwned + Serialize>(bytes: &[u8]) -> Result<T> {
    let r: Record<T> = serde_json::from_slice(bytes)?;
    ensure!(r.schema == 1, "unsupported record schema");
    ensure!(
        ArtifactSha256::of(&serde_json::to_vec(&r.body)?) == r.digest,
        "record checksum mismatch"
    );
    Ok(r.body)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Prepared,
    Retired,
    Promoted,
    ReceiptRetired,
    ReceiptWritten,
    Committed,
    RollingBack,
    RolledBack,
    RecoveryRequired,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Previous {
    binary: Stamp,
    receipt: Stamp,
    binary_copy: Stamp,
    receipt_copy: Stamp,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct RetiredBinary {
    txn: Uuid,
    stamp: Stamp,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    txn: Uuid,
    phase: Phase,
    new: Receipt,
    receipt: Stamp,
    previous: Option<Previous>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_binaries: Vec<RetiredBinary>,
}

fn retired_binary_name(txn: Uuid) -> String {
    format!("{txn}.retired.exe")
}

struct Staged<'a> {
    bin: &'a Dir,
    state: &'a Dir,
    new_bin: String,
    new_receipt: String,
    old_bin: String,
    old_receipt: String,
    bin_copy: String,
    receipt_copy: String,
}

impl<'a> Staged<'a> {
    fn new(bin: &'a Dir, state: &'a Dir, txn: Uuid) -> Self {
        Self {
            bin,
            state,
            new_bin: format!("{txn}.new.exe"),
            new_receipt: format!("{txn}.new.json"),
            old_bin: retired_binary_name(txn),
            old_receipt: format!("{txn}.retired.json"),
            bin_copy: format!("{txn}.backup.exe"),
            receipt_copy: format!("{txn}.backup.json"),
        }
    }

    fn cleanup(&self, journal: &Journal) -> Result<()> {
        cleanup_file(
            self.bin,
            &self.new_bin,
            journal.new.binary,
            MAX_MEMBER_BYTES,
        )?;
        cleanup_file(self.state, &self.new_receipt, journal.receipt, MAX_RECORD)?;
        if let Some(old) = &journal.previous {
            if journal.phase == Phase::Committed {
                let _ = cleanup_retired_binary(
                    self.bin,
                    RetiredBinary {
                        txn: journal.txn,
                        stamp: old.binary,
                    },
                );
            }
            cleanup_file(self.state, &self.old_receipt, old.receipt, MAX_RECORD)?;
            cleanup_file(self.bin, &self.bin_copy, old.binary_copy, MAX_MEMBER_BYTES)?;
            cleanup_file(self.state, &self.receipt_copy, old.receipt_copy, MAX_RECORD)?;
        }
        for &entry in &journal.retired_binaries {
            let _ = cleanup_retired_binary(self.bin, entry);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetiredCleanup {
    Gone,
    Deleted,
    Retained,
    Mismatch,
}

fn cleanup_retired_binary(bin: &Dir, entry: RetiredBinary) -> RetiredCleanup {
    let name = retired_binary_name(entry.txn);
    let mut candidate = match bin.open_delete(&name) {
        OpenDelete::Missing => return RetiredCleanup::Gone,
        OpenDelete::Busy(error) => {
            tracing::debug!(txn = %entry.txn, %error, "retained busy retired CLI image");
            return RetiredCleanup::Retained;
        }
        OpenDelete::Unsafe(error) => {
            tracing::warn!(txn = %entry.txn, %error, "leaving unrecognized file at retired CLI path");
            return RetiredCleanup::Mismatch;
        }
        OpenDelete::Ready(candidate) => candidate,
    };
    if candidate.id() != entry.stamp.id
        || candidate.size() != entry.stamp.size
        || candidate.size() > MAX_MEMBER_BYTES
    {
        tracing::warn!(
            txn = %entry.txn,
            "leaving unrecognized file at retired CLI path: identity or size mismatch"
        );
        return RetiredCleanup::Mismatch;
    }
    match hash_file(candidate.read_file(), MAX_MEMBER_BYTES, &name) {
        Ok((sha256, size)) if sha256 == entry.stamp.sha256 && size == entry.stamp.size => {}
        Ok(_) => {
            tracing::warn!(
                txn = %entry.txn,
                "leaving unrecognized file at retired CLI path: digest mismatch"
            );
            return RetiredCleanup::Mismatch;
        }
        Err(error) if contention(&error) => {
            tracing::debug!(txn = %entry.txn, %error, "retained busy retired CLI image during read");
            return RetiredCleanup::Retained;
        }
        Err(error) => {
            tracing::warn!(txn = %entry.txn, %error, "retained retired CLI image after read failure");
            return RetiredCleanup::Retained;
        }
    }
    match candidate.delete() {
        Ok(()) => RetiredCleanup::Deleted,
        Err(error) => {
            if contention(&error) || permission_denied(&error) {
                tracing::debug!(txn = %entry.txn, %error, "retained verified retired CLI image");
            } else {
                tracing::warn!(txn = %entry.txn, %error, "failed to delete verified retired CLI image");
            }
            RetiredCleanup::Retained
        }
    }
}

fn collect_retired_binaries(bin: &Dir, previous: Option<&Journal>) -> Result<Vec<RetiredBinary>> {
    let Some(prev) = previous else {
        return Ok(Vec::new());
    };
    let mut candidates = Vec::with_capacity(prev.retired_binaries.len() + 1);
    for &entry in &prev.retired_binaries {
        if !candidates
            .iter()
            .any(|seen: &RetiredBinary| seen.txn == entry.txn)
        {
            candidates.push(entry);
        }
    }
    if prev.phase == Phase::Committed
        && let Some(old) = &prev.previous
        && !candidates.iter().any(|seen| seen.txn == prev.txn)
    {
        candidates.push(RetiredBinary {
            txn: prev.txn,
            stamp: old.binary,
        });
    }
    let mut retained = Vec::new();
    for entry in candidates {
        if cleanup_retired_binary(bin, entry) == RetiredCleanup::Retained {
            retained.push(entry);
        }
    }
    ensure!(
        retained.len() <= MAX_RETIRED_BINARIES,
        "too many busy retired CLI binaries ({} > {})",
        retained.len(),
        MAX_RETIRED_BINARIES
    );
    Ok(retained)
}

fn check_journal_budget(journal: &mut Journal) -> Result<()> {
    ensure!(
        journal.retired_binaries.len() <= MAX_RETIRED_BINARIES,
        "too many busy retired CLI binaries ({} > {})",
        journal.retired_binaries.len(),
        MAX_RETIRED_BINARIES
    );
    let original = std::mem::replace(&mut journal.phase, Phase::RecoveryRequired);
    let encoded = encode(journal);
    journal.phase = original;
    let bytes = encoded?;
    ensure!(
        bytes.len() as u64 <= MAX_RECORD,
        "transaction journal exceeds its size limit"
    );
    Ok(())
}

fn staged_file_matches(dir: &Dir, name: &str, stamp: Stamp, max: u64) -> Result<bool> {
    let Some(found) = Stamp::read(dir, name, max)? else {
        return Ok(false);
    };
    ensure!(found == stamp, "unexpected staged file {name}");
    Ok(true)
}

fn cleanup_file(dir: &Dir, name: &str, stamp: Stamp, max: u64) -> Result<()> {
    if staged_file_matches(dir, name, stamp, max)? {
        dir.remove(name, stamp.id)?;
    }
    Ok(())
}

// Before the journal is published only these private files can have changed.
// On a normal preparation failure remove precisely what this call wrote. A
// crash before publication can leave unreferenced staging files, not a live
// mutation or a reusable transaction name.
#[derive(Default)]
struct Preparing<'a>(Vec<(&'a Dir, &'a str, FileId)>);

impl<'a> Preparing<'a> {
    fn write(&mut self, dir: &'a Dir, name: &'a str, bytes: &[u8], max: u64) -> Result<Stamp> {
        let id = dir.write_new(name, bytes)?;
        self.0.push((dir, name, id));
        let stamp = Stamp::new(id, bytes);
        stamp.verify(dir, name, max)?;
        Ok(stamp)
    }
}

impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        for (dir, name, id) in self.0.drain(..).rev() {
            let _ = dir.remove(name, id);
        }
    }
}

struct Existing {
    receipt: Receipt,
    receipt_stamp: Stamp,
    receipt_bytes: Vec<u8>,
    binary_bytes: Vec<u8>,
}

pub(super) struct Success {
    code: &'static str,
    receipt: Receipt,
    line: String,
    recovered: Option<String>,
}

impl Installer {
    fn existing(&self) -> Result<Option<Existing>, InstallError> {
        let result = || -> Result<Option<Existing>> {
            let receipt = self.layout.state.read(RECEIPT, MAX_RECORD)?;
            let bin = self.layout.install.read(EXE, MAX_MEMBER_BYTES)?;
            match (receipt, bin) {
                (None, None) => Ok(None),
                (Some((rid, receipt_bytes)), Some((bid, binary_bytes))) => {
                    let receipt: Receipt = decode(&receipt_bytes)?;
                    ensure!(
                        receipt.target == self.target,
                        "receipt belongs to a different target"
                    );
                    ensure!(
                        receipt.binary == Stamp::new(bid, &binary_bytes),
                        "existing CLI differs from the managed receipt"
                    );
                    Ok(Some(Existing {
                        receipt,
                        receipt_stamp: Stamp::new(rid, &receipt_bytes),
                        receipt_bytes,
                        binary_bytes,
                    }))
                }
                _ => bail!("existing executable and managed receipt must both be absent or match"),
            }
        };
        result().map_err(|e| InstallError::ForeignPath(e.to_string()))
    }

    fn observe(&self, binary: Stamp, identity: &ArtifactIdentity) -> Result<String, InstallError> {
        let verify = || {
            binary
                .verify(&self.layout.install, EXE, MAX_MEMBER_BYTES)
                .map_err(|e| InstallError::Drift(e.to_string()))
        };
        verify()?;
        let line = self
            .probe
            .version_line(&self.layout.install.path(EXE))
            .map_err(InstallError::Probe)?;
        let expected = expected_line(identity.version().as_str());
        if line != expected {
            return Err(InstallError::VersionMismatch {
                expected,
                found: line,
            });
        }
        verify()?;
        Ok(line)
    }

    fn load_journal(&self) -> Result<Option<(FileId, Journal)>> {
        let Some((id, bytes)) = self.layout.state.read(JOURNAL, MAX_RECORD)? else {
            return Ok(None);
        };
        let journal: Journal = decode(&bytes)?;
        ensure!(
            journal.new.target == self.target,
            "journal belongs to a different target"
        );
        Ok(Some((id, journal)))
    }

    fn save_journal(&self, prev: Option<FileId>, journal: &Journal) -> Result<FileId> {
        let bytes = encode(journal)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORD,
            "transaction journal exceeds its size limit"
        );
        persist(&self.layout.state, JOURNAL, &bytes, prev)
    }

    #[cfg(test)]
    pub(super) fn append_retired_for_test(
        &self,
        entries: &[(Uuid, FileId, &[u8])],
    ) -> Result<FileId> {
        let (jid, mut journal) = self
            .load_journal()?
            .ok_or_else(|| anyhow::anyhow!("missing journal"))?;
        for &(txn, id, bytes) in entries {
            journal.retired_binaries.push(RetiredBinary {
                txn,
                stamp: Stamp::new(id, bytes),
            });
        }
        self.save_journal(Some(jid), &journal)
    }

    fn phase(
        &self,
        jid: &mut FileId,
        journal: &mut Journal,
        phase: Phase,
    ) -> Result<(), InstallError> {
        self.checkpoint(phase, true)?;
        let previous = std::mem::replace(&mut journal.phase, phase);
        match self.save_journal(Some(*jid), journal) {
            Ok(id) => *jid = id,
            Err(error) => {
                journal.phase = previous;
                return Err(if matches!(phase, Phase::RollingBack | Phase::RolledBack) {
                    let step = format!("record {phase:?}");
                    if self.layout.state.replace_contended(JOURNAL, &error) {
                        journal_contention(&step, &error)
                    } else {
                        InstallError::RecoveryRequired(format!("cannot {step}: {error:#}"))
                    }
                } else {
                    InstallError::io("persist journal", error)
                });
            }
        }
        self.checkpoint(phase, false)
    }

    fn checkpoint(&self, _phase: Phase, _before_record: bool) -> Result<(), InstallError> {
        #[cfg(test)]
        if self.interrupt == Some((_phase, _before_record)) {
            return Err(InstallError::Interrupted);
        }
        Ok(())
    }

    pub(super) fn apply_inner(
        &self,
        req: &Request<'_>,
        approval: &impl Fn() -> Result<Approval, InstallError>,
    ) -> Result<Success, InstallError> {
        let _lock = self.lease()?;
        let recovered = self.recover_locked()?;
        req.exec.validate()?;
        let authorized = self.approve(req, approval)?;
        let admitted = self.admit(req)?;
        let binary =
            archive::extract(req.artifact).map_err(|e| InstallError::Admission(e.to_string()))?;
        let existing = self.existing()?;
        if let Some(old) = &existing
            && old.receipt.identity == *admitted.identity()
            && old.receipt.artifact == *admitted.integrity()
            && old.receipt.manifest_sha256 == *req.operation.manifest_sha256()
            && old.receipt.binary.sha256 == ArtifactSha256::of(&binary)
        {
            self.reauthorize(req, approval, &authorized, &admitted)?;
            let line = self.observe(old.receipt.binary, &old.receipt.identity)?;
            old.receipt_stamp
                .verify(&self.layout.state, RECEIPT, MAX_RECORD)
                .map_err(|e| InstallError::Drift(e.to_string()))?;
            return Ok(Success {
                code: "no_op",
                receipt: existing.expect("matched existing").receipt,
                line,
                recovered,
            });
        }

        let bin_dir = self
            .layout
            .install
            .child("stage")
            .map_err(|e| InstallError::io("open binary staging", e))?;
        let state_dir = self
            .layout
            .state
            .child("stage")
            .map_err(|e| InstallError::io("open receipt staging", e))?;
        let previous_journal = self.load_journal().map_err(journal_read_error)?;
        let retired_binaries = collect_retired_binaries(
            &bin_dir,
            previous_journal.as_ref().map(|(_, journal)| journal),
        )
        .map_err(|e| InstallError::io("prepare retired binary tracking", e))?;
        let previous_journal = previous_journal.map(|(id, _)| id);

        let txn = Uuid::new_v4();
        let stage = Staged::new(&bin_dir, &state_dir, txn);
        let mut preparing = Preparing::default();
        let prepare = || -> Result<Journal> {
            let binary = preparing.write(&bin_dir, &stage.new_bin, &binary, MAX_MEMBER_BYTES)?;
            let new = Receipt {
                identity: admitted.identity().clone(),
                artifact: admitted.integrity().clone(),
                manifest_sha256: *req.operation.manifest_sha256(),
                package_id: admitted.claims().package_id().into(),
                publisher_key_id: admitted.publisher().as_str().into(),
                trust_set_id: admitted.trust_set_id().into(),
                trust_sequence: admitted.trust_sequence(),
                binary,
                plan_id: authorized.plan_id().into(),
                plan_digest: *authorized.plan_digest(),
                target: self.target.clone(),
                job_id: req.exec.job_id.clone(),
                exec_id: req.exec.exec_id.clone(),
            };
            let receipt =
                preparing.write(&state_dir, &stage.new_receipt, &encode(&new)?, MAX_RECORD)?;
            let previous = existing
                .map(|old| -> Result<Previous> {
                    let binary_copy = preparing.write(
                        &bin_dir,
                        &stage.bin_copy,
                        &old.binary_bytes,
                        MAX_MEMBER_BYTES,
                    )?;
                    let receipt_copy = preparing.write(
                        &state_dir,
                        &stage.receipt_copy,
                        &old.receipt_bytes,
                        MAX_RECORD,
                    )?;
                    Ok(Previous {
                        binary: old.receipt.binary,
                        receipt: old.receipt_stamp,
                        binary_copy,
                        receipt_copy,
                    })
                })
                .transpose()?;
            let mut journal = Journal {
                txn,
                phase: Phase::Prepared,
                new,
                receipt,
                previous,
                retired_binaries,
            };
            check_journal_budget(&mut journal)?;
            Ok(journal)
        };
        let mut journal =
            prepare().map_err(|e| InstallError::io("prepare and verify staging", e))?;
        drop(binary);
        let mut jid = match self.save_journal(previous_journal, &journal) {
            Ok(id) => id,
            Err(error) => {
                // A failed write-through move may have published Prepared.
                // Keep its staging unless the source or destination proves otherwise.
                if !error.is::<NotPublished>()
                    && !matches!(
                        self.load_journal(),
                        Ok(visible) if visible.as_ref().map(|(id, _)| *id) == previous_journal
                    )
                {
                    preparing.0.clear();
                }
                return Err(InstallError::io(
                    "persist journal",
                    format_args!("{error:#}"),
                ));
            }
        };
        preparing.0.clear();
        self.checkpoint(Phase::Prepared, false)?;

        let mut advance = || -> Result<String, InstallError> {
            self.reauthorize(req, approval, &authorized, &admitted)?;
            if let Some(old) = &journal.previous {
                old.binary
                    .verify(&self.layout.install, EXE, MAX_MEMBER_BYTES)
                    .map_err(|e| InstallError::Drift(e.to_string()))?;
                old.receipt
                    .verify(&self.layout.state, RECEIPT, MAX_RECORD)
                    .map_err(|e| InstallError::Drift(e.to_string()))?;
                self.layout
                    .install
                    .rename(EXE, old.binary.id, &bin_dir, &stage.old_bin, None)
                    .map_err(|e| {
                        InstallError::io("retire previous CLI (in-use images are not stopped)", e)
                    })?;
            }
            self.phase(&mut jid, &mut journal, Phase::Retired)?;
            self.reauthorize(req, approval, &authorized, &admitted)?;
            bin_dir
                .rename(
                    &stage.new_bin,
                    journal.new.binary.id,
                    &self.layout.install,
                    EXE,
                    None,
                )
                .map_err(|e| InstallError::io("promote CLI", e))?;
            self.phase(&mut jid, &mut journal, Phase::Promoted)?;
            let line = self.observe(journal.new.binary, &journal.new.identity)?;
            self.reauthorize(req, approval, &authorized, &admitted)?;
            if let Some(old) = &journal.previous {
                self.layout
                    .state
                    .rename(
                        RECEIPT,
                        old.receipt.id,
                        &state_dir,
                        &stage.old_receipt,
                        None,
                    )
                    .map_err(|e| InstallError::io("retire previous receipt", e))?;
            }
            self.phase(&mut jid, &mut journal, Phase::ReceiptRetired)?;
            state_dir
                .rename(
                    &stage.new_receipt,
                    journal.receipt.id,
                    &self.layout.state,
                    RECEIPT,
                    None,
                )
                .map_err(|e| InstallError::io("publish receipt", e))?;
            self.phase(&mut jid, &mut journal, Phase::ReceiptWritten)?;
            self.verify_pair(Some((journal.new.binary, journal.receipt)))
                .map_err(|error| InstallError::Inconsistent(error.to_string()))?;
            self.phase(&mut jid, &mut journal, Phase::Committed)?;
            Ok(line)
        };

        let line = match advance() {
            Ok(line) => line,
            Err(InstallError::Interrupted) => return Err(InstallError::Interrupted),
            Err(error) => {
                // Re-read rather than guessing which side of a failed metadata
                // flush is visible. A committed install is never rolled back.
                let observed = match self.load_journal() {
                    Ok(Some((_, observed))) => observed,
                    Ok(None) => {
                        return Err(InstallError::RecoveryRequired(format!(
                            "{error}; transaction journal disappeared"
                        )));
                    }
                    Err(read) => {
                        return Err(InstallError::RecoveryRequired(format!(
                            "{error}; cannot reload transaction journal: {}",
                            journal_read_error(read)
                        )));
                    }
                };
                if observed.phase == Phase::Committed {
                    return Err(InstallError::RecoveryRequired(error.to_string()));
                }
                let old = journal.previous.as_ref().map(|p| (p.binary, p.receipt));
                let untouched = self.verify_pair(old).is_ok();
                if let Err(recovery) = self.recover_locked() {
                    return Err(match recovery {
                        InstallError::RecoveryRequired(detail) => {
                            InstallError::RecoveryRequired(format!("{error}; {detail}"))
                        }
                        other => other,
                    });
                }
                return Err(if untouched {
                    error
                } else {
                    InstallError::RolledBack {
                        cause: error.to_string(),
                    }
                });
            }
        };
        // The verified live pair is durable. Retry cleanup under the lease
        // while this committed transaction remains current.
        let _ = stage.cleanup(&journal);
        Ok(Success {
            code: if journal.previous.is_some() {
                "updated"
            } else {
                "installed"
            },
            receipt: journal.new,
            line,
            recovered,
        })
    }

    fn verify_pair(&self, expected: Option<(Stamp, Stamp)>) -> Result<()> {
        let binary = Stamp::read(&self.layout.install, EXE, MAX_MEMBER_BYTES)?;
        let receipt = Stamp::read(&self.layout.state, RECEIPT, MAX_RECORD)?;
        let (want_bin, want_receipt) = expected.unzip();
        ensure!(
            (binary, receipt) == (want_bin, want_receipt),
            "binary and receipt differ from the recorded pair"
        );
        Ok(())
    }

    pub(super) fn recover_locked(&self) -> Result<Option<String>, InstallError> {
        let loaded = self.load_journal().map_err(|error| {
            if contention(&error) {
                journal_contention("read journal", &error)
            } else {
                InstallError::JournalCorrupt(format!("{error:#}"))
            }
        })?;
        let Some((mut jid, mut journal)) = loaded else {
            return Ok(None);
        };
        if journal.phase == Phase::RecoveryRequired {
            return Err(InstallError::RecoveryRequired(format!(
                "transaction {} is frozen",
                journal.txn
            )));
        }
        let old = journal.previous.as_ref().map(|p| (p.binary, p.receipt));
        let open_stage = || -> Result<_> {
            Ok((
                self.layout.install.child("stage")?,
                self.layout.state.child("stage")?,
            ))
        };
        let (bin_dir, state_dir) =
            open_stage().map_err(|e| InstallError::RecoveryRequired(e.to_string()))?;
        let stage = Staged::new(&bin_dir, &state_dir, journal.txn);
        let pending = !matches!(journal.phase, Phase::Committed | Phase::RolledBack);
        let result = match journal.phase {
            Phase::Committed => self.verify_pair(Some((journal.new.binary, journal.receipt))),
            Phase::RolledBack => self.verify_pair(old),
            _ => {
                if journal.phase != Phase::RollingBack {
                    self.phase(&mut jid, &mut journal, Phase::RollingBack)?;
                }
                self.restore(&stage, &journal)
                    .and_then(|()| self.verify_pair(old))
            }
        };
        if let Err(error) = result {
            if contention(&error) {
                // Keep the durable intent and backups. A later lease can
                // reconcile the same file IDs after the handle is closed.
                return Err(InstallError::RecoveryRequired(format!(
                    "recovery deferred by file sharing: {error}"
                )));
            }
            // Never discard backups after a failed restore. In particular an
            // unknown destination must survive untouched for operator analysis.
            if let Err(freeze) = self.phase(&mut jid, &mut journal, Phase::RecoveryRequired) {
                return Err(InstallError::RecoveryRequired(format!(
                    "{error}; cannot persist freeze: {freeze}"
                )));
            }
            return Err(InstallError::RecoveryRequired(error.to_string()));
        }
        if pending {
            self.phase(&mut jid, &mut journal, Phase::RolledBack)?;
        }
        stage
            .cleanup(&journal)
            .map_err(|e| InstallError::io("clean terminal staging", e))?;
        Ok(pending.then(|| journal.txn.to_string()))
    }

    fn restore(&self, stage: &Staged<'_>, journal: &Journal) -> Result<()> {
        for slot in self.slots(stage, journal) {
            slot.check_restore()?;
        }
        for slot in self.slots(stage, journal) {
            slot.restore()?;
        }
        Ok(())
    }

    fn slots<'a>(&'a self, stage: &'a Staged<'a>, journal: &'a Journal) -> [Slot<'a>; 2] {
        [
            Slot {
                live: &self.layout.install,
                stage: stage.bin,
                live_name: EXE,
                new_name: &stage.new_bin,
                old_name: &stage.old_bin,
                copy_name: &stage.bin_copy,
                new: journal.new.binary,
                old: journal.previous.as_ref().map(|p| (p.binary, p.binary_copy)),
                max: MAX_MEMBER_BYTES,
            },
            Slot {
                live: &self.layout.state,
                stage: stage.state,
                live_name: RECEIPT,
                new_name: &stage.new_receipt,
                old_name: &stage.old_receipt,
                copy_name: &stage.receipt_copy,
                new: journal.receipt,
                old: journal
                    .previous
                    .as_ref()
                    .map(|p| (p.receipt, p.receipt_copy)),
                max: MAX_RECORD,
            },
        ]
    }
}

fn journal_read_error(error: anyhow::Error) -> InstallError {
    if contention(&error) {
        InstallError::io("read journal (file sharing)", format_args!("{error:#}"))
    } else {
        InstallError::JournalCorrupt(format!("{error:#}"))
    }
}

fn journal_contention(step: &str, error: &anyhow::Error) -> InstallError {
    InstallError::RecoveryRequired(format!(
        "recovery deferred by journal sharing: {step}: {error:#}"
    ))
}

struct Slot<'a> {
    live: &'a Dir,
    stage: &'a Dir,
    live_name: &'static str,
    new_name: &'a str,
    old_name: &'a str,
    copy_name: &'a str,
    new: Stamp,
    old: Option<(Stamp, Stamp)>,
    max: u64,
}

impl Slot<'_> {
    fn check_restore(&self) -> Result<()> {
        let live = Stamp::read(self.live, self.live_name, self.max)?;
        let original = self.old.map(|(s, _)| s);
        if live == original {
            return Ok(());
        }
        ensure!(
            live.is_none() || live == Some(self.new),
            "unknown file at {}",
            self.live_name
        );
        if let Some((old, copy)) = self.old {
            old.verify(self.stage, self.old_name, self.max)?;
            copy.verify(self.stage, self.copy_name, self.max)?;
            ensure!(
                (old.sha256, old.size) == (copy.sha256, copy.size),
                "backup differs from retired file"
            );
        }
        if live.is_some() {
            ensure!(
                Stamp::read(self.stage, self.new_name, self.max)?.is_none(),
                "new staging name is occupied"
            );
        }
        Ok(())
    }

    fn restore(&self) -> Result<()> {
        let live = Stamp::read(self.live, self.live_name, self.max)?;
        if live == self.old.map(|(s, _)| s) {
            return Ok(());
        }
        if let Some(stamp) = live {
            ensure!(stamp == self.new, "unknown file at {}", self.live_name);
            self.live
                .rename(self.live_name, stamp.id, self.stage, self.new_name, None)?;
        }
        if let Some((old, _)) = self.old {
            self.stage
                .rename(self.old_name, old.id, self.live, self.live_name, None)?;
        }
        Ok(())
    }
}

pub(super) fn result_record(result: Result<Success, InstallError>) -> ResultRecord {
    match result {
        Ok(success) => ResultRecord {
            status: if success.code == "no_op" {
                ResultStatus::NoOp
            } else {
                ResultStatus::InstalledVerified
            },
            code: success.code.into(),
            detail: String::new(),
            installed_verified: true,
            version: Some(success.receipt.identity.version().as_str().into()),
            binary_sha256: Some(success.receipt.binary.sha256.into()),
            execution: ExecutionObservation::VersionObserved { line: success.line },
            recovered: success.recovered,
            staging_cleanup: None,
        },
        Err(error) => ResultRecord {
            status: match error.class() {
                FailureClass::Rejected => ResultStatus::Rejected,
                FailureClass::RolledBack => ResultStatus::RolledBack,
                FailureClass::RecoveryRequired => ResultStatus::RecoveryRequired,
            },
            code: error.code().into(),
            detail: error.to_string(),
            installed_verified: false,
            version: None,
            binary_sha256: None,
            execution: ExecutionObservation::NotObserved,
            recovered: None,
            staging_cleanup: None,
        },
    }
}

#[cfg(test)]
mod unit_tests {
    use kanade_shared::artifact::{ArtifactRole, DistroAbi, PackageFormat, TargetArch, TargetOs};

    use super::*;

    #[test]
    fn journal_budget_checks_longest_phase_against_max_record() {
        let id = ArtifactIdentity::new(
            ArtifactRole::Cli,
            "1.0.0".parse().unwrap(),
            TargetOs::Windows,
            TargetArch::X86_64,
            DistroAbi::Msvc,
            PackageFormat::Zip,
        )
        .unwrap();
        let digest = ArtifactSha256::of(b"sample");
        let stamp = Stamp {
            id: FileId::zero_for_test(),
            sha256: digest,
            size: 16,
        };
        let mut journal = Journal {
            txn: Uuid::new_v4(),
            phase: Phase::Prepared,
            new: Receipt {
                identity: id,
                artifact: ArtifactIntegrity {
                    sha256: digest,
                    size_bytes: 16,
                },
                manifest_sha256: digest,
                package_id: "com.kanade.cli".into(),
                publisher_key_id: "key".into(),
                trust_set_id: "trust".into(),
                trust_sequence: 1,
                binary: stamp,
                plan_id: String::new(),
                plan_digest: digest,
                target: "windows-pc".into(),
                job_id: "job".into(),
                exec_id: "exec".into(),
            },
            receipt: stamp,
            previous: None,
            retired_binaries: Vec::new(),
        };
        let base_prepared = encode(&journal).unwrap().len() as u64;
        // Pad plan_id so Prepared fits in MAX_RECORD while RecoveryRequired (+9 bytes) exceeds it.
        let pad = (MAX_RECORD - base_prepared - 4) as usize;
        journal.new.plan_id = "p".repeat(pad);
        assert!(encode(&journal).unwrap().len() as u64 <= MAX_RECORD);
        assert!(check_journal_budget(&mut journal).is_err());
        assert_eq!(journal.phase, Phase::Prepared);

        // Trimming enough room for RecoveryRequired makes the budget check pass.
        journal.new.plan_id.truncate(pad - 16);
        assert!(check_journal_budget(&mut journal).is_ok());
        assert_eq!(journal.phase, Phase::Prepared);
    }
}
