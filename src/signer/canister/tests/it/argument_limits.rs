//! Tests that every method's argument is held to its size limit and to the Candid header limits,
//! over ingress and from another canister.
//!
//! Message inspection enforces the size limits for ingress only.  The methods' guards enforce
//! them, and the header limits, for every call before the arguments are decoded; see
//! [`check_arg`].  These tests check that an argument outside the limits is rejected and costs
//! the signer no more than an ordinary request.
//!
//! [`check_arg`]: ic_chain_fusion_signer_api::limits::check_arg

use candid::{decode_one, encode_args, Nat};
use ic_chain_fusion_signer_api::limits::{ingress_limit, IngressLimit, MAX_PUBLIC_KEY_ARG_BYTES};
use serde_bytes::ByteBuf;

use crate::{
    canister::signer::{
        self, EcdsaCurve, EcdsaKeyId, EcdsaPublicKeyArgs, EthAddressError,
        EthSignTransactionRequest, GenericCallerEcdsaPublicKeyError, PaymentType,
    },
    utils::{
        pic_canister::{cargo_wasm_path, PicCanister, PicCanisterBuilder, PicCanisterTrait},
        test_environment::TestSetup,
    },
};

/// How many times each request is sent, so that the cost per call is an average.
const CALLS: u128 = 5;

/// The number of entries in the type table of [`type_table_only`]: the most Candid's default
/// limits accept.
const TYPE_TABLE_ENTRIES: usize = 10_000;

/// No payment: the requests here are rejected before they would be charged, or fail to pay.
const NO_PAYMENT: Option<PaymentType> = None;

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

/// A Candid message with a type table of `entries` entries and no arguments.
fn type_table_only(entries: usize) -> Vec<u8> {
    let mut bytes = b"DIDL".to_vec();
    push_leb128(&mut bytes, entries);
    for _ in 0..entries {
        // `vec null`
        bytes.extend([0x6d, 0x7f]);
    }
    // No arguments.
    bytes.push(0x00);
    bytes
}

/// The largest `encode(n)` that fits in `limit` bytes, for an `encode` that grows with `n`.
fn largest_that_fits(limit: usize, encode: impl Fn(usize) -> Vec<u8>) -> Vec<u8> {
    let base = encode(0).len();
    let per_item = encode(1).len() - base;
    let mut n = (limit - base) / per_item;
    loop {
        let bytes = encode(n);
        if bytes.len() <= limit {
            return bytes;
        }
        n -= 1;
    }
}

/// Ordinary `eth_sign_transaction` arguments of at most `len` bytes, without payment.
fn ordinary_transaction(len: usize) -> Vec<u8> {
    largest_that_fits(len, |data_len| {
        let one = Nat::from(1u8);
        let request = EthSignTransactionRequest {
            to: format!("0x{}", "f".repeat(40)),
            gas: one.clone(),
            value: one.clone(),
            max_priority_fee_per_gas: one.clone(),
            data: Some("f".repeat(data_len)),
            max_fee_per_gas: one.clone(),
            chain_id: one.clone(),
            nonce: one,
        };
        encode_args((&request, &NO_PAYMENT)).expect("Failed to encode the request")
    })
}

/// `generic_caller_ecdsa_public_key` arguments with a derivation path of `elements` empty
/// elements, without payment.
fn derivation_path_of(elements: usize) -> Vec<u8> {
    encode_args((
        &EcdsaPublicKeyArgs {
            canister_id: None,
            derivation_path: vec![ByteBuf::new(); elements],
            key_id: EcdsaKeyId {
                curve: EcdsaCurve::Secp256k1,
                name: "test_key_1".to_string(),
            },
        },
        &NO_PAYMENT,
    ))
    .expect("Failed to encode the request")
}

/// The signer's cycles spent per call when `call` is made [`CALLS`] times.
fn signer_cost_per_call(test_env: &TestSetup, mut call: impl FnMut()) -> u128 {
    let before = test_env.pic.cycle_balance(test_env.signer.canister_id);
    for _ in 0..CALLS {
        call();
    }
    let after = test_env.pic.cycle_balance(test_env.signer.canister_id);
    before.saturating_sub(after) / CALLS
}

/// Sends `arg` to `method` as an ingress message from the test user.
fn call_over_ingress(test_env: &TestSetup, method: &str, arg: &[u8]) -> Result<Vec<u8>, String> {
    test_env
        .pic
        .update_call(
            test_env.signer.canister_id,
            test_env.user,
            method,
            arg.to_vec(),
        )
        .map_err(|reject| reject.reject_message)
}

/// Deploys the test proxy, a canister that forwards raw calls to another canister.
fn deploy_proxy(test_env: &TestSetup) -> PicCanister {
    PicCanisterBuilder::default()
        .with_wasm(&cargo_wasm_path("test_proxy"))
        .deploy_to(test_env.pic.clone())
}

/// Sends `arg` to `method` from the proxy canister.
fn call_from_canister(
    test_env: &TestSetup,
    proxy: &PicCanister,
    method: &str,
    arg: &[u8],
) -> Result<Vec<u8>, String> {
    proxy
        .update::<_, Result<ByteBuf, String>>(
            test_env.user,
            "call_raw",
            (
                test_env.signer.canister_id,
                method.to_string(),
                ByteBuf::from(arg.to_vec()),
            ),
        )
        .expect("Failed to call the proxy")
        .map(ByteBuf::into_vec)
}

fn assert_payment_error(reply: &Result<Vec<u8>, String>) {
    let reply = reply
        .as_ref()
        .expect("An ordinary request should get a reply");
    let response: signer::Result7 = decode_one(reply).expect("Failed to decode the reply");
    assert!(
        matches!(response, Err(EthAddressError::PaymentError(_))),
        "An ordinary request without payment should fail to pay, got: {response:?}"
    );
}

/// The methods in `signer.did` that take arguments.
fn methods_with_arguments() -> Vec<String> {
    let did = include_str!("../../signer.did");
    let service = did
        .split_once("service :")
        .expect("signer.did should declare a service")
        .1;
    let methods: Vec<String> = service
        .lines()
        .filter_map(|line| {
            // Service entries look like `method_name : (Args) -> (Result);`.
            let (name, rest) = line.trim().split_once(" :")?;
            let args = rest.trim_start().strip_prefix('(')?;
            (!name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !args.starts_with(')'))
            .then(|| name.to_string())
        })
        .collect();
    assert!(
        methods.len() > 10,
        "Expected to parse the service methods, found only {methods:?}."
    );
    methods
}

/// Over ingress, arguments that are only a long type table are rejected and cost the signer no
/// more than an ordinary request of the same size.
#[test]
fn a_type_table_over_ingress_costs_no_more_than_an_ordinary_request() {
    let test_env = TestSetup::default();
    let type_table = type_table_only(TYPE_TABLE_ENTRIES);
    let ordinary = ordinary_transaction(type_table.len());

    let ordinary_cost = signer_cost_per_call(&test_env, || {
        assert_payment_error(&call_over_ingress(
            &test_env,
            "eth_sign_transaction",
            &ordinary,
        ));
    });
    let type_table_cost = signer_cost_per_call(&test_env, || {
        let response = call_over_ingress(&test_env, "eth_sign_transaction", &type_table);
        assert!(
            response.is_err(),
            "A type table without arguments should be rejected, got: {response:?}"
        );
    });

    assert!(
        type_table_cost <= ordinary_cost,
        "A {} byte type table cost the signer {type_table_cost} cycles, more than the \
         {ordinary_cost} cycles of an ordinary {} byte request.",
        type_table.len(),
        ordinary.len()
    );
}

/// From another canister, arguments that are only a long type table are rejected and cost the
/// signer no more than an ordinary request of the same size.
#[test]
fn a_type_table_from_a_canister_costs_no_more_than_an_ordinary_request() {
    let test_env = TestSetup::default();
    let proxy = deploy_proxy(&test_env);
    let type_table = type_table_only(TYPE_TABLE_ENTRIES);
    let ordinary = ordinary_transaction(type_table.len());

    let ordinary_cost = signer_cost_per_call(&test_env, || {
        assert_payment_error(&call_from_canister(
            &test_env,
            &proxy,
            "eth_sign_transaction",
            &ordinary,
        ));
    });
    let type_table_cost = signer_cost_per_call(&test_env, || {
        let response = call_from_canister(&test_env, &proxy, "eth_sign_transaction", &type_table);
        assert!(
            response.is_err(),
            "A type table without arguments should be rejected, got: {response:?}"
        );
    });

    assert!(
        type_table_cost <= ordinary_cost,
        "A {} byte type table cost the signer {type_table_cost} cycles, more than the \
         {ordinary_cost} cycles of an ordinary {} byte request.",
        type_table.len(),
        ordinary.len()
    );
}

/// From another canister, an argument far over the method's size limit is rejected and costs
/// the signer no more than one at the limit.
#[test]
fn an_argument_over_the_size_limit_from_a_canister_costs_no_more_than_one_at_the_limit() {
    let test_env = TestSetup::default();
    let proxy = deploy_proxy(&test_env);
    let method = "generic_caller_ecdsa_public_key";
    let at_limit = largest_that_fits(MAX_PUBLIC_KEY_ARG_BYTES, derivation_path_of);
    let over_limit = derivation_path_of(1_500_000);

    let at_limit_cost = signer_cost_per_call(&test_env, || {
        let reply = call_from_canister(&test_env, &proxy, method, &at_limit)
            .expect("An argument at the size limit should reach the method");
        let response: signer::Result8 = decode_one(&reply).expect("Failed to decode the reply");
        assert!(
            matches!(
                response,
                Err(GenericCallerEcdsaPublicKeyError::InvalidArgument { .. })
            ),
            "The method should reject a derivation path with too many elements, got: \
             {response:?}"
        );
    });
    let over_limit_cost = signer_cost_per_call(&test_env, || {
        let response = call_from_canister(&test_env, &proxy, method, &over_limit);
        assert!(
            response.is_err(),
            "An argument over the size limit should be rejected, got: {response:?}"
        );
    });

    assert!(
        over_limit_cost <= at_limit_cost,
        "A {} byte argument cost the signer {over_limit_cost} cycles, more than the \
         {at_limit_cost} cycles of a {} byte argument at the size limit.",
        over_limit.len(),
        at_limit.len()
    );
}

/// Calls from other canisters are held to the same size limit as ingress, method by method.
///
/// The limits are written once in [`ingress_limit`] and again in each method's guard.  This sends
/// every method that takes arguments one byte over its limit, which the guard has to refuse for
/// its size, and exactly its limit, which it may refuse only for something else.
#[test]
fn every_method_enforces_its_ingress_limit_for_calls_from_canisters() {
    let test_env = TestSetup::default();
    let proxy = deploy_proxy(&test_env);
    for method in methods_with_arguments() {
        let IngressLimit::AtMost(max_bytes) = ingress_limit(&method) else {
            panic!("{method} has no ingress limit");
        };
        let size_error = format!("the maximum is {max_bytes}");
        // Not a valid header, so a guard that admits the size still rejects it, but not for
        // its size.
        let mut at_limit = b"DIDL".to_vec();
        at_limit.resize(max_bytes, 0xff);
        let mut over_limit = at_limit.clone();
        over_limit.push(0xff);

        let response = call_from_canister(&test_env, &proxy, &method, &over_limit);
        assert!(
            matches!(&response, Err(err) if err.contains(&size_error)),
            "{method} should refuse {} bytes for their size, got: {response:?}",
            over_limit.len()
        );
        let response = call_from_canister(&test_env, &proxy, &method, &at_limit);
        assert!(
            matches!(&response, Err(err) if !err.contains(&size_error)),
            "{method} should admit {max_bytes} bytes by size and refuse them for their \
             header, got: {response:?}"
        );
    }
}
