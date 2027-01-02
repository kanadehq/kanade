//! Where the Backend's command-signing key rests, and its passphrase-encrypted
//! backup (#1721, docs/deploy-operations.md §2).
//!
//! The key is the only one an organization keeps: losing it strands every
//! agent that requires signed commands, because a new key can no longer be
//! delivered to them by a command they would accept. So the key has
//! operations beyond signing — generate, export, import, and the two-step
//! rotation — and one piece of state beside it: the fingerprints of the keys
//! in the last export. A rotation changes the keys and not the record, which
//! is what makes a rotated key count as not backed up without anyone having
//! to remember to reset it.
//!
//! # Two slots
//!
//! A store holds the **current** key, the one the Backend signs with, and
//! optionally a **next** key prepared by `command-key-generate --rotate`. The
//! Backend only ever reads the current slot, so preparing a next key changes
//! nothing a restart could pick up. `command-key-activate` moves the next key
//! into the current slot (and with it removes the old private key); that is
//! the only way the signing key changes short of `--rotate --now`.
//!
//! # Stores
//!
//! * **Windows**: `HKLM\SOFTWARE\kanade\backend`, the key `deploy-backend.ps1`
//!   hardens to SYSTEM + Administrators. The current key is the
//!   `CommandSigningKey` / `CommandSigningKid` pair from #1165; the next key is
//!   `CommandSigningNextKey` / `CommandSigningNextKid`. Registry writes are
//!   one value at a time, so activation first writes a journal value
//!   (`CommandSigningActivating`): while it exists and the next key is still
//!   whole, the next key *is* the current one ([`Keys`] resolves it that way,
//!   and so does the Backend at startup). Every interruption point therefore
//!   leaves exactly one usable current key, and running the activation again
//!   finishes it.
//! * **Linux**: `/etc/kanade/kanade.env`, the `EnvironmentFile` the
//!   `kanade-backend` unit already loads (mode 0600, owned by the service
//!   account). The backend reads `KANADE_COMMAND_SIGNING_KEY` /
//!   `KANADE_COMMAND_SIGNING_KID` from its environment (`command_publisher`);
//!   the next key is `KANADE_COMMAND_SIGNING_NEXT_KEY` / `_NEXT_KID`, which
//!   nothing reads at startup. Every change is one rename of the whole file,
//!   so no journal is needed. Every other line of the file is copied verbatim,
//!   because it also holds the JWT secret and the NATS credentials.
//!
//! The backup record is public (fingerprints), so on Linux it lives in its
//! own world-readable file beside the secrets rather than inside them.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{Context, Result, anyhow, bail};
use kanade_shared::signing::{self, Signer};
use serde::{Deserialize, Serialize};

pub const ENV_SIGNING_KEY: &str = "KANADE_COMMAND_SIGNING_KEY";
pub const ENV_SIGNING_KID: &str = "KANADE_COMMAND_SIGNING_KID";
/// The prepared next key in the Linux env file. Not read by the service.
const ENV_NEXT_KEY: &str = "KANADE_COMMAND_SIGNING_NEXT_KEY";
const ENV_NEXT_KID: &str = "KANADE_COMMAND_SIGNING_NEXT_KID";

/// Registry values holding the prepared next key.
const REG_NEXT_KEY: &str = "CommandSigningNextKey";
const REG_NEXT_KID: &str = "CommandSigningNextKid";
/// Registry journal of an activation in progress; holds the next key's kid.
const REG_ACTIVATING: &str = "CommandSigningActivating";
/// Registry value holding the fingerprints of the last exported keys.
const REG_BACKUP_FINGERPRINT: &str = "CommandSigningBackupFingerprint";
/// The Linux backend's protected environment file, inside [`Store::EnvFile`].
const ENV_FILE: &str = "kanade.env";
/// The Linux backup record, beside [`ENV_FILE`].
const BACKUP_FILE: &str = "command-signing-backup";

/// The command an operator runs to back the key up. Shown by the API and the
/// settings page, so the two cannot drift from what the binary accepts.
pub const EXPORT_COMMAND: &str = "kanade-backend command-key-export --out <file>";
pub const ACTIVATE_COMMAND: &str = "kanade-backend command-key-activate";
pub const DISCARD_COMMAND: &str = "kanade-backend command-key-discard";

/// Where this host keeps its command-signing key.
#[derive(Debug, Clone)]
pub enum Store {
    Registry,
    /// The directory holding `kanade.env` (`/etc/kanade` in production).
    EnvFile(PathBuf),
    /// The registry's write sequence over an in-memory map that can be told to
    /// fail, so interruptions are testable on every CI runner.
    #[cfg(test)]
    Memory(std::sync::Arc<test_registry::MemRegistry>),
}

/// A `(secret, kid)` pair as found in a store; either half may be missing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stored {
    pub secret: Option<String>,
    pub kid: Option<String>,
}

impl Stored {
    fn signer(&self) -> Option<Signer> {
        Signer::from_secret(self.secret.as_deref()?, self.kid.as_deref()?).ok()
    }

    pub fn is_empty(&self) -> bool {
        self.secret.is_none() && self.kid.is_none()
    }

    pub fn fingerprint(&self) -> Option<String> {
        self.signer()
            .map(|s| signing::fingerprint(&s.verifying_key()))
    }

    /// `kid:fingerprint`, the form an agent reports in `command_keys`.
    pub fn identity(&self) -> Option<String> {
        self.signer()
            .map(|s| format!("{}:{}", s.kid(), signing::fingerprint(&s.verifying_key())))
    }

    fn holds(&self, copy: &KeyCopy) -> bool {
        self.kid.as_deref() == Some(copy.kid.as_str())
            && self.fingerprint().as_deref() == Some(copy.fingerprint.as_str())
    }
}

/// Both slots of a store, resolved.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Keys {
    /// The key the Backend signs with after its next start.
    pub current: Stored,
    /// The prepared next key, or empty.
    pub next: Stored,
    /// An activation was interrupted; `command-key-activate` finishes it.
    /// `current` already names the key it was activating.
    pub activation_pending: bool,
}

impl Keys {
    fn refuse_pending(&self) -> Result<()> {
        anyhow::ensure!(
            !self.activation_pending,
            "an earlier command-key-activate was interrupted. Finish it first by running it \
             again: {ACTIVATE_COMMAND}"
        );
        Ok(())
    }
}

/// The registry's value operations, one value at a time.
trait Values {
    fn read(&self, name: &str) -> Result<Option<String>>;
    fn write(&self, name: &str, data: &str) -> Result<()>;
    fn delete(&self, name: &str) -> Result<()>;
    fn check_writable(&self) -> Result<()>;
}

struct Hklm;

impl Values for Hklm {
    fn read(&self, name: &str) -> Result<Option<String>> {
        kanade_shared::secrets::try_read_hklm_value(signing::REG_BACKEND_SUBKEY, name)
            .map_err(|e| anyhow!(e))
    }
    fn write(&self, name: &str, data: &str) -> Result<()> {
        kanade_shared::secrets::write_hklm_value(signing::REG_BACKEND_SUBKEY, name, data)
            .map_err(|e| anyhow!(e))
    }
    fn delete(&self, name: &str) -> Result<()> {
        kanade_shared::secrets::delete_hklm_value(signing::REG_BACKEND_SUBKEY, name)
            .map_err(|e| anyhow!(e))
    }
    fn check_writable(&self) -> Result<()> {
        kanade_shared::secrets::check_hklm_writable(signing::REG_BACKEND_SUBKEY)
            .map_err(|e| anyhow!(e))
    }
}

/// One pass over the registry values, before the journal is applied. The
/// next key is read only when `with_next` or when the journal says it is the
/// current one: the signing path must not depend on a staged value it does
/// not use, so a damaged next value cannot stop the current key from signing.
fn read_once(v: &dyn Values, with_next: bool) -> Result<(Stored, Stored, Option<String>)> {
    let journal = v.read(REG_ACTIVATING)?;
    let current = Stored {
        secret: v.read(signing::REG_SIGNING_KEY)?,
        kid: v.read(signing::REG_SIGNING_KID)?,
    };
    let next = if with_next || journal.is_some() {
        Stored {
            secret: v.read(REG_NEXT_KEY)?,
            kid: v.read(REG_NEXT_KID)?,
        }
    } else {
        Stored::default()
    };
    Ok((current, next, journal))
}

/// What the registry holds, read until two consecutive passes agree.
///
/// Registry values are read one at a time, so a single pass overlapping an
/// activation in another process could pair the old secret with the new kid
/// — a signer every agent rejects, whichever keys it holds. A write between
/// the first read of one pass and the last read of the next makes the two
/// passes differ, so agreement means no write fell inside the first pass.
fn read_values(v: &dyn Values, with_next: bool) -> Result<(Stored, Stored, Option<String>)> {
    let mut previous = read_once(v, with_next)?;
    for _ in 0..16 {
        let again = read_once(v, with_next)?;
        if again == previous {
            return Ok(again);
        }
        previous = again;
    }
    bail!("the command-signing registry values kept changing while being read; try again")
}

/// The one rule for reading an interrupted activation: while the journal
/// exists and the next key is still whole — and is the key the journal names
/// — the next key is the current one, because the current values may already
/// be half overwritten with it. Once the next key is partly deleted, the
/// current values were completely written.
fn resolve(current: Stored, next: Stored, journal: Option<String>) -> Keys {
    let current = if journal.is_some() && next.identity() == journal {
        next.clone()
    } else {
        current
    };
    Keys {
        current,
        next,
        activation_pending: journal.is_some(),
    }
}

/// Refuse to promote a next key other than the one the operator confirmed:
/// another administrator may have discarded it and prepared a different one
/// in the meantime.
fn check_expected(next: &Stored, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        anyhow::ensure!(
            next.identity().as_deref() == Some(expected),
            "the next command-signing key changed since it was shown ({expected} was \
             confirmed, the store now holds {}). Nothing was changed; run \
             `{ACTIVATE_COMMAND}` again",
            next.identity()
                .unwrap_or_else(|| "no usable next key".to_string())
        );
    }
    Ok(())
}

/// The ordered writes of an activation. Each step is safe to interrupt and to
/// repeat; see [`resolve`].
fn activate_values(v: &dyn Values, expected: Option<&str>) -> Result<()> {
    let (_, next, journal) = read_values(v, true)?;
    let identity = next.identity();
    match &journal {
        None => {
            check_expected(&next, expected)?;
            anyhow::ensure!(
                identity.is_some(),
                "the next command-signing key is incomplete or unusable"
            );
        }
        // The journal names the key being activated; a whole next key that is
        // a different one was not what this activation started on.
        Some(j) if next.signer().is_some() && identity.as_ref() != Some(j) => bail!(
            "an interrupted activation of {j} finds a different next key ({}). Resolve the \
             registry values by hand; nothing was changed",
            identity.unwrap_or_default()
        ),
        Some(_) => {}
    }
    if next.signer().is_some() {
        if journal.is_none() {
            v.write(REG_ACTIVATING, identity.as_deref().unwrap_or_default())?;
        }
        v.write(
            signing::REG_SIGNING_KEY,
            next.secret.as_deref().unwrap_or_default(),
        )?;
        v.write(
            signing::REG_SIGNING_KID,
            next.kid.as_deref().unwrap_or_default(),
        )?;
    }
    v.delete(REG_NEXT_KEY)?;
    v.delete(REG_NEXT_KID)?;
    v.delete(REG_ACTIVATING)
}

/// Held while a command-key operation reads, decides and writes, so two
/// operators (or an operator and a fresh-install start) cannot interleave:
/// a discard built from a stale read must not undo an activation, and an
/// activation must not promote a key swapped in after it checked. Readers
/// that never write (the signing path, the backup state) do not take it.
#[must_use]
pub struct KeyLock {
    _file: Option<std::fs::File>,
}

/// How long an operation waits for another one to finish.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// The lock beside the env file, and in the backend's data directory on
/// Windows (the registry has no lock of its own).
const LOCK_FILE: &str = ".command-key.lock";

/// What [`Store::activate`] did.
#[derive(Debug, PartialEq, Eq)]
pub struct Activated {
    /// `kid:fingerprint` of the key that is now current.
    pub identity: String,
    /// It finished an activation an earlier run left half done.
    pub resumed: bool,
}

impl Store {
    pub fn platform() -> Self {
        if cfg!(windows) {
            Store::Registry
        } else {
            Store::EnvFile(PathBuf::from("/etc/kanade"))
        }
    }

    /// Take the store's operation lock; see [`KeyLock`].
    pub fn lock(&self) -> Result<KeyLock> {
        let path = match self {
            Store::EnvFile(dir) => dir.join(LOCK_FILE),
            Store::Registry => {
                let dir = kanade_shared::default_paths::data_dir();
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("create {}", dir.display()))?;
                dir.join(LOCK_FILE)
            }
            #[cfg(test)]
            Store::Memory(_) => return Ok(KeyLock { _file: None }),
        };
        match kanade_shared::file_lock::lock_exclusive(&path, LOCK_WAIT) {
            Ok(file) => Ok(KeyLock { _file: Some(file) }),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => bail!(
                "another command-key operation holds {}; try again once it finishes",
                path.display()
            ),
            Err(e) => Err(e).with_context(|| format!("open the lock {}", path.display())),
        }
    }

    fn values(&self) -> Option<&dyn Values> {
        match self {
            Store::Registry => Some(&Hklm),
            Store::EnvFile(_) => None,
            #[cfg(test)]
            Store::Memory(m) => Some(&**m),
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
            #[cfg(test)]
            Store::Memory(_) => "the test registry".to_string(),
        }
    }

    /// How the written key is protected, for operator-facing messages.
    pub fn protection(&self) -> &'static str {
        match self {
            Store::EnvFile(_) => "mode 0600, owned by the service account",
            _ => "SYSTEM + Administrators only, inherited from the existing key's ACL",
        }
    }

    /// What has to happen before the running backend signs with the current
    /// key written here.
    pub fn restart_hint(&self) -> String {
        match self {
            // The unit installed by deploy/linux/setup.sh.
            Store::EnvFile(_) => {
                "Restart the backend to sign with it: sudo systemctl restart kanade-backend"
                    .to_string()
            }
            _ => format!(
                "Restart the backend service to sign with it: Restart-Service {}",
                crate::WINDOWS_SERVICE_NAME
            ),
        }
    }

    pub fn load(&self) -> Result<Keys> {
        match self {
            Store::EnvFile(dir) => {
                let path = env_file(dir)?;
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                parse_env(&text)
            }
            _ => {
                let v = self.values().expect("a registry store");
                let (current, next, activating) = read_values(v, true)?;
                Ok(resolve(current, next, activating))
            }
        }
    }

    /// The key the Backend signs with when it starts: the current slot, as
    /// [`Store::load`] resolves it, without reading a next key it does not
    /// need.
    pub fn load_signing(&self) -> Result<Stored> {
        match self {
            Store::EnvFile(_) => Ok(self.load()?.current),
            _ => {
                let v = self.values().expect("a registry store");
                let (current, next, activating) = read_values(v, false)?;
                Ok(resolve(current, next, activating).current)
            }
        }
    }

    /// Fail now if a write could not happen here, without writing anything:
    /// an existing registry key opened for writing, or the env file opened
    /// for writing (not truncated).
    pub fn check_writable(&self) -> Result<()> {
        match self {
            Store::EnvFile(dir) => {
                let path = env_file(dir)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map(drop)
                    .with_context(|| format!("open {} for writing", path.display()))
            }
            _ => self.values().expect("a registry store").check_writable(),
        }
    }

    /// Rewrite the env file's four key lines in one rename.
    fn rewrite_env(dir: &Path, change: impl FnOnce(&mut Keys) -> Result<()>) -> Result<()> {
        let path = env_file(dir)?;
        let original =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let mut keys = parse_env(&original)?;
        change(&mut keys)?;
        let meta = std::fs::metadata(&path)?;
        let text = render_env(&original, &keys)?;
        write_atomic(dir, &path, text.as_bytes(), 0o600, Some(&meta))
    }

    /// Replace the current pair, leaving a next key alone. The registry order
    /// (key, then kid) is the one `decide_signing_bootstrap` knows how to
    /// recognise when interrupted; the env file changes in one rename.
    pub fn save(&self, secret: &str, kid: &str) -> Result<()> {
        match self {
            Store::EnvFile(dir) => Self::rewrite_env(dir, |k| {
                k.current = pair_of(secret, kid);
                Ok(())
            }),
            _ => {
                let v = self.values().expect("a registry store");
                v.write(signing::REG_SIGNING_KEY, secret)?;
                v.write(signing::REG_SIGNING_KID, kid)
            }
        }
    }

    /// Store a prepared next key beside the current one.
    pub fn save_next(&self, secret: &str, kid: &str) -> Result<()> {
        match self {
            Store::EnvFile(dir) => Self::rewrite_env(dir, |k| {
                k.next = pair_of(secret, kid);
                Ok(())
            }),
            _ => {
                let v = self.values().expect("a registry store");
                v.write(REG_NEXT_KEY, secret)?;
                v.write(REG_NEXT_KID, kid)
            }
        }
    }

    /// Remove the prepared next key (either half of one). The current key is
    /// untouched. Returns what was removed.
    pub fn discard_next(&self) -> Result<Stored> {
        let _lock = self.lock()?;
        let keys = self.load()?;
        keys.refuse_pending()?;
        anyhow::ensure!(
            !keys.next.is_empty(),
            "no next command-signing key is prepared in {}",
            self.describe()
        );
        match self {
            Store::EnvFile(dir) => Self::rewrite_env(dir, |k| {
                k.next = Stored::default();
                Ok(())
            })?,
            _ => {
                let v = self.values().expect("a registry store");
                v.delete(REG_NEXT_KEY)?;
                v.delete(REG_NEXT_KID)?;
            }
        }
        Ok(keys.next)
    }

    /// Make the next key the current one, removing the old private key, or
    /// finish an activation an earlier run was interrupted in. `expected` is
    /// the `kid:fingerprint` the operator confirmed; a different next key is
    /// refused, checked again at the last read before writing.
    pub fn activate(&self, expected: Option<&str>) -> Result<Activated> {
        let _lock = self.lock()?;
        let keys = self.load()?;
        if !keys.activation_pending {
            check_expected(&keys.next, expected)?;
            anyhow::ensure!(
                !keys.next.is_empty(),
                "no next command-signing key is prepared in {}. Prepare one with \
                 `kanade-backend command-key-generate --rotate`",
                self.describe()
            );
            anyhow::ensure!(
                keys.next.signer().is_some(),
                "the next command-signing key in {} is incomplete or unusable. Discard it with \
                 `{DISCARD_COMMAND}` and prepare it again",
                self.describe()
            );
        }
        match self {
            Store::EnvFile(dir) => Self::rewrite_env(dir, |k| {
                check_expected(&k.next, expected)?;
                anyhow::ensure!(
                    k.next.signer().is_some(),
                    "the next command-signing key is incomplete or unusable"
                );
                k.current = std::mem::take(&mut k.next);
                Ok(())
            })?,
            _ => activate_values(self.values().expect("a registry store"), expected)?,
        }
        let after = self.load()?;
        let identity = after
            .current
            .identity()
            .ok_or_else(|| anyhow!("{} holds no usable current key", self.describe()))?;
        Ok(Activated {
            identity,
            resumed: keys.activation_pending,
        })
    }

    /// Install both slots from a backup.
    fn restore(&self, current: &KeyCopy, next: Option<&KeyCopy>) -> Result<()> {
        match self {
            Store::EnvFile(dir) => Self::rewrite_env(dir, |k| {
                k.current = pair_of(&current.secret, &current.kid);
                k.next = next.map_or_else(Stored::default, |n| pair_of(&n.secret, &n.kid));
                Ok(())
            }),
            _ => {
                let v = self.values().expect("a registry store");
                v.write(signing::REG_SIGNING_KEY, &current.secret)?;
                v.write(signing::REG_SIGNING_KID, &current.kid)?;
                match next {
                    Some(n) => {
                        v.write(REG_NEXT_KEY, &n.secret)?;
                        v.write(REG_NEXT_KID, &n.kid)
                    }
                    None => {
                        v.delete(REG_NEXT_KEY)?;
                        v.delete(REG_NEXT_KID)
                    }
                }
            }
        }
    }

    /// Fingerprints of the keys in the last export from this host.
    pub fn backup_fingerprints(&self) -> Vec<String> {
        let raw = match self {
            Store::EnvFile(dir) => std::fs::read_to_string(dir.join(BACKUP_FILE)).ok(),
            _ => self
                .values()
                .expect("a registry store")
                .read(REG_BACKUP_FINGERPRINT)
                .ok()
                .flatten(),
        };
        raw.map(|s| s.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn record_backup(&self, fingerprints: &[&str]) -> Result<()> {
        let joined = fingerprints.join(" ");
        match self {
            Store::EnvFile(dir) => write_atomic(
                dir,
                &dir.join(BACKUP_FILE),
                format!("{joined}\n").as_bytes(),
                0o644,
                None,
            ),
            _ => self
                .values()
                .expect("a registry store")
                .write(REG_BACKUP_FINGERPRINT, &joined),
        }
    }
}

fn pair_of(secret: &str, kid: &str) -> Stored {
    Stored {
        secret: Some(secret.to_string()),
        kid: Some(kid.to_string()),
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

/// A base64 seed; anything else would need quoting and is not something this
/// code ever produces.
fn validate_env_secret(secret: &str) -> Result<()> {
    anyhow::ensure!(
        !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
        "the signing key is not in the expected encoding"
    );
    Ok(())
}

/// A `NAME=value` line as systemd's `EnvironmentFile` reads it: whitespace
/// around the name is ignored, and comment lines assign nothing.
fn env_assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (name, value) = line.split_once('=')?;
    Some((name.trim(), value))
}

/// Read both pairs the way systemd would: the last assignment wins (an empty
/// one included, which the backend treats as unset), and one layer of
/// matching quotes is removed.
///
/// A line continued with a trailing backslash is refused outright: systemd
/// joins it with the next line, so a key written across two lines, or a key
/// line swallowed by the line before it, would be read differently here than
/// by the service, and a rewrite built on that reading could replace the key
/// the service signs with.
fn parse_env(text: &str) -> Result<Keys> {
    if let Some(n) = text.lines().position(|l| {
        let t = l.trim();
        !t.starts_with('#') && !t.starts_with(';') && t.ends_with('\\')
    }) {
        bail!(
            "line {} of {ENV_FILE} is continued with a trailing backslash; the command-key \
             commands do not rewrite such a file. Put each assignment on one line first",
            n + 1
        );
    }
    let mut out = Keys::default();
    for (name, raw) in text.lines().filter_map(env_assignment) {
        let slot = match name {
            ENV_SIGNING_KEY => &mut out.current.secret,
            ENV_SIGNING_KID => &mut out.current.kid,
            ENV_NEXT_KEY => &mut out.next.secret,
            ENV_NEXT_KID => &mut out.next.kid,
            _ => continue,
        };
        *slot = Some(unquote(raw)).filter(|v| !v.is_empty());
    }
    Ok(out)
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

/// Every line but the key lines, verbatim and in order, then the current
/// pair and the next pair, each only when present.
fn render_env(original: &str, keys: &Keys) -> Result<String> {
    let mut out = String::with_capacity(original.len() + 256);
    for line in original.lines() {
        let is_key_line = env_assignment(line).is_some_and(|(name, _)| {
            [ENV_SIGNING_KEY, ENV_SIGNING_KID, ENV_NEXT_KEY, ENV_NEXT_KID].contains(&name)
        });
        if !is_key_line {
            out.push_str(line);
            out.push('\n');
        }
    }
    for (slot, key_name, kid_name) in [
        (&keys.current, ENV_SIGNING_KEY, ENV_SIGNING_KID),
        (&keys.next, ENV_NEXT_KEY, ENV_NEXT_KID),
    ] {
        if let Some(secret) = &slot.secret {
            validate_env_secret(secret)?;
            out.push_str(&format!("{key_name}={secret}\n"));
        }
        if let Some(kid) = &slot.kid {
            validate_env_kid(kid)?;
            out.push_str(&format!("{kid_name}={kid}\n"));
        }
    }
    Ok(out)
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

/// The plaintext inside the age envelope. Version 1 holds the current key
/// only; version 2 adds the prepared next key. A backup without a next key is
/// still written as version 1, so builds that predate the next key keep
/// reading it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    v: u32,
    kid: String,
    secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next: Option<PayloadKey>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadKey {
    kid: String,
    secret: String,
}

const PAYLOAD_CURRENT_ONLY: u32 = 1;
const PAYLOAD_WITH_NEXT: u32 = 2;
/// A backup is a few hundred bytes; anything far larger is not one.
const MAX_BACKUP_BYTES: u64 = 64 * 1024;

/// One key, already checked to decode.
pub struct KeyCopy {
    pub secret: String,
    pub kid: String,
    pub fingerprint: String,
}

impl KeyCopy {
    fn new(secret: &str, kid: &str) -> Result<Self> {
        let signer = Signer::from_secret(secret, kid).map_err(|e| anyhow!(e))?;
        Ok(KeyCopy {
            secret: secret.to_string(),
            kid: kid.to_string(),
            fingerprint: signing::fingerprint(&signer.verifying_key()),
        })
    }

    pub fn identity(&self) -> String {
        format!("{}:{}", self.kid, self.fingerprint)
    }
}

/// Hand-written so the secret cannot reach a log line or a test failure.
impl std::fmt::Debug for KeyCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyCopy")
            .field("kid", &self.kid)
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

/// The keys in a backup: the current one, and the next one when it was
/// prepared at export time.
#[derive(Debug)]
pub struct Restored {
    pub current: KeyCopy,
    pub next: Option<KeyCopy>,
}

impl Restored {
    fn fingerprints(&self) -> Vec<&str> {
        std::iter::once(self.current.fingerprint.as_str())
            .chain(self.next.as_ref().map(|n| n.fingerprint.as_str()))
            .collect()
    }
}

/// Encrypt the keys to `passphrase` as an ASCII-armored age file (scrypt).
/// `work_factor` overrides age's calibrated scrypt cost; tests only.
fn seal(keys: &Restored, passphrase: SecretString, work_factor: Option<u8>) -> Result<String> {
    let payload = serde_json::to_vec(&Payload {
        v: if keys.next.is_some() {
            PAYLOAD_WITH_NEXT
        } else {
            PAYLOAD_CURRENT_ONLY
        },
        kid: keys.current.kid.clone(),
        secret: keys.current.secret.clone(),
        next: keys.next.as_ref().map(|n| PayloadKey {
            kid: n.kid.clone(),
            secret: n.secret.clone(),
        }),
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
    match (payload.v, payload.next.is_some()) {
        (PAYLOAD_CURRENT_ONLY, false) | (PAYLOAD_WITH_NEXT, true) => {}
        (PAYLOAD_CURRENT_ONLY | PAYLOAD_WITH_NEXT, _) => {
            bail!("the backup's contents do not match its format version")
        }
        (v, _) => bail!("the backup uses format version {v}, which this build does not read"),
    }
    let current = KeyCopy::new(&payload.secret, &payload.kid)
        .map_err(|e| anyhow!("the backup holds an unusable key: {e}"))?;
    let next = payload
        .next
        .map(|n| KeyCopy::new(&n.secret, &n.kid))
        .transpose()
        .map_err(|e| anyhow!("the backup holds an unusable next key: {e}"))?;
    Ok(Restored { current, next })
}

/// Export the stored keys (the current one and a prepared next one) to `out`,
/// then record their fingerprints as backed up.
///
/// `passphrase` is asked only once the keys have been read and `out` is known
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
    let _lock = store.lock()?;
    let stored = store.load()?;
    stored.refuse_pending()?;
    let current = match signing::pair(
        stored.current.secret.as_deref(),
        stored.current.kid.as_deref(),
    ) {
        Ok(Some((secret, kid))) => KeyCopy::new(secret, kid)
            .map_err(|e| anyhow!("the stored signing key is unusable: {e}"))?,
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
    let next = match signing::pair(stored.next.secret.as_deref(), stored.next.kid.as_deref()) {
        Ok(Some((secret, kid))) => Some(
            KeyCopy::new(secret, kid)
                .map_err(|e| anyhow!("the stored next signing key is unusable: {e}"))?,
        ),
        Ok(None) => None,
        Err(_) => bail!(
            "{} holds only half of a next command-signing key — discard it with \
             `{DISCARD_COMMAND}` before exporting",
            store.describe()
        ),
    };
    let keys = Restored { current, next };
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
        &keys,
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
        let same = |a: &KeyCopy, b: &KeyCopy| a.kid == b.kid && a.fingerprint == b.fingerprint;
        anyhow::ensure!(
            same(&check.current, &keys.current)
                && match (&check.next, &keys.next) {
                    (Some(a), Some(b)) => same(a, b),
                    (None, None) => true,
                    _ => false,
                },
            "the written backup does not hold the stored keys"
        );
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(out);
        return Err(e);
    }
    store.record_backup(&keys.fingerprints()).with_context(|| {
        format!(
            "the backup at {} is complete, but recording it as backed up failed",
            out.display()
        )
    })?;
    Ok(keys)
}

/// What [`import`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The store already held exactly these keys and ids.
    AlreadyPresent,
    Installed,
    Replaced,
}

/// Restore a backup into `store`: its current key, and its next key when it
/// has one (a store's next key is removed when the backup has none). Keys
/// that differ from the ones already there (or a half of one) are refused
/// unless `replace`; the same keys are left alone. `passphrase` is asked only
/// once the file has been read and the store loaded and found writable, so an
/// import that cannot get that far fails before the prompt. Even an import of
/// the keys already there writes (the backup record), so a read-only store is
/// refused in every case.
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
    let _lock = store.lock()?;
    let existing = store.load()?;
    existing.refuse_pending()?;
    store.check_writable()?;
    let restored = unseal(&bytes, passphrase()?)?;

    let same = existing.current.holds(&restored.current)
        && match &restored.next {
            Some(n) => existing.next.holds(n),
            None => existing.next.is_empty(),
        };
    let outcome = if existing.current.is_empty() && existing.next.is_empty() {
        ImportOutcome::Installed
    } else if same {
        ImportOutcome::AlreadyPresent
    } else if replace {
        ImportOutcome::Replaced
    } else {
        let describe = |s: &Stored| match s.identity() {
            Some(id) => id,
            None if s.is_empty() => "none".to_string(),
            None => "incomplete or unreadable".to_string(),
        };
        let backup_next = restored
            .next
            .as_ref()
            .map_or_else(|| "none".to_string(), KeyCopy::identity);
        bail!(
            "{} already holds different keys (current {}, next {}); the backup holds current \
             {}, next {backup_next}. Agents that trust the current key would stop accepting \
             commands. Pass --replace to overwrite it deliberately.",
            store.describe(),
            describe(&existing.current),
            describe(&existing.next),
            restored.current.identity(),
        );
    };
    if outcome != ImportOutcome::AlreadyPresent {
        store.restore(&restored.current, restored.next.as_ref())?;
    }
    // The file just restored from is, by construction, a backup of these keys.
    store.record_backup(&restored.fingerprints())?;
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
// Fleet coverage of the next key
// ---------------------------------------------------------------------------

/// How many PCs report holding a key, from the `agents.command_keys` column.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// The reported ring lists `kid:fingerprint` exactly.
    pub holding: u64,
    /// The ring was reported and lacks it: another key under that kid, an
    /// empty ring, or a value that does not decode.
    pub lacking: u64,
    /// The PC has never reported its ring (`NULL`).
    pub unreported: u64,
}

impl Coverage {
    pub fn not_holding(&self) -> u64 {
        self.lacking + self.unreported
    }
}

/// Count `rows` (each one PC's `command_keys` value) against `identity`.
pub fn coverage<'a>(rows: impl IntoIterator<Item = Option<&'a str>>, identity: &str) -> Coverage {
    let mut out = Coverage::default();
    for row in rows {
        match row {
            None => out.unreported += 1,
            Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
                Ok(ring) if ring.iter().any(|k| k == identity) => out.holding += 1,
                _ => out.lacking += 1,
            },
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Backup state of the running key
// ---------------------------------------------------------------------------

/// Whether the key this backend signs with (and a prepared next key) has
/// been exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupState {
    NoKey,
    BackedUp,
    NotBackedUp,
}

/// Every key that is or will be signed with has to be in the last export:
/// the running one, the stored current one (which differs from it after an
/// activation until the restart) and a prepared next one. A backup lacking
/// either of the last two cannot restore the backend the next start brings up.
pub fn backup_state(
    running_fingerprint: Option<&str>,
    stored_fingerprint: Option<&str>,
    next_fingerprint: Option<&str>,
    recorded: &[String],
) -> BackupState {
    let recorded_has = |fp: &str| recorded.iter().any(|r| r == fp);
    match running_fingerprint {
        None => BackupState::NoKey,
        Some(fp)
            if recorded_has(fp)
                && stored_fingerprint.is_none_or(recorded_has)
                && next_fingerprint.is_none_or(recorded_has) =>
        {
            BackupState::BackedUp
        }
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
pub(crate) mod test_registry {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use anyhow::{Result, bail};

    type Hook = Box<dyn FnOnce(&mut BTreeMap<String, String>) + Send>;

    /// An in-memory registry key. `fail_after(n)` lets `n` more writes or
    /// deletes succeed and fails every one after, modelling a process killed
    /// mid-sequence. `after_reads(n, f)` applies `f` once `n` more reads have
    /// happened, modelling another process writing in between. `poison`
    /// makes reading a value fail, like a value of the wrong type.
    #[derive(Default)]
    pub struct MemRegistry {
        values: Mutex<BTreeMap<String, String>>,
        budget: Mutex<Option<usize>>,
        hook: Mutex<Option<(usize, Hook)>>,
        poisoned: Mutex<Vec<String>>,
    }

    impl std::fmt::Debug for MemRegistry {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MemRegistry").finish_non_exhaustive()
        }
    }

    impl MemRegistry {
        pub fn after_reads(
            &self,
            n: usize,
            f: impl FnOnce(&mut BTreeMap<String, String>) + Send + 'static,
        ) {
            *self.hook.lock().unwrap() = Some((n, Box::new(f)));
        }

        pub fn poison(&self, name: &str) {
            self.poisoned.lock().unwrap().push(name.to_string());
        }
        pub fn fail_after(&self, n: usize) {
            *self.budget.lock().unwrap() = Some(n);
        }

        pub fn heal(&self) {
            *self.budget.lock().unwrap() = None;
        }

        fn spend(&self) -> Result<()> {
            let mut budget = self.budget.lock().unwrap();
            match budget.as_mut() {
                Some(0) => bail!("injected registry failure"),
                Some(n) => *n -= 1,
                None => {}
            }
            Ok(())
        }
    }

    impl super::Values for MemRegistry {
        fn read(&self, name: &str) -> Result<Option<String>> {
            {
                let mut hook = self.hook.lock().unwrap();
                match hook.as_mut() {
                    Some((0, _)) => {
                        let (_, f) = hook.take().unwrap();
                        f(&mut self.values.lock().unwrap());
                    }
                    Some((n, _)) => *n -= 1,
                    None => {}
                }
            }
            if self.poisoned.lock().unwrap().iter().any(|p| p == name) {
                bail!("injected read failure for {name}");
            }
            Ok(self
                .values
                .lock()
                .unwrap()
                .get(name)
                .filter(|v| !v.is_empty())
                .cloned())
        }
        fn write(&self, name: &str, data: &str) -> Result<()> {
            self.spend()?;
            self.values
                .lock()
                .unwrap()
                .insert(name.to_string(), data.to_string());
            Ok(())
        }
        fn delete(&self, name: &str) -> Result<()> {
            self.spend()?;
            self.values.lock().unwrap().remove(name);
            Ok(())
        }
        fn check_writable(&self) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_registry::MemRegistry;
    use super::*;
    use std::sync::Arc;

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

    fn mem_store() -> (Arc<MemRegistry>, Store) {
        let reg = Arc::new(MemRegistry::default());
        (reg.clone(), Store::Memory(reg))
    }

    /// Both stores, for the properties that must hold on Windows and Linux
    /// alike. The temporary directory lives as long as the store is used.
    fn both_stores() -> Vec<(Option<tempfile::TempDir>, Store)> {
        let (dir, env) = env_store(BASE_ENV);
        let (_, mem) = mem_store();
        vec![(Some(dir), env), (None, mem)]
    }

    fn fresh_pair() -> (String, String) {
        let key = signing::generate_keypair().unwrap();
        (
            signing::encode_secret(&key),
            signing::fingerprint(&key.verifying_key()),
        )
    }

    fn current_fp(store: &Store) -> Option<String> {
        store.load().unwrap().current.fingerprint()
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
        assert_eq!(store.load().unwrap().current, pair_of(&b, "backend-2"));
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
        assert_eq!(parse_env(&text).unwrap().current, pair_of(&secret, "k-1"));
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
        assert!(store.save_next(&secret, "bad kid\n").is_err());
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

        store.record_backup(&["fp"]).unwrap();
        let rec = std::fs::metadata(dir.path().join(BACKUP_FILE)).unwrap();
        assert_eq!(rec.mode() & 0o777, 0o644);
    }

    #[test]
    fn the_next_key_is_invisible_to_what_the_service_reads() {
        // systemd hands the unit the file's assignments; the backend reads only
        // the current pair from them. A next key must not be able to shadow it.
        let (dir, store) = env_store(BASE_ENV);
        let (old, _) = fresh_pair();
        let (new, _) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        store.save_next(&new, "k-new").unwrap();
        let text = std::fs::read_to_string(dir.path().join(ENV_FILE)).unwrap();
        let service_env: Vec<(&str, &str)> =
            text.lines().filter_map(|l| l.split_once('=')).collect();
        let value = |name: &str| {
            service_env
                .iter()
                .rev()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| *v)
        };
        assert_eq!(value(ENV_SIGNING_KEY), Some(old.as_str()));
        assert_eq!(value(ENV_SIGNING_KID), Some("k-old"));
        assert!(text.starts_with(BASE_ENV), "{text}");
    }

    #[test]
    fn restarting_after_rotate_still_signs_with_the_old_key() {
        for (_dir, store) in both_stores() {
            let (old, old_fp) = fresh_pair();
            let (new, new_fp) = fresh_pair();
            store.save(&old, "k-old").unwrap();
            store.save_next(&new, "k-new").unwrap();
            // Every start reads the store afresh; each must find the old key.
            for _ in 0..3 {
                let keys = store.load().unwrap();
                assert_eq!(keys.current.fingerprint(), Some(old_fp.clone()));
                assert_eq!(keys.current.kid.as_deref(), Some("k-old"));
                assert_eq!(keys.next.fingerprint(), Some(new_fp.clone()));
                assert!(!keys.activation_pending);
            }
        }
    }

    #[test]
    fn activate_switches_and_removes_the_old_private_key() {
        for (dir, store) in both_stores() {
            let (old, _) = fresh_pair();
            let (new, new_fp) = fresh_pair();
            store.save(&old, "k-old").unwrap();
            store.save_next(&new, "k-new").unwrap();
            let done = store.activate(None).unwrap();
            assert_eq!(done.identity, format!("k-new:{new_fp}"));
            assert!(!done.resumed);
            assert_eq!(
                store.load().unwrap(),
                Keys {
                    current: pair_of(&new, "k-new"),
                    next: Stored::default(),
                    activation_pending: false,
                }
            );
            if let Some(dir) = &dir {
                let text = std::fs::read_to_string(dir.path().join(ENV_FILE)).unwrap();
                assert!(!text.contains(&old), "the old private key is still on disk");
            }
            // Nothing left to activate.
            let err = store.activate(None).unwrap_err().to_string();
            assert!(err.contains("--rotate"), "{err}");
        }
    }

    #[test]
    fn an_interrupted_activation_always_leaves_one_usable_current_key() {
        let (old, old_fp) = fresh_pair();
        let (new, new_fp) = fresh_pair();
        // Writes of a full activation: journal, key, kid, two deletes, journal.
        for allowed in 0..6 {
            let (reg, store) = mem_store();
            store.save(&old, "k-old").unwrap();
            store.save_next(&new, "k-new").unwrap();
            reg.fail_after(allowed);
            assert!(store.activate(None).is_err(), "step {allowed} did not fail");

            let keys = store.load().unwrap();
            let fp = keys.current.fingerprint().expect("a usable current key");
            let kid = keys.current.kid.clone().unwrap();
            // Old and whole, or new and whole; never a mix.
            assert!(
                (fp == old_fp && kid == "k-old") || (fp == new_fp && kid == "k-new"),
                "step {allowed}: {kid}:{fp}"
            );
            // Once the journal exists the switch has happened, for good.
            if allowed > 0 {
                assert_eq!(fp, new_fp, "step {allowed}");
                assert!(keys.activation_pending, "step {allowed}");
                assert!(
                    store.discard_next().is_err(),
                    "step {allowed}: discard ran mid-activation"
                );
            }

            reg.heal();
            let done = store.activate(None).unwrap();
            assert_eq!(done.identity, format!("k-new:{new_fp}"));
            assert_eq!(done.resumed, allowed > 0);
            assert_eq!(
                store.load().unwrap(),
                Keys {
                    current: pair_of(&new, "k-new"),
                    next: Stored::default(),
                    activation_pending: false,
                }
            );
        }
    }

    #[test]
    fn a_next_key_can_be_discarded_and_only_it() {
        for (_dir, store) in both_stores() {
            let (old, old_fp) = fresh_pair();
            let (new, _) = fresh_pair();
            store.save(&old, "k-old").unwrap();
            store.save_next(&new, "k-new").unwrap();
            let gone = store.discard_next().unwrap();
            assert_eq!(gone.kid.as_deref(), Some("k-new"));
            let keys = store.load().unwrap();
            assert_eq!(keys.current.fingerprint(), Some(old_fp));
            assert!(keys.next.is_empty());
            let err = store.discard_next().unwrap_err().to_string();
            assert!(err.contains("no next"), "{err}");
        }
    }

    #[test]
    fn half_a_next_key_is_discardable_but_not_activatable() {
        let (reg, store) = mem_store();
        let (old, _) = fresh_pair();
        let (new, _) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        reg.fail_after(1);
        assert!(store.save_next(&new, "k-new").is_err());
        reg.heal();
        let err = store.activate(None).unwrap_err().to_string();
        assert!(err.contains(DISCARD_COMMAND), "{err}");
        store.discard_next().unwrap();
        assert!(store.load().unwrap().next.is_empty());
    }

    fn export_to(store: &Store, name: &str) -> (tempfile::TempDir, PathBuf) {
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join(name);
        export(store, &out, pass("correct horse"), FAST).unwrap();
        (out_dir, out)
    }

    #[test]
    fn export_then_import_on_a_clean_store_gives_the_same_key() {
        let (_a, source) = env_store(BASE_ENV);
        let (secret, fp) = fresh_pair();
        source.save(&secret, "backend-20270101").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let out = out_dir.path().join("key.age");

        let exported = export(&source, &out, pass("correct horse"), FAST).unwrap();
        assert_eq!(exported.current.fingerprint, fp);
        assert!(exported.next.is_none());
        assert_eq!(source.backup_fingerprints(), vec![fp.clone()]);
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
        assert_eq!(restored.current.fingerprint, fp);
        let loaded = target.load().unwrap();
        assert_eq!(loaded.current.fingerprint(), Some(fp.clone()));
        assert_eq!(loaded.current.kid.as_deref(), Some("backend-20270101"));
        assert!(loaded.next.is_empty());
        assert_eq!(target.backup_fingerprints(), vec![fp.clone()]);

        // The same key again is a no-op, with or without --replace.
        let (_, again) = import(&target, &out, pass("correct horse"), false).unwrap();
        assert_eq!(again, ImportOutcome::AlreadyPresent);
    }

    #[test]
    fn a_backup_without_a_next_key_keeps_the_format_older_builds_read() {
        let keys = Restored {
            current: KeyCopy::new(&fresh_pair().0, "k").unwrap(),
            next: None,
        };
        let armored = seal(&keys, SecretString::from("p".to_string()), FAST).unwrap();
        let decryptor =
            age::Decryptor::new_buffered(age::armor::ArmoredReader::new(armored.as_bytes()))
                .unwrap();
        let identity = age::scrypt::Identity::new(SecretString::from("p".to_string()));
        let mut plain = Vec::new();
        decryptor
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .unwrap()
            .read_to_end(&mut plain)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&plain).unwrap();
        // Exactly the v1 shape: an older build's deny_unknown_fields reads it.
        assert_eq!(json["v"], 1);
        assert_eq!(json.as_object().unwrap().len(), 3);
    }

    #[test]
    fn a_backup_taken_before_activation_restores_a_working_backend_after_it() {
        for (_dir, source) in both_stores() {
            let (old, old_fp) = fresh_pair();
            let (new, new_fp) = fresh_pair();
            source.save(&old, "k-old").unwrap();
            source.save_next(&new, "k-new").unwrap();
            let (_o, out) = export_to(&source, "both.age");
            let mut recorded = source.backup_fingerprints();
            recorded.sort();
            let mut want = vec![old_fp.clone(), new_fp.clone()];
            want.sort();
            assert_eq!(recorded, want);
            source.activate(None).unwrap();

            // Restored onto a fresh host, in both stores: the old key signs
            // until the activation is repeated, then the new one.
            for (_t, target) in both_stores() {
                let (restored, outcome) =
                    import(&target, &out, pass("correct horse"), false).unwrap();
                assert_eq!(outcome, ImportOutcome::Installed);
                assert_eq!(
                    restored.next.as_ref().map(|n| n.fingerprint.clone()),
                    Some(new_fp.clone())
                );
                assert_eq!(current_fp(&target), Some(old_fp.clone()));
                target.activate(None).unwrap();
                assert_eq!(current_fp(&target), Some(new_fp.clone()));
                assert_eq!(target.load().unwrap().current.kid.as_deref(), Some("k-new"));
            }

            // Onto the source itself, which has moved on: refused, because it
            // would put the old key back in the current slot.
            let err = import(&source, &out, pass("correct horse"), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("--replace"), "{err}");
            assert_eq!(current_fp(&source), Some(new_fp.clone()));
        }
    }

    #[test]
    fn import_without_a_next_key_removes_a_stale_one_when_replacing() {
        for (_dir, store) in both_stores() {
            let (a, a_fp) = fresh_pair();
            store.save(&a, "k-a").unwrap();
            let (_o, out) = export_to(&store, "a.age");
            let (b, _) = fresh_pair();
            store.save_next(&b, "k-b").unwrap();
            // Same current key, but the store also holds a next key the
            // backup does not: not the same state.
            assert!(import(&store, &out, pass("correct horse"), false).is_err());
            let (_, outcome) = import(&store, &out, pass("correct horse"), true).unwrap();
            assert_eq!(outcome, ImportOutcome::Replaced);
            let keys = store.load().unwrap();
            assert_eq!(keys.current.fingerprint(), Some(a_fp));
            assert!(keys.next.is_empty());
        }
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
        assert!(store.backup_fingerprints().is_empty());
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
        assert_eq!(store.load().unwrap(), Keys::default());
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
            _ => unreachable!(),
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

        assert_eq!(target.load().unwrap(), Keys::default());
        assert!(target.backup_fingerprints().is_empty());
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
            target.load().unwrap().current.secret.as_deref(),
            Some(other.as_str())
        );

        // Same key under another id is a different key, too.
        target.save(&secret, "k-other").unwrap();
        assert!(import(&target, &out, pass("p"), false).is_err());

        let (_, outcome) = import(&target, &out, pass("p"), true).unwrap();
        assert_eq!(outcome, ImportOutcome::Replaced);
        let loaded = target.load().unwrap().current;
        assert_eq!(loaded.secret.as_deref(), Some(secret.as_str()));
        assert_eq!(loaded.kid.as_deref(), Some("k-new"));
        assert_eq!(target.backup_fingerprints(), vec![fp]);
    }

    #[test]
    fn key_operations_other_than_activate_wait_for_an_interrupted_activation() {
        let (reg, store) = mem_store();
        let (old, _) = fresh_pair();
        let (new, _) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        store.save_next(&new, "k-new").unwrap();
        reg.fail_after(2);
        assert!(store.activate(None).is_err());
        reg.heal();
        let out_dir = tempfile::tempdir().unwrap();
        for err in [
            export(&store, &out_dir.path().join("x.age"), never, FAST).unwrap_err(),
            store.discard_next().unwrap_err(),
        ] {
            assert!(err.to_string().contains(ACTIVATE_COMMAND), "{err}");
        }
    }

    #[test]
    fn a_rotated_key_counts_as_not_backed_up() {
        let (_a, store) = env_store(BASE_ENV);
        let (secret, fp) = fresh_pair();
        store.save(&secret, "k1").unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        export(&store, &out_dir.path().join("k1.age"), pass("p"), FAST).unwrap();
        let recorded = store.backup_fingerprints();
        assert_eq!(
            backup_state(Some(&fp), Some(&fp), None, &recorded),
            BackupState::BackedUp
        );

        // A next key not in the last export makes the backup incomplete.
        let (next, next_fp) = fresh_pair();
        store.save_next(&next, "k2").unwrap();
        assert_eq!(
            backup_state(Some(&fp), Some(&fp), Some(&next_fp), &recorded),
            BackupState::NotBackedUp
        );
        // Activating it unexported, before the restart: the running key is
        // backed up and no next key remains, but the key the next start signs
        // with is in no backup.
        let (_b, unexported) = env_store(BASE_ENV);
        unexported.save(&secret, "k1").unwrap();
        unexported.save_next(&next, "k2").unwrap();
        unexported.activate(None).unwrap();
        let stored = unexported.load_signing().unwrap().fingerprint();
        assert_eq!(
            backup_state(Some(&fp), stored.as_deref(), None, &recorded),
            BackupState::NotBackedUp
        );

        export(&store, &out_dir.path().join("k1k2.age"), pass("p"), FAST).unwrap();
        let recorded = store.backup_fingerprints();
        assert_eq!(
            backup_state(Some(&fp), Some(&fp), Some(&next_fp), &recorded),
            BackupState::BackedUp
        );
        // After activation, before and after the restart, the same export
        // still covers it.
        store.activate(None).unwrap();
        assert_eq!(
            backup_state(Some(&fp), Some(&next_fp), None, &recorded),
            BackupState::BackedUp
        );
        assert_eq!(
            backup_state(Some(&next_fp), Some(&next_fp), None, &recorded),
            BackupState::BackedUp
        );

        let (rotated, rotated_fp) = fresh_pair();
        store.save(&rotated, "k3").unwrap();
        assert_eq!(
            backup_state(
                Some(&rotated_fp),
                Some(&rotated_fp),
                None,
                &store.backup_fingerprints()
            ),
            BackupState::NotBackedUp
        );
        assert_eq!(
            backup_state(None, None, None, &recorded),
            BackupState::NoKey
        );
    }

    #[test]
    fn whitespace_around_the_name_is_read_as_systemd_reads_it() {
        // systemd ignores it; a parser that did not would see no current key
        // and have `--rotate` append a new current pair that wins at restart.
        let (dir, store) = env_store(BASE_ENV);
        let (old, old_fp) = fresh_pair();
        std::fs::write(
            dir.path().join(ENV_FILE),
            format!("{BASE_ENV}{ENV_SIGNING_KEY} = {old}\n  {ENV_SIGNING_KID} =k-old\n"),
        )
        .unwrap();
        assert_eq!(current_fp(&store), Some(old_fp.clone()));
        let (new, _) = fresh_pair();
        store.save_next(&new, "k-new").unwrap();
        let text = std::fs::read_to_string(dir.path().join(ENV_FILE)).unwrap();
        let assigned: Vec<_> = text
            .lines()
            .filter_map(env_assignment)
            .filter(|(n, _)| *n == ENV_SIGNING_KEY)
            .map(|(_, v)| unquote(v))
            .collect();
        assert_eq!(assigned, vec![old.clone()], "{text}");
        assert_eq!(current_fp(&store), Some(old_fp));
        // A comment is not an assignment, and an empty one unsets.
        assert!(
            parse_env(&format!("#{ENV_SIGNING_KEY}=x\n"))
                .unwrap()
                .current
                .is_empty()
        );
        assert!(
            parse_env(&format!("{ENV_SIGNING_KEY}=x\n{ENV_SIGNING_KEY}=\n"))
                .unwrap()
                .current
                .is_empty()
        );
    }

    #[test]
    fn a_continued_line_is_refused_rather_than_misread() {
        // systemd joins `KEY=\` with the next line; reading it line by line
        // would see a one-character key and let --rotate replace the real one.
        let (old, _) = fresh_pair();
        for text in [
            format!("{BASE_ENV}{ENV_SIGNING_KEY}=\\\n{old}\n{ENV_SIGNING_KID}=k-old\n"),
            // A continued line before it swallows the key line for systemd.
            format!("KANADE_JWT_SECRET=a\\\n{ENV_SIGNING_KEY}={old}\n{ENV_SIGNING_KID}=k\n"),
        ] {
            let (dir, store) = env_store(&text);
            let (new, _) = fresh_pair();
            let err = store.save_next(&new, "k-new").unwrap_err().to_string();
            assert!(err.contains("backslash"), "{err}");
            assert!(store.load().is_err());
            assert_eq!(
                std::fs::read_to_string(dir.path().join(ENV_FILE)).unwrap(),
                text
            );
        }
        // A comment ending in a backslash is still only a comment.
        assert!(parse_env("# note \\\nX=1\n").is_ok());
    }

    #[test]
    fn a_journal_naming_another_key_never_promotes_the_next_one() {
        let (reg, store) = mem_store();
        let (old, old_fp) = fresh_pair();
        let (b, _) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        store.save_next(&b, "k-b").unwrap();
        // The journal an activation of some other key A left behind.
        use super::Values;
        reg.write(REG_ACTIVATING, "k-a:0000000000000000").unwrap();
        let keys = store.load().unwrap();
        assert!(keys.activation_pending);
        assert_eq!(keys.current.fingerprint(), Some(old_fp.clone()));
        assert_eq!(
            store.load_signing().unwrap().fingerprint(),
            Some(old_fp.clone())
        );
        let err = store.activate(None).unwrap_err().to_string();
        assert!(err.contains("different next key"), "{err}");
        assert_eq!(current_fp(&store), Some(old_fp));
    }

    #[test]
    fn key_operations_exclude_each_other_across_processes() {
        let (dir, store) = env_store(BASE_ENV);
        let held = store.lock().unwrap();
        // What another process's operation would open: it cannot get in.
        let path = dir.path().join(LOCK_FILE);
        let other = std::thread::spawn(move || {
            kanade_shared::file_lock::lock_exclusive(&path, std::time::Duration::from_millis(100))
                .map(drop)
        });
        assert!(other.join().unwrap().is_err());
        drop(held);
        drop(store.lock().unwrap());
    }

    #[test]
    fn activation_is_bound_to_the_confirmed_next_key() {
        for (_dir, store) in both_stores() {
            let (old, old_fp) = fresh_pair();
            let (a, a_fp) = fresh_pair();
            let (b, _) = fresh_pair();
            store.save(&old, "k-old").unwrap();
            store.save_next(&a, "k-a").unwrap();
            let shown = format!("k-a:{a_fp}");
            // Another administrator swaps the next key while this one waits.
            store.discard_next().unwrap();
            store.save_next(&b, "k-b").unwrap();
            let err = store.activate(Some(&shown)).unwrap_err().to_string();
            assert!(err.contains("changed since"), "{err}");
            let keys = store.load().unwrap();
            assert_eq!(keys.current.fingerprint(), Some(old_fp.clone()));
            assert_eq!(keys.next.kid.as_deref(), Some("k-b"));
            // Discarded outright: still refused, and the current key stays.
            store.discard_next().unwrap();
            assert!(store.activate(Some(&shown)).is_err());
            assert_eq!(current_fp(&store), Some(old_fp));
        }
    }

    #[test]
    fn the_registry_check_runs_at_the_last_read_before_writing() {
        // The swap lands after the pre-check read, right before the writes.
        let (reg, store) = mem_store();
        let (old, old_fp) = fresh_pair();
        let (a, a_fp) = fresh_pair();
        let (b, _) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        store.save_next(&a, "k-a").unwrap();
        // `Store::activate` reads twice (two agreeing passes of five values).
        reg.after_reads(10, move |m| {
            m.insert(REG_NEXT_KEY.to_string(), b);
            m.insert(REG_NEXT_KID.to_string(), "k-b".to_string());
        });
        let err = store
            .activate(Some(&format!("k-a:{a_fp}")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed since"), "{err}");
        assert_eq!(current_fp(&store), Some(old_fp));
    }

    #[test]
    fn a_read_overlapping_an_activation_never_mixes_the_pair() {
        let (old, _) = fresh_pair();
        let (new, new_fp) = fresh_pair();
        // Every point inside the first pass (journal, key, kid) at which the
        // other process's activation can complete.
        for after in 1..3 {
            let (reg, store) = mem_store();
            store.save(&old, "k-old").unwrap();
            let new = new.clone();
            reg.after_reads(after, move |m| {
                m.insert(signing::REG_SIGNING_KEY.to_string(), new);
                m.insert(signing::REG_SIGNING_KID.to_string(), "k-new".to_string());
            });
            let signing = store.load_signing().unwrap();
            assert_eq!(signing.kid.as_deref(), Some("k-new"), "after {after}");
            assert_eq!(signing.fingerprint(), Some(new_fp.clone()), "after {after}");
        }
    }

    #[test]
    fn an_unreadable_next_value_does_not_stop_the_current_key_signing() {
        let (reg, store) = mem_store();
        let (old, old_fp) = fresh_pair();
        store.save(&old, "k-old").unwrap();
        reg.poison(REG_NEXT_KID);
        assert_eq!(
            store.load_signing().unwrap().fingerprint(),
            Some(old_fp.clone())
        );
        // Key management does need it, and says so.
        assert!(store.load().is_err());
    }

    #[test]
    fn coverage_counts_only_exact_identities_as_holding() {
        let id = "k-new:0123456789abcdef";
        let rows = [
            Some(r#"["k-old:aaaaaaaaaaaaaaaa","k-new:0123456789abcdef"]"#),
            Some(r#"["k-new:0123456789abcdef"]"#),
            // The same kid with other bytes holds the wrong key.
            Some(r#"["k-new:ffffffffffffffff"]"#),
            Some("[]"),
            Some("not json"),
            None,
            None,
        ];
        let c = coverage(rows, id);
        assert_eq!(
            c,
            Coverage {
                holding: 2,
                lacking: 3,
                unreported: 2
            }
        );
        assert_eq!(c.not_holding(), 5);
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
