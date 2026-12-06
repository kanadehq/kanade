# macOS Client GUI (stage 2)

The production Client UI now builds on Apple Silicon for macOS 14 or later.
Windows retains its adapters and existing behavior; Linux and Intel macOS still
run the shim. This stage does not implement native notifications, URL registration
or full cold/warm deep-link handling, tray/close-to-hide, session launchers,
LaunchAgents, emergency fallback, pkg installation (see the package section
below: only an unsigned payload-only build artifact exists), deployment jobs or updates.

## Build a local app

On an Apple Silicon Mac with the pinned Rust toolchain, Xcode command-line tools,
Bun and Python 3.11+:

```sh
sh scripts/build-client-macos.sh
```

The script clears `TAURI_CONFIG`, `KANADE_CLIENT_DEMO` and `KANADE_CLIENT_DEMO_PORT`,
builds the SPA with the frozen lockfile, then builds the default `custom-protocol`
production binary with `MACOSX_DEPLOYMENT_TARGET=14.0`. It runs Python in isolated
mode (`-I`) with explicit UTF-8 I/O, checks `Cargo.toml`, `tauri.conf.json` and
`tauri.macos.conf.json` together, stages the bundle into a temporary directory with
normalized permissions (`0755`/`0644`) and cleared extended attributes, ad-hoc signs
and validates it, and replaces `target/aarch64-apple-darwin/release/bundle/macos/Kanade Client.app`
only after validation succeeds. If replacement fails, cleanup restores the
previous bundle or retains its backup in the staging directory if restoration
fails. It needs neither a Tauri CLI nor a Vite server. Do not use
`--no-default-features` for a production bundle. The repository-owned workflow
`client-macos.yml` uses the same script and runs Client KLP/policy/storage tests;
Windows checks compile and exercise native capability and shared policy regressions. The existing template CI is intact.

The stable identifier remains `com.yukimemi.kanade-client`; the macOS bundle name
is `Kanade Client`. Cargo and Tauri versions must match. `build.rs` synchronizes
the common Tauri version on supported native GUI hosts and checks the actual
application target before running the helper. `tauri.macos.conf.json` isolates
macOS settings from Windows. The local assembler uses these settings and also
includes third-party notices; it does not build an installer or publish anything.

Ad-hoc signing provides no trusted distribution or notarization. On a managed
test Mac, use the OS's app-specific approval flow if Gatekeeper blocks this
locally built app (Privacy & Security → Open Anyway, according to local policy).
Never disable Gatekeeper globally. Developer ID and notarization remain deferred.

## Build the test .pkg (packaging slice, no activation)

Requires Python 3.11+ (`tomllib`). Pure parser and fixture regressions run on any
OS; building or natively validating a real `.pkg` requires an Apple Silicon Mac
with Xcode command-line tools (`pkgbuild`, `productbuild`, `pkgutil`, `lsbom`,
`codesign`, `lipo`, `otool`, `xattr`).

```sh
# Build the app first, then package and validate (app_source="built"):
sh scripts/build-client-macos-pkg.sh

# Reuse an existing app bundle (app_source="reused"; source provenance unverified):
SKIP_APP_BUILD=1 sh scripts/build-client-macos-pkg.sh

# Standalone validation of an existing .pkg (optionally add --app <path> to compare bytes):
python3 -I scripts/ci/client_macos_pkg.py validate \
  --pkg target/client-macos-pkg/client/<version>/macos-aarch64-darwin14.pkg

# Pure parser/fixture regressions (and native synthetic-app pkg tests on Apple Silicon macOS):
python3 -I scripts/ci/test_client_macos_pkg.py
```

Output: `target/client-macos-pkg/client/<version>/macos-aarch64-darwin14.pkg`
(the shared `ArtifactIdentity` key `client/<version>/macos-aarch64-darwin14.pkg`)
plus `target/client-macos-pkg/build-record.json`. Packaging and full validation run
inside a temporary directory before publishing the `.pkg` and `build-record.json`.
If record replacement fails, the previous package is restored (or its backup
retained if restoration fails). The two file replacements are not a single
atomic operation; do not run concurrent builds or consume outputs during
publication. Abrupt process termination may require manual recovery.

`build-record.json` is a local build note, not a signed package manifest. It records
the `.pkg` `sha256` and `size`, canonical `payload_sha256` (matching Rust
`client_pkg::transaction::tree_digest`), `executable_sha256`,
`semantic_metadata_sha256`, `minimum_os`, `executable_min_os`, `source_commit`,
`source_dirty`, `app_source` (`built` / `reused` / `external`),
`app_provenance_guaranteed`, `tool_versions`, `reproducibility` scope flags, and
signing status (`installer_signature="none"`, `notarized=false`,
`gatekeeper_trusted=false`, `signed_manifest=false`). `source_commit` and
`source_dirty` describe the packaging checkout, not the app's verified source.
`app_provenance_guaranteed` is always `false`, including for `built` apps.

Only plain numeric `x.y.z` versions are accepted; workspace (`Cargo.toml`),
`tauri.conf.json`, `tauri.macos.conf.json`, `Info.plist`, package and component
versions and config invariants (`productName`, `minimumSystemVersion="14.0"`,
`signingIdentity="-"`) must agree. Identifiers are fixed: bundle
`com.yukimemi.kanade-client`, component `com.yukimemi.kanade-client.pkg`, product
`com.yukimemi.kanade-client.product`.

The package is a `productbuild` distribution around a `pkgbuild` component. It is
**payload-only**: exactly `/Applications/Kanade Client.app`, owned `root:wheel`
(directories and the executable `0755`, other files `0644`), non-relocatable, with no
scripts, LaunchAgent, session helper or resources. The distribution requires
arm64 and macOS 14.0+, local-system domain only.

### Reproducibility boundary

* **Guaranteed (same `.app` input):** Repeated packaging from the same `.app`
  input produces identical payload tree layout, file contents, normalized
  permissions (`0755`/`0644`), `root:wheel` ownership, and semantic installer
  metadata (`payload_sha256` and `semantic_metadata_sha256`).
* **Not guaranteed:** Byte-identical `.pkg` archives (archive timestamps,
  compression streams, `generator-version`, and build-host `com.apple.provenance`
  bytes can differ) and byte-identical `.app` rebuilds from the same Git commit.

### Validation contract

The Python validator matches the Rust structural contract in
`crates/kanade-agent/src/native_install/client_pkg/structure.rs` and
`crates/kanade-agent/src/native_install/macho.rs` and cross-checks the shared
metadata fixtures under `crates/kanade-agent/src/native_install/client_pkg/fixtures/`:

* **App and Mach-O:** Pure-Python header/load-command inspection enforces thin
  64-bit little-endian arm64 `MH_EXECUTE` with macOS `LC_BUILD_VERSION` `<= 14.0`
  (rejecting fat, 32-bit, non-arm64, dylib and legacy `LC_VERSION_MIN_MACOSX`-only
  images), alongside native `lipo`/`otool` dependency checks, production SPA /
  WebKit checks and strict ad-hoc `codesign` verification.
* **`Info.plist`:** UTF-8 XML plist required (binary plists and duplicate keys
  rejected) with exact required identity/version/minimum-OS string keys and no
  `CFBundleURLTypes`. Unrelated keys (including future lifecycle keys) are not
  blanket-rejected.
* **Archive and metadata:** Bounded XAR TOC parsing rejects overlapping byte
  ranges, `<signature>`, `<link>`, `<type>` attributes, extra members and unsafe
  paths before writing anything. Bounded gzip and odc cpio parsing validate paths,
  `root:wheel` ownership, modes, links, sizes, directory parents, Mach-O and
  `Info.plist` contents before restoration. Generated `Distribution` and
  `PackageInfo` are validated against strict element/attribute allowlists (distinct
  from the `Distribution` input template). `lsbom -p fmsUGc` verifies BOM paths,
  `root:wheel` ownership, modes, regular-file sizes and POSIX `cksum` values
  against the parsed cpio payload. Restored trees from both manual restoration and
  `pkgutil --expand-full` are checked for normalized modes, allowed xattrs,
  signatures and byte parity (with each other and, when `--app` is given, with
  the input app).
* **AppleDouble carriers:** `._*` carriers (build hosts may stamp
  `com.apple.provenance`) are accepted only in the observed 163-byte provenance
  carrier shape paired with an existing target (and matching BOM mode with zero
  BOM size/cksum), and never appear in the restored bundle.
* **Component policy:** `pkgbuild --analyze` must discover exactly the expected
  one app; its component plist is retained with the explicit replacement and
  non-relocation policy.

### Signing boundary

The app is ad-hoc signed; the **package is unsigned** (`pkgutil --check-signature`
reports no signature). An ad-hoc app signature does not make the pkg
Gatekeeper-trusted. Developer ID Application/Installer signing and notarization
are deferred and need paid credentials; nothing re-signs on the target and
Gatekeeper/quarantine are never disabled globally. Publishing as a release asset
needs upstream (kata-managed) release-workflow work; this repo only uploads a
7-day CI artifact from `client-macos.yml` and does not edit managed workflows.

### Ownership contract for the later typed agent handler

* Install target is fixed: `/Applications/Kanade Client.app`; receipt id
  `com.yukimemi.kanade-client.pkg`.
* The pkg cannot protect an unmanaged bundle: the installer's overwrite/version
  settings are explicit (`BundleOverwriteAction=upgrade`, version check off so an
  operator can reinstall an older version) but do not stop replacement of a
  foreign app with the same identifier. The handler must first compare receipt,
  bundle identifier, `Info.plist` and managed ownership, and refuse implicit
  takeover of any unmanaged or differently-identified bundle.
* Uninstall (later) removes only a verified managed bundle and its receipt. It
  must preserve every user's `Library/Application Support/Kanade/Client`,
  `Library/Logs/Kanade/Client`, caches and UI state, must not walk home
  directories, and must not stop or launch GUI sessions on its own.
* Verification after install reads the receipt and `Info.plist` version back.

### Not done (acceptance prerequisites)

* **Same-commit `.app` rebuild reproducibility:** Not verified or claimed; only
  payload and semantic metadata reproducibility from the same `.app` input is
  covered here.
* **Automatic login startup is not implemented:** The local update lifecycle
  now includes a launch gate, session-presence helper, independent opt-out
  and Quit markers, rollback and conditional restoration. It does not install
  a LaunchAgent or enable login start for all GUI users (SPEC 2.11.7.4).
* **Clean macOS 14 acceptance not run:** Real `installer` execution and receipt
  generation on a clean macOS 14 hardware/VM host, Gatekeeper behavior, GUI
  session, KLP against an installed agent, update/uninstall and session/opt-out
  remain pending. CI and `test_client_macos_pkg.py` check package structure only;
  native skips on non-macOS hosts are unverified.
* **Signed distribution and release publication:** Developer ID Application and
  Installer signing, notarization, and release asset publication (requiring
  upstream kata-managed workflow updates) remain deferred.
* **Linux Client packaging parity:** Ubuntu 24.04 x86_64 GUI and `.deb` packaging
  remain separate prerequisites (SPEC Task 8a / 8b). Issue #1729 remains open
  until full packaging and release parity is verified.

## Runtime boundaries

The existing connection supervisor and KLP client use the agent's Unix socket;
no NATS credentials or new transport is introduced. Manual startup shows the UI.
`--tray`, `--show-notification <id>` and `--resurface` start hidden using the shared
policy. The existing single-instance plugin forwards a repeated manual launch
to show the running window and keeps repeated hidden modes hidden. No stronger
UID/session instance contract or URL-open event queue is claimed in this stage.

No macOS notification plugin is registered or granted permissions. The Rust
capability command returns history-only using unknown shared session facts; the
SPA waits for it before considering automatic notifications and skips permission
requests, native toast calls and failure-driven reveals. The unavailable native
command returns an error as a backstop. Manual navigation, history, read/ack and
jobs continue through KLP independently of notification eligibility.

Account home comes from `getpwuid_r(geteuid())`, never inherited HOME. The macOS
storage adapter uses the shared Library paths and ownership policy, with pinned
directory descriptors, `O_NOFOLLOW`, 0700 private directories and 0600 regular
single-link files. Existing foreign ownership or unsafe modes are rejected,
not repaired or adopted. Logs go to `Library/Logs/Kanade/Client/client.log`;
size goes to `Library/Application Support/Kanade/Client/window-size.json` under
the resolved account home. Missing, corrupt or unwritable state never blocks GUI
startup; save/restore failures warn. Only logical dimensions are persisted.
Sizes use an atomic descriptor-relative temp-file rename. WKWebView uses an ephemeral datastore,
so no persistent WebKit data escapes into unmanaged identifier directories.
The SPA stores only its theme preference in localStorage; on macOS that choice
is session-only and the next launch follows the system theme. Cache removal loses
no read/ack state, which stays authoritative in the agent.
Log rotation and persistent WebKit storage remain later operational work.

## Manual acceptance (requires a GUI session and a running agent)

Use the locally built app in its build directory; do not replace an installed
application, restart the agent or run two test sessions against an existing
Client. Test only when the operator's Client is not already running, because
the stable identity and existing single-instance guard intentionally overlap.

```sh
open 'target/aarch64-apple-darwin/release/bundle/macos/Kanade Client.app'
# After quitting that test instance:
open 'target/aarch64-apple-darwin/release/bundle/macos/Kanade Client.app' --args --tray
```

With no Vite process listening, confirm the actual WKWebView shows the production
UI, KLP connects, notification history loads, and read/ack changes survive a
relaunch. Resize, quit and relaunch to verify logical size restoration. Confirm
manual startup is visible and each hidden mode stays hidden even with incoming
notifications or a failed toast capability. A repeated hidden launch must exit
promptly without revealing the first window; repeated manual launch should show
it. Quit only the test instance. Verify private file modes and retry with corrupt
or unwritable size state. Confirm cache deletion does not remove window size or
agent history. Test on macOS 14 itself before claiming minimum-OS acceptance;
a newer build host plus a deployment-target check does not prove that acceptance.

CI validates compilation and bundle structure, not a real GUI session, KLP access
to an installed agent, Gatekeeper approval, notification delivery or fleet rollout.

## Local Client lifecycle acceptance (SPEC 2.13.8.4 Tasks 6 and 8a)

The deterministic coverage is independent of the operator's session:

| Acceptance boundary | Focused test |
| --- | --- |
| UID/session identity, local active seat0, SSH/headless/background, multiple sessions, stale or conflicting lock evidence | `ubuntu_gui::tests::only_verified_local_unique_unlocked_sessions_allow_normal_start` and `session::tests` |
| Ubuntu prerequisites separate from automatic launch eligibility | `ubuntu_gui::tests::prerequisites_distinguish_manual_gui_from_automatic_session_policy` |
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
