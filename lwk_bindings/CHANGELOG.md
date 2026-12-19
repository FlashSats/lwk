# Changelog

## Unreleased

* Added `LwkError.ScanTimeout` and `LwkError.RequestTimeout` variants mapped from `lwk_wollet::Error`: a scan exceeding `scan_timeout` surfaces `ScanTimeout`, a request exceeding `timeout` — including the async Esplora/Waterfalls OAuth token fetch — surfaces `RequestTimeout`. No `lwk_wollet::Error` variant was added, so the wasm bindings, which have their own error type, keep surfacing timeouts untyped. Breaking for exhaustive error handling, and for code matching the previous `Generic` message text: the variants' messages are the terse `scan timeout` and `request timeout`, and both were previously surfaced as `LwkError.Generic`. The mapping is not feature-gated, so it applies to the synchronous and asynchronous paths, and to every generator including C++ (`LwkError` is not feature-gated).
* Async clients (`AsyncEsploraClient`, `AsyncWaterfallsClient`): cancelling a call (coroutine/Task cancellation) stops the operation at the next await point; in React Native the generated async functions take an optional `{ signal: AbortSignal }` argument and reject with an `AbortError` when the signal fires. Cancelling `broadcast()` may not stop a transmitted transaction: the request may already have been sent, cancelling only stops waiting for the answer. Waterfalls scans now yield to the runtime regularly while deriving addresses, so cancellation and `scan_timeout` take effect promptly during derivation (pinned by a timing test in `lwk_wollet`). Runtime cancellation behavior beyond Python is UNVERIFIED.
* Added `AsyncEsploraClient`, `AsyncWaterfallsClient`, `AsyncWaterfallsSubscription` and `AsyncWaterfallsReconnectingSubscription` with async `full_scan()`, `full_scan_to_index()`, `broadcast()`, `tip()`, `has_txs()`, `subscribe()`, `subscribe_reconnecting()` and `next_update()` (suspend functions in Kotlin, async in Swift, coroutines in Python, `Task` in C#). The Go bindings expose them as blocking methods, and the C++ ones don't include them, see the `esplora_async` feature below. Create them with `from_url()` or `from_builder()` from `EsploraClientBuilder` / `WaterfallsClientBuilder`. Work runs on the background Tokio runtime (with cancellation via coroutine/Task cancellation), the wallet is not locked during scans, and `tip()`, `broadcast()`, and `has_txs()` run concurrently on the same client.
* Added async `*_async` variants (`address_async()`, `apply_update_async()`, `apply_transaction_async()`, `balance_async()`, `transactions_async()`, `transactions_paginated_async()`, `utxos_async()`, `finalize_async()`, `pset_details_async()`, `TxBuilder.finish_async()`/`finish_for_amp0_async()`, `Signer.sign_async()`/`sign_with_options_async()`) to the synchronous `Wollet`, `TxBuilder` and `Signer` objects, behind the `esplora_async` feature. They run the same operation on Tokio's blocking pool (suspend functions in Kotlin, async in Swift, coroutines in Python, `Task` in C#) so the calling thread is not blocked by proof generation, signing or encrypted state I/O; the synchronous methods are unchanged. Wallet construction has no async form yet. The Go bindings expose them as blocking methods, and the C++ ones don't include them, see the `esplora_async` feature below. Cancelling a call does not stop work already dispatched to the pool — it runs to completion, so a cancelled `finish_async()` still consumes the builder and a cancelled `apply_update_async()` still applies and persists — and the wallet mutex is held for the whole operation, so sync calls on the same wallet wait. The wasm bindings are unchanged. Runtime behavior beyond Python is UNVERIFIED.
* Added `AnyClient::from_async_esplora()` and `AnyClient::from_async_waterfalls()` (when both `lightning` and `esplora_async` features are enabled). Breaking for exhaustive handling of `AnyClient`, which gains new sealed variants in default builds.
* Added `LwkError.AuthenticationRequired`, `LwkError.InsufficientCredits`, and `LwkError.RateLimited` variants mapped from `lwk_wollet::Error` (covering both Esplora/Waterfalls HTTP `401`/`402`/`429` and Electrum proxy JSON-RPC denials). Persistent `503 Service Unavailable` responses now surface as `LwkError.EsploraHttpError` instead of `Generic`. The mapping is not feature-gated, so sync Esplora/Waterfalls and the Electrum-OIDC paths now surface these typed variants instead of `LwkError.Generic`.
* Added the `max_attempts` field to `EsploraClientBuilder` and `WaterfallsClientBuilder`: the maximum number of attempts for `429`/`503` responses (default 6; OAuth `401` token refresh is handled separately).
* Added the `esplora_async` feature, enabled by default. The C++ bindings generator (uniffi-bindgen-cpp 0.10.0) does not support async functions, so the C++ interface must be generated from a library built with `--no-default-features --features lightning`.
* Added the `socks5` field to `ElectrumClientBuilder`, to connect to the Electrum server through a SOCKS5 proxy, e.g. Tor

## 0.21.0

* Security: Kotlin Multiplatform: the JVM bindings load the native library bundled in the jar by its path. JNA looked `lwk` up in the system library paths first, which on macOS and Windows include the working directory, so a `liblwk` found there, or on `PATH` on Windows, was loaded instead and received every call.
* Kotlin Multiplatform: the JVM artifact bundles the native library for macOS, Linux (glibc 2.17 or later) and Windows (no Visual C++ Redistributable needed), each on x86_64 and arm64
* Kotlin Multiplatform: fixed loading the macOS JVM library on macOS 27, which rejected it with `mis-aligned LINKEDIT string pool`
* Kotlin Multiplatform: the JVM artifact targets Java 17, so it no longer requires the Java version that built it
* Added `Amp2::is_registered()`.
* Breaking: `Amp2::new()` takes a `network` parameter.
* Removed `Amp2::new_testnet()`, use `Amp2::new()`.
* Python wheels no longer include the CycloneDX SBOM of the Rust dependencies (`lwk-*.dist-info/sboms/lwk_bindings.cyclonedx.json`), because it contains a build timestamp and a random serial number that prevent reproducible wheels.
* Added the `proxy` field to `EsploraClientBuilder` and `WaterfallsClientBuilder`, to send the requests through a proxy, e.g. Tor with `socks5h://127.0.0.1:9050`
* Breaking: Upgrade UniFFI 0.29.4 -> 0.31.2. Bindings and native library must come from the same release, since UniFFI 0.31 changed method checksums. Built-in trait exports (`Display`, `Hash`, `Eq`) are now generated deterministically, which is required for reproducible builds.
  * C#: generated with uniffi-bindgen-cs 0.11.1. Record properties are now PascalCase (e.g. `FirstName` instead of `first_name`), object handles are `ulong` instead of `IntPtr`.
  * Go: generated with uniffi-bindgen-go 0.7.1.
  * C++: generated with uniffi-bindgen-cpp 0.10.0.
  * Python wheels: generated with uniffi-bindgen 0.31.0.
  * Kotlin Multiplatform: generated with a gobley build ported to UniFFI 0.31.2 ([gobley#289](https://github.com/gobley/gobley/pull/289)).
* Kotlin Multiplatform: the Android libraries are built in release mode. They were unoptimized debug builds with debug assertions, and the `arm64-v8a` `liblwk.so` shrinks from 44.1 MB to 24.7 MB
* Breaking: If a PSET has a non-default sighash, `Signer.sign()` and `SecretKey.sign()` now return an error. To sign with non-default sighashes, pass `SignOptions.allow_sighash_single_anyonecanpay()` or `SignOptions.dangerous_allow_any_sighash()` to `Signer.sign_with_options()` or `SecretKey.sign_with_options()`
* Added `AddressResult::derivation_path()` and `Wollet::change()`
* Deprecated `Issuance::is_confidential()`; added `Issuance::asset_is_confidential()` and `Issuance::token_is_confidential()`, use them instead.

## 0.20.0

* Expose `WaterfallsClient.subscribe_reconnecting()` with server events and connection status updates in foreign bindings.
* `Signer.sign()` now returns an error if no signatures have been added.
* Update to `elements` 0.27. `LwkError` conversions from the previous hex error types were replaced by the new ones.
* Kotlin Multiplatform: fixed `UniFFI API checksum mismatch` on 32-bit ARM Android once the app is AOT-compiled, by generating the bindings with a gobley build that reads `u8`/`u16` return values correctly ([gobley#252](https://github.com/gobley/gobley/issues/252))
* `LwkTestEnv` and `LwkTestStore` are now behind the `test_env` feature. By default `lwk_test_util` is no longer a dependency of `lwk_bindings`, so shipping libraries do not include the test environment. Enable `test_env` to build and use the test helpers.

## 0.19.1

* Added `DescriptorPublicKey`
* Added `Signer::ss_desc()`
* Renamed `DerivationPath::from_account()` to `DerivationPath::ss_path()`
* Replaced `WolletDescriptor::from_xpub()` with `WolletDescriptor::ss_desc_from_external_signer()`
* Replaced `Amp2::elip153_from_str()` with `Amp2::elip153_from_external_signer()`
* Replaced `Signer::keyorigin_xpub_from_path()` with `Signer::derive_xpub()`

## 0.19.0

* Added `DerivationPath`
* Removed `get_path()`, replaced with `DerivationPath::from_account()`
* Changed "simplicity" functions `derive_keypair()`, `simplicity_derive_xonly_pubkey()`, `create_p2pk_signature()` to accept `DerivatioPath` instead of `str`
* Added `has_txs()` to `ElectrumClient`, `EsploraClient` and `WaterfallsClient`, to cheaply check if a descriptor has transaction history without a full scan
* Fixed Boltz chain-swap restoration to use the binding session network instead of Regtest

## 0.18.3

## 0.18.2

* Add `WaterfallsClient::subscribe()` and `WaterfallsSubscription` to expose Waterfalls descriptor subscription events to foreign bindings.

## 0.18.0

* deprecated `PsetBalance::fee()`, replacement `PsetBalance::fees()` and `PsetBalance::fees_in(asset_id)` ([ELIP-0204](https://github.com/ElementsProject/ELIPs/blob/main/elip-0204.mediawiki)).
* `SimplicityProgram::load()` no longer includes debug symbols, which changes the resulting CMR and address; use `SimplicityProgram::load_with_debug_symbols(source, args, true)` to restore the previous behaviour.

## 0.17.2

* `Network::to_string()` changed output for regtest variant from "ElementsRegtest { policy_asset: <32 byte hex>}" to "CustomElements(ElementsParams { policy_asset: <32 byte hex>, genesis_hash: <32 byte hex> })".

## 0.17.0

* deprecated `Txid::new()`, replacement `Txid::from_string()`
* deprecated `Txid::bytes()`, replacement `Txid:to_bytes()`
* deprecated `Script::new()`, replacement `Script::from_string()`
* deprecated `Script::bytes()`, replacement `Script:to_bytes()`
* removed `Hex` (struct): functions returning it will return `String` instead, and functions accepting it will accept `&str` instead. This should not affect end user languages.

## 0.16.0

* uniffi upgrade 0.28.2 -> 0.29.4

## 0.15.0

* removed `ForeignPersister` (trait), replacement `ForeignStore`
* removed `ForeignPersisterLink` (concrete "trait"), replacement `ForeignStoreLink`
* removed `Wollet::with_custom_persister()`, added `Wollet::with_custom_store()`
* `WolletDescriptor::url_encoded_descriptor` now returns a `Result`
* deprecated `Transaction::new()`, replacement `Transaction::from_string()`
* deprecated `Transaction::bytes()`, replacement `Transaction::to_bytes()`
* deprecated `TxOutSecrets::asset_bf()`, replacement `TxOutSecrets::asset_blinding_factor()`
* deprecated `TxOutSecrets::value_bf()`, replacement `TxOutSecrets::value_blinding_factor()`
