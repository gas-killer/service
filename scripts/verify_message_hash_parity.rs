//! Asserts that `GasKillerTaskData::build_payload_hash` is byte-identical to the deployed
//! contract's `getMessageHash` across a range of payload shapes, and to its
//! `getMessageHashWithValue` for value-bearing tasks. Both digests bind the chain id, which is
//! read from the RPC so the local digest is built for the same chain.
//!
//! Run against a chain with a GasKiller target contract deployed (the e2e stack deploys one).
//! Reads `HTTP_RPC` and the target address from `GAS_KILLER_TARGET_ADDRESS` (falling back to the
//! deployed-target key in `AVS_DEPLOYMENT_PATH`).
//!
//! Exits non-zero on any mismatch so the e2e workflow fails.

use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use alloy::providers::{Provider, ProviderBuilder};
use gas_killer_common::bindings::gaskillersdk::GasKillerSDK;
use gas_killer_common::{GasKillerTaskData, TraceGas};
use scripts::deployment::{TARGET_ADDRESS_KEY, target_address};
use std::env;
use std::fs;
use url::Url;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    dotenv::dotenv().ok();

    let rpc = env::var("HTTP_RPC").map_err(|_| "HTTP_RPC environment variable is required")?;
    let target_address = resolve_target_address()?;

    println!("Verifying message-hash parity against {target_address} via {rpc}");

    let provider = ProviderBuilder::new().connect_http(Url::parse(&rpc)?);

    let code = provider
        .get_code_at(target_address)
        .await
        .map_err(|e| format!("failed to read code at {target_address}: {e}"))?;
    if code.is_empty() {
        return Err(format!("target address {target_address} has no code deployed").into());
    }

    let chain_id = provider
        .get_chain_id()
        .await
        .map_err(|e| format!("failed to read the chain id: {e}"))?;
    let contract = GasKillerSDK::new(target_address, provider);

    let mut checked = 0usize;
    let mut mismatches = 0usize;

    for (transition_index, selector, storage_updates) in test_vectors() {
        let task_data = GasKillerTaskData {
            storage_updates: Bytes::from(storage_updates.clone()),
            transition_index,
            target_address,
            ..traced_inputs(&selector, transition_index, chain_id)
        };
        let onchain = contract
            .getMessageHash(
                U256::from(transition_index),
                FixedBytes::<4>::from(selector),
                task_data.inputs_hash(trace_gas(transition_index)),
                Bytes::from(storage_updates.clone()),
            )
            .call()
            .await
            .map_err(|e| format!("getMessageHash call failed: {e}"))?;

        let local = FixedBytes::<32>::from(
            task_data
                .build_payload_hash(&storage_updates, trace_gas(transition_index))
                .0,
        );

        checked += 1;
        if !report(
            transition_index,
            &selector,
            &storage_updates,
            U256::ZERO,
            local,
            onchain,
        ) {
            mismatches += 1;
        }
    }

    for ((transition_index, selector, storage_updates), value) in test_vectors()
        .into_iter()
        .zip(test_values().into_iter().cycle())
    {
        let task_data = GasKillerTaskData {
            storage_updates: Bytes::from(storage_updates.clone()),
            transition_index,
            target_address,
            value,
            ..traced_inputs(&selector, transition_index, chain_id)
        };
        let onchain = contract
            .getMessageHashWithValue(
                U256::from(transition_index),
                FixedBytes::<4>::from(selector),
                task_data.inputs_hash(trace_gas(transition_index)),
                Bytes::from(storage_updates.clone()),
                value,
            )
            .call()
            .await
            .map_err(|e| format!("getMessageHashWithValue call failed: {e}"))?;

        let local = FixedBytes::<32>::from(
            task_data
                .build_payload_hash(&storage_updates, trace_gas(transition_index))
                .0,
        );

        checked += 1;
        if !report(
            transition_index,
            &selector,
            &storage_updates,
            value,
            local,
            onchain,
        ) {
            mismatches += 1;
        }
    }

    if mismatches > 0 {
        return Err(format!(
            "{mismatches}/{checked} message-hash parity checks failed: local build_payload_hash diverges from the on-chain digest"
        )
        .into());
    }

    println!("✅ All {checked} message-hash parity checks passed");
    Ok(())
}

/// Prints one parity result and returns whether the local and on-chain digests match.
fn report(
    transition_index: u64,
    selector: &[u8; 4],
    storage_updates: &[u8],
    value: U256,
    local: FixedBytes<32>,
    onchain: FixedBytes<32>,
) -> bool {
    let matched = local == onchain;
    if matched {
        println!(
            "  ok    ti={transition_index:<20} selector=0x{} len={:<4} value={value} hash={local}",
            hex_selector(selector),
            storage_updates.len(),
        );
    } else {
        eprintln!(
            "  FAIL  ti={transition_index:<20} selector=0x{} len={:<4} value={value}\n        local   = {local}\n        onchain = {onchain}",
            hex_selector(selector),
            storage_updates.len(),
        );
    }
    matched
}

/// Resolves the target contract address from `GAS_KILLER_TARGET_ADDRESS`, falling back to the
/// deployed-target key of the deployment JSON at `AVS_DEPLOYMENT_PATH`.
fn resolve_target_address() -> Result<Address, BoxError> {
    if let Ok(addr) = env::var("GAS_KILLER_TARGET_ADDRESS")
        && !addr.is_empty()
    {
        return Ok(addr.parse()?);
    }

    let path = env::var("AVS_DEPLOYMENT_PATH").map_err(
        |_| "set GAS_KILLER_TARGET_ADDRESS or AVS_DEPLOYMENT_PATH to locate the target contract",
    )?;
    let content = fs::read_to_string(&path).map_err(|e| format!("failed to read {path}: {e}"))?;
    let deployment: serde_json::Value = serde_json::from_str(&content)?;
    let addr = target_address(&deployment).ok_or_else(|| {
        format!("addresses.{TARGET_ADDRESS_KEY} not found in the deployment JSON at {path}")
    })?;
    Ok(addr.parse()?)
}

/// Deterministic traced inputs (caller, anchor block, calldata) per vector, so every check also
/// covers the inputs commitment the digest binds since SDK v0.3.0; [`trace_gas`] supplies the
/// rest of its preimage.
fn traced_inputs(selector: &[u8; 4], transition_index: u64, chain_id: u64) -> GasKillerTaskData {
    let mut call_data = selector.to_vec();
    call_data.extend_from_slice(&U256::from(transition_index).to_be_bytes::<32>());
    GasKillerTaskData {
        call_data,
        from_address: Address::repeat_byte(0xca),
        block_height: 1_000 + transition_index,
        block_hash: alloy::primitives::keccak256(transition_index.to_be_bytes()),
        chain_id,
        ..Default::default()
    }
}

/// Gas limits for vector `transition_index`, varied so the parity covers the inputs commitment's
/// gas words: a block gas limit only on odd indexes, as an `Unbounded` profile pins one.
fn trace_gas(transition_index: u64) -> TraceGas {
    TraceGas {
        gas_limit: 3_000_000 + transition_index,
        block_gas_limit: if transition_index % 2 == 1 {
            1 << 40
        } else {
            0
        },
    }
}

/// `(transition_index, function_selector, storage_updates)` vectors spanning the dynamic-bytes
/// padding boundaries (0, sub-word, exactly one word, word+1, multi-word) and selector/index edges.
fn test_vectors() -> Vec<(u64, [u8; 4], Vec<u8>)> {
    let selectors = [
        [0x00, 0x00, 0x00, 0x00],
        [0x12, 0x34, 0x56, 0x78],
        [0xde, 0xad, 0xbe, 0xef],
        [0xff, 0xff, 0xff, 0xff],
    ];
    let lengths = [0usize, 1, 4, 31, 32, 33, 64, 100];
    let indices = [0u64, 1, 7, 1_000_000, u64::MAX];

    let mut vectors = Vec::new();
    for (i, len) in lengths.iter().enumerate() {
        let selector = selectors[i % selectors.len()];
        let transition_index = indices[i % indices.len()];
        let storage_updates = (0..*len)
            .map(|b| (b as u8).wrapping_mul(7).wrapping_add(1))
            .collect();
        vectors.push((transition_index, selector, storage_updates));
    }
    vectors
}

/// Non-zero `msg.value`s for the value-bearing checks: one wei, one ether, and the largest
/// value the word can hold.
fn test_values() -> Vec<U256> {
    vec![
        U256::from(1u64),
        U256::from(10u64).pow(U256::from(18u64)),
        U256::MAX,
    ]
}

fn hex_selector(selector: &[u8; 4]) -> String {
    selector.iter().map(|b| format!("{b:02x}")).collect()
}
