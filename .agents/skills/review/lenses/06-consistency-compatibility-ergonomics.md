# Lens 6 — Consistency, compatibility & ergonomics

## Consistency & completeness across surfaces

- The same fix applied everywhere the pattern occurs ("update
  also the other occurrence in `WalletDrain`").
- Parity across surfaces: a CLI/library change repeated in
  bindings and wasm when callers there need it.
- Feature-gating aligned across the items it covers (type and
  its methods gated together).

## API compatibility & ergonomics

- Downstream breakage outside this workspace: new required trait
  methods on public traits ("could this method have a default
  implementation returning `None`?").
- Matching the existing style: `&str` over `String`, Option-ness
  of fields consistent with siblings, no forced flag/parameter
  when the feature is unused.
