use candid::Principal;
use ic_cdk::api::{is_controller, msg_arg_data, msg_caller};
use ic_chain_fusion_signer_api::limits::{check_arg, check_arg_size};

pub fn caller_is_not_anonymous() -> Result<(), String> {
    if msg_caller() == Principal::anonymous() {
        Err("Update call error. RejectionCode: CanisterReject, Error: Anonymous caller not authorized.".to_string())
    } else {
        Ok(())
    }
}

pub fn caller_is_controller() -> Result<(), String> {
    if is_controller(&msg_caller()) {
        Ok(())
    } else {
        Err(
            "Update call error. RejectionCode: CanisterReject, Error: Caller is not a controller."
                .to_string(),
        )
    }
}

/// Checks that the call's Candid argument is at most `MAX_BYTES` bytes and that its header is
/// within the limits; see [`check_arg`].
///
/// `MAX_BYTES` is the method's ingress limit, which message inspection enforces for ingress only.
/// Guards run for calls from other canisters too, and before the method's arguments are decoded.
/// The size is checked before the argument is copied, so an argument over the limit is not copied.
///
/// # Errors
/// - If the argument is larger than `MAX_BYTES`, or its header is not within the limits.
pub fn arg_within_limits<const MAX_BYTES: usize>() -> Result<(), String> {
    check_arg_size(ic0::msg_arg_data_size(), MAX_BYTES)?;
    check_arg(&msg_arg_data(), MAX_BYTES)
}
