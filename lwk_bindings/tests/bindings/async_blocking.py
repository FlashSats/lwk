#!/usr/bin/env python3
"""Async variants of the synchronous Wollet, TxBuilder and Signer methods.

The `*_async` methods (`address_async()`, `apply_update_async()`,
`apply_transaction_async()`, `balance_async()`, `transactions_async()`,
`transactions_paginated_async()`, `utxos_async()`, `finalize_async()`,
`pset_details_async()`, `TxBuilder.finish_async()`/`finish_for_amp0_async()`,
`Signer.sign_async()`/`sign_with_options_async()`) perform the same
operation of their synchronous
counterparts: same inputs, same results, same errors. The work runs on
Tokio's blocking pool on the native side, so the calling thread (for
example a mobile UI thread) never blocks on proof generation, signing or
encrypted state I/O.

This script runs fully offline: two wallets are built from the same
descriptor, one driven with the synchronous methods, the other with the
async ones, and their resulting states are compared. Wallet state parity
is checked on two offline fixtures, the second of which is funded (63
transactions). `TxBuilder.finish_async()` is compared with `finish()` on
the funded wallet (same PSET balance and fee; the PSET bytes differ
because proof generation is randomized) and on the error path of an
empty wallet; signing and finalizing a PSET are compared on the happy
path with the Jade test vectors, and error/outcome parity is checked for
signing with a wrong signer, finalizing an unsigned PSET, and applying a
transaction to empty wallets.
"""

import asyncio
import os
import tempfile
import threading

from lwk import *

MNEMONIC = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"

# This update applies to the wpkh/slip77 descriptor of MNEMONIC on testnet,
# but it contains no transaction for the wallet: it only moves the tip and
# caches the derived scripts.
_UPDATE_HEX_PATH = os.path.join(
    os.path.dirname(__file__), "..", "..", "..", "lwk_test_util", "test_data", "update_test_vector.hex"
)
with open(_UPDATE_HEX_PATH) as f:
    UPDATE_BYTES = bytes.fromhex(f.read().strip())

# A funded testnet wallet (63 transactions), for a different descriptor.
FUNDED_DESCRIPTOR = "ct(slip77(ac53739ddde9fdf6bba3dbc51e989b09aa8c9cdce7b7d7eddd49cec86ddf71f7),elwpkh([93970d14/84'/1'/0']tpubDC3BrFCCjXq4jAceV8k6UACxDDJCFb1eb7R7BiKYUGZdNagEhNfJoYtUrRdci9JFs1meiGGModvmNm8PrqkrEjJ6mpt6gA1DRNU8vu7GqXH/<0;1>/*))#u0y4axgs"
_FUNDED_UPDATE_PATH = os.path.join(
    os.path.dirname(__file__), "..", "..", "..", "lwk_test_util", "test_data", "update_many_txs.bin"
)
with open(_FUNDED_UPDATE_PATH, "rb") as f:
    FUNDED_UPDATE_BYTES = f.read()

# A PSET the MNEMONIC signer can sign, taken from the Jade test vectors.
_PSET_BASE64_PATH = os.path.join(
    os.path.dirname(__file__), "..", "..", "..", "lwk_jade", "test_data", "pset_to_be_signed.base64"
)
with open(_PSET_BASE64_PATH) as f:
    PSET_TO_BE_SIGNED = f.read().strip()


def outpoints(utxos):
    # The order of the wallet utxos is not stable (hash iteration).
    return sorted(str(u.outpoint()) for u in utxos)


async def offline_checks():
    network = Network.testnet()
    signer = Signer(Mnemonic(MNEMONIC), network)

    # Addresses derive from the descriptor alone.
    desc = signer.wpkh_slip77_descriptor()
    wa = Wollet(network, desc, datadir=None)
    wb = Wollet(network, desc, datadir=None)
    for i in range(6):
        assert str((await wb.address_async(i)).address()) == str(wa.address(i).address())
    assert str((await wb.address_async(None)).address()) == str(wa.address(None).address())

    update = Update(UPDATE_BYTES)
    wa.apply_update(update)
    await wb.apply_update_async(update)

    # This fixture is not funded: the two wallets are equally empty (tip and
    # scripts only), the funded parity is checked below on another fixture.
    balance = wa.balance()
    assert sum(balance.values()) == 0
    assert balance == await wb.balance_async()
    assert wa.transactions() == [] and (await wb.transactions_async()) == []
    assert wa.utxos() == [] and (await wb.utxos_async()) == []

    # Sign the same PSET with the sync and the async signer: the PSET is taken
    # from the Jade test vectors and its inputs belong to this signer.
    pset = Pset(PSET_TO_BE_SIGNED)
    signed_sync = signer.sign(pset)
    signed_async = await signer.sign_async(pset)
    assert str(signed_sync) != str(pset)
    assert str(signed_async) != str(pset)

    # Finalizing the same signed PSET is deterministic: sync and async agree.
    finalized_sync = wa.finalize(signed_sync)
    finalized_async = await wb.finalize_async(signed_sync)
    assert str(finalized_sync) == str(finalized_async)

    # Finalizing the async-signed PSET agrees too (`signatures()` alone has
    # one entry per input and would not catch signing only some inputs).
    finalized_from_async = await wb.finalize_async(signed_async)
    assert str(finalized_from_async) == str(finalized_sync)

    # The `_with_options` async path, not reachable through `sign_async`.
    signed_opts = await signer.sign_with_options_async(pset, SignOptions())
    assert str(await wb.finalize_async(signed_opts)) == str(finalized_sync)

    # Error parity beyond finish: the same error for a signer that cannot
    # sign this PSET on both paths.
    other = Signer(Mnemonic.from_random(12), network)
    try:
        other.sign(pset)
        raise AssertionError("signing with the wrong signer should have failed")
    except LwkError as e_sync:
        try:
            await other.sign_async(pset)
            raise AssertionError(
                "sign_async with the wrong signer should have failed"
            )
        except LwkError as e_async:
            assert str(e_async) == str(e_sync) != ""

    # Outcome parity for finalizing the still-unsigned PSET (it errors, but
    # the assertion does not depend on that).
    def outcome(call):
        try:
            return ("ok", str(call()))
        except LwkError as e:
            return ("err", str(e))

    async def aoutcome(coro):
        try:
            return ("ok", str(await coro))
        except LwkError as e:
            return ("err", str(e))

    assert outcome(lambda: wa.finalize(pset)) == await aoutcome(
        wb.finalize_async(pset)
    )

    # The funded finish flow needs regtest, here the empty wallet errors the
    # same way on both paths.
    b1 = network.tx_builder()
    b1.add_recipient(wa.address(0).address(), 1000, network.policy_asset())
    b2 = network.tx_builder()
    b2.add_recipient(wb.address(0).address(), 1000, network.policy_asset())
    try:
        b1.finish(wa)
        raise AssertionError("finish on an empty wallet should have failed")
    except LwkError as e_sync:
        try:
            await b2.finish_async(wb)
            raise AssertionError("finish_async on an empty wallet should have failed")
        except LwkError as e_async:
            assert str(e_async) == str(e_sync)

    # Same error parity for `finish_for_amp0`.
    b3 = network.tx_builder()
    b3.add_recipient(wa.address(0).address(), 1000, network.policy_asset())
    b4 = network.tx_builder()
    b4.add_recipient(wb.address(0).address(), 1000, network.policy_asset())
    try:
        b3.finish_for_amp0(wa)
        raise AssertionError("finish_for_amp0 on an empty wallet should have failed")
    except LwkError as e_sync:
        try:
            await b4.finish_for_amp0_async(wb)
            raise AssertionError(
                "finish_for_amp0_async on an empty wallet should have failed"
            )
        except LwkError as e_async:
            assert str(e_async) == str(e_sync)

    # Wallet state parity on a funded fixture: one wallet updated on the sync
    # path, the other on the async path.
    funded_desc = WolletDescriptor(FUNDED_DESCRIPTOR)
    fa = Wollet(network, funded_desc, datadir=None)
    fb = Wollet(network, funded_desc, datadir=None)
    funded_update = Update(FUNDED_UPDATE_BYTES)
    fa.apply_update(funded_update)
    await fb.apply_update_async(funded_update)

    funded_balance = fa.balance()
    assert len(funded_balance) > 1 and funded_balance[network.policy_asset()] > 0
    assert funded_balance == await fb.balance_async()

    txids_sync = [str(t.txid()) for t in fa.transactions()]
    txids_async = [str(t.txid()) for t in await fb.transactions_async()]
    assert len(txids_sync) == 63
    assert txids_sync == txids_async

    page_sync = [str(t.txid()) for t in fa.transactions_paginated(0, 10)]
    page_async = [str(t.txid()) for t in await fb.transactions_paginated_async(0, 10)]
    assert page_sync == page_async and len(page_sync) == 10

    assert outpoints(fa.utxos()) == outpoints(await fb.utxos_async())

    # `apply_transaction` parity: a transaction of the funded wallet applied
    # to two fresh empty wallets, sync on one, async on the other (it
    # succeeds, but the assertion is outcome-generic).
    tx = fa.transactions()[0].tx()
    fc = Wollet(network, desc, datadir=None)
    fd = Wollet(network, desc, datadir=None)
    try:
        fc.apply_transaction(tx)
        sync_outcome = ("ok", [str(t.txid()) for t in fc.transactions()])
    except LwkError as e:
        sync_outcome = ("err", str(e))
    try:
        await fd.apply_transaction_async(tx)
        async_outcome = ("ok", [str(t.txid()) for t in fd.transactions()])
    except LwkError as e:
        async_outcome = ("err", str(e))
    assert sync_outcome == async_outcome

    # Concurrent async calls all see the same wallet state.
    results = await asyncio.gather(*[fb.balance_async() for _ in range(8)])
    assert all(r == funded_balance for r in results)

    # Concurrent calls from several non-Tokio OS threads (the FFI case):
    # each thread drives its own event loop.
    thread_errors = []

    def from_thread():
        try:
            bal = asyncio.run(fb.balance_async())
            assert bal == funded_balance
            addr = asyncio.run(fb.address_async(0))
            assert str(addr.address()) == str(fa.address(0).address())
        except Exception as e:  # noqa: BLE001 - collected and asserted below
            thread_errors.append(e)

    threads = [threading.Thread(target=from_thread) for _ in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=30)
    assert not thread_errors, thread_errors
    assert all(not t.is_alive() for t in threads)

    # Concurrent signing of the same PSET from two OS threads: signing is
    # deterministic, so both finalized PSETs equal the sync-finalized one.
    sign_errors = []

    def sign_from_thread():
        try:
            signed = asyncio.run(signer.sign_async(pset))
            fin = asyncio.run(wb.finalize_async(signed))
            assert str(fin) == str(finalized_sync)
        except Exception as e:  # noqa: BLE001 - collected and asserted below
            sign_errors.append(e)

    threads = [threading.Thread(target=sign_from_thread) for _ in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=30)
    assert not sign_errors, sign_errors
    assert all(not t.is_alive() for t in threads)

    # Building a transaction from the funded wallet: same PSET balance and
    # fee on both paths (the PSET bytes differ, proof generation is randomized).
    recipient = fa.address(0).address()
    b_sync = network.tx_builder()
    b_sync.add_recipient(recipient, 1000, network.policy_asset())
    pset_sync = b_sync.finish(fa)
    b_async = network.tx_builder()
    b_async.add_recipient(recipient, 1000, network.policy_asset())
    pset_async = await b_async.finish_async(fb)
    details_sync = fa.pset_details(pset_sync).balance()
    details_async = (await fb.pset_details_async(pset_async)).balance()
    assert details_sync.balances() == details_async.balances()
    assert details_sync.fee() == details_async.fee()

    # The async apply persists to the encrypted filesystem store like the sync one.
    with tempfile.TemporaryDirectory() as da, tempfile.TemporaryDirectory() as db:
        fa2 = Wollet(network, funded_desc, datadir=da)
        fa2.apply_update(funded_update)
        fb2 = Wollet(network, funded_desc, datadir=db)
        await fb2.apply_update_async(funded_update)
        assert fa2.balance() == fb2.balance() == funded_balance
        # Reopening the async-updated datadir sees the persisted state.
        assert Wollet(network, funded_desc, datadir=db).balance() == funded_balance

    # A caller-provided store: `put` callbacks run on pool threads, not on
    # this (calling) thread, when applying an update asynchronously.
    class RecordingStore(ForeignStore):
        def __init__(self):
            self.data = {}
            self.put_threads = set()

        def get(self, key):
            return self.data.get(key)

        def put(self, key, value):
            self.put_threads.add(threading.current_thread().name)
            self.data[key] = value

        def remove(self, key):
            self.data.pop(key, None)

    recording = RecordingStore()
    custom = Wollet.with_custom_store(network, funded_desc, ForeignStoreLink(recording))
    await custom.apply_update_async(funded_update)
    assert custom.balance() == funded_balance
    assert recording.put_threads
    assert threading.current_thread().name not in recording.put_threads

    print("async_blocking: ok")


def main():
    asyncio.run(offline_checks())


main()
