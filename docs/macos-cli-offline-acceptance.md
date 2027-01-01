# Offline macOS Admin CLI Acceptance (SPEC §2.13.8.4 / #1726 / #1730)

The pinned main snapshot `62fa1347c6e0ff7c953fc8a0f73ec2a6dc70acb1` contains the macOS installer foundation from [#1653](https://github.com/kanadehq/kanade/pull/1653), plus the [Linux](https://github.com/kanadehq/kanade/pull/1773) and [Windows](https://github.com/kanadehq/kanade/pull/1776) acceptance harnesses. No open PR duplicated the macOS admin CLI work at reconciliation. [#1678](https://github.com/kanadehq/kanade/pull/1678) concerns the desktop Client lifecycle and is out of scope, as is `.pkg` work.

The [release pins](../scripts/ci/macos_cli_acceptance_pins.json) identify the original v0.112.4 and v0.112.5 `kanade-aarch64-apple-darwin.tar.gz` assets by tag, name, URL, asset ID, byte count and SHA-256. Preparation checks live GitHub Releases API metadata and rehashes the archive even on a cache hit. It reads the single canonical regular executable `kanade` without extracting arbitrary paths. The native installer independently admits the unchanged archive and checks the thin arm64 Mach-O; the real `--version` probe runs from the installed path.

The workstation preflight matched both original downloads, and a second pass matched both cache hits. The canonical `kanade` member measured 20,035,888 bytes (`4125febd7e7c342ede85d25d8f80067cd775e335e3c84c11d889b72042b9a726`) for v0.112.4 and 20,032,272 bytes (`2268315c9f3a27387e76b8b5f0d38050a893716757a8b2d4dd2bab6e8e8f79bf`) for v0.112.5. No released executable was started during preflight.

## Lifecycle and evidence status

| Scenario | Required observation | Hosted result |
| --- | --- | --- |
| `fresh_install` | Verified v0.112.4 executable and receipt; installed CLI reports `kanade 0.112.4`. | `passed` |
| `same_version_noop` | Verified no-op; executable and receipt bytes and inodes unchanged. | `passed` |
| `update_running_old_cli` | Old CLI opens a FIFO for offline `job validate` with auto-update disabled. `proc_pidinfo` shows the same child still maps the old executable device/inode after the swap. The new pair and actual v0.112.5 version are verified, then the old CLI finishes successfully on valid FIFO input. | `passed` |
| `interrupt_rollback` | In a separate root, inject `EIO` at `BeforePhase(Committed)`, after receipt read-back and the persisted `ReceiptWritten` phase. Inject `Fault::Crash` at `AfterPhase(RollingBack)`, before restoring either file. The journal is `RollingBack` and the live pair is still v0.112.5. | `passed` |
| `recover_prior_pair` | A new unhooked installer given the verified old release finishes `RolledBack` and returns a recovery-bearing `NoOp`. The old executable hash and actual v0.112.4 version match, and the receipt is byte-exact. Restored inode identity is not required. | `passed` |

On verification [PR #1778](https://github.com/kanadehq/kanade/pull/1778), [run 50584861843, attempt 1](https://github.com/kanadehq/kanade/actions/runs/50584861843/attempts/1) verified both release archives and passed one exact lifecycle test on GitHub-hosted macOS 15.8.3 (Darwin, native arm64, no Rosetta). The [job](https://github.com/kanadehq/kanade/actions/runs/50584861843/job/156085793042) tested checkout `39a8b33921f4021abc97d35f7fb7f8fd8d14fc95` at PR head `d7edac2f1f2808aaeb4fd60e72416779a4590a26`. The [artifact](https://github.com/kanadehq/kanade/actions/runs/50584861843/artifacts/17348714783) records `passed_test_only_trust` and the five individual results above.

The previous [run 50581919543, attempt 2](https://github.com/kanadehq/kanade/actions/runs/50581919543/attempts/2) matched both release archives, but its [job](https://github.com/kanadehq/kanade/actions/runs/50581919543/job/156081377836) stopped at Rust compilation (`E0599`). Its [artifact](https://github.com/kanadehq/kanade/actions/runs/50581919543/artifacts/17348244243) records `not_run` for all five scenarios.

## Run and record

Use the workflow on the verification PR, or run the driver on an explicitly authorized, disposable native Apple Silicon macOS runner. Do not use a production host or the installed operator CLI. The driver records Darwin, native `arm64`, the measured macOS version, and rejects Rosetta. It fetches locked dependencies and verifies assets before running the exact ignored test with offline Cargo and macOS network denial. GitHub API tokens are not passed to Cargo or the CLI. The installer uses owner-only disposable roots and a local trust store with fixture signatures and keys. GitHub release metadata is not a publisher signature or independent build provenance.

```sh
python3 scripts/ci/macos_cli_acceptance.py run-installer --disposable-runner --download \
  --cache-dir "$TMPDIR/kanade-release-cache" --evidence-dir "$TMPDIR/kanade-cli-evidence"
```

Use a new evidence directory for each attempt. `verify-pins` runs only the live API and archive checks; it never executes the CLI or changes lifecycle status from `not_run`. A cache can avoid downloads but not the API check or byte verification.

Retain `runner.json`, `lifecycle.json`, `dependencies.log`, and `installer.log` from the attempt-specific artifact. Record the tested checkout and PR head SHA, run attempt, run/job links, artifact link, and each scenario outcome, including any failure or unreached case. A hosted pass is evidence only for this offline installer on that runner under test-only publisher trust with a synthetic interruption. It is not production rollout, official signed-manifest acceptance, root-owned production layout validation, or actual process death, system crash or power loss.
