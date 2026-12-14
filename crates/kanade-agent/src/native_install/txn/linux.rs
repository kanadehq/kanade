//! Linux never rolls forward. Each exchange keeps its displaced inode in the
//! original staging slot until the transaction is terminal. Reversing the
//! exchange is itself restartable, even if both releases have identical bytes.

use std::io::Read;
#[cfg(target_os = "linux")]
use std::{io::Write, os::fd::AsRawFd};

use sha2::{Digest, Sha256};

#[cfg(target_os = "linux")]
use super::super::fs::{fstat_file, sync_fd};
use super::*;

impl Installer {
    /// Offline only. The architecture is the running agent's, not the plan's
    /// or the archive's. The production paths and lock are not opened here.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn new_linux(roots: Roots) -> Self {
        #[cfg(target_arch = "x86_64")]
        let target = CliTarget::LinuxX64;
        #[cfg(target_arch = "aarch64")]
        let target = CliTarget::LinuxArm64;
        Self::for_target(
            roots,
            Box::new(super::super::probe::RealProbe::default()),
            target,
        )
    }

    /// Repair an interrupted local Linux CLI transaction without accepting any
    /// deployment input or executing the CLI. Revocation/expiry cannot prevent
    /// restoration of the previously verified pair.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub fn recover_linux(&self) -> R<Option<String>> {
        if !self.target.is_linux() {
            return Err(InstallError::Unsupported(
                "not a Linux CLI installer".into(),
            ));
        }
        self.validate_roots()?;
        let deploy = match self.open_deploy(None) {
            Ok(deploy) => deploy,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(InstallError::UnsafeRoot(format!("deploy directory: {e}"))),
        };
        let _lock = self.lock(&deploy)?;
        let journal = self.read_journal(&deploy)?;
        if journal.is_none() {
            return Ok(None);
        }
        let ctx = self
            .open_ctx(deploy, false)
            .map_err(|e| InstallError::RecoveryRequired(e.to_string()))?;
        self.recover(&ctx, journal)
    }

    pub(super) fn reject_orphaned_staging(&self, ctx: &Ctx) -> R<()> {
        for (dir, name) in [
            (&ctx.staging, STAGED),
            (&ctx.staging, RESTORE),
            (&ctx.staging, DISCARD),
            (&ctx.deploy, RECEIPT_TMP),
        ] {
            if dir
                .stat(name)
                .map_err(|e| io_err("inspect staging", e))?
                .is_some()
            {
                return Err(InstallError::RecoveryRequired(format!(
                    "found {name} without a journal; retained"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn clean_linux_terminal(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        // Never rewrite a durable terminal record: it is the evidence for
        // retrying cleanup, and no journal temporary file is needed.
        self.clean_verified_linux_staging(ctx, j)
            .map_err(|e| match e {
                InstallError::Interrupted => e,
                _ => InstallError::RecoveryRequired(format!(
                    "cannot safely clean up Linux staging: {e}"
                )),
            })
    }

    fn clean_verified_linux_staging(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        let (bin_expected, receipt_expected) = match j.phase {
            Phase::Committed => {
                let pairs = LinuxPairs::new(ctx, j)?;
                (pairs.old_binary, pairs.old_receipt.cloned())
            }
            Phase::RolledBack => {
                let pairs = LinuxPairs::new(ctx, j)?;
                (
                    Some(pairs.evidence.new_binary.clone()),
                    Some(pairs.evidence.new_receipt.clone()),
                )
            }
            Phase::Abandoned => match (&j.linux_swap, &j.linux_staged) {
                (Some(_), Some(_)) => {
                    return Err(InstallError::Inconsistent(
                        "Linux journal contains conflicting swap and partial staging evidence"
                            .into(),
                    ));
                }
                (Some(_), None) => {
                    let pairs = LinuxPairs::new(ctx, j)?;
                    (
                        Some(pairs.evidence.new_binary.clone()),
                        Some(pairs.evidence.new_receipt.clone()),
                    )
                }
                (None, Some(staged)) => {
                    validate_linux_staged(j, staged)?;
                    (Some(staged.new_binary.clone()), staged.new_receipt.clone())
                }
                // A crash or failure before binary staging was verified leaves
                // no recorded identity; any leftover file is treated as unknown.
                (None, None) => (None, None),
            },
            _ => {
                return Err(InstallError::Inconsistent(format!(
                    "cannot run Linux terminal cleanup in phase {:?}",
                    j.phase
                )));
            }
        };
        let binary = Pair::binary(ctx);
        let receipt = Pair::receipt(ctx);
        let bin_capture = format!("{STAGED}.cleanup-{}", j.txn_id);
        let receipt_capture = format!("{RECEIPT_TMP}.cleanup-{}", j.txn_id);
        // Check both slots before moving either. Recheck the inode actually
        // captured by rename, not the inode previously observed at the source.
        for (pair, capture, expected) in [
            (&receipt, &receipt_capture, receipt_expected.as_ref()),
            (&binary, &bin_capture, bin_expected.as_ref()),
        ] {
            pair.check_cleanup(capture, expected)?;
        }
        receipt.clean_stage(self, &receipt_capture, receipt_expected.as_ref())?;
        binary.clean_stage(self, &bin_capture, bin_expected.as_ref())
    }

    pub(super) fn prepare_linux_swap(
        &self,
        ctx: &Ctx,
        pkg: &VerifiedPackage,
        j: &mut JournalBody,
        created_binary: Stat,
        receipt_raw: Option<&[u8]>,
    ) -> R<()> {
        let new_binary = Pair::binary(ctx)
            .verify_stage(created_binary, pkg.binary_sha256, pkg.binary.len())?
            .ok_or_else(|| {
                InstallError::Inconsistent(
                    "the staged executable does not match the verified bytes".into(),
                )
            })?;
        // Persist verified binary staging evidence before creating the staged
        // receipt, so a transient receipt-staging failure can safely clean up
        // the binary without freezing the installation.
        j.linux_staged = Some(LinuxStaged {
            new_binary: new_binary.clone(),
            new_receipt: None,
        });
        self.write_journal(ctx, j)?;

        let new_raw = Receipt::new(j.new_receipt.clone()).to_bytes();
        let created_receipt = self.write_linux_staged_receipt(ctx, j, &new_raw)?;
        let receipt = Pair::receipt(ctx);
        let new_receipt = receipt
            .verify_stage(created_receipt, digest(&new_raw), new_raw.len())?
            .ok_or_else(|| {
                InstallError::Inconsistent("staged receipt failed verification".into())
            })?;
        let old_receipt = receipt.observe(&ctx.deploy, RECEIPT_NAME)?;
        if old_receipt.as_ref().map(|r| r.sha256) != receipt_raw.map(digest) {
            return Err(InstallError::Concurrent(
                "the old receipt changed before swap".into(),
            ));
        }
        j.linux_swap = Some(LinuxSwap {
            new_binary,
            old_receipt,
            new_receipt,
        });
        j.linux_staged = None;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn write_linux_staged_receipt(&self, ctx: &Ctx, j: &mut JournalBody, bytes: &[u8]) -> R<Stat> {
        // Preferred: an unnamed file, so a failure before publication leaves
        // no name behind. Filesystems without O_TMPFILE, and environments
        // where neither procfs nor CAP_DAC_READ_SEARCH can name the
        // descriptor, fall back to an exclusive named create below.
        let unnamed = match ctx.deploy.create_unnamed(0o600, ctx.owner) {
            Ok(file) => Some(file),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)
                ) =>
            {
                None
            }
            Err(e) => return Err(io_err("stage receipt", e)),
        };
        if let Some(mut file) = unnamed {
            self.hit(Point::StageReceipt)?;
            file.write_all(bytes)
                .and_then(|_| sync_fd(file.as_raw_fd()))
                .map_err(|e| io_err("stage receipt", e))?;
            let created = fstat_file(&file).map_err(|e| io_err("stat staged receipt", e))?;
            // A failed write leaves no name to unlink. If publication succeeds
            // but a later operation fails, recovery already knows this inode.
            j.linux_staged
                .as_mut()
                .expect("binary evidence recorded")
                .new_receipt = Some(FileEvidence::new(created, digest(bytes)));
            self.write_journal(ctx, j)?;
            match ctx.deploy.publish_unnamed(&file, RECEIPT_TMP) {
                Ok(()) => {
                    self.hit(Point::AfterStageReceiptPublish)?;
                    ctx.deploy
                        .fsync()
                        .map_err(|e| io_err("sync staged receipt", e))?;
                    return Ok(created);
                }
                // The descriptor cannot be named here; nothing was published.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::EPERM | libc::EACCES | libc::EINVAL)
                    ) => {}
                Err(e) => return Err(io_err("publish staged receipt", e)),
            }
        } else {
            self.hit(Point::StageReceipt)?;
        }
        // Exclusive named create (never replaces an existing name). The
        // content is complete before its identity is recorded, so recovery
        // never matches a partial file; a crash in between leaves an
        // unidentified file that is retained.
        let created = ctx
            .deploy
            .write_new_stat(RECEIPT_TMP, bytes, 0o600, ctx.owner)
            .map_err(|e| io_err("stage receipt", e))?;
        j.linux_staged
            .as_mut()
            .expect("binary evidence recorded")
            .new_receipt = Some(FileEvidence::new(created, digest(bytes)));
        if let Err(e) = self.write_journal(ctx, j) {
            // Still the file this call created: remove only that inode.
            let _ = ctx.deploy.unlink_if_same(RECEIPT_TMP, &created);
            return Err(e);
        }
        self.hit(Point::AfterStageReceiptPublish)?;
        ctx.deploy
            .fsync()
            .map_err(|e| io_err("sync staged receipt", e))?;
        Ok(created)
    }

    #[cfg(not(target_os = "linux"))]
    fn write_linux_staged_receipt(&self, _: &Ctx, _: &mut JournalBody, _: &[u8]) -> R<Stat> {
        Err(InstallError::Unsupported(
            "Linux receipt staging requires Linux".into(),
        ))
    }

    pub(super) fn linux_before_swap(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        let pairs = LinuxPairs::new(ctx, j)?;
        let (binary, receipt) = pairs.positions()?;
        pairs.verify_backups(ctx)?;
        if binary || receipt {
            return Err(InstallError::Concurrent(
                "files moved before the executable swap".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn linux_commit_receipt(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        let pairs = LinuxPairs::new(ctx, j)?;
        if pairs.positions()? != (true, false) {
            return Err(InstallError::Concurrent(
                "files moved before the receipt swap".into(),
            ));
        }
        pairs.receipt.move_to(true, pairs.old_receipt.is_some())?;
        self.hit(Point::AfterReceiptSwap)?;
        if pairs.positions()? != (true, true) {
            return Err(InstallError::Concurrent(
                "installed pair failed verification".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn rollback_linux(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
    ) -> Result<(), RollbackStop> {
        let restore = (|| -> R<()> {
            if let Err(e) = self.persist(ctx, j, Phase::RollingBack) {
                if matches!(e, InstallError::Interrupted) {
                    return Err(e);
                }
                // The durable swap intent recognizes both sides of an exchange,
                // including a rollback that only restored one of the two files.
                // A visible commit (e.g. after a failed directory fsync) is not
                // an intent from which a later restart could resume this rollback.
                let resumable = self.read_journal(&ctx.deploy)?.is_some_and(|disk| {
                    disk.txn_id == j.txn_id
                        && disk.linux_swap == j.linux_swap
                        && matches!(
                            disk.phase,
                            Phase::Swapping
                                | Phase::Swapped
                                | Phase::ReceiptWritten
                                | Phase::RollingBack
                        )
                });
                if !resumable {
                    return Err(e);
                }
            }
            let pairs = LinuxPairs::new(ctx, j)?;
            // Do not touch either live name until both positions and the
            // retained backups have been verified.
            let (binary, receipt) = pairs.positions()?;
            pairs.verify_backups(ctx)?;
            if binary {
                self.hit(Point::RestoreSwap)?;
                if pairs.positions()? != (true, receipt) {
                    return Err(InstallError::Concurrent(
                        "files moved before restoring the executable".into(),
                    ));
                }
                pairs.binary.move_to(false, pairs.old_binary.is_some())?;
                self.hit(Point::AfterRestoreSwap)?;
            }
            if receipt {
                self.hit(Point::RestoreReceipt)?;
                if pairs.positions()? != (false, true) {
                    return Err(InstallError::Concurrent(
                        "files moved before restoring the receipt".into(),
                    ));
                }
                pairs.receipt.move_to(false, pairs.old_receipt.is_some())?;
            }
            if pairs.positions()? != (false, false) {
                return Err(InstallError::Inconsistent(
                    "restored pair failed verification".into(),
                ));
            }
            // Retry after a crash can observe the restored names even if the
            // previous attempt died before syncing the rename.
            ctx.install
                .fsync()
                .and_then(|_| ctx.staging.fsync())
                .and_then(|_| ctx.deploy.fsync())
                .map_err(|e| io_err("sync restored pair", e))?;
            self.persist(ctx, j, Phase::RolledBack)
        })();
        restore.map_err(|e| match e {
            InstallError::Interrupted => RollbackStop::Crash,
            e => RollbackStop::Failed(e.to_string()),
        })
    }
}

impl FileEvidence {
    fn new(stat: Stat, sha256: ArtifactSha256) -> Self {
        Self {
            id: [stat.dev, stat.ino],
            sha256,
            size: stat.size,
        }
    }
}

struct Pair<'a> {
    live: &'a Dir,
    live_name: &'static str,
    staged: &'a Dir,
    staged_name: &'static str,
    owner: Owner,
    mode: u32,
    max: u64,
}

impl<'a> Pair<'a> {
    fn binary(ctx: &'a Ctx) -> Self {
        Self {
            live: &ctx.install,
            live_name: INSTALL_NAME,
            staged: &ctx.staging,
            staged_name: STAGED,
            owner: ctx.owner,
            mode: INSTALL_MODE,
            max: MAX_STREAM_BYTES,
        }
    }

    fn receipt(ctx: &'a Ctx) -> Self {
        Self {
            live: &ctx.deploy,
            live_name: RECEIPT_NAME,
            staged: &ctx.deploy,
            staged_name: RECEIPT_TMP,
            owner: ctx.owner,
            mode: 0o600,
            max: MAX_STATE_FILE_BYTES,
        }
    }

    fn observe(&self, dir: &Dir, name: &str) -> R<Option<FileEvidence>> {
        observe(dir, name, self.owner, self.mode, self.max)
    }

    fn verify_stage(
        &self,
        created: Stat,
        sha256: ArtifactSha256,
        size: usize,
    ) -> R<Option<FileEvidence>> {
        Ok(self
            .observe(self.staged, self.staged_name)?
            .filter(|found| {
                found.id == [created.dev, created.ino]
                    && found.sha256 == sha256
                    && found.size == size as u64
            }))
    }

    fn check_cleanup(&self, capture: &str, expected: Option<&FileEvidence>) -> R<()> {
        let stage = self.observe(self.staged, self.staged_name)?;
        let captured = self.observe(self.staged, capture)?;
        if (stage.is_some() && captured.is_some())
            || stage
                .as_ref()
                .or(captured.as_ref())
                .is_some_and(|found| Some(found) != expected)
        {
            return Err(self.unidentified_stage());
        }
        Ok(())
    }

    fn clean_stage(
        &self,
        installer: &Installer,
        capture: &str,
        expected: Option<&FileEvidence>,
    ) -> R<()> {
        let mut moved = false;
        if self
            .staged
            .stat(self.staged_name)
            .map_err(|e| io_err("inspect stage", e))?
            .is_some()
        {
            installer.hit(Point::BeforeStageCapture)?;
            // Never unlink the shared staging name. Capture its current entry
            // in the transaction's private cleanup slot, without replacement.
            self.staged
                .rename_to(
                    self.staged_name,
                    self.staged,
                    capture,
                    RenameMode::NoReplace,
                )
                .map_err(|e| io_err("capture stage for cleanup", e))?;
            moved = true;
        }
        if self
            .staged
            .stat(capture)
            .map_err(|e| io_err("inspect captured stage", e))?
            .is_some()
        {
            installer.hit(Point::BeforeCapturedStageUnlink)?;
            match self.observe(self.staged, capture) {
                Ok(Some(found)) if Some(&found) == expected => {
                    self.staged
                        .unlink(capture)
                        .map_err(|e| io_err("clean captured stage", e))?;
                }
                _ => {
                    if moved {
                        // Put a raced replacement back, but never overwrite a
                        // new occupant. On conflict both names remain intact.
                        self.staged
                            .rename_to(
                                capture,
                                self.staged,
                                self.staged_name,
                                RenameMode::NoReplace,
                            )
                            .and_then(|()| self.staged.fsync())
                            .map_err(|e| io_err("restore unidentified captured stage", e))?;
                    }
                    return Err(self.unidentified_stage());
                }
            }
        }
        self.check_cleanup(capture, None)?;
        // Absence may be from a crash after unlink but before fsync.
        self.staged
            .fsync()
            .map_err(|e| io_err("sync staging cleanup", e))
    }

    fn unidentified_stage(&self) -> InstallError {
        InstallError::Concurrent(format!(
            "unidentified file in {}; retained",
            self.staged_name
        ))
    }

    /// False = original state, true = after swap. No inference from digest
    /// alone or from absence of a file expected to still be in either slot.
    fn position(&self, old: Option<&FileEvidence>, new: &FileEvidence) -> R<bool> {
        let live = self.observe(self.live, self.live_name)?;
        let staged = self.observe(self.staged, self.staged_name)?;
        if live.as_ref() == old && staged.as_ref() == Some(new) {
            Ok(false)
        } else if live.as_ref() == Some(new) && staged.as_ref() == old {
            Ok(true)
        } else {
            Err(InstallError::Concurrent(format!(
                "unidentified file in {} or {}",
                self.live_name, self.staged_name
            )))
        }
    }

    fn move_to(&self, forward: bool, updating: bool) -> R<()> {
        let mode = if updating {
            RenameMode::Swap
        } else {
            RenameMode::NoReplace
        };
        let result = if forward {
            self.staged
                .rename_to(self.staged_name, self.live, self.live_name, mode)
        } else {
            self.live
                .rename_to(self.live_name, self.staged, self.staged_name, mode)
        };
        result
            .and_then(|_| self.live.fsync())
            .and_then(|_| {
                if std::ptr::eq(self.live, self.staged) {
                    Ok(())
                } else {
                    self.staged.fsync()
                }
            })
            .map_err(|e| io_err("move transaction file", e))
    }
}

struct LinuxPairs<'a> {
    binary: Pair<'a>,
    receipt: Pair<'a>,
    old_binary: Option<FileEvidence>,
    old_receipt: Option<&'a FileEvidence>,
    evidence: &'a LinuxSwap,
}

impl<'a> LinuxPairs<'a> {
    fn new(ctx: &'a Ctx, j: &'a JournalBody) -> R<Self> {
        let missing =
            || InstallError::Inconsistent("Linux swap evidence is missing or invalid".into());
        if j.linux_staged.is_some() {
            return Err(missing());
        }
        let evidence = j.linux_swap.as_ref().ok_or_else(missing)?;
        let old_binary = match (j.kind, &j.prev, &evidence.old_receipt) {
            (InstallKind::Fresh, None, None) => None,
            (InstallKind::Update, Some(p), Some(old))
                if p.had_receipt && p.mode == INSTALL_MODE && old.id != evidence.new_receipt.id =>
            {
                let id = p
                    .file_id
                    .filter(|id| *id != evidence.new_binary.id)
                    .ok_or_else(missing)?;
                Some(FileEvidence {
                    id,
                    sha256: p.binary_sha256,
                    size: p.binary_size_bytes,
                })
            }
            _ => return Err(missing()),
        };
        let new_receipt_raw = Receipt::new(j.new_receipt.clone()).to_bytes();
        if evidence.new_binary.sha256 != j.new_receipt.binary_sha256
            || evidence.new_binary.size != j.new_receipt.binary_size_bytes
            || evidence.new_receipt.sha256 != digest(&new_receipt_raw)
            || evidence.new_receipt.size != new_receipt_raw.len() as u64
            || evidence.new_binary.id == evidence.new_receipt.id
        {
            return Err(missing());
        }
        Ok(Self {
            binary: Pair::binary(ctx),
            receipt: Pair::receipt(ctx),
            old_binary,
            old_receipt: evidence.old_receipt.as_ref(),
            evidence,
        })
    }

    fn verify_backups(&self, ctx: &Ctx) -> R<()> {
        if let (Some(bin), Some(rcpt)) = (&self.old_binary, self.old_receipt) {
            verify_backup(ctx, BACKUP_BIN, MAX_STREAM_BYTES, bin)?;
            verify_backup(ctx, BACKUP_RECEIPT, MAX_STATE_FILE_BYTES, rcpt)?;
        }
        Ok(())
    }

    fn positions(&self) -> R<(bool, bool)> {
        Ok((
            self.binary
                .position(self.old_binary.as_ref(), &self.evidence.new_binary)?,
            self.receipt
                .position(self.old_receipt, &self.evidence.new_receipt)?,
        ))
    }
}

fn observe(dir: &Dir, name: &str, owner: Owner, mode: u32, max: u64) -> R<Option<FileEvidence>> {
    let Some(at) = dir
        .stat(name)
        .map_err(|e| io_err("inspect transaction name", e))?
    else {
        return Ok(None);
    };
    if at.kind != Kind::Regular {
        return Err(InstallError::ForeignPath(format!(
            "{name} is not a regular file"
        )));
    }
    let (file, st) = dir
        .open_read(name)
        .map_err(|e| io_err("open transaction file", e))?;
    if !at.same_file(&st)
        || st.uid != owner.uid
        || st.gid != owner.gid
        || st.mode != mode
        || st.nlink != 1
        || st.size > max
    {
        return Err(InstallError::Concurrent(format!(
            "{name} has unexpected file metadata"
        )));
    }
    let mut input = file.take(st.size + 1);
    let mut hash = Sha256::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let n = input
            .read(&mut chunk)
            .map_err(|e| io_err("hash transaction file", e))?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    if input.limit() != 1 {
        return Err(InstallError::Concurrent(format!(
            "{name} changed size during verification"
        )));
    }
    Ok(Some(FileEvidence::new(
        st,
        ArtifactSha256::from_bytes(hash.finalize().into()),
    )))
}

fn validate_linux_staged(j: &JournalBody, staged: &LinuxStaged) -> R<()> {
    let invalid =
        || InstallError::Inconsistent("Linux staging evidence is missing or invalid".into());
    if staged.new_binary.sha256 != j.new_receipt.binary_sha256
        || staged.new_binary.size != j.new_receipt.binary_size_bytes
        || j.prev.as_ref().and_then(|p| p.file_id) == Some(staged.new_binary.id)
    {
        return Err(invalid());
    }
    if let Some(rcpt) = &staged.new_receipt {
        let expected_raw = Receipt::new(j.new_receipt.clone()).to_bytes();
        if rcpt.sha256 != digest(&expected_raw)
            || rcpt.size != expected_raw.len() as u64
            || rcpt.id == staged.new_binary.id
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn verify_backup(ctx: &Ctx, name: &str, max: u64, old: &FileEvidence) -> R<()> {
    if observe(&ctx.backup, name, ctx.owner, 0o600, max)?
        .is_some_and(|file| file.sha256 == old.sha256 && file.size == old.size)
    {
        return Ok(());
    }
    Err(InstallError::Inconsistent(format!(
        "retained backup {name} does not match the journal"
    )))
}
