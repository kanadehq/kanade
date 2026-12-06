# Local Client lifecycle acceptance (SPEC 2.13.8.4 Tasks 6 and 8a)

See [macOS build and manual app acceptance](../crates/kanade-client/MACOS.md) for package validation and bundle smoke checks.

The deterministic coverage is independent of the operator's session:

| Acceptance boundary | Focused test |
| --- | --- |
| Logind-style session enumeration: matching UID, seated X11/Wayland, no selection with multiple candidates (including background sessions and other seats) | `ubuntu_gui::tests::enumeration_requires_one_seated_gui_session_of_the_uid` |
| UID/session identity, local active seat0, SSH/headless/background, multiple sessions, stale or conflicting lock evidence | `ubuntu_gui::tests::only_verified_local_unique_unlocked_sessions_allow_normal_start` and `session::tests` |
| Ubuntu prerequisites (`libwebkit2gtk-4.1-0`, `libgtk-3-0t64`, graphical runtime, GUI build) separate from automatic launch eligibility | `ubuntu_gui::tests::prerequisites_distinguish_manual_gui_from_automatic_session_policy` |
| User XDG entry shadows package entry, including disabled, corrupt and unreadable entries across replacement | `ubuntu_gui::tests::user_optout_survives_package_entry_replacement` |
| Explicit Quit is session-scoped, persistent opt-out is independent, closed update gate denies entry | `macos_lifecycle::tests::entrypoint_matrix_rechecks_gate_and_keeps_quit_separate_from_optout` (Apple Silicon only) |
| Manual startup alone clears Quit; emergency and notification activations retain it | `startup::only_manual_start_clears_quit_intent` and the native marker test above |

Outstanding real-host checks (use disposable test hosts and users):

- [ ] Apple Silicon macOS 14+: install and update the local pkg with a running
  Client; verify clean shutdown, package/receipt validation, rollback on a
  failed update, and hidden restoration only for the same eligible session.
- [ ] Repeat with locked screen, logout, fast user switching, SSH-only,
  explicit Quit and persistent opt-out; no automatic restore. Confirm manual
  start clears Quit but not opt-out; emergency activation does not clear Quit.
  If `CGSSessionScreenIsLocked` is absent, presence cannot seed its initial
  unlocked snapshot or restore even after an unlock event. Record this as
  history-only rather than treating the missing private key as unlocked.
- [ ] Ubuntu 24.04 x86_64 GNOME, both X11 and Wayland: verify logind and desktop
  lock evidence, seat and UID/session matching, login/logout, SSH/headless,
  multiple sessions, and manual GUI use despite automatic-start opt-out.
  Verify user `autostart/kanade-client.desktop` under `$XDG_CONFIG_HOME`
  (default `~/.config`) remains untouched during package replacement, including
  `Hidden=true` and `X-GNOME-Autostart-enabled=false`.

Ubuntu remains an exit-fast shim (exit status 1). WebKitGTK 4.1 GUI build,
native logind/desktop adapter, Linux package and login registration are not
provided. The Ubuntu checks above are passive policy inputs, not OS discovery
or a launcher; real desktop acceptance is blocked until those pieces exist.
Neither Task 6 nor Task 8a is fully accepted by these tests.
