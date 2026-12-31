//! Size limits for caller-supplied inputs.
//!
//! The signer charges a flat fee for its public key methods, but the cost it pays for a
//! call grows with the number of caller-supplied bytes: the canister pays an ingress
//! induction fee proportional to the size of every message it accepts, and pays again to
//! forward the caller's derivation path and key ID to the management canister.  Without a
//! cap on those bytes, a funded caller can make the signer spend orders of magnitude more
//! cycles than it collects, draining the balance of a service shared by all users.
//!
//! There are two layers.  [`ingress_limit`] bounds the raw message before the
//! signer pays to induct it, but it only applies to ingress; [`check_derivation_path`] and
//! [`check_key_name`] bound what the signer forwards, whatever the message arrived on.
//!
//! [`check_arg`] holds calls from other canisters to the same size limits, and bounds the
//! Candid header of every method's argument, whatever the message arrived on.

use candid::{de::IDLDeserialize, DecoderConfig};

/// How large a Candid argument a method accepts over ingress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IngressLimit {
    /// The method accepts at most this many bytes of Candid argument.
    ///
    /// Every method has a cap, however high its fee: the signer pays to induct a message
    /// before the method runs, so before it can take payment, and a caller who never pays
    /// can still make it induct anything this filter accepts.
    AtMost(usize),
    /// Not a known method: refuse it rather than pay to induct it.
    Unknown,
}

/// The maximum Candid argument, in bytes, for a method whose arguments are a principal, an
/// enum, a fixed-size digest, or nothing at all.
///
/// Far above what any of them encode to, leaving room for the payment argument and for
/// fields being added later.
pub const MAX_SMALL_ARG_BYTES: usize = 2 * 1024;

/// The maximum Candid argument, in bytes, for the methods that forward a derivation path.
///
/// Sized from both ends.  It has to be above any legitimate request: the largest request
/// the limits in this module allow encodes to well under 5 KiB.
///
/// It also has to stay below what the signer charges, because a message this filter accepts
/// is inducted and paid for even if the method then rejects it.  On a 34-node fiduciary
/// subnet ingress induction is `(1_200_000 + 2_000 * bytes) * 34 / 13`, so 8 KiB costs about
/// 46M cycles against the 77M flat fee, while 16 KiB would cost about 89M — more than the
/// fee, which would let a caller burn cycles for free.
pub const MAX_PUBLIC_KEY_ARG_BYTES: usize = 8 * 1024;

/// The maximum Candid argument, in bytes, for the transaction-shaped methods.
///
/// These carry a caller-supplied list of transaction inputs and outputs, or EVM call data.
/// Payment is taken inside the method, after the message has been inducted, so the fee does
/// not bound the induction cost; this cap does.  At 32 KiB induction costs about 175M cycles
/// on a 34-node fiduciary subnet.
///
/// That still fits large legitimate transactions: a Bitcoin transaction spending about 600
/// UTXOs, which a wallet sending its whole balance at once may need, and about 16 KB of EVM
/// call data, which is sent as hex.  Swaps and approvals need a few KB.
pub const MAX_TRANSACTION_ARG_BYTES: usize = 32 * 1024;

/// The maximum Candid argument, in bytes, for the methods that sign a caller-supplied
/// message: `schnorr_sign` and `eth_personal_sign`.
///
/// Payment is taken inside the method, after the message has been inducted, so the 37B cycle
/// fee does not bound the induction cost; this cap does.  It is sized the same way as
/// [`MAX_PUBLIC_KEY_ARG_BYTES`]: 8 KiB costs about 46M cycles on a
/// 34-node fiduciary subnet, below the cheapest fee the signer charges, while 16 KiB would
/// cost about 89M.
///
/// Legitimate messages are far smaller.  `schnorr_sign` signs Solana transactions, whose
/// message is under the 1,232 byte Solana packet size, XRP payments of a few hundred bytes,
/// and short off-chain messages; a full Solana transaction fits even with the largest
/// derivation path and key name [`check_derivation_path`] and [`check_key_name`] allow.
/// `eth_personal_sign` takes the message as hex text, two characters per byte, which leaves
/// room for a message of about 4,000 bytes; a Sign-In with Ethereum message is a few hundred.
/// A larger message has to be hashed first and the digest signed instead.
pub const MAX_MESSAGE_SIGNING_ARG_BYTES: usize = 8 * 1024;

/// How large a Candid argument `method` accepts over ingress.
///
/// Every method is listed.  An unrecognised name is [`IngressLimit::Unknown`] and is
/// refused: message dispatch would reject it anyway, and refusing it here means the signer
/// does not pay to induct it first.
#[must_use]
pub fn ingress_limit(method: &str) -> IngressLimit {
    match method {
        // Sign a caller-supplied message.
        "schnorr_sign" | "eth_personal_sign" => IngressLimit::AtMost(MAX_MESSAGE_SIGNING_ARG_BYTES),
        // Forward a caller-supplied derivation path.
        "generic_caller_ecdsa_public_key" | "generic_sign_with_ecdsa" | "schnorr_public_key" => {
            IngressLimit::AtMost(MAX_PUBLIC_KEY_ARG_BYTES)
        }
        // Carry transaction inputs and outputs, or EVM call data.
        "btc_caller_sign" | "btc_caller_send" | "eth_sign_transaction" => {
            IngressLimit::AtMost(MAX_TRANSACTION_ARG_BYTES)
        }
        // A principal, an enum, a hex digest, or nothing.
        "get_canister_status"
        | "config"
        | "http_request"
        | "eth_address"
        | "eth_address_of_caller"
        | "eth_sign_prehash"
        | "btc_caller_address"
        | "btc_caller_balance"
        | "btc_sign_prehash" => IngressLimit::AtMost(MAX_SMALL_ARG_BYTES),
        _ => IngressLimit::Unknown,
    }
}

/// The maximum number of derivation path elements the management canister accepts.
pub const MAX_MANAGEMENT_DERIVATION_PATH_ELEMENTS: usize = 255;

/// The number of derivation path elements the signer prepends to the caller's path: the
/// schema and the key owner's principal.
pub const DERIVATION_PATH_PREFIX_ELEMENTS: usize = 2;

/// The maximum number of derivation path elements a caller may supply.
///
/// The signer prepends [`DERIVATION_PATH_PREFIX_ELEMENTS`] elements of its own, so the
/// caller gets what is left of the management canister's allowance.
pub const MAX_DERIVATION_PATH_ELEMENTS: usize =
    MAX_MANAGEMENT_DERIVATION_PATH_ELEMENTS - DERIVATION_PATH_PREFIX_ELEMENTS;

/// The maximum total size, in bytes, of a caller-supplied derivation path.
///
/// This is the sum of the lengths of every element; the per-element length is not
/// restricted separately because a single element may legitimately hold a long
/// application name.  4 KiB is far above any legitimate use: the documented pattern is a
/// single application-name element, and even a fully populated BIP32-style path, at four
/// bytes per element, is about 1 KiB.
pub const MAX_DERIVATION_PATH_BYTES: usize = 4096;

/// The maximum length, in bytes, of a caller-supplied threshold key name.
///
/// Production key names (`key_1`, `test_key_1`, `dfx_test_key`) are far shorter; the
/// signer forwards the name verbatim, so it has to be bounded too.
pub const MAX_KEY_NAME_BYTES: usize = 128;

/// Checks that a caller-supplied derivation path is within the documented limits.
///
/// # Errors
/// - If the path has more than [`MAX_DERIVATION_PATH_ELEMENTS`] elements.
/// - If the elements total more than [`MAX_DERIVATION_PATH_BYTES`] bytes.
pub fn check_derivation_path(derivation_path: &[Vec<u8>]) -> Result<(), String> {
    let elements = derivation_path.len();
    if elements > MAX_DERIVATION_PATH_ELEMENTS {
        return Err(format!(
            "derivation path has {elements} elements, the maximum is {MAX_DERIVATION_PATH_ELEMENTS}"
        ));
    }
    let bytes: usize = derivation_path.iter().map(Vec::len).sum();
    if bytes > MAX_DERIVATION_PATH_BYTES {
        return Err(format!(
            "derivation path is {bytes} bytes, the maximum is {MAX_DERIVATION_PATH_BYTES}"
        ));
    }
    Ok(())
}

/// Checks that a caller-supplied threshold key name is within the documented limit.
///
/// # Errors
/// - If the name is longer than [`MAX_KEY_NAME_BYTES`] bytes.
pub fn check_key_name(name: &str) -> Result<(), String> {
    let bytes = name.len();
    if bytes > MAX_KEY_NAME_BYTES {
        return Err(format!(
            "key name is {bytes} bytes, the maximum is {MAX_KEY_NAME_BYTES}"
        ));
    }
    Ok(())
}

/// The maximum number of entries in the Candid type table of a method's argument.
///
/// The largest any method needs is 16, for a Bitcoin transaction request paid by a patron in
/// tokens.  The rest leaves room for encoders that write the same types as more entries, and
/// for fields being added later.
pub const MAX_ARG_TYPE_TABLE_LEN: usize = 64;

/// The maximum size, in bytes, of the Candid header of a method's argument: the type table and
/// the argument types, which come before the values.
///
/// The largest any method needs is 192 bytes, for the same request as
/// [`MAX_ARG_TYPE_TABLE_LEN`].  This leaves the same kind of room.
pub const MAX_ARG_HEADER_BYTES: usize = 1024;

/// Checks that a method's Candid argument of `len` bytes is within its size limit, `max_bytes`.
///
/// This needs only the length, so it can run before the argument is copied.
///
/// # Errors
/// - If `len` is larger than `max_bytes`.
pub fn check_arg_size(len: usize, max_bytes: usize) -> Result<(), String> {
    if len > max_bytes {
        return Err(format!(
            "argument is {len} bytes, the maximum is {max_bytes}"
        ));
    }
    Ok(())
}

/// Checks that a method's Candid argument is within its size limit and that its header is
/// within [`MAX_ARG_TYPE_TABLE_LEN`] and [`MAX_ARG_HEADER_BYTES`].
///
/// `max_bytes` is the method's [`ingress_limit`].  Message inspection enforces it for ingress
/// only; checking it here enforces it for calls from other canisters as well.  Only the header
/// is read; the values are left to the method's own decoding.
///
/// An empty argument is accepted, as the methods read it as `()`.
///
/// # Errors
/// - If the argument is larger than `max_bytes`.
/// - If its header does not parse within the limits.
pub fn check_arg(arg: &[u8], max_bytes: usize) -> Result<(), String> {
    check_arg_size(arg.len(), max_bytes)?;
    if arg.is_empty() {
        return Ok(());
    }
    let mut config = DecoderConfig::new();
    config
        .set_max_type_len(MAX_ARG_TYPE_TABLE_LEN)
        .set_max_header_len(MAX_ARG_HEADER_BYTES);
    IDLDeserialize::new_with_config(arg, &config)
        .map(|_| ())
        .map_err(|err| format!("argument header is not within the limits: {err}"))
}

#[cfg(test)]
mod ingress_tests {
    use super::{
        ingress_limit, IngressLimit, MAX_MESSAGE_SIGNING_ARG_BYTES, MAX_PUBLIC_KEY_ARG_BYTES,
        MAX_SMALL_ARG_BYTES, MAX_TRANSACTION_ARG_BYTES,
    };

    /// The flat-fee public key methods are capped below what they charge.
    #[test]
    fn flat_fee_public_key_methods_are_capped() {
        for method in ["generic_caller_ecdsa_public_key", "schnorr_public_key"] {
            assert_eq!(
                ingress_limit(method),
                IngressLimit::AtMost(MAX_PUBLIC_KEY_ARG_BYTES),
                "{method} charges a flat fee, so its ingress size has to be capped."
            );
        }
    }

    /// The message signing methods are capped too, like every other method.
    ///
    /// The fee is collected after the message has been inducted, so it does not bound the
    /// induction cost; the ingress limit does.
    #[test]
    fn message_signing_methods_are_capped() {
        for method in ["schnorr_sign", "eth_personal_sign"] {
            assert_eq!(
                ingress_limit(method),
                IngressLimit::AtMost(MAX_MESSAGE_SIGNING_ARG_BYTES),
                "{method} is inducted before payment, so its ingress size has to be capped."
            );
        }
    }

    /// Methods with bounded arguments get a bounded limit, including the unpaid ones.
    ///
    /// `get_canister_status` takes no arguments and takes no payment, so without a cap a
    /// caller could send it a maximum-size blob and make the signer pay to induct it for
    /// nothing.
    #[test]
    fn bounded_methods_are_bounded() {
        for method in [
            "get_canister_status",
            "config",
            "http_request",
            "eth_address",
            "eth_address_of_caller",
            "eth_sign_prehash",
            "btc_caller_address",
            "btc_caller_balance",
            "btc_sign_prehash",
        ] {
            assert_eq!(
                ingress_limit(method),
                IngressLimit::AtMost(MAX_SMALL_ARG_BYTES),
                "{method}"
            );
        }
        for method in ["btc_caller_sign", "btc_caller_send", "eth_sign_transaction"] {
            assert_eq!(
                ingress_limit(method),
                IngressLimit::AtMost(MAX_TRANSACTION_ARG_BYTES),
                "{method}"
            );
        }
    }

    /// An unrecognised method is refused rather than inducted.
    #[test]
    fn unknown_methods_are_refused() {
        for method in ["", "not_a_method", "schnorr_sign_", "Schnorr_sign"] {
            assert_eq!(ingress_limit(method), IngressLimit::Unknown, "{method:?}");
        }
    }

    /// Every method the canister exposes has a limit.
    ///
    /// Refusing unknown methods is only safe if the table is complete: a method added
    /// without a limit would be refused for every caller.  This reads the generated
    /// interface so that omission fails here instead of in production.
    #[test]
    fn every_candid_method_has_a_limit() {
        let did = include_str!("../../canister/signer.did");
        let service = did
            .split_once("service :")
            .expect("signer.did should declare a service")
            .1;
        let mut found = 0;
        for line in service.lines() {
            let line = line.trim();
            if line.starts_with("//") {
                continue;
            }
            // Service entries look like `method_name : (Args) -> (Result);`.
            let Some((name, rest)) = line.split_once(" :") else {
                continue;
            };
            if !rest.trim_start().starts_with('(')
                || name.is_empty()
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            found += 1;
            assert_ne!(
                ingress_limit(name),
                IngressLimit::Unknown,
                "{name} is in signer.did but has no ingress limit, so it would be refused."
            );
        }
        assert!(
            found > 10,
            "Expected to parse the service methods, found only {found}."
        );
    }
}

#[cfg(test)]
mod forwarding_tests {
    use candid::{Encode, Nat, Principal};
    use ic_cdk_bitcoin_canister::{Network as BitcoinNetwork, OutPoint, Txid, Utxo};
    use ic_cdk_management_canister::{
        Bip341, SchnorrAlgorithm, SchnorrAux, SchnorrKeyId, SchnorrPublicKeyArgs,
        SignWithSchnorrArgs,
    };
    use ic_papi_api::{caller::PatronPaysIcrc2Tokens, Account, PaymentType};
    use serde_bytes::ByteBuf;

    use super::{
        check_derivation_path, check_key_name, MAX_DERIVATION_PATH_BYTES,
        MAX_DERIVATION_PATH_ELEMENTS, MAX_KEY_NAME_BYTES, MAX_MESSAGE_SIGNING_ARG_BYTES,
        MAX_PUBLIC_KEY_ARG_BYTES, MAX_TRANSACTION_ARG_BYTES,
    };
    use crate::types::{
        bitcoin::{BitcoinAddressType, BtcTxOutput, SendBtcRequest},
        eth::{EthPersonalSignRequest, EthSignTransactionRequest},
    };

    /// The Solana packet size, which bounds a Solana transaction message.
    pub(super) const SOLANA_PACKET_BYTES: usize = 1232;

    /// A derivation path that saturates both the element count and the byte budget.
    pub(super) fn largest_permitted_path() -> Vec<Vec<u8>> {
        let per = MAX_DERIVATION_PATH_BYTES / MAX_DERIVATION_PATH_ELEMENTS;
        let mut path = vec![vec![0u8; per]; MAX_DERIVATION_PATH_ELEMENTS];
        let used: usize = path.iter().map(Vec::len).sum();
        path[0].extend(vec![0u8; MAX_DERIVATION_PATH_BYTES - used]);
        assert_eq!(check_derivation_path(&path), Ok(()), "should be permitted");
        path
    }

    /// The real payment type, with its largest variant: a patron paying in tokens, naming a
    /// ledger and a patron account with a full subaccount.  Candid writes the whole type table
    /// whatever the value, so a stand-in type would under-count.
    pub(super) fn largest_payment() -> Option<PaymentType> {
        let principal = Principal::self_authenticating(b"maximum-length principal");
        Some(PaymentType::PatronPaysIcrc2Tokens(PatronPaysIcrc2Tokens {
            ledger: principal.clone(),
            patron: Account {
                owner: principal,
                subaccount: Some(ByteBuf::from(vec![0u8; 32])),
            },
        }))
    }

    /// The largest request the forwarding limits allow still fits inside the ingress limit.
    ///
    /// The two layers are set independently, so a change to either could contradict the
    /// other and start refusing valid calls.  This encodes a request that saturates both
    /// the element count and the byte budget, so the Candid framing and the per-element
    /// length prefixes are counted rather than estimated.
    #[test]
    fn the_ingress_limit_admits_the_largest_permitted_request() {
        let arg = SchnorrPublicKeyArgs {
            canister_id: Some(Principal::management_canister()),
            derivation_path: largest_permitted_path(),
            key_id: SchnorrKeyId {
                algorithm: SchnorrAlgorithm::Ed25519,
                name: "k".repeat(MAX_KEY_NAME_BYTES),
            },
        };
        let encoded = Encode!(&arg, &largest_payment()).expect("should encode");
        assert!(
            encoded.len() < MAX_PUBLIC_KEY_ARG_BYTES,
            "The largest permitted request encodes to {} bytes, which the {MAX_PUBLIC_KEY_ARG_BYTES} \
             byte ingress limit would refuse.",
            encoded.len()
        );
    }

    /// A full Solana transaction fits in the `schnorr_sign` ingress limit, even when every
    /// other field is as large as the signer allows.
    #[test]
    fn the_ingress_limit_admits_a_full_solana_transaction() {
        let arg = SignWithSchnorrArgs {
            message: vec![0u8; SOLANA_PACKET_BYTES],
            derivation_path: largest_permitted_path(),
            key_id: SchnorrKeyId {
                algorithm: SchnorrAlgorithm::Ed25519,
                name: "k".repeat(MAX_KEY_NAME_BYTES),
            },
            aux: Some(SchnorrAux::Bip341(Bip341 {
                merkle_root_hash: vec![0u8; 32],
            })),
        };
        let encoded = Encode!(&arg, &largest_payment()).expect("should encode");
        assert!(
            encoded.len() < MAX_MESSAGE_SIGNING_ARG_BYTES,
            "A full Solana transaction encodes to {} bytes, which the \
             {MAX_MESSAGE_SIGNING_ARG_BYTES} byte ingress limit would refuse.",
            encoded.len()
        );
    }

    /// A 4,000 byte message, hex encoded with a `0x` prefix, fits in the `eth_personal_sign`
    /// ingress limit.
    #[test]
    fn the_ingress_limit_admits_a_4000_byte_personal_sign_message() {
        let request = EthPersonalSignRequest {
            message: format!("0x{}", "00".repeat(4000)),
        };
        let encoded = Encode!(&request, &largest_payment()).expect("should encode");
        assert!(
            encoded.len() < MAX_MESSAGE_SIGNING_ARG_BYTES,
            "A 4,000 byte personal_sign message encodes to {} bytes, which the \
             {MAX_MESSAGE_SIGNING_ARG_BYTES} byte ingress limit would refuse.",
            encoded.len()
        );
    }

    /// A Bitcoin transaction spending 600 UTXOs fits in the transaction ingress limit.
    ///
    /// The outputs use the longest address format, a Taproot address, and the values are the
    /// largest the types hold, so the variable-length integers are counted at their widest.
    #[test]
    fn the_ingress_limit_admits_a_bitcoin_transaction_spending_600_utxos() {
        let utxo = Utxo {
            outpoint: OutPoint {
                txid: Txid::from([0xffu8; 32]),
                vout: u32::MAX,
            },
            value: u64::MAX,
            height: u32::MAX,
        };
        let output = || BtcTxOutput {
            destination_address: format!("bc1p{}", "q".repeat(58)),
            sent_satoshis: u64::MAX,
        };
        let request = SendBtcRequest {
            network: BitcoinNetwork::Mainnet,
            address_type: BitcoinAddressType::P2WPKH,
            utxos_to_spend: vec![utxo; 600],
            fee_satoshis: Some(u64::MAX),
            outputs: vec![output(), output()],
        };
        let encoded = Encode!(&request, &largest_payment()).expect("should encode");
        assert!(
            encoded.len() < MAX_TRANSACTION_ARG_BYTES,
            "A Bitcoin transaction spending 600 UTXOs encodes to {} bytes, which the \
             {MAX_TRANSACTION_ARG_BYTES} byte ingress limit would refuse.",
            encoded.len()
        );
    }

    /// An EVM transaction with 16,000 bytes of call data, hex encoded with a `0x` prefix, fits
    /// in the transaction ingress limit.
    #[test]
    fn the_ingress_limit_admits_16000_bytes_of_evm_call_data() {
        let max = Nat::from(u128::MAX);
        let request = EthSignTransactionRequest {
            chain_id: max.clone(),
            to: format!("0x{}", "f".repeat(40)),
            gas: max.clone(),
            max_fee_per_gas: max.clone(),
            max_priority_fee_per_gas: max.clone(),
            value: max.clone(),
            nonce: max,
            data: Some(format!("0x{}", "ff".repeat(16_000))),
        };
        let encoded = Encode!(&request, &largest_payment()).expect("should encode");
        assert!(
            encoded.len() < MAX_TRANSACTION_ARG_BYTES,
            "An EVM transaction with 16,000 bytes of call data encodes to {} bytes, which the \
             {MAX_TRANSACTION_ARG_BYTES} byte ingress limit would refuse.",
            encoded.len()
        );
    }

    #[test]
    fn ordinary_paths_are_accepted() {
        // No path at all.
        assert_eq!(check_derivation_path(&[]), Ok(()));
        // The documented minimum: an application name.
        assert_eq!(check_derivation_path(&[b"MY APP".to_vec()]), Ok(()));
        // A fully populated BIP32-style path.
        let bip32 = vec![vec![0u8; 4]; MAX_DERIVATION_PATH_ELEMENTS];
        assert_eq!(check_derivation_path(&bip32), Ok(()));
    }

    #[test]
    fn limits_are_inclusive() {
        // Exactly at the byte limit, in one element and spread over many.
        assert_eq!(
            check_derivation_path(&[vec![0u8; MAX_DERIVATION_PATH_BYTES]]),
            Ok(())
        );
        let spread = vec![vec![0u8; MAX_DERIVATION_PATH_BYTES / 4]; 4];
        assert_eq!(check_derivation_path(&spread), Ok(()));
        // Exactly at the element limit.
        assert_eq!(
            check_derivation_path(&vec![vec![]; MAX_DERIVATION_PATH_ELEMENTS]),
            Ok(())
        );
        // Exactly at the key name limit.
        assert_eq!(check_key_name(&"k".repeat(MAX_KEY_NAME_BYTES)), Ok(()));
    }

    #[test]
    fn oversized_paths_are_rejected() {
        // One huge element: the shape used by the reported cycle drain.
        assert!(check_derivation_path(&[vec![0u8; MAX_DERIVATION_PATH_BYTES + 1]]).is_err());
        // The same total spread over many elements, so counting elements alone would not
        // catch it.
        let spread = vec![vec![0u8; MAX_DERIVATION_PATH_BYTES / 4 + 1]; 4];
        assert!(check_derivation_path(&spread).is_err());
        // Too many elements, even though they are empty.
        assert!(check_derivation_path(&vec![vec![]; MAX_DERIVATION_PATH_ELEMENTS + 1]).is_err());
    }

    #[test]
    fn oversized_key_names_are_rejected() {
        assert!(check_key_name(&"k".repeat(MAX_KEY_NAME_BYTES + 1)).is_err());
    }
}

#[cfg(test)]
mod arg_tests {
    use candid::{de::IDLDeserialize, Encode, Nat, Principal};
    use ic_cdk_bitcoin_canister::{Network as BitcoinNetwork, OutPoint, Txid, Utxo};
    use ic_cdk_management_canister::{
        Bip341, EcdsaCurve, EcdsaKeyId, EcdsaPublicKeyArgs, SchnorrAlgorithm, SchnorrAux,
        SchnorrKeyId, SchnorrPublicKeyArgs, SignWithEcdsaArgs, SignWithSchnorrArgs,
    };
    use serde_bytes::ByteBuf;

    use super::{
        check_arg,
        forwarding_tests::{largest_payment, largest_permitted_path, SOLANA_PACKET_BYTES},
        ingress_limit, IngressLimit, MAX_ARG_HEADER_BYTES, MAX_ARG_TYPE_TABLE_LEN,
        MAX_KEY_NAME_BYTES, MAX_TRANSACTION_ARG_BYTES,
    };
    use crate::{
        http::HttpRequest,
        types::{
            bitcoin::{
                BitcoinAddressType, BtcSignPrehashRequest, BtcTxOutput, GetAddressRequest,
                GetBalanceRequest, SendBtcRequest,
            },
            eth::{
                EthAddressRequest, EthPersonalSignRequest, EthSignPrehashRequest,
                EthSignTransactionRequest,
            },
        },
    };

    /// The size limit of `method`.
    fn max_bytes(method: &str) -> usize {
        match ingress_limit(method) {
            IngressLimit::AtMost(max_bytes) => max_bytes,
            IngressLimit::Unknown => panic!("{method} has no size limit"),
        }
    }

    fn assert_accepted(method: &str, arg: &[u8]) {
        if let Err(err) = check_arg(arg, max_bytes(method)) {
            panic!("The argument of {method} should be accepted: {err}");
        }
    }

    fn push_leb128(bytes: &mut Vec<u8>, mut n: usize) {
        loop {
            let low_bits = u8::try_from(n & 0x7f).expect("seven bits fit in a byte");
            n >>= 7;
            if n == 0 {
                bytes.push(low_bits);
                return;
            }
            bytes.push(low_bits | 0x80);
        }
    }

    /// A single `null` argument after a type table of `entries` entries that it does not use.
    fn null_with_unused_entries(entries: usize) -> Vec<u8> {
        let mut bytes = b"DIDL".to_vec();
        push_leb128(&mut bytes, entries);
        for _ in 0..entries {
            // `vec null`
            bytes.extend([0x6d, 0x7f]);
        }
        // One argument, of type `null`.
        bytes.extend([0x01, 0x7f]);
        bytes
    }

    /// The same argument after a type table of one unused record with `fields` fields, so the
    /// header grows while the type table keeps one entry.
    fn null_with_an_unused_record(fields: usize) -> Vec<u8> {
        let mut bytes = b"DIDL\x01\x6c".to_vec();
        push_leb128(&mut bytes, fields);
        for id in 0..fields {
            push_leb128(&mut bytes, id);
            // `null`
            bytes.push(0x7f);
        }
        bytes.extend([0x01, 0x7f]);
        bytes
    }

    /// The largest arguments of the threshold key methods are accepted.
    ///
    /// Each carries the payment type's largest variant, which has the largest type table, and
    /// the largest values the other limits allow.
    #[test]
    fn the_largest_threshold_key_arguments_are_accepted() {
        let canister_id = Some(Principal::management_canister());
        let payment = largest_payment();
        let ecdsa_key_id = EcdsaKeyId {
            curve: EcdsaCurve::Secp256k1,
            name: "k".repeat(MAX_KEY_NAME_BYTES),
        };
        let schnorr_key_id = SchnorrKeyId {
            algorithm: SchnorrAlgorithm::Ed25519,
            name: "k".repeat(MAX_KEY_NAME_BYTES),
        };
        assert_accepted(
            "generic_caller_ecdsa_public_key",
            &Encode!(
                &EcdsaPublicKeyArgs {
                    canister_id,
                    derivation_path: largest_permitted_path(),
                    key_id: ecdsa_key_id.clone(),
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted(
            "generic_sign_with_ecdsa",
            &Encode!(
                &payment,
                &SignWithEcdsaArgs {
                    message_hash: vec![0xffu8; 32],
                    derivation_path: largest_permitted_path(),
                    key_id: ecdsa_key_id,
                }
            )
            .unwrap(),
        );
        assert_accepted(
            "schnorr_public_key",
            &Encode!(
                &SchnorrPublicKeyArgs {
                    canister_id,
                    derivation_path: largest_permitted_path(),
                    key_id: schnorr_key_id.clone(),
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted(
            "schnorr_sign",
            &Encode!(
                &SignWithSchnorrArgs {
                    message: vec![0xffu8; SOLANA_PACKET_BYTES],
                    derivation_path: largest_permitted_path(),
                    key_id: schnorr_key_id,
                    aux: Some(SchnorrAux::Bip341(Bip341 {
                        merkle_root_hash: vec![0xffu8; 32],
                    })),
                },
                &payment
            )
            .unwrap(),
        );
    }

    /// The largest arguments of the Ethereum methods are accepted.
    #[test]
    fn the_largest_ethereum_arguments_are_accepted() {
        let canister_id = Some(Principal::management_canister());
        let payment = largest_payment();
        let max = Nat::from(u128::MAX);
        assert_accepted(
            "eth_address",
            &Encode!(
                &EthAddressRequest {
                    principal: canister_id,
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted("eth_address_of_caller", &Encode!(&payment).unwrap());
        assert_accepted(
            "eth_sign_transaction",
            &Encode!(
                &EthSignTransactionRequest {
                    chain_id: max.clone(),
                    to: format!("0x{}", "f".repeat(40)),
                    gas: max.clone(),
                    max_fee_per_gas: max.clone(),
                    max_priority_fee_per_gas: max.clone(),
                    value: max.clone(),
                    nonce: max,
                    data: Some(format!("0x{}", "ff".repeat(16_000))),
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted(
            "eth_personal_sign",
            &Encode!(
                &EthPersonalSignRequest {
                    message: format!("0x{}", "ff".repeat(4000)),
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted(
            "eth_sign_prehash",
            &Encode!(
                &EthSignPrehashRequest {
                    hash: format!("0x{}", "ff".repeat(32)),
                },
                &payment
            )
            .unwrap(),
        );
    }

    /// The largest arguments of the Bitcoin methods and of `http_request` are accepted.
    #[test]
    fn the_largest_bitcoin_and_http_arguments_are_accepted() {
        let payment = largest_payment();
        let utxo = Utxo {
            outpoint: OutPoint {
                txid: Txid::from([0xffu8; 32]),
                vout: u32::MAX,
            },
            value: u64::MAX,
            height: u32::MAX,
        };
        let output = || BtcTxOutput {
            destination_address: format!("bc1p{}", "q".repeat(58)),
            sent_satoshis: u64::MAX,
        };
        let btc_request = SendBtcRequest {
            network: BitcoinNetwork::Mainnet,
            address_type: BitcoinAddressType::P2WPKH,
            utxos_to_spend: vec![utxo; 600],
            fee_satoshis: Some(u64::MAX),
            outputs: vec![output(), output()],
        };
        let digest = format!("0x{}", "ff".repeat(32));
        assert_accepted(
            "btc_caller_address",
            &Encode!(
                &GetAddressRequest {
                    network: BitcoinNetwork::Mainnet,
                    address_type: BitcoinAddressType::P2WPKH,
                },
                &payment
            )
            .unwrap(),
        );
        assert_accepted(
            "btc_caller_balance",
            &Encode!(
                &GetBalanceRequest {
                    network: BitcoinNetwork::Mainnet,
                    address_type: BitcoinAddressType::P2WPKH,
                    min_confirmations: Some(u32::MAX),
                },
                &payment
            )
            .unwrap(),
        );
        for method in ["btc_caller_sign", "btc_caller_send"] {
            assert_accepted(method, &Encode!(&btc_request, &payment).unwrap());
        }
        assert_accepted(
            "btc_sign_prehash",
            &Encode!(&BtcSignPrehashRequest { hash: digest }, &payment).unwrap(),
        );
        assert_accepted(
            "http_request",
            &Encode!(&HttpRequest {
                method: "GET".to_string(),
                url: "/metrics?format=prometheus".to_string(),
                headers: vec![
                    ("accept".to_string(), "text/plain".to_string()),
                    ("user-agent".to_string(), "x".repeat(256)),
                ],
                body: ByteBuf::new(),
            })
            .unwrap(),
        );
    }

    /// An empty argument is accepted, as the methods read it as `()`.
    #[test]
    fn an_empty_argument_is_accepted() {
        assert_eq!(check_arg(&[], MAX_TRANSACTION_ARG_BYTES), Ok(()));
    }

    /// An argument one byte over the size limit is refused, and one at the limit is not.
    #[test]
    fn the_size_limit_is_inclusive() {
        let mut arg = Encode!(&"x".repeat(MAX_TRANSACTION_ARG_BYTES)).unwrap();
        arg.truncate(MAX_TRANSACTION_ARG_BYTES);
        let mut over = arg.clone();
        over.push(0);
        assert_eq!(check_arg(&arg, MAX_TRANSACTION_ARG_BYTES), Ok(()));
        assert!(check_arg(&over, MAX_TRANSACTION_ARG_BYTES).is_err());
    }

    /// A type table with more entries than the limit is refused, although Candid's default
    /// limits accept it.
    #[test]
    fn a_type_table_over_the_limit_is_refused() {
        let at_limit = null_with_unused_entries(MAX_ARG_TYPE_TABLE_LEN);
        assert_eq!(check_arg(&at_limit, MAX_TRANSACTION_ARG_BYTES), Ok(()));
        let over_limit = null_with_unused_entries(MAX_ARG_TYPE_TABLE_LEN + 1);
        assert!(IDLDeserialize::new(&over_limit).is_ok());
        assert!(
            check_arg(&over_limit, MAX_TRANSACTION_ARG_BYTES).is_err(),
            "A type table over the limit should be refused."
        );
    }

    /// A header longer than the limit is refused, although Candid's default limits accept it.
    #[test]
    fn a_header_over_the_limit_is_refused() {
        let mut fields = 0;
        while null_with_an_unused_record(fields + 1).len() <= MAX_ARG_HEADER_BYTES {
            fields += 1;
        }
        let at_limit = null_with_an_unused_record(fields);
        assert_eq!(check_arg(&at_limit, MAX_TRANSACTION_ARG_BYTES), Ok(()));
        let over_limit = null_with_an_unused_record(fields + 1);
        assert!(over_limit.len() > MAX_ARG_HEADER_BYTES);
        assert!(IDLDeserialize::new(&over_limit).is_ok());
        assert!(
            check_arg(&over_limit, MAX_TRANSACTION_ARG_BYTES).is_err(),
            "A header of {} bytes should be refused.",
            over_limit.len()
        );
    }
}
