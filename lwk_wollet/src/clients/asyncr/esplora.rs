use crate::async_util::{async_sleep, async_yield, with_timeout};
use crate::clients::http::read_body_up_to;
use crate::clients::oauth::{error_for_status, fetch_oauth_token};
use crate::clients::{try_unblind, Capability, History, TokenProvider};
use crate::clients::{EsploraClientBuilder, LastUnused};
use crate::descriptor::url_encode_descriptor;
use crate::BlindingPublicKey;
use crate::{
    cache::{Height, Timestamp, BATCH_SIZE},
    clients::Data,
    update::DownloadTxResult,
    wollet::{ScanState, WolletState},
    Chain, Error, Network, Update, WolletDescriptor,
};
use age::x25519::Recipient;
use base64::Engine;
use elements::{bitcoin::bip32::ChildNumber, Address, OutPoint};
use elements::{
    encode::Decodable, hex::DisplayHex, pset::serialize::Serialize, BlockHash, Script, Txid,
};
use elements_miniscript::DescriptorPublicKey;

#[cfg(target_arch = "wasm32")]
use futures::lock::Mutex;
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::Mutex;

use futures::stream::{iter, StreamExt, TryStreamExt};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use std::sync::atomic::AtomicUsize;
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

mod waterfalls;
pub use waterfalls::WaterfallsClient;
#[cfg(not(target_arch = "wasm32"))]
pub use waterfalls::{WaterfallsReconnectingSubscription, WaterfallsSubscription};

// TODO: Perhaps the waterfalls server's MAX_ADDRESSES could be configurable and return
// the max page size in the response, so we know when we have to request another page
const WATERFALLS_MAX_ADDRESSES: usize = 1_000;

/// Yield to the async runtime every this many newly derived addresses while
/// processing Waterfalls pages, so cancellation (dropping the scan future) and
/// the scan timeout can take effect promptly during CPU-bound derivation.
///
/// 128 derivations take about 13 ms on a desktop (~100 us per script measured),
/// leaving headroom under the 200 ms cancellation budget. UNVERIFIED: mobile
/// is slower and this repo's tests only pin the yield's effect on the scan
/// timeout, not the per-script time.
const WATERFALLS_DERIVATION_YIELD_EVERY: usize = 128;

#[derive(Debug, Default)]
struct WaterfallsCache {
    server_recipient: Option<Recipient>,
    /// Map of a descriptor to its encrypted descriptor.
    /// This is used to avoid encrypting the descriptor field at every request, which causes
    /// a different URL for each request (different salt) making HTTP caching ineffective.
    /// It's a map because the same client can be used with effectively different descriptors.
    encrypted_descriptors: HashMap<String, String>,
}

#[derive(Clone)]
/// A blockchain backend implementation based on the
/// [esplora HTTP API](https://github.com/blockstream/esplora/blob/master/API.md)
/// But can also use the [waterfalls](https://github.com/RCasatta/waterfalls) endpoint to speed up the scan if supported by the server.
pub struct EsploraClient {
    client: reqwest::Client,
    base_url: String,
    tip_hash_url: String,
    broadcast_url: String,
    waterfalls: bool,
    pub(crate) utxo_only: bool,
    waterfalls_cache: Arc<std::sync::Mutex<WaterfallsCache>>,

    concurrency: usize,

    /// Avoid encrypting the descriptor field
    pub(crate) waterfalls_avoid_encryption: bool,

    network: Network,

    /// Number of network requests made by this client
    requests: Arc<AtomicUsize>,

    /// The token provider
    token_provider: TokenProvider,

    /// The cached token for authenticated services, it will be Some only when
    /// the token provider is `TokenProvider::Blockstream`
    token: Arc<Mutex<Option<String>>>,

    /// Applied per-request rather than on the reqwest::Client
    timeout: Option<std::time::Duration>,

    /// Maximum size in bytes of a response body
    max_response_size: usize,

    /// Maximum duration of a full scan
    scan_timeout: Duration,

    /// Maximum number of attempts of a request answered with a status worth retrying
    max_attempts: u32,
}

// Manual `Debug` that redacts the cached OAuth token and the `reqwest::Client`:
// the derived one would print the `Mutex<Option<String>>` content, leaking
// credentials into logs or error output, and would print the client's
// `default_headers`, which is where caller-provided request headers (possibly
// containing an `Authorization` value) land. It mirrors how `TokenProvider`
// redacts its own secret fields.
impl std::fmt::Debug for EsploraClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EsploraClient")
            .field("client", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("tip_hash_url", &self.tip_hash_url)
            .field("broadcast_url", &self.broadcast_url)
            .field("waterfalls", &self.waterfalls)
            .field("utxo_only", &self.utxo_only)
            .field("waterfalls_cache", &self.waterfalls_cache)
            .field("concurrency", &self.concurrency)
            .field(
                "waterfalls_avoid_encryption",
                &self.waterfalls_avoid_encryption,
            )
            .field("network", &self.network)
            .field("requests", &self.requests)
            .field("token_provider", &self.token_provider)
            .field("token", &"<redacted>")
            .field("timeout", &self.timeout)
            .field("max_response_size", &self.max_response_size)
            .field("scan_timeout", &self.scan_timeout)
            .field("max_attempts", &self.max_attempts)
            .finish()
    }
}

impl EsploraClient {
    /// Creates a new esplora client with default options using the given `url` as endpoint.
    ///
    /// To specify different options use the [`EsploraClientBuilder`]
    pub fn new(network: Network, url: &str) -> Self {
        EsploraClientBuilder::new(url, network)
            .build()
            .expect("cannot fail with this configuration")
    }

    pub(crate) async fn last_block_hash(&self) -> Result<elements::BlockHash, crate::Error> {
        let response = self.get_with_retry(&self.tip_hash_url).await?;
        Ok(BlockHash::from_str(&self.read_text(response).await?)?)
    }

    /// Async version of [`crate::blocking::BlockchainBackend::tip()`]
    ///
    /// It takes only `&self`, so it can be called while a scan of the same client is in progress.
    pub async fn tip(&self) -> Result<elements::BlockHeader, crate::Error> {
        let last_block_hash = self.last_block_hash().await?;

        self.header(last_block_hash).await
    }

    async fn header(&self, last_block_hash: BlockHash) -> Result<elements::BlockHeader, Error> {
        let header_url = format!("{}/block/{}/header", self.base_url, last_block_hash);
        let response = self.get_with_retry(&header_url).await?;
        let header_bytes = elements::hex::decode_to_vec(&self.read_text(response).await?)?;

        let header = elements::BlockHeader::consensus_decode(&header_bytes[..])?;
        Ok(header)
    }

    /// Async version of [`crate::blocking::BlockchainBackend::broadcast()`]
    pub async fn broadcast(
        &self,
        tx: &elements::Transaction,
    ) -> Result<elements::Txid, crate::Error> {
        // TODO: check that the transaction contains some signatures

        let tx_hex = tx.serialize().to_lower_hex_string();
        let response = self.post_with_retry(&self.broadcast_url, &tx_hex).await?;
        let text = self.read_text(response).await?;
        let txid = elements::Txid::from_str(&text).map_err(|e| {
            crate::Error::Generic(format!(
                "Failed to parse response to txid. Response: {text}, Error: {e}"
            ))
        })?;
        Ok(txid)
    }

    /// Fetch a transaction
    pub async fn get_transaction(&self, txid: Txid) -> Result<elements::Transaction, Error> {
        let tx_url = format!("{}/tx/{}/raw", self.base_url, txid);
        let response = self.get_with_retry(&tx_url).await?;
        let tx = elements::Transaction::consensus_decode(&self.read_body(response).await?[..])?;

        if tx.txid() != txid {
            return Err(Error::TxidMismatch);
        }

        Ok(tx)
    }

    /// Fetch concurrently a list of transactions.
    pub async fn get_transactions(
        &self,
        txids: &[Txid],
    ) -> Result<Vec<elements::Transaction>, Error> {
        let stream = iter(txids.iter().cloned())
            .map(|txid| self.get_transaction(txid))
            .buffer_unordered(self.concurrency);

        let results: Vec<Result<elements::Transaction, Error>> = stream.collect().await;
        results.into_iter().collect()
    }

    /// Fetch concurrently a list of block headers
    ///
    /// Optionally pass known blockhash to avoid some network roundtrips if already known.
    pub async fn get_headers(
        &self,
        heights: &[Height],
        height_blockhash: &HashMap<Height, BlockHash>,
    ) -> Result<Vec<elements::BlockHeader>, Error> {
        let stream = iter(heights.iter().cloned())
            .map(|height| async move {
                let block_hash = match height_blockhash.get(&height) {
                    Some(block_hash) => *block_hash,
                    None => {
                        let block_height = format!("{}/block-height/{}", self.base_url, height);
                        let response = self.get_with_retry(&block_height).await?;
                        BlockHash::from_str(&self.read_text(response).await?)?
                    }
                };

                let block_header = format!("{}/block/{}/header", self.base_url, block_hash);
                let response = self.get_with_retry(&block_header).await?;
                let header_bytes = elements::hex::decode_to_vec(&self.read_text(response).await?)?;

                let header = elements::BlockHeader::consensus_decode(&header_bytes[..])?;

                Ok::<elements::BlockHeader, Error>(header)
            })
            .buffered(self.concurrency);

        let results: Vec<Result<elements::BlockHeader, Error>> = stream.collect().await;
        results.into_iter().collect()
    }

    // examples:
    // https://blockstream.info/liquidtestnet/api/address/tex1qntw9m0j2e93n84x975t47ddhgkzx3x8lhfv2nj/txs
    // https://blockstream.info/liquidtestnet/api/scripthash/b50a2a798d876db54acfa0d8dfdc49154ea8defed37b225ec4c9ec7415358ba3/txs
    /// Get the transactions involved in a list of scripts
    pub async fn get_scripts_history(
        &self,
        scripts: &[&Script],
    ) -> Result<Vec<Vec<History>>, Error> {
        let addresses = scripts
            .iter()
            .filter_map(|script| Address::from_script(script, None, self.network.address_params()))
            .collect::<Vec<_>>();
        if addresses.len() != scripts.len() {
            return Err(Error::Generic(
                "script generated is not a known template".to_owned(),
            ));
        }
        if self.waterfalls {
            self.get_scripts_history_waterfalls(&addresses).await
        } else {
            self.get_scripts_history_esplora(&addresses).await
        }
    }

    async fn get_scripts_history_esplora(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Vec<History>>, Error> {
        // `buffered` (not `buffer_unordered`): callers map results back to
        // derivation indices positionally (see `get_history`).
        // Futures are created eagerly (inert until polled): an `&Address`-
        // borrowing closure in the stream hits rust-lang/rust#89976 when
        // async_trait consumers (e.g. lwk_boltz) need the future to be `Send`.
        let futures: Vec<_> = addresses
            .iter()
            .map(|address| self.get_address_history(address))
            .collect();
        iter(futures).buffered(self.concurrency).try_collect().await
    }

    /// Fetch an address' unconfirmed transactions plus its full confirmed history.
    ///
    /// Unconfirmed transactions precede confirmed ones in the returned history.
    ///
    /// Esplora API doc: <https://github.com/blockstream/esplora/blob/master/API.md#addresses>
    async fn get_address_history(&self, address: &Address) -> Result<Vec<History>, Error> {
        // Separate endpoints avoid the ambiguity between `/address/:address/txs` implementations,
        // which differ in how they budget confirmed vs unconfirmed txs
        let unconfirmed = format!("{}/address/{}/txs/mempool", self.base_url, address);
        let mut history = self.get_history_page(&unconfirmed).await?;

        let confirmed = format!("{}/address/{}/txs/chain", self.base_url, address);
        let mut page = self.get_history_page(&confirmed).await?;

        // A repeated cursor means the page did not advance
        let mut seen_cursors = HashSet::new();

        // Loop until a page comes back empty: page size is not constant across implementations
        while let Some(last_seen) = page.last().map(|h| h.txid) {
            if !seen_cursors.insert(last_seen) {
                return Err(Error::Generic(format!(
                    "address history paging did not advance past txid {last_seen}"
                )));
            }
            history.extend(page);
            let url = format!(
                "{}/address/{}/txs/chain/{}",
                self.base_url, address, last_seen
            );
            page = self.get_history_page(&url).await?;
        }

        Ok(history)
    }

    async fn get_history_page(&self, url: &str) -> Result<Vec<History>, Error> {
        let response = self.get_with_retry(url).await?;

        // TODO going through string and then json is not as efficient as it could be but we prioritize debugging for now
        let text = self.read_text(response).await?;
        let json: Vec<EsploraTx> = match serde_json::from_str(&text) {
            Ok(e) => e,
            Err(e) => {
                log::warn!("error {e:?} in converting following text:\n{text}");
                return Err(e.into());
            }
        };
        Ok(json.into_iter().map(Into::into).collect())
    }

    async fn get_scripts_history_waterfalls(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Vec<History>>, Error> {
        let mut result = vec![];
        for address_batch in addresses.chunks(50) {
            let url = format!(
                "{}/v2/waterfalls?addresses={}",
                self.base_url,
                address_batch
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let response = self.get_with_retry(&url).await?;
            let status = response.status().as_u16();
            let body = self.read_text(response).await?;

            if status != 200 {
                return Err(Error::Generic(body));
            }

            let waterfalls_result: WaterfallsResult = serde_json::from_str(&body)?;

            for (_, chain_history) in waterfalls_result.txs_seen.into_iter() {
                result.extend(chain_history);
            }
        }
        Ok(result)
    }

    /// Fetch all Waterfalls history pages for one address.
    ///
    /// Fails with [`Error::ScanTimeout`] if it does not complete within the
    /// configured scan timeout.
    pub async fn get_address_history_waterfalls(
        &self,
        address: &str,
    ) -> Result<Vec<History>, Error> {
        let timeout = self.scan_timeout;
        with_timeout(
            timeout,
            self.get_address_history_waterfalls_from_page(address, 0),
            || Error::ScanTimeout(timeout),
        )
        .await
    }

    async fn get_address_history_waterfalls_from_page(
        &self,
        address: &str,
        start_page: u32,
    ) -> Result<Vec<History>, Error> {
        let mut result = vec![];
        let mut page = start_page;

        loop {
            let url = format!(
                "{}/v2/waterfalls?addresses={}&page={}",
                self.base_url, address, page
            );
            let response = self.get_with_retry(&url).await?;
            let status = response.status().as_u16();
            let body = self.read_text(response).await?;

            if status != 200 {
                return Err(Error::Generic(body));
            }

            let waterfalls_result: WaterfallsResult = serde_json::from_str(&body)?;
            waterfalls_result.check_page(page)?;
            let has_more = waterfalls_result
                .has_more
                .as_ref()
                .is_some_and(|has_more| has_more.iter().any(|addr| addr == address));

            if let Some(chain_history) = waterfalls_result.txs_seen.get("addresses") {
                if let Some(history) = chain_history.first() {
                    result.extend(history.iter().cloned());
                }
            }

            if !has_more {
                return Ok(result);
            }

            page += 1;
        }
    }

    /// Scan the blockchain for the scripts generated by a watch-only wallet
    ///
    /// This method scans both external and internal address chains, stopping after finding
    /// 20 consecutive unused addresses (the gap limit) as recommended by
    /// [BIP44](https://github.com/bitcoin/bips/blob/master/bip-0044.mediawiki#address-gap-limit).
    ///
    /// Returns `Some(Update)` if any changes were found during scanning, or `None` if no changes
    /// were detected.
    ///
    /// To scan beyond the gap limit use [`crate::clients::blocking::BlockchainBackend::full_scan_to_index()`] instead.
    pub async fn full_scan<S: ScanState>(&self, state: &S) -> Result<Option<Update>, Error> {
        self.full_scan_to_index(state, 0).await
    }

    /// Scan the blockchain for the scripts generated by a watch-only wallet up to a specified derivation index
    ///
    /// While [`Self::full_scan()`] stops after finding 20 consecutive unused addresses (the gap limit),
    /// this method will scan at least up to the given derivation index. This is useful to prevent
    /// missing funds in cases where outputs exist beyond the gap limit.
    ///
    /// Will scan both external and internal address chains up to the given index for maximum safety,
    /// even though internal addresses may not need such deep scanning.
    ///
    /// If transactions are found beyond the gap limit during this scan, subsequent calls to
    /// [`Self::full_scan()`] will automatically scan up to the highest used index, preventing any
    /// previously-found transactions from being missed.
    ///
    /// The whole scan is bounded by the configured scan timeout and fails with
    /// [`Error::ScanTimeout`] if it does not complete in time.
    ///
    /// `state` is the wallet or a snapshot of it, like the [`crate::Wollet::state()`], or a
    /// pointer, reference or lock guard to either (e.g. `&Arc<Wollet>`, `&MutexGuard<Wollet>`),
    /// so that the wallet doesn't need to be borrowed, or locked, for the whole duration of the scan.
    ///
    /// See [`crate::blocking::BlockchainBackend::full_scan_to_index()`] for a blocking version of this method.
    pub async fn full_scan_to_index<S: ScanState>(
        &self,
        state: &S,
        index: u32,
    ) -> Result<Option<Update>, Error> {
        let timeout = self.scan_timeout;
        let state = state.scan_state();
        with_timeout(timeout, self.full_scan_to_index_inner(state, index), || {
            Error::ScanTimeout(timeout)
        })
        .await
    }

    async fn full_scan_to_index_inner<S: WolletState>(
        &self,
        state: &S,
        index: u32,
    ) -> Result<Option<Update>, Error> {
        if state.utxo_only() != self.utxo_only {
            return Err(Error::UtxoOnlyIncompatible);
        }
        let descriptor = state.descriptor();

        let Data {
            txid_height,
            scripts,
            last_unused,
            height_blockhash,
            height_timestamp,
            tip,
            unspent,
        } = if self.waterfalls {
            match self.get_history_waterfalls(&descriptor, state, index).await {
                Ok(d) => d,
                Err(Error::UsingWaterfallsWithElip151) => {
                    self.get_history(&descriptor, state, index, state.last_unused())
                        .await?
                }
                Err(e) => return Err(e),
            }
        } else {
            self.get_history(&descriptor, state, index, state.last_unused())
                .await?
        };

        let tip = if let Some(tip) = tip {
            self.header(tip).await?
        } else {
            self.tip().await?
        };

        let history_txs_id: HashSet<Txid> = txid_height.keys().cloned().collect();
        let new_txs = self
            .download_txs(&history_txs_id, &scripts, state, &descriptor)
            .await?;

        let history_txs_heights_plus_tip: HashSet<Height> = txid_height
            .values()
            .filter_map(|e| *e)
            .chain(std::iter::once(tip.height))
            .collect();
        let timestamps = self
            .download_headers(
                &history_txs_heights_plus_tip,
                &height_blockhash,
                &height_timestamp,
                state,
            )
            .await?;

        let cache_last_unused_external = state.last_unused()[Chain::External];
        let cache_last_unused_internal = state.last_unused()[Chain::Internal];

        let last_unused_changed = cache_last_unused_external != last_unused.external
            || cache_last_unused_internal != last_unused.internal;

        let txid_height_new: Vec<_> = txid_height
            .iter()
            .filter(|(k, v)| match state.heights().get(*k) {
                Some(e) => e != *v,
                None => true,
            })
            .map(|(k, v)| (*k, *v))
            .collect();
        let txid_height_delete: Vec<_> = state
            .heights()
            .keys()
            .filter(|k| !txid_height.contains_key(*k))
            .cloned()
            .collect();

        let changed = !new_txs.txs.is_empty()
            || !txid_height_new.is_empty()
            || !txid_height_delete.is_empty()
            || last_unused_changed
            || !scripts.is_empty()
            || !timestamps.is_empty()
            || state.tip() != (tip.height, tip.block_hash());

        if changed {
            log::debug!("something changed: !new_txs.txs.is_empty():{} !txid_height_new.is_empty():{} !txid_height_delete.is_empty():{} last_unused_changed:{} !scripts.is_empty():{} !timestamps.is_empty():{}", !new_txs.txs.is_empty(), !txid_height_new.is_empty(), !txid_height_delete.is_empty(), last_unused_changed, !scripts.is_empty(), !timestamps.is_empty() );

            let wollet_status = state.wollet_status();

            let scripts_with_blinding_pubkey: Vec<(_, _, _, _)> = scripts
                .iter()
                .map(|(script, (chain, child, blinding_pubkey))| {
                    (*chain, *child, script.clone(), *blinding_pubkey)
                })
                .collect();

            let update = Update {
                version: 4,
                wollet_status,
                new_txs,
                txid_height_new,
                txid_height_delete,
                timestamps,
                scripts_with_blinding_pubkey,
                tip,
                unspent,
                last_unused,
            };
            Ok(Some(update))
        } else {
            Ok(None)
        }
    }

    /// Async version of [`crate::blocking::BlockchainBackend::get_history()`]
    async fn get_history<S: WolletState>(
        &self,
        descriptor: &WolletDescriptor,
        state: &S,
        index: u32,
        last_unused: LastUnused,
    ) -> Result<Data, Error> {
        let mut data = Data::default();

        for descriptor in descriptor.as_single_descriptors()? {
            let mut batch_count = 0;
            let chain: Chain = (&descriptor).try_into().unwrap_or(Chain::External);
            let index = index.max(last_unused[chain]);
            loop {
                let batch = state.get_script_batch(batch_count, chain)?;

                let s: Vec<_> = batch.value.iter().map(|e| &e.0).collect();
                let result: Vec<Vec<History>> = self.get_scripts_history(&s).await?;
                if !batch.cached {
                    data.scripts.extend(batch.value);
                }
                let max = result
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(i, _)| i as u32)
                    .max();
                if let Some(max) = max {
                    match chain {
                        Chain::External => {
                            data.last_unused.external = 1 + max + batch_count * BATCH_SIZE
                        }
                        Chain::Internal => {
                            data.last_unused.internal = 1 + max + batch_count * BATCH_SIZE
                        }
                    }
                };

                let flattened: Vec<History> = result.into_iter().flatten().collect();

                if flattened.is_empty() && index <= 1 + batch_count * BATCH_SIZE {
                    break;
                }

                for el in flattened {
                    // el.height = -1 means unconfirmed with unconfirmed parents
                    // el.height =  0 means unconfirmed with confirmed parents
                    // but we threat those tx the same
                    let height = el.height.max(0);
                    let txid = el.txid;
                    if height == 0 {
                        data.txid_height.insert(txid, None);
                    } else {
                        data.txid_height.insert(txid, Some(height as u32));
                        if let Some(block_hash) = el.block_hash {
                            data.height_blockhash.insert(height as u32, block_hash);
                        }
                    }
                }

                batch_count += 1;

                if !descriptor.has_wildcard() {
                    // No wildcard, 1 loop is enough
                    return Ok(data);
                }
            }
        }
        Ok(data)
    }

    /// Returns the waterfall server recipient key using a cached value or by asking the server its key
    pub(crate) async fn waterfalls_server_recipient(&self) -> Result<Recipient, Error> {
        if let Some(r) = self
            .waterfalls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_recipient
            .as_ref()
        {
            return Ok(r.clone());
        }
        let url = format!("{}/v1/server_recipient", self.base_url);
        let response = self.get_with_retry(&url).await?;
        let status = response.status().as_u16();
        let body = self.read_text(response).await?;
        if status != 200 {
            return Err(Error::Generic(body));
        }
        let rec = Recipient::from_str(&body).map_err(|_| Error::CannotParseRecipientKey)?;
        self.waterfalls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_recipient = Some(rec.clone());
        Ok(rec)
    }

    /// Returns a descriptor, potentially encrypted if encryption is enabled.
    ///
    /// Uses cached encrypted descriptors when available to enable HTTP caching.
    async fn get_or_encrypt_descriptor(&self, base_desc: &str) -> Result<String, Error> {
        if self.waterfalls_avoid_encryption {
            return Ok(base_desc.to_string());
        }

        if let Some(encrypted_descriptor) = self
            .waterfalls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encrypted_descriptors
            .get(base_desc)
        {
            return Ok(encrypted_descriptor.clone());
        }

        let recipient = self.waterfalls_server_recipient().await?;
        let encrypted_descriptor = encrypt(base_desc, recipient)?;
        self.waterfalls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encrypted_descriptors
            .insert(base_desc.to_string(), encrypted_descriptor.clone());
        Ok(encrypted_descriptor)
    }

    /// Return the descriptor string to use with Waterfalls descriptor endpoints.
    ///
    /// This compatibility primitive is used internally by
    /// [`crate::clients::asyncr::WaterfallsClient`]
    /// for Waterfalls scans and subscriptions.
    ///
    /// The returned descriptor has key origin information stripped and is encrypted
    /// for the Waterfalls server recipient unless descriptor encryption has been
    /// explicitly disabled on this client.
    #[deprecated(
        since = "0.18.2",
        note = "use WaterfallsClient::waterfalls_descriptor instead"
    )]
    pub async fn waterfalls_descriptor(
        &self,
        descriptor: &WolletDescriptor,
    ) -> Result<String, Error> {
        if !self.waterfalls {
            return Err(Error::WaterfallsUnimplemented);
        }
        if descriptor.is_elip151() {
            return Err(Error::UsingWaterfallsWithElip151);
        }

        let base_desc = descriptor.bitcoin_descriptor_without_key_origin()?;
        self.get_or_encrypt_descriptor(&base_desc).await
    }

    /// The maximum duration of a full scan.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn scan_timeout(&self) -> Duration {
        self.scan_timeout
    }

    /// Fetch the history of the descriptor, including the follow-up pages of addresses with
    /// many transactions.
    pub(crate) async fn get_history_waterfalls<S: WolletState>(
        &self,
        descriptor: &WolletDescriptor,
        state: &S,
        to_index: u32,
    ) -> Result<Data, Error> {
        let descriptor_url = format!("{}/v2/waterfalls", self.base_url);
        if descriptor.is_elip151() {
            return Err(Error::UsingWaterfallsWithElip151);
        }
        let base_desc = descriptor.bitcoin_descriptor_without_key_origin()?;

        let mut page: u32 = 0;
        let mut data = Data::default();
        let mut scripts_by_address = HashMap::new();
        let mut has_more = HashSet::new();
        let mut retry_count = 0;
        // Number of addresses actually derived in this scan (cache misses):
        // derivation is the CPU-bound part of the page loop, we yield regularly
        // so the scan stays cancellable while it runs.
        let mut new_derivations: usize = 0;
        const MAX_RETRIES: usize = 1;

        loop {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            // Log the full URL including query parameters
            log::debug!(
                "Requesting URL: {}?descriptor={}&page={}&to_index={}&utxo_only={}",
                descriptor_url,
                url_encode_descriptor(&base_desc),
                page,
                to_index,
                self.utxo_only
            );

            let desc = self.get_or_encrypt_descriptor(&base_desc).await?;

            let full_url = format!(
                "{}?descriptor={}&page={}&to_index={}&utxo_only={}",
                descriptor_url,
                url_encode_descriptor(&desc),
                page,
                to_index,
                self.utxo_only
            );
            let response = self.get_with_retry(&full_url).await?;

            let status = response.status();
            let body = self.read_text(response).await?;

            if status != StatusCode::OK {
                if status == StatusCode::UNPROCESSABLE_ENTITY && retry_count < MAX_RETRIES {
                    // This can be caused by a change in server recipient.
                    // Clear the recipient and descriptor cache and force a retry
                    let mut cache = self
                        .waterfalls_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cache.encrypted_descriptors.clear();
                    cache.server_recipient = None;
                    retry_count += 1;
                    continue;
                }
                return Err(Error::Generic(body));
            }

            let waterfalls_result: WaterfallsResult = serde_json::from_str(&body)?;
            waterfalls_result.check_page(page)?;
            if let Some(addresses) = &waterfalls_result.has_more {
                has_more.extend(addresses.iter().cloned());
            }

            for (desc, chain_history) in waterfalls_result.txs_seen.iter() {
                let desc: elements_miniscript::Descriptor<DescriptorPublicKey> = desc.parse()?;

                // NOTE: in case of descriptors without path ending, the Chain will be wrong, and the
                // `Data::scripts` will be wrong too, this doesn't seem to impact the correctness of the scan.
                let chain: Chain = (&desc).try_into().unwrap_or(Chain::External);

                let max = chain_history
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(i, _)| i as u32)
                    .max();
                if let Some(max) = max {
                    data.last_unused[chain] = max + 1;
                }
                for (i, script_history) in chain_history.iter().enumerate() {
                    let child =
                        ChildNumber::from(page * WATERFALLS_MAX_ADDRESSES as u32 + i as u32);
                    let (script, blinding_pubkey, cached) = state.get_or_derive(chain, child)?;
                    if !cached {
                        data.scripts
                            .insert(script.clone(), (chain, child, blinding_pubkey));
                        new_derivations += 1;
                        if new_derivations.is_multiple_of(WATERFALLS_DERIVATION_YIELD_EVERY) {
                            async_yield().await;
                        }
                    }
                    if let Some(address) =
                        Address::from_script(&script, None, self.network.address_params())
                    {
                        scripts_by_address.insert(
                            address.to_string(),
                            (script.clone(), chain, child, blinding_pubkey),
                        );
                    }

                    for tx_seen in script_history {
                        if self.utxo_only {
                            data.unspent
                                .push((waterfalls_outpoint(tx_seen)?, script.clone()));
                        }
                        merge_waterfalls_history(&mut data, tx_seen);
                    }
                }
            }
            data.tip = waterfalls_result.tip;

            let total = waterfalls_result
                .txs_seen
                .values()
                .map(|chain_history| chain_history.len())
                .max()
                .unwrap_or(0);

            if total < WATERFALLS_MAX_ADDRESSES {
                break;
            }
            page += 1;
        }

        if self.utxo_only && !has_more.is_empty() {
            // This is non-hittable because waterfalls return an error in this case, however we keep this
            // as defensive measure
            return Err(Error::Generic(
                "Waterfalls does not support paginated reused-address history in utxo_only mode"
                    .to_string(),
            ));
        }

        for address in has_more {
            let Some((script, chain, child, blinding_pubkey)) =
                scripts_by_address.get(&address).cloned()
            else {
                // Test are not covering here because LWK doesn't support descriptor generating script not rendering to addresses
                return Err(Error::Generic(format!(
                    "Waterfalls returned has_more for unsupported script: {address}"
                )));
            };
            data.scripts
                .insert(script.clone(), (chain, child, blinding_pubkey));
            for tx_seen in self
                .get_address_history_waterfalls_from_page(&address, 1)
                .await?
            {
                if self.utxo_only {
                    data.unspent
                        .push((waterfalls_outpoint(&tx_seen)?, script.clone()));
                }
                merge_waterfalls_history(&mut data, &tx_seen);
            }
        }

        Ok(data)
    }

    /// Query the last used derivation index for a descriptor from the waterfalls server.
    ///
    /// This method queries the waterfalls `/v1/last_used_index` endpoint to get the last used
    /// derivation index for both external and internal chains of the given descriptor.
    ///
    /// # Errors
    ///
    /// Returns `Error::WaterfallsUnimplemented` if this client was not configured with waterfalls support.
    /// Returns `Error::UsingWaterfallsWithElip151` if the descriptor uses ELIP151 blinding.
    pub async fn last_used_index(
        &self,
        descriptor: &WolletDescriptor,
    ) -> Result<LastUsedIndexResponse, Error> {
        #[allow(deprecated)]
        let desc = self.waterfalls_descriptor(descriptor).await?;

        let url = format!(
            "{}/v1/last_used_index?descriptor={}",
            self.base_url,
            url_encode_descriptor(&desc)
        );

        let response = self.get_with_retry(&url).await?;
        let status = response.status();
        let body = self.read_text(response).await?;

        if status != StatusCode::OK {
            return Err(Error::Generic(body));
        }

        let result: LastUsedIndexResponse = serde_json::from_str(&body)?;
        Ok(result)
    }

    /// Avoid encrypting the descriptor when calling the waterfalls endpoint.
    #[deprecated(
        since = "0.18.2",
        note = "use WaterfallsClient::avoid_encryption instead"
    )]
    pub fn avoid_encryption(&mut self) {
        self.waterfalls_avoid_encryption = true;
    }

    /// Set the waterfalls server recipient key. This is used to encrypt the descriptor when calling the waterfalls endpoint.
    #[deprecated(
        since = "0.18.2",
        note = "use WaterfallsClient::set_waterfalls_server_recipient instead"
    )]
    pub fn set_waterfalls_server_recipient(&mut self, recipient: Recipient) {
        self.waterfalls_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_recipient = Some(recipient);
    }

    async fn download_txs<S: WolletState>(
        &self,
        history_txs_id: &HashSet<Txid>,
        scripts: &HashMap<Script, (Chain, ChildNumber, Option<BlindingPublicKey>)>,
        state: &S,
        descriptor: &WolletDescriptor,
    ) -> Result<DownloadTxResult, Error> {
        let mut txs = vec![];
        let mut unblinds = vec![];

        let txs_in_db = state.txs();
        let txs_to_download: Vec<Txid> = history_txs_id.difference(&txs_in_db).cloned().collect();

        let mut stream = iter(txs_to_download.iter().cloned())
            .map(|txid| async move {
                let tx = self.get_transaction(txid).await?;
                Ok::<(Txid, elements::Transaction), Error>((txid, tx))
            })
            .buffer_unordered(self.concurrency);

        while let Some(result) = stream.next().await {
            match result {
                Ok((txid, tx)) => {
                    for (i, output) in tx.output.iter().enumerate() {
                        // could be the searched script it's not yet in the cache, because created in the current run, thus it's searched also in the `scripts`
                        if state.paths().contains_key(&output.script_pubkey)
                            || scripts.contains_key(&output.script_pubkey)
                        {
                            let vout = i as u32;
                            let outpoint = OutPoint { txid, vout };

                            match try_unblind(output, descriptor) {
                                    Ok(unblinded) => unblinds.push((outpoint, unblinded)),
                                    Err(_) => log::info!("{outpoint} cannot unblind, ignoring (could be sender messed up with the blinding process)"),
                                }
                        }
                    }

                    txs.push((txid, tx));
                }
                Err(e) => return Err(e),
            }
        }

        Ok(DownloadTxResult { txs, unblinds })
    }

    async fn download_headers<S: WolletState>(
        &self,
        history_txs_heights_plus_tip: &HashSet<Height>,
        height_blockhash: &HashMap<Height, BlockHash>,
        height_timestamp: &HashMap<Height, Timestamp>,
        state: &S,
    ) -> Result<Vec<(Height, Timestamp)>, Error> {
        let mut result = vec![];
        let heights_in_db: HashSet<Height> = state.timestamps().keys().cloned().collect();
        let heights_in_response: HashSet<Height> = height_timestamp.keys().cloned().collect();
        let heights_in_both: HashSet<Height> =
            heights_in_db.union(&heights_in_response).cloned().collect();

        let heights_to_download: Vec<Height> = history_txs_heights_plus_tip
            .difference(&heights_in_both)
            .cloned()
            .collect();
        if !heights_to_download.is_empty() {
            for h in self
                .get_headers(&heights_to_download, height_blockhash)
                .await?
            {
                result.push((h.height, h.time))
            }

            log::debug!("{} headers_downloaded", heights_to_download.len());
        }

        let heights_to_insert = height_timestamp
            .iter()
            .filter(|e| !heights_in_db.contains(e.0))
            .map(|(h, t)| (*h, *t));
        result.extend(heights_to_insert);

        Ok(result)
    }

    #[allow(unused)]
    pub(crate) fn capabilities(&self) -> HashSet<Capability> {
        if self.waterfalls {
            vec![Capability::Waterfalls].into_iter().collect()
        } else {
            HashSet::new()
        }
    }

    /// Return the number of network requests made by this client.
    pub fn requests(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn get_with_retry(&self, url: &str) -> Result<Response, Error> {
        self.send_with_retry(url, None, true, true).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn get_with_retry_no_timeout(&self, url: &str) -> Result<Response, Error> {
        self.send_with_retry(url, None, false, true).await
    }

    async fn post_with_retry(&self, url: &str, body: &str) -> Result<Response, Error> {
        self.send_with_retry(url, Some(body), true, false).await
    }

    async fn send_with_retry(
        &self,
        url: &str,
        post_body: Option<&str>,
        apply_timeout: bool,
        allow_422: bool,
    ) -> Result<Response, Error> {
        const MAX_BACKOFF_EXP: u32 = 5;
        const MAX_RETRY_WAIT_SECS: u64 = 60;

        let mut num_attempts: u32 = 0;
        let mut refreshed_token = false;

        loop {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let builder = match post_body {
                Some(body) => self.client.post(url).body(body.to_owned()),
                None => self.client.get(url),
            };
            let builder = match (apply_timeout, self.timeout) {
                (true, Some(timeout)) => builder.timeout(timeout),
                _ => builder,
            };
            let (builder, used_token) = self.authorize(builder).await?;
            let response = builder.send().await?;

            let status = response.status();
            let level = if status == 200 {
                log::Level::Trace
            } else {
                log::Level::Info
            };
            log::log!(
                level,
                "{} status_code:{} - body bytes:{:?}",
                &url,
                status,
                response.content_length(),
            );

            // 429 Too many requests
            // 503 Service Temporarily Unavailable
            if status == 429 || status == 503 {
                if num_attempts + 1 >= self.max_attempts {
                    if status == 429 {
                        return Err(Error::RateLimited);
                    }
                    return Err(error_for_status(url, response).await);
                }

                let retry_after_secs = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|s| s.min(MAX_RETRY_WAIT_SECS));

                // Release the connection before backing off: holding the response
                // open during the sleep keeps its socket busy for nothing.
                drop(response);

                let wait_secs =
                    retry_after_secs.unwrap_or_else(|| 1u64 << num_attempts.min(MAX_BACKOFF_EXP));
                let wait_ms = if wait_secs == 0 {
                    0
                } else {
                    let jitter_ms = rand::random::<u64>() % 250;
                    wait_secs.saturating_mul(1000).saturating_add(jitter_ms)
                };

                log::debug!("{url:?} waiting {wait_ms}ms");

                async_sleep(wait_ms).await?;
                num_attempts += 1;
            } else if status == 401 {
                if matches!(self.token_provider, TokenProvider::Blockstream { .. })
                    && !refreshed_token
                {
                    // 401 Unauthorized, the token is expired, so refresh it once without
                    // consuming the 429/503 attempt budget. Only clear the cached token if
                    // it is still the one this request used: a concurrent 401 may have
                    // already refreshed it, and clearing the fresh token would force an
                    // unnecessary re-fetch.
                    let mut cached_token = self.token.lock().await;
                    if cached_token.as_ref() == used_token.as_ref() {
                        *cached_token = None;
                    }
                    refreshed_token = true;
                } else {
                    return Err(Error::AuthenticationRequired);
                }
            } else if !(status.is_success() || allow_422 && status == 422) {
                // Surface the server's status and message instead of letting
                // callers misparse an error body (e.g. a JSON `{"error": ...}`)
                // as the expected success payload.
                //
                // 422 Unprocessable Entity is passed through untouched on GETs: the
                // Waterfalls history path (`get_history_waterfalls`) treats it
                // as a signal that the server recipient rotated and recovers by
                // clearing its caches and retrying.
                return Err(error_for_status(url, response).await);
            } else {
                return Ok(response);
            }
        }
    }

    /// Read a response body, failing as soon as it exceeds the configured size.
    ///
    /// The size is counted as the body streams in, `Content-Length` is not trusted.
    async fn read_body(&self, response: Response) -> Result<Vec<u8>, Error> {
        let limit = self.max_response_size;
        match read_body_up_to(response, limit).await? {
            (_, true) => Err(Error::ResponseTooLarge { limit }),
            (body, false) => Ok(body),
        }
    }

    /// Like [`Self::read_body`], for UTF-8 text responses.
    async fn read_text(&self, response: Response) -> Result<String, Error> {
        String::from_utf8(self.read_body(response).await?)
            .map_err(|e| Error::Generic(format!("invalid response UTF-8: {e}")))
    }

    /// Returns true if the wallet has any tx using the first gap_limit addresses (default 20)
    ///
    /// Note: if the descriptor does not have a wildcard, gap limit is ignored.
    pub async fn has_txs(
        &self,
        descriptor: &WolletDescriptor,
        gap_limit: Option<u32>,
    ) -> Result<bool, Error> {
        let limit = gap_limit.unwrap_or(20);

        let scripts = descriptor.derive_scripts_to_gap_limit(limit)?;
        if scripts.is_empty() {
            return Ok(false);
        }

        let histories = self
            .get_scripts_history(&scripts.iter().collect::<Vec<_>>())
            .await?;
        let has_any_tx = histories.into_iter().any(|history| !history.is_empty());

        Ok(has_any_tx)
    }

    /// Set the `Authorization` header on `builder`, fetching the OAuth token if needed.
    ///
    /// Returns the builder together with the token used, `None` when no
    /// `TokenProvider::Blockstream` token was involved: `send_with_retry` needs it
    /// to compare-and-clear the cached token after a `401`.
    async fn authorize(
        &self,
        builder: RequestBuilder,
    ) -> Result<(RequestBuilder, Option<String>), Error> {
        Ok(match &self.token_provider {
            TokenProvider::None => (builder, None),
            TokenProvider::Static(token) => (
                builder.header("Authorization", format!("Bearer {token}")),
                None,
            ),
            TokenProvider::Blockstream {
                url,
                client_id,
                client_secret,
            } => {
                let mut cached_token = self.token.lock().await;
                match cached_token.as_mut() {
                    Some(token) => (
                        builder.header("Authorization", format!("Bearer {token}")),
                        Some(token.clone()),
                    ),
                    None => {
                        log::debug!("fetching authentication token");
                        let token = fetch_oauth_token(
                            &self.client,
                            url,
                            client_id,
                            client_secret,
                            self.timeout,
                        )
                        .await?;
                        *cached_token = Some(token.clone());
                        (
                            builder.header("Authorization", format!("Bearer {token}")),
                            Some(token),
                        )
                    }
                }
            }
        })
    }
}

impl EsploraClient {
    /// Clone this client with a fresh request counter.
    pub fn clone_empty(&self) -> Self {
        let mut client = self.clone();
        client.requests = Arc::new(AtomicUsize::new(0));
        client
    }
}

impl EsploraClientBuilder {
    /// Consume the builder and build a new [`EsploraClient`]
    pub fn build(self) -> Result<EsploraClient, Error> {
        if !self.waterfalls && self.utxo_only {
            return Err(Error::Generic(
                "UTXO only can be used only with waterfalls".to_string(),
            ));
        }
        let headers = (&self.headers).try_into().expect("Expected valid headers");
        let builder = reqwest::Client::builder().default_headers(headers);
        #[cfg(not(target_arch = "wasm32"))]
        let builder = match &self.proxy {
            Some(proxy) => builder.proxy(reqwest::Proxy::all(proxy)?),
            None => builder,
        };
        let timeout = self
            .timeout
            .map(|t| std::time::Duration::from_secs(t as u64));
        let client = builder.build()?;
        Ok(EsploraClient {
            client,
            base_url: self.base_url.clone(),
            tip_hash_url: format!("{}/blocks/tip/hash", self.base_url),
            broadcast_url: format!("{}/tx", self.base_url),
            waterfalls: self.waterfalls,
            utxo_only: self.utxo_only,
            waterfalls_cache: Arc::new(std::sync::Mutex::new(WaterfallsCache::default())),
            waterfalls_avoid_encryption: false,
            network: self.network,
            concurrency: self.concurrency.unwrap_or(1),
            requests: Arc::new(AtomicUsize::new(0)),
            token_provider: self.token_provider,
            timeout,
            max_response_size: self.max_response_size,
            scan_timeout: self.scan_timeout,
            max_attempts: self.max_attempts,
            #[cfg(not(target_arch = "wasm32"))]
            token: Arc::new(tokio::sync::Mutex::new(None)),
            #[cfg(target_arch = "wasm32")]
            token: Arc::new(futures::lock::Mutex::new(None)),
        })
    }
}

impl From<EsploraTx> for History {
    fn from(value: EsploraTx) -> Self {
        History {
            txid: value.txid,
            height: value.status.block_height.unwrap_or(-1),
            block_hash: value.status.block_hash,
            block_timestamp: None,
            v: 0,
        }
    }
}

#[derive(Deserialize)]
struct EsploraTx {
    txid: elements::Txid,
    status: Status,
}

#[derive(Deserialize)]
struct Status {
    block_height: Option<i32>,
    block_hash: Option<BlockHash>,
}

/// The result of a "waterfalls" descriptor endpoint call
#[derive(Deserialize)]
struct WaterfallsResult {
    pub txs_seen: HashMap<String, Vec<Vec<History>>>,
    pub page: u16,
    pub tip: Option<BlockHash>,
    pub has_more: Option<Vec<String>>,
}

impl WaterfallsResult {
    /// Error if the server returned a different page than the requested one.
    ///
    /// Derivation indexes are computed from the requested page, the returned page is only
    /// checked to detect servers ignoring the page parameter.
    fn check_page(&self, requested: u32) -> Result<(), Error> {
        if u32::from(self.page) != requested {
            return Err(Error::WaterfallsUnexpectedPage {
                requested,
                returned: self.page,
            });
        }
        Ok(())
    }
}

/// Response from the last_used_index endpoint
///
/// Returns the highest derivation index that has been used (has transaction history)
/// for both external and internal chains. This is useful for quickly determining
/// the next unused address without downloading full transaction history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LastUsedIndexResponse {
    /// Last used index on the external (receive) chain, or None if no addresses have been used.
    pub external: Option<u32>,
    /// Last used index on the internal (change) chain, or None if no addresses have been used.
    pub internal: Option<u32>,
    /// Current blockchain tip hash for reference.
    pub tip: Option<BlockHash>,
}

/// Merge one Waterfalls history entry into scan data, preserving confirmation metadata.
fn merge_waterfalls_history(data: &mut Data, tx_seen: &History) {
    let height = if tx_seen.height > 0 {
        Some(tx_seen.height as u32)
    } else {
        None
    };
    if let Some(height) = height.as_ref() {
        if let Some(block_hash) = tx_seen.block_hash.as_ref() {
            data.height_blockhash.insert(*height, *block_hash);
        }
        if let Some(ts) = tx_seen.block_timestamp.as_ref() {
            data.height_timestamp.insert(*height, *ts);
        }
    }

    data.txid_height.insert(tx_seen.txid, height);
}

fn waterfalls_outpoint(tx_seen: &History) -> Result<OutPoint, Error> {
    // Waterfalls serializes output positions as vout + 1; 0 is undefined and negative values
    // refer to inputs, neither of which can identify an unspent output.
    let vout = tx_seen
        .v
        .checked_sub(1)
        .and_then(|vout| u32::try_from(vout).ok())
        .ok_or_else(|| {
            Error::Generic(format!(
                "Waterfalls UTXO entry has invalid output index {} for txid {}",
                tx_seen.v, tx_seen.txid
            ))
        })?;
    Ok(OutPoint::new(tx_seen.txid, vout))
}

/// Encrypt a plaintext using a recipient key
///
/// This can be used to encrypt a descriptor to share with a "waterfalls" server
fn encrypt(plaintext: &str, recipient: Recipient) -> Result<String, Error> {
    let recipients = [recipient];
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|e| e as &dyn age::Recipient))
            .expect("we provided a recipient");

    let mut encrypted = vec![];
    let mut writer = encryptor
        .wrap_output(&mut encrypted)
        .map_err(|_| Error::CannotEncrypt)?;
    writer.write_all(plaintext.as_ref())?;
    writer.finish()?;
    let result = base64::prelude::BASE64_STANDARD_NO_PAD.encode(encrypted);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        str::FromStr,
        thread,
        time::{Duration, Instant},
    };

    use crate::{
        asyncr::{EsploraClientBuilder, WaterfallsClientBuilder},
        clients::{asyncr::async_sleep, oauth::fetch_oauth_token, Data, History, TokenProvider},
        Error, Network, WolletBuilder, WolletDescriptor,
    };

    use super::{merge_waterfalls_history, waterfalls_outpoint, EsploraClient};
    use base64::Engine;
    use elements::{
        encode::{Decodable, Encodable},
        hash_types::TxMerkleNode,
        hex::DisplayHex,
        BlockExtData, BlockHash, BlockHeader, Transaction,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::time::sleep;

    async fn get_block(base_url: &str, hash: BlockHash) -> elements::Block {
        let url = format!("{base_url}/block/{hash}/raw");
        let client = EsploraClient::new(Network::Liquid, base_url);
        let response = client.get_with_retry(&url).await.unwrap();
        elements::Block::consensus_decode(&response.bytes().await.unwrap()[..]).unwrap()
    }

    #[ignore = "Should be integration test, but it is testing private function"]
    #[tokio::test]
    async fn esplora_wasm_local() {
        let env = lwk_test_util::TestEnvBuilder::from_env()
            .with_esplora()
            .build();

        test_esplora_url(&env.esplora_url()).await;
    }

    #[tokio::test]
    async fn sleep_test() {
        // TODO this doesn't last a second when run, is it right?
        async_sleep(1).await.unwrap();
    }

    #[tokio::test]
    async fn waterfalls_descriptor_is_encrypted_and_cached() {
        let desc_str = "ct(slip77(ab5824f4477b4ebb00a132adfd8eb0b7935cf24f6ac151add5d1913db374ce92),elwpkh([759db348/84'/1'/0']tpubDCRMaF33e44pcJj534LXVhFbHibPbJ5vuLhSSPFAw57kYURv4tzXFL6LSnd78bkjqdmE3USedkbpXJUPA1tdzKfuYSL7PianceqAhwL2UkA/<0;1>/*))#cch6wrnp";
        let desc: WolletDescriptor = desc_str.parse().unwrap();
        let expected = desc.bitcoin_descriptor_without_key_origin().unwrap();
        let identity = age::x25519::Identity::generate();

        let mut client = WaterfallsClientBuilder::new("http://example.com", Network::Liquid)
            .build()
            .unwrap();
        client.set_waterfalls_server_recipient(identity.to_public());

        let encrypted = client.waterfalls_descriptor(&desc).await.unwrap();
        assert_ne!(encrypted, expected);
        assert_eq!(
            encrypted,
            client.waterfalls_descriptor(&desc).await.unwrap()
        );

        let encrypted = base64::prelude::BASE64_STANDARD_NO_PAD
            .decode(encrypted)
            .unwrap();
        let mut reader = age::Decryptor::new(&encrypted[..])
            .unwrap()
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .unwrap();
        let mut decrypted = String::new();
        reader.read_to_string(&mut decrypted).unwrap();
        assert_eq!(decrypted, expected);
    }

    #[test]
    fn test_merge_waterfalls_history() {
        let txid = elements::Txid::from_str(
            "6ac214c3833ee06f7a30636dac66f0e5c025ece2693cc3f85a8c22fb2dcb2fa1",
        )
        .unwrap();
        let block_hash =
            BlockHash::from_str("2f7499435ae332f8a94e330ad1a28914e560eab5acee430bd50e446a66d89e1a")
                .unwrap();
        let mut data = Data::default();

        merge_waterfalls_history(
            &mut data,
            &History {
                txid,
                height: 123,
                block_hash: Some(block_hash),
                block_timestamp: Some(456),
                v: 0,
            },
        );

        assert_eq!(data.txid_height.get(&txid), Some(&Some(123)));
        assert_eq!(data.height_blockhash.get(&123), Some(&block_hash));
        assert_eq!(data.height_timestamp.get(&123), Some(&456));

        merge_waterfalls_history(
            &mut data,
            &History {
                txid,
                height: 0,
                block_hash: None,
                block_timestamp: None,
                v: 0,
            },
        );

        assert_eq!(data.txid_height.get(&txid), Some(&None));
        assert_eq!(data.height_blockhash.get(&123), Some(&block_hash));
        assert_eq!(data.height_timestamp.get(&123), Some(&456));
    }

    #[test]
    fn test_waterfalls_outpoint_uses_one_based_vout() {
        let txid = elements::Txid::from_str(
            "6ac214c3833ee06f7a30636dac66f0e5c025ece2693cc3f85a8c22fb2dcb2fa1",
        )
        .unwrap();
        let history = History {
            txid,
            height: 1,
            block_hash: None,
            block_timestamp: None,
            v: 1,
        };

        assert_eq!(waterfalls_outpoint(&history).unwrap().vout, 0);

        let history = History { v: 0, ..history };
        assert!(waterfalls_outpoint(&history).is_err());

        let history = History { v: -1, ..history };
        assert!(waterfalls_outpoint(&history).is_err());
    }

    #[ignore]
    #[tokio::test]
    async fn esplora_wasm_testnet() {
        test_esplora_url("https://blockstream.info/liquidtestnet/api").await;
        test_esplora_url("https://liquid.network/liquidtestnet/api").await;
        test_esplora_url("https://waterfalls.liquidwebwallet.org/liquidtestnet/api").await;

        test_esplora_url("https://blockstream.info/liquid/api").await;
        test_esplora_url("https://liquid.network/liquid/api").await;
        test_esplora_url("https://waterfalls.liquidwebwallet.org/liquid/api").await;
    }

    async fn test_esplora_url(esplora_url: &str) {
        let (network, txid) = if esplora_url.contains("liquidtestnet") {
            (
                Network::TestnetLiquid,
                "0471d2f856b3fdbc4397af272bee1660b77aaf9a4aeb86fdd96110ce00f2b158",
            )
        } else if esplora_url.contains("liquid") {
            (
                Network::Liquid,
                "efb331fb5051a3b638ddbe719482dcb5232096448bd0a73550408c84bc2269ea",
            )
        } else {
            (
                Network::default_regtest(),
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
        };
        let is_waterfalls = esplora_url.contains("waterfalls");
        let client = EsploraClient::new(network, esplora_url);
        let header = client.tip().await.unwrap();
        assert!(header.height > 100);

        let headers = client.get_headers(&[0], &HashMap::new()).await.unwrap();
        let genesis_header = &headers[0];
        assert_eq!(genesis_header.height, 0);

        if !is_waterfalls {
            // waterfalls doesn't have the block endpoint
            let _ = get_block(esplora_url, genesis_header.block_hash()).await;
        }
        let txid = elements::Txid::from_str(txid).unwrap();

        let tx = client.get_transaction(txid).await.unwrap();
        assert_eq!(tx.txid(), txid);

        // Test get_transactions method with the same txid
        let txs_batch = client.get_transactions(&[txid]).await.unwrap();
        assert_eq!(txs_batch.len(), 1);
        assert_eq!(txs_batch[0].txid(), txid);

        let existing_script =
            elements::Script::from_hex_no_prefix("001414fe45f2c2a2b7c00d0940d694a3b6af6c9bf165")
                .unwrap();

        let histories = client
            .get_scripts_history(&[&existing_script])
            .await
            .unwrap();
        assert!(!histories.is_empty())
    }

    #[test]
    fn test_esplora_client_builder_error() {
        #[allow(deprecated)]
        let client = crate::asyncr::EsploraClientBuilder::new("", Network::Liquid)
            .waterfalls(false)
            .utxo_only(true)
            .build();
        assert!(client.is_err());
    }

    /// Regression test for the 422 carve-out in `get_with_retry`.
    ///
    /// A 422 must be surfaced as `Ok(response)`, not turned into an error: the
    /// Waterfalls history path relies on receiving the 422 to detect a decryption
    /// failure (e.g. a rotated server recipient key) and recover by clearing its
    /// caches and retrying. Erroring here would make that recovery unreachable.
    /// Other non-success statuses must still become errors.
    #[tokio::test]
    async fn get_with_retry_passes_422_through() {
        // 422 is passed through so the caller can run its recovery.
        let base = lwk_test_util::serve_http_response(
            "422 Unprocessable Entity",
            "text/plain",
            "CannotDecrypt",
            false,
        );
        let client = EsploraClient::new(Network::Liquid, &base);
        let response = client.get_with_retry(&base).await.unwrap();
        assert_eq!(response.status().as_u16(), 422);

        // A genuine server error is still surfaced as an Err.
        let base = lwk_test_util::serve_http_response(
            "500 Internal Server Error",
            "text/plain",
            "boom",
            false,
        );
        let client = EsploraClient::new(Network::Liquid, &base);
        assert!(client.get_with_retry(&base).await.is_err());
    }

    /// Regression test: `get_with_retry` must not loop on repeated 401s (and fails immediately
    /// without retrying when no refreshable token provider is configured).
    #[tokio::test]
    async fn get_with_retry_401_not_retried() {
        let base = lwk_test_util::serve_http_response("401 Unauthorized", "text/plain", "", false);
        let client = EsploraClient::new(Network::Liquid, &base);
        assert!(matches!(
            client.get_with_retry(&base).await,
            Err(Error::AuthenticationRequired)
        ));

        assert_eq!(client.requests(), 1);
    }

    /// The cached OAuth token and the request headers must never appear in
    /// the client `Debug` output.
    #[tokio::test]
    async fn debug_does_not_leak_cached_token() {
        let sentinel = "sentinel-oauth-token";
        let header_sentinel = "sentinel-authorization-header";
        let client = EsploraClientBuilder::new("http://example.com", Network::Liquid)
            .header("Authorization".to_string(), header_sentinel.to_string())
            .build()
            .unwrap();
        *client.token.lock().await = Some(sentinel.to_string());
        let debug = format!("{client:?}");
        assert!(!debug.contains(sentinel), "{debug}");
        assert!(!debug.contains(header_sentinel), "{debug}");
    }

    /// The default builder makes exactly 6 attempts against a server that keeps
    /// answering 503; `Retry-After: 0` keeps the test free of real backoff waits.
    #[tokio::test]
    async fn get_with_retry_default_attempts_pinned() {
        let responses = vec![
            (
                "503 Service Unavailable",
                vec![("Retry-After", "0")],
                "down",
            );
            6
        ];
        let (base, reqs) = serve_http_sequence(responses);
        let client = EsploraClientBuilder::new(&base, Network::Liquid)
            .build()
            .unwrap();
        let err = client.tip().await.unwrap_err();
        assert!(
            matches!(&err, Error::EsploraHttpError { status: 503, .. }),
            "{err:?}"
        );
        assert_eq!(reqs.load(Ordering::Relaxed), 6);
        assert_eq!(client.requests(), 6);
    }

    #[ignore = "requires internet connection and env vars"]
    #[tokio::test]
    async fn esplora_authenticated() {
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let staging_login = "https://login.staging.blockstream.com/realms/blockstream-public/protocol/openid-connect/token";

        let token_id = fetch_oauth_token(
            &reqwest::Client::new(),
            staging_login,
            &client_id,
            &client_secret,
            None,
        )
        .await
        .unwrap();

        let client = EsploraClientBuilder::new(
            "https://enterprise.staging.blockstream.info/liquid/api",
            Network::Liquid,
        )
        .token_provider(TokenProvider::Static(token_id))
        .build()
        .unwrap();

        let tip = client.tip().await.unwrap();
        assert!(tip.height > 100);

        let client = EsploraClientBuilder::new(
            "https://enterprise.staging.blockstream.info/liquid/api",
            Network::Liquid,
        )
        .token_provider(TokenProvider::Blockstream {
            url: staging_login.to_string(),
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
        })
        .build()
        .unwrap();

        let tip = client.tip().await.unwrap();
        assert!(tip.height > 100);
    }

    #[ignore = "requires internet connection and env vars"]
    #[tokio::test]
    async fn esplora_authenticated_wallet_scan_staging() {
        esplora_authenticated_wallet_scan_env(".staging.").await;
    }

    #[ignore = "requires internet connection and env vars"]
    #[tokio::test]
    async fn esplora_authenticated_wallet_scan_uat() {
        esplora_authenticated_wallet_scan_env(".uat.").await;
    }

    #[ignore = "requires internet connection and env vars"]
    #[tokio::test]
    async fn esplora_authenticated_wallet_scan_prod() {
        esplora_authenticated_wallet_scan_env(".").await;
    }

    async fn esplora_authenticated_wallet_scan_env(env: &str) {
        lwk_test_util::init_logging();
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let staging_login = format!("https://login{env}blockstream.com/realms/blockstream-public/protocol/openid-connect/token");

        for waterfalls in [false, true] {
            log::info!("starting testing with waterfalls={waterfalls}");
            let base_url = if waterfalls {
                format!("https://enterprise{env}blockstream.info/liquid/api/waterfalls")
            } else {
                format!("https://enterprise{env}blockstream.info/liquid/api")
            };
            #[allow(deprecated)]
            let client = EsploraClientBuilder::new(&base_url, Network::Liquid)
                .token_provider(TokenProvider::Blockstream {
                    url: staging_login.to_string(),
                    client_id: client_id.clone(),
                    client_secret: client_secret.clone(),
                })
                .waterfalls(waterfalls)
                .concurrency(4)
                .build()
                .unwrap();

            // Get mainnet descriptor from test data
            let descriptor_str = lwk_test_util::descriptor_pset_usdt_no_contracts();
            let descriptor: WolletDescriptor = descriptor_str.parse().unwrap();

            // Create wallet
            let mut wollet = WolletBuilder::new(Network::Liquid, descriptor)
                .build()
                .unwrap();

            // Perform full scan
            let update = client.full_scan(&wollet).await.unwrap();

            assert!(update.is_some());
            wollet.apply_update(update.unwrap()).unwrap();
            assert!(wollet.transactions().unwrap().len() > 16);
            log::info!("ending testing with waterfalls={waterfalls}");
        }
    }

    #[ignore = "requires internet connection and env vars"]
    #[tokio::test]
    async fn esplora_authenticated_refresh() {
        lwk_test_util::init_logging();
        let client_id = std::env::var("CLIENT_ID").unwrap();
        let client_secret = std::env::var("CLIENT_SECRET").unwrap();
        let staging_login = "https://login.staging.blockstream.com/realms/blockstream-public/protocol/openid-connect/token";

        let client = EsploraClientBuilder::new(
            "https://enterprise.staging.blockstream.info/liquid/api",
            Network::Liquid,
        )
        .token_provider(TokenProvider::Blockstream {
            url: staging_login.to_string(),
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
        })
        .build()
        .unwrap();

        for _ in 0..10 {
            // token expires in 300 seconds, thus this code should trigger that and the logs should show "fetching authentication token"
            let tip = client.tip().await.unwrap();
            log::info!("tip height: {}", tip.height);
            assert!(tip.height > 100);
            sleep(Duration::from_secs(60)).await;
        }
    }

    /// Start a tiny esplora-like server that knows a single tip block and an
    /// empty history for every address, returning its base URL.
    fn serve_esplora_tip(tip_height: u32, tip_hash: &BlockHash, tip_header_hex: &str) -> String {
        let tip_hash = tip_hash.to_string();
        let tip_header_hex = tip_header_hex.to_string();
        let tip_hash_path = "/blocks/tip/hash";
        let block_height_path = format!("/block-height/{tip_height}");
        let block_header_path = format!("/block/{tip_hash}/header");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let request = String::from_utf8_lossy(&request);
            let path = request
                .lines()
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .nth(1)
                .unwrap_or_default();
            let body = if path == tip_hash_path || path == block_height_path {
                tip_hash.clone()
            } else if path == block_header_path {
                tip_header_hex.to_string()
            } else if path.starts_with("/address/") {
                "[]".to_string()
            } else {
                String::new()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}")
    }

    type HttpSequenceResponse = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        &'static str,
    );

    /// Start a tiny HTTP server that serves a sequence of `(status, headers, body)` responses.
    fn serve_http_sequence(responses: Vec<HttpSequenceResponse>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let thread_requests = Arc::clone(&requests);
        thread::spawn(move || {
            for (status, headers, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                thread_requests.fetch_add(1, Ordering::Relaxed);
                let mut req = [0u8; 4096];
                let _ = stream.read(&mut req);
                let mut header_lines = String::new();
                for (k, v) in headers {
                    header_lines.push_str(&format!("{k}: {v}\r\n"));
                }
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{header_lines}Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), requests)
    }

    /// A request the server keeps answering 429 must fail with `Error::RateLimited`
    /// and 503 must fail with `Error::EsploraHttpError { status: 503, .. }`, without
    /// waiting after the last attempt. `Retry-After` and decoupled 401 refresh are
    /// also exercised through the public API.
    #[tokio::test]
    async fn retry_and_auth_denials_surface_expected_errors() {
        let base_429 = lwk_test_util::serve_http_response(
            "429 Too Many Requests",
            "text/plain",
            "slow down",
            false,
        );
        let client = EsploraClientBuilder::new(&base_429, Network::Liquid)
            .max_attempts(2)
            .build()
            .unwrap();
        let start = Instant::now();
        let err = client.tip().await.unwrap_err();
        assert!(matches!(err, Error::RateLimited), "{err:?}");
        assert_eq!(client.requests(), 2);
        // Only the ~1s wait between the two attempts, none after the last one.
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );

        // The POST path used by broadcast() behaves the same, and `max_attempts(0)` clamps to 1.
        let client = EsploraClientBuilder::new(&base_429, Network::Liquid)
            .max_attempts(0)
            .build()
            .unwrap();
        let dummy_tx = Transaction {
            version: 2,
            lock_time: elements::LockTime::ZERO,
            input: vec![],
            output: vec![],
        };
        let err = client.broadcast(&dummy_tx).await.unwrap_err();
        assert!(matches!(err, Error::RateLimited), "{err:?}");
        assert_eq!(client.requests(), 1);

        // 503 surfaces as `Error::EsploraHttpError` carrying status and body.
        let base_503 = lwk_test_util::serve_http_response(
            "503 Service Unavailable",
            "text/plain",
            "overloaded",
            false,
        );
        let client = EsploraClientBuilder::new(&base_503, Network::Liquid)
            .max_attempts(2)
            .build()
            .unwrap();
        let start = Instant::now();
        let err = client.tip().await.unwrap_err();
        assert!(
            matches!(&err, Error::EsploraHttpError { status: 503, body, .. }
                if body.as_deref() == Some("overloaded")),
            "{err:?}"
        );
        assert_eq!(client.requests(), 2);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );

        // `Retry-After: 0` retries immediately instead of sleeping 1s.
        let (base_retry_after, reqs) = serve_http_sequence(vec![
            (
                "429 Too Many Requests",
                vec![("Retry-After", "0")],
                "wait 0",
            ),
            ("429 Too Many Requests", vec![], "still limited"),
        ]);
        let client = EsploraClientBuilder::new(&base_retry_after, Network::Liquid)
            .max_attempts(2)
            .build()
            .unwrap();
        let start = Instant::now();
        let err = client.tip().await.unwrap_err();
        assert!(matches!(err, Error::RateLimited), "{err:?}");
        assert_eq!(reqs.load(Ordering::Relaxed), 2);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );

        // 401 with Static token fails immediately after 1 attempt.
        let base_401 = lwk_test_util::serve_http_response(
            "401 Unauthorized",
            "text/plain",
            "bad token",
            false,
        );
        let client = EsploraClientBuilder::new(&base_401, Network::Liquid)
            .token_provider(TokenProvider::Static("bad".to_string()))
            .build()
            .unwrap();
        let err = client.tip().await.unwrap_err();
        assert!(matches!(err, Error::AuthenticationRequired), "{err:?}");
        assert_eq!(client.requests(), 1);

        // 401 with Blockstream OAuth refreshes once even when `max_attempts(1)`.
        let (oauth_url, _) = serve_http_sequence(vec![
            ("200 OK", vec![], r#"{"access_token":"tok1"}"#),
            ("200 OK", vec![], r#"{"access_token":"tok2"}"#),
        ]);
        let tip_hash = BlockHash::from_byte_array([7; 32]).to_string();
        let tip_hash_static: &'static str = Box::leak(tip_hash.clone().into_boxed_str());
        let tip_header = BlockHeader {
            version: 0,
            prev_blockhash: BlockHash::from_byte_array([1; 32]),
            merkle_root: TxMerkleNode::from_byte_array([2; 32]),
            time: 1234,
            height: 7,
            ext: BlockExtData::default(),
        };
        let mut header_bytes = vec![];
        tip_header.consensus_encode(&mut header_bytes).unwrap();
        let header_hex_static: &'static str =
            Box::leak(header_bytes.to_lower_hex_string().into_boxed_str());
        let (esplora_401, esplora_reqs) = serve_http_sequence(vec![
            ("401 Unauthorized", vec![], "expired"),
            ("200 OK", vec![], tip_hash_static),
            ("200 OK", vec![], header_hex_static),
        ]);
        let client = EsploraClientBuilder::new(&esplora_401, Network::Liquid)
            .max_attempts(1)
            .token_provider(TokenProvider::Blockstream {
                url: oauth_url,
                client_id: "id".to_string(),
                client_secret: "secret".to_string(),
            })
            .build()
            .unwrap();
        let tip = client.tip().await.unwrap();
        assert_eq!(tip.height, 7);
        assert_eq!(esplora_reqs.load(Ordering::Relaxed), 3);
    }

    /// A scan from the `Wollet::state()` snapshot must return the same update
    /// as a scan of the wallet itself, and `&self` allows concurrent `tip()` on
    /// the same client.
    #[tokio::test]
    async fn scan_from_snapshot_matches_scan_of_wallet() {
        let tip_height = 42;
        let tip_hash = BlockHash::from_byte_array([3; 32]);
        let tip_header = BlockHeader {
            version: 0,
            prev_blockhash: BlockHash::from_byte_array([1; 32]),
            merkle_root: TxMerkleNode::from_byte_array([2; 32]),
            time: 1234,
            height: tip_height,
            ext: BlockExtData::default(),
        };
        let mut header_bytes = vec![];
        tip_header.consensus_encode(&mut header_bytes).unwrap();
        let base = serve_esplora_tip(tip_height, &tip_hash, &header_bytes.to_lower_hex_string());

        let descriptor: WolletDescriptor = lwk_test_util::TEST_DESCRIPTOR.parse().unwrap();
        let wollet = WolletBuilder::new(Network::Liquid, descriptor.clone())
            .build()
            .unwrap();
        let client = EsploraClientBuilder::new(&base, Network::Liquid)
            .build()
            .unwrap();

        let (scan_res, tip_res) = tokio::join!(client.full_scan_to_index(&wollet, 0), client.tip());
        let mut from_wallet = scan_res.unwrap().unwrap();
        assert_eq!(tip_res.unwrap(), tip_header);

        let mut from_snapshot = client
            .full_scan_to_index(&wollet.state(), 0)
            .await
            .unwrap()
            .unwrap();
        let mut from_full_scan = client.full_scan(&wollet.state()).await.unwrap().unwrap();
        // `scripts_with_blinding_pubkey` is collected iterating a `HashMap`, so
        // its order differs between two scans: sort to compare ignoring order.
        for update in [&mut from_wallet, &mut from_snapshot, &mut from_full_scan] {
            update.scripts_with_blinding_pubkey.sort();
        }
        assert_eq!(from_wallet, from_snapshot);
        assert_eq!(from_wallet.tip, tip_header);
        assert_eq!(from_full_scan, from_wallet);

        // Once applied, the wallet is up to date and both a scan of the wallet
        // and one of its snapshot report no changes. For the snapshot this only
        // holds because it carries the timestamps: otherwise the tip header
        // would be downloaded again and an update returned.
        let mut synced = WolletBuilder::new(Network::Liquid, descriptor)
            .build()
            .unwrap();
        synced.apply_update(from_wallet).unwrap();
        assert!(
            client
                .full_scan_to_index(&synced, 0)
                .await
                .unwrap()
                .is_none(),
            "wallet is up to date, no update expected"
        );
        assert!(
            client
                .full_scan_to_index(&synced.state(), 0)
                .await
                .unwrap()
                .is_none(),
            "snapshot is up to date, no update expected"
        );

        // Compile-time-only check (the async block is never polled): `WaterfallsClient::full_scan`
        // accepts `&self` and a `&WolletState` snapshot.
        let wf_client = WaterfallsClientBuilder::new(&base, Network::Liquid)
            .build()
            .unwrap();
        drop(async { wf_client.full_scan(&synced.state()).await });
    }

    /// A scan still accepts the shapes deref coercion allowed when the
    /// parameter was `&Wollet` (`&Arc<Wollet>`, `&Box<Wollet>`, a lock guard,
    /// `&&Wollet`, and pointers to a snapshot), and forwarding through the
    /// wrapper leaves the wallet's inherent methods untouched (`guard.tip()`
    /// stays the inherent `Tip`).
    #[tokio::test]
    async fn scan_accepts_pointers_references_and_guards() {
        let tip_height = 42;
        let tip_hash = BlockHash::from_byte_array([3; 32]);
        let tip_header = BlockHeader {
            version: 0,
            prev_blockhash: BlockHash::from_byte_array([1; 32]),
            merkle_root: TxMerkleNode::from_byte_array([2; 32]),
            time: 1234,
            height: tip_height,
            ext: BlockExtData::default(),
        };
        let mut header_bytes = vec![];
        tip_header.consensus_encode(&mut header_bytes).unwrap();
        let base = serve_esplora_tip(tip_height, &tip_hash, &header_bytes.to_lower_hex_string());

        let descriptor: WolletDescriptor = lwk_test_util::TEST_DESCRIPTOR.parse().unwrap();
        let client = EsploraClientBuilder::new(&base, Network::Liquid)
            .build()
            .unwrap();
        let wollet = || {
            WolletBuilder::new(Network::Liquid, descriptor.clone())
                .build()
                .unwrap()
        };

        let base_wollet = wollet();
        let mut expected = client.full_scan(&base_wollet).await.unwrap().unwrap();
        expected.scripts_with_blinding_pubkey.sort();

        fn assert_send<T: Send>(_: &T) {}

        let arc = Arc::new(wollet());
        let fut = client.full_scan(&arc);
        assert_send(&fut);
        let mut from_arc = fut.await.unwrap().unwrap();
        from_arc.scripts_with_blinding_pubkey.sort();
        assert_eq!(from_arc, expected);

        let boxed = Box::new(wollet());
        let mut from_box = client.full_scan(&boxed).await.unwrap().unwrap();
        from_box.scripts_with_blinding_pubkey.sort();
        assert_eq!(from_box, expected);

        let mutex = std::sync::Mutex::new(wollet());
        let guard = mutex.lock().unwrap();
        let mut from_guard = client.full_scan(&guard).await.unwrap().unwrap();
        from_guard.scripts_with_blinding_pubkey.sort();
        assert_eq!(from_guard, expected);
        // Resolves to `Wollet`'s inherent `tip() -> Tip`, not `WolletState::tip()`'s tuple.
        let _tip: crate::Tip = guard.tip();

        let wallet = wollet();
        let wallet_ref = &wallet;
        let mut from_ref = client.full_scan(&wallet_ref).await.unwrap().unwrap();
        from_ref.scripts_with_blinding_pubkey.sort();
        assert_eq!(from_ref, expected);

        let snapshot = Arc::new(wallet.state());
        let mut from_snapshot_arc = client.full_scan(&snapshot).await.unwrap().unwrap();
        from_snapshot_arc.scripts_with_blinding_pubkey.sort();
        assert_eq!(from_snapshot_arc, expected);
    }
}
