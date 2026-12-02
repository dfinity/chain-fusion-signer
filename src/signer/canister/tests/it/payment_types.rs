//! Tests which payment types the signer accepts.
//!
//! The signer pays for the threshold signatures from its cycle balance, so it accepts only the
//! payment types that add the fee to that balance.

use candid::Nat;
use ic_chain_fusion_signer_api::methods::SignerMethods;
use ic_papi_api::principal2account;

use crate::{
    canister::{
        cycles_ledger::{self, ApproveArgs},
        signer::{
            self, CallerPaysIcrc2Tokens, EthAddressError, EthPersonalSignRequest,
            PatronPaysIcrc2Tokens, PaymentError, PaymentType,
        },
    },
    utils::{
        pic_canister::PicCanisterTrait,
        test_environment::{TestSetup, LEDGER_FEE},
    },
};

fn personal_sign_request() -> EthPersonalSignRequest {
    EthPersonalSignRequest {
        message: hex::encode("test message"),
    }
}

/// Reads the balance of the signer's own account on the cycles ledger.
fn signer_ledger_balance(test_env: &TestSetup) -> Nat {
    test_env
        .ledger
        .icrc1_balance_of(
            test_env.user,
            &cycles_ledger::Account {
                owner: test_env.signer.canister_id(),
                subaccount: None,
            },
        )
        .expect("Failed to get the signer's ledger balance")
}

/// The user approves the signer to take one fee from the user's account, as the caller and as
/// the patron of its own calls, so that the ledger itself would allow either payment.
fn user_approves_one_fee_per_spender(test_env: &TestSetup) {
    let amount = Nat::from(SignerMethods::EthPersonalSign.fee() + LEDGER_FEE);
    for subaccount in [None, Some(principal2account(&test_env.user))] {
        test_env
            .ledger
            .icrc2_approve(
                test_env.user,
                &ApproveArgs::new(
                    cycles_ledger::Account {
                        owner: test_env.signer.canister_id(),
                        subaccount,
                    },
                    amount.clone(),
                ),
            )
            .expect("Failed to call the ledger canister")
            .expect("Failed to approve the payment");
    }
}

/// Both ICRC-2 token payment types are refused, even for the cycles ledger and with a valid
/// approval, and the user pays nothing.
#[test]
fn token_payment_types_are_refused() {
    let test_env = TestSetup::default();
    user_approves_one_fee_per_spender(&test_env);
    let ledger = test_env.ledger.canister_id();
    let token_payments = [
        PaymentType::CallerPaysIcrc2Tokens(CallerPaysIcrc2Tokens { ledger }),
        PaymentType::PatronPaysIcrc2Tokens(PatronPaysIcrc2Tokens {
            ledger,
            patron: signer::Account {
                owner: test_env.user,
                subaccount: None,
            },
        }),
    ];
    let user_balance_before = test_env.user_balance();
    let signer_ledger_balance_before = signer_ledger_balance(&test_env);

    for payment in token_payments {
        let response = test_env
            .signer
            .eth_personal_sign(
                test_env.user,
                &personal_sign_request(),
                &Some(payment.clone()),
            )
            .expect("Failed to call the signer canister");
        assert_eq!(
            response,
            Err(EthAddressError::PaymentError(
                PaymentError::UnsupportedPaymentType
            )),
            "The signer should refuse {payment:?}"
        );
    }

    test_env.assert_user_balance_eq(
        user_balance_before,
        "The user should not pay for a refused payment type".to_string(),
    );
    assert_eq!(
        signer_ledger_balance(&test_env),
        signer_ledger_balance_before,
        "No fee should reach the signer's ledger account"
    );
}

/// The cycles payment types still pay for the same call, and the fee goes to the signer's cycle
/// balance, not to its ledger account.
#[test]
fn cycles_payment_types_are_accepted() {
    let test_env = TestSetup::default();
    let cycles_payments = [
        PaymentType::CallerPaysIcrc2Cycles,
        PaymentType::PatronPaysIcrc2Cycles(signer::Account {
            owner: test_env.user,
            subaccount: None,
        }),
    ];
    let signer_ledger_balance_before = signer_ledger_balance(&test_env);

    for payment in cycles_payments {
        user_approves_one_fee_per_spender(&test_env);
        test_env
            .signer
            .eth_personal_sign(
                test_env.user,
                &personal_sign_request(),
                &Some(payment.clone()),
            )
            .expect("Failed to call the signer canister")
            .unwrap_or_else(|err| panic!("The signer should accept {payment:?}: {err:?}"));
    }

    assert_eq!(
        signer_ledger_balance(&test_env),
        signer_ledger_balance_before,
        "No fee should reach the signer's ledger account"
    );
}
