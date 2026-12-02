//! Decoding of the revert that `eth_estimateGas` reports for a rendered `verifyAndUpdate`.
//!
//! The router estimates the apply cost of every payload it renders. That call runs the exact
//! calldata the client would submit, against the target's current state and through the same
//! signature verification, so a revert there is proof the payload cannot land. This module turns
//! the revert data into something the client can act on: the Solidity error name plus the
//! condition it implies about the target's configuration or the round's inputs.
//!
//! The SDK's errors are taken from the generated bindings, so their selectors and signatures track
//! the committed ABI and a rename or a changed argument list upstream is a compile error here
//! rather than an entry that silently stops matching.

use alloy::rpc::json_rpc::ErrorPayload;
use alloy::sol_types::{GenericContractError, SolError, SolInterface};
use alloy_primitives::{Bytes, FixedBytes, hex};
use gas_killer_common::bindings::gaskillersdk::GasKillerSDK;
use gas_killer_common::bindings::schnorrstakeregistry::ISchnorrStakeRegistry;
use std::fmt;

/// JSON-RPC error code a node returns for a call that executed and reverted. Every standard
/// client uses it, so it is the primary signal.
const EXECUTION_REVERTED_CODE: i64 = 3;

/// Message fragments that mean the node executed the call and the call reverted, matched
/// case-insensitively and consulted only when the response code is not
/// [`EXECUTION_REVERTED_CODE`].
///
/// Whole phrases rather than the bare word "revert": a rejection raised *before* execution must
/// keep the advisory fallback estimate, and these phrases carry only the one meaning in every
/// client that emits them. A client whose wording matches neither the code nor a phrase falls
/// through to the fallback, which is the safe direction — the payload ships as it did before this
/// check existed, rather than a completed round being failed on a guess.
const EXECUTION_REVERT_MESSAGES: &[&str] = &["execution reverted", "reverted with", "vm exception"];

/// Longest raw revert payload rendered in full. Beyond this the hex is truncated so an error
/// carrying large `bytes` arguments cannot flood a log line or a client-visible task error.
const MAX_RENDERED_REVERT_BYTES: usize = 32;

/// A revert selector the router recognises, paired with the condition that raises it.
struct KnownRevert {
    selector: FixedBytes<4>,
    /// Solidity error signature, e.g. `InvalidQuorumSignature()`.
    signature: &'static str,
    /// One line on what the revert means for whoever has to act on it.
    cause: &'static str,
}

/// Builds a [`KnownRevert`] from a declared Solidity error, taking its selector and signature from
/// the `sol!`-generated constants so neither is transcribed by hand.
macro_rules! known_revert {
    ($err:ty, $cause:literal) => {
        KnownRevert {
            selector: FixedBytes::new(<$err as SolError>::SELECTOR),
            signature: <$err as SolError>::SIGNATURE,
            cause: $cause,
        }
    };
}

/// Selectors the router can explain, searched linearly: the table is short and only consulted on
/// the failure path.
const KNOWN_REVERTS: &[KnownRevert] = &[
    known_revert!(
        GasKillerSDK::InvalidQuorumSignature,
        "the aggregate Schnorr signature does not verify the digest the target rebuilds from the \
         payload at the reference block: either the payload differs from what the quorum signed \
         (send exactly the payload's value, on its chain), or the target's avsAddress and \
         schnorrRegistry don't match the live deployment"
    ),
    known_revert!(
        GasKillerSDK::FutureBlockNumber,
        "the reference block is not yet mined from the target's view; the target may be on a \
         different chain than the one this task was analysed against"
    ),
    known_revert!(
        GasKillerSDK::StaleBlockNumber,
        "the reference block is older than the target's blockStaleMeasure allows; request a fresh \
         payload"
    ),
    known_revert!(
        GasKillerSDK::InvalidTransitionIndex,
        "the target's stateTransitionCount has moved past this payload; request a fresh payload"
    ),
    known_revert!(
        GasKillerSDK::MissingInputsHash,
        "the payload's inputsHash is zero; an SDK v0.3.0 target refuses a transition whose traced \
         inputs aren't committed, so the router or the payload is out of date"
    ),
    known_revert!(
        GasKillerSDK::InsufficientBatchValue,
        "a batch was sent with less ETH than the transitions it applies carry"
    ),
    known_revert!(
        GasKillerSDK::UnattributedValueSpent,
        "a batch item spent ETH that a later item in the same batch brought"
    ),
    known_revert!(
        GasKillerSDK::ProtectedSlotWrite,
        "the program writes a storage slot the target protects, such as its configuration or \
         transition counter; the target refuses to let a settlement change it"
    ),
    known_revert!(
        GasKillerSDK::InvalidRanges,
        "the target's protected storage ranges are malformed: unsorted, overlapping, or with a \
         bad mask"
    ),
    known_revert!(
        GasKillerSDK::NoProtectedRanges,
        "the target ran a program with an empty protected-range list"
    ),
    known_revert!(
        GasKillerSDK::ObservationMismatch,
        "something the trace observed has changed since it ran (a call's result, a balance, a \
         code hash or a created address); request a fresh payload"
    ),
    known_revert!(
        GasKillerSDK::MalformedOp,
        "a CALL or CREATE update isn't in the SDK v0.2.0 layout"
    ),
    known_revert!(
        GasKillerSDK::InsufficientCallGas,
        "the transaction's gas limit leaves too little for a CALL update's signed gas limit; \
         resend with more gas"
    ),
    known_revert!(
        GasKillerSDK::OutgoingValueExceeded,
        "the program sends out more ETH than the target's call policy allows"
    ),
    known_revert!(
        GasKillerSDK::SelfCall,
        "the program calls the target itself with a selector its call policy doesn't allow"
    ),
    known_revert!(
        GasKillerSDK::MalformedLogPayload,
        "an encoded LOG update is not shaped as the target's state-change handler expects"
    ),
    known_revert!(
        GasKillerSDK::InvalidArguments,
        "the target rejected the call arguments"
    ),
    known_revert!(
        GasKillerSDK::RevertingContext,
        "a CALL or NESTED update replayed from the storage updates reverted inside its callee"
    ),
    known_revert!(
        GasKillerSDK::DeploymentFailed,
        "a CREATE or CREATE2 replayed from the storage updates failed"
    ),
    known_revert!(
        GasKillerSDK::ReentrantTransition,
        "the target is already inside a tracked transition, so verifyAndUpdate cannot be entered"
    ),
    known_revert!(
        GasKillerSDK::EmptyBatch,
        "the round produced no state updates to apply"
    ),
    known_revert!(
        GasKillerSDK::BlockStaleMeasureOverflow,
        "the target's configured blockStaleMeasure overflows when added to the reference block"
    ),
    known_revert!(
        GasKillerSDK::NotApproved,
        "a nested callee found no live quorum approval for the tree's root in its schnorrRegistry; \
         every contract in the tree must share the root's registry"
    ),
    known_revert!(
        GasKillerSDK::LeafMismatch,
        "a nested callee's recomputed leaf differs from the one the tree signed for it: usually \
         another transition on the callee has moved its transition index since it was traced"
    ),
    known_revert!(
        GasKillerSDK::NotPendingChild,
        "a nested frame was applied by a caller that was not replaying the NESTED op for it"
    ),
    known_revert!(
        GasKillerSDK::NestedNotApplied,
        "a NESTED update's call succeeded without the callee acknowledging its frame; the callee \
         has no code or no longer runs a GasKillerSDK with nested settlement"
    ),
    known_revert!(
        GasKillerSDK::NotTreeMember,
        "the root frame's leaf is not in the signed tree: the tree was settled with a msg.value \
         other than the payload's value, on a chain other than the one it was signed for, or on \
         a root built from an SDK before v0.2.0, whose leaf doesn't bind the chain id"
    ),
    known_revert!(
        GasKillerSDK::NestedOutsideTree,
        "a NESTED update appeared in a program settled outside a nested tree"
    ),
    known_revert!(
        GasKillerSDK::MissingWitness,
        "a NESTED update had no child witness left to apply"
    ),
    known_revert!(
        GasKillerSDK::UnconsumedWitnesses,
        "a frame was handed more child witnesses than its NESTED updates applied"
    ),
    known_revert!(
        ISchnorrStakeRegistry::ApprovalExpired,
        "the nested tree's signed expiry block has passed; request a fresh payload"
    ),
    known_revert!(
        ISchnorrStakeRegistry::InvalidExpiryProof,
        "the expiry block is not the one signed into the tree"
    ),
    known_revert!(
        ISchnorrStakeRegistry::InvalidApprovalSignature,
        "the aggregate Schnorr signature does not verify the tree's root against the root \
         contract's schnorrRegistry at the reference block"
    ),
];

/// The revert behind a `verifyAndUpdate` that cannot execute, rendered for an operator log line
/// and the client-visible task error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadRevert(Bytes);

impl PayloadRevert {
    /// Extracts the revert behind a failed contract call, or `None` when the call never reached
    /// execution.
    ///
    /// The distinction is what makes the estimate usable as a landability check: a transport
    /// failure, timeout, or rate-limit rejection says nothing about whether the call would have
    /// succeeded, so only an error the node produced by executing the call qualifies. Reverts that
    /// carry no return data are still reverts, and are recognised from the node's error response
    /// rather than from data it did not send.
    pub fn from_call_error(err: &alloy::contract::Error) -> Option<Self> {
        if let Some(data) = err.as_revert_data() {
            return Some(Self(data));
        }

        let alloy::contract::Error::TransportError(transport) = err else {
            return None;
        };
        let response = transport.as_error_resp()?;
        if !reports_execution_revert(response) {
            return None;
        }
        // `as_revert_data` reads the payload only when the node's message contains a lowercase
        // "revert", so a client that capitalises its wording arrives here with revert data still
        // attached. Reading it again is what keeps the selector — the entire diagnostic value of
        // this path — from being dropped on precisely the non-standard clients the message check
        // exists to serve.
        Some(Self(revert_data(response).unwrap_or_default()))
    }

    /// Raw revert data as the node returned it. Empty when the call reverted without a reason.
    pub fn data(&self) -> &Bytes {
        &self.0
    }

    /// The table entry for this revert's selector, if the router knows it.
    fn known(&self) -> Option<&'static KnownRevert> {
        let selector: [u8; 4] = self.0.get(..4)?.try_into().ok()?;
        KNOWN_REVERTS
            .iter()
            .find(|known| known.selector.0 == selector)
    }
}

impl fmt::Display for PayloadRevert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("reverted without reason data");
        }
        if let Some(known) = self.known() {
            write!(
                f,
                "{} ({}): {}",
                known.signature,
                hex::encode_prefixed(&self.0[..4]),
                known.cause
            )?;
            // A nested callee's own revert (NotApproved, LeafMismatch, ...) only ever reaches
            // the root wrapped here, so its cause is the one worth reporting.
            if let Ok(wrapped) = GasKillerSDK::RevertingContext::abi_decode(&self.0) {
                write!(
                    f,
                    "; update {} called {}: {}",
                    wrapped.index,
                    wrapped.target,
                    PayloadRevert(wrapped.revertData)
                )?;
            }
            return Ok(());
        }
        // `require(cond, "reason")` and compiler-inserted panics are the two standard-encoded
        // reverts; the raw data is all there is to report for anything else.
        if let Ok(standard) = GenericContractError::abi_decode(&self.0) {
            return write!(f, "{standard}");
        }
        if self.0.len() > MAX_RENDERED_REVERT_BYTES {
            return write!(
                f,
                "unrecognised revert data {}… ({} bytes)",
                hex::encode_prefixed(&self.0[..MAX_RENDERED_REVERT_BYTES]),
                self.0.len()
            );
        }
        write!(
            f,
            "unrecognised revert data {}",
            hex::encode_prefixed(&self.0)
        )
    }
}

/// Whether a JSON-RPC error response describes a call that executed and reverted, as opposed to
/// one the node refused before executing.
fn reports_execution_revert(response: &ErrorPayload) -> bool {
    if response.code == EXECUTION_REVERTED_CODE {
        return true;
    }
    let message = response.message.to_lowercase();
    EXECUTION_REVERT_MESSAGES
        .iter()
        .any(|phrase| message.contains(phrase))
}

/// Pulls the revert payload out of a node's error `data`, which clients send either as a hex
/// string or wrapped in an object nesting the real payload under a further `data`.
///
/// Keyed on the field name rather than taking the first string in the structure that parses as
/// hex, because sibling fields are not reliably unparseable: an empty string decodes to empty
/// bytes and a stringified number is valid hex, so a first-match scan can report a neighbouring
/// field as the payload, or stop on one and drop the payload entirely. Only a non-empty decode
/// counts for the same reason — an empty one carries no more information than finding nothing, and
/// the caller already renders a missing payload as a revert without a reason.
fn revert_data(response: &ErrorPayload) -> Option<Bytes> {
    fn decoded(encoded: &str) -> Option<Bytes> {
        encoded
            .parse::<Bytes>()
            .ok()
            .filter(|data| !data.is_empty())
    }

    /// Follows `data` down through however many objects a client wraps the payload in.
    fn keyed(value: &serde_json::Value) -> Option<Bytes> {
        match value {
            serde_json::Value::String(encoded) => decoded(encoded),
            serde_json::Value::Object(fields) => keyed(fields.get("data")?),
            _ => None,
        }
    }

    /// Last resort for a client that names the field something else: any hex string anywhere in
    /// the structure. Only reached once the keyed lookup has found nothing.
    fn scan(value: &serde_json::Value) -> Option<Bytes> {
        match value {
            serde_json::Value::String(encoded) => decoded(encoded),
            serde_json::Value::Object(fields) => fields.values().find_map(scan),
            _ => None,
        }
    }

    let data = response.try_data_as::<serde_json::Value>()?.ok()?;
    keyed(&data).or_else(|| scan(&data))
}

/// Builds the contract error a node returns for a call that executed and reverted, with `data` as
/// the hex revert payload (`None` for a bare `revert()`).
///
/// Test-only: in production these only ever arrive from a provider, and both this module and the
/// executor need to drive the estimation path without a chain.
#[cfg(test)]
pub(crate) fn execution_reverted(data: Option<&str>) -> alloy::contract::Error {
    rpc_error_with_data(
        EXECUTION_REVERTED_CODE,
        "execution reverted",
        data.map(|d| format!("\"{d}\"")),
    )
}

/// Builds a JSON-RPC error response with no revert payload, for the failures that never reach
/// execution. Test-only, as with [`execution_reverted`].
#[cfg(test)]
pub(crate) fn rpc_error(code: i64, message: &'static str) -> alloy::contract::Error {
    rpc_error_with_data(code, message, None)
}

/// `data` is raw JSON, so a test can queue the bare hex string most clients send or the object
/// some of them nest it in. Test-only, as with [`execution_reverted`].
#[cfg(test)]
fn rpc_error_with_data(
    code: i64,
    message: &'static str,
    data: Option<String>,
) -> alloy::contract::Error {
    use alloy::transports::RpcError;
    use serde_json::value::RawValue;

    alloy::contract::Error::TransportError(RpcError::ErrorResp(ErrorPayload {
        code,
        message: message.into(),
        data: data.map(|d| RawValue::from_string(d).unwrap()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::sol_types::Revert;
    use alloy::transports::TransportErrorKind;
    use alloy_primitives::{Address, U256};

    fn revert(data: &str) -> PayloadRevert {
        PayloadRevert(Bytes::from(
            hex::decode(data).expect("test revert data should be hex"),
        ))
    }

    // Every error the committed SDK ABI declares must have a cause. The generated bindings make a
    // renamed, removed, or retyped error a compile failure, but an error *added* upstream would
    // otherwise pass unnoticed and reach clients as raw revert data — which is the outcome this
    // module exists to avoid. Reading the ABI directly is the only check that sees additions.
    #[test]
    fn every_error_the_sdk_declares_has_a_cause() {
        let declared = serde_json::from_str::<alloy_json_abi::ContractObject>(
            gas_killer_common::bindings::GAS_KILLER_SDK_ABI,
        )
        .expect("the committed ABI should parse")
        .abi
        .expect("the committed ABI should carry an abi section");

        for error in declared.errors.values().flatten() {
            let selector = FixedBytes::new(error.selector().0);
            assert!(
                KNOWN_REVERTS.iter().any(|known| known.selector == selector),
                "{} ({selector}) is declared in the committed ABI but has no cause in \
                 KNOWN_REVERTS; add an entry so a client sees the reason instead of raw revert \
                 data",
                error.signature(),
            );
        }
    }

    // A second table entry for an already-listed selector would be dead: the lookup takes the
    // first match, so a duplicate silently shadows whichever cause was written second.
    #[test]
    fn every_known_selector_appears_once() {
        for (i, entry) in KNOWN_REVERTS.iter().enumerate() {
            let duplicate = KNOWN_REVERTS
                .iter()
                .skip(i + 1)
                .find(|other| other.selector == entry.selector);
            assert!(
                duplicate.is_none(),
                "{} shares a selector with {}",
                entry.signature,
                duplicate.map(|d| d.signature).unwrap_or_default()
            );
        }
    }

    // The selector a mis-wired integrator target produces. It must name the error and point at
    // the configuration that causes it, since the selector alone tells them nothing.
    #[test]
    fn misconfigured_registry_is_named_and_explained() {
        let rendered = revert("0x68477238").to_string();
        assert!(rendered.contains("InvalidQuorumSignature()"), "{rendered}");
        assert!(rendered.contains("0x68477238"), "{rendered}");
        assert!(rendered.contains("schnorrRegistry"), "{rendered}");
    }

    // Selectors are derived from the `sol!` declarations, so this pins the derivation itself
    // against an independently computed value rather than re-asserting the table.
    #[test]
    fn table_selectors_match_the_solidity_signatures() {
        let entry = revert("0x68477238")
            .known()
            .expect("InvalidQuorumSignature should be a known selector");
        assert_eq!(entry.signature, "InvalidQuorumSignature()");
        assert_eq!(entry.selector, FixedBytes::new([0x68, 0x47, 0x72, 0x38]));
    }

    #[test]
    fn sdk_preflight_selectors_are_recognised() {
        // StaleBlockNumber() and InvalidTransitionIndex(): the two reverts a payload that sat too
        // long, or was overtaken by another transition, produces.
        assert!(
            revert("0x305c3e93")
                .to_string()
                .contains("StaleBlockNumber()")
        );
        assert!(
            revert("0x7376e0a2")
                .to_string()
                .contains("InvalidTransitionIndex()")
        );
    }

    #[test]
    fn a_revert_without_reason_data_says_so() {
        assert_eq!(
            PayloadRevert(Bytes::new()).to_string(),
            "reverted without reason data"
        );
    }

    // A `require(cond, "reason")` in the target's own code is standard-encoded rather than a
    // custom error, so the string is worth surfacing verbatim.
    #[test]
    fn a_require_string_is_surfaced() {
        let encoded = Bytes::from(Revert::from("vault is paused").abi_encode());
        assert!(
            PayloadRevert(encoded)
                .to_string()
                .contains("vault is paused"),
            "the revert string should reach the message"
        );
    }

    // A nested callee's revert reaches the root wrapped in RevertingContext; the message must
    // carry the callee's own cause, not just that a call reverted.
    #[test]
    fn a_wrapped_callee_revert_is_unwrapped() {
        let callee = Address::repeat_byte(0xbb);
        let wrapped = GasKillerSDK::RevertingContext {
            index: U256::from(2),
            target: callee,
            revertData: GasKillerSDK::NotApproved {
                root: FixedBytes::ZERO,
            }
            .abi_encode()
            .into(),
            callargs: Bytes::new(),
        };
        let rendered = PayloadRevert(wrapped.abi_encode().into()).to_string();
        assert!(rendered.starts_with("RevertingContext("), "{rendered}");
        assert!(
            rendered.contains(&format!("update 2 called {callee}: NotApproved")),
            "{rendered}"
        );
        assert!(rendered.contains("NotApproved(bytes32)"), "{rendered}");
        assert!(rendered.contains("schnorrRegistry"), "{rendered}");
    }

    #[test]
    fn a_callee_that_reverted_without_data_says_so() {
        let wrapped = GasKillerSDK::RevertingContext {
            index: U256::ZERO,
            target: Address::ZERO,
            revertData: Bytes::new(),
            callargs: Bytes::new(),
        };
        let rendered = PayloadRevert(wrapped.abi_encode().into()).to_string();
        assert!(
            rendered.ends_with(": reverted without reason data"),
            "{rendered}"
        );
    }

    #[test]
    fn an_unrecognised_selector_reports_its_raw_data() {
        assert_eq!(
            revert("0xdeadbeef").to_string(),
            "unrecognised revert data 0xdeadbeef"
        );
    }

    // Errors carrying `bytes` arguments can be arbitrarily large, and the rendering ends up in a
    // log line and a client-visible task error.
    #[test]
    fn oversized_unrecognised_data_is_truncated() {
        let mut data = vec![0xde, 0xad, 0xbe, 0xef];
        data.extend(std::iter::repeat_n(0xab, 200));
        let rendered = PayloadRevert(Bytes::from(data)).to_string();
        assert!(rendered.contains("(204 bytes)"), "{rendered}");
        assert!(
            rendered.len() < 120,
            "rendering should stay short: {rendered}"
        );
    }

    #[test]
    fn a_revert_response_carries_its_data_through() {
        let revert = PayloadRevert::from_call_error(&execution_reverted(Some("0x68477238")))
            .expect("an execution revert should be classified as a revert");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
    }

    // A bare `revert()` returns no data, but the call still executed and still failed, so the
    // payload is still unsubmittable.
    #[test]
    fn a_revert_response_without_data_is_still_a_revert() {
        let revert = PayloadRevert::from_call_error(&execution_reverted(None))
            .expect("a data-less execution revert should still be classified as a revert");
        assert!(revert.data().is_empty());
    }

    // Not every client uses code 3; a recognised phrase is the fallback signal.
    #[test]
    fn a_revert_reported_under_a_client_specific_code_is_recognised() {
        assert!(PayloadRevert::from_call_error(&rpc_error(-32000, "execution reverted")).is_some());
        assert!(
            PayloadRevert::from_call_error(&rpc_error(
                -32000,
                "VM Exception while processing transaction: reverted with reason string 'paused'"
            ))
            .is_some()
        );
    }

    // The phrase list exists so the bare word cannot carry a classification on its own: a
    // rejection that never executed must keep the fallback estimate, however it is worded.
    #[test]
    fn the_bare_word_revert_does_not_make_an_error_a_revert() {
        assert!(
            PayloadRevert::from_call_error(&rpc_error(
                -32000,
                "cannot revert to an archived state"
            ))
            .is_none()
        );
    }

    // `as_revert_data` only reads the payload when the message contains a lowercase "revert", so a
    // client that capitalises its wording would otherwise be reported as a data-less revert with
    // the selector sitting unread in the response.
    #[test]
    fn revert_data_survives_a_capitalised_message() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            Some("\"0x68477238\"".to_string()),
        ))
        .expect("a capitalised revert message should still classify as a revert");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
        assert!(
            revert.to_string().contains("InvalidQuorumSignature()"),
            "the recovered selector should still be named: {revert}"
        );
    }

    // Some clients wrap the payload in an object alongside the message rather than sending the hex
    // string directly.
    #[test]
    fn revert_data_is_recovered_from_a_nested_data_object() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            Some(r#"{"message":"execution reverted","data":"0x68477238"}"#.to_string()),
        ))
        .expect("a nested revert payload should still classify as a revert");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
    }

    // Sibling fields are not reliably unparseable: a stringified number is valid hex, so a scan
    // that takes the first match can report a neighbour as the revert payload.
    #[test]
    fn revert_data_comes_from_the_data_field_not_a_sibling() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            Some(r#"{"gasUsed":"1234","data":"0x68477238"}"#.to_string()),
        ))
        .expect("a keyed revert payload should classify as a revert");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
    }

    // An empty string decodes to empty bytes, so a scan would stop on one and report a revert with
    // no reason while the selector sat unread in the next field.
    #[test]
    fn an_empty_sibling_field_does_not_mask_the_revert_data() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            Some(r#"{"cause":"","data":"0x68477238"}"#.to_string()),
        ))
        .expect("an empty sibling should not stop the lookup");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
        assert!(
            revert.to_string().contains("InvalidQuorumSignature()"),
            "{revert}"
        );
    }

    // Clients that wrap the payload under some other field name still get read, once the keyed
    // lookup has come up empty.
    #[test]
    fn revert_data_is_found_under_an_unconventional_field_name() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            Some(r#"{"originalError":{"revertData":"0x68477238"}}"#.to_string()),
        ))
        .expect("an unconventionally named payload should still be found");
        assert_eq!(revert.data().as_ref(), [0x68, 0x47, 0x72, 0x38]);
    }

    // A client that reports a revert without data must still be classified as a revert; there is
    // simply nothing to name.
    #[test]
    fn a_capitalised_message_without_data_stays_a_data_less_revert() {
        let revert = PayloadRevert::from_call_error(&rpc_error_with_data(
            EXECUTION_REVERTED_CODE,
            "Reverted",
            None,
        ))
        .expect("a data-less revert should still classify as a revert");
        assert!(revert.data().is_empty());
        assert_eq!(revert.to_string(), "reverted without reason data");
    }

    // Estimation refusing before it executes says nothing about whether the call would land, so
    // these must not be mistaken for reverts — the payload keeps its fallback estimate instead.
    #[test]
    fn errors_raised_before_execution_are_not_reverts() {
        assert!(
            PayloadRevert::from_call_error(&rpc_error(
                -32000,
                "gas required exceeds allowance (30000000)"
            ))
            .is_none()
        );
        assert!(
            PayloadRevert::from_call_error(&rpc_error(-32005, "rate limit exceeded")).is_none()
        );
    }

    #[test]
    fn a_transport_failure_is_not_a_revert() {
        let err = alloy::contract::Error::TransportError(TransportErrorKind::custom_str(
            "connection reset by peer",
        ));
        assert!(PayloadRevert::from_call_error(&err).is_none());
    }
}
