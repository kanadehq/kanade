//! Protected Windows namespaces for the CLI installer. Use single-component,
//! no-follow opens relative to pinned parents, and inspect the handles that
//! will actually be read, written or deleted.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::offset_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_DISPOSITION,
    NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
};
use windows::Win32::Foundation::{
    ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HANDLE, HLOCAL, LocalFree, OBJ_CASE_INSENSITIVE,
    OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, CheckTokenMembership, DACL_SECURITY_INFORMATION,
    GENERIC_MAPPING, GetAce, GetSecurityDescriptorControl, GetTokenInformation, INHERIT_ONLY_ACE,
    IsValidAcl, IsValidSid, IsWellKnownSid, MapGenericMask, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ACCESS_RIGHTS, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO,
    FILE_READ_ATTRIBUTES, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FILE_TRAVERSE, FILE_TYPE_DISK, FILE_WRITE_ATTRIBUTES, FILE_WRITE_EA, FileAttributeTagInfo,
    FileDispositionInfoEx, FileIdInfo, FileStandardInfo, GetDriveTypeW,
    GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE, SetFileInformationByHandle, VOLUME_NAME_GUID,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFilesX64, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR, w};

const FILE_CHECK: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0);
const DIR_ACCESS: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(FILE_CHECK.0 | FILE_TRAVERSE.0);
const PIN_SHARE: FILE_SHARE_MODE = FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
const LOCK_BUDGET: Duration = Duration::from_secs(5);
const LOCK_INTERVAL: Duration = Duration::from_millis(25);
const DRIVE_FIXED: u32 = 3; // GetDriveTypeW
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileId {
    volume: u64,
    id: [u8; 16],
}

#[cfg(test)]
impl FileId {
    pub(super) fn zero_for_test() -> Self {
        Self {
            volume: 0,
            id: [0; 16],
        }
    }
}

pub(super) struct Layout {
    pub(super) install: Dir,
    pub(super) state: Dir,
    pub(super) locks: Dir,
}

impl Layout {
    pub(super) fn system() -> Result<Self> {
        let owner =
            if token_user(|sid| Ok(unsafe { IsWellKnownSid(sid, WinLocalSystemSid) }.as_bool()))? {
                "SY"
            } else {
                let mut sid = PSID::default();
                // SAFETY: Windows allocates a SID from this constant string; we own the result.
                unsafe { ConvertStringSidToSidW(w!("S-1-5-32-544"), &mut sid) }?;
                let _sid_mem = LocalMem(sid.0);
                let mut admin = BOOL::default();
                // SAFETY: sid and the output BOOL are valid; None checks the effective token.
                unsafe { CheckTokenMembership(None, sid, &mut admin) }?;
                ensure!(
                    admin.as_bool(),
                    "CLI deployment requires Administrators or LocalSystem"
                );
                "BA"
            };
        let policy = Policy::System(owner);
        let program_files = Dir::existing_path(&known_folder(&FOLDERID_ProgramFilesX64)?, &policy)?;
        let program_data = Dir::existing_path(&known_folder(&FOLDERID_ProgramData)?, &policy)?;
        Self::under(&program_files, &program_data)
    }

    #[cfg(test)]
    pub(super) fn isolated(root: &Path) -> Result<Self> {
        let policy = Policy::Test {
            sid: token_user(sid_string)?.into(),
        };
        let root = Dir::existing_path(root, &policy)?;
        let program_files = root.child_in("ProgramFiles", Area::Private)?;
        let program_data = root.child_in("ProgramData", Area::Private)?;
        Self::under(&program_files, &program_data)
    }

    #[cfg(test)]
    pub(super) fn set_writer_for_test(
        &mut self,
        writer: impl Fn(&Dir, &str, &[u8]) -> Option<Result<FileId>> + Send + Sync + 'static,
    ) {
        let writer: Arc<TestWriter> = Arc::new(writer);
        self.install.test_writer = Some(Arc::clone(&writer));
        self.state.test_writer = Some(writer);
    }

    fn under(program_files: &Dir, program_data: &Dir) -> Result<Self> {
        let mut install = program_files.child_in("Kanade", Area::SharedInstall)?;
        let data = program_data.child_in("Kanade", Area::SharedData)?;
        let mut state = data.child_in("deploy", Area::Private)?.child("cli")?;
        let locks = data.child_in("locks", Area::Private)?;
        let cleanup = Arc::new(locks.child("pending-writes")?);
        install.cleanup = Some(Arc::clone(&cleanup));
        state.cleanup = Some(cleanup);
        Ok(Self {
            install,
            state,
            locks,
        })
    }

    pub(super) fn retry_aborted_writes(&self) {
        self.state.retry_aborted_writes();
        for parent in [&self.install, &self.state] {
            match parent.open_dir(OsStr::new("stage"), parent.area.owned_child(), None) {
                Ok(stage) => stage.retry_aborted_writes(),
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
                Err(error) => tracing::debug!(%error, "cannot open CLI staging for write cleanup"),
            }
        }
    }
}

#[cfg(test)]
type TestWriter = dyn Fn(&Dir, &str, &[u8]) -> Option<Result<FileId>> + Send + Sync;

#[derive(Clone)]
enum Policy {
    System(&'static str),
    #[cfg(test)]
    Test {
        sid: Arc<str>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    // OS ancestors and the shared Kanade data directory may allow other users
    // to create siblings, not delete/replace existing trusted children. NTFS
    // cannot set a name-surrogate reparse point on a nonempty directory.
    SystemPath,
    SharedData,
    // Existing agent installations inherit Program Files ACLs. Unlike the
    // shared data parent, this directory cannot grant untrusted create rights.
    SharedInstall,
    Private,
    Install,
}

impl Area {
    fn managed(self) -> bool {
        matches!(self, Self::Private | Self::Install)
    }

    fn owned_child(self) -> Self {
        match self {
            Self::SharedInstall => Self::Install,
            area => area,
        }
    }
}

struct Pin {
    file: File,
    // Use the volume GUID path for the few Win32 APIs requiring a path. This
    // is stable even if the original DOS drive mapping changes.
    path: PathBuf,
    volume: u64,
    _parent: Option<Arc<Pin>>,
}

pub(super) struct Dir {
    pin: Arc<Pin>,
    policy: Policy,
    area: Area,
    cleanup: Option<Arc<Dir>>,
    #[cfg(test)]
    test_writer: Option<Arc<TestWriter>>,
}

#[cfg(test)]
pub(super) fn failed_write_for_test(
    dir: &Dir,
    name: &str,
    bytes: &[u8],
    partial: bool,
    fail_delete: bool,
) -> Result<FileId> {
    let delete = |file: &File| {
        if fail_delete {
            Err(io::Error::other("injected abort deletion failure"))
        } else {
            delete_handle(file)
        }
    };
    if partial {
        dir.write_new_with(
            name,
            |file| {
                file.write_all(&bytes[..4])?;
                Err(io::Error::other("injected partial write"))
            },
            File::sync_all,
            delete,
        )
    } else {
        dir.write_new_with(
            name,
            |file| file.write_all(bytes),
            |_| Err(io::Error::other("injected flush failure")),
            delete,
        )
    }
}

impl Dir {
    fn existing_path(path: &Path, policy: &Policy) -> Result<Self> {
        let mut parts = path.components();
        let drive = match parts.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                _ => bail!(
                    "CLI deployment path must use a local drive: {}",
                    path.display()
                ),
            },
            _ => bail!("CLI deployment path must be absolute: {}", path.display()),
        };
        ensure!(
            parts.next() == Some(Component::RootDir),
            "CLI deployment path must be absolute"
        );
        let drive_path = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
        let drive_path = PCWSTR(drive_path.as_ptr());
        // SAFETY: drive_path is a NUL-terminated DOS drive root.
        ensure!(
            unsafe { GetDriveTypeW(drive_path) } == DRIVE_FIXED,
            "CLI deployment requires a fixed drive"
        );
        // SAFETY: valid root path and flags. The handle is transferred to File exactly once.
        let handle = unsafe {
            CreateFileW(
                drive_path,
                DIR_ACCESS.0,
                PIN_SHARE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .context("open the fixed drive root")?;
        let file = unsafe { File::from_raw_handle(handle.0) };
        let mut fs = [0_u16; 8];
        // SAFETY: live file handle and a valid writable buffer.
        unsafe {
            GetVolumeInformationByHandleW(raw(&file), None, None, None, None, Some(&mut fs))
        }?;
        ensure!(
            fs.starts_with(&[b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0]),
            "CLI deployment requires NTFS"
        );
        let root_path = volume_path(&file)?;
        check_kind(&file, true)?;
        policy.check_acl(&file, Area::SystemPath)?;
        let volume = file_id(&file)?.volume;
        let mut current = Self {
            pin: Arc::new(Pin {
                file,
                path: root_path,
                volume,
                _parent: None,
            }),
            policy: policy.clone(),
            area: Area::SystemPath,
            cleanup: None,
            #[cfg(test)]
            test_writer: None,
        };
        for part in parts {
            let Component::Normal(name) = part else {
                bail!("invalid ancestor component")
            };
            check_component(name)?;
            current = current.open_dir(name, Area::SystemPath, None)?;
        }
        Ok(current)
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.pin
            .path
            .join(managed_name(name).expect("installer name must be one safe component"))
    }

    #[cfg(test)]
    pub(super) fn dir_path(&self) -> &Path {
        &self.pin.path
    }

    pub(super) fn child(&self, name: &str) -> Result<Self> {
        self.child_in(name, self.area.owned_child())
    }

    fn child_in(&self, name: &str, area: Area) -> Result<Self> {
        self.open_dir(
            managed_name(name)?,
            area,
            Some(self.policy.descriptor(area)?),
        )
    }

    fn open_dir(&self, name: &OsStr, area: Area, create: Option<LocalMem>) -> Result<Self> {
        let path = self.pin.path.join(name);
        let disposition = if create.is_some() {
            FILE_OPEN_IF
        } else {
            FILE_OPEN
        };
        let file = open_relative(
            &self.pin.file,
            name,
            DIR_ACCESS,
            PIN_SHARE,
            disposition,
            FILE_DIRECTORY_FILE,
            create.as_ref(),
        )
        .with_context(|| format!("open CLI deployment directory {}", path.display()))?;
        // Detect a tag installed on an empty shared ancestor before this
        // child was opened. Afterward our pinned child keeps it nonempty.
        check_kind(&self.pin.file, true)?;
        check_kind(&file, true).with_context(|| format!("check directory {}", path.display()))?;
        self.policy
            .check_acl(&file, area)
            .with_context(|| format!("check directory security for {}", path.display()))?;
        Ok(Self {
            pin: Arc::new(Pin {
                file,
                path,
                volume: self.pin.volume,
                _parent: Some(Arc::clone(&self.pin)),
            }),
            policy: self.policy.clone(),
            area,
            cleanup: self.cleanup.clone(),
            #[cfg(test)]
            test_writer: self.test_writer.clone(),
        })
    }

    /// Open a validated regular file for streaming. The handle excludes
    /// ordinary competing data writers and deletes until it is dropped.
    pub(super) fn open_read(&self, name: &str) -> Result<Option<(FileId, File)>> {
        Ok(self.open_read_sized(name)?.map(|(file, id, _)| (id, file)))
    }

    pub(super) fn read(&self, name: &str, max: u64) -> Result<Option<(FileId, Vec<u8>)>> {
        let Some((file, id, size)) = self.open_read_sized(name)? else {
            return Ok(None);
        };
        ensure!(
            size <= max,
            "CLI deployment file {name} exceeds its size limit"
        );
        let mut bytes = Vec::with_capacity(usize::try_from(size)?);
        file.take(max.saturating_add(1))
            .read_to_end(&mut bytes)
            .with_context(|| format!("read CLI deployment file {name}"))?;
        ensure!(
            bytes.len() as u64 == size,
            "CLI deployment file {name} changed size during read"
        );
        Ok(Some((id, bytes)))
    }

    fn open_read_sized(&self, name: &str) -> Result<Option<(File, FileId, u64)>> {
        self.open_file(name, FILE_GENERIC_READ, FILE_SHARE_READ)
    }

    fn open_file(
        &self,
        name: &str,
        access: FILE_ACCESS_RIGHTS,
        share: FILE_SHARE_MODE,
    ) -> Result<Option<(File, FileId, u64)>> {
        let entry = managed_name(name)?;
        let file = match open_relative(
            &self.pin.file,
            entry,
            access | FILE_CHECK,
            share,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
            None,
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("open CLI deployment file {name}"));
            }
        };
        let (id, size) = self.check_file(&file, name)?;
        Ok(Some((file, id, size)))
    }

    fn check_file(&self, file: &File, name: &str) -> Result<(FileId, u64)> {
        let size = check_kind(file, false).with_context(|| format!("check file {name}"))?;
        self.policy
            .check_acl(file, self.area.owned_child())
            .with_context(|| format!("check file security for {name}"))?;
        Ok((file_id(file)?, size))
    }

    pub(super) fn write_new(&self, name: &str, bytes: &[u8]) -> Result<FileId> {
        #[cfg(test)]
        if let Some(result) = self
            .test_writer
            .as_ref()
            .and_then(|writer| writer(self, name, bytes))
        {
            return result;
        }
        self.write_new_with(
            name,
            |file| file.write_all(bytes),
            File::sync_all,
            delete_handle,
        )
    }

    fn write_new_with(
        &self,
        name: &str,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        sync: impl FnOnce(&File) -> io::Result<()>,
        delete: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<FileId> {
        let (mut file, id) = self.create_file(name)?;
        // Publish ownership before writing any payload. The record is a
        // protected empty file: its atomic name carries the parent and file IDs
        // and the staging name, so recording ownership needs no payload write.
        let marker = match self.mark_write(name, id) {
            Ok(marker) => marker,
            Err(error) => {
                delete_private(&file);
                return Err(error);
            }
        };
        let result = write(&mut file)
            .with_context(|| format!("write CLI deployment file {name}"))
            .and_then(|()| {
                sync(&file).with_context(|| format!("flush CLI deployment file {name}"))
            });
        if let Err(error) = result {
            match delete(&file) {
                Ok(()) => delete_private(&marker),
                Err(cleanup) => tracing::debug!(%name, %cleanup, "left CLI write cleanup record"),
            }
            return Err(error);
        }
        if let Err(error) = delete_handle(&marker) {
            // The caller must not publish a file still subject to write cleanup.
            delete_private(&file);
            return Err(error)
                .with_context(|| format!("clear CLI write cleanup record for {name}"));
        }
        Ok(id)
    }

    fn create_file(&self, name: &str) -> Result<(File, FileId)> {
        let entry = managed_name(name)?;
        let sd = self.policy.descriptor(self.area.owned_child())?;
        let file = open_relative(
            &self.pin.file,
            entry,
            FILE_GENERIC_WRITE | FILE_CHECK | DELETE,
            FILE_SHARE_MODE(0),
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            Some(&sd),
        )
        .with_context(|| format!("exclusively create CLI deployment file {name}"))?;
        let (id, _) = self.check_file(&file, name)?;
        Ok((file, id))
    }

    fn write_scope(&self) -> Result<String> {
        let parent = file_id(&self.pin.file)?;
        Ok(format!(
            "{:016x}.{}.",
            parent.volume,
            Uuid::from_bytes(parent.id)
        ))
    }

    fn mark_write(&self, name: &str, id: FileId) -> Result<File> {
        let cleanup = self
            .cleanup
            .as_ref()
            .expect("managed writes require a cleanup directory");
        let marker = format!("{}{}.{name}", self.write_scope()?, Uuid::from_bytes(id.id));
        let (file, _) = cleanup.create_file(&marker)?;
        file.sync_all()
            .with_context(|| format!("flush CLI write cleanup record for {name}"))?;
        Ok(file)
    }

    pub(super) fn discard(&self, name: &str, candidate: DeleteCandidate) {
        if let Err(error) = delete_handle(&candidate.file) {
            tracing::debug!(%name, %error, "could not discard unpublished CLI file");
            if let Err(record) = self.mark_write(name, candidate.id) {
                tracing::warn!(%name, %record, "could not record unpublished CLI file for cleanup");
            }
        }
    }

    pub(super) fn retry_aborted_writes(&self) {
        if let Err(error) = self.retry_aborted_writes_inner() {
            tracing::debug!(%error, "cannot retry aborted CLI writes");
        }
    }

    fn retry_aborted_writes_inner(&self) -> Result<()> {
        let cleanup = self
            .cleanup
            .as_ref()
            .expect("managed writes require a cleanup directory");
        let scope = self.write_scope()?;
        for entry in std::fs::read_dir(&cleanup.pin.path)? {
            let entry = entry?.file_name();
            let Some(record_name) = entry.to_str() else {
                continue;
            };
            let Some((id, name)) = record_name
                .strip_prefix(&scope)
                .and_then(|record| record.split_once('.'))
            else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(id) else {
                continue;
            };
            let Some((txn, suffix)) = name.split_once('.') else {
                continue;
            };
            if Uuid::parse_str(txn).is_err()
                || !matches!(
                    suffix,
                    "tmp" | "new.exe" | "new.json" | "backup.exe" | "backup.json"
                )
            {
                continue;
            }
            let OpenDelete::Ready(marker) = cleanup.open_delete(record_name) else {
                continue;
            };
            if marker.size() != 0 {
                continue;
            }

            let expected = FileId {
                volume: self.pin.volume,
                id: *id.as_bytes(),
            };
            match self.open_delete(name) {
                OpenDelete::Ready(file) if file.id() == expected => {
                    if let Err(error) = file.delete() {
                        tracing::debug!(%name, %error, "CLI write cleanup is still pending");
                        continue;
                    }
                }
                OpenDelete::Busy(_) => continue,
                OpenDelete::Missing => {}
                OpenDelete::Ready(_) | OpenDelete::Unsafe(_) => {
                    tracing::warn!(%name, "leaving unrecognized file at aborted CLI write path");
                }
            }
            delete_private(&marker.file);
        }
        Ok(())
    }

    /// The caller holds the deployment lock. Only Administrators and SYSTEM
    /// can mutate these namespaces; all other principals are denied by the
    /// checked ACLs. The lock serializes the identity check and move across
    /// installers; the Win32 no-replace flag also guards a vacant target.
    pub(super) fn rename(
        &self,
        from: &str,
        expected: FileId,
        dst: &Self,
        to: &str,
        replace: Option<FileId>,
    ) -> Result<()> {
        managed_name(from)?;
        managed_name(to)?;
        ensure!(
            self.pin.volume == dst.pin.volume,
            "CLI deployment move crosses volumes"
        );
        // Check against the destination ACL policy too: a same-volume move
        // retains the source security descriptor.
        let (source, source_id, _) = self
            .open_file(from, FILE_CHECK, FILE_SHARE_READ)?
            .with_context(|| format!("CLI deployment source {from} is missing"))?;
        ensure!(
            source_id == expected,
            "CLI deployment source {from} has unexpected identity"
        );
        dst.policy.check_acl(&source, dst.area.owned_child())?;
        let mut flags = MOVEFILE_WRITE_THROUGH;
        let target_id = dst
            .open_file(to, FILE_CHECK, FILE_SHARE_READ)?
            .map(|(_, id, _)| id);
        ensure!(
            target_id == replace,
            "CLI deployment destination {to} has unexpected identity"
        );
        if let Some(id) = target_id {
            ensure!(
                id != source_id,
                "CLI deployment source and destination are the same file"
            );
            flags |= MOVEFILE_REPLACE_EXISTING;
        }
        // MoveFileEx must be allowed to take DELETE access on both files. No
        // lease is dropped on their directories or any ancestor of either.
        drop(source);
        let from_path = wide_z(self.path(from).as_os_str());
        let to_path = wide_z(dst.path(to).as_os_str());
        // SAFETY: both NUL-terminated paths have pinned, checked ancestors.
        // No MOVEFILE_COPY_ALLOWED: this cannot degrade into copy/delete.
        unsafe { MoveFileExW(PCWSTR(from_path.as_ptr()), PCWSTR(to_path.as_ptr()), flags) }
            .map_err(windows_io)
            .with_context(|| format!("atomically move CLI deployment file {from} to {to}"))
    }

    /// MoveFileExW can report access denied when replacing a file held without
    /// delete sharing. Confirm contention with a non-mutating DELETE open
    /// rather than treating every access denial as transient.
    pub(super) fn replace_contended(&self, name: &str, error: &anyhow::Error) -> bool {
        contention(error)
            || (error
                .root_cause()
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
                && self
                    .open_file(name, DELETE, FILE_SHARE_READ)
                    .is_err_and(|e| contention(&e)))
    }

    pub(super) fn remove(&self, name: &str, expected: FileId) -> Result<()> {
        let (file, id, _) = self
            .open_file(name, DELETE, FILE_SHARE_READ)?
            .with_context(|| format!("CLI deployment file {name} is missing"))?;
        ensure!(
            id == expected,
            "refusing to delete unexpected CLI deployment file {name}"
        );
        // Delete via the same validated regular-file handle, which excludes
        // competing DELETE opens, not through a second path lookup.
        delete_handle(&file).with_context(|| format!("delete CLI deployment file {name}"))
    }

    /// Open a retired file with READ + DELETE access on one handle so the caller
    /// can verify its identity, size, digest and ACL before deleting that exact
    /// handle without reopening by name.
    pub(super) fn open_delete(&self, name: &str) -> OpenDelete {
        let entry = match managed_name(name) {
            Ok(entry) => entry,
            Err(error) => return OpenDelete::Unsafe(error),
        };
        let file = match open_relative(
            &self.pin.file,
            entry,
            FILE_GENERIC_READ | DELETE | FILE_CHECK,
            FILE_SHARE_READ,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
            None,
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return OpenDelete::Missing,
            Err(error) => {
                return OpenDelete::Busy(
                    anyhow::Error::new(error)
                        .context(format!("open CLI deployment file {name} for deletion")),
                );
            }
        };
        match self.check_file(&file, name) {
            Ok((id, size)) => OpenDelete::Ready(DeleteCandidate { file, id, size }),
            Err(error) if contention(&error) => OpenDelete::Busy(error),
            Err(error) => OpenDelete::Unsafe(error),
        }
    }

    pub(super) fn lock(&self, name: &str) -> Result<File> {
        self.lock_for(name, LOCK_BUDGET)
    }

    fn lock_for(&self, name: &str, budget: Duration) -> Result<File> {
        let entry = managed_name(name)?;
        let sd = self.policy.descriptor(self.area)?;
        let start = Instant::now();
        loop {
            match open_relative(
                &self.pin.file,
                entry,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_SHARE_MODE(0),
                FILE_OPEN_IF,
                FILE_NON_DIRECTORY_FILE,
                Some(&sd),
            ) {
                Ok(file) => {
                    self.check_file(&file, name)?;
                    return Ok(file);
                }
                Err(error) if sharing_violation(&error) => {
                    let left = budget.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        return Err(error).with_context(|| {
                            format!("timed out acquiring CLI deployment lock {name}")
                        });
                    }
                    std::thread::sleep(left.min(LOCK_INTERVAL));
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("open CLI deployment lock {name}"));
                }
            }
        }
    }
}

pub(super) struct DeleteCandidate {
    file: File,
    id: FileId,
    size: u64,
}

impl DeleteCandidate {
    pub(super) fn id(&self) -> FileId {
        self.id
    }

    pub(super) fn size(&self) -> u64 {
        self.size
    }

    pub(super) fn read_file(&mut self) -> &mut File {
        &mut self.file
    }

    pub(super) fn delete(self) -> Result<()> {
        delete_handle(&self.file).context("delete verified CLI deployment file")
    }
}

pub(super) enum OpenDelete {
    Missing,
    Busy(anyhow::Error),
    Unsafe(anyhow::Error),
    Ready(DeleteCandidate),
}

fn delete_private(file: &File) {
    if let Err(error) = delete_handle(file) {
        tracing::debug!(%error, "could not delete private CLI deployment file");
    }
}

fn delete_handle(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                | FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK.0,
        ),
    };
    // SAFETY: caller holds a validated regular-file handle with DELETE access.
    unsafe {
        SetFileInformationByHandle(
            raw(file),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    }
    .map_err(windows_io)
}

fn raw(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn wide_z(name: &OsStr) -> Vec<u16> {
    name.encode_wide().chain(Some(0)).collect()
}

fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: the GUID is valid; the returned task allocator buffer is owned.
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None) }
        .context("resolve Windows deployment known folder")?;
    ensure!(!path.is_null(), "known folder path is missing");
    // SAFETY: Windows supplied a NUL-terminated string; free it after copying.
    let result = unsafe { PathBuf::from(OsString::from_wide(path.as_wide())) };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(result)
}

fn volume_path(file: &File) -> Result<PathBuf> {
    let mut buf = [0_u16; 64];
    // SAFETY: file is a live volume-root handle; buf is writable.
    let n = unsafe { GetFinalPathNameByHandleW(raw(file), &mut buf, VOLUME_NAME_GUID) } as usize;
    if n == 0 {
        return Err(io::Error::last_os_error()).context("resolve physical volume root");
    }
    ensure!(
        n < buf.len(),
        "physical volume root exceeded its GUID path size"
    );
    let path = PathBuf::from(OsString::from_wide(&buf[..n]));
    let mut parts = path.components();
    ensure!(
        matches!(parts.next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Verbatim(name)
                if name.as_encoded_bytes().starts_with(b"Volume{")
                    && name.as_encoded_bytes().ends_with(b"}")))
            && (parts.next().is_none_or(|part| part == Component::RootDir))
            && parts.next().is_none(),
        "drive mapping does not identify a volume GUID root"
    );
    Ok(path)
}

fn check_component(name: &OsStr) -> Result<()> {
    let mut last = None;
    for unit in name.encode_wide() {
        ensure!(
            unit > 31 && ![b'\\' as u16, b'/' as u16, b':' as u16].contains(&unit),
            "unsafe CLI deployment path component"
        );
        last = Some(unit);
    }
    ensure!(
        last.is_some_and(|unit| unit != b'.' as u16 && unit != b' ' as u16),
        "unsafe CLI deployment path component suffix"
    );
    Ok(())
}

fn managed_name(name: &str) -> Result<&OsStr> {
    let entry = OsStr::new(name);
    check_component(entry)?;
    ensure!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "unsafe CLI deployment file name"
    );
    let stem = name.split('.').next().unwrap_or_default();
    ensure!(
        !(["AUX", "CON", "NUL", "PRN"]
            .iter()
            .any(|d| stem.eq_ignore_ascii_case(d))
            || (stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit()
                && (stem[..3].eq_ignore_ascii_case("COM")
                    || stem[..3].eq_ignore_ascii_case("LPT")))),
        "reserved Windows device name"
    );
    Ok(entry)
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
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component too long"))?;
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
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: object describes a single checked child of a live pinned parent.
    // All buffers remain live during the synchronous call. FILE_OPEN_IF accepts
    // existing objects without truncation or applying the create descriptor.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &object,
            &mut status_block,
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
        // SAFETY: the input is a native status returned by NtCreateFile.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    // SAFETY: the successful call returned an owned kernel handle.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

fn check_kind(file: &File, directory: bool) -> Result<u64> {
    let mut attributes = FILE_ATTRIBUTE_TAG_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    // SAFETY: the handle is live and each output buffer matches its information class.
    unsafe {
        ensure!(GetFileType(raw(file)) == FILE_TYPE_DISK, "not a disk file");
        GetFileInformationByHandleEx(
            raw(file),
            FileAttributeTagInfo,
            (&raw mut attributes).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )?;
        GetFileInformationByHandleEx(
            raw(file),
            FileStandardInfo,
            (&raw mut standard).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )?;
    }
    ensure!(
        attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "reparse point is not permitted"
    );
    ensure!(
        standard.Directory == directory && !standard.DeletePending,
        "unexpected file type or delete-pending file"
    );
    ensure!(
        standard.NumberOfLinks == 1,
        "hard-linked file is not permitted"
    );
    Ok(u64::try_from(standard.EndOfFile)?)
}

fn file_id(file: &File) -> Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the handle is live and the output buffer matches FileIdInfo.
    unsafe {
        GetFileInformationByHandleEx(
            raw(file),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }?;
    Ok(FileId {
        volume: info.VolumeSerialNumber,
        id: info.FileId.Identifier,
    })
}

fn windows_io(error: windows::core::Error) -> io::Error {
    let code = error.code().0 as u32;
    if code >> 16 == 0x8007 {
        io::Error::from_raw_os_error((code & 0xffff) as i32)
    } else {
        io::Error::other(error)
    }
}

fn sharing_violation(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [ERROR_SHARING_VIOLATION.0, ERROR_LOCK_VIOLATION.0].contains(&(code as u32))
    })
}

pub(super) fn contention(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(sharing_violation)
    })
}

pub(super) fn permission_denied(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
    })
}

struct LocalMem(*mut c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns a buffer allocated by the LocalAlloc family.
        unsafe { LocalFree(Some(HLOCAL(self.0))) };
    }
}

fn token_user<T>(f: impl FnOnce(PSID) -> Result<T>) -> Result<T> {
    let mut handle = HANDLE::default();
    // SAFETY: GetCurrentProcess is the current process pseudo-handle; the result is owned.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) }?;
    let token = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    // TOKEN_USER plus up to 68 bytes of aligned SID data.
    let mut buf = [0_usize; 16];
    let mut needed = 0;
    // SAFETY: token is live, buf is aligned and large enough, and f runs before buf dies.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut needed,
        )?;
        f((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

fn sid_string(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: the caller obtained sid from a live token or validated ACL/descriptor.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }?;
    let _mem = LocalMem(text.0.cast());
    Ok(unsafe { text.to_string() }?)
}

impl Policy {
    fn descriptor(&self, area: Area) -> Result<LocalMem> {
        let owner = match self {
            Self::System(sid) => *sid,
            #[cfg(test)]
            Self::Test { sid, .. } => sid,
        };
        // This shared parent also covers legacy data such as user-session
        // launchers. Preserve inherited Users RX there without granting write.
        let inherit = if area == Area::SharedData { "OICI" } else { "" };
        let mut sddl = format!("O:{owner}D:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)");
        if matches!(area, Area::Install | Area::SharedInstall | Area::SharedData) {
            use std::fmt::Write as _;
            write!(sddl, "(A;{inherit};FRFX;;;BU)")?;
        }
        #[cfg(test)]
        if let Self::Test { sid, .. } = self {
            use std::fmt::Write as _;
            write!(sddl, "(A;{inherit};FA;;;{sid})")?;
        }
        security_descriptor(&sddl)
    }

    fn check_acl(&self, file: &File, area: Area) -> Result<()> {
        // A test's caller-owned temporary directory can live below profiles
        // with unrelated inherited ACEs. Only its managed descendants use
        // the installer ACL policy; ancestor handles still reject reparse
        // points and are pinned against renames just as in production.
        #[cfg(test)]
        if matches!(self, Self::Test { .. }) && area == Area::SystemPath {
            return Ok(());
        }

        let mut owner = PSID::default();
        let mut dacl = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the output owner and DACL point into the owned descriptor returned by Windows.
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
        .ok()?;
        let _mem = LocalMem(sd.0);
        // SAFETY: owner and DACL are null or parts of the live OS-produced descriptor.
        ensure!(
            !owner.0.is_null() && unsafe { IsValidSid(owner) }.as_bool(),
            "invalid owner SID"
        );
        ensure!(
            self.trusted_sid(owner, area)?,
            "untrusted CLI deployment owner"
        );
        ensure!(
            !dacl.is_null() && unsafe { IsValidAcl(dacl) }.as_bool(),
            "missing or invalid CLI deployment DACL"
        );
        if area.managed() {
            let (mut control, mut revision) = (0, 0);
            // SAFETY: sd is live and both outputs are valid.
            unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }?;
            ensure!(
                control & SE_DACL_PROTECTED.0 != 0,
                "CLI deployment DACL must not inherit"
            );
        }

        let mut admin_access = 0;
        let mut system_access = 0;
        let rx = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;
        let shared = rx
            | FILE_ADD_FILE.0
            | FILE_ADD_SUBDIRECTORY.0
            | FILE_WRITE_EA.0
            | FILE_WRITE_ATTRIBUTES.0;
        // SAFETY: the validated ACL stays live for enumeration.
        for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl, index, &mut ace) }?;
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if header.AceFlags & INHERIT_ONLY_ACE.0 as u8 != 0 {
                continue;
            }
            match header.AceType {
                0 => {}                           // ACCESS_ALLOWED_ACE_TYPE
                1 if !area.managed() => continue, // ACCESS_DENIED_ACE_TYPE: no authority to mutate
                _ => bail!("unsupported CLI deployment DACL entry"),
            }
            // A basic allow ACE stores the SID inline immediately after the
            // mask. Bound the SID before asking Windows to inspect it.
            let offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            let ace_size = usize::from(header.AceSize);
            ensure!(ace_size >= offset + 8, "malformed CLI deployment allow ACE");
            let sid_bytes = unsafe { ace.cast::<u8>().add(offset) };
            let subauthorities = usize::from(unsafe { *sid_bytes.add(1) });
            ensure!(
                ace_size >= offset + 8 + 4 * subauthorities,
                "truncated CLI deployment ACE SID"
            );
            let sid = PSID(sid_bytes.cast());
            ensure!(
                unsafe { IsValidSid(sid) }.as_bool(),
                "invalid CLI deployment ACE SID"
            );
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
                )
            };
            if unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) }.as_bool() {
                admin_access |= mask;
            } else if unsafe { IsWellKnownSid(sid, WinLocalSystemSid) }.as_bool() {
                system_access |= mask;
            } else if !self.trusted_sid(sid, area)? {
                let allowed = match area {
                    Area::SystemPath | Area::SharedData => shared,
                    Area::SharedInstall => rx,
                    Area::Install
                        if unsafe { IsWellKnownSid(sid, WinBuiltinUsersSid) }.as_bool() =>
                    {
                        rx
                    }
                    _ => 0,
                };
                ensure!(
                    mask & !allowed == 0,
                    "untrusted rights on CLI deployment object"
                );
            }
        }
        if area.managed() {
            ensure!(
                admin_access & FILE_ALL_ACCESS.0 == FILE_ALL_ACCESS.0
                    && system_access & FILE_ALL_ACCESS.0 == FILE_ALL_ACCESS.0,
                "CLI deployment DACL must grant Administrators and LocalSystem full control"
            );
        }
        Ok(())
    }

    fn trusted_sid(&self, sid: PSID, area: Area) -> Result<bool> {
        // SAFETY: callers obtained sid from a live, checked security descriptor.
        if unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) }.as_bool()
            || unsafe { IsWellKnownSid(sid, WinLocalSystemSid) }.as_bool()
        {
            return Ok(true);
        }
        #[cfg(test)]
        if let Self::Test { sid: current, .. } = self {
            let sid = sid_string(sid)?;
            return Ok(sid == current.as_ref());
        }
        Ok(matches!(area, Area::SystemPath | Area::SharedInstall)
            && sid_string(sid)? == TRUSTED_INSTALLER)
    }
}

fn security_descriptor(sddl: &str) -> Result<LocalMem> {
    let text = wide_z(OsStr::new(sddl));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: text is a valid NUL-terminated buffer; Windows allocates the output.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }?;
    Ok(LocalMem(sd.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows::Win32::System::IO::DeviceIoControl;

    #[test]
    fn rename_and_remove_require_current_identities() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let dir = &layout.state;
        let stage = dir.child("stage")?;
        let old = dir.write_new("current", b"old")?;
        let new = stage.write_new("next", b"new")?;
        assert!(dir.write_new("current", b"overwrite").is_err());
        assert!(stage.rename("next", old, dir, "other", None).is_err());
        assert!(stage.rename("next", new, dir, "current", None).is_err());
        assert!(
            stage
                .rename("next", new, dir, "current", Some(new))
                .is_err()
        );
        assert!(dir.remove("current", new).is_err());
        assert_eq!(dir.read("current", 3)?, Some((old, b"old".to_vec())));
        assert_eq!(stage.read("next", 3)?, Some((new, b"new".to_vec())));

        stage.rename("next", new, dir, "current", Some(old))?;
        assert!(stage.read("next", 3)?.is_none());
        assert_eq!(dir.read("current", 3)?, Some((new, b"new".to_vec())));
        assert!(dir.read("current", 2).is_err());
        dir.remove("current", new)?;
        assert!(dir.read("current", 3)?.is_none());
        Ok(())
    }

    #[test]
    fn a_file_opened_without_delete_sharing_is_not_moved_or_removed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let id = layout.install.write_new("kanade.exe", b"old image")?;
        let directory = &layout.install;
        let (open_id, running) = directory
            .open_read("kanade.exe")?
            .context("missing test image")?;
        assert_eq!(open_id, id);
        assert!(contention(
            &directory
                .rename("kanade.exe", id, directory, "old.exe", None)
                .expect_err("the existing file denies delete sharing")
        ));
        assert!(contention(&directory.remove("kanade.exe", id).expect_err(
            "the installer must not delete through a conflicting handle"
        )));
        assert_eq!(
            directory.read("kanade.exe", 32)?,
            Some((id, b"old image".to_vec()))
        );
        assert!(directory.read("old.exe", 32)?.is_none());
        drop(running);
        directory.rename("kanade.exe", id, directory, "old.exe", None)?;
        assert_eq!(
            directory.read("old.exe", 32)?,
            Some((id, b"old image".to_vec()))
        );
        Ok(())
    }

    #[test]
    fn pinned_ancestors_cannot_be_renamed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let source = root.path().join("ProgramFiles");
        let target = root.path().join("moved");
        assert!(fs::rename(&source, &target).is_err());
        let id = layout.install.write_new("kanade.exe", b"image")?;
        assert_eq!(
            layout.install.read("kanade.exe", 5)?,
            Some((id, b"image".to_vec()))
        );
        drop(layout);
        fs::rename(&source, &target)?;
        assert_eq!(fs::read(target.join("Kanade/kanade.exe"))?, b"image");
        Ok(())
    }

    #[test]
    fn hard_links_are_rejected_even_when_the_identity_matches() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let state = &layout.state;
        let id = state.write_new("current", b"data")?;
        fs::hard_link(state.path("current"), state.path("alias"))?;
        assert!(state.read("current", 32).is_err());
        assert!(
            state
                .rename("current", id, state, "promoted", None)
                .is_err()
        );
        assert!(state.remove("current", id).is_err());
        assert_eq!(fs::read(state.path("alias"))?, b"data");
        assert!(state.read("promoted", 32)?.is_none());
        Ok(())
    }

    /// A junction exercises a real name-surrogate reparse point and does not
    /// require Developer Mode, elevation or symlink creation privileges.
    fn junction(at: &Path, target: &Path) -> Result<()> {
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;
        let target = target.canonicalize()?;
        let units: Vec<_> = target.as_os_str().encode_wide().collect();
        let display = units
            .strip_prefix(&[92, 92, 63, 92])
            .context("expected a verbatim DOS path")?;
        let substitute: Vec<_> = [92, 63, 63, 92]
            .into_iter()
            .chain(display.iter().copied())
            .collect();
        let native_len = u16::try_from(substitute.len() * 2)?;
        let display_len = u16::try_from(display.len() * 2)?;
        let data_len = native_len + display_len + 12;
        let mut reparse = Vec::with_capacity(usize::from(data_len) + 8);
        reparse.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        for value in [data_len, 0, 0, native_len, native_len + 2, display_len] {
            reparse.extend(value.to_le_bytes());
        }
        for unit in substitute
            .into_iter()
            .chain(Some(0))
            .chain(display.iter().copied())
            .chain(Some(0))
        {
            reparse.extend(unit.to_le_bytes());
        }
        fs::create_dir(at)?;
        let path = wide_z(at.as_os_str());
        // SAFETY: open a known empty directory with a NUL-terminated path for the FSCTL.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_WRITE_ATTRIBUTES.0,
                PIN_SHARE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }?;
        let junction = unsafe { File::from_raw_handle(handle.0) };
        let mut returned = 0;
        // SAFETY: reparse is a complete mount-point REPARSE_DATA_BUFFER.
        unsafe {
            DeviceIoControl(
                raw(&junction),
                FSCTL_SET_REPARSE_POINT,
                Some(reparse.as_ptr().cast()),
                reparse.len() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }?;
        Ok(())
    }

    #[test]
    fn junctions_are_not_traversed_at_any_level() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let link = layout.state.path("link");
        junction(&link, outside.path())?;
        assert!(layout.state.child("link").is_err());
        assert!(Layout::isolated(&link).is_err());
        for name in ["..", "file:stream", "../outside", "trailing.", "NUL.txt"] {
            assert!(layout.state.write_new(name, b"data").is_err());
        }
        assert!(fs::read_dir(outside.path())?.next().is_none());
        fs::remove_dir(link)?;
        Ok(())
    }

    #[test]
    fn inherited_agent_directory_allows_fresh_cli_only_without_untrusted_writes() -> Result<()> {
        for (users, usable) in [("FRFX", true), ("FRFWFX", false)] {
            let temp = tempfile::tempdir()?;
            let user = token_user(sid_string)?;
            let root = Dir::existing_path(
                temp.path(),
                &Policy::Test {
                    sid: user.clone().into(),
                },
            )?;
            let inherited = security_descriptor(&format!(
                "O:{user}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{user})(A;OICI;{users};;;BU)"
            ))?;
            let program_files = root.open_dir(
                OsStr::new("ProgramFiles"),
                Area::SystemPath,
                Some(inherited),
            )?;
            let program_data = root.child_in("ProgramData", Area::Private)?;
            let agent_dir = program_files.path("Kanade");
            fs::create_dir(&agent_dir)?;
            let agent = agent_dir.join("kanade-agent.exe");
            fs::write(&agent, b"existing agent")?;

            let layout = Layout::under(&program_files, &program_data);
            if !usable {
                assert!(layout.is_err());
                assert!(!agent_dir.join("kanade.exe").exists());
                continue;
            }

            let layout = layout?;
            let install = &layout.install;
            assert!(install.read("kanade.exe", 32)?.is_none());
            let stage = install.child("stage")?;
            let staged = stage.write_new("fresh.exe", b"fresh CLI")?;
            stage.rename("fresh.exe", staged, install, "kanade.exe", None)?;
            assert_eq!(
                install.read("kanade.exe", 32)?,
                Some((staged, b"fresh CLI".to_vec()))
            );
            assert_eq!(fs::read(agent)?, b"existing agent");

            // The directory exception does not grandfather a script-managed image.
            install.remove("kanade.exe", staged)?;
            fs::write(install.path("kanade.exe"), b"unmanaged CLI")?;
            assert!(install.read("kanade.exe", 32).is_err());
        }
        Ok(())
    }

    #[test]
    fn protected_objects_reject_an_untrusted_allow_ace() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let dir = &layout.state;
        let user = token_user(sid_string)?;
        let unsafe_sd = security_descriptor(&format!(
            "O:{user}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{user})(A;;FW;;;WD)"
        ))?;
        let mut file = open_relative(
            &dir.pin.file,
            OsStr::new("unexpected"),
            FILE_GENERIC_WRITE,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            Some(&unsafe_sd),
        )?;
        file.write_all(b"preserve")?;
        let id = file_id(&file)?;
        drop(file);
        assert!(dir.read("unexpected", 32).is_err());
        assert!(dir.remove("unexpected", id).is_err());
        assert_eq!(fs::read(dir.path("unexpected"))?, b"preserve");

        let folder = open_relative(
            &dir.pin.file,
            OsStr::new("unsafe"),
            DIR_ACCESS,
            PIN_SHARE,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
            Some(&unsafe_sd),
        )?;
        drop(folder);
        assert!(dir.child("unsafe").is_err());
        Ok(())
    }

    #[test]
    fn lock_contention_times_out_and_release_preserves_the_lock_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let first = Layout::isolated(root.path())?;
        let second = Layout::isolated(root.path())?;
        let held = first.locks.lock("deploy.lock")?;
        let id = file_id(&held)?;
        let error = second
            .locks
            .lock_for("deploy.lock", Duration::from_millis(40))
            .expect_err("a second installer must not bypass the lock");
        assert!(contention(&error));
        assert!(fs::remove_file(first.locks.path("deploy.lock")).is_err());
        drop(held);
        let acquired = second.locks.lock("deploy.lock")?;
        assert_eq!(file_id(&acquired)?, id);
        Ok(())
    }

    fn list_names(dir: &Dir) -> Result<Vec<String>> {
        let mut names = fs::read_dir(dir.dir_path())?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn write_new_deletes_aborted_file_on_partial_write_and_flush_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let layout = Layout::isolated(root.path())?;
        let keep = layout.state.write_new("keep", b"preserve me")?;

        for (name, partial, expected) in [
            ("staged.part", true, "injected partial write"),
            ("staged.unflushed", false, "injected flush failure"),
        ] {
            let error =
                failed_write_for_test(&layout.state, name, b"0123456789abcdef", partial, false)
                    .expect_err("injected write/flush fault must fail");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(layout.state.read(name, 64)?.is_none());
            assert_eq!(list_names(&layout.state)?, vec!["keep".to_string()]);
        }

        assert_eq!(
            layout.state.read("keep", 64)?,
            Some((keep, b"preserve me".to_vec()))
        );
        Ok(())
    }

    #[test]
    fn persist_cleans_temporary_file_on_write_flush_and_replace_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut layout = Layout::isolated(root.path())?;
        let orig = layout.state.write_new("journal.json", b"original")?;

        for (partial, expected) in [
            (true, "injected partial write"),
            (false, "injected flush failure"),
        ] {
            layout.set_writer_for_test(move |dir, name, bytes| {
                Some(failed_write_for_test(dir, name, bytes, partial, false))
            });
            let state = &layout.state;
            let error = super::super::persist(state, "journal.json", b"replacement", Some(orig))
                .expect_err("injected temp fault must fail persist");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert_eq!(
                state.read("journal.json", 64)?,
                Some((orig, b"original".to_vec()))
            );
            assert_eq!(list_names(state)?, vec!["journal.json".to_string()]);
        }

        layout.state.test_writer = None;
        let state = &layout.state;
        // Replace failure from sharing contention must remove the created .tmp file.
        let (_, held) = state
            .open_read("journal.json")?
            .context("missing journal")?;
        let error = super::super::persist(state, "journal.json", b"replacement", Some(orig))
            .expect_err("held destination must reject replace");
        assert!(state.replace_contended("journal.json", &error), "{error:#}");
        assert_eq!(
            state.read("journal.json", 64)?,
            Some((orig, b"original".to_vec()))
        );
        assert_eq!(list_names(state)?, vec!["journal.json".to_string()]);
        drop(held);

        // Replace failure from unexpected destination identity must also remove .tmp.
        assert!(super::super::persist(state, "journal.json", b"replacement", None).is_err());
        assert_eq!(
            state.read("journal.json", 64)?,
            Some((orig, b"original".to_vec()))
        );
        assert_eq!(list_names(state)?, vec!["journal.json".to_string()]);

        let replaced = super::super::persist(state, "journal.json", b"replacement", Some(orig))?;
        assert_ne!(replaced, orig);
        assert_eq!(
            state.read("journal.json", 64)?,
            Some((replaced, b"replacement".to_vec()))
        );
        assert_eq!(list_names(state)?, vec!["journal.json".to_string()]);
        Ok(())
    }
}
