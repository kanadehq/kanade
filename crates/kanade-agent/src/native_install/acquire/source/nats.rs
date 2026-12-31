//! `PackageSource` over the dedicated deployment artifact store
//! (`kanade_shared::deployment_artifacts`). The Agent's broker grant is one
//! exact direct GET subject on that stream: nothing here writes, creates a
//! consumer, reads stream state or touches the committed store. What it
//! returns is untrusted transport; `fetch` and the installer verify it.
//!
//! Construct one source per acquisition. The first part read pins the
//! ObjectInfo's nuid; a later part that finds another object under the key
//! (a replacement or removal mid-transfer) fails as a transport error rather
//! than mixing two objects.

use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, ready};

use async_nats::{Client, Message};
use kanade_shared::artifact::ArtifactIdentity;
use kanade_shared::deployment_artifacts::{
    CHUNK_SIZE, DeliveredRecord, ReadError, delivered, read_chunk, read_info,
};
use tokio::io::{AsyncRead, ReadBuf};

use super::{Body, FetchError, PackageSource, Part};

pub(crate) struct NatsSource {
    client: Client,
    pinned: Mutex<Option<Pinned>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pinned {
    key: String,
    nuid: String,
    chunks: usize,
    size: u64,
}

impl NatsSource {
    pub(crate) fn new(client: Client) -> Self {
        Self {
            client,
            pinned: Mutex::new(None),
        }
    }

    fn pin(&self, current: &Pinned) -> Result<(), FetchError> {
        let mut pinned = self.pinned.lock().map_err(|_| FetchError::Transport)?;
        match &*pinned {
            None => *pinned = Some(current.clone()),
            Some(first) if first == current => {}
            Some(_) => return Err(FetchError::Transport),
        }
        Ok(())
    }
}

// The exact public_metadata shape `fetch` expects.
fn public_metadata(record: &DeliveredRecord) -> Result<Vec<u8>, FetchError> {
    serde_json::to_vec(&serde_json::json!({
        "identity": record.identity,
        "integrity": record.integrity,
        "signed": {
            "manifest_sha256": record.signed.manifest_sha256,
            "publisher_key_id": record.signed.publisher_key_id,
        },
    }))
    .map_err(|_| FetchError::Transport)
}

impl PackageSource for NatsSource {
    async fn open(&self, identity: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
        let key = identity
            .app_package_key()
            .map_err(|_| FetchError::Identity)?;
        let info = read_info(&self.client, &key)
            .await
            .map_err(|_| FetchError::Transport)?
            .ok_or(FetchError::Transport)?;
        let record = delivered(&info, &key).map_err(|_| FetchError::Transport)?;
        let current = Pinned {
            key,
            nuid: info.nuid,
            chunks: info.chunks,
            size: record.integrity.size_bytes,
        };
        self.pin(&current)?;
        Ok(match part {
            Part::Metadata => Box::new(io::Cursor::new(public_metadata(&record)?)),
            Part::Manifest => Box::new(io::Cursor::new(record.signed.manifest.into_bytes())),
            Part::Archive => Box::new(Chunks {
                client: self.client.clone(),
                pinned: current,
                next: 1,
                read: 0,
                bytes: 0,
                current: None,
                pending: None,
            }),
        })
    }
}

type Pending = Pin<Box<dyn Future<Output = Result<Option<(u64, Message)>, ReadError>> + Send>>;

/// Reads the pinned object's chunks in stream order, one direct GET each.
/// Dropping it abandons the outstanding request.
struct Chunks {
    client: Client,
    pinned: Pinned,
    next: u64,
    read: usize,
    bytes: u64,
    current: Option<(Message, usize)>,
    pending: Option<Pending>,
}

impl AsyncRead for Chunks {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            if let Some((message, offset)) = &mut this.current {
                let rest = &message.payload[*offset..];
                if !rest.is_empty() {
                    let n = rest.len().min(buf.remaining());
                    buf.put_slice(&rest[..n]);
                    *offset += n;
                    return Poll::Ready(Ok(()));
                }
                this.current = None;
            }
            if this.read == this.pinned.chunks {
                return Poll::Ready(if this.bytes == this.pinned.size {
                    Ok(())
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                });
            }
            let pending = this.pending.get_or_insert_with(|| {
                let (client, nuid, from) =
                    (this.client.clone(), this.pinned.nuid.clone(), this.next);
                Box::pin(async move { read_chunk(&client, &nuid, from).await })
            });
            let result = ready!(pending.as_mut().poll(cx));
            this.pending = None;
            match result {
                // No chunk may exceed the size every chunk is written with.
                Ok(Some((seq, message)))
                    if !message.payload.is_empty() && message.payload.len() <= CHUNK_SIZE =>
                {
                    this.bytes += message.payload.len() as u64;
                    if this.bytes > this.pinned.size {
                        return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
                    }
                    this.next = seq + 1;
                    this.read += 1;
                    this.current = Some((message, 0));
                }
                _ => return Poll::Ready(Err(io::ErrorKind::InvalidData.into())),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A disposable broker with the users configuration the installers
    //! render with the deployment artifact opt-in, and a Backend-side writer
    //! in the layout the Backend publishes.
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use async_nats::jetstream::object_store::{ObjectMetadata, ObjectStore};
    use kanade_shared::deployment_artifacts::{BUCKET, RECORD};

    const TEMPLATE: &str = include_str!("../../../../../../configs/nats-server.users.conf");
    const MARKER: &str = "# DEPLOYMENT_ARTIFACTS: ";
    const FIXTURES: &str = "KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES";

    pub(crate) struct Broker {
        child: Child,
        _dir: tempfile::TempDir,
        url: String,
    }

    impl Drop for Broker {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The installer-rendered enabled configuration when CI supplies it,
    /// otherwise the template with the marked grant uncommented.
    fn users_conf() -> String {
        if let Some(dir) = std::env::var_os(FIXTURES) {
            let path = std::path::Path::new(&dir).join("deployment-enabled.conf");
            return std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        }
        assert!(
            std::env::var_os("CI").is_none(),
            "{FIXTURES} is required in CI"
        );
        assert_eq!(TEMPLATE.matches(MARKER).count(), 1);
        TEMPLATE.replace(MARKER, "")
    }

    impl Broker {
        pub(crate) async fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name).to_string_lossy().replace('\\', "/");
            std::fs::write(dir.path().join("nats-server.users.conf"), users_conf()).unwrap();
            std::fs::write(
                dir.path().join("nats.conf"),
                format!(
                    "host: 127.0.0.1\nport: -1\nports_file_dir: \"{}\"\n\
                     jetstream {{ store_dir: \"{}\", max_file_store: 1GB }}\n\
                     include \"nats-server.users.conf\"\n",
                    path(""),
                    path("js"),
                ),
            )
            .unwrap();
            let log = std::fs::File::create(dir.path().join("nats.log")).unwrap();
            let child = Command::new("nats-server")
                .arg("-c")
                .arg(dir.path().join("nats.conf"))
                .env(
                    "KANADE_NATS_AGENT_PASSWORD_HASH",
                    "\"$2a$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzoOi\"",
                )
                .env(
                    "KANADE_NATS_BACKEND_PASSWORD_HASH",
                    "\"$2a$04$tPooi64/C8SMMIZ9Dr0i9eAduFcR9jOZ/Wl.upFfo4KdDFRqVLIzO\"",
                )
                .env(
                    "KANADE_NATS_BREAKGLASS_PASSWORD_HASH",
                    "\"$2a$04$JM0AX5q9kVFyZDkRC5R9AuazrRXX8UeHwH8o760Ku5LXkn0OyW9eG\"",
                )
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("spawn nats-server (is it in PATH?)");
            let suffix = format!("_{}.ports", child.id());
            let deadline = Instant::now() + Duration::from_secs(10);
            let url = loop {
                let found = std::fs::read_dir(dir.path())
                    .unwrap()
                    .flatten()
                    .find_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if !name.ends_with(&suffix) {
                            return None;
                        }
                        let ports: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
                        ports["nats"][0].as_str().map(str::to_owned)
                    });
                if let Some(url) = found {
                    break url;
                }
                assert!(Instant::now() < deadline, "nats-server did not start");
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            Self {
                child,
                _dir: dir,
                url,
            }
        }

        pub(crate) async fn connect(&self, user: &str) -> async_nats::Client {
            async_nats::ConnectOptions::with_user_and_password(
                user.into(),
                format!("conformance-pw-{user}"),
            )
            .connect(&self.url)
            .await
            .unwrap()
        }

        /// The delivery store as the Backend creates it.
        pub(crate) async fn store(&self) -> ObjectStore {
            let js = async_nats::jetstream::new(self.connect("backend").await);
            js.create_object_store(async_nats::jetstream::object_store::Config {
                bucket: BUCKET.into(),
                max_bytes: 64 * 1024 * 1024,
                storage: async_nats::jetstream::stream::StorageType::File,
                ..Default::default()
            })
            .await
            .unwrap()
        }
    }

    /// The committed record the Backend copies verbatim.
    pub(crate) fn record(
        spec: &kanade_shared::typed_operation::DeployCliSpec,
        manifest: &[u8],
        publisher_key: &str,
    ) -> String {
        serde_json::json!({
            "identity": spec.artifact_identity,
            "integrity": {"sha256": spec.artifact_sha256, "size_bytes": spec.artifact_size_bytes},
            "signed": {
                "manifest": std::str::from_utf8(manifest).unwrap(),
                "manifest_sha256": spec.manifest_sha256,
                "publisher_key_id": kanade_shared::package_manifest::claimed_key_id(manifest).unwrap(),
                "publisher_key": publisher_key,
            }
        })
        .to_string()
    }

    pub(crate) async fn deliver(store: &ObjectStore, key: &str, record: String, archive: &[u8]) {
        let mut meta = ObjectMetadata {
            name: key.into(),
            ..Default::default()
        };
        meta.metadata.insert(RECORD.into(), record);
        store.put(meta, &mut &archive[..]).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Broker, deliver, record};
    use super::*;
    use crate::native_install::acquire::source::{TOTAL, fetch};
    use kanade_shared::artifact::{ArtifactIntegrity, ArtifactSha256};
    use kanade_shared::package_manifest::{ManifestClaims, PublisherSigningKey, sign_manifest};
    use kanade_shared::typed_operation::DeployCliSpec;
    use tokio::time::Instant;

    fn package(len: usize) -> (DeployCliSpec, Vec<u8>, Vec<u8>, String) {
        let key = "cli/1.2.3/linux-x86_64-musl.tar_gz";
        let id = ArtifactIdentity::from_app_package_key(key).unwrap();
        let archive: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let integrity = ArtifactIntegrity::of(&archive);
        let signer = PublisherSigningKey::from_seed([4; 32]);
        let claims = ManifestClaims::new(
            id.clone(),
            "com.kanade.cli".into(),
            "1.0".into(),
            vec![],
            integrity.clone(),
        )
        .unwrap();
        let manifest = sign_manifest(claims, &signer).to_canonical_bytes();
        let spec = DeployCliSpec {
            artifact_identity: id,
            package_object_key: key.into(),
            artifact_sha256: integrity.sha256,
            artifact_size_bytes: integrity.size_bytes,
            manifest_sha256: ArtifactSha256::of(&manifest),
            package_id: "com.kanade.cli".into(),
            adopt_existing_cli: false,
            adoption_observation_sha256: None,
        };
        let key_json = String::from_utf8(signer.trusted_key().to_trust_json()).unwrap();
        (spec, manifest, archive, key_json)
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

    type Replace<'a> = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + 'a>> + 'a>;

    /// Replaces the delivered object after the first part is read.
    struct Replaced<'a> {
        inner: NatsSource,
        replace: Mutex<Option<Replace<'a>>>,
    }

    impl PackageSource for Replaced<'_> {
        async fn open(&self, id: &ArtifactIdentity, part: Part) -> Result<Body, FetchError> {
            if part != Part::Metadata {
                let replace = self.replace.lock().unwrap().take();
                if let Some(replace) = replace {
                    replace().await;
                }
            }
            self.inner.open(id, part).await
        }
    }

    #[tokio::test]
    #[ignore = "requires pinned nats-server in PATH; cargo test -- --ignored"]
    async fn agent_reads_the_delivered_object_through_its_exact_grant() {
        let broker = Broker::start().await;
        let store = broker.store().await;
        let agent = broker.connect("agent").await;
        // Several chunks, the last one partial.
        let (spec, manifest, archive, key) = package(300_000);
        let fetch_with = async |source: &dyn Fn() -> NatsSource| {
            let dir = stage();
            fetch(&source(), &spec, dir.path(), Instant::now() + TOTAL).await
        };
        let source = || NatsSource::new(agent.clone());

        assert_eq!(
            fetch_with(&source).await.unwrap_err(),
            FetchError::Transport,
            "missing"
        );

        let rec = record(&spec, &manifest, &key);
        deliver(&store, &spec.package_object_key, rec.clone(), &archive).await;
        let (got_manifest, got_archive) = fetch_with(&source).await.unwrap();
        assert_eq!(got_manifest, manifest);
        assert_eq!(got_archive, archive);

        // A replacement between parts is never mixed into one transfer.
        let dir = stage();
        let replaced = Replaced {
            inner: source(),
            replace: Mutex::new(Some(Box::new(|| {
                Box::pin(deliver(
                    &store,
                    &spec.package_object_key,
                    rec.clone(),
                    &archive,
                ))
            }))),
        };
        assert_eq!(
            fetch(&replaced, &spec, dir.path(), Instant::now() + TOTAL)
                .await
                .unwrap_err(),
            FetchError::Transport
        );

        // Different bytes under a record that still claims the original
        // digest: the object store digest no longer matches the record.
        let mut tampered = archive.clone();
        tampered[0] ^= 1;
        deliver(&store, &spec.package_object_key, rec.clone(), &tampered).await;
        assert_eq!(
            fetch_with(&source).await.unwrap_err(),
            FetchError::Transport
        );

        // A record for different bytes is caught by `fetch`, not trusted.
        let (other, other_manifest, other_archive, other_key) = package(1000);
        deliver(
            &store,
            &spec.package_object_key,
            record(&other, &other_manifest, &other_key),
            &other_archive,
        )
        .await;
        assert_eq!(fetch_with(&source).await.unwrap_err(), FetchError::Size);

        // Removal after the metadata read.
        deliver(&store, &spec.package_object_key, rec.clone(), &archive).await;
        let dir = stage();
        let removed = Replaced {
            inner: source(),
            replace: Mutex::new(Some(Box::new(|| {
                Box::pin(async {
                    store.delete(&spec.package_object_key).await.unwrap();
                })
            }))),
        };
        assert_eq!(
            fetch(&removed, &spec, dir.path(), Instant::now() + TOTAL)
                .await
                .unwrap_err(),
            FetchError::Transport
        );
    }
}
