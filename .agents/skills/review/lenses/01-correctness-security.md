# Lens 1 — Correctness & security

## Correctness & edge cases

What breaks at the boundary?

- Panics, unwrap/expect on user or network input, indexing.
- Zero, empty and extreme inputs ("what if `concurrency` is 0?").
- Wrong or hardcoded values and defaults; a default that differs
  from the wrapped library's default.
- Mistaken diagnosis: the stated root cause does not match the
  failing behavior elsewhere (e.g. tests "started flakily failing
  also in non-nix internal CI, so the root cause should be
  something else").
- Concrete bug scenarios with a reproduction and a fix direction
  (e.g. a scan started before a confirmation returns the tx
  unconfirmed while its spender is cached confirmed).

## Security & secret exposure

- Secrets leaking through derived `Debug`, logs or error messages
  ("auto deriving debug on this enum which can contain secret
  info is dangerous").
- Misuse potential on untrusted input: features callable on
  counterparty-supplied data that can drain funds unless many
  checks are performed ("it increases the attack surface
  significantly, and in a subtle way").
