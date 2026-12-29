# Contributing to Grab

## Architecture

Single-binary GTK 4 / libadwaita app (`src/`):

| File | Role |
|------|------|
| `main.rs` | Entry point, GSettings schema dir bootstrap |
| `application.rs` | Lifecycle (`startup`/`activate`/`open`/`shutdown`), actions, accels, About/Shortcuts dialogs |
| `window.rs` | Main window (header bar, `ViewStack` empty/list, failure `Banner`), New Download dialog |
| `download.rs` | `DownloadManager`: queue, tokio engine (`EngineMsg` channel), pause/resume/cancel/retry, atomic JSON persistence |
| `preferences.rs` | `AdwPreferencesDialog` bound to GSettings |

Threading rule: network I/O runs on a dedicated tokio runtime and only sends
`EngineMsg` over a channel; every GTK touch happens in `glib::spawn_future_local`
(main thread). GSettings keys live in `data/io.github.linuxuser67.Grab.gschema.xml`.

## Repository layout

Files are filed by purpose: `src/` (code), `tests/` (integration tests,
fixtures, local servers), `data/` (installed assets), `po/` (translations),
`docs/` (documentation, by question), `assets/` (README badges),
`build-aux/` (build/release helpers), `.github/` (CI and templates).
The full map with placement rules is in
[`docs/guides/repository-layout.md`](docs/guides/repository-layout.md) and the
documentation filing rules in [`docs/README.md`](docs/README.md).

## Commands

```bash
cargo fmt --check          # must be clean
cargo clippy --all-targets -- -D warnings   # must be zero warnings
cargo test -- --test-threads=1   # serial: parallel runs abort when one
                                  # test's loop polls another's glib source
                                  # (thread-bound futures, shared context)
```

Disk cleanup: `target/` and `build/` are safe to delete anytime (regenerable).
Keep `.flatpak-builder/` — it caches vendored crate downloads, so the
next Flatpak build skips the ~10 min re-download.

CI (`.github/workflows/ci.yml`) runs all three on push/PR.

## Pull request rules (mandatory, gated)

PRs must follow `.github/pull_request_template.md`: `## What`,
`## Why`, and `## Verification` with every checklist box ticked.
The `pr-rules` workflow (`.github/workflows/pr-rules.yml`) fails any
PR whose body is missing a section or leaves a box unticked — tick a
box only when done; where an item truly cannot apply, write N/A with
a reason in the Verification evidence line instead of ticking it.
The gate cannot be skipped: edit the body until it passes.

The checklist codifies how this repo’s PRs are actually verified:

| Stage | Skill / gate | When |
|-------|--------------|------|
| Writing | `rust-best-practices` | all Rust changes |
| Review (before pushing) | `rust-review` + `code-review-and-quality` | self-review on every PR; findings fixed or listed in the PR |
| Testing | `test-driven-development` | logic changes: tests first, CI red by name before the fix |
| Security | `security-auditor` / `security-reviewer` | mandatory for auth/secrets/network/cookies changes |
| UI | `designing-gnome-ui` | UI changes (HIG) |
| Verification | `verification-before-completion` + all CI green | every PR, final tip |

Short lock scopes are part of the writing rules: never hold a guard
across `.await` or a callback that re-locks (tokio mutexes are not
reentrant — that deadlock wedged torrent resume once).

**Exceptions:** docs-only, workflow-only, release-prep, and
formatting-only PRs may skip the skills/testing checklist by
declaring it in the PR body (`Rules exception: <type> — <reason>`,
types listed in the template). Sections are still required, the
gate waives the boxes, and the reviewer confirms the exception is
legitimate. Code-logic changes can never use it.

The gate is a self-attestation check: it verifies the body follows
the template, not that the ticks are truthful — review still
verifies substance. To make the gate block merges (not just fail
CI), a maintainer must also require the `PR rules` status check in
branch protection for `main` (repo Settings → Branches; that setting
lives outside the repo). PRs authored by a GitHub bot account
(`github.event.pull_request.user.type == "Bot"`, e.g. dependabot, renovate,
github-actions) are exempt in the workflow.

## UI changes

Follow the GNOME HIG: `AdwApplicationWindow` + `HeaderBar`, `AdwPreferencesDialog`
for settings, symbolic icons with tooltips *and* accessible labels, `AdwToast`
(+ Undo) for reversible actions, `AdwBanner` for persistent states. See
the HIG: <https://developer.gnome.org/hig/>.

## Releases (maintainers, Flatpak-only)

```bash
# 1. Bump version in Cargo.toml + metainfo, commit, push, tag (e.g. v1.2.0)
# 2. Regen vendored sources after every Cargo.lock change:
python3 build-aux/gen-cargo-sources.py
# 3. Smoke-test locally if you like (incremental, no force-clean, no bundle):
flatpak run org.flatpak.Builder --user --install \
  build build-aux/io.github.linuxuser67.Grab.json
flatpak run io.github.linuxuser67.Grab --help
# 4. Publish the release; CI (.github/workflows/flatpak.yml) clean-builds
#    the bundle from the tag and attaches Grab.flatpak itself. Follow
#    previous releases: the title is the bare tag, and the notes are the
#    new metainfo entry's bullets under "## What's Changed", ending with
#    the Full Changelog compare link (no hand-written prose body):
gh release create <tag> --title "<tag>" --notes-file <notes>
# Rebuild/attach again later without a new release:
gh workflow run flatpak.yml -f tag=<tag>
```

## Test builds (no local building)

Need a bundle from a branch to try out? Build it in CI, download the
artifact — no `--force-clean`, nothing touches releases:

```bash
gh workflow run flatpak-test.yml -f ref=<branch>
# then: Actions tab -> Flatpak test bundle run -> Artifacts -> Grab.flatpak
# (kept 14 days; runners are ephemeral, so speed comes from the SDK cache)
# Pull requests touching code/data/packaging build one automatically.
```
