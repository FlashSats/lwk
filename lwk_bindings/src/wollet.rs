#[cfg(feature = "esplora_async")]
use crate::async_runtime::run_blocking;
use crate::desc::WolletDescriptor;
use crate::network::Network;
use crate::store::ForeignStoreLink;
use crate::types::{AssetId, SecretKey};
use crate::{
    AddressResult, ExternalUtxo, LwkError, Pset, PsetDetails, Transaction, Txid, Update, WalletTx,
    WalletTxOut,
};
use std::sync::{MutexGuard, PoisonError};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// A Watch-Only wallet, wrapper over [`lwk_wollet::Wollet`]
#[derive(uniffi::Object)]
pub struct Wollet {
    inner: Arc<Mutex<lwk_wollet::Wollet>>, // every exposed method must take `&self` (no &mut) so that we need to encapsulate into Mutex
}

/// A builder for constructing a [`Wollet`].
#[derive(uniffi::Object)]
pub struct WolletBuilder {
    /// Uniffi doesn't allow to accept self and consume the parameter (everything is behind Arc)
    /// So, inside the Mutex we have an option that allow to consume the inner builder and also
    /// to emulate the consumption of this builder after the call to finish.
    inner: Mutex<Option<lwk_wollet::WolletBuilder>>,
}
impl Wollet {
    pub(crate) fn inner_wollet(
        &self,
    ) -> Result<MutexGuard<'_, lwk_wollet::Wollet>, PoisonError<MutexGuard<'_, lwk_wollet::Wollet>>>
    {
        self.inner.lock()
    }

    #[cfg(feature = "esplora_async")]
    pub(crate) fn inner_arc(&self) -> Arc<Mutex<lwk_wollet::Wollet>> {
        Arc::clone(&self.inner)
    }

    fn from_inner(inner: lwk_wollet::Wollet) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Mutex::new(inner)),
        })
    }
}

#[uniffi::export]
impl Wollet {
    /// Construct a Watch-Only wallet object with a caller provided store
    #[uniffi::constructor]
    pub fn with_custom_store(
        network: &Network,
        descriptor: &WolletDescriptor,
        store: Arc<ForeignStoreLink>,
    ) -> Result<Arc<Self>, LwkError> {
        let inner = lwk_wollet::Wollet::new(network.into(), store, descriptor.into())?;
        Ok(Self::from_inner(inner))
    }

    /// Construct a Watch-Only wallet object
    #[uniffi::constructor]
    pub fn new(
        network: &Network,
        descriptor: &WolletDescriptor,
        datadir: Option<String>,
    ) -> Result<Arc<Self>, LwkError> {
        let mut builder = lwk_wollet::WolletBuilder::new(network.into(), descriptor.into());
        if let Some(path) = datadir {
            builder = builder.with_legacy_fs_store(&path)?;
        }
        Ok(Self::from_inner(builder.build()?))
    }

    /// Get a copy of the wallet descriptor
    pub fn descriptor(&self) -> Result<Arc<WolletDescriptor>, LwkError> {
        Ok(Arc::new(self.inner.lock()?.wollet_descriptor().into()))
    }

    /// Get a wallet address
    ///
    /// If Some return the address at the given index,
    /// otherwise the last unused address.
    ///
    /// Returns an error when an index is supplied for a descriptor without a
    /// wildcard, or when no index is supplied for a wallet backed by a fixed
    /// list of script pubkeys.
    pub fn address(&self, index: Option<u32>) -> Result<Arc<AddressResult>, LwkError> {
        // TODO test this method assert the first address with many different supported descriptor in different networks
        let wollet = self.inner.lock()?;
        address_with(&wollet, index)
    }

    /// Get a wallet change address
    ///
    /// If a specific descriptor is given for change addresses it's used to derive this address,
    /// otherwise this is the same as `address()`.
    ///
    /// If Some return the address at the given index,
    /// otherwise the last unused change address.
    pub fn change(&self, index: Option<u32>) -> Result<Arc<AddressResult>, LwkError> {
        let wollet = self.inner.lock()?;
        let address = wollet.change(index)?;
        Ok(Arc::new(address.into()))
    }

    /// Return the [ELIP152](https://github.com/ElementsProject/ELIPs/blob/main/elip-0152.mediawiki) deterministic wallet identifier.
    pub fn dwid(&self) -> Result<String, LwkError> {
        let wollet = self.inner.lock()?;
        Ok(wollet.wollet_descriptor().dwid(wollet.network())?)
    }

    /// Apply an update containing blockchain data
    ///
    /// To update the wallet you need to first obtain the blockchain data relevant for the wallet.
    /// This can be done using `full_scan()`, which
    /// returns an `Update` that contains new transaction and other data relevant for the
    /// wallet.
    /// The update must then be applied to the `Wollet` so that wollet methods such as
    /// `balance()` or `transactions()` include the new data.
    ///
    /// However getting blockchain data involves network calls, so between the full scan start and
    /// when the update is applied it might elapse a significant amount of time.
    /// In that interval, applying any update, or any transaction using `apply_transaction()`,
    /// will cause this function to return a `Error::UpdateOnDifferentStatus`.
    /// Callers should either avoid applying updates and transactions, or they can catch the error and wait for a new full scan to be completed and applied.
    pub fn apply_update(&self, update: &Update) -> Result<(), LwkError> {
        let mut wollet = self.inner.lock()?;
        apply_update_with(&mut wollet, update.clone().into())
    }

    /// Apply a transaction to the wallet state
    ///
    /// Wallet transactions are normally obtained using `full_scan()`
    /// and applying the resulting `Update` with `apply_update()`. However a
    /// full scan involves network calls and it can take a significant amount of time.
    ///
    /// If the caller does not want to wait for a full scan containing the transaction, it can
    /// apply the transaction to the wallet state using this function.
    ///
    /// Note: if this transaction is *not* returned by a next full scan, after `apply_update()` it will disappear from the
    /// transactions list, will not be included in balance computations, and by the remaining
    /// wollet methods.
    ///
    /// Calling this method, might cause `apply_update()` to fail with a
    /// `Error::UpdateOnDifferentStatus`, make sure to either avoid it or handle the error properly.
    pub fn apply_transaction(&self, tx: &Transaction) -> Result<(), LwkError> {
        let mut wollet = self.inner.lock()?;
        apply_transaction_with(&mut wollet, tx.clone().into())
    }

    /// Get the wallet balance
    pub fn balance(&self) -> Result<HashMap<AssetId, u64>, LwkError> {
        let wollet = self.inner.lock()?;
        balance_with(&wollet)
    }

    /// Get all the wallet transactions
    pub fn transactions(&self) -> Result<Vec<Arc<WalletTx>>, LwkError> {
        self.transactions_paginated(0, u32::MAX)
    }

    /// Get the wallet transactions with pagination
    pub fn transactions_paginated(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<Arc<WalletTx>>, LwkError> {
        let wollet = self.inner.lock()?;
        transactions_with(&wollet, offset, limit)
    }

    /// Get all the wallet transaction
    pub fn transaction(&self, txid: &Txid) -> Result<Arc<WalletTx>, LwkError> {
        let err = || LwkError::Generic {
            msg: "tx not found".to_string(),
        };
        let details = self
            .inner
            .lock()?
            .tx_details(&txid.into(), &lwk_wollet::TxOpt::default())?
            .ok_or_else(err)?;
        Ok(Arc::new(details.try_into()?))
    }

    /// Get the unspent transaction outputs of the wallet
    pub fn utxos(&self) -> Result<Vec<Arc<WalletTxOut>>, LwkError> {
        let wollet = self.inner.lock()?;
        utxos_with(&wollet)
    }

    /// Get all the transaction outputs of the wallet, both spent and unspent
    pub fn txos(&self) -> Result<Vec<Arc<WalletTxOut>>, LwkError> {
        Ok(self
            .inner
            .lock()?
            .txos()?
            .into_iter()
            .map(Into::into)
            .map(Arc::new)
            .collect())
    }

    /// Finalize a PSET, returning a new PSET with the finalized inputs
    pub fn finalize(&self, pset: &Pset) -> Result<Arc<Pset>, LwkError> {
        let pset = pset.inner();
        let wollet = self.inner.lock()?;
        finalize_with(&wollet, pset)
    }

    /// Get the PSET details with respect to the wallet
    pub fn pset_details(&self, pset: &Pset) -> Result<Arc<PsetDetails>, LwkError> {
        let wollet = self.inner.lock()?;
        pset_details_with(&wollet, &pset.inner())
    }

    /// Add wallet details to the PSET
    pub fn add_details(&self, pset: &Pset) -> Result<Arc<Pset>, LwkError> {
        let mut pset = pset.inner();
        let wollet = self.inner.lock()?;
        wollet.add_details(&mut pset)?;
        Ok(Arc::new(pset.into()))
    }

    /// Whether the wallet is segwit
    pub fn is_segwit(&self) -> Result<bool, LwkError> {
        Ok(self.inner.lock()?.is_segwit())
    }

    /// Whether the wallet is AMP0
    pub fn is_amp0(&self) -> Result<bool, LwkError> {
        Ok(self.inner.lock()?.is_amp0())
    }

    /// Set the highest AMP0 address index the tx builder is allowed to use
    ///
    /// Call this with the AMP0 context after creating the `Wollet` and every time
    /// `Amp0::address()` returns a new address.
    pub fn set_amp0_last_index(&self, amp0: &crate::amp0::Amp0) -> Result<(), LwkError> {
        let amp0 = amp0.inner()?;
        self.inner.lock()?.set_amp0_last_index(&*amp0)?;
        Ok(())
    }

    /// Max weight to satisfy for inputs belonging to this wallet
    pub fn max_weight_to_satisfy(&self) -> Result<u32, LwkError> {
        Ok(self.inner.lock()?.max_weight_to_satisfy() as u32)
    }

    /// Note this a test method but we are not feature gating in test because we need it in
    /// destination language examples
    pub fn wait_for_tx(
        &self,
        txid: &Txid,
        client: &crate::ElectrumClient,
    ) -> Result<Arc<WalletTx>, LwkError> {
        for _ in 0..30 {
            let update = client.full_scan(self)?;
            if let Some(update) = update {
                self.apply_update(&update)?;
            }
            let mut txs = self.transactions()?;
            txs.retain(|t| *t.txid() == *txid);
            if let Some(tx) = txs.pop() {
                return Ok(tx);
            }

            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        Err(format!("I wait 30s but I didn't see {txid}").into())
    }

    /// Get the utxo with unspent transaction outputs of the wallet
    /// Return utxos unblinded with a specific blinding key
    pub fn unblind_utxos_with(
        &self,
        blinding_privkey: &SecretKey,
    ) -> Result<Vec<Arc<ExternalUtxo>>, LwkError> {
        Ok(self
            .inner
            .lock()?
            .unblind_utxos_with(blinding_privkey.into())?
            .into_iter()
            .map(Into::into)
            .map(Arc::new)
            .collect())
    }

    /// Extract the wallet UTXOs that a PSET is creating
    pub fn extract_wallet_utxos(&self, pset: &Pset) -> Result<Vec<Arc<ExternalUtxo>>, LwkError> {
        Ok(self
            .inner
            .lock()?
            .extract_wallet_utxos(&pset.inner())?
            .into_iter()
            .map(Into::into)
            .map(Arc::new)
            .collect())
    }
}

/// Apply `update` to a (locked) wallet, shared by the sync and the async paths
fn apply_update_with(
    wollet: &mut lwk_wollet::Wollet,
    update: lwk_wollet::Update,
) -> Result<(), LwkError> {
    wollet.apply_update(update)?;
    Ok(())
}

/// Apply `tx` to a (locked) wallet, shared by the sync and the async paths
fn apply_transaction_with(
    wollet: &mut lwk_wollet::Wollet,
    tx: lwk_wollet::elements::Transaction,
) -> Result<(), LwkError> {
    wollet.apply_transaction(tx)?;
    Ok(())
}

/// Paginated transactions of a (locked) wallet, shared by the sync and the async paths
fn transactions_with(
    wollet: &lwk_wollet::Wollet,
    offset: u32,
    limit: u32,
) -> Result<Vec<Arc<WalletTx>>, LwkError> {
    let opt = lwk_wollet::TxsOpt {
        offset: Some(offset as usize),
        limit: Some(limit as usize),
        // skip transactions that cannot be unblinded by the wollet (default)
        with_cannot_unblind: false,
        ..Default::default()
    };
    let txs: Vec<WalletTx> = wollet
        .txs(&opt)?
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()?;
    Ok(txs.into_iter().map(Arc::new).collect())
}

/// Address of a (locked) wallet, shared by the sync and the async paths
fn address_with(
    wollet: &lwk_wollet::Wollet,
    index: Option<u32>,
) -> Result<Arc<AddressResult>, LwkError> {
    Ok(Arc::new(wollet.address(index)?.into()))
}

/// Balance of a (locked) wallet, shared by the sync and the async paths
fn balance_with(wollet: &lwk_wollet::Wollet) -> Result<HashMap<AssetId, u64>, LwkError> {
    let m: HashMap<_, _> = wollet
        .balance()?
        .as_ref()
        .clone()
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();
    Ok(m)
}

/// UTXOs of a (locked) wallet, shared by the sync and the async paths
fn utxos_with(wollet: &lwk_wollet::Wollet) -> Result<Vec<Arc<WalletTxOut>>, LwkError> {
    Ok(wollet
        .utxos()?
        .into_iter()
        .map(Into::into)
        .map(Arc::new)
        .collect())
}

/// Finalized `pset` against a (locked) wallet, shared by the sync and the
/// async paths
fn finalize_with(
    wollet: &lwk_wollet::Wollet,
    mut pset: lwk_wollet::elements::pset::PartiallySignedTransaction,
) -> Result<Arc<Pset>, LwkError> {
    wollet.finalize(&mut pset)?;
    Ok(Arc::new(pset.into()))
}

/// PSET details against a (locked) wallet, shared by the sync and the async
/// paths
fn pset_details_with(
    wollet: &lwk_wollet::Wollet,
    pset: &lwk_wollet::elements::pset::PartiallySignedTransaction,
) -> Result<Arc<PsetDetails>, LwkError> {
    Ok(Arc::new(wollet.get_details(pset)?.into()))
}

#[cfg(feature = "esplora_async")]
#[uniffi::export(async_runtime = "tokio")]
impl Wollet {
    /// Async version of `address()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn address_async(&self, index: Option<u32>) -> Result<Arc<AddressResult>, LwkError> {
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            address_with(&wollet, index)
        })
        .await
    }

    /// Async version of `apply_update()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked by the encrypted
    /// state I/O. Caller-provided (custom) store callbacks run on a pool
    /// thread **with the wallet locked**, unlike `apply_update()` where they
    /// run on the calling thread: an implementation must not call back into
    /// the same wallet, nor block waiting for another `*_async` call (the
    /// pool is capped at 8 threads; see [`crate::ForeignStore`]). Cancelling
    /// the call does not stop the operation once dispatched: a cancelled
    /// apply still applies and persists.
    pub async fn apply_update_async(&self, update: &Update) -> Result<(), LwkError> {
        let update: lwk_wollet::Update = update.into();
        let wollet = self.inner_arc();
        run_blocking(move || {
            let mut wollet = wollet.lock()?;
            apply_update_with(&mut wollet, update)
        })
        .await
    }

    /// Async version of `apply_transaction()`: runs the same operation on
    /// Tokio's blocking pool, so the calling thread is not blocked by the
    /// encrypted state I/O. Caller-provided (custom) store callbacks run on
    /// a pool thread **with the wallet locked**, unlike `apply_transaction()`
    /// where they run on the calling thread: an implementation must not call
    /// back into the same wallet, nor block waiting for another `*_async`
    /// call (the pool is capped at 8 threads; see [`crate::ForeignStore`]).
    /// Cancelling the call does not stop the operation once dispatched: a
    /// cancelled apply still applies and persists.
    pub async fn apply_transaction_async(&self, tx: &Transaction) -> Result<(), LwkError> {
        let tx: lwk_wollet::elements::Transaction = tx.into();
        let wollet = self.inner_arc();
        run_blocking(move || {
            let mut wollet = wollet.lock()?;
            apply_transaction_with(&mut wollet, tx)
        })
        .await
    }

    /// Async version of `balance()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn balance_async(&self) -> Result<HashMap<AssetId, u64>, LwkError> {
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            balance_with(&wollet)
        })
        .await
    }

    /// Async version of `transactions()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn transactions_async(&self) -> Result<Vec<Arc<WalletTx>>, LwkError> {
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            transactions_with(&wollet, 0, u32::MAX)
        })
        .await
    }

    /// Async version of `transactions_paginated()`: runs the same operation
    /// on Tokio's blocking pool, so the calling thread is not blocked.
    /// Cancelling the call does not stop the operation once dispatched.
    pub async fn transactions_paginated_async(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<Arc<WalletTx>>, LwkError> {
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            transactions_with(&wollet, offset, limit)
        })
        .await
    }

    /// Async version of `utxos()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn utxos_async(&self) -> Result<Vec<Arc<WalletTxOut>>, LwkError> {
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            utxos_with(&wollet)
        })
        .await
    }

    /// Async version of `finalize()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn finalize_async(&self, pset: &Pset) -> Result<Arc<Pset>, LwkError> {
        let pset = pset.inner();
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            finalize_with(&wollet, pset)
        })
        .await
    }

    /// Async version of `pset_details()`: runs the same operation on Tokio's
    /// blocking pool, so the calling thread is not blocked. Cancelling the
    /// call does not stop the operation once dispatched.
    pub async fn pset_details_async(&self, pset: &Pset) -> Result<Arc<PsetDetails>, LwkError> {
        let pset_inner = pset.inner();
        let wollet = self.inner_arc();
        run_blocking(move || {
            let wollet = wollet.lock()?;
            pset_details_with(&wollet, &pset_inner)
        })
        .await
    }
}

#[uniffi::export]
impl WolletBuilder {
    /// Create a builder for a watch-only wallet.
    #[uniffi::constructor]
    pub fn new(network: &Network, descriptor: &WolletDescriptor) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Some(lwk_wollet::WolletBuilder::new(
                network.into(),
                descriptor.into(),
            ))),
        })
    }

    /// Set the threshold used to merge persisted updates during build.
    ///
    /// **Experimental**: This API may change without notice.
    ///
    /// The default is `Some(1)`, which merges updates into a single one.
    /// `None` disables merging.
    pub fn with_merge_threshold(&self, merge_threshold: Option<u32>) -> Result<(), LwkError> {
        let mut inner = self.inner.lock()?;
        let builder = inner.take().ok_or(LwkError::ObjectConsumed)?;
        *inner = Some(builder.with_merge_threshold(merge_threshold.map(|t| t as usize)));
        Ok(())
    }

    /// Set the wallet as "utxo only"
    ///
    /// **Experimental**: This API may change without notice.
    pub fn utxo_only(&self, utxo_only: bool) -> Result<(), LwkError> {
        let mut inner = self.inner.lock()?;
        let builder = inner.take().ok_or(LwkError::ObjectConsumed)?;
        *inner = Some(builder.utxo_only(utxo_only));
        Ok(())
    }

    /// Persist wallet updates in the legacy encrypted filesystem store.
    pub fn with_legacy_fs_store(&self, datadir: &str) -> Result<(), LwkError> {
        let mut inner = self.inner.lock()?;
        let builder = inner.take().ok_or(LwkError::ObjectConsumed)?;
        *inner = Some(builder.with_legacy_fs_store(datadir)?);
        Ok(())
    }

    /// Build the wallet from this builder.
    pub fn build(&self) -> Result<Arc<Wollet>, LwkError> {
        let mut inner = self.inner.lock()?;
        let builder = inner.take().ok_or(LwkError::ObjectConsumed)?;
        let wollet = builder.build()?;
        Ok(Wollet::from_inner(wollet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lwk_wollet::bitcoin::hashes::Hash;

    const REDEPOSIT_DESCRIPTOR: &str = "ct(slip77(a8f5c7be6fbf3eaccf80f907c20e677b3e33223b4f86699991522fbcb0a0381d),elwpkh([9869f387/84'/1'/0']tpubDCKAvXbLyJxHn8GbcgLna71N4tkphUqppBLMss1eumTockyixAHkPqGNZJXzBvsQ3EpnUbGvUd56CMTdcVRDvdaLzYbuP7uBt2R6pMkizy2/<0;1>/*))#4mg5xhpd";
    const WATERFALLS_URL: &str = "https://waterfalls.liquidwebwallet.org/liquidtestnet/api";

    #[test]
    fn test_new_with_datadir_loads_encrypted_update_backward_compat() {
        let desc_string = lwk_test_util::wollet_descriptor_string2();
        let desc = WolletDescriptor::new(&desc_string).unwrap();
        let enc_bytes = lwk_test_util::update_test_vector_encrypted_bytes2();

        let network = Network::testnet();
        let datadir = tempfile::tempdir().unwrap();

        let mut update_path = datadir.path().to_path_buf();
        update_path.push(network.inner.as_str());
        update_path.push("enc_cache");
        update_path
            .push(<lwk_wollet::DirectoryIdHash as Hash>::hash(desc_string.as_bytes()).to_string());
        std::fs::create_dir_all(&update_path).unwrap();
        update_path.push("000000000000");
        std::fs::write(update_path, &enc_bytes).unwrap();

        let wollet = Wollet::new(
            network.as_ref(),
            desc.as_ref(),
            Some(datadir.path().to_str().unwrap().to_string()),
        )
        .unwrap();

        let inner = wollet.inner_wollet().unwrap();
        assert_eq!(inner.updates().unwrap().len(), 1);
        assert_eq!(inner.tip().height(), 1360180);
    }

    #[test]
    #[ignore = "requires the production Waterfalls testnet server"]
    fn redeposit_is_classified_correctly() {
        let network = Network::testnet();
        let descriptor = WolletDescriptor::new(REDEPOSIT_DESCRIPTOR).unwrap();
        let wollet = Wollet::new(&network, &descriptor, None).unwrap();
        let client = crate::EsploraClient::new_waterfalls(WATERFALLS_URL, &network).unwrap();

        if let Some(update) = client.full_scan(&wollet).unwrap() {
            wollet.apply_update(&update).unwrap();
        }

        let policy_asset = network.policy_asset();
        let mut found_redeposit = false;
        for tx in wollet.transactions().unwrap() {
            let fee = tx.fee();
            let balance = tx.balance();
            if fee > 0 && balance.len() == 1 && balance.get(&policy_asset) == Some(&-(fee as i64)) {
                assert_eq!(tx.type_(), "redeposit");
                assert_eq!(wollet.transaction(&tx.txid()).unwrap().type_(), "redeposit");
                found_redeposit = true;
            }
        }
        assert!(found_redeposit, "the redeposit transaction was not found");
    }

    /// Concurrent sync and async callers on one wallet, from several OS
    /// threads: every caller sees the same state and none panics or wedges
    /// on the wallet mutex.
    #[cfg(feature = "esplora_async")]
    #[test]
    fn async_operations_concurrent_callers() {
        let network = Network::testnet();
        let desc =
            WolletDescriptor::new(lwk_test_util::wollet_descriptor_many_transactions()).unwrap();
        let update = Update::new(&lwk_test_util::update_test_vector_many_transactions()).unwrap();
        let wollet = Wollet::new(&network, &desc, None).unwrap();
        wollet.apply_update(&update).unwrap();
        let expected = wollet.balance().unwrap();

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let wal = &wollet;
                let expected = &expected;
                handles.push(scope.spawn(move || {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .build()
                        .unwrap();
                    assert_eq!(rt.block_on(wal.balance_async()).unwrap(), *expected);
                    assert_eq!(
                        rt.block_on(wal.address_async(Some(0)))
                            .unwrap()
                            .address()
                            .to_string(),
                        wal.address(Some(0)).unwrap().address().to_string()
                    );
                }));
            }
            // a sync caller on this thread while the async ones run
            assert_eq!(wollet.balance().unwrap(), expected);
            for h in handles {
                h.join().unwrap();
            }
        });
    }

    /// A `*_async` call waits for the wallet lock instead of running
    /// concurrently with a sync holder of it: while the guard is held the
    /// async call cannot complete (the dispatched closure blocks on the
    /// mutex), and it completes with the expected state right after the
    /// guard is dropped.
    #[cfg(feature = "esplora_async")]
    #[test]
    fn async_operations_wait_for_the_wallet_lock() {
        use std::time::Duration;

        let network = Network::testnet();
        let desc =
            WolletDescriptor::new(lwk_test_util::wollet_descriptor_many_transactions()).unwrap();
        let update = Update::new(&lwk_test_util::update_test_vector_many_transactions()).unwrap();
        let wollet = Wollet::new(&network, &desc, None).unwrap();
        wollet.apply_update(&update).unwrap();
        let expected = wollet.balance().unwrap();

        let guard = wollet.inner_wollet().unwrap();
        let wal = std::sync::Arc::clone(&wollet);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            tx.send(rt.block_on(wal.balance_async())).unwrap();
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "balance_async completed while the wallet lock was held"
        );
        drop(guard);
        let balance = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("balance_async did not complete after the lock was released");
        assert_eq!(balance.unwrap(), expected);
    }

    /// Dropping the `apply_update_async` future after dispatch does not
    /// cancel the work: the detached blocking task still applies the
    /// update, so the wallet ends in the funded state — and the update is
    /// persisted, so a wallet reopened from the same datadir sees it too.
    /// Pins the cancellation behavior documented on the `*_async` methods.
    #[cfg(feature = "esplora_async")]
    #[test]
    fn cancelled_apply_update_async_still_applies() {
        use std::future::Future;

        let network = Network::testnet();
        let desc =
            WolletDescriptor::new(lwk_test_util::wollet_descriptor_many_transactions()).unwrap();
        let update = Update::new(&lwk_test_util::update_test_vector_many_transactions()).unwrap();
        let expected_wallet = Wollet::new(&network, &desc, None).unwrap();
        expected_wallet.apply_update(&update).unwrap();
        let expected = expected_wallet.balance().unwrap();

        let datadir = tempfile::tempdir().unwrap();
        let datadir_str = datadir.path().to_str().unwrap().to_string();
        let wollet = Wollet::new(&network, &desc, Some(datadir_str.clone())).unwrap();
        // Hold the wallet lock while polling once: the dispatched closure
        // blocks on it, so dispatch has happened but completion cannot
        // race the drop, regardless of machine load.
        let guard = wollet.inner_wollet().unwrap();
        let mut fut = Box::pin(wollet.apply_update_async(&update));
        let waker = std::task::Waker::noop();
        let _ = fut
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        drop(fut);
        drop(guard);

        for _ in 0..200 {
            if wollet.balance().unwrap() == expected {
                assert_eq!(wollet.transactions().unwrap().len(), 63);
                let reopened = Wollet::new(&network, &desc, Some(datadir_str)).unwrap();
                assert_eq!(reopened.balance().unwrap(), expected);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("cancelled apply_update_async did not apply the update");
    }
}
