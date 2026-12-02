use alloy_primitives::FixedBytes;

pub use commonware_avs_bindings::{ReadOnlyProvider, WalletProvider};

/// ERC-165 interface ID for `IGasKillerSDK` v0.3.0: the selector of `verifyAndUpdate`, which takes
/// the inputs commitment and not the digest. A target must report it before the router submits
/// `verifyAndUpdate`. It also means the target's digest binds the chain id, the value and the
/// traced inputs. SDK v0.2.0 targets report `0x57a9b002`, v0.1.0 ones `0x82b35a01`; neither is
/// routed.
pub const GAS_KILLER_INTERFACE_ID: FixedBytes<4> = FixedBytes::new([0xe7, 0xde, 0x25, 0x54]);

/// ERC-165 interface ID for `IGasKillerNested` v0.3.0, whose `TreeSubmission` carries the root's
/// inputs commitment. A root reporting it can settle a nested tree through `verifyAndUpdateTree`,
/// and a callee reporting it can apply its own frame.
pub const GAS_KILLER_NESTED_INTERFACE_ID: FixedBytes<4> = FixedBytes::new([0xcc, 0xa9, 0xd5, 0x00]);

/// The compiled ABI the [`gaskillersdk`] bindings are generated from, exposed so callers can
/// enumerate what the SDK declares rather than restating it. Consumers that map SDK errors to
/// their own data check themselves against this, so an error added upstream cannot go unnoticed.
/// Refresh it from solidity-sdk's `GasKillerNestedSDK` artifact, a superset of `GasKillerSDK`'s:
/// the base artifact lacks the tree entrypoints and errors the router calls and decodes.
pub const GAS_KILLER_SDK_ABI: &str = include_str!("abis/GasKillerSDK.json");

#[allow(
    non_camel_case_types,
    non_snake_case,
    clippy::pub_underscore_fields,
    clippy::style,
    clippy::empty_structs_with_brackets,
    missing_docs,
    dead_code
)]
pub mod gaskillersdk;

#[allow(
    non_camel_case_types,
    non_snake_case,
    clippy::pub_underscore_fields,
    clippy::style,
    clippy::empty_structs_with_brackets,
    missing_docs,
    dead_code
)]
pub mod schnorrstakeregistry;

/// `GasKillerSlasher` (solidity-sdk `src/slashing/`), generated from its full Foundry artifact so
/// the router can encode `slash` calldata and the operator-set setup can deploy it.
#[allow(
    non_camel_case_types,
    non_snake_case,
    clippy::pub_underscore_fields,
    clippy::style,
    clippy::empty_structs_with_brackets,
    missing_docs,
    dead_code
)]
pub mod gaskillerslasher;
