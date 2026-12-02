use super::*;

use reqwest::StatusCode;

/// Selector of `getFundsInBlock(uint256,uint256)` on a bridge contract (`MinimalBridge`)
const FUNDS_IN_BLOCK_SELECTOR: &str = "0x2ce06e2d";
/// Selector of `circulatingSupply()` on a bridge contract (`MinimalBridge`)
pub(crate) const CIRCULATING_SUPPLY_SELECTOR: &str = "0x9358928b";

/// Selector of `length()` on a reject list contract (`IRgbRejectList`)
pub(crate) const REJECT_LIST_LENGTH_SELECTOR: &str = "0x1f7b6d32";
/// Selector of `entries(uint256,uint256)` on a reject list contract (`IRgbRejectList`)
pub(crate) const REJECT_LIST_ENTRIES_SELECTOR: &str = "0x17b937e6";
/// Maximum number of reject list entries requested with a single `entries` call
const REJECT_LIST_PAGE_SIZE: u64 = 1000;
/// Number of times a JSON-RPC request is sent again when it fails for a temporary reason
const RPC_RETRIES: u32 = 2;
/// Pause before a JSON-RPC request is sent again, multiplied by the number of the retry
#[cfg(not(test))]
const RPC_RETRY_PAUSE: Duration = Duration::from_secs(1);
#[cfg(test)]
const RPC_RETRY_PAUSE: Duration = Duration::from_millis(10);
/// The status of the lock confirming a mint, which has to be included on the external chain
/// before the block the mint commits to (`before_block`), as recorded by the bridge contract as of
/// a finalized block (see [`EvmClient::mint_lock_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MintLockStatus {
    /// The lock is recorded, included before `before_block`
    Confirmed,
    /// No lock is recorded yet, but one may still be included before `before_block`
    Pending,
    /// The lock is recorded but not before `before_block`, or the block at `before_block - 1` is
    /// finalized and no lock is recorded in it or before it: the mint will never be confirmed
    Expired,
}

const NO_PARAMS: [u8; 0] = [];

/// JSON-RPC client for an EVM node.
pub(crate) struct EvmClient {
    client: reqwest::Client,
    rpc_url: String,
}

fn strip_hex_prefix<'a>(value: &'a str, what: &str) -> Result<&'a str, Error> {
    value.strip_prefix("0x").ok_or_else(|| Error::Network {
        details: format!("invalid EVM {what} {value}: missing 0x prefix"),
    })
}

fn parse_quantity(value: &str, what: &str) -> Result<u64, Error> {
    u64::from_str_radix(strip_hex_prefix(value, what)?, 16).map_err(|e| Error::Network {
        details: format!("invalid EVM {what} {value}: {e}"),
    })
}

/// Decode the ABI word (32 bytes) at word `index` of the `0x`-prefixed hex `data`.
fn abi_word(data: &str, index: usize) -> Result<[u8; 32], Error> {
    // slice bytes: a str slice can split a multi-byte char and panic
    let hex = strip_hex_prefix(data, "ABI data")?.as_bytes();
    // the index can come from the data, as an array offset
    let end = index
        .checked_add(1)
        .and_then(|words| words.checked_mul(64))
        .ok_or_else(|| abi_error("word index out of range"))?;
    let start = end - 64;
    if hex.len() < end {
        return Err(Error::Network {
            details: format!("ABI data too short: expected at least {end} hex chars"),
        });
    }
    let mut buf = [0u8; 32];
    hex::decode_to_slice(&hex[start..end], &mut buf).map_err(|e| Error::Network {
        details: format!("ABI hex decode error: {e}"),
    })?;
    Ok(buf)
}

/// Decode the ABI word at word `index` as a `u64`. Return `None` if it does not fit.
fn abi_word_u64(data: &str, index: usize) -> Result<Option<u64>, Error> {
    let word = abi_word(data, index)?;
    if word[..24].iter().any(|b| *b != 0) {
        return Ok(None);
    }
    Ok(word.last_chunk().copied().map(u64::from_be_bytes))
}

/// An entry of a reject list kept by an `IRgbRejectList` EVM contract (`IRgbRejectList.Entry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmRejectListEntry {
    /// RGB operation output the entry is about, as `<operation ID>/<assignment type>/<index>`
    pub opout: String,
    /// Whether the entry rejects (`true`) or allows (`false`) the opout
    pub reject: bool,
}

/// The entries of a reject list kept by an `IRgbRejectList` EVM contract, as read from it, see
/// [`ResolveRejectList::get_evm_reject_list`](crate::no_wallet::ResolveRejectList::get_evm_reject_list).
#[derive(Debug, PartialEq, Eq)]
pub struct EvmRejectList {
    /// All the entries, in append order, as of the latest block
    pub entries: Vec<EvmRejectListEntry>,
    /// How many of the leading entries were appended in finalized blocks
    pub finalized: usize,
}

fn abi_error(details: &str) -> Error {
    Error::Network {
        details: format!("invalid ABI data: {details}"),
    }
}

fn abi_word_u16(data: &str, index: usize) -> Result<u16, Error> {
    abi_word_u64(data, index)?
        .and_then(|v| u16::try_from(v).ok())
        .ok_or_else(|| abi_error("bad uint16"))
}

/// Decode the result of `entries(uint256,uint256)`, an ABI-encoded
/// `(bytes32, uint16, uint16, bool)[]`: the array offset, its length, then four words per entry.
fn decode_reject_list_entries(data: &str) -> Result<Vec<EvmRejectListEntry>, Error> {
    // check the offset and the length against the data size before they make an index
    let words = strip_hex_prefix(data, "ABI data")?.len() / 64;
    let len_index = abi_word_u64(data, 0)?
        .filter(|o| o % 32 == 0)
        .and_then(|o| usize::try_from(o / 32).ok())
        .filter(|i| *i < words)
        .ok_or_else(|| abi_error("bad array offset"))?;
    let len = abi_word_u64(data, len_index)?
        .and_then(|l| usize::try_from(l).ok())
        .filter(|l| {
            l.checked_mul(4)
                .and_then(|entry_words| entry_words.checked_add(len_index + 1))
                .is_some_and(|end| end <= words)
        })
        .ok_or_else(|| abi_error("bad array length"))?;
    let mut entries = vec![];
    for i in 0..len {
        let base = len_index + 1 + 4 * i;
        let opout = Opout {
            op: OpId::from(abi_word(data, base)?),
            ty: AssignmentType::with(abi_word_u16(data, base + 1)?),
            no: abi_word_u16(data, base + 2)?,
        };
        let reject = match abi_word_u64(data, base + 3)? {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(abi_error("bad bool")),
        };
        entries.push(EvmRejectListEntry {
            opout: opout.to_string(),
            reject,
        });
    }
    Ok(entries)
}

#[derive(Debug, Serialize)]
struct RpcRequest<P: Serialize> {
    jsonrpc: &'static str,
    method: &'static str,
    params: P,
    id: u64,
}

#[derive(Debug, Deserialize)]
struct RpcResponse<R> {
    result: Option<R>,
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

/// Transaction call object for `eth_call`.
#[derive(Debug, Serialize)]
struct CallObject {
    to: String,
    data: String,
}

#[derive(Debug, Deserialize)]
struct BlockHeader {
    number: String,
}

impl EvmClient {
    pub(crate) fn new(rpc_url: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            rpc_url: rpc_url.to_string(),
        }
    }

    /// Report a failure of the HTTP client without its URL (see [`Self::endpoint`]).
    fn req_err(e: reqwest::Error) -> Error {
        Error::Network {
            details: format!("EVM RPC: {}", e.without_url()),
        }
    }

    /// The endpoint as scheme and host, with the port. Hosted endpoints put the API key in the
    /// path, the query or the user info.
    pub(crate) fn endpoint(&self) -> String {
        match reqwest::Url::parse(&self.rpc_url) {
            Ok(url) => url.origin().ascii_serialization(),
            Err(_) => s!("<invalid URL>"),
        }
    }

    /// The parts of the RPC URL that can hold an API key: the user info, the path segments and the
    /// query keys and values.
    fn url_parts(&self) -> Vec<String> {
        // an invalid URL fails before any node answers
        let Ok(url) = reqwest::Url::parse(&self.rpc_url) else {
            return vec![];
        };
        let mut parts = vec![url.username().to_string()];
        parts.extend(url.password().map(str::to_string));
        parts.extend(
            url.path_segments()
                .into_iter()
                .flatten()
                .map(str::to_string),
        );
        parts.extend(
            url.query_pairs()
                .flat_map(|(k, v)| [k.into_owned(), v.into_owned()]),
        );
        parts.retain(|p| !p.is_empty());
        parts
    }

    /// Post a JSON-RPC request. Send it again, up to [`RPC_RETRIES`] times after a pause, when it
    /// cannot be sent or the node is temporarily unavailable (HTTP 502, 503 or 504). A timed out
    /// request is not sent again.
    async fn post(&self, body: &impl Serialize) -> Result<reqwest::Response, Error> {
        let mut retries = 0;
        loop {
            let res = self
                .client
                .post(&self.rpc_url)
                .timeout(CLIENT_TIMEOUT)
                .json(body)
                .send()
                .await;
            let temporary = match &res {
                Ok(resp) => matches!(
                    resp.status(),
                    StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                ),
                Err(e) => !e.is_timeout() && !e.is_builder(),
            };
            if !temporary || retries == RPC_RETRIES {
                return res.map_err(Self::req_err);
            }
            retries += 1;
            let pause = RPC_RETRY_PAUSE * retries;
            <crate::utils::WasmSleeper as esplora_client::Sleeper>::sleep(pause).await;
        }
    }

    /// Report an error from the node. Hide its message when it repeats part of the RPC URL.
    fn rpc_error(&self, method: &str, err: RpcError) -> Error {
        let details = if self
            .url_parts()
            .iter()
            .any(|p| err.message.contains(p.as_str()))
        {
            format!(
                "{method} error {}: <message hidden: it holds part of the RPC URL>",
                err.code
            )
        } else {
            format!("{method} error {}: {}", err.code, err.message)
        };
        Error::Network { details }
    }

    /// Hide the value in `err` when the value repeats part of the RPC URL.
    fn hide_node_value(&self, value: &str, what: &str, err: Error) -> Error {
        if self.url_parts().iter().any(|p| value.contains(p.as_str())) {
            Error::Network {
                details: format!(
                    "invalid EVM {what}: <value hidden: it holds part of the RPC URL>"
                ),
            }
        } else {
            err
        }
    }

    /// Parse a quantity from the node. Hide the value when it repeats part of the RPC URL.
    fn node_quantity(&self, value: &str, what: &str) -> Result<u64, Error> {
        parse_quantity(value, what).map_err(|e| self.hide_node_value(value, what, e))
    }

    fn null_result(method: &str) -> Error {
        Error::Network {
            details: format!("{method} returned null result"),
        }
    }

    /// Call a JSON-RPC method. Fail if it reports an error or no result.
    async fn rpc<P: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &'static str,
        params: P,
    ) -> Result<R, Error> {
        self.try_rpc(method, params)
            .await?
            .map_err(|err| self.rpc_error(method, err))?
            .ok_or_else(|| Self::null_result(method))
    }

    /// Call a JSON-RPC method. Return the error it reports apart from the other failures, and
    /// its result, which can be null.
    async fn try_rpc<P: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &'static str,
        params: P,
    ) -> Result<Result<Option<R>, RpcError>, Error> {
        let body = RpcRequest {
            jsonrpc: "2.0",
            method,
            params,
            id: 1,
        };
        crate::abort::race(async {
            let resp: RpcResponse<R> = self
                .post(&body)
                .await?
                .json()
                .await
                .map_err(Self::req_err)?;
            Ok(match resp.error {
                Some(err) => Err(err),
                None => Ok(resp.result),
            })
        })
        .await
    }

    /// EIP-155 chain ID of the chain the node is on (`eth_chainId`).
    pub(crate) async fn chain_id(&self) -> Result<u64, Error> {
        self.node_quantity(
            &self.rpc::<_, String>("eth_chainId", NO_PARAMS).await?,
            "chain ID",
        )
    }

    /// Number of the latest block (`eth_blockNumber`).
    pub(crate) async fn block_number(&self) -> Result<u64, Error> {
        self.node_quantity(
            &self.rpc::<_, String>("eth_blockNumber", NO_PARAMS).await?,
            "block number",
        )
    }

    /// Number of the latest finalized block.
    pub(crate) async fn finalized_block_number(&self) -> Result<u64, Error> {
        let method = "eth_getBlockByNumber";
        let header: Option<BlockHeader> = self
            .try_rpc(method, ("finalized", false))
            .await?
            .map_err(|err| self.rpc_error(method, err))?;
        let header = header.ok_or_else(|| Error::Network {
            details: s!("the node reports no finalized block"),
        })?;
        self.node_quantity(&header.number, "block number")
    }

    /// Check that the node serves what confirming mints needs: the latest finalized block and the
    /// contract state as of it. Fail with [`Error::InvalidEvmRpcUrl`] if it does not.
    pub(crate) async fn check_mint_support(&self) -> Result<(), Error> {
        let finalized_block =
            self.finalized_block_number()
                .await
                .map_err(|e| Error::InvalidEvmRpcUrl {
                    details: format!("cannot get the latest finalized block: {e}"),
                })?;
        self.eth_call(&EvmAddress::default(), s!("0x"), Some(finalized_block))
            .await
            .map_err(|e| Error::InvalidEvmRpcUrl {
                details: format!(
                    "cannot read the state as of the latest finalized block, an endpoint keeping \
                     it is needed: {e}"
                ),
            })?;
        Ok(())
    }

    /// The block the lock of `amount` with ID `lock_id` was included in, as recorded by the bridge
    /// contract at `contract` as of `block`, if any.
    ///
    /// An address with no code (calling it returns no data) or a contract without the function
    /// (calling it reverts) cannot have recorded any lock.
    async fn funds_in_block(
        &self,
        contract: &EvmAddress,
        lock_id: &LockId,
        amount: u64,
        block: Option<u64>,
    ) -> Result<Option<u64>, Error> {
        let data = format!(
            "{FUNDS_IN_BLOCK_SELECTOR}{}{amount:064x}",
            hex::encode(lock_id.to_byte_array())
        );
        let Some(result) = self.eth_call_unless_reverted(contract, data, block).await? else {
            return Ok(None);
        };
        if result == "0x" {
            return Ok(None);
        }
        // compare the exact hex length: trailing data is refused
        let hex = strip_hex_prefix(&result, "ABI data")
            .map_err(|e| self.hide_node_value(&result, "ABI data", e))?;
        if hex.len() != 64 {
            return Err(abi_error("unexpected getFundsInBlock result size"));
        }
        // the record is the block plus one, zero means there is none
        let block_plus_one = abi_word_u64(&result, 0)?
            .ok_or_else(|| abi_error("lock block doesn't fit in a u64"))?;
        Ok(block_plus_one.checked_sub(1))
    }

    /// The status of the lock of `amount` with ID `lock_id`, which has to be included before
    /// `before_block`, as recorded by the bridge contract at `contract` as of `finalized_block`
    /// (see [`Self::finalized_block_number`]). The caller reads that block once for all the locks
    /// it checks.
    pub(crate) async fn mint_lock_status(
        &self,
        contract: &EvmAddress,
        lock_id: &LockId,
        amount: u64,
        before_block: u64,
        finalized_block: u64,
    ) -> Result<MintLockStatus, Error> {
        Ok(
            match self
                .funds_in_block(contract, lock_id, amount, Some(finalized_block))
                .await?
            {
                Some(block) if block < before_block => MintLockStatus::Confirmed,
                Some(_) => MintLockStatus::Expired,
                // a lock not recorded as of the finalized block can only be included after it
                None if finalized_block.saturating_add(1) >= before_block => {
                    MintLockStatus::Expired
                }
                None => MintLockStatus::Pending,
            },
        )
    }

    /// Whether the bridge contract at `contract` records, as of the latest block, a lock of
    /// `amount` with ID `lock_id` included before `before_block`, finalized or not.
    pub(crate) async fn mint_lock_recorded(
        &self,
        contract: &EvmAddress,
        lock_id: &LockId,
        amount: u64,
        before_block: u64,
    ) -> Result<bool, Error> {
        Ok(matches!(
            self.funds_in_block(contract, lock_id, amount, None).await?,
            Some(block) if block < before_block
        ))
    }

    /// The amount the bridge at `contract` holds locked, read at the latest block. It is an upper
    /// bound: it includes locks that a reorg can still drop. Return `None` if the contract does not
    /// count it: there is no code at `contract` or the call reverts.
    pub(crate) async fn circulating_supply(
        &self,
        contract: &EvmAddress,
    ) -> Result<Option<u64>, Error> {
        let Some(result) = self
            .eth_call_unless_reverted(contract, CIRCULATING_SUPPLY_SELECTOR.to_string(), None)
            .await?
        else {
            return Ok(None);
        };
        if result == "0x" {
            return Ok(None);
        }
        // compare the exact hex length: trailing data is refused
        if strip_hex_prefix(&result, "ABI data")?.len() != 64 {
            return Err(abi_error("unexpected circulatingSupply result size"));
        }
        abi_word_u64(&result, 0)?
            .map(Some)
            .ok_or_else(|| abi_error("circulating supply doesn't fit in a u64"))
    }

    /// The `eth_call` parameters. A `block` of `None` reads at `latest`.
    fn call_params(
        contract: &EvmAddress,
        data: String,
        block: Option<u64>,
    ) -> (CallObject, String) {
        let call = CallObject {
            to: contract.to_string(),
            data,
        };
        (
            call,
            block.map_or_else(|| s!("latest"), |b| format!("0x{b:x}")),
        )
    }

    /// Call `contract` with `data` as of `block`. Return `None` if the call reverts.
    async fn eth_call_unless_reverted(
        &self,
        contract: &EvmAddress,
        data: String,
        block: Option<u64>,
    ) -> Result<Option<String>, Error> {
        let method = "eth_call";
        match self
            .try_rpc(method, Self::call_params(contract, data, block))
            .await?
        {
            Ok(result) => result.map(Some).ok_or_else(|| Self::null_result(method)),
            // nodes report a revert with this message, then the reason if there is one
            Err(err) if err.message.starts_with("execution reverted") => Ok(None),
            Err(err) => Err(self.rpc_error(method, err)),
        }
    }

    async fn eth_call(
        &self,
        contract: &EvmAddress,
        data: String,
        block: Option<u64>,
    ) -> Result<String, Error> {
        self.rpc("eth_call", Self::call_params(contract, data, block))
            .await
    }

    /// Length of the reject list at `contract` as of `block`. Return `None` if there is no
    /// contract there.
    async fn reject_list_length(
        &self,
        contract: &EvmAddress,
        block: u64,
    ) -> Result<Option<u64>, Error> {
        let len_data = self
            .eth_call(
                contract,
                REJECT_LIST_LENGTH_SELECTOR.to_string(),
                Some(block),
            )
            .await?;
        if len_data == "0x" {
            return Ok(None);
        }
        abi_word_u64(&len_data, 0)?
            .map(Some)
            .ok_or_else(|| abi_error("reject list length doesn't fit in a u64"))
    }

    /// All the entries of the `IRgbRejectList` contract at `contract`, in append order.
    ///
    /// The list is append-only. So the entries as of the latest finalized block are the leading
    /// entries as of the latest block. Only the length is read at the finalized block.
    pub(crate) async fn reject_list_entries(
        &self,
        contract: &EvmAddress,
    ) -> Result<EvmRejectList, Error> {
        let block = self.block_number().await?;
        let finalized_block = min(self.finalized_block_number().await?, block);
        // a contract deployed in a non-finalized block has no finalized entries
        let finalized_len = self
            .reject_list_length(contract, finalized_block)
            .await?
            .unwrap_or(0);
        let len = self
            .reject_list_length(contract, block)
            .await?
            .ok_or_else(|| Error::Network {
                details: format!("no contract at the reject list address {contract}"),
            })?;
        if finalized_len > len {
            return Err(Error::Network {
                details: s!("reject list shorter at the latest block than at the finalized one"),
            });
        }
        if len > MAX_REJECT_LIST_ENTRIES {
            return Err(Error::Network {
                details: format!(
                    "reject list too long: {len} entries, at most {MAX_REJECT_LIST_ENTRIES} supported"
                ),
            });
        }
        let mut entries = vec![];
        let mut start = 0;
        while start < len {
            let end = min(start.saturating_add(REJECT_LIST_PAGE_SIZE), len);
            let data = format!("{REJECT_LIST_ENTRIES_SELECTOR}{start:064x}{end:064x}");
            let page =
                decode_reject_list_entries(&self.eth_call(contract, data, Some(block)).await?)?;
            if page.len() as u64 != end - start {
                return Err(abi_error("unexpected reject list page size"));
            }
            entries.extend(page);
            start = end;
        }
        Ok(EvmRejectList {
            entries,
            finalized: finalized_len as usize,
        })
    }
}

/// A claim resolver over the lock statuses fetched from an [`EvmClient`]. It records the mints
/// that will never be confirmed (see [`MintLockStatus::Expired`]).
///
/// [`ResolveClaim`] is synchronous and the browser can only fetch asynchronously, so the statuses
/// of the claims are fetched first.
pub(crate) struct MintClaimResolver {
    chain_id: u64,
    /// Lock statuses, by lock ID, amount and `before_block`
    statuses: HashMap<(LockId, u64, u64), MintLockStatus>,
    /// Operation IDs of the mints that will never be confirmed
    expired: HashSet<OpId>,
}

impl MintClaimResolver {
    /// Read the locks in order at one finalized block. Stop at the first expired lock.
    /// Fetch none when the node is on another chain.
    pub(crate) async fn fetch(
        client: &EvmClient,
        location: &BridgeLocation,
        claims: &[Claim],
    ) -> Result<Self, Error> {
        let BridgeLocation::Evm(EvmContract { chain_id, address }) = location;
        let mut resolver = Self {
            chain_id: client.chain_id().await?,
            statuses: HashMap::new(),
            expired: HashSet::new(),
        };
        if resolver.chain_id != *chain_id {
            return Ok(resolver);
        }
        let finalized_block = client.finalized_block_number().await?;
        for claim in claims {
            let Claim::Lock {
                opid,
                amount,
                before_block,
                ..
            } = claim;
            let lock_id = LockId::from(claim);
            let status = client
                .mint_lock_status(address, &lock_id, *amount, *before_block, finalized_block)
                .await?;
            resolver
                .statuses
                .insert((lock_id, *amount, *before_block), status);
            if status == MintLockStatus::Expired {
                resolver.expired.insert(*opid);
                break;
            }
        }
        Ok(resolver)
    }

    /// Whether the mint with the given operation ID will never be confirmed.
    ///
    /// A mint that is not confirmed but not expired may still be, once its lock is made or
    /// finalized.
    pub(crate) fn is_expired(&self, opid: &OpId) -> bool {
        self.expired.contains(opid)
    }
}

impl ResolveClaim for MintClaimResolver {
    fn evm_chain_id(&self) -> Result<u64, ClaimResolverError> {
        Ok(self.chain_id)
    }

    fn is_confirmed(
        &self,
        _location: &BridgeLocation,
        claim: &Claim,
    ) -> Result<bool, ClaimResolverError> {
        let Claim::Lock {
            amount,
            before_block,
            ..
        } = claim;
        self.statuses
            .get(&(LockId::from(claim), *amount, *before_block))
            .map(|status| *status == MintLockStatus::Confirmed)
            .ok_or_else(|| ClaimResolverError::ResolverIssue(s!("claim not fetched")))
    }
}

/// Refuse an offset or a length past the data. It runs on wasm32 too, where `usize` is 32 bits.
#[cfg(test)]
pub(crate) fn check_abi_bounds() {
    for offset in [1u64 << 63, u64::MAX - 31, 96] {
        let bad_offset = format!("0x{offset:064x}{:064x}", 0);
        assert!(
            matches!(decode_reject_list_entries(&bad_offset), Err(Error::Network { ref details }) if details.contains("bad array offset"))
        );
    }
    for len in [1u64 << 62, u64::MAX, 1] {
        let bad_len = format!("0x{:064x}{len:064x}", 32);
        assert!(
            matches!(decode_reject_list_entries(&bad_len), Err(Error::Network { ref details }) if details.contains("bad array length"))
        );
    }
    assert!(abi_word("0x", usize::MAX).is_err());
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// An opout derived from `b`, with all its fields different.
    pub(crate) fn test_opout(b: u8) -> Opout {
        Opout {
            op: OpId::from([b; 32]),
            ty: AssignmentType::with(4000 + b as u16),
            no: 100 + b as u16,
        }
    }

    pub(crate) fn test_entry(b: u8, reject: bool) -> EvmRejectListEntry {
        EvmRejectListEntry {
            opout: test_opout(b).to_string(),
            reject,
        }
    }

    /// ABI-encode reject list entries as `entries` returns them.
    pub(crate) fn encode_entries(entries: &[(u8, bool)]) -> String {
        let mut data = format!("0x{:064x}{:064x}", 32, entries.len());
        for (b, reject) in entries {
            let opout = test_opout(*b);
            data.push_str(&hex::encode(opout.op.to_byte_array()));
            data.push_str(&format!("{:064x}", opout.ty.to_inner()));
            data.push_str(&format!("{:064x}", opout.no));
            data.push_str(&format!("{:064x}", *reject as u8));
        }
        data
    }

    pub(crate) fn mock_rpc(
        server: &mut mockito::Server,
        request: &str,
        body: &str,
    ) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJsonString(request.to_string()))
            .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,{body}}}"#))
            .expect(1)
            .create()
    }

    pub(crate) fn mock_finalized_block(
        server: &mut mockito::Server,
        finalized: u64,
    ) -> mockito::Mock {
        mock_rpc(
            server,
            r#"{"method":"eth_getBlockByNumber","params":["finalized",false]}"#,
            &format!(r#""result":{{"number":"0x{finalized:x}"}}"#),
        )
    }

    pub(crate) fn mock_eth_call(
        server: &mut mockito::Server,
        to: &str,
        block: u64,
        data: &str,
        result: &str,
    ) -> mockito::Mock {
        mock_rpc(
            server,
            &format!(
                r#"{{"method":"eth_call","params":[{{"to":"{to}","data":"{data}"}},"0x{block:x}"]}}"#
            ),
            &format!(r#""result":"{result}""#),
        )
    }

    /// A nonzero contract address, as the node expects it.
    const CONTRACT: &str = "0x00000000000000000000000000000000000000b1";

    fn contract() -> EvmAddress {
        EvmAddress::from_str(CONTRACT).unwrap()
    }

    #[test]
    fn reject_list_entries_decode() {
        let page = encode_entries(&[(1, true), (2, false)]);
        let expected = vec![test_entry(1, true), test_entry(2, false)];
        assert_eq!(decode_reject_list_entries(&page).unwrap(), expected);
        let empty = format!("0x{:064x}{:064x}", 32, 0);
        assert!(decode_reject_list_entries(&empty).unwrap().is_empty());
        // a bool word other than 0 or 1
        let bad_bool = format!(
            "0x{:064x}{:064x}{}{:064x}{:064x}{:064x}",
            32,
            1,
            "01".repeat(32),
            1,
            0,
            2
        );
        assert!(decode_reject_list_entries(&bad_bool).is_err());
        // a type or number that does not fit a uint16
        for (ty, no) in [(1 << 16, 0), (0, 1 << 16)] {
            let bad_u16 = format!(
                "0x{:064x}{:064x}{}{:064x}{:064x}{:064x}",
                32,
                1,
                "01".repeat(32),
                ty,
                no,
                1
            );
            assert!(
                matches!(decode_reject_list_entries(&bad_u16), Err(Error::Network { ref details }) if details.contains("bad uint16"))
            );
        }
        // a truncated page
        assert!(decode_reject_list_entries(&page[..page.len() - 64]).is_err());
        check_abi_bounds();
        // a multi-byte char across a word boundary
        let page = format!("0x{:063x}é{:063x}", 32, 0);
        assert!(decode_reject_list_entries(&page).is_err());
    }

    #[test]
    fn chain_id() {
        let mut server = mockito::Server::new();
        let mock = mock_rpc(
            &mut server,
            r#"{"method":"eth_chainId"}"#,
            r#""result":"0x7a69""#,
        );
        assert_eq!(
            block_on(EvmClient::new(&server.url()).chain_id()).unwrap(),
            31337
        );
        mock.assert();

        let mut server = mockito::Server::new();
        let _mock = mock_rpc(
            &mut server,
            r#"{"method":"eth_chainId"}"#,
            r#""error":{"code":-32601,"message":"not found"}"#,
        );
        let result = block_on(EvmClient::new(&server.url()).chain_id());
        assert!(
            matches!(result, Err(Error::Network { ref details }) if details == "eth_chainId error -32601: not found")
        );

        // a value that holds no part of the URL is reported
        let client = EvmClient::new("http://node.example/v3/PATHKEY");
        assert!(matches!(
            client.node_quantity("7a69", "chain ID"),
            Err(Error::Network { ref details }) if details == "invalid EVM chain ID 7a69: missing 0x prefix"
        ));
        assert!(matches!(
            client.node_quantity("0xzz", "chain ID"),
            Err(Error::Network { ref details }) if details.starts_with("invalid EVM chain ID 0xzz: ")
        ));
    }

    #[test]
    fn reject_list_entries() {
        let length = |len: u64| format!("0x{len:064x}");
        let entries_data =
            |start: u64, end: u64| format!("{REJECT_LIST_ENTRIES_SELECTOR}{start:064x}{end:064x}");
        // the latest block is 0x10, the finalized block is 8
        let server_with_lengths = |finalized_len: &str, len: &str| {
            let mut server = mockito::Server::new();
            let mocks = vec![
                mock_rpc(
                    &mut server,
                    r#"{"method":"eth_blockNumber"}"#,
                    r#""result":"0x10""#,
                ),
                mock_finalized_block(&mut server, 8),
                mock_eth_call(
                    &mut server,
                    CONTRACT,
                    8,
                    REJECT_LIST_LENGTH_SELECTOR,
                    finalized_len,
                ),
                mock_eth_call(
                    &mut server,
                    CONTRACT,
                    0x10,
                    REJECT_LIST_LENGTH_SELECTOR,
                    len,
                ),
            ];
            (server, mocks)
        };
        let read = |server: &mockito::Server| {
            block_on(EvmClient::new(&server.url()).reject_list_entries(&contract()))
        };

        // two pages
        let all = (0..=REJECT_LIST_PAGE_SIZE)
            .map(|i| (i as u8, i % 2 == 0))
            .collect::<Vec<_>>();
        let split = REJECT_LIST_PAGE_SIZE as usize;
        let (mut server, mut mocks) = server_with_lengths(&length(1), &length(all.len() as u64));
        mocks.push(mock_eth_call(
            &mut server,
            CONTRACT,
            0x10,
            &entries_data(0, REJECT_LIST_PAGE_SIZE),
            &encode_entries(&all[..split]),
        ));
        mocks.push(mock_eth_call(
            &mut server,
            CONTRACT,
            0x10,
            &entries_data(REJECT_LIST_PAGE_SIZE, all.len() as u64),
            &encode_entries(&all[split..]),
        ));
        assert_eq!(
            read(&server).unwrap(),
            EvmRejectList {
                entries: all.iter().map(|(b, r)| test_entry(*b, *r)).collect(),
                finalized: 1,
            }
        );
        mocks.iter().for_each(|m| m.assert());

        // a page with fewer entries than requested
        let (mut server, _mocks) = server_with_lengths(&length(1), &length(2));
        let _page = mock_eth_call(
            &mut server,
            CONTRACT,
            0x10,
            &entries_data(0, 2),
            &encode_entries(&[(1, true)]),
        );
        assert!(
            matches!(read(&server), Err(Error::Network { ref details }) if details.contains("unexpected reject list page size"))
        );

        // a finalized list longer than the latest one
        let (server, _mocks) = server_with_lengths(&length(3), &length(2));
        assert!(
            matches!(read(&server), Err(Error::Network { ref details }) if details.contains("shorter at the latest block"))
        );

        // an address with no code is not an empty list
        let (server, _mocks) = server_with_lengths("0x", "0x");
        assert!(
            matches!(read(&server), Err(Error::Network { ref details }) if details.contains("no contract at the reject list address"))
        );

        // a list longer than supported is refused before reading any page
        let (mut server, mocks) = server_with_lengths("0x", &length(MAX_REJECT_LIST_ENTRIES + 1));
        let page = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJsonString(format!(
                r#"{{"params":[{{"data":"{}"}}]}}"#,
                entries_data(0, REJECT_LIST_PAGE_SIZE)
            )))
            .expect(0)
            .create();
        let result = read(&server);
        assert!(
            matches!(result, Err(Error::Network { ref details }) if details.contains("reject list too long")),
            "{result:?}"
        );
        mocks.iter().for_each(|m| m.assert());
        page.assert();

        // a length that does not fit in a u64
        let overflow = format!("0x{:064x}", u64::MAX as u128 + 1);
        let (server, _mocks) = server_with_lengths("0x", &overflow);
        let result = read(&server);
        assert!(
            matches!(result, Err(Error::Network { ref details }) if details.contains("reject list length doesn't fit in a u64")),
            "{result:?}"
        );

        // a page call that reverts
        let (mut server, _mocks) = server_with_lengths(&length(1), &length(1));
        let _page = mock_rpc(
            &mut server,
            &format!(
                r#"{{"method":"eth_call","params":[{{"to":"{CONTRACT}","data":"{}"}},"0x10"]}}"#,
                entries_data(0, 1)
            ),
            r#""error":{"code":3,"message":"execution reverted"}"#,
        );
        let result = read(&server);
        assert!(
            matches!(result, Err(Error::Network { ref details }) if details.contains("eth_call error")),
            "{result:?}"
        );
    }

    #[test]
    fn post_retries() {
        let chain_id_mock = |server: &mut mockito::Server, status: usize, hits: usize| {
            server
                .mock("POST", "/")
                .match_body(mockito::Matcher::PartialJsonString(s!(
                    r#"{"method":"eth_chainId"}"#
                )))
                .with_status(status)
                .with_body(r#"{"jsonrpc":"2.0","id":1,"result":"0x7a69"}"#)
                .expect(hits)
                .create()
        };

        // a node temporarily unavailable is asked again
        for status in [502, 503, 504] {
            let mut server = mockito::Server::new();
            let unavailable = chain_id_mock(&mut server, status, RPC_RETRIES as usize);
            let available = chain_id_mock(&mut server, 200, 1);
            assert_eq!(
                block_on(EvmClient::new(&server.url()).chain_id()).unwrap(),
                31337
            );
            unavailable.assert();
            available.assert();
        }

        // up to RPC_RETRIES times, then its answer is handled as any other
        let mut server = mockito::Server::new();
        let unavailable = server
            .mock("POST", "/")
            .with_status(503)
            .with_body("<html>503 Service Temporarily Unavailable</html>")
            .expect(RPC_RETRIES as usize + 1)
            .create();
        assert!(matches!(
            block_on(EvmClient::new(&server.url()).chain_id()),
            Err(Error::Network { .. })
        ));
        unavailable.assert();

        // other errors are not retried
        let mut server = mockito::Server::new();
        let refused = chain_id_mock(&mut server, 500, 1);
        block_on(EvmClient::new(&server.url()).chain_id()).unwrap();
        refused.assert();

        // a timed out request is not sent again
        let mut server = mockito::Server::new();
        let slow = server
            .mock("POST", "/")
            .with_body_from_request(|_| {
                std::thread::sleep(CLIENT_TIMEOUT + Duration::from_secs(1));
                br#"{"jsonrpc":"2.0","id":1,"result":"0x7a69"}"#.to_vec()
            })
            .expect(1)
            .create();
        let start = std::time::Instant::now();
        let result = block_on(EvmClient::new(&server.url()).chain_id());
        let elapsed = start.elapsed();
        assert!(matches!(result, Err(Error::Network { .. })), "{result:?}");
        assert!(elapsed >= CLIENT_TIMEOUT, "{elapsed:?}");
        assert!(
            elapsed < CLIENT_TIMEOUT + Duration::from_secs(1),
            "{elapsed:?}"
        );
        slow.assert();

        // a request that cannot be sent is sent again, then reported
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // its error holds no part of the URL that can carry a key
        let url = format!(
            "http://USERKEY:PASSKEY@{}/v3/PATHKEY?key=QUERYKEY",
            listener.local_addr().unwrap()
        );
        drop(listener);
        let start = std::time::Instant::now();
        let result = block_on(EvmClient::new(&url).chain_id());
        assert!(
            matches!(result, Err(Error::Network { ref details })
                if URL_KEYS.iter().all(|k| !details.contains(k))),
            "{result:?}"
        );
        let pauses: u32 = (1..=RPC_RETRIES).sum();
        assert!(start.elapsed() >= RPC_RETRY_PAUSE * pauses);
    }

    /// The keys in the RPC URL of the tests that check it is not reported.
    const URL_KEYS: [&str; 4] = ["USERKEY", "PASSKEY", "PATHKEY", "QUERYKEY"];

    #[test]
    fn rpc_url_secret_not_reported() {
        let endpoint = |url: &str| EvmClient::new(url).endpoint();
        assert_eq!(
            endpoint("https://mainnet.example/v3/PATHKEY"),
            "https://mainnet.example"
        );
        assert_eq!(
            endpoint("https://USERKEY:PASSKEY@node.example:8545/v3/PATHKEY?key=QUERYKEY"),
            "https://node.example:8545"
        );
        assert_eq!(endpoint("not a URL PATHKEY"), "<invalid URL>");

        // the node answers eth_chainId with `body`
        let chain_id_with = |body: &str| {
            let mut server = mockito::Server::new();
            let mock = server
                .mock("POST", mockito::Matcher::Any)
                .match_body(mockito::Matcher::PartialJsonString(s!(
                    r#"{"method":"eth_chainId"}"#
                )))
                .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,{body}}}"#))
                .expect(1)
                .create();
            let url = format!(
                "http://USERKEY:PASSKEY@{}/v3/PATHKEY?key=QUERYKEY",
                server.host_with_port()
            );
            let result = block_on(EvmClient::new(&url).chain_id());
            mock.assert();
            result
        };
        // a node message that repeats part of the URL is hidden
        for k in URL_KEYS {
            let result =
                chain_id_with(&format!(r#""error":{{"code":-32000,"message":"bad {k}"}}"#));
            assert!(
                matches!(result, Err(Error::Network { ref details })
                    if details == "eth_chainId error -32000: <message hidden: it holds part of the RPC URL>"),
                "{result:?}"
            );
        }
        // another node message is kept
        let result = chain_id_with(r#""error":{"code":-32000,"message":"header not found"}"#);
        assert!(
            matches!(result, Err(Error::Network { ref details })
                if details == "eth_chainId error -32000: header not found"),
            "{result:?}"
        );
        // a result string is not reported
        for body in [r#""result":"PATHKEY""#, r#""result":"0xPATHKEY""#] {
            let result = chain_id_with(body);
            assert!(
                matches!(result, Err(Error::Network { ref details }) if !details.contains("PATHKEY")),
                "{result:?}"
            );
        }
        // an ABI result is not reported
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":"PATHKEY"}"#)
            .expect(1)
            .create();
        let url = format!(
            "http://USERKEY:PASSKEY@{}/v3/PATHKEY?key=QUERYKEY",
            server.host_with_port()
        );
        let result = block_on(EvmClient::new(&url).funds_in_block(
            &EvmAddress::default(),
            &LockId::from([1u8; 32]),
            7,
            None,
        ));
        mock.assert();
        assert!(
            matches!(result, Err(Error::Network { ref details }) if !details.contains("PATHKEY")),
            "{result:?}"
        );
    }

    #[test]
    fn check_mint_support() {
        // the finalized block is asked, then the state at it if there is one
        let check = |finalized: &str, call: &str, call_hits: usize| {
            let mut server = mockito::Server::new();
            let finalized = mock_rpc(
                &mut server,
                r#"{"method":"eth_getBlockByNumber","params":["finalized",false]}"#,
                finalized,
            );
            let call = server
                .mock("POST", "/")
                .match_body(mockito::Matcher::PartialJsonString(s!(
                    r#"{"method":"eth_call","params":[{"data":"0x"},"0x10"]}"#
                )))
                .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,{call}}}"#))
                .expect(call_hits)
                .create();
            let result = block_on(EvmClient::new(&server.url()).check_mint_support());
            finalized.assert();
            call.assert();
            result
        };
        let finalized = r#""result":{"number":"0x10"}"#;
        let no_code = r#""result":"0x""#;
        let result = check(
            r#""error":{"code":-32602,"message":"invalid block tag"}"#,
            no_code,
            0,
        );
        assert!(
            matches!(result, Err(Error::InvalidEvmRpcUrl { ref details }) if details.contains("cannot get the latest finalized block")),
            "{result:?}"
        );
        let result = check(
            finalized,
            r#""error":{"code":-32000,"message":"missing trie node"}"#,
            1,
        );
        assert!(
            matches!(result, Err(Error::InvalidEvmRpcUrl { ref details })
                if details.contains("cannot read the state") && details.ends_with("missing trie node")),
            "{result:?}"
        );
        let result = check(r#""result":null"#, no_code, 0);
        assert!(
            matches!(result, Err(Error::InvalidEvmRpcUrl { ref details })
                if details.contains("the node reports no finalized block")),
            "{result:?}"
        );
        check(finalized, no_code, 1).unwrap();
    }

    /// The `getFundsInBlock` call data for the lock with ID `lock_id` and `amount`.
    pub(crate) fn funds_in_call(lock_id: &LockId, amount: u64) -> String {
        format!(
            "{FUNDS_IN_BLOCK_SELECTOR}{}{amount:064x}",
            hex::encode(lock_id.to_byte_array())
        )
    }

    /// Mock an `eth_call` at `block` with the given call `data`, expected `hits` times.
    pub(crate) fn mock_eth_call_hits(
        server: &mut mockito::Server,
        block: &str,
        data: &str,
        result: &str,
        hits: usize,
    ) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJsonString(format!(
                r#"{{"method":"eth_call","params":[{{"data":"{data}"}},"{block}"]}}"#
            )))
            .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,"result":"{result}"}}"#))
            .expect(hits)
            .create()
    }

    #[test]
    fn funds_in_block() {
        let contract = EvmAddress::default();
        let lock_id = LockId::from([1u8; 32]);
        let funds_in_block = |result: &str| {
            let mut server = mockito::Server::new();
            let call =
                mock_eth_call_hits(&mut server, "0x10", &funds_in_call(&lock_id, 7), result, 1);
            let block = block_on(EvmClient::new(&server.url()).funds_in_block(
                &contract,
                &lock_id,
                7,
                Some(0x10),
            ));
            call.assert();
            block
        };

        // the record is the block plus one
        assert_eq!(
            funds_in_block(&format!("0x{:064x}", 0x12)).unwrap(),
            Some(0x11)
        );
        assert_eq!(funds_in_block(&format!("0x{:064x}", 1)).unwrap(), Some(0));
        // zero means there is no record
        assert_eq!(funds_in_block(&format!("0x{:064x}", 0)).unwrap(), None);
        // an address with no code has no records
        assert_eq!(funds_in_block("0x").unwrap(), None);
        // a revert means no record, another error is an error
        let call_error = |error: &str| {
            let mut server = mockito::Server::new();
            let call = server
                .mock("POST", "/")
                .match_body(mockito::Matcher::PartialJsonString(s!(
                    r#"{"method":"eth_call"}"#
                )))
                .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,"error":{error}}}"#))
                .create();
            let block = block_on(EvmClient::new(&server.url()).funds_in_block(
                &contract,
                &lock_id,
                7,
                Some(0x10),
            ));
            call.assert();
            block
        };
        assert_eq!(
            call_error(r#"{"code":3,"message":"execution reverted"}"#).unwrap(),
            None
        );
        assert_eq!(
            call_error(r#"{"code":-32000,"message":"execution reverted: paused"}"#).unwrap(),
            None
        );
        assert!(call_error(r#"{"code":-32000,"message":"missing trie node"}"#).is_err());
        // a result that is not a single word is refused
        assert!(funds_in_block(&format!("0x{:062x}", 1)).is_err());
        assert!(funds_in_block(&format!("0x{:064x}{:064x}", 1, 0)).is_err());
        // a block that does not fit in a u64 is refused
        assert!(funds_in_block(&format!("0x{}1{}", "0".repeat(47), "0".repeat(16))).is_err());
    }

    #[test]
    fn mint_lock_status() {
        let contract = EvmAddress::default();
        let lock_id = LockId::from([1u8; 32]);
        // the status of the lock, with the given record as of the finalized block 0x20
        let status = |record: u64, before_block: u64| {
            let mut server = mockito::Server::new();
            let call = mock_eth_call_hits(
                &mut server,
                "0x20",
                &funds_in_call(&lock_id, 7),
                &format!("0x{record:064x}"),
                1,
            );
            let status = block_on(EvmClient::new(&server.url()).mint_lock_status(
                &contract,
                &lock_id,
                7,
                before_block,
                0x20,
            ))
            .unwrap();
            call.assert();
            status
        };

        // a lock in block 0x11 confirms the mint only if that is before the block
        assert_eq!(status(0x12, 0x12), MintLockStatus::Confirmed);
        assert_eq!(status(0x12, 0x11), MintLockStatus::Expired);
        // with no lock as of block 0x20, a lock can only be in block 0x21 or later
        assert_eq!(status(0, 0x22), MintLockStatus::Pending);
        assert_eq!(status(0, 0x21), MintLockStatus::Expired);
        assert_eq!(status(0, 0x10), MintLockStatus::Expired);
    }

    #[test]
    fn circulating_supply() {
        let contract = EvmAddress::default();
        let supply_of = |result: &str| {
            let mut server = mockito::Server::new();
            let latest = mock_rpc(
                &mut server,
                r#"{"method":"eth_blockNumber"}"#,
                r#""result":"0x10""#,
            )
            .expect(0);
            let finalized = mock_finalized_block(&mut server, 0x20).expect(0);
            let call = mock_eth_call_hits(
                &mut server,
                "latest",
                CIRCULATING_SUPPLY_SELECTOR,
                result,
                1,
            );
            let supply = block_on(EvmClient::new(&server.url()).circulating_supply(&contract));
            latest.assert();
            finalized.assert();
            call.assert();
            supply
        };

        assert_eq!(supply_of(&format!("0x{:064x}", 0)).unwrap(), Some(0));
        assert_eq!(
            supply_of(&format!("0x{:064x}", u64::MAX)).unwrap(),
            Some(u64::MAX)
        );
        // an address with no code does not count the supply
        assert_eq!(supply_of("0x").unwrap(), None);
        // a result that is not a single word is refused
        assert!(supply_of(&format!("0x{:062x}", 1)).is_err());
        assert!(supply_of(&format!("0x{:064x}{:064x}", 1, 0)).is_err());
        // a supply that does not fit in a u64 is refused
        assert!(supply_of(&format!("0x{}1{}", "0".repeat(47), "0".repeat(16))).is_err());

        // a contract without the function reverts
        let mut server = mockito::Server::new();
        let latest = mock_rpc(
            &mut server,
            r#"{"method":"eth_blockNumber"}"#,
            r#""result":"0x10""#,
        )
        .expect(0);
        let call = mock_rpc(
            &mut server,
            r#"{"method":"eth_call"}"#,
            r#""error":{"code":3,"message":"execution reverted"}"#,
        );
        let supply = block_on(EvmClient::new(&server.url()).circulating_supply(&contract));
        latest.assert();
        call.assert();
        assert_eq!(supply.unwrap(), None);
    }

    #[test]
    fn mint_lock_recorded_reads_latest() {
        let contract = EvmAddress::default();
        let lock_id = LockId::from([1u8; 32]);
        let recorded = |before_block: u64| {
            let mut server = mockito::Server::new();
            let block_number = mock_rpc(
                &mut server,
                r#"{"method":"eth_blockNumber"}"#,
                r#""result":"0x10""#,
            )
            .expect(0);
            // the lock is in block 0x11
            let call = mock_eth_call_hits(
                &mut server,
                "latest",
                &funds_in_call(&lock_id, 7),
                &format!("0x{:064x}", 0x12),
                1,
            );
            let recorded = block_on(EvmClient::new(&server.url()).mint_lock_recorded(
                &contract,
                &lock_id,
                7,
                before_block,
            ))
            .unwrap();
            call.assert();
            block_number.assert();
            recorded
        };
        assert!(recorded(0x12));
        assert!(!recorded(0x11));
    }

    #[test]
    fn is_confirmed_reads_finalized_record() {
        let location = BridgeLocation::Evm(EvmContract {
            chain_id: 31337,
            address: EvmAddress::default(),
        });
        let opid = OpId::from([0u8; 32]);
        let witness_id = RgbTxid::from_byte_array([1u8; 32]);
        let claim_in = |witness_id: RgbTxid, amount: u64, before_block: u64| Claim::Lock {
            opid,
            witness_id,
            amount,
            before_block,
        };
        let claim = |amount: u64, before_block: u64| claim_in(witness_id, amount, before_block);
        let lock_id = LockId::with(opid, witness_id);
        let other_witness_id = RgbTxid::from_byte_array([2u8; 32]);
        let claims = [
            claim(7, 0x30),
            claim(8, 0x30),
            claim_in(other_witness_id, 7, 0x30),
            claim(7, 0x11),
            // after the expired lock: not fetched
            claim(9, 0x30),
        ];
        // the lock of 7 recorded in block 0x11, read as of the finalized block 0x20
        let mut server = mockito::Server::new();
        let chain_id = mock_rpc(
            &mut server,
            r#"{"method":"eth_chainId"}"#,
            r#""result":"0x7a69""#,
        );
        // read once for all the claims
        let finalized = mock_finalized_block(&mut server, 0x20);
        let record = mock_eth_call_hits(
            &mut server,
            "0x20",
            &funds_in_call(&lock_id, 7),
            &format!("0x{:064x}", 0x12),
            2,
        );
        let no_record = mock_eth_call_hits(
            &mut server,
            "0x20",
            &funds_in_call(&lock_id, 8),
            &format!("0x{:064x}", 0),
            1,
        );
        let other_tx_no_record = mock_eth_call_hits(
            &mut server,
            "0x20",
            &funds_in_call(&LockId::with(opid, other_witness_id), 7),
            &format!("0x{:064x}", 0),
            1,
        );
        let client = EvmClient::new(&server.url());
        let resolver = block_on(MintClaimResolver::fetch(&client, &location, &claims)).unwrap();
        assert!(resolver.is_confirmed(&location, &claims[0]).unwrap());
        // the record is keyed by the amount too
        assert!(!resolver.is_confirmed(&location, &claims[1]).unwrap());
        // and by the witness TX
        assert!(!resolver.is_confirmed(&location, &claims[2]).unwrap());
        // the lock must be in a block before the one the claim commits to
        assert!(!resolver.is_confirmed(&location, &claims[3]).unwrap());
        assert!(resolver.is_expired(&opid));
        chain_id.assert();
        finalized.assert();
        record.assert();
        no_record.assert();
        other_tx_no_record.assert();
        // a claim not fetched is an issue
        assert!(matches!(
            resolver.is_confirmed(&location, &claims[4]),
            Err(ClaimResolverError::ResolverIssue(_))
        ));

        // a node on another chain reads no record
        let mut server = mockito::Server::new();
        let _chain_id = mock_rpc(
            &mut server,
            r#"{"method":"eth_chainId"}"#,
            r#""result":"0x1""#,
        );
        let no_call = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJsonString(s!(
                r#"{"method":"eth_call"}"#
            )))
            .expect(0)
            .create();
        let client = EvmClient::new(&server.url());
        let resolver = block_on(MintClaimResolver::fetch(&client, &location, &claims)).unwrap();
        assert!(matches!(
            CheckedClaimResolver::with(&resolver, location),
            Err(ClaimResolverError::WrongChainId {
                expected: 31337,
                actual: 1
            })
        ));
        no_call.assert();
    }
}
