//! Wire types for the user-executable payload flow.
//!
//! When an aggregation round completes, the router persists the round as a [`TaskBundle`] — the
//! structured `verifyAndUpdate` argument components — and renders a [`PayloadView`], a
//! ready-to-sign transaction request the user submits themselves. The bundle is the durable
//! unit: the payload is one rendering of it, so the retained on-chain broadcast path (future
//! auto-execute / AA tier) can consume the same bundle to submit the transaction directly.

use std::collections::BTreeSet;

use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256};
use serde::{Deserialize, Serialize};

use crate::task_data::TraceGas;

/// A ready-to-sign transaction request returned by `GET /tasks/{id}` once a task is ready.
///
/// The caller signs and submits it as-is. `to` and `value` are server-controlled rather than
/// bare `verifyAndUpdate` calldata, so introducing an on-chain protocol fee (a payable target or
/// a routing entrypoint) changes the server output, never the integrator's client code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PayloadView {
    /// Contract the transaction is sent to (the gas-killer target in beta).
    #[schema(value_type = crate::openapi::Address)]
    pub to: Address,
    /// Full ABI-encoded `verifyAndUpdate` calldata (selector + arguments).
    #[schema(value_type = crate::openapi::HexBytes)]
    pub data: Bytes,
    /// Wei sent with the transaction: the task's own `value`, so a call that brought ETH in settles
    /// with it (`verifyAndUpdate` is payable, and the signed digest binds the value). Zero for a
    /// task sent with none.
    #[schema(value_type = crate::openapi::HexUint256)]
    pub value: U256,
    /// Numeric EVM chain id the transaction must be submitted to.
    #[schema(example = 11155111)]
    pub chain_id: u64,
    /// `eth_estimateGas` result for the rendered call, provided as a submission hint.
    #[schema(example = 234000)]
    pub estimated_gas: u64,
    /// Last block for which the payload is accepted on-chain; past it the caller re-requests.
    #[schema(example = 22345678)]
    pub valid_until_block: u64,
}

/// Quorum proof carried by a [`TaskBundle`], tagged by the scheme that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scheme", rename_all = "snake_case")]
pub enum BundleProof {
    /// Aggregate-Schnorr proof.
    Schnorr {
        /// Aggregate signature scalar.
        s: U256,
        /// Aggregate nonce commitment address.
        r_addr: Address,
        /// Non-signing operator addresses, strictly ascending.
        non_signers: Vec<Address>,
    },
    /// A proof tagged with any other scheme, such as a stored BLS bundle. Read so the stored task
    /// still parses and expires on its passed validity window; never produced.
    #[serde(other)]
    Retired,
}

/// A completed aggregation round, persisted keyed by task id.
///
/// Holds every `verifyAndUpdate` argument component plus the chain, transition index, and
/// validity bound needed to render a [`PayloadView`] and to check freshness on read without
/// re-deriving anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskBundle {
    /// Quorum-signed payload hash. Kept for reference: `verifyAndUpdate` doesn't take it, since
    /// the contract rebuilds it from the other arguments.
    pub msg_hash: B256,
    /// Operator-set reference block the certificate is anchored to.
    pub reference_block_number: u32,
    /// State transition index this round advances.
    pub transition_index: u64,
    /// Gas-killer target contract.
    pub target_address: Address,
    /// Selector of the target function being optimized.
    pub target_function: FixedBytes<4>,
    /// The task's inputs commitment (`TransitionDigest.inputsHash`), signed inside `msg_hash`.
    /// Zero in bundles stored before SDK v0.3.0.
    #[serde(default)]
    pub inputs_hash: B256,
    /// EVMSketch storage updates to apply.
    pub storage_updates: Bytes,
    /// Numeric EVM chain id.
    pub chain_id: u64,
    /// Wei to send with the rendered transaction: the task's own `value`, which the signed digest
    /// binds, so the settlement must carry exactly this much.
    pub value: U256,
    /// Last block for which the rendered payload stays valid.
    pub valid_until_block: u64,
    /// Scheme-specific proof material.
    pub proof: BundleProof,
    /// Present when the round settles as a nested tree through `verifyAndUpdateTree`, in which
    /// case `msg_hash` is the tree's root and `storage_updates` the root frame's program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<NestedBundle>,
    /// For a tree, every contract whose transition counter settling it moves, target included:
    /// the locks its session held, which a restarted router re-takes until the payload lands.
    /// Can exceed the target and the frames, since a callee run natively moves its own counter.
    /// Empty for a flat round, whose locks go at render, and in bundles stored before it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pinned: BTreeSet<Address>,
    /// What the round traced, so the task can be re-executed exactly as the quorum ran it: the
    /// evidence a slashing check rests on. Absent in bundles stored before SDK v0.3.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceContext>,
}

/// The inputs a round's trace ran under that the task row doesn't keep.
///
/// The row keeps the call (`call_data`, `from_address`, `value`) and the block it was first
/// submitted at; a task re-anchored at head ran at a later block, and the anchor's hash, the
/// state encoding and the simulation profile all change the signed digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceContext {
    /// The block the call was traced against.
    pub block_height: u64,
    /// Its hash on the settling chain, signed through the digest's inputs commitment.
    pub block_hash: B256,
    /// `STATE_ENCODING` the round ran under, as configured (`legacy`, `canonical`, `prestate-net`).
    pub state_encoding: String,
    /// `GK_SIM_PROFILE` the round ran under (`chain`, `unbounded`).
    pub sim_profile: String,
    /// The gas limits the call was traced under, signed through the inputs commitment. Absent in
    /// bundles stored before the commitment bound them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gas: Option<TraceGas>,
    /// The nested expiry the call was traced as a tree under, when the round was announced for
    /// nested settlement. Set even when the tree came out as one frame and the round settled flat:
    /// its program is the frame tracer's, not the flat encoder's, so re-executing it needs the
    /// same trace. Absent for a round traced flat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_expiry: Option<u64>,
    /// The gas-analyzer revision the round ran ([`crate::config::GAS_ANALYZER_REV`]). Absent in
    /// bundles stored before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzer_rev: Option<String>,
    /// The nesting cost model a tree-traced round priced its frames with
    /// ([`crate::config::nesting_cost_model_label`]); absent for a round traced flat, which
    /// doesn't depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nesting_cost_model: Option<String>,
    /// The hash `block_height` had on the simulation endpoint the router traced on. Off the
    /// chain RPC a round doesn't check it against `block_hash` (a fork's never matches), so a
    /// slashing check can judge the round only when the two are equal. Absent in bundles stored
    /// before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traced_hash: Option<B256>,
}

impl TraceContext {
    /// The context of a task traced under this process's configuration.
    pub fn current(
        block_height: u64,
        block_hash: B256,
        gas: TraceGas,
        nested_expiry: Option<u64>,
    ) -> Self {
        Self {
            block_height,
            block_hash,
            gas: Some(gas),
            nested_expiry,
            analyzer_rev: Some(crate::config::GAS_ANALYZER_REV.to_owned()),
            nesting_cost_model: nested_expiry.map(|_| crate::config::nesting_cost_model_label()),
            state_encoding: crate::config::state_encoding_label(crate::config::state_encoding())
                .to_owned(),
            sim_profile: crate::config::sim_profile_label(crate::config::sim_profile()).to_owned(),
            traced_hash: None,
        }
    }

    /// Marks the round as traced as a tree under `expiry_block`, with the cost model that priced
    /// its frames: for a tree that came out as one frame, rendered on the flat path.
    pub fn traced_as_tree(&mut self, expiry_block: u64) {
        self.nested_expiry = Some(expiry_block);
        self.nesting_cost_model = Some(crate::config::nesting_cost_model_label());
    }
}

/// The tree-only arguments of `verifyAndUpdateTree`, plus the contracts the tree pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedBundle {
    /// Last block the tree may settle in, signed as the tree's expiry leaf.
    pub expiry_block: u64,
    pub expiry_proof: Vec<B256>,
    /// The root frame's membership proof.
    pub proof: Vec<B256>,
    /// `abi.encode(Witness)` for each child the root frame's NESTED ops apply, in order.
    pub children: Vec<Bytes>,
    /// Every frame's contract and the transition index it settles, root first.
    pub frames: Vec<NestedFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedFrame {
    pub contract: Address,
    pub transition_index: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> PayloadView {
        PayloadView {
            to: Address::from([0x11; 20]),
            data: Bytes::from(vec![0x93, 0xde, 0x45, 0x31, 0x01, 0x02]),
            value: U256::ZERO,
            chain_id: 1,
            estimated_gas: 234_000,
            valid_until_block: 22_345_678,
        }
    }

    #[test]
    fn payload_view_serde_round_trip_and_wire_shape() {
        let payload = sample_payload();
        let json = serde_json::to_value(&payload).unwrap();

        // `to`/`data`/`value` are 0x-hex strings; the scalars are plain JSON numbers. This is the
        // wire contract integrators depend on (matches the issue's payload example).
        assert_eq!(
            json["to"].as_str().unwrap(),
            "0x1111111111111111111111111111111111111111"
        );
        assert_eq!(json["data"].as_str().unwrap(), "0x93de45310102");
        assert_eq!(json["value"].as_str().unwrap(), "0x0");
        assert_eq!(json["chain_id"], 1);
        assert_eq!(json["estimated_gas"], 234_000);
        assert_eq!(json["valid_until_block"], 22_345_678u64);

        let decoded: PayloadView = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn a_stored_bls_bundle_still_parses_as_retired() {
        // A stored BLS bundle must reach its freshness check rather than fail to parse.
        let stored = r#"{
            "msg_hash": "0xabababababababababababababababababababababababababababababababab",
            "reference_block_number": 100,
            "transition_index": 7,
            "target_address": "0x2222222222222222222222222222222222222222",
            "target_function": "0xdeadbeef",
            "storage_updates": "0x010203",
            "chain_id": 31337,
            "value": "0x0",
            "valid_until_block": 150,
            "proof": {
                "scheme": "bls",
                "quorum_numbers": "0x00",
                "non_signer_stakes_and_signature": "0xffee"
            }
        }"#;

        let decoded: TaskBundle = serde_json::from_str(stored).unwrap();
        assert_eq!(decoded.proof, BundleProof::Retired);
        assert_eq!(decoded.valid_until_block, 150);
    }

    #[test]
    fn bundle_schnorr_round_trips_and_tags_scheme() {
        let bundle = TaskBundle {
            msg_hash: B256::from([0xcd; 32]),
            reference_block_number: 200,
            transition_index: 3,
            target_address: Address::from([0x33; 20]),
            target_function: FixedBytes::<4>::from([0x01, 0x02, 0x03, 0x04]),
            inputs_hash: Default::default(),
            storage_updates: Bytes::from(vec![0x09]),
            chain_id: 1,
            value: U256::ZERO,
            valid_until_block: 250,
            proof: BundleProof::Schnorr {
                s: U256::from(42u64),
                r_addr: Address::from([0x44; 20]),
                non_signers: vec![Address::from([0x55; 20]), Address::from([0x66; 20])],
            },
            nested: None,
            pinned: BTreeSet::from([Address::from([0x33; 20]), Address::from([0x77; 20])]),
            trace: Some(TraceContext {
                block_height: 1060,
                block_hash: B256::repeat_byte(0x44),
                state_encoding: "prestate-net".to_owned(),
                sim_profile: "chain".to_owned(),
                gas: Some(TraceGas {
                    gas_limit: 3_000_000,
                    block_gas_limit: 0,
                }),
                nested_expiry: None,
                analyzer_rev: Some("9da79cc".to_owned()),
                nesting_cost_model: None,
                traced_hash: Some(B256::repeat_byte(0x44)),
            }),
        };
        let json = serde_json::to_value(&bundle).unwrap();
        assert_eq!(json["proof"]["scheme"], "schnorr");

        let decoded: TaskBundle = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, bundle);
    }
}
