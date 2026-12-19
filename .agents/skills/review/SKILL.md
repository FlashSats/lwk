---
name: review
description: "Review a pull request, branch diff, or commit series in this repository using the review lenses in lenses/ — criteria distilled from 244 upstream Blockstream/lwk review comments (242/244 reproduced). Use when asked to review a PR/diff, to self-review a change before opening a PR, or to check feedback against the criteria maintainers actually apply. Each lens file asks one question of the diff; a lens firing is a prompt to check, not proof of a defect (false positives are ruled out when the comment is written)."
---

# Review

Review criteria derived from the upstream review history of this
project: every review, inline review comment and PR conversation
comment by a non-author, non-bot reviewer on the 154 pull requests
of Blockstream/lwk (244 feedback comments, mostly LeoComandini,
RCasatta and delta1). Clustered by reviewer intent and mapped back
onto the corpus, the lenses in `lenses/` cover 242 of the 244
comments (99.2%); assignments are multi-label.

Calibration: the single most common upstream comment is a bare
sign-off (ACK/utACK/LGTM with a commit hash, about 90 of the 244)
with no check behind it, and the next most common non-check is a
context statement (current behavior, impact, merge status). Treat
both as review outcomes, not as evidence that any lens passed.

## How to use

1. Identify the diff and its base (a PR's base branch, or the
   commit/branch the user names). Review only that diff.
2. Pick the lenses that fit the change — when unsure, apply all.
   Cheap defaults for most diffs: 01 correctness & security,
   02 tests & verification, 03 intent, 04 scope,
   06 consistency/compatibility, 08 delivery (commit hygiene,
   CI, merge readiness). Add 05 when public API changes, rarely
   skip 07 when docs, names or messages change.
3. Read each chosen lens file and apply its question literally
   to the diff. A finding needs a location (`file:line`) and a
   concrete scenario, not a vibe.
4. Report per lens: findings with severity
   (blocker/major/minor/nit) and confidence, or "no finding"
   plus what was checked. False positives are acceptable at
   this stage — flag low-confidence items as such rather than
   dropping them; they are ruled out downstream.
5. Do not edit code unless the user asked for fixes as well as
   a review. End with the comments you would leave on the PR,
   in the maintainers' terse style, and an overall verdict.

## Lenses

| File | Asks |
|---|---|
| `lenses/01-correctness-security.md` | What breaks at the boundary, and can this leak secrets or be misused on untrusted input? |
| `lenses/02-tests-verification.md` | Is every new behavior tested with proof strength matched to the risk — every test necessary, and what independent evidence exists? |
| `lenses/03-intent-use-case-justification.md` | Is the why, the use case, and any breaking change justified in the open? |
| `lenses/04-scope-minimality.md` | Is everything in the diff needed, here, now? |
| `lenses/05-design-placement-simplification.md` | Is this in the right layer/module at the right level of abstraction — and can it be imported, deleted, or computed where used? |
| `lenses/06-consistency-compatibility-ergonomics.md` | Is the same change made everywhere the pattern occurs, without breaking downstream callers or jarring with existing API style? |
| `lenses/07-docs-naming-changelog.md` | Do names, docs, error text and the changelog say the right thing, and are factual claims in the diff accurate? (working rules in `AGENTS.md`) |
| `lenses/08-commit-hygiene-ci-merge-readiness.md` | Are commits logical per AGENTS.md, does CI exercise this on every system in use, and is the PR merge-ready and honest about follow-ups? (working rules in `AGENTS.md`) |
