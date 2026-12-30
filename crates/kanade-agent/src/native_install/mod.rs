//! Native installer foundation (SPEC §2.13 Task 5):
//! the macOS Apple Silicon admin CLI — install, update, adopt, no-op and
//! recovery — plus the isolated Client pkg state machine in [`client_pkg`]
//! on Unix, and isolated Windows x64 and Linux x86_64/aarch64 admin CLI
//! installers. Client changes
//! always use installer, never the CLI raw swap.
//!
//! The CLI and Client lifecycle APIs are **local and offline**. The daemon
//! does not call them: the handler registry that feeds the heartbeat stays
//! empty, the backend's typed-delivery barrier is untouched, and there is no
//! remote path, scheduler hook or privilege-escalating shortcut. A later stage wires
//! a verified signed command, replay protection, current plan/target evidence and result
//! publication to the installer APIs.
//!
//! What it does *not* do, by design: kill processes, register services,
//! launch anything in a user session, or run a shell. The CLI executes its
//! own bounded `--version`; Client OS tool boundaries are documented in
//! `client_pkg/system.rs`. Native Client mutation defers without a launch gate.
//!
//! The archive, Mach-O, receipt/journal and result contracts compile on every
//! platform so they are tested everywhere; the filesystem transaction needs
//! Unix primitives (`openat`, `renameat`-with-flags, `flock`).

// Unused until a later stage wires the handler (see above).
#![allow(dead_code)]

mod acquire;
pub mod admit;
pub mod archive;
mod elf;
pub(crate) mod install_broker;
pub mod macho;
pub mod model;
pub mod probe;

#[cfg(unix)]
pub mod client_pkg;

#[cfg(unix)]
pub mod fs;
#[cfg(unix)]
pub mod txn;

#[cfg(all(windows, target_arch = "x86_64", target_env = "msvc"))]
pub mod windows_cli;

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_cli_acceptance;

// Keep the opt-in entry point outside the ordinary native installer test filter.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod macos_cli_acceptance {
    #[test]
    #[ignore = "requires an authorized disposable native arm64 macOS runner and pinned releases"]
    fn official_macos_cli_release_lifecycle() {
        super::tests::macos_cli::run();
    }
}
