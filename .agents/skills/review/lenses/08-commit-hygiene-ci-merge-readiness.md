# Lens 8 — Commit hygiene, CI health & merge readiness

Working rules: root `AGENTS.md` (Commit Messages; Commits, CI and
merge readiness). This lens checks a diff against them.

## Commit hygiene & formatting

Per `AGENTS.md`, enforced in review:

- Logical commits: split by crate/concern (fix then test, CI in
  its own commit), squash back-and-forth so reviewers can revert
  the fix to see the test fail, clean up commits that undo
  themselves.
- Message format: `context: description` prefix (crate name
  without `lwk_`, or `ci:`/`docs:`/…), imperative mood, no period,
  ≤50-char title, a body explaining why.
- Formatting nits: stray blank lines, "please remove these extra
  new lines".

## CI & cross-system health

- Failing jobs are investigated before merge ("happy to merge,
  however the csharp test fails, can you please investigate?").
- New checks run on all CI systems in use (GitHub and GitLab),
  not just one.
- Failures judged unrelated are named as such explicitly, instead
  of being silently ignored or blocking forever.
- Retry requests after an external fix lands upstream.

## Merge readiness & lifecycle

- Rebase on current master and resolve conflicts (rebase, don't
  merge master in); conflicts flagged as trivial when they are.
- Conditional approvals and gating: "LGTM with the above things
  removed", "go ahead after fixing the retry and think about the
  other issues later", temporary merges with a comment to remove
  the workaround later.
- Draft state questioned ("is there a reason why this is in
  draft?"), follow-up work scheduled after merge, disagreements
  deferred to a follow-on PR.
- Lifecycle notices: superseded by a commit on main, merged but
  not auto-closed, included in another PR.
