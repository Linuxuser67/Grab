## What

<!-- One finding/cluster per PR. What changed, in your own words. -->

## Why

<!-- The bug/request/evidence behind it. Link issues or prior PRs. -->

## Verification

<!-- Every box below is mandatory: the `pr-rules` CI job fails the PR
     while any box is unticked or any section above is missing.
     Replace [ ] with [x] only when actually done; write N/A with a
     reason instead of ticking where an item truly cannot apply. -->

- [ ] Tests first: the new/changed tests were observed failing by name in CI before the fix (or N/A: pure docs/packaging/no-logic change, say which)
- [ ] CI green: fmt, clippy, tests, structure, vendor-sync, audit all pass on the final tip
- [ ] Rust best practices: short lock scopes (never hold a guard across `.await` or a callback that re-locks), no new `unwrap()` outside tests, `expect`/`assert!` messages name the values, minimal visibility
- [ ] Security: no credentials/secrets in argv, env, or logs; error paths scrub secrets; user-visible strings go through gettext
- [ ] Scope: one finding/cluster only; unrelated drive-by fixes split out (say so in What if bundled residuals are deliberate)

Evidence (CI run links, red-by-name test names, before/after notes):
