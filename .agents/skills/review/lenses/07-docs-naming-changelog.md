# Lens 7 — Docs, naming & changelog

Working rules: root `AGENTS.md` (Naming Conventions, Documentation).
This lens checks a diff against them.

## Docs, naming & changelog

- Wording and terminology ambiguity ("'BIP39 seed' is ambiguous;
  some refer to it as the mnemonic").
- Doc comments, error-message text, naming consistency with the
  surrounding code (`custom_store` vs the function name).
- Documentation completeness: mention the missing detail, list
  new examples where examples are listed, update the changelog.
- The negative: documentation additions that should not be there.

## Context & rationale statements

Reviewer-supplied facts with no direct ask: current behavior,
impact scope ("this impacts only the esplora scan without
waterfalls"), rationale for an accepted approach. A review often
needs one of these before it can proceed — and a wrong one must
be corrected like any other finding.
