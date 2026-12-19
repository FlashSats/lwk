# Lens 5 — Design placement, API level & simplification

## Design placement & API level

- Right layer, module and type for the logic (move the builder to
  `mod.rs`, put the check inside the method it guards).
- Keep the API high-level: no thin wrappers over upstream library
  functions ("lwk does not aim to be a wasm wrapper for
  rust-elements functions… lwk is supposed to provide higher
  level interfaces").
- A concrete alternative implementation, weighed openly, including
  "maybe dumb or too risky, but did we consider X?".

## Simplification & de-duplication

- Import/reuse instead of copying ("can't this be imported from
  there instead of copied?").
- Delete redundant wrappers, parameters and abstractions; use the
  wrapped type directly when it already fits.
- Compute a value where it is used, once.
