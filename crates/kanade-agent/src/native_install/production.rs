//! The fixed production roots of the Unix admin CLI installer (#1725 / #1726,
//! SPEC §2.13.6.4–6) and the strict, handle-relative walk that opens them.
//!
//! Nothing here takes a path from a command, an environment variable, a
//! config key or a plan: the three locations are the constants of the
//! platform tables below.
//!
//! | what      | Linux                              | macOS                                          |
//! |-----------|------------------------------------|------------------------------------------------|
//! | install   | `/usr/local/bin`                   | `/usr/local/bin` (created when absent)         |
//! | state     | `/var/lib/kanade-agent/deploy/cli` | `/Library/Application Support/Kanade/deploy`   |
//! | lock      | `/run/kanade/deploy.lock`          | `/var/run/kanade/deploy.lock`                  |
//!
//! Every directory on a path is opened relative to its parent without ever
//! following a link, and must be owned by the installer principal, not
//! writable by group or others, and free of extended ACLs. What Kanade owns
//! (the state directories) is created `0700` and must stay exactly that.
//! What the operating system or the administrator owns is never created
//! (except where the SPEC lets Kanade own it), never repaired and never
//! loosened: a directory that does not qualify is refused with a fixed
//! reason, and the operator fixes it. The only exceptions are the two
//! standard macOS runtime directories the SPEC names: `/var` → `private/var`
//! and the `root:daemon 0775` `/private/var/run`.
//!
//! The runtime lock directory is shared with the Agent's KLP socket
//! (`<run>/kanade`, `0755` root-owned, created by whichever starts first), so
//! it is held to the same rule as every other administrator directory rather
//! than to `0700`: the lock file inside it is `0600` and cannot be opened by
//! anyone else.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use super::fs::{Dir, Kind, Owner, Stat};

/// File name of the production lock inside the runtime directory.
pub(super) const LOCK_NAME: &str = "deploy.lock";

/// The SPEC bound on waiting for the production lock; the legacy lock inside
/// the state directory shares it.
pub(super) const MAX_LOCK_WAIT: Duration = Duration::from_secs(60);

/// A fixed reason the installer refused a production root. Carried inside an
/// [`io::Error`] and turned into the typed result's reason code by the
/// transaction. `detail` names the path and what did not qualify; it goes to
/// the Agent log, never into the reason code.
#[derive(Debug)]
pub(super) struct Refusal {
    pub code: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Refusal {}

fn refusal(code: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal {
        code,
        detail: detail.into(),
    }
}

fn refuse(code: &'static str, detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, refusal(code, detail))
}

fn missing(code: &'static str, detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, refusal(code, detail))
}

/// The fixed refusal inside `e`, if it is one of ours.
pub(super) fn refusal_of(e: &io::Error) -> Option<&Refusal> {
    e.get_ref()?.downcast_ref::<Refusal>()
}

/// The fixed reason inside `e`, if it is one of ours.
#[cfg(test)]
pub(super) fn reason(e: &io::Error) -> Option<&'static str> {
    refusal_of(e).map(|r| r.code)
}

/// `name` appended to the display path `parent`.
fn join(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// Owned by the operating system or the administrator: must already
    /// qualify; never repaired. Created `0755` only when its step says so.
    Admin,
    /// Owned by Kanade: created `0700` and must stay exactly that.
    Owned,
    /// macOS `/var`: a root-owned link whose target is exactly `private/var`.
    MacVar,
    /// macOS `/private/var/run`: `root:daemon 0775`.
    MacRun,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Step {
    pub name: &'static str,
    pub role: Role,
    /// Kanade may create it, when creation is allowed in this call.
    pub create: bool,
}

pub(super) const fn admin(name: &'static str) -> Step {
    Step {
        name,
        role: Role::Admin,
        create: false,
    }
}

pub(super) const fn admin_made(name: &'static str) -> Step {
    Step {
        name,
        role: Role::Admin,
        create: true,
    }
}

pub(super) const fn owned(name: &'static str) -> Step {
    Step {
        name,
        role: Role::Owned,
        create: true,
    }
}

const LINUX_INSTALL: &[Step] = &[admin("usr"), admin("local"), admin("bin")];
const LINUX_STATE: &[Step] = &[
    admin("var"),
    admin("lib"),
    admin("kanade-agent"),
    owned("deploy"),
    owned("cli"),
];
const LINUX_LOCK: &[Step] = &[admin("run"), admin_made("kanade")];

const MACOS_INSTALL: &[Step] = &[admin("usr"), admin("local"), admin_made("bin")];
const MACOS_STATE: &[Step] = &[
    admin("Library"),
    admin("Application Support"),
    admin_made("Kanade"),
    owned("deploy"),
];
const MACOS_LOCK: &[Step] = &[
    Step {
        name: "var",
        role: Role::MacVar,
        create: false,
    },
    Step {
        name: "run",
        role: Role::MacRun,
        create: false,
    },
    admin_made("kanade"),
];

/// Which of the three production directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Which {
    Install,
    State,
    Lock,
}

impl Which {
    fn unsafe_code(self) -> &'static str {
        match self {
            Self::Install => "unsafe_install_dir",
            Self::State => "unsafe_state_dir",
            Self::Lock => "unsafe_lock_dir",
        }
    }

    fn missing_code(self) -> &'static str {
        match self {
            Self::Install => "install_dir_missing",
            Self::State => "state_dir_missing",
            Self::Lock => "lock_dir_missing",
        }
    }
}

/// Where the production paths are resolved. The host layout starts at `/` and
/// belongs to root; tests resolve the same tables under a temporary base.
#[derive(Debug, Clone)]
pub(super) struct Layout {
    base: Option<PathBuf>,
    owner: Owner,
    install: &'static [Step],
    state: &'static [Step],
    lock: &'static [Step],
}

impl Layout {
    /// The fixed layout of this platform, rooted at `/`, for root.
    pub(super) fn host() -> Self {
        let mac = cfg!(target_os = "macos");
        Self {
            base: None,
            owner: Owner::ROOT_WHEEL,
            install: if mac { MACOS_INSTALL } else { LINUX_INSTALL },
            state: if mac { MACOS_STATE } else { LINUX_STATE },
            lock: if mac { MACOS_LOCK } else { LINUX_LOCK },
        }
    }

    #[cfg(test)]
    pub(super) fn under(
        base: PathBuf,
        install: &'static [Step],
        state: &'static [Step],
        lock: &'static [Step],
    ) -> Self {
        Self {
            base: Some(base),
            owner: Owner::current(),
            install,
            state,
            lock,
        }
    }

    pub(super) fn owner(&self) -> Owner {
        self.owner
    }

    /// The process must be the principal that owns everything it creates.
    pub(super) fn require_privilege(&self) -> Result<(), Refusal> {
        let uid = Owner::current().uid;
        if uid == self.owner.uid {
            Ok(())
        } else {
            Err(refusal(
                "root_required",
                format!(
                    "running as uid {uid}, the production roots need uid {}",
                    self.owner.uid
                ),
            ))
        }
    }

    fn steps(&self, which: Which) -> &'static [Step] {
        match which {
            Which::Install => self.install,
            Which::State => self.state,
            Which::Lock => self.lock,
        }
    }

    /// Open one production directory, validating every directory on the way.
    /// `create` lets Kanade make what the SPEC lets it own; it never changes
    /// anything that already exists.
    pub(super) fn open(&self, which: Which, create: bool) -> io::Result<Dir> {
        let unsafe_code = which.unsafe_code();
        let mut path = String::from("/");
        let mut cur = match &self.base {
            None => {
                let root =
                    Dir::open_root().map_err(|e| refuse(unsafe_code, format!("open /: {e}")))?;
                self.require(&root, Role::Admin, unsafe_code, &path)?;
                root
            }
            Some(base) => Dir::open_absolute(base, None, self.owner)
                .map_err(|e| refuse(unsafe_code, format!("open {}: {e}", base.display())))?,
        };
        for step in self.steps(which) {
            path = join(&path, step.name);
            cur = match step.role {
                Role::MacVar => self.mac_var(&cur, unsafe_code, which.missing_code())?,
                role => self.enter(
                    &cur,
                    step.name,
                    role,
                    (create && step.create).then_some(if role == Role::Owned {
                        0o700
                    } else {
                        0o755
                    }),
                    which,
                    &path,
                )?,
            };
        }
        let mount = cur
            .mount_flags()
            .map_err(|e| refuse(unsafe_code, format!("{path}: mount options: {e}")))?;
        if mount.read_only {
            return Err(refuse(
                "read_only_filesystem",
                format!("{path} is on a read-only mount"),
            ));
        }
        if which == Which::Install && mount.no_exec {
            return Err(refuse(
                "noexec_filesystem",
                format!("{path} is on a noexec mount"),
            ));
        }
        Ok(cur)
    }

    /// `held` is still what the path names now: nothing was swapped, mounted
    /// over or relinked since it was opened.
    pub(super) fn confirm(&self, which: Which, held: &Dir) -> io::Result<()> {
        let code = which.unsafe_code();
        let now = self.open(which, false)?;
        let (a, b) = (
            held.stat_self()
                .map_err(|e| refuse(code, format!("{which:?} directory in use: {e}")))?,
            now.stat_self()
                .map_err(|e| refuse(code, format!("{which:?} directory now: {e}")))?,
        );
        if a.same_file(&b) {
            Ok(())
        } else {
            Err(refuse(
                code,
                format!(
                    "the {which:?} directory was replaced, moved or mounted over since it was opened"
                ),
            ))
        }
    }

    fn enter(
        &self,
        cur: &Dir,
        name: &str,
        role: Role,
        create_mode: Option<u32>,
        which: Which,
        path: &str,
    ) -> io::Result<Dir> {
        let next = cur
            .open_dir(name, create_mode, self.owner)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => missing(which.missing_code(), format!("{path}: {e}")),
                _ => refuse(which.unsafe_code(), format!("{path}: {e}")),
            })?;
        self.require(&next, role, which.unsafe_code(), path)?;
        Ok(next)
    }

    fn require(&self, dir: &Dir, role: Role, code: &'static str, path: &str) -> io::Result<()> {
        // `stat_self` also refuses an extended ACL.
        let st = dir
            .stat_self()
            .map_err(|e| refuse(code, format!("{path}: {e}")))?;
        if self.qualifies(&st, role) {
            Ok(())
        } else {
            Err(refuse(
                code,
                format!(
                    "{path}: {:?} uid {} gid {} mode {:o} does not qualify as {role:?} (owner uid {})",
                    st.kind, st.uid, st.gid, st.mode, self.owner.uid
                ),
            ))
        }
    }

    fn qualifies(&self, st: &Stat, role: Role) -> bool {
        if st.kind != Kind::Directory || st.uid != self.owner.uid {
            return false;
        }
        match role {
            Role::Admin | Role::MacVar => st.mode & 0o022 == 0,
            Role::Owned => st.mode == 0o700,
            // root:daemon 0775 — group daemon (1), never others.
            Role::MacRun => st.mode & 0o002 == 0 && (st.mode & 0o020 == 0 || st.gid == 1),
        }
    }

    /// `/var` on macOS is the standard root-owned link to `private/var`;
    /// anything else that is a link is refused. Returns `/private/var` (or
    /// `/var` itself when it is a real directory).
    fn mac_var(&self, cur: &Dir, code: &'static str, absent: &'static str) -> io::Result<Dir> {
        let which_codes = |path: &'static str| {
            move |e: io::Error| match e.kind() {
                io::ErrorKind::NotFound => missing(absent, format!("{path}: {e}")),
                _ => refuse(code, format!("{path}: {e}")),
            }
        };
        match cur.stat("var").map_err(which_codes("/var"))? {
            None => Err(missing(absent, "/var does not exist")),
            Some(st) if st.kind == Kind::Symlink => {
                let target = cur
                    .read_link("var")
                    .map_err(|e| refuse(code, format!("/var: {e}")))?;
                if st.uid != self.owner.uid || target != b"private/var" {
                    return Err(refuse(
                        code,
                        format!(
                            "/var is a link owned by uid {} to {:?}, not the standard root-owned link to private/var",
                            st.uid,
                            String::from_utf8_lossy(&target)
                        ),
                    ));
                }
                let private = cur
                    .open_dir("private", None, self.owner)
                    .map_err(which_codes("/private"))?;
                self.require(&private, Role::Admin, code, "/private")?;
                let var = private
                    .open_dir("var", None, self.owner)
                    .map_err(which_codes("/private/var"))?;
                self.require(&var, Role::Admin, code, "/private/var")?;
                Ok(var)
            }
            Some(_) => {
                let var = cur
                    .open_dir("var", None, self.owner)
                    .map_err(which_codes("/var"))?;
                self.require(&var, Role::Admin, code, "/var")?;
                Ok(var)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use super::*;
    use crate::native_install::fs::FileLock;

    const INSTALL: &[Step] = &[admin("usr"), admin("bin")];
    const MADE_INSTALL: &[Step] = &[admin("usr"), admin_made("bin")];
    const STATE: &[Step] = &[admin("var"), owned("deploy"), owned("cli")];
    const LOCK: &[Step] = &[admin("run"), admin_made("kanade")];
    const MAC_LOCK: &[Step] = &[
        Step {
            name: "var",
            role: Role::MacVar,
            create: false,
        },
        Step {
            name: "run",
            role: Role::MacRun,
            create: false,
        },
        admin_made("kanade"),
    ];

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn dir(path: &Path, m: u32) {
        std::fs::create_dir_all(path).unwrap();
        mode(path, m);
    }

    fn base() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().canonicalize().unwrap();
        mode(&p, 0o755);
        (t, p)
    }

    fn layout(base: &Path, install: &'static [Step], lock: &'static [Step]) -> Layout {
        Layout::under(base.to_path_buf(), install, STATE, lock)
    }

    fn code(r: io::Result<Dir>) -> &'static str {
        reason(&r.expect_err("refused")).expect("a fixed reason")
    }

    #[test]
    fn kanade_creates_only_what_it_owns_and_exactly_private() {
        let (_t, b) = base();
        dir(&b.join("var"), 0o755);
        let l = layout(&b, INSTALL, LOCK);
        l.open(Which::State, true).unwrap();
        assert_eq!(
            std::fs::metadata(b.join("var/deploy/cli"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        // Not creating is not an error once it exists; a missing admin
        // directory is refused, never made.
        l.open(Which::State, false).unwrap();
        assert_eq!(code(l.open(Which::Install, true)), "install_dir_missing");
        assert!(!b.join("usr").exists());
    }

    #[test]
    fn an_existing_directory_that_does_not_qualify_is_refused_unchanged() {
        let (_t, b) = base();
        dir(&b.join("usr/bin"), 0o775);
        dir(&b.join("var"), 0o755);
        let l = layout(&b, INSTALL, LOCK);
        assert_eq!(code(l.open(Which::Install, true)), "unsafe_install_dir");
        assert_eq!(
            std::fs::metadata(b.join("usr/bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o775,
            "a directory Kanade does not own is never repaired"
        );

        // An owned directory loosened by someone else is refused, not fixed.
        l.open(Which::State, true).unwrap();
        mode(&b.join("var/deploy"), 0o750);
        assert_eq!(code(l.open(Which::State, true)), "unsafe_state_dir");
        assert_eq!(
            std::fs::metadata(b.join("var/deploy"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
        mode(&b.join("var/deploy"), 0o700);
        mode(&b.join("var/deploy/cli"), 0o755);
        assert_eq!(code(l.open(Which::State, true)), "unsafe_state_dir");
    }

    #[test]
    fn links_are_never_followed_on_any_path() {
        let (_t, b) = base();
        dir(&b.join("elsewhere/bin"), 0o755);
        symlink(b.join("elsewhere"), b.join("usr")).unwrap();
        let l = layout(&b, INSTALL, LOCK);
        assert_eq!(code(l.open(Which::Install, true)), "unsafe_install_dir");

        std::fs::remove_file(b.join("usr")).unwrap();
        dir(&b.join("usr"), 0o755);
        symlink(b.join("elsewhere/bin"), b.join("usr/bin")).unwrap();
        assert_eq!(code(l.open(Which::Install, true)), "unsafe_install_dir");
    }

    #[test]
    fn a_missing_install_directory_is_made_only_where_the_spec_allows() {
        let (_t, b) = base();
        dir(&b.join("usr"), 0o755);
        assert_eq!(
            code(layout(&b, INSTALL, LOCK).open(Which::Install, true)),
            "install_dir_missing"
        );
        layout(&b, MADE_INSTALL, LOCK)
            .open(Which::Install, true)
            .unwrap();
        assert_eq!(
            std::fs::metadata(b.join("usr/bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
        // Opening without permission to create still refuses.
        std::fs::remove_dir(b.join("usr/bin")).unwrap();
        assert_eq!(
            code(layout(&b, MADE_INSTALL, LOCK).open(Which::Install, false)),
            "install_dir_missing"
        );
    }

    #[test]
    fn a_swapped_directory_is_noticed() {
        let (_t, b) = base();
        dir(&b.join("usr/bin"), 0o755);
        let l = layout(&b, INSTALL, LOCK);
        let held = l.open(Which::Install, false).unwrap();
        l.confirm(Which::Install, &held).unwrap();
        std::fs::rename(b.join("usr/bin"), b.join("usr/bin.old")).unwrap();
        dir(&b.join("usr/bin"), 0o755);
        assert_eq!(
            reason(&l.confirm(Which::Install, &held).unwrap_err()),
            Some("unsafe_install_dir")
        );
    }

    #[test]
    fn the_runtime_directory_is_recreated_after_a_reboot() {
        let (_t, b) = base();
        dir(&b.join("run"), 0o755);
        let l = layout(&b, INSTALL, LOCK);
        l.open(Which::Lock, true).unwrap();
        std::fs::remove_dir_all(b.join("run/kanade")).unwrap();
        l.open(Which::Lock, true).unwrap();
        assert!(b.join("run/kanade").is_dir());
        // Another user's writable runtime directory is not trusted.
        mode(&b.join("run/kanade"), 0o777);
        assert_eq!(code(l.open(Which::Lock, true)), "unsafe_lock_dir");
    }

    #[test]
    fn the_standard_macos_var_link_is_accepted_and_nothing_else() {
        let (_t, b) = base();
        dir(&b.join("private/var/run"), 0o755);
        symlink("private/var", b.join("var")).unwrap();
        let l = layout(&b, INSTALL, MAC_LOCK);
        l.open(Which::Lock, true).unwrap();
        assert!(b.join("private/var/run/kanade").is_dir());

        // The group-writable run directory is accepted only for group daemon.
        mode(&b.join("private/var/run"), 0o775);
        let gid = Owner::current().gid;
        let expect_ok = gid == 1;
        assert_eq!(l.open(Which::Lock, true).is_ok(), expect_ok);
        mode(&b.join("private/var/run"), 0o757);
        assert_eq!(code(l.open(Which::Lock, true)), "unsafe_lock_dir");
        mode(&b.join("private/var/run"), 0o755);

        // A link that points anywhere else, or a changed target, is refused.
        std::fs::remove_file(b.join("var")).unwrap();
        dir(&b.join("other/run"), 0o755);
        symlink("other", b.join("var")).unwrap();
        assert_eq!(code(l.open(Which::Lock, true)), "unsafe_lock_dir");
        std::fs::remove_file(b.join("var")).unwrap();
        symlink(b.join("private/var"), b.join("var")).unwrap();
        assert_eq!(
            code(l.open(Which::Lock, true)),
            "unsafe_lock_dir",
            "only the exact relative target is the standard link"
        );
    }

    #[test]
    fn locks_are_taken_in_one_order_with_one_shared_bound() {
        let (_t, b) = base();
        dir(&b.join("run"), 0o755);
        dir(&b.join("var"), 0o755);
        let l = layout(&b, INSTALL, LOCK);
        let lock = l.open(Which::Lock, true).unwrap();
        let state = l.open(Which::State, true).unwrap();
        let owner = l.owner();
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        let outer = FileLock::acquire_until(&lock, LOCK_NAME, owner, deadline)
            .unwrap()
            .unwrap();
        let inner = FileLock::acquire_until(&state, "cli.install.lock", owner, deadline)
            .unwrap()
            .unwrap();
        // A second installer waits on the outer lock first, and the wait is bounded.
        let started = std::time::Instant::now();
        let late = std::time::Instant::now() + Duration::from_millis(100);
        assert!(
            FileLock::acquire_until(&lock, LOCK_NAME, owner, late)
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(inner);
        drop(outer);
        assert!(
            FileLock::acquire(&lock, LOCK_NAME, owner, Duration::ZERO)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            std::fs::metadata(b.join("run/kanade/deploy.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
