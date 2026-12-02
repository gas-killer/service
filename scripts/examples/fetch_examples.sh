#!/usr/bin/env bash
#
# Fetches and builds the public gas-killer/example-contracts library so the `deploy_example`
# binary has Foundry artifacts to deploy from.
#
# Idempotent: clones on the first run, then fetches and re-checks-out the pinned revision on
# every later run. The checkout is gitignored — it is a build input, not part of this repo.
#
# EXAMPLES_REF pins a commit rather than a branch so a rebuild is reproducible. Override it
# with a branch name to track upstream:
#
#   EXAMPLES_REF=hudsonhrh/gas-killer-foundry-examples ./scripts/examples/fetch_examples.sh
#
# SDK_DIR points at a local Gas Killer SDK checkout to build its examples from instead of the
# submodule, for SDK changes not yet pinned by the examples repo. deploy_example reads the same
# variable, so both agree on which tree the SDK artifacts come from:
#
#   SDK_DIR=../solidity-sdk ./scripts/examples/fetch_examples.sh
#
# SDK_REF pins the examples repo's lib/solidity-sdk submodule to a solidity-sdk commit other than
# the one the examples repo records, so both trees build against the SDK revision this service
# speaks (its interface IDs must match the router's). Empty keeps the examples repo's own pin.
#
# The example contracts resolve the Gas Killer SDK, EigenLayer, and OpenZeppelin through
# nested submodules, so the recursive clone pulls a few hundred MB on a cold run.
#
# Requires: git, and Foundry (`forge`) on PATH.

set -euo pipefail

EXAMPLES_REPO="${EXAMPLES_REPO:-https://github.com/gas-killer/example-contracts}"
EXAMPLES_REF="${EXAMPLES_REF:-84a70a3c6e768e7dd8a01aec5668b60b4c86356a}"
EXAMPLES_DIR="${EXAMPLES_DIR:-.examples/example-contracts}"
# solidity-sdk v0.3.0 (inputs commitment with gas limits and 7702 authorizations, VERSION-led
# digest): interface IDs 0xe7de2554 / 0xcca9d500.
# Drop once the examples repo pins it itself.
SDK_REF="${SDK_REF-b8de1faa05e509ebafbde777ccef2f8259df3209}"

# The Gas Killer SDK is a submodule of the examples repo, and it carries its own examples
# (array-summation, reentrant-checkpoint) that the manifest also deploys. It builds under its own
# foundry.toml — via_ir = true, versus via_ir = false in the examples repo — so the two trees are
# built separately in place rather than by merging profiles.
SDK_SUBDIR="lib/solidity-sdk"

# Contracts the manifest expects once the build finishes, per tree.
EXPECTED_ARTIFACTS=(
  "OnchainLife.sol/OnchainLife.json"
  "GuardedVault.sol/GuardedVault.json"
  "SortedOracle.sol/SortedOracle.json"
)
EXPECTED_SDK_ARTIFACTS=(
  "ArraySummation.sol/ArraySummation.json"
  "ReentrantCheckpoint.sol/ReentrantCheckpoint.json"
  "ReentrantObserver.sol/ReentrantObserver.json"
)
# Only an SDK with nested settlement carries these; checked when SDK_DIR selects one.
NESTED_SDK_ARTIFACTS=(
  "NestedLedger.sol/NestedLedger.json"
  "NestedVault.sol/NestedVault.json"
  "NestedRouter.sol/NestedRouter.json"
  "CycleRoot.sol/CycleRoot.json"
  "CycleRelay.sol/CycleRelay.json"
  "DepositGateway.sol/DepositGateway.json"
  "DepositVault.sol/DepositVault.json"
)

if ! command -v forge >/dev/null 2>&1; then
  echo "❌ forge not found on PATH. Install Foundry: https://getfoundry.sh" >&2
  exit 1
fi

if [ ! -d "$EXAMPLES_DIR/.git" ]; then
  echo "📥 cloning $EXAMPLES_REPO into $EXAMPLES_DIR"
  mkdir -p "$(dirname "$EXAMPLES_DIR")"
  git clone --recurse-submodules "$EXAMPLES_REPO" "$EXAMPLES_DIR"
else
  echo "📥 updating existing checkout at $EXAMPLES_DIR"
fi

echo "🔖 checking out $EXAMPLES_REF"
git -C "$EXAMPLES_DIR" fetch --tags origin
# A pinned SHA is not necessarily reachable by a branch name, so fetch it directly. Tolerated
# if it fails: the ref may already be local, or may be a branch the fetch above resolved.
git -C "$EXAMPLES_DIR" fetch origin "$EXAMPLES_REF" 2>/dev/null || true
git -C "$EXAMPLES_DIR" checkout --detach "$EXAMPLES_REF" 2>/dev/null \
  || git -C "$EXAMPLES_DIR" checkout --detach "origin/$EXAMPLES_REF"

# The SDK remappings resolve through the submodule's own lib/ tree, so this must be recursive
# or the build fails on unresolved EigenLayer and OpenZeppelin imports.
echo "🔗 syncing submodules (recursive)"
git -C "$EXAMPLES_DIR" submodule update --init --recursive

if [ -n "$SDK_REF" ]; then
  echo "🔖 pinning $SDK_SUBDIR at $SDK_REF"
  git -C "$EXAMPLES_DIR/$SDK_SUBDIR" fetch origin "$SDK_REF"
  git -C "$EXAMPLES_DIR/$SDK_SUBDIR" checkout --detach "$SDK_REF"
  git -C "$EXAMPLES_DIR/$SDK_SUBDIR" submodule update --init --recursive
fi

echo "🔨 building the example contracts"
if [ -n "$SDK_REF" ]; then
  # The examples repo's tests and helpers call the SDK API of its own pin, so with the SDK moved
  # only the deployable sources are built.
  (cd "$EXAMPLES_DIR" && forge build src)
else
  (cd "$EXAMPLES_DIR" && forge build)
fi

SDK_TREE="${SDK_DIR:-$EXAMPLES_DIR/$SDK_SUBDIR}"
echo "🔨 building the SDK's own examples ($SDK_TREE)"
(cd "$SDK_TREE" && forge build)

missing=0
check_artifacts() {
  local root="$1"; shift
  for artifact in "$@"; do
    if [ ! -f "$root/$artifact" ]; then
      echo "❌ expected artifact missing: $root/$artifact" >&2
      missing=1
    fi
  done
}
check_artifacts "$EXAMPLES_DIR/out" "${EXPECTED_ARTIFACTS[@]}"
check_artifacts "$SDK_TREE/out" "${EXPECTED_SDK_ARTIFACTS[@]}"
if [ -n "${SDK_DIR:-}" ]; then
  check_artifacts "$SDK_TREE/out" "${NESTED_SDK_ARTIFACTS[@]}"
fi
if [ "$missing" -ne 0 ]; then
  echo "The manifest at scripts/examples/examples.toml may be out of date with the checkout." >&2
  exit 1
fi

resolved="$(git -C "$EXAMPLES_DIR" rev-parse HEAD)"
sdk_resolved="$(git -C "$SDK_TREE" rev-parse HEAD)"
echo
echo "✅ example contracts built at $resolved"
echo "   artifacts: $EXAMPLES_DIR/out"
echo "✅ SDK examples built at $sdk_resolved"
echo "   artifacts: $SDK_TREE/out"
echo
echo "Next:"
echo "   cargo run -p scripts --bin deploy_example -- --dry-run"
echo "   cargo run -p scripts --bin deploy_example -- --example guardedVault"
