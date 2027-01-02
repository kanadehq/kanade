//! Where the Backend's command-signing key rests, and its passphrase-encrypted
//! backup (#1721, docs/deploy-operations.md §2).
//!
//! The key is the only one an organization keeps: losing it strands every
//! agent that requires signed commands, because a new key can no longer be
//! delivered to them by a command they would accept. So the key has three
//! operations beyond signing — generate, export, import — and one piece of
//! state beside it: the fingerprint of the last key that was exported. A
//! rotation changes the key and not the record, which is what makes a rotated
//! key count as not backed up without anyone having to remember to reset it.
//!
//! # Stores
//!
//! * **Windows**: `HKLM\SOFTWARE\kanade\backend`, the key `deploy-backend.ps1`
//!   hardens to SYSTEM + Administrators. Unchanged from #1165.
//! * **Linux**: `/etc/kanade/kanade.env`, the `EnvironmentFile` the
//!   `kanade-backend` unit already loads (mode 0600, owned by the service
//!   account). The backend reads `KANADE_COMMAND_SIGNING_KEY` /
//!   `KANADE_COMMAND_SIGNING_KID` from its environment (`command_publisher`),
//!   so a key written here takes effect on the next service restart and no
//!   reader had to change. Every other line of the file is copied verbatim,
//!   because it also holds the JWT secret and the NATS credentials.
//!
//! The backup record is public (a fingerprint), so on Linux it lives in its
//! own world-readable file beside the secrets rather than inside them.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{Context, Result, anyhow, bail};
use kanade_shared::signing::{self, Signer};
use serde::{Deserialize, Serialize};

pub const ENV_SIGNING_KEY: &str = "KANADE_COMMAND_SIGNING_KEY";
pub const ENV_SIGNING_KID: &str = "KANADE_COMMAND_SIGNING_KID";

/// Registry value holding the fingerprint of the last exported key.
const REG_BACKUP_FINGERPRINT: &str = "CommandSigningBackupFingerprint";
/// The Linux backend's protected environment file, inside [`Store::EnvFile`].
const ENV_FILE: &str = "kanade.env";
/// The Linux backup record, beside [`ENV_FILE`].
const BACKUP_FILE: &str = "command-signing-backup";

/// The command an operator runs to back the key up. Shown by the API and the
/// settings page, so the two cannot drift from what the binary accepts.
pub const EXPORT_COMMAND: &str = "kanade-backend command-key-export --out <file>";

/// Where this host keeps its command-signing key.
#[derive(Debug, Clone)]
pub enum Store {
    Registry,
    /// The directory holding `kanade.env` (`/etc/kanade` in production).
    EnvFile(PathBuf),
}

/// A `(secret, kid)` pair as found in a store; either half may be missing.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stored {
    pub secret: Option<String>,
    pub kid: Option<String>,
}

impl Stored {
    fn signer(&self) -> Option<Signer> {
        Signer::from_secret(self.secret.as_deref()?, self.kid.as_deref()?).ok()
    }
}

impl Store {
    pub fn platform() -> Self {
        if cfg!(windows) {
            Store::Registry
        } else {
            Store::EnvFile(PathBuf::from("/etc/kanade"))
        }
    }

    /// Where the private key lives, for operator-facing messages.
    pub fn describe(&self) -> String {
        match self {
            Store::Registry => format!(
                "HKLM\\{}\\{}",
                signing::REG_BACKEND_SUBKEY,
                signing::REG_SIGNING_KEY
            ),
            Store::EnvFile(dir) => dir.join(ENV_FILE).display().to_string(),
        }
    }

    /// What has to happen before the running backend signs with a key
    /// written here.
    pub fn restart_hint(&self) -> String {
        match self {
            Store::Registry => format!(
                "Restart the backend service to sign with it: Restart-Service {}",
                crate::WINDOWS_SERVICE_NAME
            ),
            // The unit installed by deploy/linux/setup.sh.
            Store::EnvFile(_) => {
                "Restart the backend to sign with it: sudo systemctl restart kanade-backend"
                    .to_string()
            }
        }
    }

    pub fn load(&self) -> Result<Stored> {
        match self {
            Store::Registry => {
                let read = |value| {
                    kanade_shared::secrets::try_read_hklm_value(signing::REG_BACKEND_SUBKEY, value)
                        .map_err(|e| anyhow!(e))
                };
                Ok(Stored {
                    secret: read(signing::REG_SIGNING_KEY)?,
                    kid: read(signing::REG_SIGNING_KID)?,
                })
            }
            Store::EnvFile(dir) => {
                let path = env_file(dir)?;
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                Ok(parse_env(&text))
            }
        }
    }

    /// Fail now if [`Store::save`] / [`Store::record_backup`] could not write
    /// here, without writing anything: an existing registry key opened for
    /// writing, or the env file opened for writing (not truncated).
    pub fn check_writable(&self) -> Result<()> {
        match self {
            Store::Registry => {
                kanade_shared::secrets::check_hklm_writable(signing::REG_BACKEND_SUBKEY)
                    .map_err(|e| anyhow!(e))
            }
            Store::EnvFile(dir) => {
                let path = env_file(dir)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map(drop)
                    .with_context(|| format!("open {} for writing", path.display()))
            }
        }
    }

    /// Replace the pair. Writes are whole: the registry order (key, then
    /// kid) is the one `decide_signing_bootstrap` knows how to recognise
    /// when interrupted; the env file changes in one rename.
    pub fn save(&self, secret: &str, kid: &str) -> Result<()> {
        match self {
            Store::Registry => {
                for (value, data) in [
                    (signing::REG_SIGNING_KEY, secret),
                    (signing::REG_SIGNING_KID, kid),
                ] {
                    kanade_shared::secrets::write_hklm_value(
                        signing::REG_BACKEND_SUBKEY,
                        value,
                        data,
                    )
                    .map_err(|e| anyhow!(e))?;
                }
                Ok(())
            }
            Store::EnvFile(dir) => {
                validate_env_kid(kid)?;
                // A base64 seed; anything else would need quoting and is
                // not something this code ever produces.
                anyhow::ensure!(
                    !secret.is_empty()
                        && secret
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
                    "the signing key is not in the expected encoding"
                );
                let path = env_file(dir)?;
                let original = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                let meta = std::fs::metadata(&path)?;
                let next = replace_env_pair(&original, secret, kid);
                write_atomic(dir, &path, next.as_bytes(), 0o600, Some(&meta))
            }
        }
    }

    /// Fingerprint of the last key exported from this host, if any.
    pub fn backup_fingerprint(&self) -> Option<String> {
        match self {
            Store::Registry => kanade_shared::secrets::read_hklm_value(
                signing::REG_BACKEND_SUBKEY,
                REG_BACKUP_FINGERPRINT,
            ),
            Store::EnvFile(dir) => std::fs::read_to_string(dir.join(BACKUP_FILE)).ok(),
        }
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    }

    pub fn record_backup(&self, fingerprint: &str) -> Result<()> {
        match self {
            Store::Registry => kanade_shared::secrets::write_hklm_value(
                signing::REG_BACKEND_SUBKEY,
                REG_BACKUP_FINGERPRINT,
                fingerprint,
            )
            .map_err(|e| anyhow!(e)),
            Store::EnvFile(dir) => write_atomic(
                dir,
                &dir.join(BACKUP_FILE),
                format!("{fingerprint}\n").as_bytes(),
                0o644,
                None,
            ),
        }
    }
}

/// The env file, refusing anything but a regular file. A missing one means
/// setup.sh never ran here; a symlink would have the rename below replace the
/// link rather than what it points at.
fn env_file(dir: &Path) -> Result<PathBuf> {
    let path = dir.join(ENV_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => Ok(path),
        Ok(_) => bail!(
            "{} is not a regular file (a symlink or a directory) — refusing to write the signing key through it",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "{} does not exist. It is the backend's protected environment file, created by \
             deploy/linux/setup.sh — install the backend first",
            path.display()
        ),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
    }
}

/// The kid is written unquoted into a systemd `EnvironmentFile`, so only
/// characters neither systemd nor a shell treat specially are accepted.
fn validate_env_kid(kid: &str) -> Result<()> {
    anyhow::ensure!(
        !kid.is_empty()
            && kid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)),
        "key id {kid:?} may only contain letters, digits, '.', '_', ':' and '-'"
    );
    Ok(())
}

/// Read the pair the way systemd would: the last assignment wins, and one
/// layer of matching quotes is removed.
fn parse_env(text: &str) -> Stored {
    let mut out = Stored::default();
    for line in text.lines() {
        let line = line.trim();
        let value = |name: &str| {
            line.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
                .map(unquote)
                .filter(|v| !v.is_empty())
        };
        if let Some(v) = value(ENV_SIGNING_KEY) {
            out.secret = Some(v);
        } else if let Some(v) = value(ENV_SIGNING_KID) {
            out.kid = Some(v);
        }
    }
    out
}

fn unquote(raw: &str) -> String {
    let raw = raw.trim();
    for q in ['"', '\''] {
        if raw.len() >= 2 && raw.starts_with(q) && raw.ends_with(q) {
            return raw[1..raw.len() - 1].to_string();
        }
    }
    raw.to_string()
}

/// Every line but the old pair, verbatim and in order, then the new pair.
fn replace_env_pair(original: &str, secret: &str, kid: &str) -> String {
    let mut out = String::with_capacity(original.len() + 128);
    for line in original.lines() {
        let t = line.trim_start();
        let is_pair = [ENV_SIGNING_KEY, ENV_SIGNING_KID]
            .iter()
            .any(|name| t.strip_prefix(name).is_some_and(|r| r.starts_with('=')));
        if !is_pair {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "{ENV_SIGNING_KEY}={secret}\n{ENV_SIGNING_KID}={kid}\n"
    ));
    out
}

/// Write `path` through a same-directory temporary file: created exclusively
/// with `mode`, given the owner of the file it replaces, flushed, renamed,
/// and the directory flushed, so a crash leaves the old file or the new one.
fn write_atomic(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    mode: u32,
    owner_of: Option<&std::fs::Metadata>,
) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("command-key");
    let mut tmp_path = None;
    let mut file = None;
    for attempt in 0..16u32 {
        let candidate = dir.join(format!(".{name}.{}.{attempt}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
        match opts.open(&candidate) {
            Ok(f) => {
                tmp_path = Some(candidate);
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("create {}", candidate.display()));
            }
        }
    }
    let (tmp_path, mut file) = tmp_path
        .zip(file)
        .ok_or_else(|| anyhow!("could not create a temporary file in {}", dir.display()))?;

    let result = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // The umask may have narrowed `mode` at creation.
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            if let Some(meta) = owner_of {
                std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()))
                    .context("keep the file's owner")?;
            }
        }
        #[cfg(not(unix))]
        let _ = (mode, owner_of);
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, path).with_context(|| format!("replace {}", path.display()))?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

// ---------------------------------------------------------------------------
// Backup file
// ---------------------------------------------------------------------------

/// The plaintext inside the age envelope.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    v: u32,
    kid: String,
    secret: String,
}

const PAYLOAD_VERSION: u32 = 1;
/// A backup is a few hundred bytes; anything far larger is not one.
const MAX_BACKUP_BYTES: u64 = 64 * 1024;

/// A key recovered from a backup, already checked to decode.
pub struct Restored {
    pub secret: String,
    pub kid: String,
    pub fingerprint: String,
}

/// Hand-written so the secret cannot reach a log line or a test failure.
impl std::fmt::Debug for Restored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restored")
            .field("kid", &self.kid)
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

/// Encrypt the pair to `passphrase` as an ASCII-armored age file (scrypt).
/// `work_factor` overrides age's calibrated scrypt cost; tests only.
fn seal(
    secret: &str,
    kid: &str,
    passphrase: SecretString,
    work_factor: Option<u8>,
) -> Result<String> {
    let payload = serde_json::to_vec(&Payload {
        v: PAYLOAD_VERSION,
        kid: kid.to_string(),
        secret: secret.to_string(),
    })?;
    let mut recipient = age::scrypt::Recipient::new(passphrase);
    if let Some(log_n) = work_factor {
        recipient.set_work_factor(log_n);
    }
    age::encrypt_and_armor(&recipient, &payload).map_err(|e| anyhow!("encrypt the backup: {e}"))
}

/// Decrypt and validate a backup. The two failure messages deliberately say
/// nothing about the contents.
fn unseal(bytes: &[u8], passphrase: SecretString) -> Result<Restored> {
    let decryptor =
        age::Decryptor::new_buffered(age::armor::ArmoredReader::new(bytes)).map_err(|_| {
            anyhow!("this is not a readable command-key backup (damaged, or not one at all)")
        })?;
    anyhow::ensure!(
        decryptor.is_scrypt(),
        "this file is not passphrase-encrypted, so it is not a command-key backup"
    );
    let identity = age::scrypt::Identity::new(passphrase);
    let mut plaintext = Vec::new();
    decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| e.to_string())
        .and_then(|mut r| r.read_to_end(&mut plaintext).map_err(|e| e.to_string()))
        .map_err(|_| {
            anyhow!("could not decrypt the backup: the passphrase is wrong, or the file is damaged")
        })?;
    let payload: Payload = serde_json::from_slice(&plaintext)
        .map_err(|_| anyhow!("the backup decrypted but does not hold a command-signing key"))?;
    anyhow::ensure!(
        payload.v == PAYLOAD_VERSION,
        "the backup uses format version {}, which this build does not read",
        payload.v
    );
    let signer = Signer::from_secret(&payload.secret, &payload.kid)
        .map_err(|e| anyhow!("the backup holds an unusable key: {e}"))?;
    Ok(Restored {
        fingerprint: signing::fingerprint(&signer.verifying_key()),
        secret: payload.secret,
        kid: payload.kid,
    })
}

/// Export the stored key to `out`, then record its fingerprint as backed up.
///
/// `passphrase` is asked only once the key has been read and `out` is known
/// not to exist, so an export that cannot succeed fails before the prompt.
/// `out` is still created exclusively (never overwritten) at write time. The
/// written file is read back and decrypted before anything is recorded, so
/// "backed up" means a backup that has been shown to restore.
pub fn export(
    store: &Store,
    out: &Path,
    passphrase: impl FnOnce() -> Result<SecretString>,
    work_factor: Option<u8>,
) -> Result<Restored> {
    let stored = store.load()?;
    let (secret, kid) = match signing::pair(stored.secret.as_deref(), stored.kid.as_deref()) {
        Ok(Some(p)) => p,
        Ok(None) => bail!(
            "no command-signing key in {} — create one with `kanade-backend command-key-generate`",
            store.describe()
        ),
        Err(_) => bail!(
            "{} holds only half of a command-signing key (the key and its id disagree) — \
             resolve that before exporting",
            store.describe()
        ),
    };
    let signer = Signer::from_secret(secret, kid)
        .map_err(|e| anyhow!("the stored signing key is unusable: {e}"))?;
    let fingerprint = signing::fingerprint(&signer.verifying_key());
    // A dangling symlink counts as existing: `create_new` would refuse it too.
    match std::fs::symlink_metadata(out) {
        Ok(_) => bail!(
            "{} already exists — refusing to overwrite it",
            out.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bail!("check {}: {e}", out.display()),
    }
    let passphrase = passphrase()?;
    let armored = seal(
        secret,
        kid,
        SecretString::from(passphrase.expose_secret().to_owned()),
        work_factor,
    )?;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(out).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow!(
                "{} already exists — refusing to overwrite it",
                out.display()
            )
        } else {
            anyhow!("create {}: {e}", out.display())
        }
    })?;
    let written = (|| -> Result<()> {
        file.write_all(armored.as_bytes())?;
        file.sync_all()?;
        drop(file);
        let check = unseal(&std::fs::read(out)?, passphrase)
            .context("the written backup did not decrypt")?;
        anyhow::ensure!(
            check.fingerprint == fingerprint && check.kid == kid,
            "the written backup does not hold the stored key"
        );
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(out);
        return Err(e);
    }
    store.record_backup(&fingerprint).with_context(|| {
        format!(
            "the backup at {} is complete, but recording it as backed up failed",
            out.display()
        )
    })?;
    Ok(Restored {
        secret: secret.to_string(),
        kid: kid.to_string(),
        fingerprint,
    })
}

/// What [`import`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The store already held exactly this key and id.
    AlreadyPresent,
    Installed,
    Replaced,
}

/// Restore a backup into `store`. A different key (or a half of one) already
/// there is refused unless `replace`; the same key is left alone.
/// `passphrase` is asked only once the file has been read and the store
/// loaded and found writable, so an import that cannot get that far fails
/// before the prompt. Even an import of the key already there writes (the
/// backup record), so a read-only store is refused in every case.
pub fn import(
    store: &Store,
    file: &Path,
    passphrase: impl FnOnce() -> Result<SecretString>,
    replace: bool,
) -> Result<(Restored, ImportOutcome)> {
    let len = std::fs::metadata(file)
        .with_context(|| format!("read {}", file.display()))?
        .len();
    anyhow::ensure!(
        len <= MAX_BACKUP_BYTES,
        "{} is {len} bytes — too large to be a command-key backup",
        file.display()
    );
    let bytes = std::fs::read(file).with_context(|| format!("read {}", file.display()))?;
    let existing = store.load()?;
    store.check_writable()?;
    let restored = unseal(&bytes, passphrase()?)?;

    let outcome = if existing == Stored::default() {
        ImportOutcome::Installed
    } else if existing
        .signer()
        .is_some_and(|s| signing::fingerprint(&s.verifying_key()) == restored.fingerprint)
        && existing.kid.as_deref() == Some(restored.kid.as_str())
    {
        ImportOutcome::AlreadyPresent
    } else if replace {
        ImportOutcome::Replaced
    } else {
        let what = match existing.signer() {
            Some(s) => format!(
                "a different key ({}:{})",
                s.kid(),
                signing::fingerprint(&s.verifying_key())
            ),
            None => "an incomplete or unreadable key".to_string(),
        };
        bail!(
            "{} already holds {what}; the backup holds {}:{}. Agents that trust the current key \
             would stop accepting commands. Pass --replace to overwrite it deliberately.",
            store.describe(),
            restored.kid,
            restored.fingerprint
        );
    };
    if outcome != ImportOutcome::AlreadyPresent {
        store.save(&restored.secret, &restored.kid)?;
    }
    // The file just restored from is, by construction, a backup of this key.
    store.record_backup(&restored.fingerprint)?;
    Ok((restored, outcome))
}

/// Read the passphrase: a hidden prompt on a terminal (asked twice when
/// `confirm`), otherwise one line of stdin. Never an argument or an
/// environment variable, which end up in shell history and process listings.
pub fn read_passphrase(confirm: bool) -> Result<SecretString> {
    use std::io::IsTerminal;
    let pass = if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("Backup passphrase: ")?;
        if confirm {
            let second = rpassword::prompt_password("Repeat the passphrase: ")?;
            anyhow::ensure!(first == second, "the two passphrases differ");
        }
        first
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_string()
    };
    anyhow::ensure!(!pass.is_empty(), "the passphrase is empty");
    Ok(SecretString::from(pass))
}

// ---------------------------------------------------------------------------
// Backup state of the running key
// ---------------------------------------------------------------------------

/// Whether the key this backend signs with has been exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupState {
    NoKey,
    BackedUp,
    NotBackedUp,
}

pub fn backup_state(running_fingerprint: Option<&str>, recorded: Option<&str>) -> BackupState {
    match running_fingerprint {
        None => BackupState::NoKey,
        Some(fp) if recorded == Some(fp) => BackupState::BackedUp,
        Some(_) => BackupState::NotBackedUp,
    }
}

/// Refuse the transition that makes new agents require signed commands while
/// the key they will trust has no backup. Only switching it **on** is refused:
/// re-saving a setting that is already on (say, right after a rotation) must
/// not block unrelated edits. With no key at all nothing changes here — the
/// installer already warns about that mismatch itself.
pub fn signed_commands_gate(was_on: bool, now_on: bool, state: &BackupState) -> Result<(), String> {
    if !was_on && now_on && *state == BackupState::NotBackedUp {
        return Err(format!(
            "the command-signing key has not been backed up. Agents installed with this setting \
             accept only commands signed by it, and a lost key cannot be replaced on them. Back \
             it up first on the backend host: {EXPORT_COMMAND}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Option<u8> = Some(2);

    fn pass(s: &str) -> impl FnOnce() -> Result<SecretString> + use<> {
        let s = s.to_string();
        move || Ok(SecretString::from(s))
    }

    /// A passphrase source for paths that must fail before asking for one.
    fn never() -> Result<SecretString> {
        panic!("the passphrase was asked for")
    }

    fn env_store(initial: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ENV_FILE), initial).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join(ENV_FILE),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let store = Store::EnvFile(dir.path().to_path_buf());
        (dir, store)
    }

    fn fresh_pair() -> (String, String) {
        let key = signing::generate_keypair().unwrap();
        (
            signing::encode_secret(&key),
            signing::fingerprint(&key.verifying_key()),
        )
    }

    const BASE_ENV: &str =
        "KANADE_NATS_TOKEN=tok\nKANADE_JWT_SECRET=jwt\nKANADE_NATS_PASSWORD=\"p w\"\n";

    #[test]
    fn save_keeps_every_other_line_and_replaces_the_pair() {
        let (dir, store) = env_store(BASE_ENV);
        let (a, _) = fresh_pair();
        let (b, _) = fresh_pair();
        store.save(&a, "backend-1").unwrap();
        store.save(&b, "backend-2").unwrap();
        let text = std::fs::read_to_string(dir.path().join(ENV_FILE)).unwrap();
        assert_eq!(
            text,
            format!("{BASE_ENV}{ENV_SIGNING_KEY}={b}\n{ENV_SIGNING_KID}=backend-2\n")
        );
        assert_eq!(
            store.load().unwrap(),
            Stored {
                secret: Some(b),
                kid: Some("backend-2".into())
            }
        );
        // No temporary files left behind.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(ENV_FILE)]);
    }

    #[test]
    fn load_reads_quoted_values_and_the_last_assignment() {
        let (secret, _) = fresh_pair();
        let text = format!(
            "{ENV_SIGNING_KEY}=old\n{ENV_SIGNING_KEY}=\"{secret}\"\n{ENV_SIGNING_KID}='k-1'\n"
        );
        assert_eq!(
            parse_env(&text),
            Stored {
                secret: Some(secret),
                kid: Some("k-1".into())
            }
        );
    }

    #[test]
    fn save_refuses_a_missing_env_file_and_an_unsafe_kid() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::EnvFile(dir.path().to_path_buf());
        let (secret, _) = fresh_pair();
        let err = store.save(&secret, "k").unwrap_err().to_string();
        assert!(err.contains("setup.sh"), "{err}");
        assert!(!dir.path().join(ENV_FILE).exists());

        let (_dir, store) = env_store(BASE_ENV);
        assert!(store.save(&secret, "bad kid\n").is_err());
        assert!(store.save(&secret, "k\"$x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_a_symlinked_env_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real"), BASE_ENV).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join(ENV_FILE)).unwrap();
        let (secret, _) = fresh_pair();
        let store = Store::EnvFile(dir.path().to_path_buf());
        assert!(store.save(&secret, "k").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("real")).unwrap(),
            BASE_ENV
        );
    }

    #[cfg(unix)]
    #[test]
    fn saved_env_file_is_0600_with_the_original_owner() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (dir, store) = env_store(BASE_ENV);
        let path = dir.path().join(ENV_FILE);
        let before = std::fs::metadata(&path).unwrap();
        // Even a wider file comes back private.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (secret, _) = fresh_pair();
        store.save(&secret, "k").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));

        store.record_backup("fp").unwrap();
        let rec = std::fs::metadata(dir.path().join(BACKUP_FILE)).unwrap();
        assert_eq!(rec.mode() & 0o777, 0o644);
    }

    #[test]
    fn export_then_import_on_a_clean_store_gives_the_same_key() {
        let (_a, source) = env_store(BASE_ENV);
        let (secret, fp) = fresh_pair();
        source.save(&secret, "backend-20270101").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");

        let exported = export(&source, &out, pass("correct horse"), FAST).unwrap();
        assert_eq!(exported.fingerprint, fp);
        assert_eq!(source.backup_fingerprint().as_deref(), Some(fp.as_str()));
        let armored = std::fs::read_to_string(&out).unwrap();
        assert!(armored.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));
        assert!(!armored.contains(&secret));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let (_b, target) = env_store(BASE_ENV);
        let (restored, outcome) = import(&target, &out, pass("correct horse"), false).unwrap();
        assert_eq!(outcome, ImportOutcome::Installed);
        assert_eq!(restored.fingerprint, fp);
        let loaded = target.load().unwrap();
        assert_eq!(
            loaded
                .signer()
                .map(|s| signing::fingerprint(&s.verifying_key())),
            Some(fp.clone())
        );
        assert_eq!(loaded.kid.as_deref(), Some("backend-20270101"));
        assert_eq!(target.backup_fingerprint().as_deref(), Some(fp.as_str()));

        // The same key again is a no-op, with or without --replace.
        let (_, again) = import(&target, &out, pass("correct horse"), false).unwrap();
        assert_eq!(again, ImportOutcome::AlreadyPresent);
    }

    #[test]
    fn export_refuses_to_overwrite_and_needs_a_key() {
        let (_a, store) = env_store(BASE_ENV);
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");
        let err = export(&store, &out, never, FAST).unwrap_err().to_string();
        assert!(err.contains("command-key-generate"), "{err}");
        assert!(!out.exists());

        let (secret, _) = fresh_pair();
        store.save(&secret, "k").unwrap();
        std::fs::write(&out, "precious").unwrap();
        let err = export(&store, &out, never, FAST).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "precious");
        assert_eq!(store.backup_fingerprint(), None);
    }

    #[test]
    fn import_of_a_missing_file_fails_before_the_passphrase() {
        let (_a, store) = env_store(BASE_ENV);
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.age");
        let err = import(&store, &missing, never, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing.age"), "{err}");
        assert_eq!(store.load().unwrap(), Stored::default());
    }

    #[test]
    fn import_into_an_inaccessible_store_fails_before_the_passphrase() {
        let (_a, source) = env_store(BASE_ENV);
        let (secret, _) = fresh_pair();
        source.save(&secret, "k").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");
        export(&source, &out, pass("p"), FAST).unwrap();

        // No env file: setup.sh never ran on this host.
        let empty = tempfile::tempdir().unwrap();
        let target = Store::EnvFile(empty.path().to_path_buf());
        assert!(import(&target, &out, never, false).is_err());

        // An env file that can be read but not written.
        let (_c, target) = env_store(BASE_ENV);
        let path = match &target {
            Store::EnvFile(dir) => dir.join(ENV_FILE),
            Store::Registry => unreachable!(),
        };
        let original = std::fs::metadata(&path).unwrap().permissions();
        let mut perms = original.clone();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
        // A privileged user (root in a container) writes regardless.
        if std::fs::OpenOptions::new().write(true).open(&path).is_err() {
            let err = import(&target, &out, never, false).unwrap_err().to_string();
            assert!(err.contains("for writing"), "{err}");
        }
        // Windows cannot delete the temporary directory around a read-only file.
        std::fs::set_permissions(&path, original).unwrap();
    }

    #[test]
    fn windows_restart_hint_names_the_registered_service() {
        assert!(
            Store::Registry
                .restart_hint()
                .ends_with(&format!("Restart-Service {}", crate::WINDOWS_SERVICE_NAME))
        );
        assert_eq!(crate::WINDOWS_SERVICE_NAME, "KanadeBackend");
    }

    #[test]
    fn wrong_passphrase_and_damaged_file_are_refused_without_writing() {
        let (_a, source) = env_store(BASE_ENV);
        let (secret, _) = fresh_pair();
        source.save(&secret, "k").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");
        export(&source, &out, pass("right"), FAST).unwrap();

        let (_b, target) = env_store(BASE_ENV);
        let err = import(&target, &out, pass("wrong"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("passphrase is wrong"), "{err}");

        // Flip one character inside the armored body.
        let mut text = std::fs::read_to_string(&out).unwrap().into_bytes();
        let body = text.iter().position(|&b| b == b'\n').unwrap() + 20;
        text[body] = if text[body] == b'A' { b'B' } else { b'A' };
        let damaged = out_dir.path().join("damaged.age");
        std::fs::write(&damaged, &text).unwrap();
        assert!(import(&target, &damaged, pass("right"), false).is_err());

        let junk = out_dir.path().join("junk.age");
        std::fs::write(&junk, "not a backup").unwrap();
        let err = import(&target, &junk, pass("right"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a readable"), "{err}");

        assert_eq!(target.load().unwrap(), Stored::default());
        assert_eq!(target.backup_fingerprint(), None);
    }

    #[test]
    fn import_refuses_a_different_existing_key_unless_replace() {
        let (_a, source) = env_store(BASE_ENV);
        let (secret, fp) = fresh_pair();
        source.save(&secret, "k-new").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");
        export(&source, &out, pass("p"), FAST).unwrap();

        let (_b, target) = env_store(BASE_ENV);
        let (other, _) = fresh_pair();
        target.save(&other, "k-old").unwrap();
        let err = import(&target, &out, pass("p"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--replace"), "{err}");
        assert_eq!(
            target.load().unwrap().secret.as_deref(),
            Some(other.as_str())
        );

        // Same key under another id is a different key, too.
        target.save(&secret, "k-other").unwrap();
        assert!(import(&target, &out, pass("p"), false).is_err());

        let (_, outcome) = import(&target, &out, pass("p"), true).unwrap();
        assert_eq!(outcome, ImportOutcome::Replaced);
        let loaded = target.load().unwrap();
        assert_eq!(loaded.secret.as_deref(), Some(secret.as_str()));
        assert_eq!(loaded.kid.as_deref(), Some("k-new"));
        assert_eq!(target.backup_fingerprint().as_deref(), Some(fp.as_str()));
    }

    #[test]
    fn a_rotated_key_counts_as_not_backed_up() {
        let (_a, store) = env_store(BASE_ENV);
        let (secret, fp) = fresh_pair();
        store.save(&secret, "k1").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        export(&store, &out_dir.path().join("k1.age"), pass("p"), FAST).unwrap();
        let recorded = store.backup_fingerprint();
        assert_eq!(
            backup_state(Some(&fp), recorded.as_deref()),
            BackupState::BackedUp
        );

        let (rotated, rotated_fp) = fresh_pair();
        store.save(&rotated, "k2").unwrap();
        let recorded = store.backup_fingerprint();
        assert_eq!(
            backup_state(Some(&rotated_fp), recorded.as_deref()),
            BackupState::NotBackedUp
        );
        assert_eq!(backup_state(None, recorded.as_deref()), BackupState::NoKey);
    }

    #[test]
    fn requiring_signed_commands_needs_a_backed_up_key() {
        let err = signed_commands_gate(false, true, &BackupState::NotBackedUp).unwrap_err();
        assert!(err.contains(EXPORT_COMMAND), "{err}");
        assert!(signed_commands_gate(false, true, &BackupState::BackedUp).is_ok());
        // Already on: saving anything else must keep working after a rotation.
        assert!(signed_commands_gate(true, true, &BackupState::NotBackedUp).is_ok());
        // Turning it off is always allowed; no key is the installer's concern.
        assert!(signed_commands_gate(true, false, &BackupState::NotBackedUp).is_ok());
        assert!(signed_commands_gate(false, true, &BackupState::NoKey).is_ok());
    }
}
