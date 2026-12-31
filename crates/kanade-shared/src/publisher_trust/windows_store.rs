//! Explicit machine-local store for delivery, not the native installer lease.
//! Only the physical volume is opened by absolute name. All descendants are
//! opened one component at a time against pinned, no-delete-share handles.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, FileRenameInformationEx,
    NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
    NtSetInformationFile,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, GENERIC_WRITE, HANDLE,
    HLOCAL, LocalFree, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
    UNICODE_STRING,
};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, CheckTokenMembership, DACL_SECURITY_INFORMATION,
    GENERIC_MAPPING, GetAce, GetSecurityDescriptorControl, INHERIT_ONLY_ACE, IsValidAcl,
    IsValidSid, IsWellKnownSid, MapGenericMask, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SE_DACL_PROTECTED, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ACCESS_RIGHTS, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_STANDARD_INFO, FILE_TRAVERSE, FILE_TYPE_DISK, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA,
    FileAttributeTagInfo, FileDispositionInfo, FileIdInfo, FileStandardInfo, FlushFileBuffers,
    GetDriveTypeW, GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE, SetFileInformationByHandle, VOLUME_NAME_GUID,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::IO::{IO_STATUS_BLOCK, OVERLAPPED};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use super::{
    ARTIFACT_TRUST_DIR_ENV, ROOT_FILE, STATE_FILE, TrustError, artifact_publisher_trust_dir,
    storage, temp_name,
};

const CHECK: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0);
const DIR_ACCESS: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(CHECK.0 | FILE_TRAVERSE.0);
const PIN_SHARE: FILE_SHARE_MODE = FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
const ALL_SHARE: FILE_SHARE_MODE = FILE_SHARE_MODE(PIN_SHARE.0 | FILE_SHARE_DELETE.0);
const WAIT: Duration = Duration::from_secs(2);
const INTERVAL: Duration = Duration::from_millis(25);
const TRUSTED_INSTALLER: PCWSTR =
    w!("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464");
const LOCK_FILE: &str = "write.lock";
/// The errors a stop hook produces: before a rename or a new volume flush,
/// and while waiting for the writer lock.
const STOPPED_COMMIT: (&str, &str) = ("delivery commit", "stopped before rename");
const STOPPED_LOCK: (&str, &str) = ("acquire delivery write.lock", "stopped");

/// The stage a stop hook interrupted, when `error` is that stop.
pub(super) fn stop_stage(error: &TrustError) -> Option<&'static str> {
    let TrustError::Storage(message) = error else {
        return None;
    };
    [(STOPPED_COMMIT, "commit"), (STOPPED_LOCK, "lock_wait")]
        .into_iter()
        .find(|((what, why), _)| *message == format!("{what}: {why}"))
        .map(|(_, stage)| stage)
}

pub(super) type Stop = Arc<dyn Fn() -> bool + Send + Sync>;

/// A state record this store instance flushed: its volume, NTFS file ID and
/// the digest of the verified record. Process memory only.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Confirmed {
    volume: u64,
    file: [u8; 16],
    record: [u8; 32],
}

/// Volume serial number and NTFS file ID of an open directory.
type Identity = (u64, [u8; 16]);

pub(super) struct Store {
    path: PathBuf,
    program_data: PathBuf,
    create_kanade: bool,
    directory: Mutex<Option<Arc<Directory>>>,
    confirmed: Mutex<Option<Confirmed>>,
    flushes: AtomicU64,
    stop: Option<Stop>,
    /// The Backend publication source: the caller's artifact directory
    /// replaces the environment lookup, and separation is also proven by
    /// comparing handle identities.
    publication: Option<Option<PathBuf>>,
}

impl Store {
    pub(super) fn new(path: Option<PathBuf>) -> Result<Self, TrustError> {
        // SAFETY: the GUID has static lifetime and the successful result is a
        // task-allocator-owned, NUL-terminated string.
        let data =
            unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DONT_VERIFY, None) }
                .map_err(|e| storage("resolve ProgramData", e))?;
        let program_data = unsafe { PathBuf::from(OsString::from_wide(data.as_wide())) };
        unsafe { CoTaskMemFree(Some(data.0.cast())) };
        let kanade_dir = program_data.join("Kanade");
        let create_kanade = path.is_none();
        let path = path.unwrap_or_else(|| kanade_dir.join("publisher-trust-delivery"));
        Ok(Self {
            path,
            program_data,
            create_kanade,
            directory: Mutex::new(None),
            confirmed: Mutex::new(None),
            flushes: AtomicU64::new(0),
            stop: None,
            publication: None,
        })
    }

    /// Select the Backend publication source. `artifact` is the artifact
    /// authorization directory that must stay separate, when configured.
    pub(super) fn for_publication(mut self, artifact: Option<PathBuf>) -> Self {
        self.publication = Some(artifact);
        self
    }

    pub(super) fn publication(&self) -> bool {
        self.publication.is_some()
    }

    /// Successful volume flushes performed by this store instance.
    pub(super) fn volume_flushes(&self) -> u64 {
        self.flushes.load(Ordering::Relaxed)
    }

    fn flush_volume(&self, volume: &File) -> io::Result<()> {
        flush_volume(volume)?;
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// A long-lived caller abandons a writer-lock wait, and a commit that has
    /// not reached rename, once `stop` returns true.
    pub(super) fn with_stop(mut self, stop: Stop) -> Self {
        self.stop = Some(stop);
        self
    }

    fn check_stop(&self) -> Result<(), TrustError> {
        if self.stop.as_ref().is_some_and(|stop| stop()) {
            return Err(storage(STOPPED_COMMIT.0, STOPPED_COMMIT.1));
        }
        Ok(())
    }

    fn confirm(&self, confirmed: Option<Confirmed>) {
        *self.confirmed.lock().unwrap_or_else(|p| p.into_inner()) = confirmed;
    }

    fn artifact_dir(&self) -> Option<PathBuf> {
        match &self.publication {
            Some(artifact) => artifact.clone(),
            None => artifact_publisher_trust_dir(),
        }
    }

    fn exclusions(&self) -> Result<impl Fn(&Path) -> Result<(), TrustError>, TrustError> {
        let artifact = self
            .artifact_dir()
            .map(|p| resolve_name(&p).map_err(|e| storage(ARTIFACT_TRUST_DIR_ENV, e)))
            .transpose()?;
        // Compare the normalized delivery handle name to the reserved namespace.
        // Readers of public trust records need no access to the private installer.
        let installer = resolve_name(&self.program_data)?
            .join("Kanade")
            .join("deploy");
        Ok(move |path: &Path| {
            if beneath(path, &installer) || beneath(&installer, path) {
                return Err(broken(
                    "delivery storage must be separate from installer storage",
                ));
            }
            if artifact
                .as_ref()
                .is_some_and(|artifact| beneath(path, artifact) || beneath(artifact, path))
            {
                return Err(broken(&format!(
                    "delivery storage must be separate from {ARTIFACT_TRUST_DIR_ENV}"
                )));
            }
            Ok(())
        })
    }

    /// For the publication source, prove by handle identity (volume serial
    /// and NTFS file ID, not names) that the delivery directory is neither
    /// the artifact directory nor the installer area, nor an ancestor or a
    /// descendant of either. The artifact directory must exist; the
    /// installer area may not exist yet, in which case the delivery directory
    /// must not be one of its existing ancestors.
    fn check_identity(&self, delivery: &Directory) -> Result<(), TrustError> {
        let Some(artifact) = &self.publication else {
            return Ok(());
        };
        let ours = identities(delivery)?;
        let me = ours[0];
        if let Some(artifact) = artifact {
            let (dir, missing) = walk_existing(artifact)?;
            if missing {
                return Err(broken(&format!(
                    "{ARTIFACT_TRUST_DIR_ENV} must exist to prove separation from delivery storage"
                )));
            }
            let theirs = identities(&dir)?;
            if ours.contains(&theirs[0]) || theirs.contains(&me) {
                return Err(broken(&format!(
                    "delivery storage must be separate from {ARTIFACT_TRUST_DIR_ENV}"
                )));
            }
        }
        // `Kanade` and the private `deploy` directory below the pinned
        // ProgramData are only identified, with read-attribute access and
        // without following reparse points; they are not validated.
        let (program_data, missing) = walk_existing(&self.program_data)?;
        if missing {
            return Err(broken("ProgramData is missing"));
        }
        let mut theirs = identities(&program_data)?;
        let ancestors = theirs.len();
        let mut parent = program_data
            .file
            .try_clone()
            .map_err(|e| storage("identify ProgramData", e))?;
        for name in ["Kanade", "deploy"] {
            let child = match open_relative(
                &parent,
                OsStr::new(name),
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                ALL_SHARE,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
                None,
            ) {
                Ok(child) => child,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(storage("identify installer storage", e)),
            };
            theirs.insert(0, identity(&child)?);
            parent = child;
        }
        // `theirs` now starts at the deepest existing directory of the
        // installer area. Delivery must not be inside the existing installer
        // directory, and must not contain any part of the installer area.
        let installer_exists = theirs.len() == ancestors + 2;
        if (installer_exists && ours.contains(&theirs[0])) || theirs.contains(&me) {
            return Err(broken(
                "delivery storage must be separate from installer storage",
            ));
        }
        Ok(())
    }

    fn directory(&self, provision: bool) -> Result<Option<Arc<Directory>>, TrustError> {
        let mut cached = self.directory.lock().unwrap_or_else(|p| p.into_inner());
        let check_separate = self.exclusions()?;
        if let Some(dir) = cached.as_ref() {
            dir.recheck()?;
            check_separate(&final_path(&dir.file)?)?;
            self.check_identity(dir)?;
            return Ok(Some(dir.clone()));
        }
        let (mut dir, parts) = Volume::walk_start(&self.path)?;
        let (last, ancestors) = parts
            .split_last()
            .ok_or_else(|| broken("the volume root cannot be the trust store"))?;
        for (i, name) in ancestors.iter().enumerate() {
            let create = provision && self.create_kanade && i + 1 == ancestors.len();
            let Some(next) = dir.child(name, create, false, &|path| {
                if create {
                    check_separate(&path.join(last))
                } else {
                    Ok(())
                }
            })?
            else {
                return Ok(None);
            };
            dir = next;
        }
        let Some(dir) = dir.child(last, provision, true, &check_separate)? else {
            return Ok(None);
        };
        self.check_identity(&dir)?;
        *cached = Some(dir.clone());
        Ok(Some(dir))
    }

    pub(super) fn open_record(&self, name: &str) -> Result<Option<File>, TrustError> {
        match self.directory(false)? {
            Some(dir) => dir.record(name),
            None => Ok(None),
        }
    }

    pub(super) fn lock(&self, provision: bool) -> Result<File, TrustError> {
        let dir = self.directory(provision)?.ok_or(TrustError::NoRoot)?;
        let end = Instant::now() + WAIT;
        let mut file = retry_open(end, || {
            dir.open_file(LOCK_FILE, FILE_GENERIC_READ | FILE_GENERIC_WRITE, PIN_SHARE)
        })?;
        if file.is_none() && provision {
            // A missing lock in an already provisioned store is not repaired.
            if dir.record(ROOT_FILE)?.is_some() || dir.record(STATE_FILE)?.is_some() {
                file = retry_open(end, || {
                    dir.open_file(LOCK_FILE, FILE_GENERIC_READ | FILE_GENERIC_WRITE, PIN_SHARE)
                })?;
                if file.is_none() {
                    return Err(broken("provisioned store is missing write.lock"));
                }
            }
        }
        if file.is_none() && provision {
            let _volume = dir.volume.open_for_flush()?;
            let sd = creation_descriptor(Area::Lock)?;
            let opened = retry_open(end, || {
                open_relative(
                    &dir.file,
                    OsStr::new(LOCK_FILE),
                    FILE_GENERIC_READ | FILE_GENERIC_WRITE | CHECK,
                    PIN_SHARE,
                    FILE_OPEN_IF,
                    FILE_NON_DIRECTORY_FILE,
                    Some(&sd),
                )
            })?;
            validate(&opened, Area::Lock, &dir.volume.installer_sid)?;
            file = Some(opened);
        }
        let file = file.ok_or_else(|| broken("missing write.lock"))?;
        match &self.stop {
            None => lock_writer(&file)?,
            Some(stop) => lock_writer_until(&file, stop.as_ref())?,
        }
        // An excluded namespace can change while the writer waits.
        #[cfg(test)]
        checkpoint(4)?;
        dir.recheck()?;
        self.exclusions()?(&final_path(&dir.file)?)?;
        self.check_identity(&dir)?;
        Ok(file)
    }

    /// The provisioned writer lock exists and is safe. Nothing is created or
    /// repaired, and the lock is not taken.
    pub(super) fn check_lock(&self) -> Result<(), TrustError> {
        let dir = self.directory(false)?.ok_or(TrustError::NoRoot)?;
        retry_open(Instant::now() + WAIT, || {
            dir.open_file(LOCK_FILE, CHECK, ALL_SHARE)
        })?
        .map(drop)
        .ok_or_else(|| broken("provisioned store is missing write.lock"))
    }

    pub(super) fn flush(&self) -> Result<(), TrustError> {
        let dir = self.directory(false)?.ok_or(TrustError::NoRoot)?;
        self.flush_volume(&dir.volume.open_for_flush()?)
            .map_err(|e| storage("sync visible delivery record", e))
    }

    /// Confirm the durability of the visible state record held open under the
    /// writer lock. The volume is flushed unless this store already flushed
    /// the same NTFS file with the same verified record. An administrator who
    /// rewrites a record in place, keeping its file ID, is outside this check.
    pub(super) fn flush_state(&self, file: &File, record: &[u8]) -> Result<(), TrustError> {
        let dir = self.directory(false)?.ok_or(TrustError::NoRoot)?;
        let observed = confirmed(file, record).map_err(|e| storage("identify state record", e))?;
        if *self.confirmed.lock().unwrap_or_else(|p| p.into_inner()) == Some(observed) {
            return Ok(());
        }
        self.confirm(None);
        // Confirming an unflushed record is new work, not a finishing rename.
        self.check_stop()?;
        self.flush_volume(&dir.volume.open_for_flush()?)
            .map_err(|e| storage("sync visible delivery record", e))?;
        self.confirm(Some(observed));
        Ok(())
    }

    pub(super) fn persist(
        &self,
        name: &str,
        bytes: &[u8],
        replace: bool,
        mut before_rename: impl FnMut() -> Result<(), TrustError>,
    ) -> Result<(), TrustError> {
        let state = name == STATE_FILE;
        // Restored when a failed attempt verifiably left the same file installed.
        let kept = *self.confirmed.lock().unwrap_or_else(|p| p.into_inner());
        self.check_stop()?;
        let dir = self.directory(false)?.ok_or(TrustError::NoRoot)?;
        // Acquire this before staging. A denied volume open must not publish.
        let volume = dir.volume.open_for_flush()?;
        let end = Instant::now() + WAIT;
        let old = retry_open(end, || dir.record_id(name))?;
        if !replace && old.is_some() {
            return Err(broken("refusing to overwrite the root pin"));
        }
        let tmp_name = temp_name(name)?;
        let sd = creation_descriptor(Area::File)?;
        let file = open_relative(
            &dir.file,
            OsStr::new(&tmp_name),
            FILE_GENERIC_WRITE | CHECK | DELETE,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            Some(&sd),
        )
        .map_err(|e| storage("create protected staging file", e))?;
        validate(&file, Area::File, &dir.volume.installer_sid)?;
        let mut staged = Staged { file, remove: true };
        staged
            .file
            .write_all(bytes)
            .and_then(|()| staged.file.sync_all())
            .map_err(|e| storage("write and flush staged delivery record", e))?;
        #[cfg(test)]
        checkpoint(1)?;
        let end = Instant::now() + WAIT;
        loop {
            let destination = if replace {
                replacement_guard(&dir.file, name)
            } else {
                Ok(None)
            };
            before_rename()?;
            self.check_stop()?;
            // Do not unlink the staged handle if the rename outcome is unknown:
            // the handle could already identify the installed record.
            staged.remove = false;
            if state {
                // Until the replacement is flushed, the visible record is unconfirmed.
                self.confirm(None);
            }
            match destination.and_then(|_guard| rename(&staged.file, &dir.file, name, replace)) {
                Ok(()) => break,
                Err(e) => {
                    let sharing = is_error(&e, ERROR_SHARING_VIOLATION.0)
                        || is_error(&e, ERROR_LOCK_VIOLATION.0)
                        // NTFS or a filter may report ACCESS_DENIED for an open destination.
                        || (is_error(&e, ERROR_ACCESS_DENIED.0)
                            && old.is_some()
                            && dir.open_file(name, DELETE, ALL_SHARE)
                                .is_err_and(|e| is_error(&e, ERROR_SHARING_VIOLATION.0)));
                    if !matches!(dir.record_id(name), Ok(current) if current == old) {
                        return Err(storage("delivery replacement outcome uncertain", e));
                    }
                    if state {
                        self.confirm(kept);
                    }
                    staged.remove = true;
                    if !sharing || !wait(end) {
                        return Err(storage(
                            "replace delivery record (previous value retained)",
                            e,
                        ));
                    }
                    #[cfg(test)]
                    checkpoint(3)?;
                }
            }
        }
        #[cfg(test)]
        checkpoint(2)?;
        self.flush_volume(&volume).map_err(|e| {
            storage(
                "delivery replacement outcome uncertain (volume flush failed)",
                e,
            )
        })?;
        if state {
            // The staged handle now names the installed record.
            if let Ok(installed) = confirmed(&staged.file, bytes) {
                self.confirm(Some(installed));
            }
        }
        Ok(())
    }
}

fn file_id(file: &File) -> io::Result<FILE_ID_INFO> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: live file on the pinned volume, correct output buffer.
    unsafe {
        GetFileInformationByHandleEx(
            raw(file),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(win_io)?;
    Ok(id)
}

fn identity(file: &File) -> Result<Identity, TrustError> {
    let id = file_id(file).map_err(|e| storage("identify delivery directory", e))?;
    Ok((id.VolumeSerialNumber, id.FileId.Identifier))
}

/// The directory itself first, then each ancestor up to the volume root.
fn identities(dir: &Directory) -> Result<Vec<Identity>, TrustError> {
    let mut out = Vec::new();
    let mut current = Some(dir);
    while let Some(dir) = current {
        out.push(identity(&dir.file)?);
        current = dir.parent.as_deref();
    }
    Ok(out)
}

fn confirmed(file: &File, record: &[u8]) -> io::Result<Confirmed> {
    let id = file_id(file)?;
    Ok(Confirmed {
        volume: id.VolumeSerialNumber,
        file: id.FileId.Identifier,
        record: Sha256::digest(record).into(),
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::checkpoint;

fn broken(message: &str) -> TrustError {
    TrustError::Broken(message.into())
}

fn raw(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn wide_z(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn is_error(e: &io::Error, code: u32) -> bool {
    e.raw_os_error() == Some(code as i32)
}

fn win_io(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    if code >> 16 == 0x8007 {
        io::Error::from_raw_os_error((code & 0xffff) as i32)
    } else {
        io::Error::other(e)
    }
}

fn wait(end: Instant) -> bool {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return false;
    }
    std::thread::sleep(left.min(INTERVAL));
    Instant::now() < end
}

fn lock_writer(file: &File) -> Result<(), TrustError> {
    // Like blocking flock, wait for the current transaction to finish. Only
    // file sharing violations during open or replacement use the retry budget.
    // SAFETY: the handle is synchronous; this locks one byte at offset zero
    // and keeps the OVERLAPPED live until the blocking operation returns.
    unsafe {
        LockFileEx(
            raw(file),
            LOCKFILE_EXCLUSIVE_LOCK,
            None,
            1,
            0,
            &mut OVERLAPPED::default(),
        )
    }
    .map_err(|e| storage("acquire delivery write.lock", win_io(e)))
}

/// [`lock_writer`] for a caller that must be able to stop while another
/// writer holds the lock.
fn lock_writer_until(
    file: &File,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(), TrustError> {
    loop {
        if stop() {
            return Err(storage(STOPPED_LOCK.0, STOPPED_LOCK.1));
        }
        // SAFETY: as in lock_writer; this call returns without waiting.
        match unsafe {
            LockFileEx(
                raw(file),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                None,
                1,
                0,
                &mut OVERLAPPED::default(),
            )
        } {
            Ok(()) => return Ok(()),
            Err(e) => {
                let e = win_io(e);
                if !is_error(&e, ERROR_LOCK_VIOLATION.0) {
                    return Err(storage("acquire delivery write.lock", e));
                }
            }
        }
        std::thread::sleep(INTERVAL);
    }
}

fn retry_open<T>(end: Instant, mut open: impl FnMut() -> io::Result<T>) -> Result<T, TrustError> {
    loop {
        match open() {
            Err(e) if is_error(&e, ERROR_SHARING_VIOLATION.0) && wait(end) => {}
            result => {
                return result.map_err(|e| {
                    if let Some(err) = e.get_ref().and_then(|e| e.downcast_ref::<TrustError>()) {
                        err.clone()
                    } else {
                        storage("open delivery file", e)
                    }
                });
            }
        }
    }
}

struct LocalMem(*mut c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        // SAFETY: the pointer belongs to the Windows local allocator.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0)));
        }
    }
}

fn sid(text: PCWSTR) -> Result<LocalMem, TrustError> {
    let mut out = PSID::default();
    // SAFETY: the SDDL SID string is static and Windows initializes the result.
    unsafe { ConvertStringSidToSidW(text, &mut out) }.map_err(|e| storage("resolve SID", e))?;
    Ok(LocalMem(out.0))
}

fn creation_descriptor(area: Area) -> Result<LocalMem, TrustError> {
    let system = sid(w!("S-1-5-18"))?;
    let mut member = BOOL::default();
    // SAFETY: SID and output are live; None queries the effective token.
    unsafe { CheckTokenMembership(None, PSID(system.0), &mut member) }
        .map_err(|e| storage("check SYSTEM membership", e))?;
    let text = match (member.as_bool(), area) {
        // Kanade is a shared container. Preserve the normal inheritance for
        // other consumers; the delivery directory stops inheritance itself.
        (true, Area::Ancestor) => w!("O:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)"),
        (false, Area::Ancestor) => w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)"),
        // Read access permits locking a byte, so keep it off the writer lock.
        (true, Area::Lock) => w!("O:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)"),
        (false, Area::Lock) => w!("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)"),
        (true, Area::File | Area::Directory) => w!("O:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)"),
        (false, Area::File | Area::Directory) => {
            w!("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)")
        }
    };
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the constant SDDL is NUL-terminated; Windows allocates the descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(text, SDDL_REVISION_1, &mut sd, None)
    }
    .map_err(|e| storage("build protected delivery DACL", e))?;
    Ok(LocalMem(sd.0))
}

pub(super) fn elevated() -> Result<bool, TrustError> {
    let admins = sid(w!("S-1-5-32-544"))?;
    let mut member = BOOL::default();
    // SAFETY: SID and output are live; None checks the effective token.
    unsafe { CheckTokenMembership(None, PSID(admins.0), &mut member) }
        .map_err(|e| storage("check Administrators membership", e))?;
    Ok(member.as_bool())
}

#[derive(Clone, Copy)]
enum Area {
    Ancestor,
    Directory,
    File,
    Lock,
}

fn kind(file: &File, area: Area) -> Result<(), TrustError> {
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    let mut info = FILE_STANDARD_INFO::default();
    let directory = matches!(area, Area::Ancestor | Area::Directory);
    // SAFETY: the file and output buffers correspond to these information classes.
    unsafe {
        if GetFileType(raw(file)) != FILE_TYPE_DISK {
            return Err(broken("delivery storage is not on a disk"));
        }
        GetFileInformationByHandleEx(
            raw(file),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .and_then(|()| {
            GetFileInformationByHandleEx(
                raw(file),
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        })
    }
    .map_err(|e| storage("check delivery object type", e))?;
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.Directory != directory
        || info.DeletePending
        || (!directory && info.NumberOfLinks != 1)
    {
        return Err(broken(
            "reparse, hard-linked, delete-pending or wrong-type delivery object",
        ));
    }
    Ok(())
}

fn validate(file: &File, area: Area, installer_sid: &[u8]) -> Result<(), TrustError> {
    kind(file, area)?;
    let ancestor = matches!(area, Area::Ancestor);
    let (mut owner, mut dacl, mut sd) = (
        PSID::default(),
        std::ptr::null_mut(),
        PSECURITY_DESCRIPTOR::default(),
    );
    // SAFETY: the returned owner and DACL point inside the owned security descriptor.
    unsafe {
        GetSecurityInfo(
            raw(file),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    }
    .ok()
    .map_err(|e| storage("read delivery owner and DACL", e))?;
    let _descriptor = LocalMem(sd.0);
    // SAFETY: SIDs passed to this closure are checked and remain in the descriptor.
    let trusted = |id: PSID| unsafe {
        IsWellKnownSid(id, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(id, WinBuiltinAdministratorsSid).as_bool()
            || (ancestor && sid_bytes(id) == installer_sid)
    };
    if owner.0.is_null() || !unsafe { IsValidSid(owner) }.as_bool() || !trusted(owner) {
        return Err(broken("untrusted delivery owner"));
    }
    if dacl.is_null() || !unsafe { IsValidAcl(dacl) }.as_bool() {
        return Err(broken("missing or invalid delivery DACL"));
    }
    if !ancestor {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: descriptor and outputs remain live.
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }
            .map_err(|e| storage("check protected DACL", e))?;
        if control & SE_DACL_PROTECTED.0 == 0 {
            return Err(broken("delivery object DACL is not protected"));
        }
    }
    let rx = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
    // Shared container ancestors may allow creation of siblings, not deletion
    // of existing children, changes to security, or writes to managed objects.
    let allowed = match area {
        Area::Ancestor => {
            rx | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES
        }
        Area::Lock => FILE_ACCESS_RIGHTS(0),
        Area::Directory | Area::File => rx,
    };
    let (mut system, mut admins) = (0, 0);
    for i in 0..unsafe { u32::from((*dacl).AceCount) } {
        let mut ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: valid ACL, valid ACE index, and the output remains live.
        unsafe { GetAce(dacl, i, &mut ace) }.map_err(|e| storage("enumerate delivery DACL", e))?;
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if ancestor && (header.AceFlags & INHERIT_ONLY_ACE.0 as u8 != 0 || header.AceType == 1) {
            continue;
        }
        if header.AceType != 0 {
            return Err(broken("unsupported delivery DACL entry"));
        }
        let offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        let size = usize::from(header.AceSize);
        if size < offset + 8 {
            return Err(broken("truncated delivery ACE"));
        }
        let ptr = unsafe { ace.cast::<u8>().add(offset) };
        if size < offset + 8 + 4 * usize::from(unsafe { *ptr.add(1) }) {
            return Err(broken("truncated delivery ACE SID"));
        }
        let id = PSID(ptr.cast());
        if !unsafe { IsValidSid(id) }.as_bool() {
            return Err(broken("invalid delivery ACE SID"));
        }
        let mut mask = unsafe { (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask };
        unsafe {
            MapGenericMask(
                &mut mask,
                &GENERIC_MAPPING {
                    GenericRead: FILE_GENERIC_READ.0,
                    GenericWrite: FILE_GENERIC_WRITE.0,
                    GenericExecute: FILE_GENERIC_EXECUTE.0,
                    GenericAll: FILE_ALL_ACCESS.0,
                },
            );
        }
        if !trusted(id) && mask & !allowed.0 != 0 {
            return Err(broken("untrusted write or delete rights in delivery DACL"));
        }
        if header.AceFlags & INHERIT_ONLY_ACE.0 as u8 == 0 {
            if unsafe { IsWellKnownSid(id, WinLocalSystemSid) }.as_bool() {
                system |= mask;
            }
            if unsafe { IsWellKnownSid(id, WinBuiltinAdministratorsSid) }.as_bool() {
                admins |= mask;
            }
        }
    }
    if !ancestor && (system & admins & FILE_ALL_ACCESS.0) != FILE_ALL_ACCESS.0 {
        return Err(broken(
            "delivery DACL must grant SYSTEM and Administrators full control",
        ));
    }
    Ok(())
}

// SAFETY: the caller holds a live, validated SID.
unsafe fn sid_bytes<'a>(id: PSID) -> &'a [u8] {
    let p = id.0.cast::<u8>();
    unsafe { std::slice::from_raw_parts(p, 8 + 4 * usize::from(*p.add(1))) }
}

struct Volume {
    root: PathBuf,
    installer_sid: Vec<u8>,
}

impl Volume {
    fn walk_start(path: &Path) -> Result<(Arc<Directory>, Vec<&OsStr>), TrustError> {
        let mut components = path.components();
        let drive = match components.next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d,
                _ => return Err(broken("delivery path must use a fixed local DOS drive")),
            },
            _ => return Err(broken("delivery path must be absolute")),
        };
        if components.next() != Some(Component::RootDir) {
            return Err(broken("delivery path must be absolute"));
        }
        let parts = components
            .map(|c| match c {
                Component::Normal(s) if safe_name(s) => Ok(s),
                _ => Err(broken("invalid delivery path component")),
            })
            .collect::<Result<_, _>>()?;
        let drive = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
        let drive = PCWSTR(drive.as_ptr());
        // SAFETY: the drive string is NUL-terminated and the successful handle is owned.
        let file = unsafe {
            if GetDriveTypeW(drive) != 3 {
                return Err(broken("delivery storage requires a fixed local drive"));
            }
            CreateFileW(
                drive,
                DIR_ACCESS.0,
                PIN_SHARE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| storage("open delivery volume root", e))?;
        let file = unsafe { File::from_raw_handle(file.0) };
        let physical = final_path(&file)?;
        let mut root_parts = physical.components();
        if !matches!(root_parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(),
            Prefix::Verbatim(n) if n.as_encoded_bytes().starts_with(b"Volume{") && n.as_encoded_bytes().ends_with(b"}")))
            || !matches!(root_parts.next(), None | Some(Component::RootDir))
            || root_parts.next().is_some()
        {
            return Err(broken("drive mapping is not a physical volume root"));
        }
        let mut fs = [0u16; 8];
        // SAFETY: live filesystem handle, writable buffer and NUL-terminated GUID root.
        unsafe {
            GetVolumeInformationByHandleW(raw(&file), None, None, None, None, Some(&mut fs))
                .map_err(|e| storage("read delivery filesystem type", e))?;
            if GetDriveTypeW(PCWSTR(wide_z(physical.as_os_str()).as_ptr())) != 3 {
                return Err(broken("delivery volume is not fixed and local"));
            }
        }
        if !fs.starts_with(&[78, 84, 70, 83, 0]) {
            return Err(broken("delivery storage requires NTFS"));
        }
        let installer = sid(TRUSTED_INSTALLER)?;
        let installer_sid = unsafe { sid_bytes(PSID(installer.0)) }.to_vec();
        validate(&file, Area::Ancestor, &installer_sid)?;
        let volume = Arc::new(Self {
            root: physical,
            installer_sid,
        });
        Ok((
            Arc::new(Directory {
                file,
                volume,
                area: Area::Ancestor,
                parent: None,
            }),
            parts,
        ))
    }

    fn open_for_flush(&self) -> Result<File, TrustError> {
        let mut path = wide_z(self.root.as_os_str());
        if path[path.len() - 2] == b'\\' as u16 {
            path.pop();
            *path.last_mut().unwrap() = 0;
        }
        // SAFETY: opening the volume device identified by the pinned root's
        // volume GUID, without a trailing slash (which would open a directory).
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_WRITE.0,
                PIN_SHARE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
        }
        .map_err(|e| storage("open NTFS volume for flush (requires elevation)", e))?;
        Ok(unsafe { File::from_raw_handle(handle.0) })
    }
}

fn flush_volume(file: &File) -> io::Result<()> {
    // SAFETY: this is the owned NTFS volume handle acquired before mutation.
    unsafe { FlushFileBuffers(raw(file)) }.map_err(win_io)
}

struct Directory {
    file: File,
    volume: Arc<Volume>,
    area: Area,
    parent: Option<Arc<Directory>>,
}

impl Directory {
    fn child(
        self: &Arc<Self>,
        name: &OsStr,
        create: bool,
        managed: bool,
        check_namespace: &impl Fn(&Path) -> Result<(), TrustError>,
    ) -> Result<Option<Arc<Self>>, TrustError> {
        let open = |disposition, sd| {
            open_relative(
                &self.file,
                name,
                DIR_ACCESS,
                PIN_SHARE,
                disposition,
                FILE_DIRECTORY_FILE,
                sd,
            )
        };
        let area = if managed {
            Area::Directory
        } else {
            Area::Ancestor
        };
        let file = match open(FILE_OPEN, None) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                check_namespace(&final_path(&self.file)?.join(name))?;
                let _volume = self.volume.open_for_flush()?;
                let sd = creation_descriptor(area)?;
                open(FILE_OPEN_IF, Some(&sd))
                    .map_err(|e| storage("create protected delivery directory", e))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(storage(
                    "open delivery directory without following reparse points",
                    e,
                ));
            }
        };
        // Catch a reparse tag installed while this ancestor was empty. A
        // pinned child now prevents removal or replacement of the ancestor.
        kind(&self.file, self.area)?;
        validate(&file, area, &self.volume.installer_sid)?;
        if managed {
            check_namespace(&final_path(&file)?)?;
        }
        Ok(Some(Arc::new(Self {
            file,
            area,
            volume: self.volume.clone(),
            parent: Some(self.clone()),
        })))
    }

    fn recheck(&self) -> Result<(), TrustError> {
        let mut current = Some(self);
        while let Some(dir) = current {
            validate(&dir.file, dir.area, &dir.volume.installer_sid)?;
            current = dir.parent.as_deref();
        }
        Ok(())
    }

    fn open_file(
        &self,
        name: &str,
        access: FILE_ACCESS_RIGHTS,
        share: FILE_SHARE_MODE,
    ) -> io::Result<Option<File>> {
        match open_relative(
            &self.file,
            OsStr::new(name),
            access | CHECK,
            share,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
            None,
        ) {
            Ok(file) => {
                let area = if name == LOCK_FILE {
                    Area::Lock
                } else {
                    Area::File
                };
                validate(&file, area, &self.volume.installer_sid).map_err(io::Error::other)?;
                Ok(Some(file))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn record(&self, name: &str) -> Result<Option<File>, TrustError> {
        retry_open(Instant::now() + WAIT, || {
            self.open_file(name, FILE_GENERIC_READ, ALL_SHARE)
        })
    }

    fn record_id(&self, name: &str) -> io::Result<Option<[u8; 16]>> {
        self.open_file(name, CHECK, ALL_SHARE)?
            .map(|file| Ok(file_id(&file)?.FileId.Identifier))
            .transpose()
    }
}

fn final_path(file: &File) -> Result<PathBuf, TrustError> {
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: the file and writable buffer are live.
        let len =
            unsafe { GetFinalPathNameByHandleW(raw(file), &mut buf, VOLUME_NAME_GUID) } as usize;
        if len == 0 {
            return Err(storage(
                "resolve delivery handle identity",
                io::Error::last_os_error(),
            ));
        }
        if len < buf.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buf[..len])));
        }
        buf.resize(len + 1, 0);
    }
}

/// The deepest existing directory of `path`, opened through the same checked
/// no-reparse walk as the delivery store, and whether components are missing.
fn walk_existing(path: &Path) -> Result<(Arc<Directory>, bool), TrustError> {
    let (mut dir, parts) = Volume::walk_start(path)?;
    for name in parts {
        let Some(next) = dir.child(name, false, false, &|_| Ok(()))? else {
            return Ok((dir, true));
        };
        dir = next;
    }
    Ok((dir, false))
}

fn resolve_name(path: &Path) -> Result<PathBuf, TrustError> {
    let (mut dir, parts) = Volume::walk_start(path)?;
    for (i, name) in parts.iter().enumerate() {
        let Some(next) = dir.child(name, false, false, &|_| Ok(()))? else {
            let mut path = final_path(&dir.file)?;
            path.extend(&parts[i..]);
            return Ok(path);
        };
        dir = next;
    }
    final_path(&dir.file)
}

fn beneath(child: &Path, parent: &Path) -> bool {
    let mut child = child.components();
    parent.components().all(|parent| {
        child.next().is_some_and(|child| {
            let c: Vec<_> = child.as_os_str().encode_wide().collect();
            let p: Vec<_> = parent.as_os_str().encode_wide().collect();
            // SAFETY: the slices are live during comparison.
            unsafe { CompareStringOrdinal(&c, &p, true) == CSTR_EQUAL }
        })
    })
}

fn safe_name(name: &OsStr) -> bool {
    let mut last = 0;
    for c in name.encode_wide() {
        if c <= 31 || [b':' as u16, b'/' as u16, b'\\' as u16].contains(&c) {
            return false;
        }
        last = c;
    }
    last != 0 && ![b'.' as u16, b' ' as u16].contains(&last)
}

fn open_relative(
    parent: &File,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    share: FILE_SHARE_MODE,
    disposition: NTCREATEFILE_CREATE_DISPOSITION,
    options: NTCREATEFILE_CREATE_OPTIONS,
    sd: Option<&LocalMem>,
) -> io::Result<File> {
    let mut units: Vec<u16> = name.encode_wide().collect();
    let length = u16::try_from(units.len() * 2)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "delivery component too long"))?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: PWSTR(units.as_mut_ptr()),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: raw(parent),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: sd.map_or(std::ptr::null(), |sd| sd.0.cast_const().cast()),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle = HANDLE::default();
    // SAFETY: object names one checked component below the pinned parent;
    // all arguments remain live during the synchronous call.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &object,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            None,
            0,
        )
    };
    if status.0 < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

fn replacement_guard(parent: &File, name: &str) -> io::Result<Option<File>> {
    // POSIX replacement leaves existing compatible readers on the old record.
    // Hold DELETE access until the rename so a reader that does not share
    // DELETE still causes a sharing violation, even if NTFS would replace it.
    match open_relative(
        parent,
        OsStr::new(name),
        DELETE,
        ALL_SHARE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
        None,
    ) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn rename(file: &File, parent: &File, name: &str, replace: bool) -> io::Result<()> {
    #[repr(C)]
    struct Rename {
        flags: u32,
        root: HANDLE,
        name_len: u32,
        name: [u16; 32],
    }
    let mut info = Rename {
        flags: if replace {
            FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS
        } else {
            0
        },
        root: raw(parent),
        name_len: 0,
        name: [0; 32],
    };
    for (slot, unit) in info.name.iter_mut().zip(name.encode_utf16()) {
        *slot = unit;
    }
    info.name_len = (name.len() * 2) as u32; // fixed ASCII record names only
    // SAFETY: aligned FILE_RENAME_INFORMATION, live handles and a relative
    // name. Both information classes perform a single NTFS namespace operation.
    let status = unsafe {
        NtSetInformationFile(
            raw(file),
            &mut IO_STATUS_BLOCK::default(),
            (&raw const info).cast(),
            (offset_of!(Rename, name) as u32) + info.name_len,
            if replace {
                FileRenameInformationEx
            } else {
                FileRenameInformation
            },
        )
    };
    if status.0 < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    Ok(())
}

struct Staged {
    file: File,
    remove: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.remove {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: the validated staging handle has DELETE access and was
            // never installed at a committed name.
            let _ = unsafe {
                SetFileInformationByHandle(
                    raw(&self.file),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
        }
    }
}
