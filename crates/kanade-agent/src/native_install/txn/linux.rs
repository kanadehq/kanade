//! Linux never rolls forward. Each exchange keeps its displaced inode in the
//! original staging slot until the transaction is terminal. Reversing the
//! exchange is itself restartable, even if both releases have identical bytes.

use std::io::{ErrorKind, Read, Write};

use sha2::{Digest, Sha256};

use super::*;

#[derive(Default, Clone, Copy)]
pub(super) struct CreatedStaging {
    pub(super) binary: bool,
    pub(super) receipt: bool,
}

#[derive(Clone, Copy)]
enum Attribution<'a> {
    Prepared(bool),
    Identity(Option<&'a FileEvidence>),
}

fn staging_pending(e: InstallError) -> InstallError {
    match e {
        InstallError::Interrupted => e,
        _ => InstallError::StagingPending(e.to_string()),
    }
}

fn staging_observation_error(name: &str, e: InstallError) -> InstallError {
    match e {
        InstallError::Io { .. } => staging_pending(e),
        _ => InstallError::StagingConflict(name.into()),
    }
}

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
        let (recovered, cleanup) =
            self.recover_linux_locked(&deploy, self.read_journal(&deploy)?)?;
        cleanup?;
        Ok(recovered)
    }

    pub(super) fn recover_linux_locked(
        &self,
        deploy: &Dir,
        journal: Option<JournalBody>,
    ) -> R<(Option<String>, R<()>)> {
        let Some(mut j) = journal else {
            return Ok((None, Ok(())));
        };
        match j.phase {
            Phase::RecoveryRequired => {
                return Err(InstallError::RecoveryRequired(format!(
                    "an earlier install is frozen: {}",
                    j.note.as_deref().unwrap_or("no detail")
                )));
            }
            Phase::Committed | Phase::RolledBack | Phase::Abandoned => {
                let cleanup = (|| {
                    let staging =
                        match Dir::open_absolute(&self.roots.install_dir, None, self.roots.owner) {
                            Ok(install) => {
                                self.check_install_dir(&install).map_err(staging_pending)?;
                                self.open_optional_staging(&install)?
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => None,
                            Err(e) => return Err(staging_pending(install_dir_error(e))),
                        };
                    // A visible terminal rename may not be durable yet.
                    deploy
                        .fsync()
                        .map_err(|e| staging_pending(io_err("sync terminal journal", e)))?;
                    self.clean_linux_terminal(staging.as_ref(), deploy, &j)
                })();
                return cleanup_result(None, cleanup);
            }
            _ => {}
        }
        let ctx = self
            .open_ctx(deploy, false)
            .map_err(|e| InstallError::RecoveryRequired(e.to_string()))?;
        if !j.phase.may_have_changed_install() {
            j.note = Some("interrupted before the install path was touched".into());
            let cleanup = self.abandon_linux(
                &ctx,
                &mut j,
                CreatedStaging {
                    binary: true,
                    receipt: true,
                },
            )?;
            return cleanup_result(
                Some("an interrupted install that had not changed anything was abandoned".into()),
                cleanup,
            );
        }

        let cause = InstallError::Interrupted;
        match self.rollback_and_clean_linux(&ctx, &mut j, true) {
            Ok(cleanup) => Ok((
                Some("an interrupted Linux CLI transaction was rolled back".into()),
                cleanup,
            )),
            Err(RollbackStop::Crash) => Err(InstallError::Interrupted),
            Err(RollbackStop::Failed(why)) => Err(self.freeze(&ctx, &mut j, &why, &cause)),
        }
    }

    fn open_optional_staging(&self, install: &Dir) -> R<Option<Dir>> {
        let owner = self.roots.owner;
        match install.open_dir(STAGING_DIR, None, owner) {
            Ok(staging) => {
                require_private_dir(&staging, owner, "staging directory")
                    .map_err(staging_pending)?;
                Ok(Some(staging))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(staging_pending(io_err("open staging directory", e))),
        }
    }

    pub(super) fn check_linux_orphans(&self, install: &Dir, deploy: &Dir) -> R<()> {
        let staging = self.open_optional_staging(install)?;
        self.check_linux_staging_absent(staging.as_ref(), deploy)
    }

    pub(super) fn check_linux_staging_absent(&self, staging: Option<&Dir>, deploy: &Dir) -> R<()> {
        for (dir, name) in [(staging, STAGED), (Some(deploy), RECEIPT_TMP)] {
            if let Some(dir) = dir
                && dir
                    .stat(name)
                    .map_err(|e| staging_pending(io_err("inspect staging", e)))?
                    .is_some()
            {
                return Err(InstallError::StagingConflict(name.into()));
            }
        }
        Ok(())
    }

    pub(super) fn abandon_linux(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        created: CreatedStaging,
    ) -> R<R<()>> {
        if j.phase == Phase::Prepared {
            self.clean_linux_staging(
                Some(&ctx.staging),
                ctx.deploy,
                Attribution::Prepared(created.binary),
                Attribution::Prepared(created.receipt),
            )?;
            self.persist(ctx, j, Phase::Abandoned)
                .map_err(staging_pending)?;
            return Ok(Ok(()));
        }
        self.persist(ctx, j, Phase::Abandoned)
            .map_err(staging_pending)?;
        Ok(self.clean_linux_terminal(Some(&ctx.staging), ctx.deploy, j))
    }

    pub(super) fn clean_linux_terminal(
        &self,
        staging: Option<&Dir>,
        deploy: &Dir,
        j: &JournalBody,
    ) -> R<()> {
        let old;
        let (binary, receipt) = match (&j.linux_swap, j.phase) {
            (Some(evidence), Phase::Committed) => {
                old = old_binary(j, evidence).map_err(|e| staging_observation_error(STAGED, e))?;
                (old.as_ref(), evidence.old_receipt.as_ref())
            }
            (Some(evidence), _) => (Some(&evidence.new_binary), Some(&evidence.new_receipt)),
            (None, _) => (None, None),
        };
        self.clean_linux_staging(
            staging,
            deploy,
            Attribution::Identity(binary),
            Attribution::Identity(receipt),
        )
    }

    fn clean_linux_staging(
        &self,
        staging: Option<&Dir>,
        deploy: &Dir,
        binary: Attribution<'_>,
        receipt: Attribution<'_>,
    ) -> R<()> {
        let slots = [
            (staging, STAGED, INSTALL_MODE, MAX_STREAM_BYTES, binary),
            (
                Some(deploy),
                RECEIPT_TMP,
                0o600,
                MAX_STATE_FILE_BYTES,
                receipt,
            ),
        ];
        let mut remove = [false; 2];
        for (idx, (dir, name, mode, max, attribution)) in slots.into_iter().enumerate() {
            if let Some(dir) = dir {
                remove[idx] = self.attributed_stage(dir, name, mode, max, attribution)?;
            }
        }
        for ((dir, name, _, _, _), remove) in slots.into_iter().zip(remove) {
            if let Some(dir) = dir
                && remove
            {
                self.unlink_stage(dir, name)?;
            }
        }
        // Sync even if both names were already absent: an earlier attempt
        // can have unlinked them without making the deletions durable.
        for (dir, name, ..) in slots {
            if let Some(dir) = dir {
                self.hit(Point::SyncStagingCleanup(name))
                    .map_err(staging_pending)?;
                dir.fsync()
                    .map_err(|e| staging_pending(io_err("sync staging cleanup", e)))?;
            }
        }
        Ok(())
    }

    fn attributed_stage(
        &self,
        dir: &Dir,
        name: &str,
        mode: u32,
        max: u64,
        attribution: Attribution<'_>,
    ) -> R<bool> {
        let owner = self.roots.owner;
        let valid = if let Attribution::Identity(Some(expected)) = attribution {
            let Some(found) = observe(dir, name, owner, mode, max)
                .map_err(|e| staging_observation_error(name, e))?
            else {
                return Ok(false);
            };
            &found == expected
        } else {
            let Some(st) = dir
                .stat(name)
                .map_err(|e| staging_pending(io_err("inspect staging", e)))?
            else {
                return Ok(false);
            };
            matches!(attribution, Attribution::Prepared(true))
                && st.kind == Kind::Regular
                && st.uid == owner.uid
                && st.nlink == 1
                && st.size <= max
        };
        if valid {
            Ok(true)
        } else {
            Err(InstallError::StagingConflict(name.into()))
        }
    }

    fn unlink_stage(&self, dir: &Dir, name: &'static str) -> R<()> {
        self.hit(Point::UnlinkStaging(name))
            .map_err(staging_pending)?;
        dir.unlink(name)
            .map_err(|e| staging_pending(io_err("unlink staging", e)))
    }

    pub(super) fn write_linux_stage(
        &self,
        dir: &Dir,
        name: &'static str,
        bytes: &[u8],
        mode: u32,
        created: &mut bool,
    ) -> R<()> {
        let mut file = dir
            .create_exclusive(name)
            .map_err(|e| io_err("create staging file", e))?;
        *created = true;
        let setup = self.hit(Point::AfterStageCreate(name)).and_then(|()| {
            Dir::set_new_metadata(&file, mode, self.roots.owner)
                .map_err(|e| io_err("set staging metadata", e))
        });
        if let Err(e) = setup {
            if !matches!(e, InstallError::Interrupted) {
                drop(file);
                let max = if name == STAGED {
                    MAX_STREAM_BYTES
                } else {
                    MAX_STATE_FILE_BYTES
                };
                if self.attributed_stage(dir, name, mode, max, Attribution::Prepared(true))
                    == Ok(true)
                    && matches!(self.unlink_stage(dir, name), Err(InstallError::Interrupted))
                {
                    return Err(InstallError::Interrupted);
                }
            }
            return Err(e);
        }
        if let Err(e) = self.hit(Point::PartialStageWrite(name)) {
            file.write_all(&bytes[..bytes.len() / 2])
                .map_err(|e| io_err("write partial staging file", e))?;
            return Err(e);
        }
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| io_err("write staging file", e))
    }

    pub(super) fn prepare_linux_swap(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        staged: Stat,
        receipt_raw: Option<&[u8]>,
        created: &mut bool,
    ) -> R<()> {
        let new_raw = Receipt::new(j.new_receipt.clone()).to_bytes();
        self.write_linux_stage(ctx.deploy, RECEIPT_TMP, &new_raw, 0o600, created)?;
        ctx.deploy
            .fsync()
            .map_err(|e| io_err("sync staged receipt", e))?;
        let new_receipt = Pair::receipt(ctx)
            .observe(ctx.deploy, RECEIPT_TMP)?
            .filter(|r| r.sha256 == digest(&new_raw))
            .ok_or_else(|| {
                InstallError::Inconsistent("staged receipt failed verification".into())
            })?;
        let old_receipt = Pair::receipt(ctx).observe(ctx.deploy, RECEIPT_NAME)?;
        if old_receipt.as_ref().map(|r| r.sha256) != receipt_raw.map(digest) {
            return Err(InstallError::Concurrent(
                "the old receipt changed before swap".into(),
            ));
        }
        j.linux_swap = Some(LinuxSwap {
            new_binary: FileEvidence::new(staged, j.new_receipt.binary_sha256),
            old_receipt,
            new_receipt,
        });
        Ok(())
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

    pub(super) fn rollback_and_clean_linux(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        recovering: bool,
    ) -> Result<R<()>, RollbackStop> {
        let cleanup = match self.rollback_linux(ctx, j, recovering)? {
            Ok(()) => self.clean_linux_terminal(Some(&ctx.staging), ctx.deploy, j),
            err => err,
        };
        if matches!(cleanup, Err(InstallError::Interrupted)) {
            return Err(RollbackStop::Crash);
        }
        Ok(cleanup)
    }

    fn rollback_linux(
        &self,
        ctx: &Ctx,
        j: &mut JournalBody,
        recovering: bool,
    ) -> Result<R<()>, RollbackStop> {
        let finalize_only = if recovering && j.phase == Phase::RollingBack {
            // Once both old inodes are back, retrying the terminal write is
            // not a restore attempt, even if the restore budget is exhausted.
            let pairs = LinuxPairs::new(ctx, j).map_err(rollback_stop)?;
            if pairs.positions().map_err(rollback_stop)? == (false, false) {
                pairs.verify_backups(ctx).map_err(rollback_stop)?;
                true
            } else {
                false
            }
        } else {
            false
        };
        if recovering && !finalize_only {
            if j.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
                return Err(RollbackStop::Failed("recovery attempts exhausted".into()));
            }
            j.recovery_attempts += 1;
            if j.phase == Phase::SwapBackRequired {
                return Err(RollbackStop::Failed(
                    "interrupted swap-back; foreign path retained in staging".into(),
                ));
            }
        }

        let restore = (|| -> R<()> {
            if finalize_only {
                return Ok(());
            }
            if let Err(e) = self.persist(ctx, j, Phase::RollingBack) {
                if matches!(e, InstallError::Interrupted) {
                    return Err(e);
                }
                // The durable swap intent recognizes both sides of an exchange,
                // including a rollback that only restored one of the two files.
                // A visible commit (e.g. after a failed directory fsync) is not
                // an intent from which a later restart could resume this rollback.
                let resumable = self.read_journal(ctx.deploy)?.is_some_and(|disk| {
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
            Ok(())
        })();
        restore.map_err(rollback_stop)?;
        // A crash can leave the restored names visible before their renames
        // are durable, including when this retry only finalizes the journal.
        ctx.install
            .fsync()
            .and_then(|_| ctx.staging.fsync())
            .and_then(|_| ctx.deploy.fsync())
            .map_err(|e| rollback_stop(io_err("sync restored pair", e)))?;
        Ok(self
            .persist(ctx, j, Phase::RolledBack)
            .map_err(staging_pending))
    }
}

fn rollback_stop(e: InstallError) -> RollbackStop {
    match e {
        InstallError::Interrupted => RollbackStop::Crash,
        e => RollbackStop::Failed(e.to_string()),
    }
}

fn cleanup_result(note: Option<String>, cleanup: R<()>) -> R<(Option<String>, R<()>)> {
    if matches!(cleanup, Err(InstallError::Interrupted)) {
        return Err(InstallError::Interrupted);
    }
    Ok((note, cleanup))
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
            live: ctx.deploy,
            live_name: RECEIPT_NAME,
            staged: ctx.deploy,
            staged_name: RECEIPT_TMP,
            owner: ctx.owner,
            mode: 0o600,
            max: MAX_STATE_FILE_BYTES,
        }
    }

    fn observe(&self, dir: &Dir, name: &str) -> R<Option<FileEvidence>> {
        observe(dir, name, self.owner, self.mode, self.max)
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
        let evidence = j.linux_swap.as_ref().ok_or_else(missing_swap)?;
        let old_binary = old_binary(j, evidence)?;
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

fn missing_swap() -> InstallError {
    InstallError::Inconsistent("Linux swap evidence is missing or invalid".into())
}

fn old_binary(j: &JournalBody, evidence: &LinuxSwap) -> R<Option<FileEvidence>> {
    if evidence.new_binary.sha256 != j.new_receipt.binary_sha256
        || evidence.new_binary.size != j.new_receipt.binary_size_bytes
    {
        return Err(missing_swap());
    }
    match (j.kind, &j.prev, &evidence.old_receipt) {
        (InstallKind::Fresh, None, None) => Ok(None),
        (InstallKind::Update, Some(p), Some(old))
            if p.had_receipt && p.mode == INSTALL_MODE && old.id != evidence.new_receipt.id =>
        {
            let id = p
                .file_id
                .filter(|id| *id != evidence.new_binary.id)
                .ok_or_else(missing_swap)?;
            Ok(Some(FileEvidence {
                id,
                sha256: p.binary_sha256,
                size: p.binary_size_bytes,
            }))
        }
        _ => Err(missing_swap()),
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
