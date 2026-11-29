//! RGB Rust-only methods module
//!
//! This module defines additional utility methods that are not exposed via FFI

use super::*;

/// RGB asset-specific information to color a transaction
#[derive(Clone, Debug)]
pub struct AssetColoringInfo {
    /// Map of vouts and asset amounts to color the transaction outputs
    pub output_map: HashMap<u32, u64>,
    /// Static blinding to keep the transaction construction deterministic
    pub static_blinding: Option<u64>,
}

/// RGB information to color a transaction
#[derive(Clone, Debug)]
pub struct ColoringInfo {
    /// Asset-specific information
    pub asset_info_map: HashMap<ContractId, AssetColoringInfo>,
    /// Static blinding to keep the transaction construction deterministic
    pub static_blinding: Option<u64>,
    /// Nonce for offchain TXs ordering
    pub nonce: Option<u64>,
}

/// Map of contract ID and list of its beneficiaries
pub type AssetBeneficiariesMap = BTreeMap<ContractId, Vec<BuilderSeal<GraphSeal>>>;

/// Roll back to the checkpoint on drop, also when the caller drops the future.
struct RollbackOnDrop<'a>(&'a Wallet, Option<SharedCheckpoint>);

impl Drop for RollbackOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(cp) = self.1.take() {
            self.0.rollback_shared(cp);
        }
    }
}

/// Result of consignment validation (offchain or indexer-based).
#[cfg(feature = "esplora")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidateConsignmentResult {
    /// Whether the consignment is valid.
    pub valid: bool,
    /// Warnings from validation (when valid).
    pub warnings: Option<Vec<String>>,
    /// Error category (when invalid): "invalid" or "resolver".
    pub error: Option<String>,
    /// Detailed error/failure description (when invalid).
    pub details: Option<String>,
}

impl Wallet {
    /// Return all contract IDs currently held in the RGB stock.
    pub fn rgb_contract_ids(&self) -> Result<Vec<ContractId>, Error> {
        let runtime = self.rgb_runtime()?;
        Ok(runtime
            .contracts()?
            .into_iter()
            .map(|contract| contract.id)
            .collect())
    }

    /// Color a PSBT.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub fn color_psbt(
        &self,
        psbt: &mut Psbt,
        coloring_info: ColoringInfo,
    ) -> Result<(Fascia, AssetBeneficiariesMap), Error> {
        info!(self.logger, "Coloring PSBT...");
        let mut transaction = match psbt.clone().extract_tx() {
            Ok(tx) => tx,
            Err(ExtractTxError::MissingInputValue { tx }) => tx, // required for non-standard TXs
            Err(e) => return Err(InternalError::from(e).into()),
        };
        let mut opreturn_first = false;
        if transaction.output.iter().any(|o| o.script_pubkey.is_p2tr()) {
            opreturn_first = true;
        }

        if !transaction
            .output
            .iter()
            .any(|o| o.script_pubkey.is_op_return())
        {
            let opreturn_output = TxOut {
                value: BdkAmount::ZERO,
                script_pubkey: ScriptBuf::new_op_return([]),
            };
            if opreturn_first {
                transaction.output.insert(0, opreturn_output);
            } else {
                transaction.output.push(opreturn_output);
            }
            *psbt = Psbt::from_unsigned_tx(transaction).map_err(|e| Error::InvalidPsbt {
                details: e.to_string(),
            })?;
        }

        let runtime = self.rgb_runtime()?;

        let prev_outputs = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|txin| txin.previous_output)
            .collect::<HashSet<OutPoint>>();

        let mut all_transitions: HashMap<ContractId, Transition> = HashMap::new();
        let mut asset_beneficiaries: AssetBeneficiariesMap = bmap![];
        let assignment_name = FieldName::from(RGB_STATE_ASSET_OWNER);

        for (contract_id, asset_coloring_info) in coloring_info.asset_info_map.clone() {
            let schema =
                AssetSchema::get_from_contract_id(contract_id, &runtime).map_err(|_| {
                    Error::AssetNotFound {
                        asset_id: contract_id.to_string(),
                    }
                })?;

            let mut asset_transition_builder =
                runtime.transition_builder(contract_id, "transfer")?;

            let mut asset_available_amt: u64 = 0;
            for (_, opout_state_map) in
                runtime.contract_assignments_for(contract_id, prev_outputs.iter().copied())?
            {
                for (opout, state) in opout_state_map {
                    if let AllocatedState::Amount(amt) = &state {
                        asset_available_amt = asset_available_amt
                            .checked_add(amt.as_u64())
                            .ok_or_else(|| Error::InvalidColoringInfo {
                                details: s!("total asset amount in inputs exceeds u64::MAX"),
                            })?;
                    }
                    asset_transition_builder = asset_transition_builder.add_input(opout, state)?;
                }
            }

            let mut beneficiaries = vec![];
            let mut sending_amt: u64 = 0;
            for (mut vout, amount) in asset_coloring_info.output_map {
                if amount == 0 {
                    continue;
                }
                if opreturn_first {
                    vout = vout
                        .checked_add(1)
                        .ok_or_else(|| Error::InvalidColoringInfo {
                            details: s!("vout in output_map is too large"),
                        })?;
                }
                sending_amt =
                    sending_amt
                        .checked_add(amount)
                        .ok_or_else(|| Error::InvalidColoringInfo {
                            details: s!("total amount in output_map exceeds u64::MAX"),
                        })?;
                if vout as usize > psbt.outputs.len() {
                    return Err(Error::InvalidColoringInfo {
                        details: s!("invalid vout in output_map, does not exist in the given PSBT"),
                    });
                }
                let graph_seal = if let Some(blinding) = asset_coloring_info.static_blinding {
                    GraphSeal::with_blinded_vout(vout, blinding)
                } else {
                    GraphSeal::new_random_vout(vout)
                };
                let seal = BuilderSeal::Revealed(graph_seal);
                beneficiaries.push(seal);

                match schema {
                    AssetSchema::Nia | AssetSchema::Ifa | AssetSchema::Bfa => {
                        asset_transition_builder = asset_transition_builder.add_fungible_state(
                            assignment_name.clone(),
                            seal,
                            amount,
                        )?;
                    }
                }
            }
            if sending_amt > asset_available_amt {
                return Err(Error::InvalidColoringInfo {
                    details: format!(
                        "total amount in output_map ({sending_amt}) greater than available ({asset_available_amt})"
                    ),
                });
            }

            if let Some(nonce) = coloring_info.nonce {
                asset_transition_builder = asset_transition_builder.set_nonce(nonce);
            }

            let transition = asset_transition_builder.complete_transition()?;
            all_transitions.insert(contract_id, transition);
            asset_beneficiaries.insert(contract_id, beneficiaries);
        }

        let opreturn_index = psbt
            .unsigned_tx
            .output
            .iter()
            .enumerate()
            .find(|(_, o)| o.script_pubkey.is_op_return())
            .ok_or(InternalError::Unexpected)?
            .0;
        let opreturn_output = psbt
            .outputs
            .get_mut(opreturn_index)
            .ok_or(InternalError::Unexpected)?;
        opreturn_output.set_opret_host();
        if let Some(blinding) = coloring_info.static_blinding {
            opreturn_output
                .set_mpc_entropy(blinding)
                .map_err(InternalError::from)?;
        }

        // pushing a transition also sets it as the consumer of all of its inputs
        for transition in all_transitions.into_values() {
            psbt.push_rgb_transition(transition)
                .map_err(InternalError::from)?;
        }

        psbt.set_rgb_close_method(CloseMethod::OpretFirst);
        psbt.set_as_unmodifiable();
        let fascia = psbt.rgb_commit().map_err(|e| Error::Internal {
            details: e.to_string(),
        })?;
        strip_rgb_data(psbt);
        check_psbt_parsable(psbt)?;

        info!(self.logger, "Color PSBT completed");
        Ok((fascia, asset_beneficiaries))
    }

    /// Color a PSBT, consume the RGB fascia and return the related consignment.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub async fn color_psbt_and_consume(
        &self,
        psbt: &mut Psbt,
        coloring_info: ColoringInfo,
    ) -> Result<Vec<RgbTransfer>, Error> {
        info!(self.logger, "Coloring PSBT and consuming...");
        let (fascia, asset_beneficiaries) = self.color_psbt(psbt, coloring_info.clone())?;

        let witness_txid = psbt.get_txid();

        // declare before the runtime: the runtime must hand its stock back first
        let cp = self.shared_checkpoint("color_psbt_and_consume");
        let mut rollback = RollbackOnDrop(self, Some(cp));
        let mut runtime = self.rgb_runtime()?;
        runtime.consume_fascia(fascia, None)?;
        fault_point("color_psbt_and_consume")?;

        let mut transfers = vec![];
        for (contract_id, beneficiaries) in asset_beneficiaries {
            let mut beneficiaries_witness = vec![];
            let mut beneficiaries_blinded = vec![];
            for builder_seal in beneficiaries {
                match builder_seal {
                    BuilderSeal::Revealed(seal) => {
                        let explicit_seal = ExplicitSeal::with(witness_txid, seal.vout);
                        beneficiaries_witness.push(explicit_seal);
                    }
                    BuilderSeal::Concealed(secret_seal) => {
                        beneficiaries_blinded.push(secret_seal);
                    }
                };
            }
            #[cfg_attr(not(feature = "esplora"), allow(unused_mut))]
            let mut transfer = runtime.transfer(
                contract_id,
                beneficiaries_witness,
                beneficiaries_blinded,
                Some(witness_txid),
            )?;
            #[cfg(feature = "esplora")]
            self.attach_spv_proofs(&mut runtime, &mut transfer, witness_txid)
                .await?;
            transfers.push(transfer);
        }
        drop(runtime);
        // a dropped save may have committed, so it keeps the state
        let cp = rollback.1.take();
        if let Err(e) = self.flush().await {
            if let Some(cp) = cp {
                self.rollback_shared(cp);
            }
            return Err(e);
        }

        info!(self.logger, "Color PSBT and consume completed");
        Ok(transfers)
    }

    /// Consume an RGB fascia and durably flush the updated stock.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub async fn consume_fascia(
        &self,
        fascia: Fascia,
        witness_ord: Option<WitnessOrd>,
    ) -> Result<(), Error> {
        info!(self.logger, "Consuming fascia...");
        self.rgb_runtime()?.consume_fascia(fascia, witness_ord)?;
        self.flush().await?;
        info!(self.logger, "Consume fascia completed");
        Ok(())
    }

    /// Manually set the [`WitnessOrd`] of a witness TX.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub async fn upsert_witness(
        &self,
        witness_id: RgbTxid,
        witness_ord: WitnessOrd,
    ) -> Result<(), Error> {
        self.rgb_runtime()?
            .upsert_witness(witness_id, witness_ord)?;
        self.flush().await
    }

    /// Return whether the RGB asset with the provided ID is known to the wallet.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub fn is_asset_known(&self, contract_id: ContractId) -> Result<bool, Error> {
        let asset_id = contract_id.to_string();
        info!(self.logger, "Checking if asset '{}' is known...", asset_id);
        let known = self.database.get_asset(asset_id)?.is_some();
        info!(self.logger, "Check if asset is known completed");
        Ok(known)
    }

    /// Return `true` if the batch transfer with this `txid` was ended by `send_end`.
    /// Its status is then neither `Initiated` nor `Failed`, so the broadcast already happened.
    /// Use it to detect a replay of `send_end` after a reload.
    pub fn is_batch_transfer_sent(&self, txid: &str) -> Result<bool, Error> {
        let batch_transfers = self.database.iter_batch_transfers()?;
        Ok(batch_transfers.iter().any(|bt| {
            bt.txid.as_deref() == Some(txid)
                && !matches!(
                    bt.status,
                    TransferStatus::Initiated | TransferStatus::Failed
                )
        }))
    }

    /// Return the current `Online` handle if the wallet has gone online, or `None` otherwise.
    pub fn get_online(&self) -> Option<Online> {
        self.online_data.as_ref().map(|od| Online {
            id: od.id,
            indexer_url: od.indexer_config.url().to_string(),
        })
    }

    /// Import a new contract into the RGB stock, read its asset data and save the asset in the DB.
    pub(crate) fn save_new_asset_internal(
        &self,
        runtime: &mut RgbRuntime,
        asset_schema: AssetSchema,
        valid_contract: ValidContract,
        valid_transfer: Option<ValidTransfer>,
    ) -> Result<(), Error> {
        // a contract has no witnesses to resolve
        runtime.import_contract(valid_contract.clone(), &DumbResolver)?;
        let contract_id = valid_contract.contract_id();
        let timestamp = valid_contract.genesis.timestamp;
        let local_asset_data = match &asset_schema {
            AssetSchema::Nia => {
                let contract = runtime.contract_wrapper::<NonInflatableAsset>(contract_id)?;
                let spec = contract.spec();
                let ticker = spec.ticker().to_string();
                let name = spec.name().to_string();
                let details = spec.details().map(|d| d.to_string());
                let precision = spec.precision.into();
                let initial_supply = contract.total_issued_supply().into();
                let media_idx = if let Some(attachment) = contract.contract_terms().media {
                    Some(self.get_or_insert_media(
                        hex::encode(attachment.digest),
                        attachment.ty.to_string(),
                    )?)
                } else {
                    None
                };
                LocalAssetData {
                    name,
                    precision,
                    ticker: Some(ticker),
                    details,
                    media_idx,
                    initial_supply,
                    max_supply: None,
                    known_circulating_supply: None,
                    bridge_location: None,
                    reject_list: None,
                    linked_from_contract: None,
                }
            }
            AssetSchema::Ifa => {
                let contract = runtime.contract_wrapper::<InflatableFungibleAsset>(contract_id)?;
                let spec = contract.spec();
                let ticker = spec.ticker().to_string();
                let name = spec.name().to_string();
                let details = spec.details().map(|d| d.to_string());
                let precision = spec.precision.into();
                let media_idx = if let Some(attachment) = contract.contract_terms().media {
                    Some(self.get_or_insert_media(
                        hex::encode(attachment.digest),
                        attachment.ty.to_string(),
                    )?)
                } else {
                    None
                };
                let initial_supply = contract.total_issued_supply().into();
                let max_supply = contract.max_supply().into();
                let known_circulating_supply = match valid_transfer {
                    Some(valid_transfer) => {
                        IfaWrapper::with(runtime.consignment_data(&valid_transfer)?)
                            .total_issued_supply()
                            .into()
                    }
                    None => initial_supply,
                };
                let reject_list = contract
                    .reject_list_url()
                    .map(|u| RgbRejectListInfo::Url(u.to_string()));
                LocalAssetData {
                    name,
                    precision,
                    ticker: Some(ticker),
                    details,
                    media_idx,
                    initial_supply,
                    max_supply: Some(max_supply),
                    known_circulating_supply: Some(known_circulating_supply),
                    bridge_location: None,
                    reject_list,
                    linked_from_contract: contract_link(contract.link_from())?,
                }
            }
            AssetSchema::Bfa => {
                let contract = runtime.contract_wrapper::<BridgedFungibleAsset>(contract_id)?;
                let media_idx = if let Some(attachment) = contract.contract_terms().media {
                    Some(self.get_or_insert_media(
                        hex::encode(attachment.digest),
                        attachment.ty.to_string(),
                    )?)
                } else {
                    None
                };
                let reject_list = contract.reject_list().map(RgbRejectListInfo::from);
                LocalAssetData {
                    name: contract.name().to_string(),
                    precision: contract.precision().into(),
                    ticker: Some(contract.ticker().to_string()),
                    details: contract.details().map(|d| d.to_string()),
                    media_idx,
                    initial_supply: 0,
                    max_supply: None,
                    known_circulating_supply: None,
                    bridge_location: Some(contract.bridge_location().into()),
                    reject_list,
                    linked_from_contract: contract_link(contract.link_from())?,
                }
            }
        };

        self.add_asset_to_db(
            contract_id.to_string(),
            &asset_schema,
            None,
            timestamp,
            local_asset_data,
        )?;

        Ok(())
    }

    /// List the media files for a given RGB asset.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    pub fn list_asset_media(&self, asset_id: String) -> Result<HashSet<Media>, Error> {
        info!(self.logger, "Listing media for asset '{}'...", asset_id);
        let asset = self.database.check_asset_exists(asset_id)?;
        let medias = self.get_asset_medias(asset.media_idx)?;
        info!(self.logger, "List asset media completed");
        Ok(medias)
    }

    /// The consignment bytes of a pending send, for tests.
    #[doc(hidden)]
    pub fn send_consignment_bytes(&self, txid: &str, asset_id: &str) -> Option<Vec<u8>> {
        self.transfer_artifacts
            .get(txid)
            .and_then(|a| a.consignment_bytes.borrow().get(asset_id).cloned())
    }

    /// Set the consignment bytes of a pending send, for tests. [`Wallet::send_end`] then hashes,
    /// encrypts and posts them.
    #[doc(hidden)]
    pub fn set_send_consignment_bytes(
        &mut self,
        txid: &str,
        asset_id: &str,
        bytes: Vec<u8>,
    ) -> Result<(), Error> {
        self.transfer_artifacts
            .get_mut(txid)
            .ok_or_else(|| Error::UnknownTransfer {
                txid: txid.to_string(),
            })?
            .consignment_bytes
            .get_mut()
            .insert(asset_id.to_string(), bytes);
        Ok(())
    }

    /// Create consignments for a PSBT created with the [`send_begin`](Wallet::send_begin) method.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    #[cfg(feature = "esplora")]
    pub async fn create_consignments(&self, psbt: String) -> Result<(), Error> {
        info!(self.logger, "Creating consignments...");
        let psbt = Psbt::from_str(&psbt)?;
        let txid = psbt.unsigned_tx.compute_txid().to_string();
        let tx = psbt.extract_tx().map_err(InternalError::from)?;
        let cp = self.shared_checkpoint("create_consignments");
        if let Err(e) = self._build_send_consignments(&txid, &tx).await {
            self.rollback_shared(cp);
            return Err(e);
        }
        self.flush().await?;
        info!(self.logger, "Create consignments completed");
        Ok(())
    }

    /// Complete a donation send with a DB update only. This also broadcasts the transaction and
    /// updates BDK and the UTXOs.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    #[cfg(feature = "esplora")]
    pub async fn send_end_db_update_only(
        &mut self,
        online: Online,
        signed_psbt: String,
    ) -> Result<OperationResult, Error> {
        let cp = self.checkpoint("send_end_db_update_only");
        let res = self._send_end_db_update_only(online, signed_psbt).await;
        self.commit(cp, res, |_| false).await
    }

    /// Get the height at which a transaction was mined.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    #[cfg(feature = "esplora")]
    pub async fn get_tx_height(&self, online: Online, txid: String) -> Result<Option<u32>, Error> {
        info!(self.logger, "Getting TX height...");
        self.check_online(online)?;
        let _ = RgbTxid::from_str(&txid).map_err(|_| Error::InvalidTxid)?;
        let height = self.indexer().get_tx_height(&txid).await?;
        info!(self.logger, "Get TX height completed");
        Ok(height)
    }

    /// Update RGB witnesses.
    ///
    /// Pre-fetches the witnesses the stock refreshes and the block headers of their stored SPV
    /// proofs.
    ///
    /// <div class="warning">This method is meant for special usage and is normally not needed, use
    /// it only if you know what you're doing</div>
    #[cfg(feature = "esplora")]
    pub async fn update_witnesses(
        &self,
        online: Online,
        after_height: u32,
        force_witnesses: Vec<RgbTxid>,
    ) -> Result<UpdateRes, Error> {
        info!(self.logger, "Updating witnesses...");
        self.check_online(online)?;

        let resolver = self
            .prefetch_witness_updates(after_height, &force_witnesses)
            .await?;
        let update_res =
            self.rgb_runtime()?
                .update_witnesses(&resolver, after_height, force_witnesses)?;
        self.flush().await?;

        info!(self.logger, "Update witnesses completed");
        Ok(update_res)
    }
}

/// Load an RGB fascia from the provided bytes.
///
/// <div class="warning">This method is meant for special usage and is normally not needed, use
/// it only if you know what you're doing</div>
pub fn load_fascia(fascia: &[u8]) -> Result<Fascia, Error> {
    parse_fascia(fascia, u64::MAX)
}

/// Check whether the provided URL points to a valid proxy.
///
/// An error is raised if the provided proxy URL is invalid or if the service is running an
/// unsupported protocol version.
#[cfg(feature = "esplora")]
pub async fn check_proxy_url(proxy_url: &str) -> Result<(), Error> {
    crate::utils::check_proxy(proxy_url).await.map(|_| ())
}

/// Validate a consignment using the witness bundled in the consignment (offchain).
///
/// This works before the witness transaction is broadcast. The consignment bytes are
/// the raw strict-encoded consignment (not base64). The `txid` is the witness
/// transaction ID. The fallback resolver uses witness data from the consignment itself.
///
/// Returns a `ValidateConsignmentResult` with validity status, warnings, and error details.
///
/// The mints in a BFA history are checked only online: a consignment that holds one gives the
/// `external_anchors` error.
#[cfg(feature = "esplora")]
pub fn validate_consignment_offchain(
    consignment_bytes: &[u8],
    txid: &str,
    bitcoin_network: BitcoinNetwork,
) -> Result<ValidateConsignmentResult, Error> {
    let consignment = RgbTransfer::load(consignment_bytes).map_err(|e| Error::Internal {
        details: format!("Failed to load consignment: {e}"),
    })?;

    let witness_id = RgbTxid::from_str(txid).map_err(|_| Error::InvalidTxid)?;
    let chain_net: ChainNet = bitcoin_network.into();
    let asset_schema: AssetSchema = consignment.schema_id().try_into()?;
    let schema_rules = asset_schema.schema_rules();

    let mut cache = HashMap::new();
    for bw in consignment.bundled_witnesses() {
        cache.insert(
            bw.witness_id(),
            WitnessStatus::Resolved(bw.tx.clone(), WitnessOrd::Tentative),
        );
    }
    let wasm_resolver = crate::utils::PreFetchResolver::new(cache, chain_net);
    let resolver = crate::utils::OffchainResolverWasm {
        witness_id,
        consignment: &consignment,
        fallback: &wasm_resolver,
    };

    let validation_config = ValidationConfig {
        chain_net,
        ..Default::default()
    };

    match consignment
        .clone()
        .validate(&schema_rules, &resolver, &validation_config)
    {
        Ok(valid_consignment) => {
            let status = valid_consignment.validation_status();
            Ok(ValidateConsignmentResult {
                valid: true,
                warnings: Some(
                    status
                        .warnings
                        .iter()
                        .map(|w| w.to_string())
                        .collect::<Vec<_>>(),
                ),
                error: None,
                details: None,
            })
        }
        Err(ValidationError::InvalidConsignment(failure)) => Ok(ValidateConsignmentResult {
            valid: false,
            warnings: None,
            error: Some("invalid".to_string()),
            details: Some(failure.to_string()),
        }),
        Err(ValidationError::ResolverError(e)) => Ok(ValidateConsignmentResult {
            valid: false,
            warnings: None,
            error: Some("resolver".to_string()),
            details: Some(e.to_string()),
        }),
        Err(ValidationError::PendingClaims(count)) => Ok(ValidateConsignmentResult {
            valid: false,
            warnings: None,
            error: Some("external_anchors".to_string()),
            details: Some(format!("{count} mint claim(s) to check online")),
        }),
        Err(e) => Ok(ValidateConsignmentResult {
            valid: false,
            warnings: None,
            error: Some("unexpected".to_string()),
            details: Some(e.to_string()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_fascia_reads_bytes() {
        let fascia = load_fascia(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/inspection/fascia_send.fascia"
        )))
        .unwrap();
        assert_eq!(
            fascia.witness_id().to_string(),
            "1a50c7d5798f312d3f2414980b7eb1d04690985ee971848c147d49c0bebf6337"
        );
        assert_eq!(
            load_fascia(b"not a fascia").err(),
            Some(Error::InvalidFascia)
        );
    }

    #[test]
    fn validate_consignment_offchain_invalid_bytes() {
        let result = validate_consignment_offchain(
            b"not a valid consignment",
            "0000000000000000000000000000000000000000000000000000000000000000",
            BitcoinNetwork::Regtest,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, Error::Internal { details: ref d } if d.contains("Failed to load consignment")),
            "expected Internal error with load failure, got: {err:?}"
        );
    }

    #[test]
    fn validate_consignment_offchain_invalid_txid() {
        let result = validate_consignment_offchain(
            b"not a valid consignment",
            "not-a-txid",
            BitcoinNetwork::Regtest,
        );
        // Will fail on consignment load before txid parsing
        assert!(result.is_err());
    }

    #[test]
    fn validate_consignment_result_serde_roundtrip() {
        let result = ValidateConsignmentResult {
            valid: true,
            warnings: Some(vec!["warn1".to_string()]),
            error: None,
            details: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        let deserialized: ValidateConsignmentResult = serde_json::from_str(&json).unwrap();
        assert!(deserialized.valid);
        assert_eq!(deserialized.warnings.unwrap(), vec!["warn1".to_string()]);
        assert!(deserialized.error.is_none());

        let result_invalid = ValidateConsignmentResult {
            valid: false,
            warnings: None,
            error: Some("invalid".to_string()),
            details: Some("schema mismatch".to_string()),
        };
        let json = serde_json::to_string(&result_invalid).unwrap();
        let deserialized: ValidateConsignmentResult = serde_json::from_str(&json).unwrap();
        assert!(!deserialized.valid);
        assert_eq!(deserialized.error.unwrap(), "invalid");
    }

    #[test]
    fn batch_transfer_sent_only_after_send_end() {
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let wallet = make_test_wallet();
        let txid = "0000000000000000000000000000000000000000000000000000000000000001";
        // send_begin saves the send as Initiated
        let idx = wallet
            .database
            .set_batch_transfer(DbBatchTransferActMod {
                txid: ActiveValue::Set(Some(txid.to_string())),
                status: ActiveValue::Set(TransferStatus::Initiated),
                ..Default::default()
            })
            .unwrap();
        assert!(!wallet.is_batch_transfer_sent(txid).unwrap());

        // send_end moves it to WaitingCounterparty
        wallet
            .database
            .update_batch_transfer(&mut DbBatchTransferActMod {
                idx: ActiveValue::Set(idx),
                status: ActiveValue::Set(TransferStatus::WaitingCounterparty),
                ..Default::default()
            })
            .unwrap();
        assert!(wallet.is_batch_transfer_sent(txid).unwrap());
    }

    #[test]
    fn list_asset_media_lists_db_media() {
        use crate::database::memory_db::{ActiveValue, DbAssetActMod, DbMediaActMod};
        use crate::wallet::offline::test_wallet::make_test_wallet;

        let wallet = make_test_wallet();
        let asset_id = |b: u8| ContractId::copy_from_slice([b; 32]).unwrap().to_string();
        assert!(matches!(
            wallet.list_asset_media(asset_id(7)),
            Err(Error::AssetNotFound { .. })
        ));

        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(asset_id(8)),
                schema: ActiveValue::Set(AssetSchema::Nia),
                ..Default::default()
            })
            .unwrap();
        assert!(wallet.list_asset_media(asset_id(8)).unwrap().is_empty());

        let digest = hex::encode(sha256_digest(b"media"));
        let media_idx = wallet
            .database
            .set_media(DbMediaActMod {
                digest: ActiveValue::Set(digest.clone()),
                mime: ActiveValue::Set(s!("text/plain")),
                ..Default::default()
            })
            .unwrap();
        wallet
            .database
            .set_asset(DbAssetActMod {
                id: ActiveValue::Set(asset_id(9)),
                schema: ActiveValue::Set(AssetSchema::Ifa),
                media_idx: ActiveValue::Set(Some(media_idx)),
                ..Default::default()
            })
            .unwrap();
        let media = Media {
            file_path: wallet
                .get_media_dir()
                .join(&digest)
                .to_string_lossy()
                .into(),
            digest,
            mime: s!("text/plain"),
        };
        assert_eq!(
            wallet.list_asset_media(asset_id(9)).unwrap(),
            HashSet::from([media])
        );
    }

    #[test]
    fn indexer_protocol_display() {
        assert_eq!(IndexerProtocol::Esplora.to_string(), "Esplora");
    }
}
