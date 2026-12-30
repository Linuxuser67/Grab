# Agent Instructions

These instructions apply to automated coding agents working in Grab. Follow
[CONTRIBUTING.md](CONTRIBUTING.md) for the architecture, Rust conventions,
repository layout, human contributor commands, and release packaging details.

## Changes and Pull Requests

- Do not commit directly to `main`. Make changes on a dedicated branch and
  submit them through a pull request.
- Start fix branches from the current `origin/main`. Keep unrelated findings
  in separate pull requests; one PR should cover one finding or tightly related
  regression cluster.
- Follow `.github/pull_request_template.md` for every PR. Keep its required
  sections, describe the actual change and reason, and complete each
  verification item truthfully. Do not mark CI green before the final-tip checks
  pass.
- Before running any `git push` or `gh` command, run `unset GITHUB_TOKEN`.
  Use the configured GitHub CLI authentication rather than an environment
  token.
- Review the exact outgoing diff before every push using the repository's
  required skills: `rust-review` and `code-review-and-quality`. If a review
  causes a change, repeat both reviews on the updated diff before pushing it.

## Testing and CI

- In automated agent sessions, do not run local Cargo commands, builds, tests,
  or toolchain installations. Write the tests and implementation, then use the
  pull request's GitHub Actions workflows as the verification environment.
- For behavior changes and bug fixes, write the regression test before the
  production change. Push the test-first state and verify that CI reports the
  intended test failure by name before pushing the fix.
- For test-only coverage of behavior already merged, state in the PR why a
  test-first red run is not applicable; do not manufacture a failure.
- After each push, inspect the complete required CI matrix and the full Rust
  test-suite summary. Fix failures on the PR branch, repeat the pre-push
  reviews, and wait for a green final-tip run before merge.
- Do not use a rules exception for application logic. Use an exception only for
  a genuinely docs-only, workflow-only, release-preparation, or
  formatting-only PR, and explain it in the PR body.

## Releases

- Release preparation changes go through a pull request.
- Cut and publish releases only from commits on `main`, after the relevant
  changes have been merged. Never tag, publish, or build a release from a
  feature, bug-fix, or unmerged release-preparation branch.
- Before tagging, verify that the intended release commit is reachable from
  `main` and that the release metadata and vendored sources are current.
