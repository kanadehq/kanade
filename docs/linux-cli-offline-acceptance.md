# Offline Linux Admin CLI Acceptance Record (SPEC §2.13.8.4 / #1725 / #1730)

This record tracks the independent offline acceptance slice for the Linux `x86_64` and `aarch64` musl admin CLI installer implemented in merged PRs `#1761` and `#1765`.

## Scope and Trust Boundaries

- **Offline disposable roots only:** This record covers the offline entry points. The opt-in Agent path that works in the production roots (#1726) is described in [deployment-artifact-delivery.md](deployment-artifact-delivery.md). Production paths (`/usr/local/bin/kanade`, `/var/lib/kanade-agent/deploy/cli/`, `/run/kanade/deploy.lock`), existing hosts, capability advertising, `kanade deploy apply`, and existing deploy scripts are not modified or exercised.
- **試験専用の信頼設定:** 対象リリースに公式署名付き `package.manifest.json` はない。Rust は無改変のアーカイブを隔離した試験鍵で署名する（拒否試験は既存の installer 用 fixture、正のライフサイクル試験は `test-only-linux-cli-acceptance`）。公式 publisher trust や本番ロールアウトを検証するものではない。
- **完全性の照合範囲:** GitHub Releases API のタグ、資産名、`id`、`size`、`digest`（SHA-256）、`browser_download_url` と `state=uploaded` を照合した。Python と Rust は同じ固定ピンを読み、両方がアーカイブのサイズと SHA-256 を照合する。API はローカルでのハッシュ計算とは独立しているが、配布元と同じ GitHub の情報であり、公式署名やビルド来歴の証明ではない。
- **Interruption boundary:** Interrupted-update recovery uses deterministic `Fault::Crash` injection at `Point::AfterPhase(Phase::ReceiptWritten)` (after both executable and receipt swap, before commit). That verifies transaction interruption recovery, **not** real `SIGKILL` or power-loss behavior.
- **Strict archive contract preserved:** Published tarballs are never repackaged, archive admission is never relaxed, and unpublished GitHub Actions build artifacts are never substituted for published official releases.

## Upstream and Release Reconciliation

- The pinned base `30e0a7a2df8e92c59f967395b2c4c03e6751b54e` contains [#1768](https://github.com/kanadehq/kanade/pull/1768) (`16dc5168052447174301bc75e0a0f5aee001e312`). None of the 12 open PRs at reconciliation duplicated this acceptance.
- [v0.112.4](https://github.com/kanadehq/kanade/releases/tag/v0.112.4) and [v0.112.5](https://github.com/kanadehq/kanade/releases/tag/v0.112.5) each list both expected musl tarballs as `uploaded` in the Releases API. The [separate lifecycle pins](../scripts/ci/linux_cli_acceptance_lifecycle_pins.json) record those four asset identities, URLs, sizes, and SHA-256 digests. The [v0.112.4](https://github.com/kanadehq/kanade/actions/runs/50456453359) and [v0.112.5](https://github.com/kanadehq/kanade/actions/runs/50458437769) release runs are publication evidence, not installer acceptance runs.

### Historical release availability and legacy rejection (#1768)

- **Historical base commit:** `79099e6ed68eaffd8570ccff09dd93c7bbd49824` (`chore: release v0.112.2 (#1766)`, building on `#1761` `fc9b8704` and `#1765` `dfb01580`).
- **Open PRs checked:** 12 open PRs (`#1767`, `#1678`, `#1622`, `#1598`, `#1468`, `#1427`, and 6 Renovate PRs); none implement or conflict with offline Linux admin CLI release acceptance.
- **Published GitHub Releases checked:**
  - `v0.109.2` through `v0.112.2` (including `v0.112.1` run `https://github.com/kanadehq/kanade/actions/runs/49143963492` and `v0.112.2` run `https://github.com/kanadehq/kanade/actions/runs/49419206481`, both `conclusion: failure`): `build x86_64-pc-windows-msvc` failed in `release.yml`, skipping `github release`. Only the four `.cdx.json` SBOM assets from `release-extras.yml` were published; zero Linux CLI tarballs exist on those releases.
  - Most recent releases with actually published official Linux musl CLI tarballs: `v0.109.0` (`https://github.com/kanadehq/kanade/actions/runs/46187905577`) and `v0.109.1` (`https://github.com/kanadehq/kanade/actions/runs/46568685614`).
  - Both `v0.109.0` and `v0.109.1` predate `c7433d7e` (`#1750`, bare archive members) and `d9fa6aad` (`#1752`, strict bare-member validation). Their tarballs contain legacy target-suffixed members (`kanade-x86_64-unknown-linux-musl` / `kanade-aarch64-unknown-linux-musl`), not the bare `kanade` member required by `scripts/ci/release_archive.py` and `crates/kanade-agent/src/native_install/archive.rs`.
  - At that baseline, no published releases satisfied the bare `kanade` contract. The `v0.109.0`/`v0.109.1` results below remain rejection-only evidence; the default pins have not changed.

## 固定した公式リリース資産

[共通の固定ピン JSON](../scripts/ci/linux_cli_acceptance_pins.json) に、`v0.109.0` と `v0.109.1` の両 musl アーキテクチャについて、配布 URL・資産 ID・バイト数・SHA-256 を記録している。

## アーキテクチャ別の実行結果

| Scenario | `x86_64-unknown-linux-musl` | `aarch64-unknown-linux-musl` |
| --- | --- | --- |
| ローカル WSL2 x86_64 での API・アーカイブ照合（`v0.109.0`、`v0.109.1`） | 両方 `legacy-rejection` | 両方 `legacy-rejection` |
| ローカル WSL2 x86_64 での無改変資産のオフライン拒否 | 両方 `UnexpectedMember`。配置先・状態ディレクトリの作成なし、probe 呼び出しなし | 両方 `UnexpectedMember`。x86_64 上で aarch64 を対象に拒否のみを確認。配置先・状態ディレクトリの作成なし、probe 呼び出しなし |
| Matching Linux runner (legacy rejection) | **`not_run`** | **`not_run`** |

ローカルの WSL2 は仮想化環境であり、native Linux runner での検証には数えない。aarch64 バイナリもエミュレータも起動していない。

## Positive lifecycle: v0.112.4 → v0.112.5

[PR #1773, successful run attempt 1](https://github.com/kanadehq/kanade/actions/runs/50475547711/attempts/1) tested merge SHA `9d57501a53ac555c3805ff0de03da8d27a2120d7` (PR head `fd0e1e80c695ca0c8022a03b22a8050980c0a324`). Both jobs verified the unmodified archives against the live Releases API and the pinned sizes and SHA-256 digests. Each selected Rust test finished with `1 passed; 0 failed; 0 ignored` and reported all five markers below.

| Target | Matching GitHub-hosted Linux VM | Result | Job and evidence |
| --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | `ubuntu-latest` (`uname -m`: `x86_64`) | **`pass`** — `passed_test_only_trust` | [Job](https://github.com/kanadehq/kanade/actions/runs/50475547711/job/155746031764) · [Evidence artifact](https://github.com/kanadehq/kanade/actions/runs/50475547711/artifacts/17304199031) (`runner.json`, `lifecycle.json`, `installer.log`) |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` (`uname -m`: `aarch64`) | **`pass`** — `passed_test_only_trust` | [Job](https://github.com/kanadehq/kanade/actions/runs/50475547711/job/155746031469) · [Evidence artifact](https://github.com/kanadehq/kanade/actions/runs/50475547711/artifacts/17304911415) (`runner.json`, `lifecycle.json`, `installer.log`) |

### Earlier failed attempt

| Target | Matching GitHub-hosted Linux VM | Result | Job and evidence |
| --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | `ubuntu-latest` (`uname -m`: `x86_64`) | **`fail`** — fresh install rejected the deploy path ACL; real version, no-op, live update, and interruption/recovery not reached | [Job](https://github.com/kanadehq/kanade/actions/runs/50465420312/job/155719388523) · [Evidence artifact](https://github.com/kanadehq/kanade/actions/runs/50465420312/artifacts/17301397572) (`runner.json`, `installer.log`; no `lifecycle.json`) |
| `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` (`uname -m`: `aarch64`) | **`fail`** — fresh install rejected the deploy path ACL; real version, no-op, live update, and interruption/recovery not reached | [Job](https://github.com/kanadehq/kanade/actions/runs/50465420312/job/155719388801) · [Evidence artifact](https://github.com/kanadehq/kanade/actions/runs/50465420312/artifacts/17301815836) (`runner.json`, `installer.log`; no `lifecycle.json`) |

Both failures are from [PR #1773, earlier run attempt 2](https://github.com/kanadehq/kanade/actions/runs/50465420312/attempts/2): tested merge SHA `ea97ee884e5a3261531ee6e86104bd7faf4e12f2`, PR head `c2c8fcde25378ca9726cf6ec3c6d72f41592f993`. Both Rust tests stopped before emitting any success marker with `UnsafeRoot("deploy directory: unsafe POSIX access or default ACL on the install path")`. The initial workflow used `RUNNER_TEMP` for the test roots; the passing run used a private directory directly under `/tmp`, without changing installer admission or runner ACLs.

### Evidence interpretation

Before the hosted runs, `verify-pins --arch all --download --fetch-api` on Windows matched all four unmodified downloads to the live Releases API and admitted each single bare `kanade` member. That preflight reported `positive_lifecycle_status: not_run`; it did not run Rust or either CLI.

The [path-filtered PR workflow](../.github/workflows/linux-cli-offline-acceptance.yml) provides the pre-merge run path. Do not count queueing or a successful release-build job as acceptance. For each new run, record each leg independently: link the run, job and evidence artifact and copy the tested SHA and measured `uname -m` from `runner.json`. A passing leg also has `lifecycle.json`; for a failed leg, cite the failing step or assertion and distinguish it from stages not reached (`installer.log` retains Cargo output when the installer step ran).

These are matching-architecture Linux VMs, not bare metal, WSL2 or CPU emulation. No WSL2 or emulated positive leg was substituted. The positive result is `passed_test_only_trust` only when the selected Rust test passes exactly once and reports these five markers in order:

| Marker | Evidence |
| --- | --- |
| `fresh_install` | Unmodified old release installed with verified executable, receipt, ownership and mode. |
| `real_version` | Direct `kanade --version` runs and reports `kanade 0.112.4`; the installer also uses its real probe. |
| `same_version_noop` | Same-version install leaves executable and receipt bytes and inodes unchanged. |
| `update_running_old_cli` | The new release reports `kanade 0.112.5`. The old CLI blocks on `job validate <fifo>` with auto-update disabled, remains on its original `/proc/<pid>/exe` inode through the swap, and exits successfully after receiving the manifest. |
| `receipt_swap_interruption_recovery` | Injected interruption leaves the verified new executable and receipt in place. Recovery after revoking the test publisher restores the verified prior pair's bytes, inodes and old version; repeated recovery is a no-op. |

## Repeatable Commands

Offline unit tests (no network, cross-platform):

```sh
python3 -m unittest -v scripts/ci/test_release_archive.py scripts/ci/test_linux_cli_acceptance.py
```

Linux 上で全資産を取得し、API の照合と installer の拒否確認を実行する。`run-installer` では既定・カスタムの固定ピンともに `--fetch-api` が必須で、GitHub Releases API で照合してから Rust に進む。`verify-pins` は `--api-dir` の保存済みレスポンスや固定ピンだけでも照合できるが、結果の `release_integrity` はそれぞれ `cached_api_metadata`、`pins_only` となり、直接照合した `github_release_api` とは区別される。

ネット接続を使う準備は、Cargo の依存取得、資産取得、API 照合まで。Rust は事前に依存を用意した状態で `cargo test --offline --locked` を使い、指定したテストが実際にちょうど 1 件実行され、成功した場合にだけその結果を記録する。

```sh
python3 scripts/ci/linux_cli_acceptance.py run-installer \
  --arch all \
  --cache-dir /tmp/kanade-release-cache \
  --download \
  --fetch-api
```

On each matching Linux architecture, use the positive pins explicitly. Downloaded bytes are checked with the existing strict archive reader before the Rust harness runs. Use a private temporary directory under `/tmp` with no extended access or default ACLs in its ancestry:

```sh
cargo fetch --locked
scratch=$(mktemp -d /tmp/kanade-cli-acceptance.XXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
TMPDIR="$scratch" python3 scripts/ci/linux_cli_acceptance.py run-installer \
  --pins-file scripts/ci/linux_cli_acceptance_lifecycle_pins.json \
  --arch "$(uname -m)" \
  --mode lifecycle \
  --cache-dir "$scratch/cache" \
  --download \
  --fetch-api
```
