use super::*;
use ::windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use ::windows::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
};
use ::windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use kanade_shared::publisher_trust::{SystemClock, TrustPublicationSnapshot};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Prefix};
use windows_service::service::{Service, ServiceAccess, ServiceExitCode, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

pub(super) fn local_store(path: &Path) -> PublisherTrustStore {
    PublisherTrustStore::open_windows_delivery(Some(path.into()), Arc::new(SystemClock::new()))
        .unwrap()
}

pub(super) fn publication_snapshot(path: &Path) -> TrustPublicationSnapshot {
    PublisherTrustStore::open_windows_publication(
        path.into(),
        None,
        Arc::new(SystemClock::new()),
        Arc::new(|| false),
    )
    .unwrap()
    .publication_snapshot()
    .unwrap()
}

pub(super) fn file_stamp(path: &Path) -> (Vec<u8>, u64, [u8; 16], std::time::SystemTime) {
    let mut file = File::open(path).unwrap();
    let mut id = FILE_ID_INFO::default();
    // The bytes, modification time and NTFS identity refer to the same open file.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    (
        bytes,
        id.VolumeSerialNumber,
        id.FileId.Identifier,
        file.metadata().unwrap().modified().unwrap(),
    )
}

pub(super) fn sync_admin_directory(path: &Path) {
    // The administrative record is under the protected run root on local NTFS.
    // Flushing its volume also commits the name, not just the file contents.
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        panic!("administrative record needs a local drive");
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        panic!("administrative record needs a local drive");
    };
    OpenOptions::new()
        .write(true)
        .open(format!(r"\\.\{}:", char::from(drive)))
        .unwrap()
        .sync_all()
        .unwrap();
}

pub(super) fn run_root() -> PathBuf {
    PathBuf::from(std::env::var_os("KANADE_GATE4_WINDOWS_ROOT").unwrap())
}

// SCM launches outside the Cargo job object. Record the intended service
// name before creation so the runner can verify and collect it on failure.
pub(in super::super) struct ServiceProcess {
    name: String,
    process: OwnedHandle,
    logs: TempDir,
}

fn open_service(name: &str, access: ServiceAccess) -> Service {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .unwrap()
        .open_service(name, access | ServiceAccess::QUERY_STATUS)
        .unwrap()
}

impl ServiceProcess {
    fn start(role: Role, binary: &Path, config: &Path, data: &Path, logs: TempDir) -> Proc {
        let root = run_root();
        let token = root.file_name().unwrap().to_str().unwrap();
        assert!(token.strip_prefix("kanade-gate4-").is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }));
        for path in [binary, config, data.parent().unwrap(), logs.path()] {
            assert!(
                path.canonicalize()
                    .unwrap()
                    .starts_with(root.canonicalize().unwrap())
            );
        }
        let name = format!("{token}-{}", uuid::Uuid::new_v4().simple());
        let mut ledger = OpenOptions::new()
            .append(true)
            .create(true)
            .open(root.join("services.txt"))
            .unwrap();
        if matches!(role, Role::Agent) {
            let cache = data.strip_prefix(&root).unwrap().join("client_cache");
            writeln!(ledger, "{name}\t{}", cache.display()).unwrap();
        } else {
            writeln!(ledger, "{name}").unwrap();
        }
        ledger.sync_all().unwrap();
        let bin = format!("\"{}\" --config \"{}\"", binary.display(), config.display());
        assert!(
            std::process::Command::new("sc.exe")
                .args(["create", &name, "binPath=", &bin, "start=", "demand"])
                .output()
                .unwrap()
                .status
                .success(),
            "SCM creation failed"
        );
        let environment = [
            format!("KANADE_NATS_USER={}", role.user()),
            format!("KANADE_NATS_PASSWORD={}", role.password()),
            format!("KANADE_AGENT_DATA_DIR={}", data.display()),
            "KANADE_AUTH_DISABLE=1".into(),
            "RUST_LOG=info".into(),
            "NO_COLOR=1".into(),
        ]
        .join("\\0");
        assert!(
            std::process::Command::new("reg.exe")
                .args([
                    "add",
                    &format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{name}"),
                    "/v",
                    "Environment",
                    "/t",
                    "REG_MULTI_SZ",
                    "/d",
                    &environment,
                    "/f"
                ])
                .output()
                .unwrap()
                .status
                .success(),
            "SCM test environment setup failed"
        );
        let service = open_service(&name, ServiceAccess::START);
        service.start::<&str>(&[]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = loop {
            let status = service.query_status().unwrap();
            if status.current_state == ServiceState::Running {
                break status.process_id.expect("SCM service process ID");
            }
            assert_eq!(status.current_state, ServiceState::StartPending);
            assert!(Instant::now() < deadline, "SCM service did not start");
            std::thread::sleep(POLL);
        };
        // Own a handle rather than polling by PID, which can be recycled.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .unwrap();
        let process = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let process = Arc::new(Self {
            name,
            process,
            logs,
        });
        Proc {
            sentinel: Sentinel::new("[gate4-scm]", Output::Service(process)),
        }
    }

    pub(in super::super) fn exited(&self) -> bool {
        match unsafe { WaitForSingleObject(HANDLE(self.process.as_raw_handle()), 0) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            _ => panic!("could not check SCM process liveness"),
        }
    }

    pub(in super::super) fn tail(&self) -> String {
        // Each service start has its own log directory, so an offline restart
        // cannot pass on log lines left by a prior process.
        let mut paths: Vec<_> = std::fs::read_dir(self.logs.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        let mut lines = VecDeque::new();
        for path in paths {
            let log = std::fs::read_to_string(path).unwrap_or_default();
            for line in log.lines().filter(|line| line.contains("publisher trust")) {
                if lines.len() >= OUTPUT_TAIL_LINES {
                    lines.pop_front();
                }
                lines.push_back(line.to_owned());
            }
        }
        lines.make_contiguous().join("\n")
    }
}

pub(super) fn start_named_agent(
    id: &str,
    url: &str,
    dir: &Path,
    store: &Path,
    enabled: bool,
) -> Proc {
    let logs = TempDir::new_in(dir).unwrap();
    let config = dir.join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "[agent]\nid = '{id}'\nnats_url = '{url}'\n\
             [log]\npath = {:?}\nlevel = 'info'\nkeep_days = 7\n\
             [publisher_trust_sync]\nenabled = {enabled}\nstore_dir = {store:?}\n",
            logs.path().join("agent.log"),
        ),
    )
    .unwrap();
    ServiceProcess::start(Role::Agent, &agent_exe(), &config, &dir.join("data"), logs)
}

pub(super) async fn start_mirror(fleet: &mut Fleet, extra_config: &str) {
    let dir = fleet.backend_dir.path();
    let logs = TempDir::new_in(dir).unwrap();
    let _ = fleet.backend_command_with_log(extra_config, &logs.path().join("backend.log"), 7);
    let process = ServiceProcess::start(
        Role::Backend,
        &backend_exe(),
        &dir.join("backend.toml"),
        &dir.join("data"),
        logs,
    );
    fleet.wait_for_backend(process).await;
}

pub(super) async fn stop(proc: Proc) {
    let Output::Service(process) = proc.sentinel.output else {
        panic!("expected a Gate 4 SCM service");
    };
    let service = open_service(&process.name, ServiceAccess::STOP);
    service.stop().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = service.query_status().unwrap();
            if status.current_state == ServiceState::Stopped && process.exited() {
                assert_eq!(status.exit_code, ServiceExitCode::Win32(0));
                let mut code = 0;
                unsafe { GetExitCodeProcess(HANDLE(process.process.as_raw_handle()), &mut code) }
                    .unwrap();
                assert_eq!(code, 0, "service process shutdown failed");
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("SCM service did not shut down");
}
