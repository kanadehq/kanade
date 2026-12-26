//! Bound directory handles for the Unix Backend publication source.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::{
    STATE_FILE, TrustError, check_absolute_dir, check_ancestor_metadata, check_private_metadata,
    flock, storage, storage_checkpoint, sync_directory_with, temp_name,
};

const DIRECTORY_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
const PRIVATE_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;
const LOCK: &CStr = c"write.lock";

pub(super) struct Source {
    delivery: Directory,
    artifact: Option<Directory>,
}

impl Source {
    pub(super) fn open(dir: PathBuf, artifact: Option<PathBuf>) -> Result<Self, TrustError> {
        let source = Self {
            delivery: Directory::open(dir)?,
            artifact: artifact.map(Directory::open).transpose()?,
        };
        if source
            .artifact
            .as_ref()
            .is_some_and(|dir| dir.id == source.delivery.id)
        {
            return Err(TrustError::Broken(
                "publication and artifact authorization must use separate trust directories".into(),
            ));
        }
        Ok(source)
    }

    /// No lock or record access until both configured paths have been checked.
    /// Keep using the retained delivery descriptor, not the reopened path.
    pub(super) fn recheck(&self) -> Result<(), TrustError> {
        self.delivery.recheck("publication")?;
        if let Some(artifact) = &self.artifact {
            artifact.recheck("artifact authorization")?;
        }
        Ok(())
    }

    pub(super) fn contains(&self, name: &str) -> Result<bool, TrustError> {
        self.delivery.contains(&record_name(name))
    }

    pub(super) fn lock(&self) -> Result<File, TrustError> {
        let dir = &self.delivery;
        dir.contains(LOCK)?;
        let file = open_at(
            dir.file.as_raw_fd(),
            LOCK,
            libc::O_RDWR | libc::O_CREAT | PRIVATE_FLAGS,
        )
        .map_err(|e| storage("open lock", e))?;
        check_private_file(&file)?;
        // A paused administrative writer must not strand the mirror's
        // blocking snapshot task during Backend shutdown.
        let lock = flock(file, libc::LOCK_EX | libc::LOCK_NB)?;
        // A path may have changed since the pre-lock checks.
        self.recheck()?;
        Ok(lock)
    }

    pub(super) fn open_record(&self, name: &str) -> Result<Option<File>, TrustError> {
        let dir = &self.delivery;
        let name = record_name(name);
        if !dir.contains(&name)? {
            return Ok(None);
        }
        let file = open_at(dir.file.as_raw_fd(), &name, libc::O_RDONLY | PRIVATE_FLAGS)
            .map_err(|e| storage("open record", e))?;
        check_private_file(&file)?;
        Ok(Some(file))
    }

    pub(super) fn replace_state(&self, bytes: &[u8]) -> Result<(), TrustError> {
        let dir = self.delivery.file.as_raw_fd();
        let name = record_name(STATE_FILE);
        let tmp = record_name(&temp_name(STATE_FILE)?);
        let mut file = open_at(
            dir,
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | PRIVATE_FLAGS,
        )
        .map_err(|e| storage("create temp file", e))?;
        let result = (|| {
            check_private_file(&file)?;
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| storage("write temp file", e))?;
            storage_checkpoint(1)?;
            // SAFETY: dir is held open and both names are NUL-terminated leaf names.
            if unsafe { libc::renameat(dir, tmp.as_ptr(), dir, name.as_ptr()) } != 0 {
                return Err(storage("replace state", io::Error::last_os_error()));
            }
            Ok(())
        })();
        if result.is_err() {
            // SAFETY: dir is held open and tmp is a NUL-terminated leaf name.
            unsafe { libc::unlinkat(dir, tmp.as_ptr(), 0) };
        }
        result?;
        self.sync_dir()
    }

    pub(super) fn sync_dir(&self) -> Result<(), TrustError> {
        sync_directory_with(|| self.delivery.file.sync_all())
    }
}

struct Directory {
    path: PathBuf,
    file: File,
    id: (u64, u64),
}

impl Directory {
    fn open(path: PathBuf) -> Result<Self, TrustError> {
        let (file, id) = open_directory(&path)?;
        Ok(Self { path, file, id })
    }

    fn recheck(&self, label: &str) -> Result<(), TrustError> {
        let (_reopened, id) = open_directory(&self.path)?;
        if id != self.id {
            return Err(TrustError::Broken(format!(
                "{label} trust directory changed identity; explicitly reopen the publication source"
            )));
        }
        Ok(())
    }

    fn contains(&self, name: &CStr) -> Result<bool, TrustError> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: valid directory fd, NUL-terminated name and writable stat buffer.
        let result = unsafe {
            libc::fstatat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(storage("stat trust file", e))
            };
        }
        // SAFETY: fstatat succeeded, initializing stat.
        if unsafe { stat.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(TrustError::Broken("wrong storage file type".into()));
        }
        Ok(true)
    }
}

fn open_directory(path: &Path) -> Result<(File, (u64, u64)), TrustError> {
    check_absolute_dir(path)?;
    let mut file = open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS)
        .map_err(|e| storage("open filesystem root", e))?;
    for component in path.components().skip(1) {
        check_ancestor_metadata(&file.metadata().map_err(|e| storage("fstat ancestor", e))?)?;
        check_fd_acl(&file)?;
        let Component::Normal(name) = component else {
            return Err(TrustError::Broken(
                "invalid trust directory component".into(),
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|e| storage("directory component", e))?;
        file = open_at(file.as_raw_fd(), &name, DIRECTORY_FLAGS)
            .map_err(|e| storage("open protected trust directory", e))?;
    }
    let md = file.metadata().map_err(|e| storage("fstat directory", e))?;
    check_private_metadata(&md, true)?;
    check_fd_acl(&file)?;
    Ok((file, (md.dev(), md.ino())))
}

fn record_name(name: &str) -> CString {
    CString::new(name).expect("internal trust file names contain no NUL")
}

fn open_at(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: callers provide a live fd or AT_FDCWD and a NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: openat returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn check_private_file(file: &File) -> Result<(), TrustError> {
    check_private_metadata(
        &file
            .metadata()
            .map_err(|e| storage("fstat trust file", e))?,
        false,
    )?;
    check_fd_acl(file)
}

#[cfg(not(target_os = "macos"))]
fn check_fd_acl(_: &File) -> Result<(), TrustError> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_fd_acl(file: &File) -> Result<(), TrustError> {
    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
    }
    // SAFETY: file owns a live descriptor and 0x100 is ACL_TYPE_EXTENDED.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), 0x100) };
    super::check_macos_acl(acl, || file.metadata().is_ok())
}
