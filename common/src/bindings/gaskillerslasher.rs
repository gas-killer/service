#![allow(clippy::too_many_arguments)]
use alloy::sol;

// GasKillerSlasher contract bindings generated at compile time from the vendored Foundry artifact
// (bytecode included, so the operator-set setup can `::deploy` it). Refresh from solidity-sdk's
// out/GasKillerSlasher.sol/GasKillerSlasher.json.
sol! {
    #[sol(rpc, ignore_unlinked)]
    GasKillerSlasher,
    "src/bindings/abis/GasKillerSlasher.json"
}
