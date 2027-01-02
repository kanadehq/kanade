<!-- kata:agents:base:begin -->
## Shared conventions

This file is the agent-agnostic source of truth (per the
[agents.md](https://agents.md) convention). Codex and Claude Code
(>=2.1.277) read it directly; the `GEMINI.md` file is a thin shim
for tools that don't yet auto-load `AGENTS.md`.
**Edit AGENTS.md, not the shim.**

### Git workflow

- **No direct push to `main`.** Open a PR.
  - Exception: trivial typo / whitespace / docs wording fixes.
- Branch names: `feat/...`, `fix/...`, `chore/...`.
- **PR titles + bodies in English. Commit messages in English.**
  Issues (titles, bodies, comments) and PR review comments too: GitHub
  is a worldwide surface, so everything written there is English in every
  repo, whatever language the task or the conversation was in.
- **Releases are PR-driven and tagging is automatic** — in repos that
  ship a release pipeline. Bump the version in the project's own
  manifest in a `chore/release-vX.Y.Z` PR; on merge to `main` the
  language layer's `auto-tag.yml` detects the bump, pushes the
  `vX.Y.Z` tag, and that tag is what fires `release.yml`. **Do not run
  `git tag` by hand** — the bot tag will collide and the manual push
  fails. The specifics belong to the layers shipping those two
  workflows, which are not the same layer: `kata:agents:rust:*` for
  which file holds the version and for `auto-tag.yml`,
  `kata:agents:rust-{cli,lib}:*` for what `release.yml` builds and
  publishes. A repo with no `auto-tag.yml` has no release pipeline at
  all: nothing tags, and the version field in its manifest may well
  be decoration.

### Pre-merge review

Review happens **before the pull request, on the operator's machine**,
via [magi](https://github.com/yukimemi/magi). This layer no longer
ships PR-side review bots: `claude-review.yml` and `claude.yml` were
removed from it. Their scope was
human-authored PRs — their own job-level `if:` already excluded
`chore/release-*`, `kata-apply/auto`, `apm-bump/auto` and
Renovate / Dependabot — which is exactly the set magi reviews, so
keeping them meant reviewing the same diff twice, a
`CLAUDE_CODE_OAUTH_TOKEN` secret per repository, Actions minutes on
private repos, and one trap that silently cost reviews: a PR editing
either workflow was skipped by `claude-code-action`'s
workflow-validation check and merged with a green check and no
review attached.

**"Removed" is a statement about this template layer, not about
every repo's current state.** Dropping a `[[file]]` entry stops kata
from managing the rendered file — it does not delete it. A repo that
had these workflows before this change keeps `claude-review.yml` /
`claude.yml` (and the `CLAUDE_CODE_OAUTH_TOKEN` secret) under
`.github/workflows/` until someone deletes them by hand, and until
then they still fire on every human-authored PR. Check
`.github/workflows/` before treating a PR as unreviewed-except-magi:
if either file is still there, its comments are a real review, not
noise to ignore.

- **`magi review <branch> --merge none`** runs only the review +
  verification + gate half of magi's graph: nothing competes, no
  implementation, no judging, no vote. That is the mode for
  hand-written work. `magi run "<task>"` is the full competition, for
  work handed over whole. Both end at the same gate.
- **Always pass `--merge none` on a `magi review` you invoke by
  hand.** `[merge] mode` in config defaults to `"pr"` for the queue
  loop (`magi serve` / `magi web`) that drains `magi task add` —
  there, ending in an actual PR is the point. `magi review` run
  directly inherits that same config default when no `--merge` flag
  is given, which would open a PR nobody asked for. `--merge none`
  overrides it for that one invocation and leaves the branch for the
  operator to turn into a PR themselves.
- **Use immediate dispatch for hand-invoked reviews.** Run
  `magi review <branch> --merge none`, then promote its printed task
  ID with `magi task immediate <id>` from another shell if it is
  still queued. `magi review` itself files an urgent task rather
  than accepting an `--immediate` flag. If it has already started,
  leave it running. The owner authorizes immediate mode for these
  reviews: do not wait for the ordinary or urgent concurrency slots.
  Immediate dispatch neither interrupts existing workers nor bypasses
  repository coordination, quota, resource, or merge-approval gates.
- What the loop actually does: each reviewer gets its **own detached
  worktree pinned at the commit under review** (no reviewer can
  perturb the tree, and the fixer never races one); `verify.e2e` runs
  in the branch's worktree and its output is fed to the fixer;
  finding ids (`R2-1-3`) are assigned by magi, not by the agent, so
  the fixer's adoption report can be matched against them; the loop
  is bounded by `review_rounds`; `verify.gate` must exit 0 before any
  merge is attempted.
- **`magi.toml` is repo-owned, not kata-managed.** Point
  `verify.gate` at the exact command CI runs, so a local pass means a
  green PR, and point `verify.e2e` at the invocation that actually
  covers the repo — feature flags included. A gate that differs from
  CI turns a clean magi run into a red PR, which is the one failure
  this arrangement cannot absorb.
- **If you did not run magi, the change was not reviewed, and nothing
  will tell you.** Do not open a PR for a hand-written change before
  `magi review` comes back clean; if you must, say so in the PR body
  and say why. What does *not* count as a substitute: a green CI run
  (it compiles and tests, it does not review), and CodeRabbit's
  silence.
- **CodeRabbit stays installed and is not part of the gate.** It does
  not auto-review repositories under 10 stars — the common case here —
  so treat it as absent unless it posts. When it does post, its
  findings are a real review: address them, reply **in the inline
  thread** with an `@coderabbitai` mention (the review-comment
  *replies* endpoint,
  `gh api repos/<owner>/<repo>/pulls/<N>/comments/<id>/replies -f body=…`),
  and reply even when declining — say why, because a silent skip
  reads as overlooked. A "review limit reached" quota notice carries
  no findings and counts as quiet; re-trigger with
  `@coderabbitai review` when the quota refills if you want a real
  pass.
- **Read the report, not the exit status.** A reviewer seat that
  times out is logged as `WARN agent timed out seat=review-2` and
  then summarised as "raised 0 finding(s)" — indistinguishable from a
  genuinely clean pass in both the summary and `magi stats`. Check
  for timeouts before believing a clean round: a round where half the
  panel never answered is not a clean round.
- **Review artifacts stay local.** magi comments on a pull request
  only when it *stops* landing one. Findings, the fixer's adoption
  report and reviewer precision live in the run directory
  (`magi show`, `magi stats`). When the PR needs a record — a
  non-obvious fix, a finding declined with an argument — paste that
  part into the PR body or a comment yourself.
- With `merge = "pr"`, magi opens the pull request and keeps going:
  watches the checks, reads the review comments (human and bot), runs
  a bounded fix round when either is unhappy, pushes, and asks before
  merging. `land_approval` is on by default and **silence is a
  hold** — nothing merges unanswered. `magi answer` (or the web UI)
  is where it asks. Out of rounds leaves the PR open with a comment
  saying what still fails; `checks: unknown` never merges.
- **Merge gate**: magi's gate green — or CI green for a change magi
  never touched — **and** every review that did post resolved (a
  leftover `claude-review.yml`, CodeRabbit, a human) **and** the
  owner's explicit approval. The irreversible step stays a human
  decision.
- **No review-monitoring poll loop for bots this layer no longer
  ships.** The old loop existed to wait on them. Where a repo still
  has `claude-review.yml` (see above) the old cadence still applies
  until it is deleted; otherwise, after opening a PR wait for CI and
  report the wait state to the owner. When magi is landing the PR
  (`land = true`), magi does the watching.
- Bot-authored PRs (Renovate / Dependabot) need no review pass at
  all: CI green + owner approval.
- **Version-bump-only PRs** — a single `chore/release-vX.Y.Z` branch
  whose entire diff is `[workspace.package].version` /
  `[package].version` plus the matching inter-crate refs and the
  lockfile — likewise. There is nothing in a version bump for a
  reviewer to find, and the release pipeline downstream of merge
  (auto-tag → `release.yml`) is time-sensitive.

### Waiting for magi

A review can take an hour or more. Wait in the background instead of
polling `magi show` / `magi task show`:

- **`magi review` is its own wait.** Run it as a background job with no
  deadline and carry on: it follows the review to the end, prints the
  report and exits. Commit first; it reviews the branch, not
  uncommitted edits.
- **If that job dies or is cut off, do not start the review again.**
  The review goes on without it. Wait for the task ID it printed, then
  read the report with `magi show <run>`, using the `run` from the
  output. Needs magi >= 0.289.0; on an older one, check
  `magi task show <id>` every few minutes instead.

  ```sh
  magi task wait <id> --timeout 7200 --json
  ```

- **Use the same command after `magi task add --json`**, which returns
  at once. It only reads, so it can be stopped and repeated freely.

What `magi task wait` reports:

- **Branch on `status`, not on the exit code.** Every reported status
  exits 0, `timeout` included; an error means the task is unknown or
  its record unreadable.
  - `done`: finished, which is not a verdict. A review can end `done`
    with findings still open, so read the report; for filed work, read
    `pr_state` before calling it merged.
  - `held`, `decision`, `blocked`: it needs somebody. Report it to the
    owner; do not release the task or answer the decision for them.
    Until they act, another wait returns the same status at once.
  - `timeout`: the task goes on. Wait again; after repeated timeouts,
    look at `magi task show <id>`.
  - `outdated`: a newer magi rewrote the task. Wait again with that
    version; the old binary only returns `outdated` again at once.
  - `removed`: deleted while you waited.
- **Always pass `--timeout`.** A few rare holds never end a wait
  without one.
- **Not from inside a magi run.** Its seats are refused, because the
  wait would occupy the slot the awaited task needs.

### Worktree workflow

> **Before your FIRST edit to any file, run `renri add` — NEVER edit the
> main checkout.** Read-only inspection (Read / Grep / Glob) stays on the
> main checkout; the instant you intend to *change* a file, you must
> already be in a worktree. The trap that keeps catching agents: diving
> into a fix the moment the diagnosis lands and editing in place. A
> concurrent agent shares the main checkout — your in-place edits will
> clobber theirs or be clobbered, and in a jj-colocated repo a stray
> working-copy commit entangles unrelated WIP into your branch. If you
> slip and edit in the main checkout, capture the diff first (jj already
> snapshotted it into the working-copy commit, so `jj diff > patch`; for
> git, `git stash` or save a patch — if you got as far as committing on a
> branch, just push it). Then reset the main checkout to pristine main
> (`jj new main@origin`, or `git switch -`), `renri add` a worktree, and
> re-apply the captured diff there.

Use [`renri`](https://github.com/yukimemi/renri) for any
commit-bound change. From the main checkout:

```sh
renri add <branch-name> --from main@origin            # create a worktree (jj-first), off latest upstream main
renri --vcs git add <branch-name> --from origin/main  # force a git worktree, off latest upstream main
renri remove <branch-name> -y --non-interactive  # cleanup after merge (agent-safe; see note)
renri prune                        # GC stale worktrees
```

Read-only inspection can stay on the main checkout.

**Always pass `--from <upstream main>`** (`main@origin` for jj,
`origin/main` for git). Without it, `renri add` forks off the *cwd
worktree's current HEAD* — in a long-lived main checkout that often
lags upstream, so the PR later shows up CONFLICTING against a `main`
that had already moved (e.g. a refactor merged upstream before the
branch was cut), forcing a manual re-port of the whole change.
`renri add` does fetch first, but fetching only updates `main@origin`
— it never moves the checkout's HEAD, so an explicit `--from` is what
guarantees a fresh base.

**Agents / non-interactive shells:** `renri remove` prints a details
panel and waits for a confirmation prompt — without `-y` it **hangs**,
and `--non-interactive` *alone* errors asking for `-y`. Always pass
`-y`, and add `--non-interactive` so a mistyped/omitted name fails
instead of opening a fuzzy picker (the same picker-fallback applies to
`remove` / `cd` / `exec` with no name). Use `-f`/`--force` to remove a
worktree that still has uncommitted changes or conflicts. To sweep
every merged-PR worktree in one shot: `renri remove --merged -y`.

### kata-managed sections

Several files in this repo are managed by `kata apply` from the
[`yukimemi/pj-presets`](https://github.com/yukimemi/pj-presets)
templates — the bytes between `<!-- kata:*:begin -->` and
`<!-- kata:*:end -->` markers, plus the overwrite-always files
listed in `.kata/applied.toml`. **Editing those bytes locally
won't survive the next `kata apply`** — push the change to the
upstream template repo (`yukimemi/pj-base` / `yukimemi/pj-rust` /
…) instead.

The marker scopes are layered, one per applied layer:
`kata:agents:base:*` is this section, and each layer adds its own
(`kata:agents:rust:*`, `kata:agents:rust-cli:*`,
`kata:agents:pnpm:*`, `kata:agents:firebase:*`, …). Which ones apply
*here* is a grep away: `<!-- kata:` in this file.

### This project's own conventions

Everything a layer ships is generic by construction: it describes the
stack the template assumed, not what this repo grew into. **Bytes
outside every marker pair are yours and survive `kata apply`** — so
project-specific conventions belong in a section of their own, outside
the markers (conventionally at the end of the file; if a later layer
appends its block below yours, no matter — kata only ever rewrites
between its own markers). Same mechanism as the `.gitignore` /
`.gitattributes` blocks.

Write those conventions down there rather than leaving them in one
agent's head, in commit archaeology, or in a README the agent will not
read. What earns a line:

- **Any layer default that does not hold here.** A layer states its
  assumption flatly ("Hosting is the primary target", "these rules are
  a placeholder to replace"). When the project has diverged, say so and
  say why — the layer's text keeps asserting the opposite on every
  apply, and an agent that only reads the blocks will act on it.
- **Facts duplicated across files with no compiler in between** — an
  address or a path that appears in code *and* in a rules/config file
  that cannot import it, a timeout that has to stay inside another
  timeout. List every copy, so the next edit finds them all.
- **kata-shipped files this project deleted on purpose**, together with
  the `once_applied = true` line in `.kata/applied.toml` that keeps
  them deleted. Otherwise someone helpfully restores one.
- **Shapes the runtime forces but no tool checks** — an export form a
  platform requires, import specifiers that must (or must not) carry a
  file extension, a directory whose contents are reachable by URL.
- **Invariants that money or access rest on**, naming the file and line
  that actually enforces them.
- **Which language the code speaks versus what a user reads**, when the
  two differ.

A repo whose `AGENTS.md` is nothing but kata blocks is a repo where
every agent re-derives all of that from scratch — and gets the layer
defaults wrong the same way each time.
<!-- kata:agents:base:end -->
<!-- kata:agents:rust:begin -->
### Rust workflow

This repo follows the shared Rust toolchain conventions. The
language-agnostic conventions block above (`kata:agents:base:*`)
covers git workflow, PR review cycle, and worktree usage.

### Build / lint / test

```sh
cargo make check                    # editorconfig-check + fmt --check + clippy + test (the pre-push gate; --locked enforces Cargo.lock)
cargo make setup                    # one-time hook install + apm install
cargo build                         # debug build
cargo build --release               # release build
cargo test                          # tests; add -- --nocapture for stdout
```

`cargo make check` is what `.github/workflows/ci.yml` runs and what
the local pre-push hook calls — anything that passes locally
should pass on CI and vice versa. Don't paper over a failing
clippy by sprinkling `#[allow(clippy::...)]`; fix the underlying
issue or push back on the lint with reasoning.

`cargo make check` runs the integration test binaries one after
another through `cargo test`. A repository whose CI already runs
them under cargo-nextest can opt in locally with
`PJ_RUST_TEST_RUNNER = "nextest"` in its own Makefile.toml `[env]`
(kata leaves `[env]` alone): lib / bin unit tests stay on
`cargo test`, integration tests run in parallel under the
repository's `.config/nextest.toml`, and a machine without
cargo-nextest falls back to `cargo test` with a warning. Don't opt
in where CI runs plain `cargo test`: the local gate has to run the
tests the way CI does.

`PJ_RUST_TEST_RUNNER = "nextest-unit"` goes further: lib / bin /
integration tests all run under nextest
(`kind(lib) | kind(bin) | kind(test)`, empty sets pass, so bin-only
crates work) and examples / benches run once through
`cargo test --examples --benches`. Cargo's `--benches` target selection
can include the lib / bin benchmark harnesses, so unit tests may run
again under Cargo even after nextest has run them. Without cargo-nextest
the task warns and runs `cargo test --locked --all-targets`. Adopt it in
two places that must carry the same value:

1. the repo's Makefile.toml `[env]` (`PJ_RUST_TEST_RUNNER = "nextest-unit"`);
2. `.kata/vars.toml`, top level (`PJ_RUST_TEST_RUNNER = "nextest-unit"`),
   which switches the rendered `ci.yml` test jobs. Unset or any other
   value renders the unchanged plain `cargo test` workflow.

The repo also needs a `ci` profile in `.config/nextest.toml` that writes
JUnit (`[profile.ci.junit]` with `path = "junit.xml"`, giving
`target/nextest/ci/junit.xml`; uploaded as a non-fatal artifact). The
rendered CI runs lib/bin/integration in one nextest run on Linux and
macOS; on Windows it splits into `test-windows-unit` (lib/bin,
examples/benches, doc tests) and three integration-only
`test-windows-shard` jobs, with the required check `test (windows-latest)`
aggregating them (failed, cancelled or skipped parts fail it). Only opt in
when every unit test tolerates one process per test (no shared
process-wide state). A repo with its own hand-maintained CI (not rendered
from this template) must mirror the split manually. Magi ignores the
rendered CI path and maintains its own workflow; do not overwrite it
with the rendered template. Adopt the local runner and the matching
manual CI split together as a separate, synchronized change.

### Toolchain pin

The Rust toolchain is pinned via `rust-toolchain.toml` and the
project compiles with the `stable` channel. Don't introduce
nightly-only features without a real reason; if you do, document
the reason in the relevant module.

### Lint / format policy

`rustfmt.toml` and `clippy.toml` are kata-managed (sourced from
`yukimemi/pj-rust`). Edits to those files in this repo won't
survive the next `kata apply`; if a setting is wrong, push the
fix to `yukimemi/pj-rust` so every Rust project using these templates picks
it up.

### CI workflow

`.github/workflows/ci.yml` is also kata-managed. The source lives
in `yukimemi/pj-rust/.github/workflows/ci.yml.tera` (the
`.tera` suffix keeps GitHub Actions from running the source
itself in pj-rust); each Rust project receives the rendered
`ci.yml` via `kata apply`. Action versions are bumped centrally
by Renovate at `yukimemi/pj-rust` and propagate down on the next
apply, so don't bump them locally — Renovate is configured
(via the kata-distributed `renovate.json`) to ignore
`.github/workflows/ci.yml` and `.github/workflows/release.yml`
in each PJ to avoid the bump→clobber loop.

To install OS-specific build dependencies in CI, commit a composite action
at `.github/actions/setup-build-deps/action.yml` (exact `.yml` path).
Keep per-OS setup in that action, not in the kata-managed workflow.
Jobs that compile, check, or test with Cargo run it after checkout and
toolchain setup, before Cargo runs. Without the file, CI skips the step;
no extra configuration is needed.

### Releasing: version bump PR + auto-tag

Releases are triggered from `main` by a Cargo.toml version
change. `.github/workflows/auto-tag.yml` is kata-managed (source:
`yukimemi/pj-rust/.github/workflows/auto-tag.yml.tera`). It
watches `main` and, whenever a commit lands that changes the
top-level `version = "..."` in `Cargo.toml`, it pushes a matching
`vX.Y.Z` tag — no manual `git tag` step is needed. The tag push
then fires `release.yml`; see `kata:agents:rust-lib:*` or
`kata:agents:rust-cli:*` for what release.yml does in each
crate shape.

Cut a release via a small PR — never `git push` the bump
straight to `main`, even though the base block lists version
bumps as an exception to "no direct push". `auto-tag.yml` only
fires on `main`-branch pushes, so the bump must land via a merge
either way; using a PR also gives CI a chance to gate the
release. Enable automerge so CI green = release start:

```sh
git switch -c chore/release-vX.Y.Z
# Edit `package.version` in Cargo.toml, then:
cargo build                     # let Cargo.lock follow
git commit -am "chore: release vX.Y.Z"
git push -u origin chore/release-vX.Y.Z
gh pr create --fill
gh pr merge --auto --squash --delete-branch
```

Once CI is green the PR auto-merges. `auto-tag.yml` then pushes
`vX.Y.Z`, which fires `release.yml`.

**In a workspace, the version is in more than one place.** A member
that is published and depended on by another member is declared
with both a `path` and a `version` — crates.io needs a
requirement it can resolve for somebody who is not building from
the checkout, so a bare `path` will not do:

```toml
my-core = { path = "crates/my-core", version = "0.4.2" }
```

That literal does not follow `[workspace.package] version`.
Nothing in Cargo makes it, and the release above will not either.

**It fails late and quietly.** `version = "0.4.2"` means `^0.4.2`,
so a stale pin keeps resolving through every *patch* release and
stops only at the first bump that crosses the minor — where
`cargo build` refuses with `candidate versions found which didn't
match`, in the middle of cutting the release. Two repos on these
templates hit exactly this, one of them three releases after its
pins were last correct, and the other had already written the
hazard down in prose and drifted anyway.

So bump the pins in the same commit, keep them in
`[workspace.dependencies]` rather than in each member, and assert
it rather than remembering it. A test is the cheapest place —
`cargo test` already runs in CI, and it needs no toolchain a Rust
workspace does not have. [pj-rust-workspace's
README](https://github.com/yukimemi/pj-rust-workspace#the-internal-version-pin-and-the-check-for-it)
carries one to copy into any member's
`tests/check_versions.rs`: `internal_pins_match_the_workspace_version`
fails when a pin and the workspace version disagree, and
`members_inherit_the_workspace_version` fails when a member writes
its own version or reaches for a sibling by path.

**Repo settings to set once:** enable
`delete_branch_on_merge=true` (Settings → General →
"Automatically delete head branches"). The `--delete-branch`
flag on `gh pr merge --auto` is effectively a no-op — gh
returns as soon as automerge is enabled, so the deletion has to
happen server-side, which requires the repo setting.

**Why `KATA_APPLY_TOKEN`:** GitHub refuses to fire downstream
workflows from tags pushed by the default `GITHUB_TOKEN`, so
`auto-tag.yml` pushes with `KATA_APPLY_TOKEN` (the same PAT
`kata-apply.yml` already uses). Each consumer repo needs a
`KATA_APPLY_TOKEN` secret set; if a version-bump merge silently
doesn't fire `release.yml`, the missing PAT is the first thing
to check.
<!-- kata:agents:rust:end -->
<!-- kata:agents:rust-cli:begin -->
### Rust CLI release flow

This is a Rust CLI crate, so the release pipeline is publish-aware.
`yukimemi/pj-rust-cli` ships a tag-driven release workflow in
`.github/workflows/release.yml` (rendered from
`release.yml.template` for the same don't-auto-execute reason
ci.yml uses).

```sh
# Bump `package.version` in Cargo.toml (run `cargo build` so
# Cargo.lock follows), then:
git commit -am "chore: bump version to X.Y.Z"
git tag -a vX.Y.Z -m "vX.Y.Z"
git push origin main vX.Y.Z
```

The workflow then:
1. Cross-compiles binaries for x86_64 Linux / Windows / macOS,
   plus aarch64 macOS (Apple Silicon) — full triples
   `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`,
   `x86_64-apple-darwin`, `aarch64-apple-darwin`.
2. Uploads them as a GitHub Release with auto-generated notes.
3. `cargo publish --locked` to crates.io using the
   `CARGO_REGISTRY_TOKEN` repo secret.

Set the `CARGO_REGISTRY_TOKEN` secret once per repo (`gh secret
set CARGO_REGISTRY_TOKEN`) before the first tag push. If the
crate is internal-only and shouldn't go to crates.io, either drop
the `publish` job locally (release.yml is `when = "once"` so the
edit survives subsequent applies) or set `package.publish = false`
in `Cargo.toml`.

The binary name is derived from the GitHub repo name at runtime
(`${{ github.event.repository.name }}`), so the workflow is
identical across yukimemi/* CLIs unless your `[[bin]] name` in
`Cargo.toml` deliberately differs from the repo name — in that
case override `BIN_NAME` in the workflow's `env:` block.
<!-- kata:agents:rust-cli:end -->

<!-- repo-specific guidance below this line is NOT kata-managed; edit freely -->
## Release bump checklist (repo-specific)

The generic flow above bumps `[workspace.package].version` +
`Cargo.lock` — **this repo has one more synced file**:

- `crates/kanade-client/tauri.conf.json` — its `version` field is
  rewritten from `CARGO_PKG_VERSION` by `kanade-client/build.rs`
  (#260), on supported native GUI hosts (Windows and Apple Silicon macOS).
  `cargo update --workspace` alone does NOT touch it, which is how
  v0.43.28 shipped with the file still at 0.43.27.

So a release PR should contain exactly three files:

```sh
# in the release worktree, after editing Cargo.toml:
cargo update --workspace        # Cargo.lock follows
cargo build -p kanade-client    # build.rs syncs tauri.conf.json on GUI hosts
git add Cargo.toml Cargo.lock crates/kanade-client/tauri.conf.json
```

The build.rs helper checks both the native host and application target.
Windows and Apple Silicon macOS GUI builds sync the version; Linux and Intel
macOS keep the exit-fast shim and do not sync it. Edit the `version` field
in `tauri.conf.json` by hand on those hosts. See
`crates/kanade-client/MACOS.md` for the local ad-hoc signed macOS bundle.
Its minimum OS is duplicated in `tauri.macos.conf.json` and
`scripts/build-client-macos.sh`; `scripts/ci/validate-client-macos.py`
asserts the same contract. Keep all three at macOS 14.0.

**Every bump needs a FOURTH edit** — the internal `kanade-shared`
version pin. `Cargo.toml`'s `[workspace.dependencies]` declares
`kanade-shared = { path = ..., version = "X.Y.Z" }`, and it sits a few
lines below `[workspace.package].version` in the same file, so the
release PR stays small.

This used to say *minor / major bumps*, and that was true of what cargo
would tolerate rather than of what you want. The requirement is a caret
(`^0.45.0` = `>=0.45.0, <0.46.0`), so a patch bump stays inside the range
and a stale pin costs nothing — until the release that crosses the minor,
where `cargo update --workspace` fails with `failed to select a version
for the requirement kanade-shared = "^0.45.0"`. Nothing is red in
between, which is why this paragraph existed and why the pin was still at
0.45.0 with the workspace at 0.45.4 when someone came to check.

The sibling repo `yaiba` — same kata preset, same shape — met the other
end of that on its v0.17.0: `cargo build` refused to resolve, three
releases after its pins were last correct, in the middle of cutting a
release. Deferring the edit only moves it to the worst moment to find it.

So the pin now tracks the version on every bump, and
`crates/kanade-shared/tests/check_versions.rs` asserts it rather than
leaving it to this paragraph — the same test yaiba carries. It costs one
more line in a patch release and removes the release-day surprise. It
also refuses a member that writes its own version or reaches for a
sibling by `path = "../"`, both of which are how the pin ends up
somewhere other than the one place it belongs.

If a previous release missed the sync (file lags by one version),
the catch-up diff will appear as churn in unrelated worktrees after
any build — `jj restore` it there and fold it into the **next**
release PR instead.

## macOS agent release code signing

Released `kanade-agent` macOS binaries are signed with a stable self-signed
code-signing identity (`com.kanade.agent` and certificate leaf SHA-1) so
that macOS TCC privacy grants survive self-updates.

- `deploy/macos/signing-cert.sha1` pins the expected leaf SHA-1 fingerprint.
  It is required for official releases; missing, invalid, or mismatched fingerprints
  fail the release build.
- The release pipeline calls `scripts/ci/release-post-build.sh sign` after the
  release build to sign binaries, and `scripts/ci/release-post-build.sh verify-dist`
  after packaging to verify the contents of the final `dist/*.tar.gz`.
- `verify-dist` runs **secretless**: it unpacks the distribution tarball and
  checks `codesign --verify --strict`, `identifier "com.kanade.agent"`, and
  `certificate leaf = H"<sha1>"`, rejecting unstable `cdhash`-only ad-hoc
  signatures.
- `.github/workflows/release.yml` is kata-managed. The hooks calling
  `scripts/ci/release-post-build.sh` (`sign` and `verify-dist`) must exist in
  both the workflow and upstream templates (`yukimemi/pj-rust-workspace`,
  `yukimemi/pj-rust-cli`) so `kata apply` cannot silently strip the signing
  path.

## Deploying a built release to a host

The backend's SQLite shutdown budget in
`crates/kanade-backend/src/shutdown.rs` (`CLOSE_TIMEOUT`, 25 seconds)
must stay below the 30-second `WaitForStatus('Stopped', ...)` in
`scripts/deploy/backend.ps1`. `crates/kanade-backend/src/service.rs`
adds 3 seconds to that constant for the SCM StopPending wait hint. WAL retention
is configured on every writer connection in `shutdown::sqlite_options`;
it limits retained space after reuse, not active transactions or readers.

Releases (above) ship binaries to GitHub Releases + crates.io. Getting a
release onto an actual machine (e.g. a co-located host running backend +
agent + nats) is a separate, agent-driven step:

1. **Stage** the binary locally — `scripts/build-release.ps1 -Roles
   backend -Version X.Y.Z` downloads the release `.zip` (SPA embedded)
   and extracts it into `dist/backend/`. First-time / staging only.
2. **Publish + roll out** — `scripts/fleet-deploy.ps1 -Role
   backend|agent|client|cli` does the whole agent-route in one command
   (app publish → deploy-script knob injection → script/manifest publish
   → job create → `kanade exec --pcs <pc>` → verify; agent uses `agent
   publish` + `agent rollout`). `-DryRun` prints every command without
   running it. See `configs/jobs/installers/README.md` for the full
   breakdown and the manual fallback.

   `-Role cli` installs the admin CLI itself (`install-kanade-cli`) —
   target operator hosts with `-Pc`, not `-All`. The CLI also supports
   `kanade self-update` and per-user background update settings (`notify`
   by default); use fleet deployment for managed operator hosts so they
   do not drift behind the backend until `job validate` and `job create`
   disagree about the manifest schema.

Gotchas (each has cost a session): the exec target is `--pcs <id>` /
`--groups <g>` **not** `--target pcs=`, and pc_ids must be passed
**VERBATIM** — an agent registers its pc_id as its OS hostname
(`$env:COMPUTERNAME`) as-is, casing is **not** uniform across the fleet
(some boxes upper-, some lower-case), and NATS subjects are
case-sensitive, so target the exact registered casing (check the SPA
Inventory, or `kanade ping` while the backend is up); do **not** case-fold it. Dev
tokens are the literal `dev`. A squashed-migration upgrade needs
`-WipeDb`; a plain upgrade does not (no
new files under `crates/kanade-backend/migrations/`).

## Licensing and the dependency audit

This project ships under MIT (`LICENSE`, `[workspace.package].license`).
That claim is a statement about ~670 Rust crates and ~130 npm packages,
not about our own source, so it is enforced rather than asserted:

- `deny.toml` — the allow list for Rust, checked by `cargo deny check
  licenses` with `all-features = true` across **every** target. The
  desktop client's MPL-2.0 edges (`cssparser` / `selectors` /
  `dtoa-short`, via Tauri/wry) are target-gated, so a host-only scan on a
  Linux runner reports clean while missing them.
- `scripts/licenses/spdx.mjs` — the npm-side allow list and a real
  recursive-descent parser for SPDX expressions (`AND` binds tighter than
  `OR`; parentheses mean what they say). `scripts/licenses/spdx.test.mjs`
  pins it with `node --test`, including regression cases for shapes no
  current dependency has — that is the point, since nothing else would
  catch a break in them. Invoke it as
  `node --test "scripts/licenses/**/*.test.mjs"`: a *directory* argument
  is resolved as a module path and dies with `MODULE_NOT_FOUND`, which
  looks exactly like a failing test.
- `scripts/licenses/npm-licenses.mjs` — applies that policy to both
  `crates/*/web` projects. It resolves the **production** closure out of
  `bun.lock` rather than listing `node_modules`, because the dev tree
  carries `lightningcss` and its 12 per-platform binaries (all MPL-2.0)
  that vite never bundles into a shipped artifact.
- `THIRD-PARTY-NOTICES.md` — generated, never hand-edited. MIT, BSD-*,
  Apache-2.0, ISC and Unicode-3.0 each require the copyright notice to
  travel with the *binary*, and the backend binary carries the SPA inside
  it via rust-embed.
- `scripts/licenses/vendored/` — licence texts for shipped npm packages
  that publish none in their own tarball (`@vscode/l10n`,
  `react-remove-scroll-bar`, `victory-vendor` today), with
  `manifest.json` recording where each came from and which part of the
  package's SPDX expression it covers. A shipped package with no notice
  and no entry here **fails** the audit: a repository link is not the
  notice those licences ask for, and treating it as one was the original
  mistake. Adding an entry is a reviewed act — fetch the text from the
  canonical source, check it names a copyright holder, record the URL.
  `covers` exists so a compound expression cannot be half-attributed:
  `victory-vendor` is `MIT AND ISC` and needs both Victory's MIT text and
  the d3 ISC text it vendors.

`cargo make licenses` runs all four; `.github/workflows/licenses.yml`
runs the same four on every PR.

**The SBOM is a separate artifact, not a fifth check.** `cargo make sbom`
(`scripts/licenses/sbom.mjs`) writes one CycloneDX document per shipped
binary into `target/sbom/`, and `release-extras.yml` attaches them to the
GitHub Release on a tag. It is deliberately **not** committed and not part
of `cargo make licenses`: the notices answer "did we honour the licences"
about a commit, while an SBOM answers "what is inside this binary" about a
release. `licenses.yml` runs the generator anyway without publishing
anything, so a change that breaks it fails the PR that causes it rather
than the next release. See #1450.

Two things about its shape are load-bearing:

- **Per binary, not per workspace.** The four binaries do not contain the
  same code — 258 components in `kanade-agent` against 494 in
  `kanade-backend`. One workspace BOM would claim every component is in
  every artifact, which is the "technically a superset" answer that makes
  an SBOM useless for the only question anyone asks it: *is this binary
  affected?*
- **The npm half comes from our own resolver**, via
  `npm-licenses.mjs --sbom`, not from a separate tool.
  `@cyclonedx/cyclonedx-npm` wants an npm lockfile we do not have, but the
  real reason is that a second tool would compute its own notion of what
  ships. Two answers to that question is the failure this whole area
  exists to prevent; sharing `collect()` means the SBOM and the notices
  cannot disagree. Regenerate the notices with `cargo make
notices` whenever a lockfile changes — the workflow fails the PR
otherwise.

Four things here are duplicated with no compiler in between:

- **The allow list exists twice** — `licenses.allow` in `deny.toml` and
  `ALLOWED` in `scripts/licenses/spdx.mjs`. One policy, two package
  managers, nothing tying them together. Change both. (`spdx.test.mjs`
  asserts the JS half carries no GPL/AGPL/LGPL identifier, which catches
  the worst way to get this wrong but not a drift between the two lists.)
- **The ship-target list exists twice** — the `matrix.include` targets in
  `.github/workflows/release.yml` and `targets` in `about.toml`. A target
  added to the release matrix but not to `about.toml` silently drops that
  platform's crates from the notices.
- **The bundle scripts copy licences in four places** —
  `deploy/linux/bundle.sh`, `bundle.ps1`, `bundle-agent.sh`,
  `bundle-agent.ps1`. The two non-agent ones additionally extract the
  Apache-2.0 texts out of the nats-server and caddy release tarballs,
  because those bundles redistribute unmodified third-party binaries.
- **The two npm project paths exist twice** — `PROJECTS` in
  `npm-licenses.mjs` and the `web-install` / `web-install-client` tasks in
  `Makefile.toml`. `EMBEDS` in `sbom.mjs` is the same mapping seen from the
  other side (which binary each web project ends up inside), and it fails
  loudly if it names a package that is not a binary-producing member — but
  nothing catches a web project added to `PROJECTS` and forgotten in
  `EMBEDS`, which would silently leave those components out of every BOM.
- **`bun install` flags exist twice** — the `web-install*` tasks in
  `Makefile.toml` and the install steps in `licenses.yml`. Both use
  `--frozen-lockfile --ignore-scripts`; the audit job installs dependency
  content precisely in order to read it, so running that content's
  postinstall hooks would let a compromised package rewrite the licence
  files being audited.

Two traps worth knowing before you touch this:

- **`cargo install cargo-about` installs nothing.** Its binary is behind a
  non-default `cli` feature, so a plain install compiles for minutes, emits
  a *warning*, and exits 0 with no binary. Use `cargo install cargo-about
  --locked --features cli`, or let CI's `taiki-e/install-action` fetch the
  prebuilt one.
- **Upstream licence texts contain CRLF.** `pelite` and `equivalent` are two
  of them, and cargo-about reproduces their bytes exactly. With
  `* text=auto eol=lf` in `.gitattributes`, git rewrites those to LF on
  commit — so the generator's output could never equal the committed file and
  `notices --check` would fail on every fresh checkout, forever.
  `notices.mjs` normalises line endings before writing *or* comparing.
  Don't remove that, and don't "fix" it by exempting the file from
  normalisation: the point is that the bytes are identical on every platform.
- **The licence-file pattern must allow `_` and `-`, not just `.`.** The
  first version accepted `LICENSE` and `LICENSE.md` but not `LICENSE_MIT`
  or `LICENSE-MPL`, so `@tauri-apps/api` and `dompurify` were reported as
  publishing no licence while their texts sat in `node_modules`
  unreproduced. A false negative there is an attribution failure that
  looks exactly like an upstream packaging gap.
- **SPDX expressions need a parser, not a regex.** The first version of
  `evaluate()` treated any `AND` in the string as the top-level operator,
  which ignores both parentheses and SPDX precedence. It turned
  `(GPL-3.0 AND BSD-3-Clause) OR MIT` into `GPL-3.0 AND MIT` — rejecting a
  package that offers plain MIT — and `MIT OR GPL-3.0 AND ISC` into
  `MIT AND ISC`, a combination never on offer. Neither shape is in the tree
  today; both are pinned in `spdx.test.mjs`.
- **`{{!` handlebars comments end at the first `}}`.** `about.hbs`
  documents its own syntax, so it uses the `{{!-- --}}` block form; the
  short form spilled its tail into the generated notices. It also uses
  triple-stache everywhere — the double form HTML-escapes, which would
  publish an altered copy of the very licence texts we are obliged to
  reproduce verbatim.

Policy, for when the gate goes red: **MPL-2.0 is allowed, GPL / AGPL /
LGPL-only are not.** MPL-2.0 is copyleft per *file* and its section 3.3
explicitly permits distributing a Larger Work under other terms, so it
does not reach our source — but only while every MPL crate is consumed
unmodified from crates.io. A `[patch]` entry or a vendored fork of one
would oblige us to publish those modified files under the MPL-2.0.
Widening either allow list is a licensing decision, not a build fix.


## Detached launchers and local cadence

- `process::OUTPUT_DRAIN_GRACE` bounds output capture after the script host
  exits, including normal exit. Keep the async and native Windows readers
  cancellable and preserve partial output; aborting a blocking Rust task does
  not interrupt `ReadFile`. A clean launcher exit must not kill its daemon.
- Native user/session launches use `InheritedHandles` in `process_as_user.rs`.
  Keep an explicit per-launch handle list: blanket inheritance can pass another
  concurrently starting job's pipe into a long-lived child (#1452), which
  clearing the launcher's own stdout/stderr inheritance cannot fix.
- `commands::handle_command` records every successful run through
  `local_scheduler::record_job_success`. The empty schedule-id key in
  `local_completions.json` stores job-wide success across manual/local triggers;
  use the newest job-wide or schedule-specific timestamp, never move it back,
  and never clear a different execution's live claim on manual completion.
- Schedule status/coverage cadence is an observation of per-PC job starts,
  separate from historical rollout success. `OVERDUE` means no observed start
  for three intervals; offline hosts, windows and freezes can also explain it.

## Backend permanent schedule completions

- `job_completions` and `job_version_completions` are durable scheduler state,
  maintained by execution-result INSERT/UPDATE triggers (including manual exec
  successes). Never expire them with execution history. `main.rs` snapshots and
  restores both on `wipe-projector`; pre-ledger DBs salvage retained history only.
- Only cooldown-less per-PC modes read these ledgers. Cooldown and per-target
  modes retain their history-based behavior. Unknown versions count only for
  version-blind `once`; never infer a version from the current manifest.

## macOS remote viewing

- `crates/kanade-agent/src/remote_macos.rs` accepts capture only after a valid
  first JPEG tile. Its 8-second initialization timeout must stay below NATS's
  10-second request default and `START_TIMEOUT` (15 seconds) in
  `crates/kanade-backend/src/api/remote.rs`. Both 3-second native waits in
  `crates/kanade-agent/src/capture_macos.m` must fit inside that budget.
- Capture children must run as the console user in that user's GUI bootstrap,
  through the existing `RunAs::User` launch chain. Keep the stdin lifetime pipe:
  it stops capture after abrupt daemon death even when no screen pixels change.
  Screen Recording permission must be verified through the installed launch
  route; a development Terminal grant does not establish daemon authorization.

## NATS authentication evidence

- `projector/nats_auth_evidence.rs` stores occurrence samples separately from
  the aggregate notice ledger. Keep its updates and notice changes in the same
  transaction. Use `nats_auth_findings::evaluate_observed` for both grouping and evidence
  membership so classification changes cannot leave them disagreeing.
- The 32 KiB evidence cap exists in `nats_auth_evidence::MAX_BYTES` and the
  `nats_auth_occurrences.evidence_json` CHECK introduced by
  `migrations/20261018000000_nats_auth_evidence.sql`. Changing the schema cap
  requires an additive migration; never edit an applied migration.
- Evidence identifies a connection by broker `server_id` + `/varz.start` +
  decimal `cid`. Client role claims are untrusted. Raw names, reported users,
  credentials and peer addresses must not enter this history. Keep its API
  admin-only and its expiry active even when monitoring polls fail.

## Windows publisher trust Agent sync

- The Windows Agent reuses `publisher_trust_sync` against the protected NTFS
  store (`PublisherTrustStore::open_windows_delivery_with_stop`). Never let it
  create or repair the store or pin, and never add a broker grant for it.
- An SCM stop reaches `run_agent` through `service::stop_requested`, which
  joins the worker before returning; the worker abandons the writer-lock wait
  (25 ms poll, `windows_store::INTERVAL`) and any commit before rename. The
  service waits for that join only after `service::draining()` announced it,
  for at most `DRAIN_BUDGET` (3 seconds) of `STOP_BUDGET` (5 seconds) in
  `crates/kanade-agent/src/service.rs`; without it (sync disabled, a stop
  during startup) `run_agent` is cancelled at once and the runtime teardown
  keeps the whole budget.
- Unchanged polls skip the volume flush only for a record this store instance
  already flushed (same volume serial, NTFS file ID and record digest). Clear
  that confirmation before any state rename attempt and after any flush
  failure; restore it only when a failed attempt left the same file installed.
- The Agent's test config needs `keep_days` above 1: tracing-appender prunes
  to `keep_days - 1` files at startup, so 1 deletes the current log.
- The elevated cases (`publisher_trust_agent::windows::`) run only through
  `magi-e2e.py --windows-publisher-trust`; the generic conformance step skips them.

## Windows publisher trust Backend mirror

- The Windows Backend runs the shared `publisher_trust_mirror` worker; only the
  store differs (`PublisherTrustStore::open_windows_publication`). Never let it
  create or repair the store, pin or `write.lock`, and never add a broker grant.
- Separation from `KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR` and the installer
  area is proven by name and by handle identity (`check_identity` in
  `windows_store.rs`) before the first snapshot, after the lock and on reopen.
- The stop drain `MIRROR_DRAIN_BUDGET` (3 seconds, `shutdown.rs`) runs
  concurrently with the SQLite close inside `CLOSE_TIMEOUT` (25 seconds), so it
  adds nothing to the SCM wait hint or the 30-second `backend.ps1` wait. Keep it
  concurrent; a sequential join would need every copy above re-checked.
- Its elevated cases (`publisher_trust_mirror::windows::` and the Backend cases in
  `publisher_trust_agent::windows::`) run only through
  `magi-e2e.py --windows-publisher-trust`, which also builds the release Backend.

## Local magi verification (`magi.toml`)

broker identity producer は Go 1.27.2 を使用する。ローカルの
`.tool-versions` と `.github/workflows/integration.yml` の `setup-go`
を同時に更新すること。mise を使う新しいホストでは、検証前に
`mise install` を実行する。プロジェクトの指定で shim が Go を選択するため、
グローバルの既定値は不要。`tools/nats-identity/build.py` は
`GOTOOLCHAIN=local` を設定し、別の toolchain を自動取得せずに
インストール済みのコンパイラを使用する。

NATS は `integration.yml` の `NATS_SERVER_VERSION` と
`tools/nats-identity/build.py` の 2.14.3 を同時に維持する。producer は
公式 v2.14.3 の commit `9b17a586be69c9ff36e4c84a421ca47da410b561` と
archive SHA-256 を固定している。版更新時は `scripts/ci/test_magi_e2e.py`、
運用ドキュメント、実 producer/consumer/browser/race 検証と full measurement
を同時に更新し、過去版の測定結果を新しい版の結果として扱わない。

`magi.toml` is repo-owned and is read from the repo layer that magi
extracts from the pinned base commit, so a change only takes effect for
runs started from a base that already contains it. An empty `verify.gate`
in a run's effective configuration means the base had no `magi.toml` yet,
not that CI or review did not run.

- **`verify.gate`** is the Rust part of `.github/workflows/ci.yml`:
  `cargo check --all-targets`, `cargo test --all-targets`,
  `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`
  and `cargo check --locked --all-targets`. No frontend install is needed;
  the backend `build.rs` seeds a placeholder `web/dist`. `cargo test --doc`
  is not run because CI only runs it when a root `src/lib.rs` exists.
- **`verify.e2e`** runs the stage 1b publication/store tests
  (`cargo test -p kanade-backend -- api::agent_releases api::app_artifacts --ignored`
  with `KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive`, against real
  temporary NATS JetStream), then the stage 2a/2b manifest, trust and
  admission tests (`kanade-shared --lib` filters and the `app_manifest_cli`
  / `app_trust_cli` integration tests). Check that each reports a positive
  `passed` count and `0 ignored`; an `--ignored` run that matches nothing
  passes vacuously.
- `verify.e2e` は `python3 scripts/ci/magi-e2e.py` 経由で上記のコマンドを
  実行する。成功件数が 0、ignored が残る、または harness ごとの実行件数と
  成功件数が一致しなければ失敗する。stage 2a/2b のフィルタは
  `package_manifest::tests::`、`publisher_trust::tests::`、
  `package_admission::tests::` を個別に指定する。native package fixture が tomllib を使うため Python 3.11 以上が必要。
- **Prerequisites**: loopback の bind 権限と、`integration.yml` の
  `NATS_SERVER_VERSION` に一致する broker が必要。e2e runner は同版の
  PATH 上のバイナリをコピーするか、公式リリースから取得して
  `target/magi-tools` にキャッシュする。オフラインでは
  `KANADE_TEST_NATS_SERVER` で取得済みの固定版を指定する。
  PATH の変更は子テストだけに適用し、準備失敗をスキップには置き換えない。
- e2e は起動前にキャッシュも含め `nats-server --version` を CI のピンと
  照合し、不一致を失敗にする。原因の run/base 記録と、ホストで代替できない
  CI 範囲は [ローカル検証の補足](docs/local-verification.md) を参照。
- **Not covered locally**: the editorconfig and coverage jobs (tools not in
  the local toolchain), and the Windows/Linux/macOS matrix legs other than
  the host OS (`check`, `test`, `clippy`, `offline-boot` and the rest of
  `integration.yml`). Those are verified by CI only.

ローカル E2E の Python も `.tool-versions` で対応版を固定する。
`mise install` 後、常駐 magi worker の worktree でも `python3` がその版を選ぶこと。
CLI 起動元だけの一時的な環境変数に依存せず、グローバルの既定値は変更しない。
mise を使わない環境では、子プロセスまで Python 3.11 以上が選ばれる PATH を用意する。

## CPU compatibility contract

- `README.md`'s CPU requirements and `.cargo/config.toml` are one contract:
  x86-64-v1/SSE2 on Linux/Windows, ARMv8-A on Linux ARM64, Apple M1 on macOS.
  OS and GUI runtime requirements are separate. Keep native compilers and Rust
  current rather than freezing an old toolchain to preserve the CPU floor.
- Native C/C++ options matter as well as Rust codegen. Do not add stronger
  unconditional ISA requirements through environment flags or prebuilt libraries;
  runtime-detected fast paths are allowed. A CPU-floor increase needs an explicit
  compatibility announcement and coordinated config/docs/verification changes.
- `scripts/ci/verify-linux-cpu.py` executes final Linux x86-64 archives on QEMU's
  `qemu64,-sse3,-cx16,-lahf-lm` model. Both `.github/workflows/cpu-baseline.yml` and
  the repo-owned `release-post-build.sh verify-dist` path invoke it; never move this
  policy into kata-managed `release.yml`. The three supported Linux binaries are
  listed in both the verifier and CPU workflow packaging loop; update both when a
  Linux binary is added. The Linux client is intentionally an unsupported GUI shim.
- Release assets have target-triple filenames but a single bare member
  (`<bin>` in tar.gz, `<bin>.exe` in ZIP). Keep `scripts/ci/release_archive.py`,
  the CPU workflow and `native_install/archive.rs` aligned with that contract.
  Strict release verification never accepts the historical suffixed member.
- The QEMU gate proves startup/version on the minimum Linux CPU, not every runtime
  feature or Windows/ARM compatibility. Keep native CI coverage for those targets.

## Deployment artifact delivery store (#1725)

- `OBJ_deployment_artifacts` is created only by the opt-in Backend worker
  (`crates/kanade-backend/src/deployment_artifacts.rs`,
  `KANADE_DEPLOYMENT_ARTIFACT_DELIVERY=enabled` plus
  `KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES`), never by `bootstrap`. It carries
  only copies of committed artifacts that approved, unexpired plans of the
  roles in `kanade_shared::deployment_artifacts::ROLES` reference. The copy is
  transport, not authority; the Agent re-verifies everything through #1820.
  The SQLite ledger (`deployment_artifacts` table) assumes one Backend writer.
- The single Agent grant `"$JS.API.DIRECT.GET.OBJ_deployment_artifacts"` exists
  in `configs/nats-server.users.conf` (marker `# DEPLOYMENT_ARTIFACTS: `),
  `DIRECT_GET` in `kanade_shared::deployment_artifacts`, `delivery_get` in
  `deploy/linux/setup.sh`, `$DeliveryGet` in `scripts/deploy/nats.ps1`, and
  `DELIVERY_GET` in `crates/kanade-agent/tests/nats_role_conformance.rs`.
  Change them together. Never widen it to consumers, stream info or the
  committed store: every Agent shares the role and could then read them all.
- The opt-in records are `/etc/kanade/nats-deployment-artifacts` and
  `HKLM\SOFTWARE\Kanade\Nats\DeploymentArtifacts`, separate from the
  publisher trust records. Installer-rendered fixtures are
  `deployment-*.conf` in `KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES`.

## Concurrent NATS test brokers

- The disposable TCP/monitor fixtures in
  `crates/kanade-backend/src/projector/nats_conns.rs` and
  `crates/kanade-agent/tests/nats_role_conformance.rs` let NATS bind random ports
  (`-1`) and discover them from the spawned PID's `.ports` file. Picking an unused
  port and releasing it before spawn is not a reservation under parallel tests.
- Initial `-p -1 -m -1` command-line overrides are intentional: the fixtures write
  concrete ports into the config for later restarts, but NATS 2.14.3 rejects an
  active config reload that changes its HTTPPort option from `-1` to that number.
  The initial process retains its random options on reload; replacement processes
  use the saved concrete ports. Keep both reload and restart scenarios covered.

## Agent typed deployment intake (#1724 / #1725)

- `crates/kanade-agent/src/typed_deploy.rs` is the only daemon path into the
  Unix admin CLI installer. It is off unless `[typed_deploy] enabled = true`
  and `[publisher_trust_sync] store_dir` is absolute; with it off, every
  typed envelope must keep taking the existing refusal path, recording,
  fetching and reporting nothing. Backend opt-in opens only the authenticated
  plan dispatch route; ordinary exec and schedules must still refuse typed jobs.
- Deployment reports and capability heartbeats carry no per-PC signature. The
  Backend takes a report only for an existing dispatch target, from that
  target's `pc_id`, `request_id` and `exec_id`, and capability only from the
  PC's own heartbeat subject (`deploy_results::intercept`,
  `deploy_dispatch::is_capability_report`). Per-agent identity is #1162; do
  not add a deployment-only substitute.
- Authority is the Backend command signature over self-contained evidence
  (`kanade_shared::deploy_evidence`). The Agent re-digests the plan and job
  and checks only what it can observe (`verify_signed_evidence`); never feed
  invented principal, scope or other hosts' facts into `deploy_plan::evaluate`.
- The installer works in the fixed production roots for a **root** Agent only
  (`native_install/production.rs`: `/usr/local/bin`, Linux
  `/var/lib/kanade-agent/deploy/cli` and `/run/kanade/deploy.lock`, macOS
  `/Library/Application Support/Kanade/deploy` and
  `/var/run/kanade/deploy.lock`). No path comes from a command, an environment
  variable, a config key or the plan. Only `typed_deploy::worker` can build the
  `ProductionGrant` that `Installer::for_production` takes; the offline entry
  points (`Installer::new`, `new_linux`, `for_host`) keep refusing production
  roots. A directory Kanade does not own is refused with a fixed reason, never
  repaired. Locks are taken `deploy.lock` then `cli.install.lock` under one
  deadline, and `FileLock` unlocks explicitly on drop (a child forked on another
  thread otherwise keeps the `flock` alive until its `exec`); do not rely on
  `O_CLOEXEC` alone. `/run/kanade` is shared with the KLP socket directory, so
  it is accepted at 0755, not 0700.
- Three debug-build-only overrides exist for disposable end-to-end tests:
  `KANADE_TEST_TYPED_DEPLOY_ROOT` (`typed_deploy::test_root`),
  `KANADE_TEST_TYPED_DEPLOY_HOLD` (`typed_deploy::test_hold`, holds the terminal
  outcome back until a path exists) and
  `KANADE_TEST_COMMAND_KEYRING` (`command_verify::test_keyring_file`).
  Release builds compile all three to `None`; keep it that way. The names are also
  spelled in `tests/nats_role_conformance/typed_deploy_agent.rs` and
  `docs/deployment-artifact-delivery.md`.
- The typed ledger record omits `command` so an older Agent holds it as
  unreadable; shell records must stay byte-identical. The plan claim lives in
  `admission/typed-plans/`. The Accepted report is
  `<request_id>.accepted.json`, exit `EXIT_TYPED_ACCEPTED` (120), under
  `typed_accepted_result_id`; only `installed_verified` exits 0.
- A `Launching` typed record is never re-run: `Installer::resolve` reads the
  outcome back from the journal and the live pair under the installer lock.
