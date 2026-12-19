# Lens 4 — Scope minimality

- Unrelated changes belong in a separate commit or PR ("when you
  do unrelated fixes, do them in a separate commit").
- Drop additions that are not needed yet: expose in
  bindings/wasm/cli only after the internal change lands
  ("first we do the internal then, separate MR, we expose that").
- Remove redundant additions outright, tests and docs included.
- Terminal form: close or decline as out of scope, not pursued,
  or superseded by a simpler alternative.
