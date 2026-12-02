//! Task data types for the Gas Killer AVS

use alloy::primitives::FixedBytes;
use alloy::sol_types::SolValue;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use anyhow::Result;
use bytes::{Buf, BufMut};
use commonware_codec::{EncodeSize, Read, ReadExt, Write};
use commonware_cryptography::sha256::Digest;
use commonware_cryptography::{Hasher, Sha256};
use gas_analyzer::TracedInputs;
use serde::{Deserialize, Serialize};
use tracing::debug;

/// The gas limits a task's call was traced under: the part of solidity-sdk's `inputsHash`
/// preimage the task doesn't carry.
///
/// gas-analyzer resolves them while tracing (the profile's pinned limits, else the most one
/// transaction may use at the anchor block) and reports them in its `TracedInputs`, so each party
/// takes them from its own trace ([`GasKillerTaskData::trace_gas`]) rather than from the router.
/// Parties that traced under different limits sign different digests, and no quorum forms.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TraceGas {
    /// The transaction gas limit; never zero for a real trace.
    pub gas_limit: u64,
    /// The block gas limit, or zero for the anchor block's own.
    pub block_gas_limit: u64,
}

/// A trace on the chain RPC saw another hash at the task's anchor height than the task names:
/// the block was reorged between the two reads, or (behind a load balancer) the trace landed on a
/// backend still on another fork. Transient: a retry may see the hashes agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorMoved {
    pub block_height: u64,
    /// The hash the trace saw.
    pub traced: B256,
    /// The hash the task names.
    pub task: B256,
}

impl std::fmt::Display for AnchorMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "block {} is at {} on the chain RPC the trace ran on, not the task's {}; it was \
             reorged between the two reads, or the RPC's backends disagree",
            self.block_height, self.traced, self.task
        )
    }
}

impl std::error::Error for AnchorMoved {}

/// Whether `error` is, or was caused by, an [`AnchorMoved`].
pub fn anchor_moved(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<AnchorMoved>())
}

/// Task data specific to the gas killer use case
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GasKillerTaskData {
    /// Encoded storage updates to be applied.
    ///
    /// `Bytes` is `Arc`-backed, so cloning the task data through the router hot path
    /// (creator → `current_task` → executor) is a reference-count bump.
    pub storage_updates: Bytes,
    /// Index of the state transition
    pub transition_index: u64,
    /// Target contract address for function call
    pub target_address: Address,
    /// Call data for the transaction (includes function selector + parameters)
    pub call_data: Vec<u8>,
    /// Sender address for the transaction
    pub from_address: Address,
    /// ETH value to send with the transaction
    pub value: U256,
    /// Block height at which storage_updates were computed (for deterministic validation)
    pub block_height: u64,
    /// Hash of the block at `block_height` on the settling chain. Signed through
    /// [`Self::inputs_hash`], so a slasher re-executing the task can tell a reorged anchor from
    /// a wrong trace. Zero only before the router has resolved the task.
    pub block_hash: B256,
    /// Actual EVM chain ID (e.g. 1 = Ethereum mainnet, 100 = Gnosis, 31337 = Anvil local)
    pub chain_id: u64,
}

/// Maximum calldata size for a single EVM transaction (128 KB)
/// This is the limit enforced by Geth's txpool (txMaxSize = 4 * txSlotSize).
/// See: https://github.com/ethereum/go-ethereum/blob/master/core/txpool/legacypool/legacypool.go
pub const MAX_EVM_TX_CALLDATA_SIZE: usize = 128 * 1024;

impl GasKillerTaskData {
    /// Extracts the function selector (first 4 bytes) from call_data
    pub fn function_selector(&self) -> FixedBytes<4> {
        if self.call_data.len() >= 4 {
            FixedBytes::from_slice(&self.call_data[0..4])
        } else {
            FixedBytes::ZERO
        }
    }

    /// Validates that the task data is within EVM transaction limits.
    ///
    /// Call this before encoding to get a proper error instead of a panic.
    ///
    /// # Errors
    /// Returns an error if combined call_data + storage_updates exceeds
    /// the EVM transaction calldata limit (128 KB).
    pub fn validate(&self) -> Result<()> {
        let combined_size = self
            .call_data
            .len()
            .saturating_add(self.storage_updates.len());
        if combined_size > MAX_EVM_TX_CALLDATA_SIZE {
            return Err(anyhow::anyhow!(
                "combined call_data ({} bytes) + storage_updates ({} bytes) = {} bytes exceeds EVM transaction calldata limit ({} bytes / 128 KB)",
                self.call_data.len(),
                self.storage_updates.len(),
                combined_size,
                MAX_EVM_TX_CALLDATA_SIZE
            ));
        }
        Ok(())
    }

    /// The commitment to the traced inputs the quorum signs inside the digest, solidity-sdk
    /// v0.3.0's `TransitionDigest.inputsHash`:
    /// `keccak256(abi.encode(from_address, block_height, block_hash, keccak256(call_data),
    /// gas.gas_limit, gas.block_gas_limit, authorizationsHash))`.
    ///
    /// `gas` is what the call was traced under (see [`TraceGas`]). `authorizationsHash` is always
    /// zero: a task never carries EIP-7702 authorizations, so none are traced.
    pub fn inputs_hash(&self, gas: TraceGas) -> B256 {
        gas_analyzer::nested::inputs_hash(
            self.from_address,
            self.block_height,
            self.block_hash,
            keccak256(&self.call_data),
            gas.gas_limit,
            gas.block_gas_limit,
            B256::ZERO,
        )
    }

    /// The [`TraceGas`] of `inputs`, gas-analyzer's record of a trace of this task, after checking
    /// that the trace ran on exactly this task's call: its caller, calldata, value, chain and
    /// anchor block number. A mismatch there is deterministic, since every retry would trace the
    /// same call.
    ///
    /// `same_endpoint` says the trace ran on the chain RPC that `block_hash` was read from, in
    /// which case the trace's anchor hash must equal it too. A mismatch then is a reorg between
    /// the two reads, which a retry can see settle, so it is not deterministic. A separate
    /// simulation endpoint may be a fork whose hashes never match the chain's
    /// ([`crate::providers::sim_rpc_urls_from_env`]); there the chain-side hash is checked by
    /// [`crate::GasKillerValidator::check_anchor`] alone.
    pub fn trace_gas(&self, inputs: &TracedInputs, same_endpoint: bool) -> Result<TraceGas> {
        let mismatch = |what: &str| {
            Err(crate::validator::deterministic(format!(
                "the trace ran with a different {what} than the task names"
            )))
        };
        if inputs.caller != self.from_address {
            return mismatch("caller");
        }
        if inputs.calldata.as_ref() != self.call_data.as_slice() {
            return mismatch("calldata");
        }
        if inputs.value != self.value {
            return mismatch("value");
        }
        // A simulation fork must report the chain's own id: under another, `CHAINID` reads
        // differently in the trace, and a nested tree's leaves would bind the wrong chain.
        if inputs.chain_id != self.chain_id {
            return Err(crate::validator::deterministic(format!(
                "the trace ran on chain id {}, the task's chain is {}; a simulation fork must be \
                 started with the chain's own id (e.g. anvil --chain-id {})",
                inputs.chain_id, self.chain_id, self.chain_id
            )));
        }
        if inputs.anchor_block_number != self.block_height {
            return mismatch("anchor block");
        }
        if same_endpoint && inputs.anchor_block_hash != self.block_hash {
            return Err(AnchorMoved {
                block_height: self.block_height,
                traced: inputs.anchor_block_hash,
                task: self.block_hash,
            }
            .into());
        }
        if !inputs.authorizations.is_empty() {
            return mismatch("authorization list");
        }
        Ok(TraceGas {
            gas_limit: inputs.gas_limit,
            block_gas_limit: inputs.block_gas_limit,
        })
    }

    /// Builds the payload hash for this task from the given storage updates.
    ///
    /// Matches the digest `GasKillerSDK` v0.3.0 rebuilds in `verifyAndUpdate` (returned by
    /// `getMessageHashWithValue`, and by `getMessageHash` for a zero-value task). The chain id
    /// stops a signature from settling on another chain, the task's `value` is bound in, so a
    /// contract credits inbound ETH only when it actually arrives, and [`Self::inputs_hash`]
    /// commits the quorum to the call it traced, so a wrong transition can be slashed:
    ///
    /// ```solidity
    /// // value == 0
    /// sha256(abi.encode(VERSION, transitionIndex, block.chainid, address(this), targetFunction, inputsHash, storageUpdates))
    /// // value != 0
    /// sha256(abi.encode(VERSION, transitionIndex, block.chainid, address(this), targetFunction, inputsHash, storageUpdates, value))
    /// ```
    ///
    /// `VERSION` is `TransitionDigest.VERSION`
    /// ([`gas_analyzer::nested::TRANSITION_DIGEST_VERSION`]). It keeps a v0.3.0 digest from ever
    /// matching a v0.2.0 one, whose with-value head is as long as the no-value head would be
    /// without it.
    ///
    /// `storage_updates` and `gas` are separate arguments because each party takes them from its
    /// own trace: the validator hashes the storage updates it recomputes via EVMSketch, under the
    /// gas limits that trace resolved.
    pub fn build_payload_hash(&self, storage_updates: &[u8], gas: TraceGas) -> Digest {
        let selector = self.function_selector();

        if tracing::enabled!(tracing::Level::DEBUG) {
            // Debug: hash the full storage_updates so divergent inputs are detectable from logs.
            let mut storage_hasher = Sha256::new();
            storage_hasher.update(storage_updates);
            let storage_hash = storage_hasher.finalize();
            let storage_hash_hex: String = storage_hash
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect();

            debug!(
                transition_index = self.transition_index,
                target_address = %self.target_address,
                target_function = %selector,
                value = %self.value,
                chain_id = self.chain_id,
                block_height = self.block_height,
                block_hash = %self.block_hash,
                gas_limit = gas.gas_limit,
                block_gas_limit = gas.block_gas_limit,
                storage_updates_len = storage_updates.len(),
                storage_updates_hash = %storage_hash_hex,
                "build_payload_hash inputs"
            );
        }

        // Build flattened ABI encoding matching
        // abi.encode(VERSION, transitionIndex, block.chainid, address(this), selector,
        // inputsHash, storageUpdates[, value]).
        // Heads (32 bytes each)
        let head_version = gas_analyzer::nested::TRANSITION_DIGEST_VERSION;
        let head_transition = U256::from(self.transition_index).abi_encode();
        let head_chain_id = U256::from(self.chain_id).abi_encode();
        let head_address = self.target_address.abi_encode();
        let head_selector = selector.abi_encode();
        let head_inputs = self.inputs_hash(gas);
        // The dynamic bytes tail starts after the head: 7 words (0xe0), or 8 with the value (0x100)
        let head_words: u64 = if self.value.is_zero() { 7 } else { 8 };
        let head_offset = U256::from(32u64 * head_words).abi_encode();

        // Tail for dynamic bytes: length (u256) + data + padding
        let mut tail = Vec::with_capacity(32 + storage_updates.len() + 31);
        tail.extend_from_slice(&U256::from(storage_updates.len()).abi_encode());
        tail.extend_from_slice(storage_updates);
        let pad_len = (32 - (storage_updates.len() % 32)) % 32;
        if pad_len > 0 {
            tail.extend(std::iter::repeat_n(0u8, pad_len));
        }

        // Concatenate head and tail into final payload
        let mut payload = Vec::with_capacity(32 * head_words as usize + tail.len());
        payload.extend_from_slice(head_version.as_slice());
        payload.extend_from_slice(&head_transition);
        payload.extend_from_slice(&head_chain_id);
        payload.extend_from_slice(&head_address);
        payload.extend_from_slice(&head_selector);
        payload.extend_from_slice(head_inputs.as_slice());
        payload.extend_from_slice(&head_offset);
        if !self.value.is_zero() {
            payload.extend_from_slice(&self.value.abi_encode());
        }
        payload.extend_from_slice(&tail);

        let mut hasher = Sha256::new();
        hasher.update(&payload);
        let payload_hash = hasher.finalize();

        debug!("Built payload hash: {:?}", payload_hash);
        payload_hash
    }
}

impl Default for GasKillerTaskData {
    fn default() -> Self {
        Self {
            storage_updates: Bytes::new(),
            transition_index: 0,
            target_address: Address::ZERO,
            call_data: vec![],
            from_address: Address::ZERO,
            value: U256::ZERO,
            block_height: 0,
            block_hash: B256::ZERO,
            chain_id: 0,
        }
    }
}

impl Write for GasKillerTaskData {
    fn write(&self, buf: &mut impl BufMut) {
        // Note: The Write trait doesn't return Result, so we assert on invalid data.
        // Call validate() before encoding to get a proper error instead of a panic.
        let combined = self.storage_updates.len() + self.call_data.len();
        assert!(
            combined <= MAX_EVM_TX_CALLDATA_SIZE,
            "combined data size ({combined} bytes) exceeds EVM tx limit ({MAX_EVM_TX_CALLDATA_SIZE} bytes). \
             Call validate() before encoding to handle this gracefully."
        );

        // Write storage updates as length-prefixed bytes
        (self.storage_updates.len() as u32).write(buf);
        buf.put_slice(&self.storage_updates);

        // Write transition index as u64
        self.transition_index.write(buf);

        // Write target address as 20 bytes
        buf.put_slice(self.target_address.as_slice());

        // Write from address as 20 bytes
        buf.put_slice(self.from_address.as_slice());

        // Write value as 32 bytes (U256)
        buf.put_slice(&self.value.to_le_bytes::<32>());

        // Write call data as length-prefixed bytes
        (self.call_data.len() as u32).write(buf);
        buf.put_slice(&self.call_data);

        // Write block height as u64
        self.block_height.write(buf);

        // Write block hash as 32 bytes
        buf.put_slice(self.block_hash.as_slice());

        // Write chain_id as u64 (actual EVM chain ID, e.g. 1, 100, 31337)
        self.chain_id.write(buf);
    }
}

impl Read for GasKillerTaskData {
    type Cfg = ();

    fn read_cfg(buf: &mut impl Buf, _: &()) -> Result<Self, commonware_codec::Error> {
        // Read storage updates (u32 length prefix + bytes)
        let storage_updates_len = u32::read(buf)? as usize;
        if buf.remaining() < storage_updates_len {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut storage_updates = vec![0u8; storage_updates_len];
        buf.copy_to_slice(&mut storage_updates);

        // Read transition index (u64)
        let transition_index = u64::read(buf)?;

        // Read target address (20 bytes)
        if buf.remaining() < 20 {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut address_bytes = [0u8; 20];
        buf.copy_to_slice(&mut address_bytes);
        let target_address = Address::from_slice(&address_bytes);

        // Read from_address (20 bytes)
        if buf.remaining() < 20 {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut from_address_bytes = [0u8; 20];
        buf.copy_to_slice(&mut from_address_bytes);
        let from_address = Address::from_slice(&from_address_bytes);

        // Read value (32 bytes - U256 little-endian)
        if buf.remaining() < 32 {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut value_bytes = [0u8; 32];
        buf.copy_to_slice(&mut value_bytes);
        let value = U256::from_le_bytes(value_bytes);

        // Read call data (u32 length prefix + bytes)
        let call_data_len = u32::read(buf)? as usize;
        if buf.remaining() < call_data_len {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut call_data = vec![0u8; call_data_len];
        buf.copy_to_slice(&mut call_data);

        // Read block height (u64)
        let block_height = u64::read(buf)?;

        // Read block hash (32 bytes)
        if buf.remaining() < 32 {
            return Err(commonware_codec::Error::EndOfBuffer);
        }
        let mut block_hash = [0u8; 32];
        buf.copy_to_slice(&mut block_hash);
        let block_hash = B256::from(block_hash);

        // Read chain_id as u64 (actual EVM chain ID)
        let chain_id = u64::read(buf)?;

        Ok(Self {
            storage_updates: storage_updates.into(),
            transition_index,
            target_address,
            call_data,
            from_address,
            value,
            block_height,
            block_hash,
            chain_id,
        })
    }
}

impl EncodeSize for GasKillerTaskData {
    fn encode_size(&self) -> usize {
        // Calculate serialized size matching the Write implementation exactly
        const U32_SIZE: usize = std::mem::size_of::<u32>(); // Length prefix for storage_updates and call_data
        const U64_SIZE: usize = std::mem::size_of::<u64>(); // transition_index, block_height, chain_id
        const ADDRESS_SIZE: usize = 20; // target_address and from_address (Ethereum addresses)
        const U256_SIZE: usize = 32; // value (U256)

        U32_SIZE
            + self.storage_updates.len()
            + U64_SIZE // transition_index
            + ADDRESS_SIZE
            + ADDRESS_SIZE
            + U256_SIZE
            + U32_SIZE
            + self.call_data.len()
            + U64_SIZE // block_height
            + 32 // block_hash
            + U64_SIZE // chain_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commonware_codec::{DecodeExt, Encode};

    /// A task on chain 1 for target `0xA11CE`, selector `0x12345678`, transition 7 and storage
    /// updates `0xc0ffee`, traced for `0xB0B` at block 1060 with hash `keccak256("block")` and
    /// calldata `0x12345678c0ffee` under [`PARITY_GAS`]: the preimage of solidity-sdk's pinned
    /// `inputsHash` vector in `test/NestedFramesParity.t.sol`, but with no authorizations, which a
    /// task never carries. The vectors below were computed independently with `cast abi-encode`
    /// + `cast keccak` / `sha256sum` (the same encoding reproduces the SDK's own vector).
    const PARITY_GAS: TraceGas = TraceGas {
        gas_limit: 1 << 40,
        block_gas_limit: 1 << 40,
    };

    fn parity_task(value: u64) -> GasKillerTaskData {
        GasKillerTaskData {
            storage_updates: Bytes::from_static(&[0xc0, 0xff, 0xee]),
            transition_index: 7,
            target_address: Address::left_padding_from(&[0x0a, 0x11, 0xce]),
            call_data: vec![0x12, 0x34, 0x56, 0x78, 0xc0, 0xff, 0xee],
            from_address: Address::left_padding_from(&[0x0b, 0x0b]),
            value: U256::from(value),
            block_height: 1060,
            block_hash: keccak256("block"),
            chain_id: 1,
        }
    }

    #[test]
    fn the_inputs_hash_matches_the_sdk_vector() {
        assert_eq!(
            parity_task(0).inputs_hash(PARITY_GAS),
            alloy::primitives::b256!(
                "20c5fc30999b8dcee5970aa7dccd7c4b71e6cc1180b03d661168adb5e6c1fcc6"
            )
        );
    }

    #[test]
    fn a_zero_value_digest_matches_the_sdk_encoding() {
        let task = parity_task(0);
        assert_eq!(
            FixedBytes::<32>::from(task.build_payload_hash(&task.storage_updates, PARITY_GAS).0),
            alloy::primitives::b256!(
                "e42851929265ab43ef5ad867ea6ffc00d2338026bf19ff9217935856d50273e6"
            )
        );
    }

    #[test]
    fn a_valued_digest_matches_the_sdk_encoding() {
        let task = parity_task(5);
        assert_eq!(
            FixedBytes::<32>::from(task.build_payload_hash(&task.storage_updates, PARITY_GAS).0),
            alloy::primitives::b256!(
                "653d2142fc1e80582eefae5d125e95fcad9456fcf895490958cbdaa192831f08"
            )
        );
    }

    /// Every input the slasher re-executes is signed: changing any of them changes the digest.
    #[test]
    fn the_digest_binds_the_traced_inputs() {
        let base = parity_task(0);
        let digest = |t: &GasKillerTaskData| t.build_payload_hash(&t.storage_updates, PARITY_GAS);
        let variants = [
            GasKillerTaskData {
                from_address: Address::ZERO,
                ..base.clone()
            },
            GasKillerTaskData {
                block_height: 1061,
                ..base.clone()
            },
            GasKillerTaskData {
                block_hash: B256::ZERO,
                ..base.clone()
            },
            GasKillerTaskData {
                call_data: vec![0x12, 0x34, 0x56, 0x78],
                ..base.clone()
            },
        ];
        for variant in &variants {
            assert_ne!(digest(variant), digest(&base));
        }
        for gas in [
            TraceGas {
                gas_limit: 3_000_000,
                ..PARITY_GAS
            },
            TraceGas {
                block_gas_limit: 0,
                ..PARITY_GAS
            },
        ] {
            assert_ne!(
                base.build_payload_hash(&base.storage_updates, gas),
                digest(&base)
            );
        }
    }

    #[test]
    fn the_digest_encodes_the_value_only_when_it_is_nonzero() {
        let task = parity_task(5);
        let selector = task.function_selector();
        let updates = task.storage_updates.clone();
        let valued = (
            gas_analyzer::nested::TRANSITION_DIGEST_VERSION,
            U256::from(7u64),
            U256::from(1u64),
            task.target_address,
            selector,
            task.inputs_hash(PARITY_GAS),
            updates.clone(),
            task.value,
        )
            .abi_encode_params();
        let unvalued = (
            gas_analyzer::nested::TRANSITION_DIGEST_VERSION,
            U256::from(7u64),
            U256::from(1u64),
            task.target_address,
            selector,
            task.inputs_hash(PARITY_GAS),
            updates,
        )
            .abi_encode_params();

        let sha = |bytes: &[u8]| {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            hasher.finalize()
        };
        assert_eq!(
            task.build_payload_hash(&task.storage_updates, PARITY_GAS),
            sha(&valued)
        );
        assert_eq!(
            parity_task(0).build_payload_hash(&task.storage_updates, PARITY_GAS),
            sha(&unvalued)
        );
    }

    #[test]
    fn the_digest_binds_the_chain_id() {
        let mainnet = parity_task(0);
        let gnosis = GasKillerTaskData {
            chain_id: 100,
            ..parity_task(0)
        };
        assert_ne!(
            mainnet.build_payload_hash(&mainnet.storage_updates, PARITY_GAS),
            gnosis.build_payload_hash(&gnosis.storage_updates, PARITY_GAS)
        );
    }

    #[test]
    fn test_validate_success() {
        let task_data = GasKillerTaskData::default();
        assert!(task_data.validate().is_ok());
    }

    #[test]
    fn test_validate_with_normal_data() {
        let task_data = GasKillerTaskData {
            storage_updates: vec![0u8; 1024].into(),
            call_data: vec![0u8; 256],
            ..Default::default()
        };
        assert!(task_data.validate().is_ok());
    }

    #[test]
    fn test_function_selector() {
        let task_data = GasKillerTaskData {
            call_data: vec![0x12, 0x34, 0x56, 0x78, 0x00, 0x00],
            ..Default::default()
        };
        assert_eq!(
            task_data.function_selector(),
            FixedBytes::from([0x12, 0x34, 0x56, 0x78])
        );
    }

    #[test]
    fn test_function_selector_empty() {
        let task_data = GasKillerTaskData::default();
        assert_eq!(task_data.function_selector(), FixedBytes::ZERO);
    }

    #[test]
    fn test_validate_exceeds_evm_limit() {
        let task_data = GasKillerTaskData {
            call_data: vec![0u8; MAX_EVM_TX_CALLDATA_SIZE + 1],
            ..Default::default()
        };
        let result = task_data.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("exceeds EVM transaction calldata limit")
        );
    }

    #[test]
    fn test_validate_combined_exceeds_evm_limit() {
        // Each field is under the limit individually, but combined they exceed it
        let half_limit = MAX_EVM_TX_CALLDATA_SIZE / 2 + 1;
        let task_data = GasKillerTaskData {
            storage_updates: vec![0u8; half_limit].into(),
            call_data: vec![0u8; half_limit],
            ..Default::default()
        };
        let result = task_data.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("exceeds EVM transaction calldata limit")
        );
    }

    #[test]
    fn test_validate_at_evm_limit() {
        // Exactly at the limit should pass
        let task_data = GasKillerTaskData {
            call_data: vec![0u8; MAX_EVM_TX_CALLDATA_SIZE],
            ..Default::default()
        };
        assert!(task_data.validate().is_ok());
    }

    #[test]
    fn test_validate_combined_at_evm_limit() {
        // Combined exactly at the limit should pass
        let half_limit = MAX_EVM_TX_CALLDATA_SIZE / 2;
        let task_data = GasKillerTaskData {
            storage_updates: vec![0u8; half_limit].into(),
            call_data: vec![0u8; half_limit],
            ..Default::default()
        };
        assert!(task_data.validate().is_ok());
    }

    #[test]
    fn test_chain_id_roundtrip_mainnet() {
        let original = GasKillerTaskData {
            chain_id: 1, // Ethereum mainnet
            ..Default::default()
        };
        let encoded = original.encode();
        assert_eq!(encoded.len(), original.encode_size());
        let decoded = GasKillerTaskData::decode(encoded).expect("decode failed");
        assert_eq!(decoded.chain_id, 1);
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_chain_id_roundtrip_gnosis() {
        let original = GasKillerTaskData {
            chain_id: 100, // Gnosis chain
            ..Default::default()
        };
        let encoded = original.encode();
        assert_eq!(encoded.len(), original.encode_size());
        let decoded = GasKillerTaskData::decode(encoded).expect("decode failed");
        assert_eq!(decoded.chain_id, 100);
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_chain_id_roundtrip_anvil() {
        let original = GasKillerTaskData {
            chain_id: 31337, // Anvil local fork
            ..Default::default()
        };
        let encoded = original.encode();
        assert_eq!(encoded.len(), original.encode_size());
        let decoded = GasKillerTaskData::decode(encoded).expect("decode failed");
        assert_eq!(decoded.chain_id, 31337);
        assert_eq!(decoded, original);
    }
}
