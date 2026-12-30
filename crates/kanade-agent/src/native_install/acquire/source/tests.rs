use super::*;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

// Disposable HTTP adapter only: no URL, operator credential, environment
// proxy or caller-supplied path. HTTP/1.0 requests specify connection-close
// framing so the streaming download endpoint need not supply Content-Length.
struct Loopback(SocketAddr);

impl PackageSource for Loopback {
    async fn open(&self, id: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        if !self.0.ip().is_loopback() {
            return Err(FetchError::Transport);
        }
        let mut s = TcpStream::connect(self.0)
            .await
            .map_err(|_| FetchError::Transport)?;
        let path = id.app_package_key().map_err(|_| FetchError::Identity)?;
        let suffix = match part {
            Part::Metadata => "/metadata",
            Part::Manifest => "/manifest",
            Part::Archive => "",
        };
        s.write_all(format!("GET /api/app-artifacts/{path}{suffix} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n", self.0).as_bytes()).await.map_err(|_| FetchError::Transport)?;
        let mut reader = BufReader::new(s);
        let mut header = Vec::new();
        loop {
            let b = reader.read_u8().await.map_err(|_| FetchError::Transport)?;
            header.push(b);
            if header.ends_with(b"\r\n\r\n") {
                break;
            }
            if header.len() >= RECORD_LIMIT {
                return Err(FetchError::Transport);
            }
        }
        let mut lines = std::str::from_utf8(&header)
            .map_err(|_| FetchError::Transport)?
            .split("\r\n");
        let mut status = lines.next().unwrap_or_default().splitn(3, ' ');
        if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) || status.next() != Some("200") {
            return Err(FetchError::Transport);
        }
        let mut length = None;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').ok_or(FetchError::Transport)?;
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(FetchError::Transport);
            }
            if [
                "content-range",
                "transfer-encoding",
                "location",
                "content-encoding",
            ]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
            {
                return Err(FetchError::Transport);
            }
            if name.eq_ignore_ascii_case("content-length") {
                let v = value.trim();
                if length.is_some() || !v.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(FetchError::Transport);
                }
                length = Some(v.parse::<u64>().map_err(|_| FetchError::Transport)?);
            }
        }
        Ok(Box::new(Framed {
            reader,
            remaining: length,
        }))
    }
}

struct Framed {
    reader: BufReader<TcpStream>,
    remaining: Option<u64>,
}

impl AsyncRead for Framed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.reader).poll_read(cx, buf))?;
        let n = (buf.filled().len() - before) as u64;
        if let Some(left) = &mut self.remaining {
            if n > *left || (n == 0 && *left != 0) {
                return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
            }
            *left -= n;
        }
        Poll::Ready(Ok(()))
    }
}

const PAYLOAD: &[u8] = b"fixture archive content for the bounded acquisition reader";
struct Source {
    calls: Mutex<Vec<Part>>,
    metadata: Vec<u8>,
    manifest: Vec<u8>,
    archive: Vec<u8>,
}

impl PackageSource for Source {
    async fn open(&self, _: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        self.calls.lock().unwrap().push(part);
        Ok(Box::new(io::Cursor::new(match part {
            Part::Metadata => self.metadata.clone(),
            Part::Manifest => self.manifest.clone(),
            Part::Archive => self.archive.clone(),
        })))
    }
}

fn fixture() -> (DeployCliSpec, Source) {
    let key = "cli/1.2.3/linux-x86_64-musl.tar_gz";
    let id = ArtifactIdentity::from_app_package_key(key).unwrap();
    let package_id = "com.kanade.cli".to_string();
    let integrity = ArtifactIntegrity::of(PAYLOAD);
    let claims = ManifestClaims::new(
        id.clone(),
        package_id.clone(),
        "1.0".into(),
        vec![],
        integrity.clone(),
    )
    .unwrap();
    let manifest =
        sign_manifest(claims, &PublisherSigningKey::from_seed([4; 32])).to_canonical_bytes();
    let spec = DeployCliSpec {
        artifact_identity: id,
        package_object_key: key.into(),
        artifact_sha256: integrity.sha256,
        artifact_size_bytes: integrity.size_bytes,
        manifest_sha256: ArtifactSha256::of(&manifest),
        package_id,
        adopt_existing_cli: false,
        adoption_observation_sha256: None,
    };
    let metadata = fixture_metadata(&spec, &manifest);
    (
        spec,
        Source {
            calls: Mutex::new(vec![]),
            metadata,
            manifest,
            archive: PAYLOAD.to_vec(),
        },
    )
}

async fn fetch(
    source: &impl PackageSource,
    spec: &DeployCliSpec,
    path: &Path,
) -> Result<(Vec<u8>, Vec<u8>), FetchError> {
    super::fetch(source, spec, path, Instant::now() + TOTAL).await
}

fn stage() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    tmp
}

#[tokio::test]
async fn mismatches_stop_at_the_first_uncommitted_part() {
    use FetchError::{Digest, Identity, Manifest, Size};
    for (field, expected, opens) in [
        ("key", Identity, 0),
        ("unbounded", Size, 0),
        ("identity", Identity, 1),
        ("legacy", Identity, 1),
        ("null", Identity, 1),
        ("metadata_size", Size, 1),
        ("metadata_digest", Digest, 1),
        ("metadata_manifest", Manifest, 1),
        ("oversized_record", Size, 1),
        ("signer", Manifest, 2),
        ("raw", Manifest, 2),
        ("manifest_limit", Size, 2),
        ("short", Size, 3),
        ("long", Size, 3),
        ("digest", Digest, 3),
    ] {
        let (mut spec, mut s) = fixture();
        let mut metadata: Value = serde_json::from_slice(&s.metadata).unwrap();
        match field {
            "key" => spec.package_object_key.push('/'),
            "unbounded" => spec.artifact_size_bytes = MAX_ARCHIVE_BYTES + 1,
            "identity" => metadata["identity"]["version"] = json!("2.0.0"),
            "legacy" => {
                metadata.as_object_mut().unwrap().remove("signed");
            }
            "null" => metadata["signed"] = Value::Null,
            "metadata_size" => metadata["integrity"]["size_bytes"] = json!(1),
            "metadata_digest" => {
                metadata["integrity"]["sha256"] = json!(ArtifactSha256::of(b"other"))
            }
            "metadata_manifest" => {
                metadata["signed"]["manifest_sha256"] = json!(ArtifactSha256::of(b"other"))
            }
            "oversized_record" => metadata["extra"] = json!("a".repeat(RECORD_LIMIT)),
            "signer" => metadata["signed"]["publisher_key_id"] = json!("substitute"),
            "raw" => {
                s.manifest.pop();
            }
            "manifest_limit" => s.manifest.resize(RECORD_LIMIT + 1, b' '),
            "short" => {
                s.archive.pop();
            }
            "long" => s.archive.push(0),
            "digest" => s.archive[0] ^= 1,
            _ => unreachable!(),
        }
        s.metadata = serde_json::to_vec(&metadata).unwrap();
        let dir = stage();
        assert_eq!(
            fetch(&s, &spec, &dir.path().canonicalize().unwrap()).await,
            Err(expected),
            "{field}"
        );
        assert_eq!(s.calls.lock().unwrap().len(), opens, "{field}");
        #[cfg(unix)]
        assert!(
            dir.path()
                .read_dir()
                .unwrap()
                .all(|entry| entry.unwrap().file_name() == LOCK)
        );
    }
}

struct Slow<'a> {
    inner: &'a Source,
    trickle: bool,
}
impl PackageSource for Slow<'_> {
    async fn open(&self, id: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        if part != Part::Archive {
            return self.inner.open(id, part).await;
        }
        let (mut tx, rx) = tokio::io::duplex(1);
        let trickle = self.trickle;
        tokio::spawn(async move {
            while tx.write_all(b"x").await.is_ok() {
                tokio::time::sleep(if trickle { IDLE / 2 } else { TOTAL }).await;
            }
        });
        Ok(Box::new(rx))
    }
}

#[tokio::test(start_paused = true)]
async fn idle_and_total_deadlines_bound_even_trickling_bodies() {
    for trickle in [false, true] {
        let (mut spec, mut s) = fixture();
        spec.artifact_size_bytes = 1000;
        s.metadata = fixture_metadata(&spec, &s.manifest);
        let dir = stage();
        let start = Instant::now();
        assert_eq!(
            fetch(
                &Slow { inner: &s, trickle },
                &spec,
                &dir.path().canonicalize().unwrap()
            )
            .await,
            Err(FetchError::Timeout)
        );
        let bound = if trickle { TOTAL } else { IDLE };
        assert!((bound..=bound + Duration::from_millis(2)).contains(&start.elapsed()));
    }
}

struct Waiting<'a> {
    inner: &'a Source,
    started: Arc<tokio::sync::Notify>,
}
impl PackageSource for Waiting<'_> {
    async fn open(&self, id: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        if part != Part::Archive {
            return self.inner.open(id, part).await;
        }
        Ok(Box::new(AsyncReadExt::chain(
            &b"partial"[..],
            WaitReader(self.started.clone()),
        )))
    }
}

struct WaitReader(Arc<tokio::sync::Notify>);
impl AsyncRead for WaitReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.notify_one();
        Poll::Pending
    }
}

#[tokio::test]
async fn cancellation_releases_scratch_space_and_exclusivity_for_restart() {
    let (spec, source) = fixture();
    let dir = stage();
    let path = dir.path().canonicalize().unwrap();
    let waiting = Waiting {
        inner: &source,
        started: Arc::default(),
    };
    {
        let mut transfer = Box::pin(fetch(&waiting, &spec, &path));
        tokio::select! { _ = waiting.started.notified() => (), r = &mut transfer => panic!("unexpected completion: {r:?}") }
        #[cfg(unix)]
        assert!(
            path.read_dir()
                .unwrap()
                .all(|entry| entry.unwrap().file_name() == LOCK)
        );
        assert_eq!(fetch(&source, &spec, &path).await, Err(FetchError::Busy));
    }
    assert_eq!(
        fetch(&source, &spec, &path).await.unwrap(),
        (source.manifest, PAYLOAD.to_vec())
    );
}

#[tokio::test]
async fn restart_after_a_downloader_process_is_killed() {
    let (spec, source) = fixture();
    let dir = stage();
    let path = dir.path().canonicalize().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("{module}::stalled_downloader_child"),
        ])
        .env("KANADE_TEST_ACQUIRE_STAGE", &path)
        .env(
            "KANADE_TEST_ACQUIRE_SIGNAL",
            listener.local_addr().unwrap().to_string(),
        )
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(IDLE, async {
        tokio::select! {
            connection = listener.accept() => { connection.unwrap(); }
            status = child.wait() => panic!("downloader exited before staging: {status:?}"),
        }
    })
    .await
    .unwrap();
    assert_eq!(fetch(&source, &spec, &path).await, Err(FetchError::Busy));
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    assert_eq!(
        fetch(&source, &spec, &path).await.unwrap(),
        (source.manifest, PAYLOAD.to_vec())
    );
}

#[tokio::test]
#[ignore = "subprocess fixture for restart_after_a_downloader_process_is_killed"]
async fn stalled_downloader_child() {
    let path = std::env::var_os("KANADE_TEST_ACQUIRE_STAGE").unwrap();
    let signal: SocketAddr = std::env::var("KANADE_TEST_ACQUIRE_SIGNAL")
        .unwrap()
        .parse()
        .unwrap();
    let (spec, source) = fixture();
    let waiting = Waiting {
        inner: &source,
        started: Arc::default(),
    };
    tokio::select! {
        result = fetch(&waiting, &spec, Path::new(&path)) => panic!("unexpected completion: {result:?}"),
        () = async {
            waiting.started.notified().await;
            TcpStream::connect(signal).await.unwrap();
            std::future::pending::<()>().await;
        } => unreachable!(),
    }
}

#[cfg(unix)]
#[test]
fn scratch_is_anonymous_and_private_before_writing() {
    use crate::native_install::fs::{Kind, Owner, fstat_file};
    let dir = stage();
    let (_lock, file) = scratch(&dir.path().canonicalize().unwrap()).unwrap();
    let st = fstat_file(&file).unwrap();
    assert_eq!(st.kind, Kind::Regular);
    assert_eq!(st.uid, Owner::current().uid);
    assert_eq!(st.mode, 0o600);
    assert_eq!(st.nlink, 0);
    assert_eq!(st.size, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn staging_refuses_substituted_locks_and_nonprivate_directories() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = stage();
    let path = dir.path().canonicalize().unwrap();
    let (spec, s) = fixture();
    std::fs::write(path.join("keep"), b"untouched").unwrap();
    symlink("keep", path.join(LOCK)).unwrap();
    assert_eq!(fetch(&s, &spec, &path).await, Err(FetchError::Stage));
    assert!(path.join(LOCK).is_symlink());
    assert_eq!(std::fs::read(path.join("keep")).unwrap(), b"untouched");
    std::fs::remove_file(path.join(LOCK)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fetch(&s, &spec, &path).await, Err(FetchError::Stage));
    assert!(s.calls.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn restart_ignores_empty_entries_left_before_unlink() {
    let dir = stage();
    let path = dir.path().canonicalize().unwrap();
    let (spec, source) = fixture();
    let old = path.join("acquire.partial");
    let interrupted = path.join(uuid::Uuid::new_v4().to_string());
    File::create_new(&old).unwrap();
    File::create_new(&interrupted).unwrap();

    assert_eq!(
        fetch(&source, &spec, &path).await.unwrap(),
        (source.manifest, PAYLOAD.to_vec())
    );
    for leftover in [old, interrupted] {
        assert_eq!(leftover.metadata().unwrap().len(), 0);
    }
}

#[tokio::test]
async fn loopback_http_uses_only_immutable_paths_and_complete_responses() {
    let (spec, src) = fixture();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let http = Loopback(listener.local_addr().unwrap());
    let archive_path = format!("/api/app-artifacts/{}", spec.package_object_key);
    let manifest = src.manifest.clone();
    let server = tokio::spawn(async move {
        for (suffix, body) in [
            ("/metadata", src.metadata),
            ("/manifest", manifest),
            ("", src.archive),
        ] {
            let (sock, _) = listener.accept().await.unwrap();
            let mut conn = BufReader::new(sock);
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("GET {archive_path}{suffix} HTTP/1.0\r\n"));
            loop {
                line.clear();
                assert!(conn.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            let sock = conn.get_mut();
            if suffix.is_empty() {
                sock.write_all(b"HTTP/1.0 200 OK\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            } else {
                sock.write_all(
                    format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
                )
                .await
                .unwrap();
            }
            sock.write_all(&body).await.unwrap();
        }
    });
    let dir = stage();
    assert_eq!(
        fetch(&http, &spec, &dir.path().canonicalize().unwrap())
            .await
            .unwrap(),
        (src.manifest, PAYLOAD.to_vec())
    );
    server.await.unwrap();
}

#[tokio::test]
async fn http_refuses_redirect_partial_encoding_and_ambiguous_framing() {
    let (spec, _) = fixture();
    for header in [
        "302 Moved\r\nLocation: /elsewhere",
        "206 Partial Content",
        "200 OK\r\nContent-Range: bytes 0-1/4",
        "200 OK\r\nTransfer-Encoding: chunked",
        "200 OK\r\nContent-Encoding: gzip",
        "200 OK\r\nContent-Length: 2\r\nContent-Length: 1",
        "200 OK\r\nContent-Length: 1",
        "200 OK\r\nContent-Length: 3",
    ] {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let http = Loopback(listener.local_addr().unwrap());
        let serve = async {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = BufReader::new(&mut sock);
            let mut line = String::new();
            loop {
                line.clear();
                assert!(req.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            sock.write_all(format!("HTTP/1.0 {header}\r\n\r\nab").as_bytes())
                .await
                .unwrap();
        };
        let read = record(
            &http,
            &spec.artifact_identity,
            Part::Metadata,
            Instant::now() + TOTAL,
        );
        let ((), result) = tokio::join!(serve, read);
        assert_eq!(result, Err(FetchError::Transport), "{header}");
    }
}
