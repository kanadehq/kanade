//! Installer-only update of the broker address in an existing agent.toml.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use toml_edit::{Document, Item, Value};

// Do not surface TOML, URL, or I/O diagnostics: they can contain config text
// or paths passed by the installer. These errors are safe for its transcript.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("cannot read the provisioned config")]
    ReadSource,
    #[error("provisioned config needs a valid agent.nats_url")]
    InvalidSource,
    #[error("cannot safely read the installed config")]
    ReadInstalled,
    #[error("installed config needs a TOML string at agent.nats_url")]
    InvalidInstalled,
    #[error("only an installed loopback broker can be repaired automatically")]
    NotLoopback,
    #[error("cannot safely replace the installed config")]
    Replace,
}

pub(crate) fn update(installed: &Path, source: &Path, check_only: bool) -> Result<(), Error> {
    let source = fs::read_to_string(source).map_err(|_| Error::ReadSource)?;
    let source_doc = Document::parse(source.as_str()).map_err(|_| Error::InvalidSource)?;
    let url = broker_value(&source_doc)
        .and_then(Value::as_str)
        .filter(|url| valid_broker(url))
        .ok_or(Error::InvalidSource)?;

    let mut installed = platform::Installed::open(installed).map_err(|_| Error::ReadInstalled)?;
    let mut raw = String::new();
    installed
        .file
        .read_to_string(&mut raw)
        .map_err(|_| Error::ReadInstalled)?;
    let doc = Document::parse(raw.as_str()).map_err(|_| Error::InvalidInstalled)?;
    let field = broker_value(&doc).ok_or(Error::InvalidInstalled)?;
    let current = field.as_str().ok_or(Error::InvalidInstalled)?;
    if current == url {
        return Ok(());
    }
    if !valid_broker(current)
        || !current
            .parse::<async_nats::ServerAddr>()
            .is_ok_and(|addr| kanade_shared::nats_client::broker_is_loopback(&addr))
    {
        return Err(Error::NotLoopback);
    }
    // Splice only the string token, not the whole document. This preserves
    // comments, Tera expressions in other values, CRLF, and the UTF-8 BOM.
    let span = field.span().ok_or(Error::InvalidInstalled)?;
    installed
        .replace(check_only, raw.as_bytes(), |file| {
            file.write_all(&raw.as_bytes()[..span.start])?;
            write!(file, "'{url}'")?;
            file.write_all(&raw.as_bytes()[span.end..])
        })
        .map_err(|_| Error::Replace)
}

fn broker_value<'a>(doc: &'a Document<&str>) -> Option<&'a Value> {
    doc.as_table()
        .get("agent")?
        .as_table_like()?
        .get("nats_url")
        .and_then(Item::as_value)
}

fn valid_broker(url: &str) -> bool {
    // The backend provisions a TOML literal, not a Tera expression. Do not
    // render it or introduce template delimiters into the installed config.
    !url.is_empty()
        && !url.contains('\'')
        && !url.bytes().any(|b| matches!(b, 0..=8 | 10..=31 | 127))
        && !["{{", "{%", "{#"].iter().any(|tag| url.contains(tag))
        && !url
            .split_once("://")
            .is_some_and(|(_, rest)| rest.starts_with('/'))
        && url.parse::<async_nats::ServerAddr>().is_ok_and(|addr| {
            !addr.host().is_empty()
                && !addr.host().contains(',')
                && addr.port() != 0
                && addr.username().is_none()
                && addr.password().is_none()
        })
}

fn parent(path: &Path) -> io::Result<&Path> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

#[cfg(unix)]
mod platform {
    use super::*;
    use crate::native_install::fs::{Dir, FileLock, Owner, RenameMode, Stat, sync_fd};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    pub(super) struct Installed {
        pub(super) file: File,
        dir: Dir,
        name: String,
        original: Stat,
    }

    impl Installed {
        pub(super) fn open(path: &Path) -> io::Result<Self> {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(io::ErrorKind::InvalidInput)?;
            // macOS uses /etc -> /private/etc. Resolve that platform alias,
            // then pin the checked directory and never follow the file itself.
            let parent = fs::canonicalize(parent(path)?)?;
            let dir = Dir::open_absolute(&parent, None, Owner::current())?;
            let (file, original) = dir.open_read(name)?;
            Ok(Self {
                file,
                dir,
                name: name.into(),
                original,
            })
        }

        pub(super) fn replace(
            &self,
            check_only: bool,
            original_bytes: &[u8],
            write: impl FnOnce(&mut File) -> io::Result<()>,
        ) -> io::Result<()> {
            let name = format!(".agent-broker-{}.tmp", uuid::Uuid::new_v4());
            let mut staged = self.dir.create_exclusive(&name)?;
            let result = (|| {
                write(&mut staged)?;
                let owner = Owner {
                    uid: self.original.uid,
                    gid: self.original.gid,
                };
                // Keep existing read access and owner write access, never
                // execute, set-ID, or group/other write bits on agent.toml.
                Dir::set_new_metadata(&staged, self.original.mode & 0o644, owner)?;
                sync_fd(staged.as_raw_fd())?;
                // Serialize revalidation and rename across writers. Preflight
                // never renames and must leave no new file behind.
                let _lock = if check_only {
                    None
                } else {
                    Some(
                        FileLock::acquire(
                            &self.dir,
                            ".agent-broker.lock",
                            Owner::current(),
                            Duration::from_secs(10),
                        )?
                        .ok_or(io::ErrorKind::TimedOut)?,
                    )
                };
                let (mut current, stat) = self.dir.open_read(&self.name)?;
                if stat != self.original {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let mut buf = [0; 4096];
                for expected in original_bytes.chunks(buf.len()) {
                    let bytes = &mut buf[..expected.len()];
                    current.read_exact(bytes)?;
                    if bytes != expected {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                if current.read(&mut buf[..1])? != 0
                    || self.dir.stat(&self.name)? != Some(self.original)
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if check_only {
                    self.dir.unlink(&name)
                } else {
                    self.dir
                        .rename_to(&name, &self.dir, &self.name, RenameMode::Replace)
                }
            })();
            if result.is_err() {
                let _ = self.dir.unlink(&name);
            }
            result
        }
    }
    #[cfg(test)]
    #[test]
    fn preserves_same_length_edit_during_broker_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        fs::write(&path, b"level = 'info'").unwrap();
        let installed = Installed::open(&path).unwrap();
        let result = installed.replace(false, b"level = 'info'", |staged| {
            fs::write(&path, b"level = 'warn'")?;
            staged.write_all(b"replacement")
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), b"level = 'warn'");
    }
}
#[cfg(windows)]
mod platform {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
    };
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
        FILE_ID_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FileIdInfo, GetFileInformationByHandleEx,
        WRITE_DAC,
    };

    pub(super) struct Installed {
        pub(super) file: File,
        path: PathBuf,
    }

    impl Installed {
        pub(super) fn open(path: &Path) -> io::Result<Self> {
            let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            if name.as_encoded_bytes().contains(&b':') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let path = fs::canonicalize(parent(path)?)?.join(name);
            let file = open_regular(&path)?;
            Ok(Self { file, path })
        }

        pub(super) fn replace(
            &self,
            check_only: bool,
            _original_bytes: &[u8],
            write: impl FnOnce(&mut File) -> io::Result<()>,
        ) -> io::Result<()> {
            if check_only {
                // Detect a reader that disallows deletion without changing the
                // live file. The real rename must still handle a later lock.
                OpenOptions::new()
                    .access_mode(DELETE.0)
                    .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                    .open(&self.path)?;
            }
            let mut staged = tempfile::Builder::new().prefix(".agent-broker-").make_in(
                parent(&self.path)?,
                |path| {
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .access_mode(FILE_GENERIC_WRITE.0 | WRITE_DAC.0)
                        // No reader can open the stage under its initial inherited DACL.
                        .share_mode(0)
                        .open(path)
                },
            )?;
            let prepared: io::Result<()> = (|| {
                copy_dacl(&self.file, staged.as_file())?;
                write(staged.as_file_mut())?;
                staged.as_file().sync_all()?;
                if file_id(&self.file)? != file_id(&open_regular(&self.path)?)? {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(())
            })();
            // The stage's exclusive handle must close before cleanup or rename.
            let (file, mut staged) = staged.into_parts();
            drop(file);
            prepared?;
            if check_only {
                return staged.close();
            }
            // A same-volume rename retains the staged file's DACL and leaves
            // the installed file intact if the rename fails.
            fs::rename(&staged, &self.path)?;
            staged.disable_cleanup(true);
            Ok(())
        }
    }

    fn handle(file: &File) -> HANDLE {
        HANDLE(file.as_raw_handle())
    }

    fn open_regular(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }

    fn file_id(file: &File) -> io::Result<(u64, [u8; 16])> {
        let mut info = FILE_ID_INFO::default();
        // SAFETY: the handle is live and the output buffer matches FileIdInfo.
        unsafe {
            GetFileInformationByHandleEx(
                handle(file),
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .map_err(io::Error::other)?;
        Ok((info.VolumeSerialNumber, info.FileId.Identifier))
    }

    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
            unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }

    fn copy_dacl(original: &File, staged: &File) -> io::Result<()> {
        let mut dacl = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the handle is live, and both out-pointers have matching types.
        unsafe {
            GetSecurityInfo(
                handle(original),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        }
        .ok()
        .map_err(io::Error::other)?;
        let descriptor = Descriptor(descriptor);
        let (mut control, mut revision) = (0, 0);
        // SAFETY: the descriptor remains live until after SetSecurityInfo.
        unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }
            .map_err(io::Error::other)?;
        let inheritance = if control & SE_DACL_PROTECTED.0 != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        // SAFETY: dacl points into descriptor (or is null for a null DACL).
        // staged was opened with WRITE_DAC and is still empty.
        unsafe {
            SetSecurityInfo(
                handle(staged),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                None,
                None,
                Some(dacl),
                None,
            )
        }
        .ok()
        .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::valid_broker;

    #[test]
    fn provisioned_broker_must_be_a_safe_nats_address() {
        for valid in [
            "nats://broker.example:4222",
            "tls://[::1]:4222",
            "wss://broker.example/nats",
            "wss://broker.example/nats?label=two words",
            "broker.example:4222",
        ] {
            assert!(valid_broker(valid), "{valid}");
        }
        for invalid in [
            "",
            "https://broker.example",
            "nats:///host",
            "nats://token@broker.example:4222",
            "nats://user:password@broker.example:4222",
            "nats://",
            "nats://broker.example:0",
            "nats://broker.example:65536",
            "nats://one,two",
            "nats://broker.{{ vars.domain }}",
            "nats://user:pa'ss@broker",
            "nats://broker\r\nnext",
        ] {
            assert!(!valid_broker(invalid), "{invalid}");
        }
    }
}
