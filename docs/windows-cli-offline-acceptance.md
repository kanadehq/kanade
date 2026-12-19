# Offline Windows Admin CLI Acceptance (SPEC §2.13.8.4 / #1725 / #1730)

## Reconciliation and evidence

The pinned main snapshot `eccfd510e849d209f108ca6fc7f4bb1d6c8143f4` contains the Windows installer and fixes from [#1756](https://github.com/kanadehq/kanade/pull/1756), [#1757](https://github.com/kanadehq/kanade/pull/1757) and [#1759](https://github.com/kanadehq/kanade/pull/1759), and the separate [Linux acceptance record](linux-cli-offline-acceptance.md) from [#1773](https://github.com/kanadehq/kanade/pull/1773). No open PR duplicated the Windows acceptance slice at reconciliation.

| Check | Environment and result |
| --- | --- |
| Official release preflight | Windows `10.0.26300`, native AMD64 workstation; both original ZIPs matched the live GitHub Releases API and local full-size/SHA-256 pins. Both contain a single regular, canonical `kanade.exe` with an AMD64 PE32+ header. No released executable was run on this workstation. |
| Existing installer fixtures and pipe handshake | 45 focused Rust tests passed on the workstation, including the metadata-open/read distinction. The official-release lifecycle test was ignored in this run. |
| Offline installer lifecycle | **`not_run`** — no authorized disposable native AMD64 Windows runner was available for a direct run. The hosted workflow runs only on `pull_request`, and the candidate had no published branch or verification PR at handoff. No acceptance run, job or artifact URL exists. |
+
+**Operator handoff:** Publish a non-landing verification PR from local branch `magi/31fa/A`, containing acceptance harness commit `713e0d9b31b0472177aeaf3f7f1e8e32c588147a`, against `main`. Leave the PR unmerged. The PR triggers **Offline CLI lifecycle (Windows x86_64)** on `windows-latest`; there is no manual dispatch trigger. Once the job finishes, record its actual outcome, tested checkout SHA, and run/job/artifact URLs below. The handoff itself does not count as acceptance.

The [ZIP pins](../scripts/ci/windows_cli_acceptance_pins.json) record the official download URLs, IDs, byte lengths and SHA-256 digests. The release runs for [v0.112.4](https://github.com/kanadehq/kanade/actions/runs/50456453359) and [v0.112.5](https://github.com/kanadehq/kanade/actions/runs/50458437769) are publication evidence, not acceptance jobs. The preflight also measured these member hashes:

| Release | GitHub asset ID | ZIP bytes | `kanade.exe` SHA-256 (18,770,944 bytes each) |
| --- | ---: | ---: | --- |
| [v0.112.4](https://github.com/kanadehq/kanade/releases/tag/v0.112.4) | 904843640 | 6,886,084 | `b3994b6debee3cd24d3aa35dc37b8aa2d8a8e6544a3e60928aa8773236224513` |
| [v0.112.5](https://github.com/kanadehq/kanade/releases/tag/v0.112.5) | 904908082 | 6,884,823 | `5040d9e64629b658817ac843cfe2177998cf52cbc882c6bf8af441a4ab2a9f7d` |

## Trust and lifecycle scope

GitHub's release metadata corroborates the pinned ZIP hashes but comes from the same distribution origin. It is neither an official publisher signature nor independent build provenance. The test uses untouched release ZIPs with locally signed test manifests, distinct roots and publisher keys, and target- and package-scoped approval fixtures. It tests the native installer and real `WindowsProbe` under an isolated, caller-owned NTFS layout, not production ACLs, publisher trust, capability advertisement, deployment dispatch or `kanade deploy apply`. The driver strips GitHub API tokens before starting Cargo, and the CLI gets an isolated environment with auto-update disabled.

The driver only records `passed_test_only_trust` when exactly one selected ignored test passes offline and reports all markers in order:

| Marker | Required observation |
| --- | --- |
| `fresh_install` | v0.112.4 installed from the official ZIP with matching executable and receipt. |
| `real_version` | A real `kanade.exe --version` process reports `kanade 0.112.4`. |
| `same_version_noop` | Verified no-op leaves both files' bytes and Windows `FileId`s unchanged. |
| `update_running_old_cli` | v0.112.4's `job validate` reads a marker from a local named pipe and waits for the rest of a manifest. This distinguishes its real read from a metadata-only open. The process stays alive through the verified v0.112.5 swap; the retired file has the old bytes and `FileId`. The old CLI then finishes validation normally. |
| `retired_executable_cleanup` | A fresh installer removes only the tracked retired file after the old process exits; the current pair and unrelated retired-looking file are unchanged. |
| `receipt_swap_interruption_recovery` | In a second root, the existing test-only checkpoint stops at recorded `Phase::ReceiptWritten`, after both live swaps and before commit. A fresh installer restores the prior bytes, `FileId`s and real version after publisher revocation and approval expiry; a second recovery leaves them unchanged. This is deterministic fault injection, not a process kill, OS crash or power-loss test. |

### Known downgrade limitation (unchanged)

[#1759](https://github.com/kanadehq/kanade/pull/1759) reports that older installer versions reject journals containing non-empty `retired_binaries` under the unchanged journal schema. That can prevent both apply and recovery despite a valid live pair. Exiting the older CLI and cleaning its retired executable do not in themselves rewrite the journal. This acceptance does not test or claim installer downgrade compatibility.

## Run and record

Use `verify-pins` in place of `run-installer` to repeat the live API and ZIP preflight without executing anything from the archives. It always reports the lifecycle as `not_run`.

Use the [PR-triggered Windows workflow](../.github/workflows/windows-cli-offline-acceptance.yml) on a non-landing verification PR, or run directly from the candidate on an explicitly authorized, disposable, native AMD64 Windows VM with local NTFS storage. Do not use the installed operator CLI or a production host. Cargo dependencies and the ZIPs may be fetched before offline execution. `--cache-dir` may contain pre-downloaded ZIPs; it is still mandatory to compare them to the live GitHub API before running the installer.

```powershell
cargo fetch --locked
python scripts/ci/windows_cli_acceptance.py run-installer --disposable-runner --download `
  --cache-dir "$env:TEMP/kanade-release-cache" --evidence-dir "$env:TEMP/kanade-cli-evidence"
```

Use a new evidence directory per attempt. `runner.json` records the measured OS build and native CPU, tested checkout SHA and, when hosted, the run and job URLs. `lifecycle.json` separates release-integrity and execution status; `installer.log` retains the test output. Record the actual run/job/artifact URLs and tested SHA here when the run finishes. For direct execution, preserve and cite the evidence directory instead. Fixture-only results, PR creation, and queued jobs are not passes. For a failure, record the last marker reached and identify the stages not reached.
