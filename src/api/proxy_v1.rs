//! Client for the RGB proxy protocol's JSON-RPC API.
//!
//! The protocol (v1.0) is specified in the `README.md` of
//! [rgb-http-json-rpc](https://github.com/RGB-Tools/rgb-http-json-rpc).
//!
//! All timestamps are Unix timestamps in seconds, UTC.

use super::*;

const JSON: &str = "application/json";
#[cfg(not(all(test, not(target_arch = "wasm32"))))]
const READ_WRITE_TIMEOUT: u64 = 120;
// Native tests use a short limit.
#[cfg(all(test, not(target_arch = "wasm32")))]
const READ_WRITE_TIMEOUT: u64 = 3;
// reqwest on wasm does not mark a timeout during the body read as a timeout. The body read
// fails with the abort reason, or with an AbortError in Firefox.
const WASM_TIMED_OUT: [&str; 2] = ["reqwest::errors::TimedOut", "AbortError"];

// the proxy does not know the invoice, so it holds no transfer to it
pub(crate) const INVOICE_UNKNOWN_CODES: &[i64] = &[-101];
// the transfer is deleted or its consignment is not available
pub(crate) const CONSIGNMENT_GONE_CODES: &[i64] = &[-113, -400, -402, -403];

pub struct ProxyClient {
    client: RestClient,
    base_url: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct JsonRpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
    // -100 (cannot change), -200 (invalid) and -300 (missing) errors list the offending fields
    // under data.fields
    #[serde(default)]
    pub(crate) data: Option<serde_json::Value>,
}

impl JsonRpcError {
    /// Whether the error reports `field` among its offending ones (`data.fields`).
    fn has_field(&self, field: &str) -> bool {
        self.data
            .as_ref()
            .and_then(|d| d.get("fields"))
            .and_then(|f| f.as_array())
            .is_some_and(|fields| fields.iter().any(|f| f.as_str() == Some(field)))
    }

    /// Whether `data.fields` reports exactly `field` as the sole offending one.
    fn only_field(&self, field: &str) -> bool {
        self.data
            .as_ref()
            .and_then(|d| d.get("fields"))
            .and_then(|f| f.as_array())
            .is_some_and(|fields| fields.len() == 1 && fields[0].as_str() == Some(field))
    }

    /// The error message, followed by the offending fields (`data.fields`) when reported.
    pub(crate) fn details(&self) -> String {
        let fields: Vec<&str> = self
            .data
            .as_ref()
            .and_then(|d| d.get("fields"))
            .and_then(|f| f.as_array())
            .map(|fields| fields.iter().filter_map(|f| f.as_str()).collect())
            .unwrap_or_default();
        if fields.is_empty() {
            self.message.clone()
        } else {
            format!("{}: {}", self.message, fields.join(", "))
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct JsonRpcRequest<P> {
    method: String,
    jsonrpc: String,
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<P>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct JsonRpcResponse<R> {
    jsonrpc: String,
    id: Option<String>,
    pub(crate) result: Option<R>,
    pub(crate) error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct NullRequest;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ServerInfoResponse {
    pub(crate) protocol_version: String,
    pub(crate) version: String,
    pub(crate) uptime: i64,
    // optional so the protocol-version check still works against older/non-compliant proxies whose
    // server.info response lacks v1.0 fields
    #[serde(default)]
    pub(crate) current_time: Option<String>,
    #[serde(default)]
    pub(crate) max_expiry_secs: Option<String>,
    #[serde(default)]
    pub(crate) max_quota: Option<String>,
    #[serde(default)]
    pub(crate) max_pow_difficulty: Option<String>,
    #[serde(default)]
    pub(crate) retention_grace_secs: Option<String>,
    #[serde(default)]
    pub(crate) max_media: Option<String>,
}

/// Status of an invoice on a recipient proxy, as reported by `invoice.check`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InvoiceStatus {
    /// the invoice is not known to the proxy (not reserved, or its data has been deleted)
    Unknown,
    /// the invoice is reserved and can still accept transfers
    Available,
    /// the invoice is reserved and its quota is full
    Full,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct InvoiceCheckResponse {
    pub(crate) status: InvoiceStatus,
    pub(crate) pow_difficulty: String,
}

/// State of a transfer on a recipient proxy, as reported by `transfer.list`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProxyTransferState {
    /// the transfer data (consignment and media) is available
    Pending,
    /// the transfer data has been deleted via `transfer.retrieved`
    Retrieved,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetConsignmentResponse {
    pub(crate) consignment: String,
    pub(crate) sender_transport_endpoint: String,
    pub(crate) sender_pk: String,
    pub(crate) consignment_hash: String,
    pub(crate) batch: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PostAckResponse {
    pub(crate) result: bool,
    pub(crate) sender_pk: Option<String>,
    pub(crate) signed_tx: Option<String>,
    pub(crate) signed_tx_hash: Option<String>,
    // the operation expiration, which together with the sender proxy retention grace sets the
    // broadcast deadline; optional so responses from non-compliant proxies are still accepted
    #[serde(default)]
    pub(crate) expires_at: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct GetAckResponse {
    // transfers that have not been responded to yet (pending) are absent from both maps
    pub(crate) acks: HashMap<String, bool>,
    // A missing or null map or entry still deserializes.
    #[serde(default)]
    pub(crate) signatures: Option<HashMap<String, Option<String>>>,
}

/// Per-transfer data registered with `ack.prepare`, whose signed TX travels in the uploaded file.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct AckTransferData {
    pub(crate) recipient_pk: String,
    pub(crate) consignment_hash: String,
    pub(crate) signed_tx: String,
}

/// Data of a transfer posted with `consignment.post`, besides the consignment file.
#[derive(Debug, Clone, Serialize)]
pub struct PostConsignmentData {
    pub(crate) invoice_id: String,
    pub(crate) transfer_id: String,
    pub(crate) sender_transport_endpoint: String,
    pub(crate) sender_pk: String,
    pub(crate) consignment_hash: String,
    pub(crate) batch: bool,
    /// signature of `transfer_id ‖ consignment_hash ‖ blob_hash ‖ "consignment"` with the sender
    /// key
    pub(crate) signature: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct TransferIDParam {
    transfer_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct InvoiceIDsParam {
    invoice_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct MediaGetParams {
    transfer_id: String,
    media_id: String,
}

/// Message authenticating an `invoice.prepare` call on a proxy with proxy-level authentication
/// enabled: `invoice_id ‖ expires_at ‖ recipient_pk ‖ quota`.
pub(crate) fn prepare_invoice_auth_message(
    invoice_id: &str,
    expires_at: &str,
    recipient_pk: &str,
    quota: u32,
) -> String {
    format!("{invoice_id}{expires_at}{recipient_pk}{quota}")
}

/// Message authenticating an `ack.prepare` call on a proxy with proxy-level authentication
/// enabled: `sender_pk ‖ expires_at ‖ signed_tx_hash` followed, for each transfer sorted
/// lexicographically by transfer ID, by `transfer_id ‖ recipient_pk ‖ consignment_hash`.
pub(crate) fn prepare_ack_auth_message(
    sender_pk: &str,
    expires_at: &str,
    signed_tx_hash: &str,
    transfer_data: &HashMap<String, AckTransferData>,
) -> String {
    let mut message = format!("{sender_pk}{expires_at}{signed_tx_hash}");
    let mut transfer_ids: Vec<&String> = transfer_data.keys().collect();
    transfer_ids.sort();
    for transfer_id in transfer_ids {
        let data = &transfer_data[transfer_id];
        message.push_str(transfer_id);
        message.push_str(&data.recipient_pk);
        message.push_str(&data.consignment_hash);
    }
    message
}

/// Message signed by the sender to post a consignment:
/// `transfer_id ‖ consignment_hash ‖ blob_hash ‖ "consignment"`, the literal keeping it distinct
/// from the `media.post` one.
pub(crate) fn post_consignment_message(
    transfer_id: &str,
    consignment_hash: &str,
    blob_hash: &str,
) -> String {
    format!("{transfer_id}{consignment_hash}{blob_hash}consignment")
}

/// Message signed by the sender to post a media: `transfer_id ‖ media_id ‖ blob_hash ‖ "media"`,
/// the literal keeping it distinct from the `consignment.post` one.
pub(crate) fn post_media_message(transfer_id: &str, media_id: &str, blob_hash: &str) -> String {
    format!("{transfer_id}{media_id}{blob_hash}media")
}

/// Message signed by the recipient to list the transfers of an invoice: `invoice_id ‖ timestamp`.
pub(crate) fn list_transfers_message(invoice_id: &str, timestamp: &str) -> String {
    format!("{invoice_id}{timestamp}")
}

/// Message signed by the sender to get the ACKs of an operation: `sorted transfer_ids ‖ timestamp`.
pub(crate) fn get_ack_message(transfer_ids: &[String], timestamp: &str) -> String {
    let mut sorted_ids = transfer_ids.to_vec();
    sorted_ids.sort();
    format!("{}{timestamp}", sorted_ids.concat())
}

/// Message signed by the recipient to mark a transfer as retrieved: `transfer_id ‖ "retrieved"`.
pub(crate) fn transfer_retrieved_message(transfer_id: &str) -> String {
    format!("{transfer_id}retrieved")
}

/// Message the recipient signs to delete a transfer: `transfer_id ‖ "delete"`.
pub(crate) fn delete_transfer_message(transfer_id: &str) -> String {
    format!("{transfer_id}delete")
}

#[derive(Debug, Deserialize, Serialize)]
struct PrepareInvoiceParams {
    invoice_id: String,
    expires_at: String,
    recipient_pk: String,
    quota: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

#[derive(Debug, Serialize)]
struct PostConsignmentParams {
    #[serde(flatten)]
    data: PostConsignmentData,
    file_size: String,
    pow_timestamp: String,
    pow_nonce: String,
}

#[derive(Debug, Serialize)]
struct PostMediaParams {
    transfer_id: String,
    media_id: String,
    file_size: String,
    signature: String,
}

#[derive(Debug, Serialize)]
struct ListTransfersParams {
    invoice_id: String,
    signature: String,
    timestamp: String,
}

#[derive(Debug, Serialize)]
struct TransferIDSignatureParams {
    transfer_id: String,
    signature: String,
}

#[derive(Debug, Serialize)]
struct AckTransferParams<'a> {
    recipient_pk: &'a str,
    consignment_hash: &'a str,
}

#[derive(Debug, Serialize)]
struct PrepareAckParams<'a> {
    transfer_data: HashMap<&'a str, AckTransferParams<'a>>,
    expires_at: String,
    signed_tx_hash: String,
    sender_pk: String,
    file_size: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

#[derive(Debug, Serialize)]
struct PostAckParams {
    transfer_id: String,
    ack: bool,
    signature: String,
}

#[derive(Debug, Serialize)]
struct GetAckParams {
    transfer_ids: Vec<String>,
    signature: String,
    timestamp: String,
}

#[derive(Debug, Serialize)]
struct CleanAckParams {
    transfer_ids: Vec<String>,
    signature: String,
}

/// The proof of work difficulty required by a proxy refusing a `consignment.post` call with an
/// "invalid proof of work" error, if that is the error.
pub(crate) fn pow_difficulty_required(err: &JsonRpcError) -> Option<u32> {
    if err.code != -114 {
        return None;
    }
    err.data
        .as_ref()
        .and_then(|d| d.get("pow_difficulty"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse().ok())
}

/// Map a proxy JSON-RPC error to a typed [`Error`].
pub(crate) fn map_proxy_error(err: JsonRpcError) -> Error {
    match err.code {
        // ack.clean nulls only signed_tx (rest of the operation is untouched); a later
        // ack.prepare re-supplying it is a legitimate recovery, not a conflict
        -100 if err.only_field("signed_tx") => Error::SignedTxCleared,
        -100 => Error::ProxyCannotChange {
            details: err.details(),
        },
        -101 => Error::InvoiceNotReserved,
        -102 => Error::TransferIDInUse,
        -104 => Error::OperationNotFound,
        -105 => Error::OperationExpired,
        // all the recipients have ACKed an operation, so its TX was released and can no longer be
        // revoked
        -107 => Error::ProxyTxAlreadyReleased,
        -111 => Error::InvoiceExpired,
        -112 => Error::InvoiceQuotaExceeded,
        -113 => Error::TransferIDDeleted,
        // the proxy refuses calls starting a new transfer
        -115 => Error::ProxyDraining,
        // the transfer already has the max number of media the proxy accepts
        -116 => Error::ProxyTooManyMedia,
        // the consignment is not (or no longer, after transfer.retrieved) available
        -400 | -402 | -403 => Error::NoConsignment,
        -401 => Error::NoMedia,
        -501 => Error::InvalidProxyAuthSignature,
        -502 => Error::InvalidEndpointAuthSignature,
        -503 => Error::InvalidContentSignature,
        // an expiration in the past or beyond the proxy's max_expiry_secs
        -200 if err.has_field("expires_at") => Error::ExpirationInvalid,
        // other -200 (invalid), -300 (missing), -301 (missing file) and anything else
        _ => Error::Proxy {
            details: err.details(),
        },
    }
}

/// Why a proxy call got no JSON-RPC answer.
enum CallFailure {
    Unreachable(String),
    Timeout(String),
    HttpStatus(u16),
    InvalidResponse(String),
}

impl CallFailure {
    fn from_request(e: reqwest::Error) -> Self {
        let wasm_timeout = std::iter::successors(std::error::Error::source(&e), |s| s.source())
            .any(|s| WASM_TIMED_OUT.iter().any(|t| s.to_string().contains(t)));
        if e.is_timeout() || wasm_timeout {
            Self::Timeout(e.to_string())
        } else {
            Self::Unreachable(e.to_string())
        }
    }

    fn into_error(self) -> Error {
        let details = match self {
            Self::Unreachable(d) | Self::Timeout(d) | Self::InvalidResponse(d) => d,
            Self::HttpStatus(s) => format!("HTTP status {s}"),
        };
        Error::Proxy { details }
    }

    fn into_lookup_error(self, endpoint: &str) -> Error {
        let endpoint = endpoint.to_string();
        match self {
            Self::Unreachable(details) => Error::ProxyUnreachable { endpoint, details },
            Self::Timeout(details) => Error::ProxyTimeout { endpoint, details },
            Self::HttpStatus(status) => Error::ProxyHttpError { endpoint, status },
            Self::InvalidResponse(details) => Error::ProxyInvalidResponse { endpoint, details },
        }
    }
}

/// Send a request and read its JSON-RPC answer.
async fn answer<R: serde::de::DeserializeOwned>(
    request: RequestBuilder,
) -> Result<JsonRpcResponse<R>, CallFailure> {
    let resp = request.send().await.map_err(CallFailure::from_request)?;
    read_answer(resp).await
}

async fn read_answer<R: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<JsonRpcResponse<R>, CallFailure> {
    let status = resp.status();
    let bytes = resp.bytes().await.map_err(CallFailure::from_request)?;
    serde_json::from_slice(&bytes).map_err(|e| {
        if status.is_success() {
            CallFailure::InvalidResponse(format!("error decoding response body: {e}"))
        } else {
            CallFailure::HttpStatus(status.as_u16())
        }
    })
}

/// Read the answer of a receive lookup. An error code in `empty_codes` means nothing is there.
pub(crate) fn lookup_answer<R>(
    endpoint: &str,
    res: JsonRpcResponse<R>,
    empty_codes: &[i64],
) -> Result<Option<R>, Error> {
    let endpoint = endpoint.to_string();
    match (res.error, res.result) {
        (Some(err), _) if empty_codes.contains(&err.code) => Ok(None),
        (Some(err), _) => match i32::try_from(err.code) {
            Ok(code) => Err(Error::ProxyJsonRpcError {
                endpoint,
                json_rpc_code: code,
                details: err.details(),
            }),
            Err(_) => Err(Error::ProxyInvalidResponse {
                endpoint,
                details: format!("JSON-RPC error code {} is out of range", err.code),
            }),
        },
        (None, Some(r)) => Ok(Some(r)),
        (None, None) => Err(Error::ProxyInvalidResponse {
            endpoint,
            details: s!("no result and no error"),
        }),
    }
}

impl ProxyClient {
    pub(crate) fn new(base_url: &str) -> Result<Self, Error> {
        let client = RestClient::builder().build()?;
        Ok(Self {
            client,
            base_url: base_url.to_string(),
        })
    }

    fn json_request<P: Serialize>(&self, method: &str, params: Option<P>) -> RequestBuilder {
        let body = JsonRpcRequest {
            method: method.to_string(),
            jsonrpc: s!("2.0"),
            id: None,
            params,
        };
        self.client
            .post(&self.base_url)
            .header(CONTENT_TYPE, JSON)
            .timeout(Duration::from_secs(READ_WRITE_TIMEOUT))
            .json(&body)
    }

    async fn call<P: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Option<P>,
    ) -> Result<JsonRpcResponse<R>, Error> {
        crate::abort::race(async {
            answer(self.json_request(method, params))
                .await
                .map_err(CallFailure::into_error)
        })
        .await
    }

    async fn write_call<P: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Option<P>,
    ) -> Result<JsonRpcResponse<R>, Error> {
        crate::abort::write(self.call(method, params)).await
    }

    async fn lookup_call<P: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Option<P>,
    ) -> Result<JsonRpcResponse<R>, Error> {
        crate::abort::race(async {
            answer(self.json_request(method, params))
                .await
                .map_err(|f| f.into_lookup_error(&self.base_url))
        })
        .await
    }

    async fn call_multipart<R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params_json: String,
        file: multipart::Part,
    ) -> Result<JsonRpcResponse<R>, Error> {
        self.call_multipart_tracked(method, params_json, file, &mut false)
            .await
    }

    /// Like [`call_multipart`](Self::call_multipart). Sets `maybe_received` unless the connection
    /// fails. The proxy answer does not matter: a malicious proxy can make it up.
    ///
    /// It can also be set when the proxy was not reached, which is safe: a browser fetch error does
    /// not tell a refused connection apart.
    async fn call_multipart_tracked<R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params_json: String,
        file: multipart::Part,
        maybe_received: &mut bool,
    ) -> Result<JsonRpcResponse<R>, Error> {
        let form = multipart::Form::new()
            .text("method", method.to_string())
            .text("jsonrpc", "2.0")
            .text("id", "null")
            .text("params", params_json)
            .part("file", file);
        let req = self
            .client
            .post(&self.base_url)
            .timeout(Duration::from_secs(READ_WRITE_TIMEOUT))
            .multipart(form);
        crate::abort::write(async {
            #[cfg(not(target_arch = "wasm32"))]
            let received_before = *maybe_received;
            // set before the send: a cut write can drop the call after the proxy gets the request
            *maybe_received = true;
            let resp = req.send().await.map_err(|e| {
                // only a failed connection proves the proxy got nothing; a browser fetch error
                // does not show it
                #[cfg(not(target_arch = "wasm32"))]
                if e.is_connect() {
                    *maybe_received = received_before;
                }
                CallFailure::from_request(e).into_error()
            })?;
            read_answer(resp).await.map_err(CallFailure::into_error)
        })
        .await
    }

    pub(crate) async fn get_info(&self) -> Result<JsonRpcResponse<ServerInfoResponse>, Error> {
        self.call("server.info", None::<NullRequest>).await
    }

    pub(crate) async fn check_invoices(
        &self,
        invoice_ids: &[String],
    ) -> Result<JsonRpcResponse<HashMap<String, InvoiceCheckResponse>>, Error> {
        self.call(
            "invoice.check",
            Some(InvoiceIDsParam {
                invoice_ids: invoice_ids.to_vec(),
            }),
        )
        .await
    }

    pub(crate) async fn prepare_invoice(
        &self,
        invoice_id: &str,
        expiration: &str,
        recipient_pk: &str,
        quota: u32,
        signature: Option<String>,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        self.write_call(
            "invoice.prepare",
            Some(PrepareInvoiceParams {
                invoice_id: invoice_id.to_string(),
                expires_at: expiration.to_string(),
                recipient_pk: recipient_pk.to_string(),
                quota: quota.to_string(),
                signature,
            }),
        )
        .await
    }

    pub(crate) async fn get_consignment(
        &self,
        transfer_id: &str,
    ) -> Result<JsonRpcResponse<GetConsignmentResponse>, Error> {
        self.lookup_call(
            "consignment.get",
            Some(TransferIDParam {
                transfer_id: transfer_id.to_string(),
            }),
        )
        .await
    }

    /// Post a consignment. Sets `maybe_received` if the proxy may have it, even if the call fails.
    pub(crate) async fn post_consignment(
        &self,
        data: &PostConsignmentData,
        consignment: &[u8],
        pow_timestamp: &str,
        pow_nonce: &str,
        maybe_received: &mut bool,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        let file_size = consignment.len();
        let params = serde_json::to_string(&PostConsignmentParams {
            data: data.clone(),
            file_size: file_size.to_string(),
            pow_timestamp: pow_timestamp.to_string(),
            pow_nonce: pow_nonce.to_string(),
        })
        .expect("serializable");
        self.call_multipart_tracked(
            "consignment.post",
            params,
            multipart::Part::bytes(consignment.to_vec()).file_name("consignment"),
            maybe_received,
        )
        .await
    }

    pub(crate) async fn get_media(
        &self,
        transfer_id: &str,
        media_id: &str,
    ) -> Result<JsonRpcResponse<String>, Error> {
        self.call(
            "media.get",
            Some(MediaGetParams {
                transfer_id: transfer_id.to_string(),
                media_id: media_id.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn post_media(
        &self,
        transfer_id: &str,
        media_id: &str,
        media: &[u8],
        signature: &str,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        let file_size = media.len();
        let params = serde_json::to_string(&PostMediaParams {
            transfer_id: transfer_id.to_string(),
            media_id: media_id.to_string(),
            file_size: file_size.to_string(),
            signature: signature.to_string(),
        })
        .expect("serializable");
        self.call_multipart(
            "media.post",
            params,
            multipart::Part::bytes(media.to_vec()).file_name("media"),
        )
        .await
    }

    pub(crate) async fn list_transfers(
        &self,
        invoice_id: &str,
        signature: &str,
        timestamp: &str,
    ) -> Result<JsonRpcResponse<HashMap<String, ProxyTransferState>>, Error> {
        self.lookup_call(
            "transfer.list",
            Some(ListTransfersParams {
                invoice_id: invoice_id.to_string(),
                signature: signature.to_string(),
                timestamp: timestamp.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn transfer_retrieved(
        &self,
        transfer_id: &str,
        signature: &str,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        self.write_call(
            "transfer.retrieved",
            Some(TransferIDSignatureParams {
                transfer_id: transfer_id.to_string(),
                signature: signature.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn delete_transfer(
        &self,
        transfer_id: &str,
        signature: &str,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        self.write_call(
            "transfer.delete",
            Some(TransferIDSignatureParams {
                transfer_id: transfer_id.to_string(),
                signature: signature.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn prepare_ack(
        &self,
        transfer_data: HashMap<String, AckTransferData>,
        expiration: &str,
        signed_tx_hash: &str,
        sender_pk: &str,
        signature: Option<String>,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        // the signed TXs are uploaded as a file mapping each transfer ID to its signed TX
        let signed_txs: HashMap<&str, &str> = transfer_data
            .iter()
            .map(|(tid, data)| (tid.as_str(), data.signed_tx.as_str()))
            .collect();
        let file = serde_json::to_vec(&signed_txs).expect("serializable");
        let params = serde_json::to_string(&PrepareAckParams {
            transfer_data: transfer_data
                .iter()
                .map(|(tid, data)| {
                    (
                        tid.as_str(),
                        AckTransferParams {
                            recipient_pk: &data.recipient_pk,
                            consignment_hash: &data.consignment_hash,
                        },
                    )
                })
                .collect(),
            expires_at: expiration.to_string(),
            signed_tx_hash: signed_tx_hash.to_string(),
            sender_pk: sender_pk.to_string(),
            file_size: file.len().to_string(),
            signature,
        })
        .expect("serializable");
        let file = multipart::Part::bytes(file)
            .file_name("signed_txs.json")
            .mime_str(JSON)
            .expect("valid mime");
        self.call_multipart("ack.prepare", params, file).await
    }

    pub(crate) async fn post_ack(
        &self,
        transfer_id: &str,
        ack: bool,
        signature: &str,
    ) -> Result<JsonRpcResponse<PostAckResponse>, Error> {
        self.write_call(
            "ack.post",
            Some(PostAckParams {
                transfer_id: transfer_id.to_string(),
                ack,
                signature: signature.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn get_ack(
        &self,
        transfer_ids: &[String],
        signature: &str,
        timestamp: &str,
    ) -> Result<JsonRpcResponse<GetAckResponse>, Error> {
        self.call(
            "ack.get",
            Some(GetAckParams {
                transfer_ids: transfer_ids.to_vec(),
                signature: signature.to_string(),
                timestamp: timestamp.to_string(),
            }),
        )
        .await
    }

    pub(crate) async fn clean_ack(
        &self,
        transfer_ids: &[String],
        signature: &str,
    ) -> Result<JsonRpcResponse<bool>, Error> {
        self.write_call(
            "ack.clean",
            Some(CleanAckParams {
                transfer_ids: transfer_ids.to_vec(),
                signature: signature.to_string(),
            }),
        )
        .await
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn get_ack_response_missing_signatures() {
        let parse = |signatures: &str| -> GetAckResponse {
            serde_json::from_str(&format!(r#"{{"acks":{{"tid":true}}{signatures}}}"#)).unwrap()
        };

        // signature provided
        let res = parse(r#","signatures":{"tid":"00"}"#);
        assert_eq!(res.acks.get("tid"), Some(&true));
        assert_eq!(res.signatures.unwrap().get("tid"), Some(&Some(s!("00"))));

        // entry missing from the map
        let res = parse(r#","signatures":{}"#);
        assert!(res.signatures.unwrap().is_empty());

        // null entry
        let res = parse(r#","signatures":{"tid":null}"#);
        assert_eq!(res.signatures.unwrap().get("tid"), Some(&None));

        // null map
        let res = parse(r#","signatures":null"#);
        assert!(res.signatures.is_none());

        // key absent
        let res = parse("");
        assert!(res.signatures.is_none());
    }

    fn assert_proxy_errors<T, F, Fut>(f: F)
    where
        T: std::fmt::Debug,
        F: Fn(ProxyClient) -> Fut,
        Fut: std::future::Future<Output = Result<T, Error>>,
    {
        // network error
        let client = ProxyClient::new("http://127.0.0.1:1").unwrap();
        assert!(matches!(
            block_on(f(client)).unwrap_err(),
            Error::Proxy { .. }
        ));

        // malformed JSON response
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/")
            .with_status(409)
            .with_header("content-type", JSON)
            .with_body("not valid json")
            .create();
        let client = ProxyClient::new(&server.url()).unwrap();
        assert!(matches!(
            block_on(f(client)).unwrap_err(),
            Error::Proxy { .. }
        ));
        mock.assert();

        // unexpected JSON
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/")
            .with_status(409)
            .with_header("content-type", JSON)
            .with_body(r#"{"unexpected": "json"}"#)
            .create();
        let client = ProxyClient::new(&server.url()).unwrap();
        assert!(matches!(
            block_on(f(client)).unwrap_err(),
            Error::Proxy { .. }
        ));
        mock.assert();
    }

    fn assert_lookup_errors<T, F, Fut>(f: F)
    where
        T: std::fmt::Debug,
        F: Fn(ProxyClient) -> Fut,
        Fut: std::future::Future<Output = Result<JsonRpcResponse<T>, Error>>,
    {
        let call = |url: &str| block_on(f(ProxyClient::new(url).unwrap()));

        // network error
        let url = "http://127.0.0.1:1";
        assert!(matches!(
            call(url).unwrap_err(),
            Error::ProxyUnreachable { endpoint, .. } if endpoint == url
        ));

        // connection accepted by the kernel, no answer
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        assert!(matches!(
            call(&url).unwrap_err(),
            Error::ProxyTimeout { endpoint, .. } if endpoint == url
        ));

        // headers sent, body stalls
        let stall = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", stall.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = stall.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{";
            stream.write_all(head.as_bytes()).unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_secs(10));
        });
        assert!(matches!(
            call(&url).unwrap_err(),
            Error::ProxyTimeout { .. }
        ));

        let mut server = mockito::Server::new();
        let mut answer = |status: usize, body: &str| {
            let mock = server
                .mock("POST", "/")
                .with_status(status)
                .with_header("content-type", JSON)
                .with_body(body)
                .create();
            let res = call(&server.url());
            mock.assert();
            mock.remove();
            res
        };

        // HTTP error without a JSON-RPC answer
        assert!(matches!(
            answer(503, "unavailable").unwrap_err(),
            Error::ProxyHttpError { status: 503, .. }
        ));

        // malformed and unexpected JSON
        assert!(matches!(
            answer(200, "not valid json").unwrap_err(),
            Error::ProxyInvalidResponse { .. }
        ));
        assert!(matches!(
            answer(200, r#"{"unexpected": "json"}"#).unwrap_err(),
            Error::ProxyInvalidResponse { .. }
        ));

        // a JSON-RPC answer is read whatever the HTTP status
        let res = answer(
            500,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-400,"message":"x"}}"#,
        )
        .unwrap();
        assert_eq!(res.error.unwrap().code, -400);
    }

    #[test]
    fn lookup_answer_reads_errors() {
        let res = |code: Option<i64>, result: Option<bool>| JsonRpcResponse {
            jsonrpc: s!("2.0"),
            id: None,
            result,
            error: code.map(|code| JsonRpcError {
                code,
                message: s!("msg"),
                data: None,
            }),
        };
        let read = |r| lookup_answer("url", r, &[-400]);
        assert!(matches!(read(res(Some(-400), None)), Ok(None)));
        assert!(matches!(
            read(res(Some(-32603), None)),
            Err(Error::ProxyJsonRpcError {
                json_rpc_code: -32603,
                ..
            })
        ));
        assert!(matches!(
            read(res(Some(i64::from(i32::MAX) + 1), None)),
            Err(Error::ProxyInvalidResponse { .. })
        ));
        assert!(matches!(read(res(None, Some(true))), Ok(Some(true))));
        assert!(matches!(
            read(res(None, None)),
            Err(Error::ProxyInvalidResponse { .. })
        ));
    }

    #[test]
    fn map_proxy_error_expiration() {
        let map = |code: i64, data: Option<serde_json::Value>| {
            map_proxy_error(JsonRpcError {
                code,
                message: s!("msg"),
                data,
            })
        };

        // invalid expires_at, alone or among other invalid fields
        let err = map(-200, Some(serde_json::json!({"fields": ["expires_at"]})));
        assert!(matches!(err, Error::ExpirationInvalid));
        let fields = serde_json::json!({"fields": ["invoice_id", "expires_at"]});
        let err = map(-200, Some(fields));
        assert!(matches!(err, Error::ExpirationInvalid));

        // other invalid fields, no data, unexpected data
        let err = map(-200, Some(serde_json::json!({"fields": ["signature"]})));
        assert!(matches!(err, Error::Proxy { .. }));
        let err = map(-200, None);
        assert!(matches!(err, Error::Proxy { .. }));
        let err = map(-200, Some(serde_json::json!("expires_at")));
        assert!(matches!(err, Error::Proxy { .. }));

        // a missing expires_at is not an invalid expiration
        let err = map(-300, Some(serde_json::json!({"fields": ["expires_at"]})));
        assert!(matches!(err, Error::Proxy { .. }));
    }

    #[test]
    fn map_proxy_error_endpoint_auth_signature() {
        let err = map_proxy_error(JsonRpcError {
            code: -502,
            message: s!("Invalid endpoint auth signature"),
            data: None,
        });
        assert!(matches!(err, Error::InvalidEndpointAuthSignature));
    }

    #[test]
    fn map_proxy_error_signed_tx_cleared() {
        let map = |data: Option<serde_json::Value>| {
            map_proxy_error(JsonRpcError {
                code: -100,
                message: s!("Cannot change"),
                data,
            })
        };

        // signed_tx is the sole reported change: a benign post-ack.clean recovery
        let err = map(Some(serde_json::json!({"fields": ["signed_tx"]})));
        assert!(matches!(err, Error::SignedTxCleared));

        // any other field, alone or together with signed_tx, is a genuine conflict
        let err = map(Some(serde_json::json!({"fields": ["sender_pk"]})));
        assert!(matches!(err, Error::ProxyCannotChange { .. }));
        let err = map(Some(
            serde_json::json!({"fields": ["signed_tx", "sender_pk"]}),
        ));
        assert!(matches!(err, Error::ProxyCannotChange { .. }));

        // no or unexpected data also falls back to the generic error
        let err = map(None);
        assert!(matches!(err, Error::ProxyCannotChange { .. }));
        let err = map(Some(serde_json::json!("signed_tx")));
        assert!(matches!(err, Error::ProxyCannotChange { .. }));
    }

    #[test]
    fn get_info_error() {
        assert_proxy_errors(|c| async move { c.get_info().await });
    }

    #[test]
    fn check_invoices_error() {
        assert_proxy_errors(|c| async move { c.check_invoices(&[s!("123")]).await });
    }

    #[test]
    fn prepare_invoice_error() {
        assert_proxy_errors(
            |c| async move { c.prepare_invoice("123", "999", "pk", 1, None).await },
        );
    }

    #[test]
    fn list_transfers_error() {
        assert_lookup_errors(|c| async move { c.list_transfers("123", "00", "999").await });
    }

    #[test]
    fn transfer_retrieved_error() {
        assert_proxy_errors(|c| async move { c.transfer_retrieved("123", "00").await });
    }

    #[test]
    fn delete_transfer_error() {
        assert_proxy_errors(|c| async move { c.delete_transfer("123", "00").await });
    }

    #[test]
    fn map_proxy_error_invoice_reuse() {
        let map = |code: i64| {
            map_proxy_error(JsonRpcError {
                code,
                message: s!("msg"),
                data: None,
            })
        };
        assert!(matches!(map(-101), Error::InvoiceNotReserved));
        assert!(matches!(map(-102), Error::TransferIDInUse));
        assert!(matches!(map(-111), Error::InvoiceExpired));
        assert!(matches!(map(-112), Error::InvoiceQuotaExceeded));
        assert!(matches!(map(-113), Error::TransferIDDeleted));
        assert!(matches!(map(-115), Error::ProxyDraining));
        assert!(matches!(map(-116), Error::ProxyTooManyMedia));
        assert!(matches!(map(-402), Error::NoConsignment));
        assert!(matches!(map(-403), Error::NoConsignment));
    }

    #[test]
    fn pow_difficulty_from_error() {
        let err = |code: i64, data: Option<serde_json::Value>| JsonRpcError {
            code,
            message: s!("msg"),
            data,
        };
        let data = Some(serde_json::json!({"pow_difficulty": "12"}));
        assert_eq!(pow_difficulty_required(&err(-114, data.clone())), Some(12));
        assert_eq!(pow_difficulty_required(&err(-200, data)), None);
        assert_eq!(pow_difficulty_required(&err(-114, None)), None);
        let bad = Some(serde_json::json!({"pow_difficulty": "x"}));
        assert_eq!(pow_difficulty_required(&err(-114, bad)), None);
    }

    #[test]
    fn get_consignment_error() {
        assert_lookup_errors(|c| async move { c.get_consignment("123").await });
    }

    #[test]
    fn get_media_error() {
        assert_proxy_errors(|c| async move { c.get_media("123", "456").await });
    }

    #[test]
    fn post_ack_error() {
        assert_proxy_errors(|c| async move { c.post_ack("123", true, "00").await });
    }

    #[test]
    fn get_ack_error() {
        assert_proxy_errors(|c| async move { c.get_ack(&[s!("123")], "00", "999").await });
    }

    #[test]
    fn clean_ack_error() {
        assert_proxy_errors(|c| async move { c.clean_ack(&[s!("123")], "00").await });
    }

    #[test]
    fn post_consignment_error() {
        let data = PostConsignmentData {
            invoice_id: s!("iid"),
            transfer_id: s!("123"),
            sender_transport_endpoint: s!("rpc://x"),
            sender_pk: s!("pk"),
            consignment_hash: s!("h"),
            batch: false,
            signature: s!("00"),
        };
        let seen = std::cell::RefCell::new(vec![]);
        let (data, seen_ref) = (&data, &seen);
        assert_proxy_errors(|c| async move {
            let mut maybe_received = false;
            let res = c
                .post_consignment(data, b"", "999", "0", &mut maybe_received)
                .await;
            seen_ref.borrow_mut().push(maybe_received);
            res
        });
        // only a failed connection proves the proxy got nothing
        assert_eq!(*seen.borrow(), vec![false, true, true]);

        // a failed connection keeps an earlier possible receipt
        let client = ProxyClient::new("http://127.0.0.1:1").unwrap();
        let mut maybe_received = true;
        assert!(matches!(
            block_on(client.post_consignment(data, b"", "999", "0", &mut maybe_received))
                .unwrap_err(),
            Error::Proxy { .. }
        ));
        assert!(maybe_received);
    }

    #[test]
    fn post_media_error() {
        assert_proxy_errors(|c| async move { c.post_media("123", "456", b"", "00").await });
    }

    #[test]
    fn prepare_ack_error() {
        assert_proxy_errors(|c| async move {
            c.prepare_ack(HashMap::new(), "999", "h", "pk", None).await
        });
    }

    #[test]
    fn signed_messages() {
        assert_eq!(
            prepare_invoice_auth_message("iid", "999", "rpk", 1),
            "iid999rpk1"
        );
        assert_eq!(
            prepare_invoice_auth_message("iid", "999", "rpk", 3),
            "iid999rpk3"
        );
        assert_eq!(delete_transfer_message("tid"), "tiddelete");
        let transfer = |pk: &str, hash: &str| AckTransferData {
            recipient_pk: pk.to_string(),
            consignment_hash: hash.to_string(),
            signed_tx: s!("tx"),
        };
        let transfer_data = HashMap::from([
            (s!("t2"), transfer("pk2", "h2")),
            (s!("t1"), transfer("pk1", "h1")),
        ]);
        assert_eq!(
            prepare_ack_auth_message("spk", "999", "txh", &transfer_data),
            "spk999txht1pk1h1t2pk2h2"
        );
        assert_eq!(
            post_consignment_message("tid", "ch", "bh"),
            "tidchbhconsignment"
        );
        assert_eq!(post_media_message("tid", "mid", "bh"), "tidmidbhmedia");
        assert_eq!(list_transfers_message("iid", "999"), "iid999");
        assert_eq!(get_ack_message(&[s!("t2"), s!("t1")], "999"), "t1t2999");
        assert_eq!(transfer_retrieved_message("tid"), "tidretrieved");
    }

    #[test]
    fn post_consignment_multipart() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("POST", "/")
            .match_header(
                "content-type",
                mockito::Matcher::Regex(s!("multipart/form-data")),
            )
            .match_body(mockito::Matcher::AllOf(vec![
                mockito::Matcher::Regex(s!("consignment.post")),
                mockito::Matcher::Regex(s!(r#""pow_nonce":"7""#)),
                mockito::Matcher::Regex(s!(r#""file_size":"3""#)),
                mockito::Matcher::Regex(s!(r#""transfer_id":"123""#)),
                mockito::Matcher::Regex(s!(r#"filename="consignment""#)),
            ]))
            .with_status(200)
            .with_header("content-type", JSON)
            .with_body(r#"{"jsonrpc":"2.0","id":null,"result":true}"#)
            .create();
        let data = PostConsignmentData {
            invoice_id: s!("iid"),
            transfer_id: s!("123"),
            sender_transport_endpoint: s!("rpc://x"),
            sender_pk: s!("pk"),
            consignment_hash: s!("h"),
            batch: false,
            signature: s!("00"),
        };
        let client = ProxyClient::new(&server.url()).unwrap();
        let mut maybe_received = false;
        let res = block_on(client.post_consignment(&data, b"abc", "999", "7", &mut maybe_received))
            .unwrap();
        assert_eq!(res.result, Some(true));
        assert!(maybe_received);
        mock.assert();
    }
}
