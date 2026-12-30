use candid::Principal;
use ic_cdk::{
    api::{accept_message, msg_arg_data, msg_caller, msg_method_name},
    export_candid, init, inspect_message, post_upgrade, query, update,
};
use ic_cdk_management_canister::{
    EcdsaPublicKeyArgs, EcdsaPublicKeyResult, SchnorrPublicKeyArgs, SchnorrPublicKeyResult,
    SignWithEcdsaArgs, SignWithEcdsaResult, SignWithSchnorrArgs, SignWithSchnorrResult,
};
use ic_chain_fusion_signer_api::{
    http::{HttpRequest, HttpResponse},
    limits::{
        check_derivation_path, check_key_name, ingress_limit, IngressLimit,
        MAX_MESSAGE_SIGNING_ARG_BYTES, MAX_PUBLIC_KEY_ARG_BYTES, MAX_SMALL_ARG_BYTES,
        MAX_TRANSACTION_ARG_BYTES,
    },
    methods::SignerMethods,
    metrics::get_metrics,
    std_canister_status,
    types::{
        bitcoin::{
            BitcoinAddressType, BtcSignPrehashError, BtcSignPrehashRequest, BtcSignPrehashResponse,
            GetAddressError, GetAddressRequest, GetAddressResponse, GetBalanceError,
            GetBalanceRequest, GetBalanceResponse, SendBtcError, SendBtcRequest, SendBtcResponse,
            SignBtcResponse,
        },
        eth::{
            EthPersonalSignError, EthPersonalSignRequest, EthPersonalSignResponse,
            EthSignPrehashError, EthSignPrehashRequest, EthSignPrehashResponse,
            EthSignTransactionError, EthSignTransactionRequest, EthSignTransactionResponse,
        },
        schnorr::{SchnorrPublicKeyError, SchnorrSigningError},
        Arg, Config,
    },
};
use ic_papi_api::PaymentType;
use serde_bytes::ByteBuf;
use sign::{
    bitcoin::{
        bitcoin_api, bitcoin_utils,
        fee_utils::calculate_fee,
        tx_utils::{btc_sign_transaction, build_p2wpkh_transaction},
    },
    eth,
    eth::{EthAddressError, EthAddressRequest, EthAddressResponse},
    generic,
    generic::{GenericCallerEcdsaPublicKeyError, GenericSignWithEcdsaError},
};
use state::{read_config, read_state, set_config, PAYMENT_GUARD};

use crate::guards::{arg_within_limits, caller_is_controller, caller_is_not_anonymous};

mod convert;
mod derivation_path;
mod guards;
mod impls;
mod sign;
mod state;
mod types;

// /////////////////////////
// // CANISTER MANAGEMENT //
// /////////////////////////

/// Initializes state on canister creation
#[init]
pub fn init(arg: Arg) {
    match arg {
        Arg::Init(arg) => set_config(arg),
        Arg::Upgrade => ic_cdk::trap("upgrade args in init"),
    }
}

/// Updates state after canister upgrade
///
/// # Panics
/// - If there is an attempt to upgrade a canister without existing state.  This is most likely an
///   attempt to upgrade a new canister when an installation was intended.
#[post_upgrade]
pub fn post_upgrade(arg: Option<Arg>) {
    match arg {
        Some(Arg::Init(arg)) => set_config(arg),
        _ => {
            read_state(|s| {
                let _ = s.config.get().as_ref().expect(
                    "config is not initialized: reinstall the canister instead of upgrading",
                );
            });
        }
    }
}

/// Show the canister configuration.
#[query(guard = "caller_is_not_anonymous")]
#[must_use]
pub fn config() -> Config {
    read_config(std::clone::Clone::clone)
}

/// Processes external HTTP requests.
#[query(guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>")]
#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn http_request(request: HttpRequest) -> HttpResponse {
    let path = request
        .url
        .split('?')
        .next()
        .unwrap_or_else(|| unreachable!("Even splitting an empty string yields one entry"));
    match path {
        "/metrics" => get_metrics(),
        _ => HttpResponse {
            status_code: 404,
            headers: vec![],
            body: ByteBuf::from(String::from("Not found.")),
        },
    }
}

/// Rejects oversized ingress messages before the signer pays to induct them.
///
/// The canister pays an ingress induction fee proportional to the size of every message it
/// accepts, and pays again to forward the caller's derivation path to the management
/// canister, but the public key methods charge a flat fee.  Rejecting an oversized message
/// here means it is never inducted, so the signer pays nothing for it; without this filter
/// a funded caller can drain the signer with calls that are valid, paid and successful yet
/// cost it far more than the fee they pay.
///
/// The filter also bounds what a caller who never pays can cost.  Payment is taken inside the
/// method, after induction, so a message the filter accepts is paid for by the signer even if
/// the call then fails for lack of funds.  That is why every method has a cap, including the
/// message signing methods whose fee would cover a message of any size.
///
/// Ingress from the anonymous principal is refused too, whatever its method and size.  The
/// paid methods reject the anonymous principal in their guards, but a guard runs only after
/// the message has been inducted and paid for; refusing it here means the signer pays nothing
/// for it.
///
/// Note that message inspection runs only for ingress messages, not for calls from other
/// canisters, which is why the update methods bound what they forward as well.
///
/// `get_canister_status` is refused here for every caller but a controller, whatever the
/// message size, so a call its guard would reject costs the signer nothing.  The guard still
/// covers calls from other canisters.
#[inspect_message]
fn inspect_message() {
    // Returning without accepting the message refuses it, so it is never inducted.
    if msg_method_name() == "get_canister_status" && caller_is_controller().is_err() {
        return;
    }
    if caller_is_not_anonymous().is_err() {
        return;
    }
    match ingress_limit(&msg_method_name()) {
        IngressLimit::AtMost(max_bytes) if msg_arg_data().len() <= max_bytes => accept_message(),
        IngressLimit::AtMost(_) | IngressLimit::Unknown => (),
    }
}

/// API method to get cycle balance and burn rate.
///
/// Restricted to controllers: the signer pays for the management canister call this makes,
/// and the method takes no payment.
#[update(guard = "caller_is_controller")]
pub async fn get_canister_status() -> std_canister_status::CanisterStatusResultV2 {
    std_canister_status::get_canister_status_v2().await
}

// ////////////////////////
// // GENERIC SIGNATURES //
// ////////////////////////

/// Checks that the caller-supplied parts of a threshold key request are within the
/// documented size limits.
///
/// The signer forwards the derivation path and the key ID verbatim to the management
/// canister and pays for every byte it transmits, while the public key methods collect a
/// flat fee.  Rejecting oversized input keeps the cost of a call bounded, so that a call
/// can never cost the signer more than it charges for.
///
/// The check runs before payment is deducted, so a caller is not charged for a request
/// that is refused.
///
/// # Errors
/// - If the derivation path has too many elements or too many bytes.
/// - If the key name is too long.
fn check_signing_args(derivation_path: &[Vec<u8>], key_name: &str) -> Result<(), String> {
    check_derivation_path(derivation_path)?;
    check_key_name(key_name)
}

/// Returns the generic ECDSA public key of the caller.
///
/// Note: This is an exact dual of the canister [`ecdsa_public_key`](https://internetcomputer.org/docs/current/references/ic-interface-spec/#ic-ecdsa_public_key) method.  The argument and response types are also the same.
///
/// # Warnings
/// - The user supplied derivation path is used as-is.  The caller is responsible for ensuring that
///   unintended sub-keys are not requested.
/// - The derivation path may have at most 253 elements totalling at most 4096 bytes, and the key
///   name at most 128 bytes; see [`limits`](ic_chain_fusion_signer_api::limits).  Oversized
///   requests are rejected with `InvalidArgument` before any payment is taken, and ingress messages
///   over 8 KiB are refused before they reach the canister at all.
///
/// # Details
/// - Calls `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_PUBLIC_KEY_ARG_BYTES>"
)]
pub async fn generic_caller_ecdsa_public_key(
    arg: EcdsaPublicKeyArgs,
    payment: Option<PaymentType>,
) -> Result<(EcdsaPublicKeyResult,), GenericCallerEcdsaPublicKeyError> {
    check_signing_args(&arg.derivation_path, &arg.key_id.name)
        .map_err(|msg| GenericCallerEcdsaPublicKeyError::InvalidArgument { msg })?;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::GenericCallerEcdsaPublicKey.fee(),
        )
        .await?;
    generic::caller_ecdsa_public_key(arg).await
}

/// Signs a message using the caller's ECDSA key.
///
/// Note: This is an exact dual of the canister [`sign_with_ecdsa`](https://internetcomputer.org/docs/current/references/ic-interface-spec/#ic-sign_with_ecdsa) method.  The argument and response types are also the same.
///
/// # Warnings
/// - The user supplied derivation path is used as-is.  The caller is responsible for ensuring that
///   unintended sub-keys are not requested.
/// - The derivation path may have at most 253 elements totalling at most 4096 bytes, and the key
///   name at most 128 bytes; see [`limits`](ic_chain_fusion_signer_api::limits).  Oversized
///   requests are rejected with `InvalidArgument` before any payment is taken, and ingress messages
///   over 8 KiB are refused before they reach the canister at all.
///
/// # Details
/// - Calls `management_canister::ecdsa::sign_with_ecdsa(..)`
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_PUBLIC_KEY_ARG_BYTES>"
)]
pub async fn generic_sign_with_ecdsa(
    payment: Option<PaymentType>,
    arg: SignWithEcdsaArgs,
) -> Result<(SignWithEcdsaResult,), GenericSignWithEcdsaError> {
    check_signing_args(&arg.derivation_path, &arg.key_id.name)
        .map_err(|msg| GenericSignWithEcdsaError::InvalidArgument { msg })?;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::GenericSignWithEcdsa.fee(),
        )
        .await?;
    generic::sign_with_ecdsa(arg).await
}

/// Returns the Schnorr public key of the caller or specified principal.
///
/// Note: This is an exact dual of the canister [`schnorr_public_key`](https://internetcomputer.org/docs/current/references/ic-interface-spec/#ic-schnorr_public_key) method.  The argument and response types are also the same.
///
/// # Arguments
/// - `arg`: The same `SchnorrPublicKeyArgs` as the management canister argument.  The semantics are
///   identical but the meaning of the fields in the new context deserve some explanation.
///   - `arg.canister_id`: The principal of the canister or user for which the Chain Fusion Signer
///     has issued the public key.  If `None`, the caller's public key is returned.
///   - `arg.derivation_path`: The derivation path to the public key.  The caller is responsible for
///     ensuring that the derivation path is used to namespace appropriately and to ensure that
///     unintended sub-keys are not requested.  At minimum, it is recommended to use `vec!["NAME OF
///     YOUR APP".into_bytes()]`.  The maximum derivation path length is 253, two less than when
///     calling the management canister, because the signer prepends the schema and the key owner's
///     principal.  The elements may total at most 4096 bytes; see
///     [`limits`](ic_chain_fusion_signer_api::limits) for the exact limits.
///   - `arg.key_id`: The ID of the root threshold key to use.  E.g. `key_1` or `test_key_1`.  See <https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#key-derivation>
///     for details.
/// - `payment`: The payment type to use.  If omitted or `None`, it will be assumed that cycles have
///   been attached.
///
/// # Warnings
/// - The user supplied derivation path is used as-is.  The caller is responsible for ensuring that
///   derivation paths are used to namespace appropriately and to ensure that unintended sub-keys
///   are not requested.
/// - It is recommended that, at minimum, the derivation path should be `vec!["NAME OF YOUR
///   APP".into_bytes()]`
/// - Oversized derivation paths and key names are rejected with `InvalidArgument` before any
///   payment is taken, and ingress messages over 8 KiB are refused before they reach the canister
///   at all.
///
/// # Details
/// - Calls `management_canister::schnorr::schnorr_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_PUBLIC_KEY_ARG_BYTES>"
)]
pub async fn schnorr_public_key(
    arg: SchnorrPublicKeyArgs,
    payment: Option<PaymentType>,
) -> Result<(SchnorrPublicKeyResult,), SchnorrPublicKeyError> {
    check_signing_args(&arg.derivation_path, &arg.key_id.name)
        .map_err(|msg| SchnorrPublicKeyError::InvalidArgument { msg })?;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::SchnorrPublicKey.fee(),
        )
        .await?;
    generic::schnorr_public_key(arg).await
}

/// Signs a message using the caller's Schnorr key.
///
/// Note: This is an exact dual of the canister [`sign_with_schnorr`](https://internetcomputer.org/docs/current/references/ic-interface-spec/#ic-sign_with_schnorr) method.  The argument and response types are also the same.
///
/// # Arguments
/// - `arg`: The same `SignWithSchnorrArgs` as the management canister argument.  The semantics are
///   identical but the meaning of the fields in the new context deserve some explanation.
///   - `arg.message`: The data to sign.  Note that if you have a large amount of data, you are
///     probably better off hashing the data and then signing the hash.
///   - `arg.derivation_path`: The derivation path to the public key.  The caller is responsible for
///     ensuring that the derivation path is used to namespace appropriately and to ensure that
///     unintended sub-keys are not requested.  At minimum, it is recommended to use `vec!["NAME OF
///     YOUR APP".into_bytes()]`.  The maximum derivation path length is 253, two less than when
///     calling the management canister, because the signer prepends the schema and the key owner's
///     principal.  The elements may total at most 4096 bytes; see
///     [`limits`](ic_chain_fusion_signer_api::limits) for the exact limits.
///   - `arg.key_id`: The ID of the root threshold key to use.  E.g. `key_1` or `test_key_1`.  See <https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#key-derivation>
///     for details.
/// - `payment`: The payment type to use.  If omitted or `None`, it will be assumed that cycles have
///   been attached.
///
/// # Warnings
/// - The user supplied derivation path is used as-is.  The caller is responsible for ensuring that
///   derivation paths are used to namespace appropriately and to ensure that unintended sub-keys
///   are not requested.
/// - It is recommended that, at minimum, the derivation path should be `vec!["NAME OF YOUR
///   APP".into_bytes()]`
/// - Oversized derivation paths and key names are rejected with `InvalidArgument` before any
///   payment is taken.
/// - Over ingress, the encoded arguments may total at most 8 KiB; larger messages are refused
///   before they reach the canister.  See
///   [`MAX_MESSAGE_SIGNING_ARG_BYTES`](ic_chain_fusion_signer_api::limits::MAX_MESSAGE_SIGNING_ARG_BYTES).
///
///  # Details
/// - Calls `management_canister::schnorr::sign_with_schnorr(..)`
///   - Costs: See [Fees for the t-Schnorr production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-schnorr-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_MESSAGE_SIGNING_ARG_BYTES>"
)]
pub async fn schnorr_sign(
    arg: SignWithSchnorrArgs,
    payment: Option<PaymentType>,
) -> Result<(SignWithSchnorrResult,), SchnorrSigningError> {
    check_signing_args(&arg.derivation_path, &arg.key_id.name)
        .map_err(|msg| SchnorrSigningError::InvalidArgument { msg })?;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::SchnorrSign.fee(),
        )
        .await?;
    generic::schnorr_sign(arg).await
}

// ////////////////////
// // ETHEREUM UTILS //
// ////////////////////

/// Returns the Ethereum address of a specified user.
///
/// If no user is specified, the caller's address is returned.
///
/// # Details
/// - Gets the specified user's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to an Ethereum address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn eth_address(
    request: EthAddressRequest,
    payment: Option<PaymentType>,
) -> Result<EthAddressResponse, EthAddressError> {
    let principal = request.principal.unwrap_or_else(msg_caller);
    if principal == Principal::anonymous() {
        // TODO: Why trap rather than return an error?
        ic_cdk::trap("Anonymous principal is not authorized");
    }
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::EthAddress.fee(),
        )
        .await?;
    eth::eth_address(principal).await
}

/// Returns the Ethereum address of the caller.
///
/// # Details
/// - Gets the caller's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to an Ethereum address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn eth_address_of_caller(
    payment: Option<PaymentType>,
) -> Result<EthAddressResponse, EthAddressError> {
    let principal = msg_caller();
    if principal == Principal::anonymous() {
        // TODO: Why trap rather than return an error?
        ic_cdk::trap("Anonymous principal is not authorized");
    }
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::EthAddressOfCaller.fee(),
        )
        .await?;
    eth::eth_address(principal).await
}

/// Computes an Ethereum signature for an [EIP-1559](https://eips.ethereum.org/EIPS/eip-1559) transaction.
///
/// # Details
/// - Formats the transaction as an `Eip1559TransactionRequest`.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Hashes the transaction.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Gets the caller's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Signs the transaction with `management_canister::ecdsa::sign_with_ecdsa(..)`
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_TRANSACTION_ARG_BYTES>"
)]
pub async fn eth_sign_transaction(
    req: EthSignTransactionRequest,
    payment: Option<PaymentType>,
) -> Result<EthSignTransactionResponse, EthSignTransactionError> {
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::EthSignTransaction.fee(),
        )
        .await?;
    Ok(EthSignTransactionResponse {
        signature: eth::sign_transaction(req.into()).await?,
    })
}

/// Computes an Ethereum signature for a hex-encoded message according to [EIP-191](https://eips.ethereum.org/EIPS/eip-191).
///
/// Over ingress, the encoded arguments may total at most 8 KiB, which fits a message of about
/// 4,000 bytes; larger messages are refused before they reach the canister.  For a larger
/// message, compute the Keccak-256 digest of
/// `\x19Ethereum Signed Message:\n<decimal byte length><message bytes>` yourself and pass its
/// hex encoding to `eth_sign_prehash`.  See
/// [`MAX_MESSAGE_SIGNING_ARG_BYTES`](ic_chain_fusion_signer_api::limits::MAX_MESSAGE_SIGNING_ARG_BYTES).
///
/// # Details
/// - Formats the message as `\x19Ethereum Signed Message:\n<length><message>`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Hashes the message.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Gets the caller's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Signs the message hash with `management_canister::ecdsa::sign_with_ecdsa(..)`
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_MESSAGE_SIGNING_ARG_BYTES>"
)]
pub async fn eth_personal_sign(
    request: EthPersonalSignRequest,
    payment: Option<PaymentType>,
) -> Result<EthPersonalSignResponse, EthPersonalSignError> {
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::EthPersonalSign.fee(),
        )
        .await?;
    Ok(EthPersonalSignResponse {
        signature: eth::personal_sign(request.message).await,
    })
}

/// Computes an Ethereum signature for a precomputed hash.
///
///  # Details
///  Note: This is the same as `eth_personal_sign` but with a precomputed hash, so ingress message
/// size is small regardless of the message length.
///
/// - Gets the caller's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Signs the message hash with `management_canister::ecdsa::sign_with_ecdsa(..)`
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn eth_sign_prehash(
    req: EthSignPrehashRequest,
    payment: Option<PaymentType>,
) -> Result<EthSignPrehashResponse, EthSignPrehashError> {
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::EthSignPrehash.fee(),
        )
        .await?;

    Ok(EthSignPrehashResponse {
        signature: eth::sign_prehash(req.hash).await,
    })
}

// ///////////////////
// // BITCOIN UTILS //
// ///////////////////

/// Returns the Bitcoin address of the caller.
///
/// # Details
/// - Gets the principal's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to a P2WPKH address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn btc_caller_address(
    params: GetAddressRequest,
    payment: Option<PaymentType>, /* Note: Do NOT use underscore, please, so that the underscore
                                   * doesn't show up in the generated candid. */
) -> Result<GetAddressResponse, GetAddressError> {
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::BtcCallerAddress.fee(),
        )
        .await?;
    match params.address_type {
        BitcoinAddressType::P2WPKH => {
            let address = bitcoin_utils::principal_to_p2wpkh_address(params.network, &msg_caller())
                .await
                .map_err(|msg| GetAddressError::InternalError { msg })?;

            Ok(GetAddressResponse { address })
        }
    }
}

/// Returns the Bitcoin balance of the caller's address.
///
/// > This method is DEPRECATED. Canister developers are advised to call `bitcoin_get_balance()` on
/// > the Bitcoin (mainnet or testnet) canister.
///
/// # Details
/// - Gets the principal's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to a P2WPKH address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Gets the Bitcoin balance from [the deprecated system Bitcoin API](https://internetcomputer.org/docs/current/references/ic-interface-spec/#ic-bitcoin_get_balance)
///   - Costs: See [Bitcoin API fees and pricing](https://internetcomputer.org/docs/current/references/bitcoin-how-it-works#api-fees-and-pricing)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn btc_caller_balance(
    params: GetBalanceRequest,
    payment: Option<PaymentType>, /* Note: Do NOT use underscore, please, so that the underscore
                                   * doesn't show up in the generated candid. */
) -> Result<GetBalanceResponse, GetBalanceError> {
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::BtcCallerBalance.fee(),
        )
        .await?;
    match params.address_type {
        BitcoinAddressType::P2WPKH => {
            let address = bitcoin_utils::principal_to_p2wpkh_address(params.network, &msg_caller())
                .await
                .map_err(|msg| GetBalanceError::InternalError { msg })?;

            let balance =
                bitcoin_api::get_balance(params.network, address, params.min_confirmations)
                    .await
                    .map_err(|msg| GetBalanceError::InternalError { msg })?;

            Ok(GetBalanceResponse { balance })
        }
    }
}

/// Internal helper that builds and signs a P2WPKH transaction.
async fn sign_btc_transaction_p2wpkh(
    params: &SendBtcRequest,
) -> Result<sign::bitcoin::tx_utils::SignedTransaction, SendBtcError> {
    let principal = msg_caller();
    let source_address = bitcoin_utils::principal_to_p2wpkh_address(params.network, &principal)
        .await
        .map_err(|msg| SendBtcError::InternalError { msg })?;
    let fee = calculate_fee(
        params.fee_satoshis,
        &params.utxos_to_spend,
        params.network,
        params.outputs.len() as u64,
    )
    .await
    .map_err(|msg| SendBtcError::InternalError { msg })?;

    let transaction = build_p2wpkh_transaction(
        &source_address,
        params.network,
        &params.utxos_to_spend,
        fee,
        &params.outputs,
    )
    .map_err(SendBtcError::BuildP2wpkhError)?;

    btc_sign_transaction(
        &principal,
        transaction,
        &params.utxos_to_spend,
        source_address,
        params.network,
    )
    .await
    .map_err(|msg| SendBtcError::InternalError { msg })
}

/// Creates and signs a BTC transaction from the caller's address without broadcasting it.
///
/// # Details
/// - Gets the principal's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to a P2WPKH address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - For every transaction input:
///   - Calls `sign_with_ecdsa(..)` on that input.
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_TRANSACTION_ARG_BYTES>"
)]
pub async fn btc_caller_sign(
    params: SendBtcRequest,
    payment: Option<PaymentType>,
) -> Result<SignBtcResponse, SendBtcError> {
    let n_inputs = params.utxos_to_spend.len() as u64;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::BtcCallerSign.btc_fee_for_inputs(n_inputs),
        )
        .await?;
    match params.address_type {
        BitcoinAddressType::P2WPKH => {
            let signed_transaction = sign_btc_transaction_p2wpkh(&params).await?;
            Ok(SignBtcResponse {
                signed_transaction_hex: hex::encode(&signed_transaction.signed_transaction_bytes),
                txid: signed_transaction.txid,
            })
        }
    }
}

/// Signs a precomputed 32-byte digest under the caller's Bitcoin key.
///
/// # Details
/// This is the Bitcoin counterpart of `eth_sign_prehash`: it signs an arbitrary hash with the
/// caller's BTC key (schema `Btc`), so the signature verifies against the caller's P2WPKH address.
/// Unlike `btc_caller_sign`, which builds and signs a transaction from supplied UTXOs, this signs
/// any digest, which is what arbitrary message / PSBT signing (e.g. `WalletConnect` `signMessage` /
/// `signPsbt`) requires. `generic_sign_with_ecdsa` cannot serve this: it derives a different
/// (schema `Generic`) key whose signatures do not match the BTC address.
///
/// - Signs the message hash with `management_canister::ecdsa::sign_with_ecdsa(..)`
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
///
/// Returns the raw 64-byte ECDSA signature (`r || s`) as hex; the caller recovers the recovery id
/// from the known public key.
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_SMALL_ARG_BYTES>"
)]
pub async fn btc_sign_prehash(
    req: BtcSignPrehashRequest,
    payment: Option<PaymentType>,
) -> Result<BtcSignPrehashResponse, BtcSignPrehashError> {
    // Validate the input before charging: a malformed hash must return the typed error (not trap)
    // and must not deduct payment from the caller.
    let message_hash = hex::decode(req.hash.trim_start_matches("0x")).map_err(|e| {
        BtcSignPrehashError::InvalidHash {
            msg: format!("failed to decode hex: {e}"),
        }
    })?;
    if message_hash.len() != 32 {
        return Err(BtcSignPrehashError::InvalidHash {
            msg: format!(
                "expected a 32-byte digest, got {} bytes",
                message_hash.len()
            ),
        });
    }

    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::BtcSignPrehash.fee(),
        )
        .await?;

    let signature = bitcoin_utils::sign_prehash(&msg_caller(), message_hash).await?;

    Ok(BtcSignPrehashResponse {
        signature: hex::encode(signature),
    })
}

/// Creates, signs and sends a BTC transaction from the caller's address.
///
/// # Details
/// - Gets the principal's public key with `management_canister::ecdsa::ecdsa_public_key(..)`
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - Converts the public key to a P2WPKH address.
///   - Costs: [Execution cycles](https://internetcomputer.org/docs/current/developer-docs/gas-cost#execution)
/// - For every transaction input:
///   - Calls `sign_with_ecdsa(..)` on that input.
///   - Costs: See [Fees for the t-ECDSA production key](https://internetcomputer.org/docs/current/references/t-sigs-how-it-works#fees-for-the-t-ecdsa-production-key)
/// - Sends the transaction with `bitcoin_api::send_transaction(..)`
///   - Costs: See [Bitcoin API fees and pricing](https://internetcomputer.org/docs/current/references/bitcoin-how-it-works#api-fees-and-pricing)
///
/// # Panics
/// - If the caller is the anonymous user.
#[update(
    guard = "caller_is_not_anonymous",
    guard = "arg_within_limits::<MAX_TRANSACTION_ARG_BYTES>"
)]
pub async fn btc_caller_send(
    params: SendBtcRequest,
    payment: Option<PaymentType>,
) -> Result<SendBtcResponse, SendBtcError> {
    let n_inputs = params.utxos_to_spend.len() as u64;
    // The builder may append a change output, so price one extra output beyond those
    // the caller requested. Pricing outputs (not just inputs) prevents a caller from
    // inflating the byte-based `bitcoin_send_transaction` cost with many cheap outputs.
    let n_outputs = params.outputs.len() as u64 + 1;
    PAYMENT_GUARD
        .deduct(
            payment.unwrap_or(PaymentType::AttachedCycles),
            SignerMethods::BtcCallerSend.btc_fee_for_tx(n_inputs, n_outputs),
        )
        .await?;
    match params.address_type {
        BitcoinAddressType::P2WPKH => {
            let signed_transaction = sign_btc_transaction_p2wpkh(&params).await?;

            bitcoin_api::send_transaction(
                params.network,
                signed_transaction.signed_transaction_bytes,
            )
            .await
            .map_err(|msg| SendBtcError::InternalError { msg })?;

            Ok(SendBtcResponse {
                txid: signed_transaction.txid,
            })
        }
    }
}

// /////////////////////
// // GENERATE CANDID //
// /////////////////////

export_candid!();
