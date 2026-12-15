# Offline Linux Admin CLI Acceptance Record (SPEC §2.13.8.4 / #1725 / #1730)

This record tracks the independent offline acceptance slice for the Linux `x86_64` and `aarch64` musl admin CLI installer implemented in merged PRs `#1761` and `#1765`.

## Scope and Trust Boundaries

- **Offline disposable roots only:** Production paths (`/usr/local/bin/kanade`, `/var/lib/kanade-agent/deploy/cli/`, `/run/kanade/deploy.lock`), existing hosts, capability advertising, `kanade deploy apply`, and existing deploy scripts are not modified or exercised.
- **試験専用の信頼設定:** 対象リリースに公式署名付き `package.manifest.json` はない。Rust は無改変のアーカイブを隔離した試験鍵で署名する（拒否試験は既存の installer 用 fixture、正のライフサイクル試験は `test-only-linux-cli-acceptance`）。公式 publisher trust や本番ロールアウトを検証するものではない。
- **完全性の照合範囲:** GitHub Releases API のタグ、資産名、`id`、`size`、`digest`（SHA-256）、`browser_download_url` と `state=uploaded` を照合した。Python と Rust は同じ固定ピンを読み、両方がアーカイブのサイズと SHA-256 を照合する。API はローカルでのハッシュ計算とは独立しているが、配布元と同じ GitHub の情報であり、公式署名やビルド来歴の証明ではない。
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

## 固定した公式リリース資産

[共通の固定ピン JSON](../scripts/ci/linux_cli_acceptance_pins.json) に、`v0.109.0` と `v0.109.1` の両 musl アーキテクチャについて、配布 URL・資産 ID・バイト数・SHA-256 を記録している。

## アーキテクチャ別の実行結果

| Scenario | `x86_64-unknown-linux-musl` | `aarch64-unknown-linux-musl` |
| --- | --- | --- |
| ローカル WSL2 x86_64 での API・アーカイブ照合（`v0.109.0`、`v0.109.1`） | 両方 `legacy-rejection` | 両方 `legacy-rejection` |
| ローカル WSL2 x86_64 での無改変資産のオフライン拒否 | 両方 `UnexpectedMember`。配置先・状態ディレクトリの作成なし、probe 呼び出しなし | 両方 `UnexpectedMember`。x86_64 上で aarch64 を対象に拒否のみを確認。配置先・状態ディレクトリの作成なし、probe 呼び出しなし |
| native Linux runner | **`not_run`** | **`not_run`** |
| Positive lifecycle: fresh install + real `--version` (`RealProbe` + direct invocation) | **`not_run`** — no two compliant published official releases exist | **`not_run`** — no two compliant published official releases exist; no native aarch64 runner executed |
| Positive lifecycle: same-version no-op (executable, receipt, and inodes unchanged) | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Positive lifecycle: update while old CLI stays running (`kanade job validate <fifo>`, `KANADE_NO_AUTOUPDATE=1`, `/proc/<pid>/exe` inode check, clean exit after swap) | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Positive lifecycle: interrupted update (`Fault::Crash` after receipt swap before commit) + recovery back to prior executable/receipt bytes & inodes + old `--version` + re-recovery no-op | **`not_run`** — blocked by missing compliant published releases | **`not_run`** — blocked by missing compliant published releases and native aarch64 leg |
| Emulated legs (`qemu-user`, etc.) | **`not_run`** (not substituted for native runners) | **`not_run`** (not substituted for native runners) |

ローカルの WSL2 は仮想化環境であり、native Linux runner での検証には数えない。aarch64 バイナリもエミュレータも起動していない。

## Repeatable Commands

Offline unit tests (no network, cross-platform):

```sh
python3 -m unittest -v scripts/ci/test_release_archive.py scripts/ci/test_linux_cli_acceptance.py
```

Linux 上で全資産を取得し、API の照合と installer の拒否確認を実行する。`run-installer` では既定・カスタムの固定ピンともに `--fetch-api` が必須で、GitHub Releases API で照合してから Rust に進む。`verify-pins` は `--api-dir` の保存済みレスポンスや固定ピンだけでも照合できるが、結果の `release_integrity` はそれぞれ `cached_api_metadata`、`pins_only` となり、直接照合した `github_release_api` とは区別される。

ネット接続が必要なのは資産取得と API 照合のみ。Rust は事前に依存を用意した状態で `cargo test --offline --locked` を使い、指定したテストが実際にちょうど 1 件実行され、成功した場合にだけその結果を記録する。

```sh
python3 scripts/ci/linux_cli_acceptance.py run-installer \
  --arch all \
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
