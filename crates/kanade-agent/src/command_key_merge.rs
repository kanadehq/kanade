//! The built-in command-key distribution job, carried out in-process (#1721).
//!
//! The Backend distributes its command-signing public key as one ordinary
//! signed job ([`kanade_shared::command_key_distribution::JOB_ID`]) whose first
//! script line carries the key. An Agent that reaches the launch step with that
//! job merges the key into its own keyring here instead of starting the script,
//! so one tested implementation covers Windows, Linux and macOS and no shell,
//! `jq` or PowerShell version is involved. Everything before the launch step
//! (signature admission, version pin, revocation, deadlines, jitter, kill) has
//! already applied, exactly as for any other job.
//!
//! The merge keeps every entry with another key id verbatim (a previous key
//! during rotation, a break-glass key and its `max_age_secs`), replaces an entry
//! with the same id, and leaves the store untouched when nothing would change.
//! A ring it cannot parse is never overwritten. The running Agent picks the new
//! ring up on its next heartbeat (`Verifier::refresh_and_report`).

use kanade_shared::command_key_distribution::{DistributedKey, parse_script};
use kanade_shared::wire::Command;

use crate::command_verify::{KeyringStore, parse_keyring};
use crate::process::ExecOutcome;

/// Carry out the job on this host's keyring store.
pub(crate) fn run(cmd: &Command) -> ExecOutcome {
    let store = KeyringStore::current();
    let (exit_code, stdout, stderr) = match apply(&store, &cmd.script) {
        Ok(message) => (0, message, String::new()),
        Err(message) => (1, String::new(), message),
    };
    match exit_code {
        0 => tracing::info!(cmd_id = %cmd.id, store = %store.describe(), "{stdout}"),
        _ => tracing::warn!(cmd_id = %cmd.id, store = %store.describe(), "{stderr}"),
    }
    ExecOutcome::Completed {
        exit_code,
        stdout,
        stderr,
    }
}

fn apply(store: &KeyringStore, script: &str) -> Result<String, String> {
    let key = parse_script(script)?;
    // Commands run concurrently (live delivery, replay, recovery, a manual
    // exec beside the schedule), so the read-merge-write is serialized: two
    // merges of different keys must not let the later write drop the earlier
    // key. A poisoned lock guards no state of its own, so it is taken.
    static MERGE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = MERGE.lock().unwrap_or_else(|e| e.into_inner());
    let location = store.describe();
    let existing = store.read().map_err(|e| {
        format!("cannot read the command keyring {location}: {e}. Nothing was changed.")
    })?;
    match merge(existing.as_deref(), &key)
        .map_err(|e| format!("the command keyring {location} {e}. Nothing was changed."))?
    {
        Merged::Unchanged => Ok(format!(
            "command-signing key {} is already in {location}; nothing changed",
            key.kid
        )),
        Merged::Changed { raw, replaced } => {
            store
                .write(&raw)
                .map_err(|e| format!("cannot write the command keyring {location}: {e}"))?;
            Ok(format!(
                "command-signing key {} {} {location}",
                key.kid,
                if replaced { "replaced in" } else { "added to" }
            ))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Merged {
    Unchanged,
    Changed { raw: String, replaced: bool },
}

/// Merge `key` into the ring `existing` (`None` = nothing provisioned). Pure,
/// so every rule is pinned by a unit test.
fn merge(existing: Option<&str>, key: &DistributedKey) -> Result<Merged, String> {
    let mut entries: Vec<serde_json::Value> = match existing {
        None => Vec::new(),
        Some(raw) => {
            // The Agent's own strict parse first: a ring the Verifier would
            // refuse is not one to build on.
            parse_keyring(raw).map_err(|e| format!("cannot be parsed ({e})"))?;
            serde_json::from_str(raw).map_err(|e| format!("cannot be parsed ({e})"))?
        }
    };
    let entry = serde_json::to_value(key).map_err(|e| e.to_string())?;
    let same_id = entries
        .iter()
        .position(|e| e.get("kid").and_then(|k| k.as_str()) == Some(key.kid.as_str()));
    let replaced = match same_id {
        Some(i) if entries[i] == entry => return Ok(Merged::Unchanged),
        Some(i) => {
            entries[i] = entry;
            true
        }
        None => {
            entries.push(entry);
            false
        }
    };
    let raw = serde_json::to_string(&entries).map_err(|e| e.to_string())?;
    parse_keyring(&raw).map_err(|e| format!("would not parse after the merge ({e})"))?;
    Ok(Merged::Changed { raw, replaced })
}

/// Replace a keyring file atomically, keeping its protection.
///
/// The directory must exist (it is the installer's, and creating it here would
/// skip its protection). An existing file must be a regular file with the
/// expected owner and no group/other write; its mode and group carry over to
/// the replacement. A new file is 0600. The bytes go to an exclusively created
/// file in the same directory, are flushed, renamed over the ring, and the
/// directory is flushed, so a crash leaves the old ring or the new one.
pub(crate) fn write_file(path: &std::path::Path, owner: u32, raw: &str) -> Result<(), String> {
    use std::io::Write;

    let dir = path
        .parent()
        .filter(|d| d.is_dir())
        .ok_or_else(|| format!("{}: its directory does not exist", path.display()))?;
    let existing = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Some(m),
        Ok(_) => return Err(format!("{}: not a regular file", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    check_owner(path, existing.as_ref(), owner)?;

    let name = path
        .file_name()
        .ok_or_else(|| format!("{}: no file name", path.display()))?
        .to_string_lossy();
    // Unique per attempt, so a stale file from an earlier process with the
    // same PID cannot block this one, and a failed open never names (and so
    // never removes) a file another writer owns.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(
        ".{name}.{}.{nonce}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        options.mode(existing.as_ref().map_or(0o600, |m| m.mode() & 0o777));
    }
    // Only a file this call created is ours to remove on failure.
    let mut file = options
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let result = (|| {
        #[cfg(unix)]
        if let Some(m) = &existing {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // `mode` above is filtered by the umask; set it exactly.
            file.set_permissions(std::fs::Permissions::from_mode(m.mode() & 0o777))
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            std::os::unix::fs::fchown(&file, None, Some(m.gid()))
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
        }
        file.write_all(raw.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn check_owner(
    path: &std::path::Path,
    existing: Option<&std::fs::Metadata>,
    owner: u32,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let Some(m) = existing else {
        // A new file belongs to whoever writes it; only that account is
        // trusted to have written it.
        // SAFETY: geteuid has no arguments and cannot fail.
        let me = unsafe { libc::geteuid() };
        return if me == owner {
            Ok(())
        } else {
            Err(format!(
                "{}: would be created by uid {me}, not uid {owner}",
                path.display()
            ))
        };
    };
    if m.uid() != owner {
        return Err(format!(
            "{}: owned by uid {}, not uid {owner}",
            path.display(),
            m.uid()
        ));
    }
    if m.mode() & 0o022 != 0 {
        return Err(format!(
            "{}: writable by group/other (mode {:o})",
            path.display(),
            m.mode() & 0o777
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_owner(
    _path: &std::path::Path,
    _existing: Option<&std::fs::Metadata>,
    _owner: u32,
) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_shared::command_key_distribution::script_for;
    use kanade_shared::signing::{encode_public, generate_keypair};
    use serde_json::json;

    fn public() -> String {
        encode_public(&generate_keypair().unwrap().verifying_key())
    }

    fn key(kid: &str) -> DistributedKey {
        DistributedKey {
            kid: kid.into(),
            public_key: public(),
            label: Some("backend".into()),
        }
    }

    fn changed(m: Merged) -> Vec<serde_json::Value> {
        match m {
            Merged::Changed { raw, .. } => serde_json::from_str(&raw).unwrap(),
            Merged::Unchanged => panic!("expected a change"),
        }
    }

    #[test]
    fn an_empty_store_gets_the_key() {
        let k = key("backend-2");
        assert_eq!(
            changed(merge(None, &k).unwrap()),
            vec![serde_json::to_value(&k).unwrap()]
        );
        let m = merge(Some("[]"), &k).unwrap();
        assert!(matches!(
            m,
            Merged::Changed {
                replaced: false,
                ..
            }
        ));
    }

    #[test]
    fn other_ids_and_their_limits_are_kept() {
        let old = json!({"kid": "backend-1", "public_key": public(), "label": "backend"});
        let glass = json!({"kid": "glass", "public_key": public(), "max_age_secs": 3600,
                           "audit_every_use": true});
        let raw = serde_json::to_string(&[old.clone(), glass.clone()]).unwrap();
        let k = key("backend-2");
        let got = changed(merge(Some(&raw), &k).unwrap());
        assert_eq!(got, vec![old, glass, serde_json::to_value(&k).unwrap()]);
    }

    #[test]
    fn the_same_id_is_replaced_in_place() {
        let glass = json!({"kid": "glass", "public_key": public(), "max_age_secs": 60});
        let stale = json!({"kid": "backend-2", "public_key": public()});
        let raw = serde_json::to_string(&[stale, glass.clone()]).unwrap();
        let k = key("backend-2");
        let m = merge(Some(&raw), &k).unwrap();
        assert!(matches!(m, Merged::Changed { replaced: true, .. }));
        assert_eq!(changed(m), vec![serde_json::to_value(&k).unwrap(), glass]);
    }

    #[test]
    fn a_ring_already_holding_the_key_is_not_rewritten() {
        let k = key("backend-2");
        let raw = serde_json::to_string(&[serde_json::to_value(&k).unwrap()]).unwrap();
        assert_eq!(merge(Some(&raw), &k).unwrap(), Merged::Unchanged);
    }

    #[test]
    fn a_damaged_ring_is_refused() {
        let k = key("backend-2");
        let dup = json!({"kid": "a", "public_key": public()});
        for bad in [
            "not json".to_string(),
            "{}".to_string(),
            r#"[{"kid": "a", "public_key": "AAAA"}]"#.to_string(),
            serde_json::to_string(&[dup.clone(), dup]).unwrap(),
        ] {
            assert!(merge(Some(&bad), &k).is_err(), "{bad}");
        }
        // A new key that does not decode never reaches the store either.
        let mut broken = key("backend-2");
        broken.public_key = "AAAA".into();
        assert!(merge(None, &broken).is_err());
    }

    fn file_store(dir: &std::path::Path) -> KeyringStore {
        #[cfg(unix)]
        let owner = unsafe { libc::geteuid() };
        #[cfg(not(unix))]
        let owner = 0;
        KeyringStore::File {
            path: dir.join("command-keys.json"),
            owner,
        }
    }

    #[test]
    fn the_file_store_is_merged_and_a_damaged_one_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(dir.path());
        let path = dir.path().join("command-keys.json");
        let k = key("backend-2");
        let script = script_for(&k);

        assert!(apply(&store, &script).unwrap().contains("added"));
        let first = std::fs::read(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Repeating changes nothing, not even the file.
        assert!(apply(&store, &script).unwrap().contains("nothing changed"));
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert_eq!(
            parse_keyring(std::str::from_utf8(&first).unwrap())
                .unwrap()
                .kids()
                .collect::<Vec<_>>(),
            vec!["backend-2"]
        );

        std::fs::write(&path, b"[{\"kid\": ").unwrap();
        let err = apply(&store, &script).unwrap_err();
        assert!(err.contains("Nothing was changed"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"[{\"kid\": ");
        // No temporary file is left behind on any path.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_merges_keep_every_key() {
        let dir = tempfile::tempdir().unwrap();
        let keys: Vec<DistributedKey> = (0..8).map(|i| key(&format!("k{i}"))).collect();
        std::thread::scope(|s| {
            for k in &keys {
                let store = file_store(dir.path());
                s.spawn(move || apply(&store, &script_for(k)).unwrap());
            }
        });
        let raw = std::fs::read_to_string(dir.path().join("command-keys.json")).unwrap();
        let mut kids: Vec<String> = parse_keyring(&raw)
            .unwrap()
            .kids()
            .map(str::to_string)
            .collect();
        kids.sort();
        assert_eq!(kids, (0..8).map(|i| format!("k{i}")).collect::<Vec<_>>());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_directory_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(&dir.path().join("absent"));
        assert!(apply(&store, &script_for(&key("k"))).is_err());
        assert!(!dir.path().join("absent").exists());
    }

    #[test]
    fn a_malformed_job_is_a_failure_not_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(dir.path());
        let err = apply(&store, "exit 1").unwrap_err();
        assert!(err.contains("does not start"), "{err}");
        assert!(!dir.path().join("command-keys.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_or_foreign_ring_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, b"[]").unwrap();
        let path = dir.path().join("command-keys.json");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let me = unsafe { libc::geteuid() };
        assert!(write_file(&path, me, "[]").is_err());
        std::fs::remove_file(&path).unwrap();

        std::fs::write(&path, b"[]").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(write_file(&path, me, "[]").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(write_file(&path, me + 1, "[]").is_err());
        write_file(&path, me, "[ ]").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"[ ]");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
}
