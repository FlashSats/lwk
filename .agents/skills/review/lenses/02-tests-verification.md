# Lens 2 — Tests & verification

## Tests: necessity & proof strength

Both directions:

- Missing or weak tests for new behavior: a test calling the new
  code through the bindings, an assertion pinning the exact
  behavior, an e2e test against a real server.
- Regression proof: the test fails without the fix and passes
  with it ("tested… passing with `<fix>` and it's not without").
- Over-built tests: complex/verbose tests for simple pass-through
  features that should be removed (PRs #199/#200).

## Independent verification evidence

Evidence produced by the reviewer, not the author: running the
built wheels on named platforms and OS versions, randomized or
model-based replay checks over many seeds. When this evidence is
absent, request it explicitly instead of assuming.
