//! Run only the fixed `--version` probe, isolated from other agent launches.

use std::ffi::c_void;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{HRESULT, PCWSTR, PWSTR, w};

use crate::job_object::JobObject;

use super::super::probe::{DEFAULT_PROBE_TIMEOUT, MAX_PROBE_OUTPUT, VersionProbe};

const POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
pub(super) struct WindowsProbe;

impl VersionProbe for WindowsProbe {
    fn version_line(&self, executable: &Path) -> std::result::Result<String, String> {
        run(executable, DEFAULT_PROBE_TIMEOUT).map_err(|e| format!("{e:#}"))
    }
}

fn run(executable: &Path, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    ensure!(executable.is_absolute(), "probe path must be absolute");
    let mut application: Vec<u16> = executable.as_os_str().encode_wide().collect();
    ensure!(
        !application.iter().any(|&c| c == 0 || c == u16::from(b'"')),
        "invalid probe path"
    );
    // Windows parses argv from one string. The executable always has a file
    // name (not a trailing backslash); quotes in file paths are rejected.
    let mut command = Vec::with_capacity(application.len() + 13);
    command.push(u16::from(b'"'));
    command.extend_from_slice(&application);
    command.extend("\" --version\0".encode_utf16());
    application.push(0);
    let directory = system_directory()?;
    let environment = [0u16; 2]; // empty Unicode environment block, not inheritance

    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: true.into(),
        ..Default::default()
    };
    let (stdout_read, stdout_write) = stdout_pipe()?;
    // SAFETY: this writer is the only end of the pipe made inheritable.
    unsafe {
        SetHandleInformation(
            raw(&stdout_write),
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAG_INHERIT,
        )
    }
    .context("cannot enable probe stdout inheritance")?;
    // SAFETY: the fixed Win32 null device name is terminated; the inherited
    // handle satisfies STARTF_USESTDHANDLES for both EOF stdin and discarded stderr.
    let null = unsafe {
        let handle = CreateFileW(
            w!(r"\\.\NUL"),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&security),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .context("open NUL for probe")?;
        OwnedHandle::from_raw_handle(handle.0)
    };

    let handles = [raw(&stdout_write), raw(&null)];
    let mut attributes = InheritedHandles::new(&handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[1];
    startup.StartupInfo.hStdOutput = handles[0];
    startup.StartupInfo.hStdError = handles[1];
    startup.lpAttributeList = attributes.raw();
    let mut process_info = PROCESS_INFORMATION::default();
    let flags = CREATE_NO_WINDOW
        | CREATE_SUSPENDED
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: all startup buffers/handles outlive the call. An explicit
    // lpApplicationName bypasses command-line executable discovery altogether.
    let (process, thread) = unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true, // only the handles in PROC_THREAD_ATTRIBUTE_HANDLE_LIST
            flags,
            Some(environment.as_ptr().cast()),
            PCWSTR(directory.as_ptr()),
            &startup.StartupInfo,
            &mut process_info,
        )
        .context("cannot run probe")?;
        (
            OwnedHandle::from_raw_handle(process_info.hProcess.0),
            OwnedHandle::from_raw_handle(process_info.hThread.0),
        )
    };
    drop(attributes);
    drop(stdout_write);
    drop(null);

    // No user code runs before assignment. Failure never resumes an
    // uncontained child; after assignment every return drops the entire job.
    let _job = JobObject::assign_handle_kill_on_close(raw(&process)).map_err(|error| {
        // SAFETY: the new child is still suspended and this is its own handle.
        let _ = unsafe { TerminateProcess(raw(&process), 1) };
        error.context("cannot contain probe process")
    })?;
    ensure!(Instant::now() < deadline, "timed out");
    // SAFETY: this is the initial thread of our assigned, suspended child.
    if unsafe { ResumeThread(raw(&thread)) } == u32::MAX {
        return Err(windows::core::Error::from_thread()).context("cannot resume probe");
    }
    drop(thread);
    collect_output(raw(&process), raw(&stdout_read), deadline)
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn system_directory() -> Result<[u16; 260]> {
    let mut path = [0; 260];
    // SAFETY: the API borrows the buffer for this call only.
    let len = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    ensure!(
        len > 0 && len < path.len(),
        "cannot locate Windows system directory"
    );
    Ok(path)
}

fn stdout_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    // SAFETY: CreatePipe writes two owned, initially noninheritable handles.
    unsafe {
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        CreatePipe(&mut read, &mut write, None, 0).context("cannot create probe stdout pipe")?;
        Ok((
            OwnedHandle::from_raw_handle(read.0),
            OwnedHandle::from_raw_handle(write.0),
        ))
    }
}

// As with other native launches, all listed handles must outlive the list.
struct InheritedHandles<'a> {
    storage: Vec<usize>,
    _handles: &'a [HANDLE],
}

impl<'a> InheritedHandles<'a> {
    fn new(handles: &'a [HANDLE]) -> Result<Self> {
        let mut size = 0;
        // SAFETY: the first call queries size, then aligned storage is kept
        // alive through DeleteProcThreadAttributeList. The handle array is borrowed.
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
            ensure!(size != 0, "cannot size probe attribute list");
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            let raw = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(raw), 1, None, &mut size)
                .context("cannot initialize probe attribute list")?;
            let mut list = Self {
                storage,
                _handles: handles,
            };
            UpdateProcThreadAttribute(
                list.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast::<c_void>()),
                size_of_val(handles),
                None,
                None,
            )
            .context("cannot restrict probe handle inheritance")?;
            Ok(list)
        }
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }
}

impl Drop for InheritedHandles<'_> {
    fn drop(&mut self) {
        // SAFETY: this attribute list was initialized and still owns its storage.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn collect_output(process: HANDLE, stdout: HANDLE, deadline: Instant) -> Result<String> {
    let mut output = [0; MAX_PROBE_OUTPUT + 1];
    let mut filled = 0;
    let mut exited = false;
    let mut eof = false;
    let broken_pipe = HRESULT::from_win32(ERROR_BROKEN_PIPE.0);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "timed out");
        if !eof {
            let mut available = 0;
            // SAFETY: stdout is the anonymous pipe's sole read handle. After
            // a peek, reading at most the available bytes cannot block.
            match unsafe { PeekNamedPipe(stdout, None, 0, None, Some(&mut available), None) } {
                Ok(()) if available != 0 => {
                    let count = (available as usize).min(output.len() - filled);
                    let mut read = 0;
                    match unsafe {
                        ReadFile(
                            stdout,
                            Some(&mut output[filled..][..count]),
                            Some(&mut read),
                            None,
                        )
                    } {
                        Ok(()) if read != 0 => {
                            filled += read as usize;
                            ensure!(filled <= MAX_PROBE_OUTPUT, "output too large");
                            continue;
                        }
                        Ok(()) => eof = true,
                        Err(e) if e.code() == broken_pipe => eof = true,
                        Err(e) => return Err(e).context("cannot read probe output"),
                    }
                }
                Ok(()) => {}
                Err(e) if e.code() == broken_pipe => eof = true,
                Err(e) => return Err(e).context("cannot inspect probe output pipe"),
            }
        }
        if exited {
            if eof {
                break;
            }
            // The direct process exited, but a descendant still holds stdout.
            std::thread::sleep(remaining.min(POLL));
        } else {
            let wait = remaining.min(POLL).as_millis().max(1) as u32;
            // SAFETY: process is live as a handle for this function, even after exit.
            match unsafe { WaitForSingleObject(process, wait) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    unsafe { GetExitCodeProcess(process, &mut code) }
                        .context("cannot read probe exit status")?;
                    ensure!(code == 0, "probe exited with {code:#x}");
                    exited = true;
                }
                WAIT_TIMEOUT => {}
                _ => {
                    return Err(windows::core::Error::from_thread())
                        .context("cannot wait for probe");
                }
            }
        }
    }
    let text = std::str::from_utf8(&output[..filled]).context("output is not UTF-8")?;
    Ok(text.lines().next().unwrap_or("").trim().to_owned())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows::Win32::System::Threading::GetCurrentProcess;

    use super::super::archive::test_support::{amd64_code, put32};
    use super::*;

    #[test]
    fn launches_the_absolute_executable_with_version_argument() {
        let system = system_directory().unwrap();
        let system = PathBuf::from(OsString::from_wide(
            system.split(|&c| c == 0).next().unwrap(),
        ));
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("tar with 日本語 and spaces.exe");
        std::fs::copy(system.join("tar.exe"), &executable).unwrap();
        let output = WindowsProbe.version_line(&executable).unwrap();
        assert!(
            output.starts_with("bsdtar "),
            "unexpected output: {output:?}"
        );
        assert!(
            WindowsProbe
                .version_line(Path::new("tar.exe"))
                .unwrap_err()
                .contains("absolute")
        );
    }

    #[test]
    fn does_not_inherit_the_agent_environment() {
        assert!(
            std::env::vars_os().next().is_some(),
            "probe test needs a parent environment"
        );
        const TEXT_RVA: u32 = 4096;
        const IMPORT: usize = 64;
        const LOOKUP: usize = 104;
        const ADDRESS: usize = 120;
        const DLL: usize = 136;
        const FUNCTION: usize = 152;
        let entry = [
            0x48, 0x83, 0xec,
            0x28, // sub rsp, 40 (Windows x64 shadow space and stack alignment)
            0xff, 0x15, 110, 0, 0, 0, // call [rip + 110] (GetEnvironmentStringsW)
            0x66, 0x83, 0x38, 0x00, // cmp word ptr [rax], 0 (empty block)
            0x0f, 0x95, 0xc0, // setne al (nonzero exit if it contained any variables)
            0x0f, 0xb6, 0xc0, // movzx eax, al
            0x48, 0x83, 0xc4, 0x28, // add rsp, 40
            0xc3, // ret
        ];
        let mut text = [0; 192];
        text[..entry.len()].copy_from_slice(&entry);
        put32(&mut text, IMPORT, TEXT_RVA + LOOKUP as u32);
        put32(&mut text, IMPORT + 12, TEXT_RVA + DLL as u32);
        put32(&mut text, IMPORT + 16, TEXT_RVA + ADDRESS as u32);
        put32(&mut text, LOOKUP, TEXT_RVA + FUNCTION as u32);
        put32(&mut text, ADDRESS, TEXT_RVA + FUNCTION as u32);
        let library = b"KERNEL32.dll\0";
        let function = b"GetEnvironmentStringsW\0";
        text[DLL..][..library.len()].copy_from_slice(library);
        text[FUNCTION + 2..][..function.len()].copy_from_slice(function);
        let mut image = amd64_code(&text, b"");
        // Set the import table and import address table data directories.
        put32(&mut image, 0x98 + 120, TEXT_RVA + IMPORT as u32);
        put32(&mut image, 0x98 + 124, 40);
        put32(&mut image, 0x98 + 208, TEXT_RVA + ADDRESS as u32);
        put32(&mut image, 0x98 + 212, 16);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("inspect-env.exe");
        std::fs::write(&path, image).unwrap();
        assert_eq!(WindowsProbe.version_line(&path).unwrap(), "");
    }

    #[test]
    fn nonzero_exit_and_hung_image_do_not_pass() {
        let temp = tempfile::tempdir().unwrap();
        let failed = temp.path().join("failed.exe");
        // mov eax, 3; ret
        std::fs::write(&failed, amd64_code(&[0xb8, 3, 0, 0, 0, 0xc3], b"")).unwrap();
        assert!(
            WindowsProbe
                .version_line(&failed)
                .unwrap_err()
                .contains("exited with 0x3")
        );

        let hung = temp.path().join("hung.exe");
        std::fs::write(&hung, amd64_code(&[0xeb, 0xfe], b"")).unwrap(); // jmp to itself
        let started = Instant::now();
        assert_eq!(
            run(&hung, Duration::from_millis(200))
                .unwrap_err()
                .to_string(),
            "timed out"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn output_cap_also_counts_bytes_after_the_version_line() {
        let (read, write) = stdout_pipe().unwrap();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write);
            let mut output = [b'x'; MAX_PROBE_OUTPUT + 1];
            output[..13].copy_from_slice(b"kanade 1.2.3\n");
            file.write_all(&output)
        });
        // SAFETY: the current process pseudo-handle stays valid for the read.
        let running = unsafe { GetCurrentProcess() };
        let output = collect_output(running, raw(&read), Instant::now() + Duration::from_secs(2));
        drop(read);
        writer.join().unwrap().unwrap();
        assert_eq!(output.unwrap_err().to_string(), "output too large");
    }
}
