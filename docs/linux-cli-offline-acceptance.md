# Offline Linux Admin CLI Acceptance Record (SPEC §2.13.8.4 / #1725 / #1730)

This record tracks the independent offline acceptance slice for the Linux `x86_64` and `aarch64` musl admin CLI installer implemented in merged PRs `#1761` and `#1765`.

## Scope and Trust Boundaries

- **Offline disposable roots only:** Production paths (`/usr/local/bin/kanade`, `/var/lib/kanade-agent/deploy/cli/`, `/run/kanade/deploy.lock`), existing hosts, capability advertising, `kanade deploy apply`, and existing deploy scripts are not modified or exercised.
- **Test-only trust fixture:** Official Kanade signed `package.manifest.json` artifacts are not published yet. The Rust harness (`crates/kanade-agent/src/native_install/linux_cli_acceptance.rs`) signs the **unchanged** archive bytes with an isolated, test-only Ed25519 key pair (`trust_set_id = "test-only-linux-cli-acceptance"`). Passing tests with this fixture verifies offline installer mechanics only — **not** official publisher trust or production rollout acceptance.
- **Integrity evidence boundary:** Downloaded release bytes are verified against pinned metadata and live GitHub Releases API asset metadata (`id`, `size`, `digest: sha256:...`, `browser_download_url`). While separate from local hashing, this metadata comes from the same GitHub distribution origin and is **not** an official Kanade publisher signature or build-provenance proof.
- **Interruption boundary:** Interrupted-update recovery uses deterministic `Fault::Crash` injection at `Point::AfterPhase(Phase::ReceiptWritten)` (after both executable and receipt swap, before commit). That verifies transaction interruption recovery, **not** real `SIGKILL` or power-loss behavior.
- **Strict archive contract preserved:** Published tarballs are never repackaged, archive admission is never relaxed, and unpublished GitHub Actions build artifacts are never substituted for published official releases.

## Upstream and Release Reconciliation

- **Base commit verified:** `79099e6ed68eaffd8570ccff09dd93c7bbd49824` (`chore: release v0.112.2 (#1766)`, building on `#1761` `fc9b8704` and `#1765` `dfb01580`).
- **Open PRs checked:** 12 open PRs (`#1767`, `#1678`, `#1622`, `#1598`, `#1468`, `#1427`, and 6 Renovate PRs); none implement or conflict with offline Linux admin CLI release acceptance.
- **Published GitHub Releases checked:**
  - `v0.109.2` through `v0.112.2` (including `v0.112.1` run `https://github.com/kanadehq/kanade/actions/runs/49143963492` and `v0.112.2` run `https://github.com/kanadehq/kanade/actions/runs/49419206481`, both `conclusion: failure`): `build x86_64-pc-windows-msvc` failed in `release.yml`, skipping `github release`. Only the four `.cdx.json` SBOM assets from `release-extras.yml` were published; zero Linux CLI tarballs exist on those releases.
  - Most recent releases with actually published official Linux musl CLI tarballs: `v0.109.0` (`https://github.com/kanadehq/kanade/actions/runs/46187905577`) and `v0.109.1` (`https://github.com/kanadehq/kanade/actions/runs/46568685614`).
  - Both `v0.109.0` and `v0.109.1` predate `c7433d7e` (`#1750`, bare archive members) and `d9fa6aad` (`#1752`, strict bare-member validation). Their tarballs contain legacy target-suffixed members (`kanade-x86_64-unknown-linux-musl` / `kanade-aarch64-unknown-linux-musl`), not the bare `kanade` member required by `scripts/ci/release_archive.py` and `crates/kanade-agent/src/native_install/archive.rs`.
  - Consequently, **zero** published official GitHub Releases currently satisfy the bare `kanade` contract. `v0.109.0` and `v0.109.1` are used strictly as unmodified legacy rejection evidence, and positive lifecycle acceptance remains `not_run` on both architectures until two compliant official releases publish.

## Pinned Official Release Assets

| Tag | Arch | Asset ID | Size (bytes) | SHA-256 (verified vs GitHub Releases API `digest`) | Observed tar member | `release_archive.py` (`kanade`) |
| --- | --- | ---: | ---: | --- | --- | --- |
| `v0.109.0` | `x86_64` | `805995881` | `8242799` | `c8856da17ba60bf758b4d8737500d75dc544f982651f682e07020e9b4afc96f3` | `kanade-x86_64-unknown-linux-musl` | Rejected (member mismatch) |
| `v0.109.1` | `x86_64` | `815655551` | `8242557` | `0f07eff5bc8425da75a2cd947690bceeb86e92f18638c05b32c71a35d8b78abd` | `kanade-x86_64-unknown-linux-musl` | Rejected (member mismatch) |
| `v0.109.0` | `aarch64` | `805995892` | `7859111` | `ff2916f37fbe63b7b1a9f26a153ad32b5e42cad11c7757ef4503a791507ba0e4` | `kanade-aarch64-unknown-linux-musl` | Rejected (member mismatch) |
| `v0.109.1` | `aarch64` | `815655555` | `7859445` | `b1b002c5ef7ef0d9c00fc2e7a3ae0f4c9ffc8d7563262b05d4c280ba2ca530df` | `kanade-aarch64-unknown-linux-musl` | Rejected (member mismatch) |

Pinned source URLs:

- `https://github.com/kanadehq/kanade/releases/download/v0.109.0/kanade-x86_64-unknown-linux-musl.tar.gz`
- `https://github.com/kanadehq/kanade/releases/download/v0.109.1/kanade-x86_64-unknown-linux-musl.tar.gz`
- `https://github.com/kanadehq/kanade/releases/download/v0.109.0/kanade-aarch64-unknown-linux-musl.tar.gz`
- `https://github.com/kanadehq/kanade/releases/download/v0.109.1/kanade-aarch64-unknown-linux-musl.tar.gz`

## Per-Architecture Execution Summary

| Scenario | `x86_64-unknown-linux-musl` | `aarch64-unknown-linux-musl` |
| --- | --- | --- |
| Release pin + GitHub Releases API metadata + `release_archive.py` strict check (`v0.109.0`, `v0.109.1`) | `native` (Linux x86_64): **passed** (bytes match API `id`/`size`/`digest`/`url`; both classified `legacy-rejection`) | Verified on Linux x86_64 (API/archive inspection only; native aarch64 runner `not_run`): bytes match API `id`/`size`/`digest`/`url`; both classified `legacy-rejection` |
| Offline installer rejection of unmodified legacy tarballs (`v0.109.0`, `v0.109.1`; test-only trust fixture) | `native` (Linux x86_64, `Installer::new_linux`): **passed** (`UnexpectedMember("kanade-x86_64-unknown-linux-musl")`; no executable, receipt, or deploy dir created) | Native aarch64 runner: **`not_run`**. Cross-host inspection on Linux x86_64 (`Installer::for_target(..., LinuxArm64)`): rejected with `UnexpectedMember("kanade-aarch64-unknown-linux-musl")`; no writes |
| Positive lifecycle: fresh install + real `--version` (`RealProbe` + direct invocation) | **`not_run`** — no two compliant published official releases exist | **`not_run`** — no two compliant published official releases exist; no native aarch64 runner executed |
| Positive lifecycle: same-version no-op (executable, receipt, and inodes unchanged) | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Positive lifecycle: update while old CLI stays running (`kanade job validate <fifo>`, `KANADE_NO_AUTOUPDATE=1`, `/proc/<pid>/exe` inode check, clean exit after swap) | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Positive lifecycle: interrupted update (`Fault::Crash` after receipt swap before commit) + recovery back to prior executable/receipt bytes & inodes + old `--version` + re-recovery no-op | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Emulated legs (`qemu-user`, etc.) | **`not_run`** (not substituted for native runners) | **`not_run`** (not substituted for native runners) |

## Repeatable Commands

Offline unit tests (no network, cross-platform):

```sh
python3 -m unittest -v scripts/ci/test_release_archive.py scripts/ci/test_linux_cli_acceptance.py
```

Verify pinned legacy official tarballs against GitHub Releases API and run the offline Linux installer rejection check (on a Linux host):

```sh
python3 scripts/ci/linux_cli_acceptance.py run-installer \
  --arch x86_64 \
  --cache-dir /tmp/kanade-release-cache \
  --download \
  --fetch-api
```

Once two distinct official GitHub Releases publish Linux musl CLI tarballs with the bare `kanade` member, write their pinned metadata (`tag`, `version`, `arch`, `asset_name`, `url`, `asset_id`, `size`, `sha256`) to a JSON file and run on each native Linux architecture (`x86_64` on `ubuntu-latest`, `aarch64` on `ubuntu-24.04-arm`):

```sh
python3 scripts/ci/linux_cli_acceptance.py run-installer \
  --pins-file /path/to/compliant-pins.json \
  --arch "$(uname -m)" \
  --mode lifecycle \
  --cache-dir /tmp/kanade-release-cache \
  --download \
  --fetch-api
```
