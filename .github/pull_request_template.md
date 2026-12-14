## What

<!-- One finding/cluster per PR. What changed, in your own words. -->

## Why

<!-- The bug/request/evidence behind it. Link issues or prior PRs. -->

Rules exception: <type> — <reason>

<!-- Leave the line above exactly as-is for normal PRs. For PRs that
     legitimately skip the skills/testing rules below (docs-only,
     workflow-only, release-prep, formatting-only), replace <type>
     with one of: docs, workflow, release, formatting — and give the
     reason after the dash. The pr-rules gate then waives the
     checklist (sections are still required) and the reviewer
     confirms the exception is legitimate. Never use it for code-logic
     changes. -->

## Verification

<!-- Every box below is mandatory unless a valid Rules exception
     above applies: the `pr-rules` CI job fails the PR while any box
     is unticked or any section above is missing. Tick a box only
     when actually done. Where an item truly cannot apply, tick it
     and say N/A + why in the Evidence line. -->

- [ ] Writing: followed rust-best-practices (fmt/clippy clean, minimal visibility, no new `unwrap()` outside tests, no lock guard held across `.await` or a callback that re-locks, errors/messages carry context)
- [ ] Review before pushing: self-reviewed per rust-review (idiom, API design, error handling, safety) and code-review-and-quality (correctness, readability, architecture, security, performance); findings fixed or listed in Evidence
- [ ] Testing (TDD): tests committed first and observed failing by name in CI before the fix
- [ ] CI green on the final tip: fmt, clippy, tests, msrv, structure, vendor-sync, audit, and this pr-rules gate all pass
- [ ] Security/privacy: no credentials/secrets in argv, env, or logs; error paths scrub secrets; user-visible strings via gettext (or N/A-justified in Evidence)
- [ ] Scope: one finding/cluster only; any bundled residuals are listed in What

Evidence (CI run links, red-by-name test names, review notes, N/A justifications):
