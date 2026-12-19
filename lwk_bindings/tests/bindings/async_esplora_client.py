#!/usr/bin/env python3
"""Async Esplora and Waterfalls clients: coroutines that do not block the calling thread.

`AsyncEsploraClient` and `AsyncWaterfallsClient` perform the same operations as
`EsploraClient` and `WaterfallsClient`, but their methods are coroutines: they
dispatch work to a background runtime and complete without blocking the calling
thread (for example a mobile UI thread). While a scan is pending the wallet is
not locked: `balance()`, `address()` and the other synchronous methods still
work, and `tip()`, `broadcast()`, and `has_txs()` on the same client complete
without waiting for the scan.

They are built with `EsploraClientBuilder` and `WaterfallsClientBuilder`. A
request answered with `429 Too Many Requests` or `503 Service Unavailable` is
attempted up to `max_attempts` times (default 6, with capped exponential
backoff and jitter, or `Retry-After`). Exhausting attempts surfaces
`LwkError.RateLimited` for `429` and `LwkError.EsploraHttpError` for `503`,
while `401` and `402` surface `LwkError.AuthenticationRequired` and
`LwkError.InsufficientCredits`. Timeouts are not retried: a request exceeding
`timeout` (default 5s, including reading the body) fails with
`LwkError.RequestTimeout`, a scan exceeding `scan_timeout` (default 10 minutes,
including retries and downloads) fails with `LwkError.ScanTimeout`.

This script runs offline against local mock HTTP servers. If `ELEMENTSD_EXEC`
and `ELECTRS_LIQUID_EXEC` are set, it additionally runs the whole flow on
regtest: fund the wallet, broadcast a transaction and see both with async scans.
"""

import asyncio
import hashlib
import http.server
import os
import struct
import threading
import time

from lwk import *

MNEMONIC = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
AGE_RECIPIENT = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p"

_TX_HEX_PATH = os.path.join(os.path.dirname(__file__), "..", "test_data", "tx.hex")
with open(_TX_HEX_PATH) as f:
    TEST_TX_HEX = f.read().strip()

# An Elements block header is 80 bytes: version, previous block hash, merkle
# root, time, height and extension data.
BLOCK_HEADER = struct.pack("<I32s32sIII", 0, bytes([1]) * 32, bytes([2]) * 32, 1234, 42, 0)

# Hashes travel as reversed hex, the usual display order (`to_string()` of the
# Rust type). The tip hash must be the hash of the served header, computed the
# way the client computes it: over version, previous block hash, merkle root,
# time and height (the first 76 bytes), followed by the sign block challenge,
# an empty script whose encoding is just its length byte.
TIP_HASH = hashlib.sha256(hashlib.sha256(BLOCK_HEADER[:76] + b"\x00").digest()).digest()[::-1].hex()


class MockEsploraHandler(http.server.BaseHTTPRequestHandler):
    """Mock Esplora / Waterfalls server with optional deterministic gates."""

    status = None
    body = ""
    gate_entered = None
    gate_release = None
    sse_release = None
    # When set, every request stalls (is answered only after the event fires,
    # or never if the client gives up first) so client-side timeouts fire.
    stall_release = None

    def stall(self):
        if self.stall_release is not None:
            self.stall_release.wait(timeout=30)
            return True
        return False

    def do_GET(self):
        if self.stall():
            return
        if self.status is not None:
            self.reply(self.status, self.body)
            return
        if self.path == "/blocks/tip/hash" or self.path.startswith("/block-height/"):
            self.reply(200, TIP_HASH)
        elif self.path.startswith("/block/") and self.path.endswith("/header"):
            self.reply(200, BLOCK_HEADER.hex())
        elif self.path.startswith("/address/"):
            if self.gate_entered is not None and self.gate_release is not None:
                self.gate_entered.set()
                self.gate_release.wait(timeout=5)
            self.reply(200, "[]")
        elif self.path == "/v1/server_recipient":
            self.reply(200, AGE_RECIPIENT)
        elif self.path.startswith("/v1/subscribe"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b': ready\n\nevent: update\ndata: {"type":"tip"}\n\n')
            self.wfile.flush()
            if self.sse_release is not None:
                self.sse_release.wait(timeout=5)
        else:
            self.reply(404, f"unexpected path: {self.path}")

    def do_POST(self):
        if self.stall():
            return
        if self.status is not None:
            self.reply(self.status, self.body)
            return
        # Broadcast endpoint: the body is the transaction hex, the answer is
        # its txid.
        length = int(self.headers.get("Content-Length", 0))
        tx = Transaction.from_string(self.rfile.read(length).decode())
        self.reply(200, str(tx.txid()))

    def reply(self, status, text):
        payload = text.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


def mock_esplora(status=None, body="", gate_entered=None, gate_release=None, sse_release=None, stall_release=None):
    """Start a mock Esplora/Waterfalls server, return `(url, server)`."""
    class Handler(MockEsploraHandler):
        pass

    Handler.status = status
    Handler.body = body
    Handler.gate_entered = gate_entered
    Handler.gate_release = gate_release
    Handler.sse_release = sse_release
    Handler.stall_release = stall_release
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_address[1]}", server


def stop(server):
    server.shutdown()
    server.server_close()


async def offline_checks():
    network = Network.testnet()
    signer = Signer(Mnemonic(MNEMONIC), network)
    desc = signer.wpkh_slip77_descriptor()
    wollet = Wollet(network, desc, datadir=None)

    gate_entered = threading.Event()
    gate_release = threading.Event()
    sse_release = threading.Event()
    stall_release = threading.Event()

    url, fast = mock_esplora(sse_release=sse_release)
    gated_url, gated = mock_esplora(gate_entered=gate_entered, gate_release=gate_release)
    rate_limited_url, rate_limited = mock_esplora(status=429, body="too many requests")
    unavail_url, unavail = mock_esplora(status=503, body="service unavailable")
    broken_url, broken = mock_esplora(status=500, body="internal error")
    unauth_url, unauth = mock_esplora(status=401, body="unauthorized")
    credits_url, credits = mock_esplora(status=402, body="out of credits")
    stalled_url, stalled = mock_esplora(stall_release=stall_release)
    try:
        # A client can be built from the server url, or from the same builder
        # `EsploraClient` uses, which gives access to the extra options.
        client = AsyncEsploraClient.from_url(url, network)
        from_builder = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(base_url=url, network=network)
        )

        # The tip is the header of the latest block.
        tip = await client.tip()
        assert tip.height() == 42
        assert tip.block_hash().lower() == TIP_HASH

        # A scan of a fresh wallet returns an update to apply to the wallet.
        update = await client.full_scan(wollet)
        assert update is not None
        wollet.apply_update(update)

        # Scanning beyond the gap limit returns an update too: no transaction
        # was found, but the scripts derived along the way are worth caching.
        update = await from_builder.full_scan_to_index(wollet, 5)
        assert update is not None
        wollet.apply_update(update)

        # Once synced, scanning again finds nothing new.
        assert await client.full_scan(wollet) is None

        # No transaction touches the first addresses of the wallet.
        assert await client.has_txs(desc, None) is False

        # Broadcasting returns the txid of the posted transaction.
        tx = Transaction.from_string(TEST_TX_HEX)
        txid = await client.broadcast(tx)
        assert str(txid) == str(tx.txid())

        # `429 Too Many Requests` surfaces as `LwkError.RateLimited`.
        one_attempt_429 = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(base_url=rate_limited_url, network=network, max_attempts=1)
        )
        try:
            await one_attempt_429.tip()
            raise AssertionError("tip should have failed with RateLimited")
        except LwkError.RateLimited:
            pass

        # `503 Service Unavailable` surfaces as `LwkError.EsploraHttpError` with status 503.
        one_attempt_503 = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(base_url=unavail_url, network=network, max_attempts=1)
        )
        try:
            await one_attempt_503.tip()
            raise AssertionError("tip should have failed with 503")
        except LwkError.EsploraHttpError as e:
            assert e.status == 503
            assert e.url.endswith("/blocks/tip/hash")
            assert "service unavailable" in e.body

        # A 500 is not worth retrying: the error comes back right away.
        broken_client = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(base_url=broken_url, network=network)
        )
        try:
            await broken_client.tip()
            raise AssertionError("tip should have failed with 500")
        except LwkError.EsploraHttpError as e:
            assert e.status == 500
            assert "internal error" in e.body

        # `401` and `402` surface as `AuthenticationRequired` and `InsufficientCredits`.
        try:
            await AsyncEsploraClient.from_url(unauth_url, network).tip()
            raise AssertionError("tip should have failed with AuthenticationRequired")
        except LwkError.AuthenticationRequired:
            pass

        try:
            await AsyncEsploraClient.from_url(credits_url, network).tip()
            raise AssertionError("tip should have failed with InsufficientCredits")
        except LwkError.InsufficientCredits:
            pass

        # A server that stalls (never completes a response) makes the timeouts
        # fire, and they surface as the typed `RequestTimeout` / `ScanTimeout`
        # errors. A timeout fails fast: it is not retried, otherwise every
        # attempt would stall the same way and multiply the wait. The < 2.0s
        # upper bounds pin that: one retried attempt would take at least 1s
        # (attempt) + >=1s (backoff) = >=2s, while ~1s of headroom keeps the
        # bounds safe on a loaded CI machine.

        # A request exceeding the per-request `timeout` fails with
        # `LwkError.RequestTimeout`...
        one_second_timeout = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(base_url=stalled_url, network=network, timeout=1)
        )
        start = time.monotonic()
        try:
            await one_second_timeout.tip()
            raise AssertionError("tip should have failed with RequestTimeout")
        except LwkError.RequestTimeout:
            pass
        elapsed = time.monotonic() - start
        assert 1.0 <= elapsed < 2.0, f"tip took {elapsed:.1f}s to time out"

        # ...while a scan exceeding `scan_timeout` fails with
        # `LwkError.ScanTimeout` even with a much larger per-request timeout.
        scan_timeout_client = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(
                base_url=stalled_url, network=network, timeout=255, scan_timeout=1
            )
        )
        start = time.monotonic()
        try:
            await scan_timeout_client.full_scan(wollet)
            raise AssertionError("full_scan should have failed with ScanTimeout")
        except LwkError.ScanTimeout:
            pass
        elapsed = time.monotonic() - start
        assert 1.0 <= elapsed < 2.0, f"full_scan took {elapsed:.1f}s to time out"

        # The OAuth token fetch is bounded by the per-request timeout too:
        # a stalled token endpoint fails the request with `RequestTimeout`.
        stalled_oauth = AsyncEsploraClient.from_builder(
            EsploraClientBuilder(
                base_url=stalled_url,
                network=network,
                timeout=1,
                token_provider=TokenProvider.BLOCKSTREAM(
                    url=stalled_url, client_id="id", client_secret="secret"
                ),
            )
        )
        start = time.monotonic()
        try:
            await stalled_oauth.tip()
            raise AssertionError("tip should have failed with RequestTimeout")
        except LwkError.RequestTimeout:
            pass
        elapsed = time.monotonic() - start
        assert 1.0 <= elapsed < 2.0, f"token fetch took {elapsed:.1f}s to time out"

        # A pending scan neither blocks the calling thread, locks the wallet,
        # nor blocks concurrent `tip()` calls on the *same* client.
        gated_client = AsyncEsploraClient.from_url(gated_url, network)
        start = time.monotonic()
        scan = asyncio.create_task(gated_client.full_scan(wollet))
        assert await asyncio.to_thread(gate_entered.wait, 5), "scan did not reach gate"
        assert time.monotonic() - start < 1.0, "starting the scan blocked"

        start = time.monotonic()
        wollet.balance()
        wollet.address(0)
        assert time.monotonic() - start < 0.5, "wallet locked during the scan"

        same_client_tip = await gated_client.tip()
        assert same_client_tip.height() == 42
        assert not scan.done(), "scan finished before gate was released"

        gate_release.set()
        update = await scan
        assert update is None  # nothing changed since the scan above

        # Cancelling an in-flight scan aborts it cleanly and leaves the client usable.
        gate_entered.clear()
        gate_release.clear()
        cancelled_scan = asyncio.create_task(gated_client.full_scan(wollet))
        assert await asyncio.to_thread(gate_entered.wait, 5), "cancelled scan did not reach gate"
        cancelled_scan.cancel()
        try:
            await cancelled_scan
            raise AssertionError("cancelled scan should have raised CancelledError")
        except asyncio.CancelledError:
            pass
        gate_release.set()
        assert (await gated_client.tip()).height() == 42

        # This pins that after a cancel the wallet and the same client remain
        # usable. The abort of the pending scan itself is pinned by the Rust
        # drop test (`dropping_the_future_aborts_the_task_promptly`): scans
        # hold no wallet lock, so this block would pass regardless of abort.
        wollet.balance()
        assert await gated_client.full_scan(wollet) is None

        # `AsyncWaterfallsClient` and `AsyncWaterfallsSubscription` work asynchronously too.
        wf_client = AsyncWaterfallsClient.from_builder(
            WaterfallsClientBuilder(base_url=url, network=network)
        )
        assert (await wf_client.tip()).height() == 42
        sub = await wf_client.subscribe(desc)
        event = await sub.next_update()
        assert event is not None
        assert event.kind == "tip"

        pending_update = asyncio.create_task(sub.next_update())
        await asyncio.sleep(0.05)
        sub.close_subscription()
        assert await pending_update is None

        # `AnyClient` accepts both async clients when `lightning` is enabled.
        if "AnyClient" in globals():
            assert AnyClient.from_async_esplora(client) is not None
            assert AnyClient.from_async_waterfalls(wf_client) is not None
    finally:
        sse_release.set()
        gate_release.set()
        stall_release.set()
        for server in (fast, gated, rate_limited, unavail, broken, unauth, credits, stalled):
            stop(server)


async def regtest_checks():
    node = LwkTestEnv()  # launch electrs and elementsd
    network = Network.regtest_default()
    policy_asset = network.policy_asset()
    signer = Signer(Mnemonic(MNEMONIC), network)
    desc = signer.wpkh_slip77_descriptor()
    wollet = Wollet(network, desc, datadir=None)
    client = AsyncEsploraClient.from_url(node.esplora_url(), network)

    tip = await client.tip()
    assert tip.height() > 0

    assert await client.has_txs(desc, None) is False

    # Fund the wallet, polling with async scans until the transaction shows up:
    # the indexer needs a moment to index it.
    funded = 100_000
    node.send_to_address(wollet.address(0).address(), funded, None)
    for _ in range(30):
        update = await client.full_scan(wollet)
        if update is not None:
            wollet.apply_update(update)
        if wollet.balance().get(policy_asset) == funded:
            break
        await asyncio.sleep(1)
    else:
        raise AssertionError(f"funds not visible after 30s: {wollet.balance()}")

    assert await client.has_txs(desc, None) is True

    # Send back to a node address, paying a small fee.
    sent = 1000
    builder = network.tx_builder()
    builder.add_lbtc_recipient(node.get_new_address(), sent)
    tx = signer.sign(builder.finish(wollet)).finalize()
    txid = await client.broadcast(tx)
    assert str(txid) == str(tx.txid())

    expected = funded - sent - tx.fee(policy_asset)
    for _ in range(30):
        update = await client.full_scan(wollet)
        if update is not None:
            wollet.apply_update(update)
        if wollet.balance().get(policy_asset) == expected:
            break
        await asyncio.sleep(1)
    else:
        raise AssertionError(f"final balance not visible after 30s: {wollet.balance()}")


def main():
    asyncio.run(offline_checks())
    if os.environ.get("ELEMENTSD_EXEC") and os.environ.get("ELECTRS_LIQUID_EXEC"):
        asyncio.run(regtest_checks())


main()
