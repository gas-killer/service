# CLAUDE.md: gas-killer/service

Router and operator nodes for Gas Killer. Maintainers with access to the private `gas-killer/roadmap` repo should read its `CLAUDE.md`
first for project-wide context.

## Layout

- `router/`: HTTP ingress (`/tasks`, API keys, `/admin/*`), scheduler, MuSig2 coordinator, submitter (renders `verifyAndUpdate` calldata; it does not broadcast by default).
- `node/`: operator. Schnorr participant that re-traces each task through `common`'s validator.
- `common/`: validator (EVMSketch via the `gas-analyzer` git dependency), `schnorr/` (MuSig2 on `k256`), ABI bindings (`sol!` over `common/src/bindings/abis/*.json`).
- `scripts/`: deploy, operator setup and e2e binaries (`run_e2e_test.sh`, `run_helm_test.sh`, scenarios).
- `helm/gas-killer`, `helm/sim-node`: Kubernetes charts. `helm/sim-node` pins reth (currently v2.7.0, on purpose).

## Commands

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features      # also checks that the OpenAPI docs are current
cargo run --bin openapi                       # regenerate router/docs/openapi*.json
./scripts/run_e2e_test.sh                     # Docker: anvil + EigenLayer + 3 nodes + router
```

**Build with `-j 3` or lower and run long builds in the background.** Full builds of this workspace
have exhausted memory and killed the session.

## Rules

- **Digest inputs are a fleet-wide change.** Touching the digest, state-update encoding, `STATE_ENCODING`,
  `GK_SIM_PROFILE`, `SCHNORR_WIRE_VERSION`, `APPLICATION_NAMESPACE`, or bumping `gas-analyzer` in a way that
  changes encoding or tracing means the router, every node and possibly the SDK change together. See README
  § *Fleet upgrade procedures*. Say so explicitly in the PR.
- **The ABI JSONs in `common/src/bindings/abis` and `scripts/src/bindings/abis` are vendored from solidity-sdk.**
  Update them from an SDK release. Don't hand-edit them.
- **`BreadchainCoop/commonware-restaking`** is a pinned git dependency. Don't change the rev, `cargo update`
  it, or fetch it without asking the user: dependency bumps go through a security review first.
- The Helm chart only accepts `global.environment` = `LOCAL` or `TESTNET`.
- **There is no testnet to deploy to.** It was torn down on 2026-12-11
  (internal notes: `gas-killer/roadmap`, `operations/testnet-teardown.md`). A rebuild deploys from service#570's
  branch, not `main`, until the Glamsterdam stack merges.

## Open work touching this repo

Slashing MVP (#554, deliberately unmerged), Glamsterdam bump (#570, draft), experimental
PRs (#154, #317–#321, #452). Slashing and the experimental work are postponed. Internal notes:
`gas-killer/roadmap`, `prs/`.
