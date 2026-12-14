//! Linux never rolls forward. Each exchange keeps its displaced inode in the
//! original staging slot until the transaction is terminal. Reversing the
//! exchange is itself restartable, even if both releases have identical bytes.

use std::io::Read;
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::{
    io::Write,
    os::unix::fs::{FileExt, PermissionsExt},
};

use sha2::{Digest, Sha256};

#[cfg(target_os = "linux")]
use super::super::fs::fstat_file;
use super::super::fs::sync_fd;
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
        // Terminal cleanup never reads backups, so a missing backup directory
        // must not keep owned staging files (or the journal evidence naming
        // them) alive. Every phase that can restore or roll back still
        // requires and validates it.
        let terminal = journal.as_ref().is_some_and(|j| {
            matches!(
                j.phase,
                Phase::Committed | Phase::RolledBack | Phase::Abandoned
            )
        });
        let ctx = self
            .open_ctx_with(deploy, false, !terminal)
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
        // The terminal record is the evidence for retrying cleanup, so it is
        // rewritten only after every owned entry is gone and durable.
        self.clean_verified_linux_staging(ctx, j)
            .map_err(|e| match e {
                InstallError::Interrupted => e,
                _ => InstallError::RecoveryRequired(format!(
                    "cannot safely clean up Linux staging: {e}"
                )),
            })?;
        match self.clear_cleanup_evidence(ctx, j) {
            // Best effort: the evidence is merely redundant now, and the next
            // recovery retries. A crash is still a crash.
            Err(InstallError::Interrupted) => Err(InstallError::Interrupted),
            _ => Ok(()),
        }
    }

    /// Drop cleanup-only `linux_staged` evidence from an abandoned journal once
    /// nothing it names remains, so the previous installer (which rejects the
    /// field) can still read the journal. The successor record is published
    /// like any other: the current record stays authoritative until the new
    /// one is durable.
    fn clear_cleanup_evidence(&self, ctx: &Ctx, j: &JournalBody) -> R<()> {
        if j.phase != Phase::Abandoned || j.linux_staged.is_none() {
            return Ok(());
        }
        let mut cleared = j.clone();
        cleared.linux_staged = None;
        self.hit(Point::ClearCleanupEvidence)?;
        self.write_journal(ctx, &cleared)
    }

    /// The private quarantine beside `parent`; created only when asked.
    fn open_quarantine(&self, parent: &Dir, owner: Owner, create: bool) -> R<Option<Dir>> {
        match parent.open_dir(QUARANTINE_DIR, create.then_some(0o700), owner) {
            Ok(qd) => {
                require_private_dir(&qd, owner, "quarantine directory")?;
                Ok(Some(qd))
            }
            Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(InstallError::UnsafeRoot(format!(
                "quarantine directory: {e}"
            ))),
        }
    }

    /// Fail closed, before anything moves, when no room is left.
    fn ensure_quarantine_room(&self, qd: &Dir) -> R<()> {
        let held = qd
            .count_entries()
            .map_err(|e| io_err("count quarantine", e))?;
        if held >= QUARANTINE_CAPACITY {
            return Err(InstallError::RecoveryRequired(format!(
                "the {QUARANTINE_DIR} directory is full ({held} entries); an operator must \
                 inspect and remove entries from it while no install is running"
            )));
        }
        Ok(())
    }

    /// Move an unknown entry out of the way without replacing or deleting it.
    #[cfg(target_os = "linux")]
    fn quarantine_unknown(&self, ctx: &Ctx, name: &str) -> R<()> {
        let qd = self
            .open_quarantine(&ctx.deploy, ctx.owner, true)?
            .ok_or_else(|| InstallError::RecoveryRequired("no quarantine".into()))?;
        self.ensure_quarantine_room(&qd)?;
        ctx.deploy
            .rename_to(
                name,
                &qd,
                &format!("{name}.{}", uuid::Uuid::new_v4()),
                RenameMode::NoReplace,
            )
            .and_then(|()| qd.fsync())
            .and_then(|()| ctx.deploy.fsync())
            .map_err(|e| io_err("move unknown entry into quarantine", e))
    }

    /// A record that belongs to this installer's target and install path.
    fn is_installation_record(&self, j: &JournalBody) -> bool {
        self.target.matches(&j.new_receipt.identity)
            && j.new_receipt.install_path == self.install_path().to_string_lossy()
            && j.new_receipt.uid == self.roots.owner.uid
            && j.new_receipt.gid == self.roots.owner.gid
    }

    /// The journal name holds something unreadable. If the shadow holds a
    /// complete record of this installation that is not marked superseded
    /// (the previous record of an exchange whose publication was never
    /// verified), exchange them back: that record is authoritative again and
    /// the unreadable file is kept under the shadow name. A shadow marked
    /// superseded belongs to a publication that did complete, so damage to the
    /// journal after it is reported, never "repaired" into an older phase.
    pub(super) fn restore_journal_from_shadow(&self, deploy: &Dir) -> R<bool> {
        let Ok((file, st)) = deploy.open_read(JOURNAL_TMP) else {
            return Ok(false);
        };
        if st.uid != self.roots.owner.uid
            || st.gid != self.roots.owner.gid
            || st.mode != 0o600
            || st.nlink != 1
            || st.size > MAX_STATE_FILE_BYTES
        {
            return Ok(false);
        }
        let mut raw = Vec::new();
        if Read::take(&file, MAX_STATE_FILE_BYTES + 1)
            .read_to_end(&mut raw)
            .is_err()
            || !JournalFile::parse(&raw)
                .is_ok_and(|record| self.is_installation_record(&record.body))
        {
            return Ok(false);
        }
        deploy
            .rename_to(JOURNAL_TMP, deploy, JOURNAL_NAME, RenameMode::Swap)
            .and_then(|()| deploy.fsync())
            .map_err(|e| io_err("restore previous journal record", e))?;
        Ok(true)
    }

    /// Refuse to start an install whose cleanup could not be accommodated:
    /// an update adds a handful of entries to each quarantine, and finding
    /// one full only after the live pair changed would be too late.
    pub(super) fn preflight_quarantine(&self, ctx: &Ctx) -> R<()> {
        for parent in [&ctx.staging, &ctx.deploy] {
            if let Some(qd) = self.open_quarantine(parent, ctx.owner, false)? {
                let held = qd
                    .count_entries()
                    .map_err(|e| io_err("count quarantine", e))?;
                if held + QUARANTINE_RESERVE > QUARANTINE_CAPACITY {
                    return Err(InstallError::RecoveryRequired(format!(
                        "the {QUARANTINE_DIR} directory is nearly full ({held} of \
                         {QUARANTINE_CAPACITY} entries); an operator must inspect and remove \
                         entries from it while no install is running"
                    )));
                }
            }
        }
        Ok(())
    }

    /// The shadow file the next journal record is written to: a previous
    /// complete record is reused in place through its descriptor; an absent
    /// shadow is created exclusively; anything else is kept whole in
    /// quarantine, and a non-regular object fails closed.
    #[cfg(target_os = "linux")]
    fn journal_shadow(&self, ctx: &Ctx) -> R<std::fs::File> {
        match ctx
            .deploy
            .stat(JOURNAL_TMP)
            .map_err(|e| io_err("inspect journal shadow", e))?
        {
            None => {}
            Some(st) if st.kind != Kind::Regular => {
                return Err(InstallError::JournalCorrupt(
                    "the journal shadow path is not a regular file".into(),
                ));
            }
            Some(_) => {
                // Reused only if this installer marked it superseded after a
                // verified publication. Any other file, however valid it looks
                // (a saved copy, or the record an interrupted exchange left
                // behind), is kept whole in quarantine.
                if let Ok((file, st)) = ctx.deploy.open_rw(JOURNAL_TMP)
                    && st.uid == ctx.owner.uid
                    && st.gid == ctx.owner.gid
                    && st.mode == JOURNAL_SUPERSEDED_MODE
                    && st.nlink == 1
                    && st.size <= MAX_STATE_FILE_BYTES
                {
                    let mut raw = Vec::new();
                    if Read::take(&file, MAX_STATE_FILE_BYTES + 1)
                        .read_to_end(&mut raw)
                        .is_ok()
                        && JournalFile::parse(&raw)
                            .is_ok_and(|record| self.is_installation_record(&record.body))
                    {
                        // From here it is an unfinished record, not a superseded one.
                        file.set_permissions(std::fs::Permissions::from_mode(0o600))
                            .map_err(|e| io_err("journal write", e))?;
                        return Ok(file);
                    }
                }
                self.quarantine_unknown(ctx, JOURNAL_TMP)?;
            }
        }
        ctx.deploy
            .create_new(JOURNAL_TMP, 0o600, ctx.owner)
            .map_err(|e| io_err("journal write", e))
    }

    /// Publish the next journal record without replacing a path that could
    /// have been substituted: write it to the shadow, then atomically exchange
    /// shadow and journal, so the previous record survives under the shadow
    /// name. If the exchanged-in inode is not the one that was written, the
    /// exchange is reversed and the previous record is authoritative again.
    #[cfg(target_os = "linux")]
    pub(super) fn publish_journal_linux(&self, ctx: &Ctx, bytes: &[u8]) -> R<()> {
        let file = self.journal_shadow(ctx)?;
        file.set_len(0).map_err(|e| io_err("journal write", e))?;
        let (head, tail) = bytes.split_at(bytes.len() / 2);
        file.write_all_at(head, 0)
            .map_err(|e| io_err("journal write", e))?;
        self.hit(Point::JournalWrite)?;
        file.write_all_at(tail, head.len() as u64)
            .and_then(|()| sync_fd(file.as_raw_fd()))
            .map_err(|e| io_err("journal write", e))?;
        let written = fstat_file(&file).map_err(|e| io_err("stat journal record", e))?;
        let previous = ctx
            .deploy
            .stat(JOURNAL_NAME)
            .map_err(|e| io_err("stat journal", e))?;
        let had_previous = previous.is_some();
        self.hit(Point::BeforeJournalPublish)?;
        let still_ours = ctx
            .deploy
            .stat(JOURNAL_TMP)
            .map_err(|e| io_err("stat journal shadow", e))?
            .is_some_and(|p| {
                p.kind == Kind::Regular && [p.dev, p.ino] == [written.dev, written.ino]
            });
        if !still_ours {
            return Err(InstallError::Concurrent(
                "the journal temporary path was replaced before publication; the previous \
                 record stays authoritative and the replacement was retained"
                    .into(),
            ));
        }
        self.hit(Point::BeforeJournalExchange)?;
        let mode = if had_previous {
            RenameMode::Swap
        } else {
            RenameMode::NoReplace
        };
        ctx.deploy
            .rename_to(JOURNAL_TMP, &ctx.deploy, JOURNAL_NAME, mode)
            .map_err(|e| io_err("journal commit", e))?;
        self.hit(Point::AfterJournalExchange)?;
        let published = ctx
            .deploy
            .stat(JOURNAL_NAME)
            .map_err(|e| io_err("stat journal", e))?;
        // The inode must be the one written and still hold exactly what was
        // written: a same-inode rewrite before the exchange is caught here.
        let ours = published.is_some_and(|p| {
            p.kind == Kind::Regular && [p.dev, p.ino] == [written.dev, written.ino]
        }) && ctx
            .deploy
            .read_file(JOURNAL_NAME, MAX_STATE_FILE_BYTES)
            .is_ok_and(|(raw, _)| raw == bytes);
        if !ours {
            // Something else was exchanged in. Put the previous record back and
            // keep whatever was found, untouched.
            if had_previous {
                ctx.deploy
                    .rename_to(JOURNAL_TMP, &ctx.deploy, JOURNAL_NAME, RenameMode::Swap)
                    .and_then(|()| ctx.deploy.fsync())
                    .map_err(|e| io_err("restore previous journal record", e))?;
            } else if published.is_some() {
                self.quarantine_unknown(ctx, JOURNAL_NAME)?;
            }
            return Err(InstallError::Concurrent(
                "the journal temporary path was replaced; the previous record stays authoritative \
                 and the replacement was retained"
                    .into(),
            ));
        }
        // The publication is verified: mark the previous record, now under the
        // shadow name, as superseded. Until the mark exists the shadow is the
        // evidence of an unverified exchange (see `restore_journal_from_shadow`),
        // so a mark that cannot be made must not be left behind as success: the
        // exchange is undone and the previous record stays authoritative.
        if let Some(previous) = previous
            && let Err(e) = self.mark_superseded(ctx, previous)
        {
            if matches!(e, InstallError::Interrupted) {
                return Err(e);
            }
            ctx.deploy
                .rename_to(JOURNAL_TMP, &ctx.deploy, JOURNAL_NAME, RenameMode::Swap)
                .and_then(|()| ctx.deploy.fsync())
                .map_err(|e| io_err("undo unmarked journal publication", e))?;
            return Err(e);
        }
        ctx.deploy.fsync().map_err(|e| io_err("journal sync", e))
    }

    /// Mark the displaced previous record, found under the shadow name, as
    /// superseded. Only the very inode that was displaced is touched; if the
    /// shadow was replaced meanwhile there is nothing of ours left to mark.
    #[cfg(target_os = "linux")]
    fn mark_superseded(&self, ctx: &Ctx, previous: Stat) -> R<()> {
        self.hit(Point::MarkSuperseded)?;
        let (old, st) = match ctx.deploy.open_rw(JOURNAL_TMP) {
            Ok(opened) => opened,
            // Nothing is left under the shadow name to mark.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err("mark superseded journal record", e)),
        };
        if [st.dev, st.ino] != [previous.dev, previous.ino] {
            return Ok(());
        }
        old.set_permissions(std::fs::Permissions::from_mode(JOURNAL_SUPERSEDED_MODE))
            .map_err(|e| io_err("mark superseded journal record", e))?;
        if let Err(e) = sync_fd(old.as_raw_fd()) {
            // The mark is not known to be durable; the caller undoes the
            // exchange, so the record must be readable under the journal name.
            let _ = old.set_permissions(std::fs::Permissions::from_mode(0o600));
            return Err(io_err("mark superseded journal record", e));
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn publish_journal_linux(&self, _: &Ctx, _: &[u8]) -> R<()> {
        Err(InstallError::Unsupported(
            "Linux journal publication requires Linux".into(),
        ))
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
        let txn = j.txn_id.as_str();
        let part = receipt_part_name(txn);
        // The per-attempt name of a receipt that was verified but not yet
        // published. Without recorded evidence it is unproved residue of an
        // interrupted write: preserved, and never a reason to block.
        let slots: Vec<(&Pair, &str, Option<&FileEvidence>)> = [
            Some((&receipt, RECEIPT_TMP, receipt_expected.as_ref())),
            receipt_expected
                .as_ref()
                .map(|expected| (&receipt, part.as_str(), Some(expected))),
            Some((&binary, STAGED, bin_expected.as_ref())),
        ]
        .into_iter()
        .flatten()
        .collect();
        // Check every slot before moving any of them.
        for (pair, name, expected) in &slots {
            pair.check_cleanup(self, name, txn, *expected)?;
        }
        for (pair, name, expected) in &slots {
            pair.clean_stage(self, name, txn, *expected)?;
        }
        Ok(())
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
        let force_named = matches!(self.faults.at(Point::ForceNamedReceipt), Fault::Errno(_));
        let unnamed = if force_named {
            None
        } else {
            match ctx.deploy.create_unnamed(0o600, ctx.owner) {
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
            }
        };
        if let Some(mut file) = unnamed {
            self.hit(Point::StageReceipt)?;
            let force_unpublishable = matches!(
                self.faults.at(Point::PublishUnnamedReceipt),
                Fault::Errno(_)
            );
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
            let published = if force_unpublishable {
                Err(std::io::Error::from_raw_os_error(libc::ENOENT))
            } else {
                ctx.deploy.publish_unnamed(&file, RECEIPT_TMP)
            };
            match published {
                Ok(()) => {
                    self.hit(Point::AfterStageReceiptPublish)?;
                    ctx.deploy
                        .fsync()
                        .map_err(|e| io_err("sync staged receipt", e))?;
                    return Ok(created);
                }
                // The descriptor cannot be named here; nothing was published
                // and the unnamed inode vanishes when `file` drops. Forget its
                // evidence before the named path records its own, so a stale
                // identity can never be compared with a later residue.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::EPERM | libc::EACCES | libc::EINVAL)
                    ) =>
                {
                    j.linux_staged
                        .as_mut()
                        .expect("binary evidence recorded")
                        .new_receipt = None;
                    self.write_journal(ctx, j)?;
                }
                Err(e) => return Err(io_err("publish staged receipt", e)),
            }
        } else {
            self.hit(Point::StageReceipt)?;
        }
        self.stage_named_receipt(ctx, j, bytes)
    }

    /// Fallback for a deploy directory that cannot hold or publish an unnamed
    /// file. The receipt is written under a name unique to this transaction,
    /// verified by content, journaled, and only then published under the
    /// shared staging name by a rename that never replaces. A failed or
    /// partial write is never journaled, never occupies the shared name, and
    /// is never deleted here: an unproved residue under this attempt's own
    /// name is preserved, and a later attempt (a new transaction) is
    /// unaffected by it. Only a verified, journaled part is removed later,
    /// by terminal cleanup.
    #[cfg(target_os = "linux")]
    fn stage_named_receipt(&self, ctx: &Ctx, j: &mut JournalBody, bytes: &[u8]) -> R<Stat> {
        let part = receipt_part_name(&j.txn_id);
        let mut file = ctx
            .deploy
            .create_new(&part, 0o600, ctx.owner)
            .map_err(|e| io_err("stage receipt", e))?;
        let written = (|| -> R<Stat> {
            let (head, tail) = bytes.split_at(bytes.len() / 2);
            file.write_all(head)
                .map_err(|e| io_err("stage receipt", e))?;
            self.hit(Point::NamedReceiptWrite)?;
            file.write_all(tail)
                .and_then(|_| sync_fd(file.as_raw_fd()))
                .map_err(|e| io_err("stage receipt", e))?;
            fstat_file(&file).map_err(|e| io_err("stat staged receipt", e))
        })();
        let created = written?;
        // Only content proved byte-for-byte on this very inode is journaled.
        let verified = Pair::receipt(ctx).observe(&ctx.deploy, &part);
        let evidence = match verified {
            Ok(Some(found))
                if found.id == [created.dev, created.ino]
                    && found.sha256 == digest(bytes)
                    && found.size == bytes.len() as u64 =>
            {
                found
            }
            _ => {
                return Err(InstallError::Inconsistent(
                    "staged receipt failed verification".into(),
                ));
            }
        };
        j.linux_staged
            .as_mut()
            .expect("binary evidence recorded")
            .new_receipt = Some(evidence);
        self.write_journal(ctx, j)?;
        ctx.deploy
            .rename_to(&part, &ctx.deploy, RECEIPT_TMP, RenameMode::NoReplace)
            .map_err(|e| io_err("publish staged receipt", e))?;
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

#[cfg(target_os = "linux")]
/// Mode of the shadow journal file once the record it holds was verified to be
/// superseded. A shadow in the ordinary private mode is unverified.
const JOURNAL_SUPERSEDED_MODE: u32 = 0o700;

/// Per-attempt name under which a receipt is written when it cannot be created
/// unnamed. Distinct for every transaction, so residue of a failed attempt
/// never occupies a name a later attempt needs.
fn receipt_part_name(txn: &str) -> String {
    format!("{RECEIPT_TMP}.part-{txn}")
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

    /// A staging entry is acceptable only when it is exactly the expected one.
    /// An entry already moved into quarantine is never a reason to stop: it is
    /// either the owned entry (verified again when cleanup resumes), its
    /// emptied remains, or something unknown that was kept as found.
    fn check_cleanup(
        &self,
        installer: &Installer,
        name: &str,
        txn: &str,
        expected: Option<&FileEvidence>,
    ) -> R<()> {
        let Some(found) = self.observe(self.staged, name)? else {
            return Ok(());
        };
        if Some(&found) != expected {
            return Err(Self::unidentified(name));
        }
        let held = installer.open_quarantine(self.staged, self.owner, false)?;
        if let Some(qd) = held
            && qd
                .stat(&format!("{name}.{txn}"))
                .map_err(|e| io_err("inspect quarantine", e))?
                .is_some()
        {
            return Err(Self::unidentified(name));
        }
        Ok(())
    }

    /// Never unlinks. The entry is moved, without replacing anything, into the
    /// quarantine beside it and examined there through an open descriptor.
    /// Proven transaction-owned content is emptied through that descriptor,
    /// which cannot reach anything substituted for the name afterwards; the
    /// empty file stays. Anything else stays exactly as found. A full
    /// quarantine stops cleanup before anything moves.
    fn clean_stage(
        &self,
        installer: &Installer,
        name: &str,
        txn: &str,
        expected: Option<&FileEvidence>,
    ) -> R<()> {
        let held = format!("{name}.{txn}");
        let mut moved = false;
        if self.exists(name)? {
            installer.hit(Point::BeforeStageCapture)?;
            let qd = installer
                .open_quarantine(self.staged, self.owner, true)?
                .ok_or_else(|| Self::unidentified(name))?;
            installer.ensure_quarantine_room(&qd)?;
            self.staged
                .rename_to(name, &qd, &held, RenameMode::NoReplace)
                .map_err(|e| io_err("move stage into quarantine", e))?;
            qd.fsync()
                .and_then(|()| self.staged.fsync())
                .map_err(|e| io_err("sync quarantine", e))?;
            moved = true;
        }
        if let Some(qd) = installer.open_quarantine(self.staged, self.owner, false)?
            && qd
                .stat(&held)
                .map_err(|e| io_err("inspect quarantine", e))?
                .is_some()
        {
            self.empty_held(installer, &qd, &held, expected, moved)?;
        }
        if self.exists(name)? {
            return Err(Self::unidentified(name));
        }
        self.staged
            .fsync()
            .map_err(|e| io_err("sync staging cleanup", e))
    }

    fn empty_held(
        &self,
        installer: &Installer,
        qd: &Dir,
        held: &str,
        expected: Option<&FileEvidence>,
        moved: bool,
    ) -> R<()> {
        let kept_as_found = || {
            if moved {
                Err(InstallError::Concurrent(format!(
                    "unidentified file moved to quarantine as {held}; retained"
                )))
            } else {
                // Already quarantined by an earlier run: nothing left to do.
                Ok(())
            }
        };
        let Ok((file, st)) = qd.open_rw(held) else {
            return kept_as_found();
        };
        let Ok(found) = evidence_of(&file, &st, self.owner, self.mode, self.max) else {
            return kept_as_found();
        };
        let Some(expected) = expected else {
            return kept_as_found();
        };
        if &found == expected {
            installer.hit(Point::BeforeQuarantineNeutralize)?;
            file.set_len(0)
                .and_then(|()| sync_fd(file.as_raw_fd()))
                .map_err(|e| io_err("empty quarantined entry", e))
        } else if found.id == expected.id && found.size == 0 {
            // Emptied by an earlier run.
            Ok(())
        } else {
            kept_as_found()
        }
    }

    fn exists(&self, name: &str) -> R<bool> {
        Ok(self
            .staged
            .stat(name)
            .map_err(|e| io_err("inspect stage cleanup", e))?
            .is_some())
    }

    fn unidentified(name: &str) -> InstallError {
        InstallError::Concurrent(format!("unidentified file in {name}; retained"))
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
    if !at.same_file(&st) {
        return Err(InstallError::Concurrent(format!(
            "{name} has unexpected file metadata"
        )));
    }
    evidence_of(&file, &st, owner, mode, max).map(Some)
}

/// Evidence for an already opened file: metadata checked on the descriptor,
/// content hashed from it.
fn evidence_of(
    file: &std::fs::File,
    st: &Stat,
    owner: Owner,
    mode: u32,
    max: u64,
) -> R<FileEvidence> {
    if st.uid != owner.uid
        || st.gid != owner.gid
        || st.mode != mode
        || st.nlink != 1
        || st.size > max
    {
        return Err(InstallError::Concurrent(
            "transaction file has unexpected file metadata".into(),
        ));
    }
    let mut input = Read::take(file, st.size + 1);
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
        return Err(InstallError::Concurrent(
            "transaction file changed size during verification".into(),
        ));
    }
    Ok(FileEvidence::new(
        *st,
        ArtifactSha256::from_bytes(hash.finalize().into()),
    ))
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
    if observe(ctx.backup()?, name, ctx.owner, 0o600, max)?
        .is_some_and(|file| file.sha256 == old.sha256 && file.size == old.size)
    {
        return Ok(());
    }
    Err(InstallError::Inconsistent(format!(
        "retained backup {name} does not match the journal"
    )))
}
