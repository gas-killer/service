# Gas Killer

[![Rust](https://img.shields.io/badge/rust-stable-brightgreen.svg)](https://www.rust-lang.org)
[![Docker](https://img.shields.io/badge/docker-ghcr.io/gas--killer/service-blue.svg)](https://github.com/gas-killer/service/pkgs/container/service)

Gas Killer service implementation built on EigenLayer with aggregate Schnorr signatures for optimized transaction execution.

## Overview

The service coordinates multiple operator nodes to sign task digests with a two-round MuSig2 protocol, producing one constant-size aggregate Schnorr signature per task, and renders the result as a `verifyAndUpdate` payload that the client submits onchain.

## Repository Structure

- **`router/`** — Router service: sequences tasks, coordinates the Schnorr signing rounds, and renders the onchain payload
- **`node/`** — Operator node: validates tasks and signs them as a Schnorr participant
- **`common/`** — Shared types, validation logic, and EVM gas analysis
- **`config/`** — Operator and orchestrator key/config files
- **`scripts/`** — Helper binaries for deployment and end-to-end testing
- **`helm/`** — Kubernetes Helm chart for full-stack deployment
- **`docker-compose.yml`** — One-command local deployment

## Quick Start

### Prerequisites
- Docker and Docker Compose
- Git

### Local Development

1. **Configure environment:**
```bash
cp example.env .env
```

The example.env is pre-configured for LOCAL mode with Anvil test keys. No changes are needed to run locally.

2. **Start all services:**
```bash
docker compose up -d
```

This will automatically pull the latest pre-built images from the GitHub Container Registry (ghcr.io) and start:
- Ethereum node (Anvil fork of Sepolia)
- EigenLayer contract deployment
- 3 operator nodes
- Router/orchestrator

3. **Monitor services:**
```bash
# View logs
docker compose logs -f router

# Check service status
docker compose ps
```

### Stop Services

```bash
# Stop all services
docker compose down

# Stop and remove volumes (clean state)
docker compose down -v
```

### Building from Source (Development Only)

If you're developing locally and want to test changes:

```bash
# Build the router image
docker build -t ghcr.io/gas-killer/service:router-local -f router/Dockerfile .

# Build the node image
docker build -t ghcr.io/gas-killer/service:node-local -f node/Dockerfile .

# Run with locally built images
docker compose up -d
```

## Architecture

Signing is an interactive two-round MuSig2 protocol over secp256k1: the router coordinates,
the operator nodes participate, and each task yields one aggregate Schnorr signature whose
on-chain verification cost does not grow with the signer count. Target contracts inherit the
solidity-sdk's `GasKillerSDK` and verify that signature against a `SchnorrStakeRegistry`.
Operator discovery goes through EigenLayer (`RegistryCoordinator`/`BLSApkRegistry`, read via
`avs_deploy.json`); an operator's registered BN254 key is its p2p transport identity only.

```
                         POST /tasks
                             │
                     router: HTTP ingress
                             │
                     router: scheduler
        resolves the task, gives it the next height H,
        and starts the router's own trace alongside
                             │
  ┌──────────────────────────┼───────────────────────────┐
  │ node 1..N (Schnorr participants)                     │ router: Schnorr coordinator
  │  channel 2:                                          │  p2p channel 2, per attempt:
  │   Commit: validate the task via EVMSketch,           │   CommitRequest → all operators
  │   commit a fresh nonce with the local digest         │   Commit        ← responders
  │   PartialSig: sign only that digest                  │   SignRequest   → agreeing subset
  │                                                      │   PartialSig    ← subset
  └──────────────────────────────────────────────────────┘            │
                                                            submitter: renders
                                                            verifyAndUpdate(s, rAddr,
                                                            nonSigners) for the client
```

- **Scheduler** (router): dequeues ingress tasks, resolves their chain and transition index,
  gives each the next height, and starts the router's own EVMSketch trace alongside the signing
  session rather than ahead of it. Up to `MAX_IN_FLIGHT_TASKS` sessions (default 1) run at once,
  but only one per target: a task's transition index is read when it is resolved, so a second
  task for the same target waits until the first settles, without holding up other targets. A
  height only names a session: it never reaches the chain.
- **Schnorr coordinator** (router, p2p channel 2): one reader routes channel-2 traffic to the
  session whose height it names, so concurrent sessions never read each other's commits. Per
  session, it runs attempts of
  `CommitRequest`/`Commit` then `SignRequest`/`PartialSig`, with fresh nonces each attempt,
  and signs the digest at least `min_signers` commits carry. The `CommitRequest` carries the
  task, without storage updates, and is re-sent every `REBROADCAST_INTERVAL` to operators that
  have not committed. A `Commit` is accepted only if its public key maps to the sender's
  registered operator address; each partial is verified against the signer's own nonce
  commitment, and the assembled signature is self-verified.
- **Schnorr participant** (node, p2p channel 2): on `CommitRequest` it derives the task's
  digest locally (EVMSketch via `DigestResolver`) and commits a fresh nonce pair with it; a
  task it cannot derive a digest for gets no commit. On `SignRequest` it refuses unless the
  message is the digest it committed to, checks that every signer point maps to a known
  operator address, and only then produces a partial. A secret nonce signs at most one
  context; sessions live in memory only, and are pruned once they fall two `ROUND_TIMEOUT`s of
  heights behind the newest, so nodes must run the router's `ROUND_TIMEOUT`.
- **Digest**: nodes sign the 32-byte task digest, which binds
  `(transitionIndex, chainId, target, selector, storageUpdates)`, plus the value when it is
  non-zero, so a signature can't settle on another chain. The signature does not bind the
  height, and the contract enforces transition-index ordering, so an identical digest at a
  different height is harmless.
- **Submitter** (router): settles each session's task. For a signed session it takes the aggregate signature `(s, rAddr)` and the strictly
  ascending non-signer address list, waits for the router's own trace, refuses unless its
  storage updates hash to the signed digest, and renders `verifyAndUpdate` calldata, checked with
  `eth_estimateGas` as the requesting account. The task settles `ready` with that payload;
  `SchnorrStakeRegistry` subtracts the non-signers' stake when the client submits it.
- **Validator** (`common/`): EVM gas analysis (EVMSketch) computing the storage
  updates and the expected task digest on both router and nodes.

### Quorum model

The coordinator only runs round 2 when at least `min_signers = ceil(N · num / den)` of the
`N` registered operators returned a nonce commitment, where `num/den` is
`QUORUM_THRESHOLD`/`THRESHOLD_DENOMINATOR` (default 2/3). Operator weights are uniform, so
this count approximates the stake fraction that the `SchnorrStakeRegistry` enforces on chain
with the same threshold:

| N | min_signers | tolerates |
|---|-------------|-----------|
| 3 | 2           | 1 offline |
| 4 | 3           | 1 offline |
| 7 | 5           | 2 offline |

### Runtime storage

`STORAGE_DIR` is the commonware runtime's storage directory. Neither binary keeps protocol
state on disk: the coordinator's sessions and the node's signing sessions are all in memory. docker-compose mounts a named volume per service at `/app/data`; the Helm chart
mounts a dedicated volume. Without any writable directory the binaries fall back to
`$TMPDIR/gas-killer`, which is for bare-metal dev runs only.

### Failure modes and recovery

Every session ends one of three ways: an aggregate signature over the task digest, the router's
own trace of the task failing, or `ROUND_TIMEOUT` passing from the session's start. Only the
first puts a payload in front of the client; the other two settle the task `failed`.

Each node traces the task its `CommitRequest` carries and commits its nonce together with the
digest it derived; the coordinator signs the digest at least `min_signers` commits agree on,
without waiting for the router's own trace. The router trace runs alongside and gates the
result: a payload is rendered only when the router's storage updates hash to the digest the
quorum signed, and a router trace that fails ends the session at once.

- **Slow, offline or unresponsive node**: once enough commits agree on a digest, the rest get
  until the router's own trace of the task finishes plus `SCHNORR_STRAGGLER_MARGIN_PERCENT`
  (default 20) of its duration, and at least one more `SCHNORR_STAGE_TIMEOUT_SECS`. The session cannot render before the router's trace
  finishes anyway, so a node about as fast as the router still signs at almost no cost; each
  non-signer costs its operator participation and makes `verifyAndUpdate` dearer to settle. A
  node that misses the margin is listed as a non-signer. If the quorum needs it, the
  coordinator waits up to `SCHNORR_TRACE_TIMEOUT_SECS` for its commit.
- **Divergent node**: a node that committed to a different digest than the quorum is left out
  of the signing subset and listed as a non-signer, and it refuses to sign any message other
  than its own digest. A signer that sends no partial by the stage deadline
  (`SCHNORR_STAGE_TIMEOUT_SECS`) or sends an invalid one becomes a suspect, and the next
  attempt runs with fresh nonces on a subset that excludes suspects. An invalid partial ends
  the attempt at once. Suspects are re-admitted only if the rest cannot reach `min_signers`.
- **Too few signers**: if fewer than `min_signers` honest operators respond, every attempt
  fails, and the task fails at `ROUND_TIMEOUT`, freeing its slot for the next task.
  There is no wedge to clear by hand.
- **Node restart**: secret nonces and sessions are in memory only, so a restarted node
  refuses the sessions it forgot; it becomes a non-signer and the coordinator retries with
  fresh nonces. The next `CommitRequest` carries the task again.
- **Router restart**: tasks still `queued` or `processing` are re-queued, except one whose
  `transition_index` the contract has already consumed. That settles `expired`, counted in
  `gas_killer_tasks_expired_at_requeue_total`. There is no persisted height: each router life
  starts its heights at the wall clock in milliseconds, above anything a previous life used, so
  no node sees a session key twice. A clock stepped back by more than the previous life's uptime
  would reuse heights the nodes still hold sessions for; restart the nodes to clear them.
- **Operator-set changes**: the participant set is frozen per process at startup from the
  on-chain registry. Registering or deregistering an operator requires restarting the router
  and all nodes together. `SchnorrStakeRegistry` changes are also subject to
  `SCHNORR_NOTICE_WINDOW` (see `example.env`).

### Fleet upgrade procedures

Most settings can roll pod by pod. The ones below cannot: the router and the nodes have to agree
on them, and a fleet that disagrees does not fail loudly. Peers stay connected and every pod reports
healthy while quorum stops forming. `gas_killer_config_fingerprint` hashes the settings marked
*fingerprinted*; more than one distinct value across the fleet is a split, and
`GasKillerConfigFingerprintSplit` fires when one outlasts 10 minutes.

| Change | Procedure | If done wrong |
|---|---|---|
| **Digest inputs**: `STATE_ENCODING`, `GK_SIM_PROFILE`, and an image bump that changes `APPLICATION_NAMESPACE` (fingerprinted); a gas-analyzer bump that changes encoded `storage_updates`; the sim endpoint's client or version (not fingerprinted) | Flip the whole fleet at once | Nodes on the other value commit to a different digest. Below `min_signers`, every session times out and its task settles `failed` |
| **Schnorr wire format**: an image bump that changes `SCHNORR_WIRE_VERSION` (fingerprinted) | Flip the whole fleet at once | A peer on the other version has its messages dropped as malformed, so it never signs |
| **`ROUND_TIMEOUT`** (fingerprinted) | The chart sets the router and every node from `router.roundTimeout`, so change it as under *Flipping the whole fleet*. For nodes run outside the chart, raise it on the nodes first and lower it on the router first | A node set lower than the router prunes a session that is still signing (it keeps two round timeouts of heights) and becomes a non-signer |
| **`P2P_SCHNORR_MESSAGES_PER_SECOND`** | The chart sets the router and every node from `schnorr.messagesPerSecond`, so change it as under *Flipping the whole fleet*. For nodes run outside the chart, raise it on the nodes first and lower it on the router first | A receiver over its quota sleeps that peer's whole connection, stalling every channel and Ping behind one channel. A sender over quota silently drops messages, costing an attempt each |
| **`MAX_IN_FLIGHT_TASKS`** | Raise the sim endpoint's concurrent-trace limit to `(1 + operators) × MAX_IN_FLIGHT_TASKS` first, doubled if the endpoint refuses `muxTracer` (`--rpc.max-tracing-requests`, see `helm/sim-node/README.md`), then the router. The chart derives each node's `GK_VALIDATION_CONCURRENCY` from it | Traces past the endpoint's limit queue behind a whole heavy trace, so their operators sign late or not at all |
| **Operator set** | Restart the router and every node together (see *Operator-set changes* above) | The participant set is frozen per process at startup, so a process that was not restarted keeps the old set |

**Flipping the whole fleet.** In the chart, one value feeds the router and every node, so a single
`helm upgrade` changes them all, but the pods roll rather than switch at once. Do it with nothing
queued or in flight (`gas_killer_in_flight_heights` at 0): sessions that span the roll can fail
quorum and settle `failed`. Then confirm
`gas_killer_config_fingerprint` shows one value across the fleet, and canary one task (see
`helm/gas-killer/README.md`, *Flipping the simulation profile*). Operators running their own nodes
outside the chart need an agreed cutover time, and tasks fail until the last of them has switched.

Two digest inputs have no fingerprint and need checking by hand:
- **gas-analyzer bumps.** Read the bump's diff for changes to encoding or tracing. A bump that
  touches either is a digest change.
- **The sim endpoint's client or version.** Before moving to a new one, run gas-analyzer's
  `tracer_equivalence` suite against it (see `SIM_HTTP_RPC` below). A client whose `muxTracer` and
  separate-tracer paths disagree splits nodes that fall back from nodes that do not.

## Configuration

### Environment Variables

Required environment variables:
- `ENVIRONMENT`: `LOCAL` or `TESTNET`
- `HTTP_RPC`: HTTP RPC endpoint
- `WS_RPC`: WebSocket RPC endpoint
- `AVS_DEPLOYMENT_PATH`: Path to deployment JSON file
- `PRIVATE_KEY`: Private key for transactions
- `FUNDED_KEY`: Funded key for testnet ETH (required for `TESTNET` mode)

LOCAL-mode-only:
- `FORK_URL`: Sepolia RPC URL to fork from (Anvil uses this)

Optional environment variables:
- `STORAGE_DIR`: Writable directory handed to the commonware runtime (default: `/app/data` if writable, else `$TMPDIR/gas-killer`). docker-compose and Helm mount a dedicated volume here — see "Runtime storage" above.
- `ROUND_TIMEOUT`: Max seconds the Schnorr coordinator keeps retrying a session before failing its task (accepts fractional seconds). Also each node's budget for resolving a task's digest, counted from the session's first `CommitRequest` and shared by every attempt: queueing, slow traces and retried errors all count against it, and a trace still running when it expires is aborted. A session ends as soon as an attempt assembles a signature, so this only affects sessions that stall. Library default: 30; the chart sets 300 and a heavy-trace deployment raises it in its own overrides. Must exceed worst-case node compute + sign time. It is also the base for the Schnorr coordinator's commit deadline (`SCHNORR_TRACE_TIMEOUT_SECS`, default `ROUND_TIMEOUT/2`), so a fleet running multi-minute EVMSketch traces raises this one value and the stage that holds that compute grows with it.
- `MAX_IN_FLIGHT_TASKS`: Signing sessions the router runs at once (default: 1). Tasks for one target always run one at a time, so raising it only helps traffic spread across targets. Each session traces its task on the router and on every node at once, so scale their CPU with it. That load lands on every node together, so with little headroom beyond the quorum an overloaded fleet times out all live sessions at once rather than one; raise it while watching the `timed_out` outcome and `gas_killer_in_flight_heights`.
- `GK_VALIDATION_CONCURRENCY` (node): Task traces a node runs at once (default: the node's `MAX_IN_FLIGHT_TASKS`, which the chart and docker-compose set from the router's). Traces past the limit queue in arrival order instead of sharing the CPU and the trace RPC and all finishing late. Traces run on a runtime of their own, and healthz on a thread of its own, so neither p2p nor the liveness probe waits behind them. `/healthz` still fails if the runtime that drives p2p and signing stops scheduling work for 30 s, so a wedged node is restarted rather than left connected and silent.
- `SIM_HTTP_RPC` / `L2_SIM_HTTP_RPC`: Endpoint each chain's tracked function is simulated against: the extraction traces and the EVMSketch executor behind the gas estimate. Defaults to that chain's `HTTP_RPC`. Both binaries log the effective endpoint at startup (scheme and host only, since hosted URLs carry their key), and warn when it is the chain RPC, because trace calls are the fleet's heaviest RPC load and would then share the endpoint settlement depends on. Every party must simulate against endpoints that agree (see `example.env`). The endpoint must serve:
  - `debug_traceCall` with the struct logger, and with `prestateTracer` and `callTracer` under `STATE_ENCODING=prestate-net`, which falls back to struct logs for calls the net form cannot represent. `muxTracer` is optional: where it is served, both prestate-net frames come from one execution, halving the endpoint's CPU per trace; where it is refused, the two tracers are requested separately.
    Where it is served, both paths must encode the same storage updates, or a node that falls back disagrees with one that does not. gas-analyzer's `tracer_equivalence` suite checks this against a local dev node (`GK_TRACE_CLIENT=reth|geth cargo test -p gas-analyzer-evmsketch tracer_equivalence -- --ignored`); it passes on reth v2.7.0 and geth 1.14.8. Rerun it before moving the sim node to another client or version.
  - `eth_getProof` and `eth_getCode`.
  - Under `GK_SIM_PROFILE=unbounded`, a lifted gas cap (`reth --rpc.gascap=max`, `geth --rpc.gascap=0`, `anvil --disable-block-gas-limit`). Hosted endpoints clamp it silently, so the trace runs out of gas inside the tracer.

  Each task is traced on the router and on every node, so with N operators and `MAX_IN_FLIGHT_TASKS=W` a shared endpoint serves (1 + N) × W trace calls at once, twice that where `muxTracer` is refused. Size its concurrent-trace limit to admit them all (`helm/sim-node/values.yaml` explains why), and its CPU by physical cores: on testnet's e2-standard-8, eight concurrent traces each ran about 2× slower than one alone.
- `REBROADCAST_INTERVAL`: How often (in seconds) the coordinator re-sends a `CommitRequest` to the operators that have not committed yet (accepts fractional seconds). Library default: 5; Helm deployments set 15. A node dedupes by session, so a re-send only matters to one whose request was lost.
- `INGRESS`: Enable HTTP ingress mode (true/false)
- `INGRESS_ADDRESS`: Address for ingress server (default: 0.0.0.0:8080)
- `ADMIN_KEY`: Shared secret guarding the `/admin/keys` endpoints, used to mint and revoke the per-client API keys that authenticate `POST /tasks`. Omit or leave empty to disable the admin API.
- `RATE_LIMIT_RPM`: Default per-API-key request rate on `POST /tasks`, in requests per minute (default: 60). Applies to every key without a per-key override (set at creation via the `rpm_limit` field of `POST /admin/keys`). Over-limit requests get `429 Too Many Requests` with a `Retry-After` header. Counters are in-memory per router process and reset on restart.
- `API_KEY_LAST_USED_REFRESH_SECONDS`: Minimum age, in seconds, of an API key's `last_used` stamp before a successful `POST /tasks` authentication refreshes it (default: 60). Steady traffic on a key then authenticates with a read instead of a database write, and `last_used` in `GET /admin/keys` trails the key's latest use by at most this interval. `0` stamps every successful authentication.
- `AVS_REFERENCE_TARGET`, `AVS_REFERENCE_TARGET_FILE`, `DEMO_TARGET_ADDRESS`, `DEMO_TARGET_FILE`, `DEMO_FACTORY_ADDRESS`, `DEMO_FACTORY_FILE`, `SCHNORR_STAKE_REGISTRY_ADDRESS`, `SCHNORR_STAKE_REGISTRY_FILE`: feed the `contracts` block on `GET /avs-metadata` — `chainId`, `avsAddress`, `schnorrStakeRegistry`, an advisory `registryCoordinator`, plus the demo contracts the docs point at. Publishing the live pair is what stops a target being wired to a superseded registry, which passes every router-side check and then reverts on chain.

  | Variable | Sets |
  |---|---|
  | `AVS_REFERENCE_TARGET` | Target whose `avsAddress()` and `schnorrRegistry()` establish the published pair |
  | `AVS_REFERENCE_TARGET_FILE` | File holding that address — the chart points this at the deploy job's record |
  | `DEMO_TARGET_ADDRESS` / `DEMO_FACTORY_ADDRESS` | `demoTarget` / `demoFactory` |
  | `DEMO_TARGET_FILE` / `DEMO_FACTORY_FILE` | Files holding those |
  | `SCHNORR_STAKE_REGISTRY_ADDRESS` | `schnorrStakeRegistry`, overriding both sources below |
  | `SCHNORR_STAKE_REGISTRY_FILE` | File holding it, which the chart points at the operator-set job's record |

  Reference-target precedence: pin → playground record → deploy-job record → `demo_target.txt` beside `avs_deploy.json`; the playground record wins so the published registry is the one `demoTarget` itself returns. The target's `schnorrRegistry()` is cross-checked against the fleet's registry — on mismatch the block is omitted. `registryCoordinator` comes from `avs_deploy.json`; nothing on chain ties it to the registry, so it is advisory only. Addresses publish EIP-55 checksummed so they paste into Solidity; a demo address with no code on the published chain is dropped. `example.env` covers resolution and retry behaviour.

  `schnorrStakeRegistry` precedence: `SCHNORR_STAKE_REGISTRY_ADDRESS` → the operator-set job's record (`SCHNORR_STAKE_REGISTRY_FILE`) → `avs_deploy.json`. The record exists because the job and the router do not always read the same copy of that JSON: under Secret Manager the router's comes from a secrets volume the job never writes to. Whichever source answers, the address publishes only once `nextPossibleMutationBlock()` answers at it — the call that tells a registry apart from some other contract pasted in its place. See the chart's [Schnorr section](helm/gas-killer/README.md#publishing-the-registry).
- `RPC_FAILURE_THRESHOLD`: consecutive RPC failures against one chain before that chain is marked unavailable (default: 5). A down provider breaks the whole task lifecycle — validation, analysis, and submission all read the chain — so on reaching the threshold the router sets `gas_killer_rpc_healthy{chain="l1|l2"}` to 0, logs the transition at `WARN` with the chain, failure count, and timestamp, and refuses new submissions with `503 RPC_UNAVAILABLE` rather than queueing work that cannot complete. Only L1 sheds traffic: every round's signature is anchored to an L1 reference block, so an L1 outage blocks submissions whichever chain the target runs on, while a degraded L2 is alerted but leaves L1 targets alone. The count is a run, not a total — a single success clears it. Every chain read on the submission and freshness paths reports its outcome, and a background probe (`eth_blockNumber`, every 15s) checks each chain independently, so the gauge reflects reality on an idle router and a recovered provider clears the breaker without waiting for traffic.
- `TASK_TTL_SECONDS`: How long a task may sit without reaching a terminal state before a background sweep settles it as `expired` (default: 600, the wall-clock life of a rendered payload on L1 — `PAYLOAD_BLOCK_BUFFER` blocks at a 12s slot time — so the sweep never withdraws a payload the chain would still accept; a target chain with faster blocks has a proportionally shorter payload window and can run a shorter TTL). A `queued` task past its TTL is expired with `QUEUE_TTL_EXCEEDED` — its pinned `block_height` has gone stale, so aggregating it would only produce a payload the contract rejects — and a `ready` payload nobody collected is expired with `READY_TTL_EXCEEDED` on the same TTL, counted from when aggregation recorded it, which frees the deduplication slot for its transition index. A `processing` task is never cancelled mid-round: its height is already assigned and must resolve either way. The sweep runs every 60 seconds and counts what it settles in `gas_killer_tasks_expired_total`. **`expired` does not mean the payload never landed.** The router renders calldata but does not broadcast it, and it has no status for a landed payload: the scheduler notices a landed transition only to release its locks (`hold_until_landed` in `router/src/scheduler.rs`). So a `ready` payload the client submitted successfully still ends `expired` with `READY_TTL_EXCEEDED`. To learn whether a task settled, check the chain: the target's transition count has passed the task's `transition_index`.
- `INGRESS_STALENESS_WINDOW_BLOCKS`: How far behind the target chain's head a submitted `block_height` may be and still be admitted; past it `POST /tasks` returns `400 STALE_BLOCK`. Defaults to `BLOCK_STALE_MEASURE - PAYLOAD_BLOCK_BUFFER` (250 at the stock 300/50), floored at 1 block — a task's analysis is anchored at its `block_height`, and both the aggregation round and the rendered payload's validity window have to fit in what is left of the contract's staleness window, so admission holds the payload buffer back instead of accepting work that can only just finish simulating. An explicit value above `BLOCK_STALE_MEASURE` is clamped to it (and warned about at startup); `0` disables the check entirely. The effective window is logged at startup.
- `QUORUM_NUMBER`: Quorum number to use (default: 0)
- `QUORUM_THRESHOLD` / `THRESHOLD_DENOMINATOR`: Signing threshold `num/den` (default: 2/3). Sets the coordinator's `min_signers` floor and the `SchnorrStakeRegistry`'s on-chain threshold, so the two checks stay in lockstep (see "Quorum model" above).
- `SCHNORR_STAGE_TIMEOUT_SECS`: Round-trip deadline per attempt for partial collection, and the least the remaining operators get to commit once enough agree on a digest; they get until the router's own trace finishes plus `SCHNORR_STRAGGLER_MARGIN_PERCENT` of its duration when that is longer (default: `min(5, ROUND_TIMEOUT/6)`).
- `SCHNORR_STRAGGLER_MARGIN_PERCENT`: How much longer than the router's own trace an operator may take to commit once a quorum agrees, as a whole percent of that trace's duration (default: 20). A non-signer costs its operator its participation and makes `verifyAndUpdate` dearer to settle, while waiting up to the router's trace costs nothing, so only the margin adds latency. `0` leaves one `SCHNORR_STAGE_TIMEOUT_SECS` past the router's trace.
- `SCHNORR_TRACE_TIMEOUT_SECS`: Commit deadline per attempt (default: `ROUND_TIMEOUT/2`). A node commits only after tracing the task, so this must cover a full cold trace.
- `P2P_SCHNORR_MESSAGES_PER_SECOND`: Per-peer rate for the Schnorr channel, channel 2 (default: 64). The p2p sender silently drops over-rate messages, and a dropped signing-round message costs a whole attempt.
- `SCHNORR_NOTICE_WINDOW`: Blocks a `SchnorrStakeRegistry` operator-set change must be announced ahead of taking effect (default: 0). `example.env` covers when to raise it.

Each node also takes `--schnorr-key-file`, its secp256k1 signing key; `--key-file` is the BN254 p2p transport identity. See the Schnorr section of `helm/gas-killer/README.md`.

Key files (router and node) can be plaintext or encrypted:

- **Plaintext**: `{"privateKey": "..."}`, as the Docker setup and `generate_key` write them.
- **Encrypted**: the keystores `eigenlayer keys create` writes. Use a `--key-type bls` keystore for `--key-file` and a `--key-type ecdsa` keystore for `--schnorr-key-file`. A BLS keystore passed as `--schnorr-key-file` is refused.

Passwords for encrypted keystores:

| Key | Password file flag | Environment fallback |
|---|---|---|
| `--key-file` (router and node) | `--key-password-file` | `BLS_KEY_PASSWORD` |
| `--schnorr-key-file` (node) | `--schnorr-key-password-file` | `SCHNORR_KEY_PASSWORD` |

Prefer the password file, mounted from a secret, over the environment variable. A process's environment stays readable for its whole life (`/proc/<pid>/environ`, and in Kubernetes the pod spec), while a file can be kept out of both. A trailing newline in a password file is ignored. A plaintext file needs no password, and the format can be switched one node at a time: the key itself, and so the operator's registration, is the same either way.

Operator (node) key files are generated automatically by the Docker setup and do not need to be set manually.

### Metrics

Both binaries serve Prometheus text exposition on `/metrics` at `HEALTHZ_PORT` (default 8081):
the commonware runtime's own registries, then the process's custom metrics, then its
configuration fingerprint. The Helm chart scrapes both at 15s and dashboards them.

Metrics from the runtime registries are named after the subsystem that registered them —
`network_*` for p2p. The router's own metrics are all prefixed `gas_killer_`.

The pipeline's shape, as opposed to the cost of one round:

| Metric | Meaning |
|---|---|
| `gas_killer_in_flight_heights` | Sessions running now, at most `MAX_IN_FLIGHT_TASKS` |
| `gas_killer_window_base`, `gas_killer_highest_assigned_height` | Edges of the live window. Both pinned while work is queued is a wedge |
| `gas_killer_height_age_seconds` | Age of the oldest running session |
| `gas_killer_height_outcomes_total{outcome}` | How each session's task settled: `ready`, `failed`, `timed_out`, `trace_failed` |
| `gas_killer_non_signers_total{operator}` | Signed sessions each operator was left out of. One operator here on every long task is slower than the straggler margin allows |
| `gas_killer_straggler_wait_seconds` | How long a signed session waited past its quorum for the remaining operators: the latency the straggler margin costs |
| `gas_killer_settlement_conflicts_total` | Terminal-state transitions the store refused. Must be 0 |
| `gas_killer_config_fingerprint{fingerprint}` | Always 1, labelled with this process's consensus-critical config |
| `network_spawner_messages_rate_limited_total{peer,message}` | Messages the *receiving* peer throttled, by channel (`data_2` Schnorr) |

Where the time inside one gas analysis goes. Both the router and the operators publish these,
separated by the scrape target:

| Metric | Meaning |
|---|---|
| `gas_killer_evmsketch_trace_fetch_seconds{extraction}` | Awaiting trace RPCs: network plus *remote* node CPU |
| `gas_killer_evmsketch_parse_seconds{extraction}` | Turning struct logs into state updates: local CPU, `O(execution steps)` |
| `gas_killer_evmsketch_executor_build_seconds{extraction}` | Resolving the revm executor. Overlaps trace fetch — never add the two |
| `gas_killer_evmsketch_state_prefetch_seconds{extraction}` | One `eth_getProof` per hinted address |
| `gas_killer_evmsketch_revm_estimate_seconds{extraction}` | Pricing the payload under revm: local CPU |
| `gas_killer_evmsketch_executor_cache_total{result}` | Executor-cache hit/miss — the speculative pre-build's scorecard |
| `gas_killer_evmsketch_digest_cache_total{result}` | Digest-cache hit/miss; a hit skips the whole analysis |
| `gas_killer_evmsketch_digest_cache_entries` | Operators only: digests held for live signing sessions. A node keeps a session's digest for its later attempts and drops it when the session is pruned, so this tracks recent sessions rather than growing |
| `gas_killer_validation_queue_depth` | Operators only: traces waiting for a slot under `GK_VALIDATION_CONCURRENCY` |
| `gas_killer_validation_queue_wait_seconds` | Operators only: how long each trace waited for its slot. A slow task that mostly queued needs a higher limit or more CPU, not a faster trace RPC |
| `gas_killer_validation_errors_total{class}` | Operators only: failed validation attempts. `infra` (the endpoint or network; retried until the round ends) rising across every node is a provider outage. `timeout` is an attempt the round ended first: a provider that hangs rather than errors, or a trace too heavy for `ROUND_TIMEOUT`. Every coordinator attempt of a round shares its deadline, so one hung round counts once per attempt, and the rate scales with how often the coordinator escalates. `deterministic` (a call that reverts or halts, an empty program, or a frame tree that does not fit the task; declined once a retry a slot (12 s) later reproduces it) is a property of the state the trace saw. On every node at once it is the task; on one node alone, that node's sim endpoint disagrees with the router's (another fork at the head, or incomplete state) |
| `gas_killer_node_evmsketch_duration_seconds` | The whole analysis call, cache-miss path only. The `node` in the name is historical: both the router and the operators emit it, distinguished by the scrape target |
| `gas_killer_storage_computation_seconds` | Router only, and broader: chain detection plus the transition-index read plus the analysis |

`extraction` is `prestate_net`, `struct_log`, or `prestate_fallback`. The net form reads two cheap
tracers and never fetches or parses a struct-log trace, so it has **no** `parse_seconds` series at
all — that absence is the `STATE_ENCODING=prestate-net` saving, measured rather than inferred. A
`prestate_fallback` run attempted the net form, could not represent the call, and paid for both
paths, so a high fallback share is the workload shape where `prestate-net` costs more than it
saves.

To answer "is this workload RPC-bound or CPU-bound", compare seconds of work per second from the
histogram sums rather than percentiles: `trace_fetch + state_prefetch` against
`parse + revm_estimate`.

`gas_killer_config_fingerprint` is a hash of the settings that must match across the router and
every operator: `GK_SIM_PROFILE`, `STATE_ENCODING`, the application namespace, the Schnorr wire
version, and `ROUND_TIMEOUT`, which also sets how long a node keeps a session's nonces. A fleet
that disagrees on any of them does not fail loudly — peers stay connected, and quorum never
forms or a node quietly drops out of long rounds, while every pod reports healthy — so
`count(count by (fingerprint) (gas_killer_config_fingerprint))` must be exactly 1. It is also
the pre-flight check for a rolling upgrade: none of these may be changed on a live fleet.

## Ingress Mode

Enable HTTP endpoints for external task requests. These endpoints are specified in
[`router/docs/openapi.json`](#regenerating-the-openapi-documents).

1. **Enable ingress in .env:**
```bash
INGRESS=true
```

2. **Restart the router:**
```bash
docker compose restart router
```

3. **Submit tasks via HTTP:**
```bash
curl -X POST http://localhost:8080/tasks \
  -H "Content-Type: application/json" \
  -d '{
    "body": {
      "target_address": "0x0000000000000000000000000000000000000001",
      "from_address": "0x0000000000000000000000000000000000000002",
      "call_data": [171, 205, 239, 1],
      "transition_index": 0,
      "value": "0x0",
      "block_height": 1
    }
  }'
```

Note: `call_data` is a JSON array of bytes (not a hex string), `value` is a U256 hex string, and `block_height` must be non-zero.

When the router has a persistent store (the default), `POST /tasks` requires a valid API key, minted
through the admin API (`POST /admin/keys`) using `ADMIN_KEY`. The raw key is returned exactly
once. Locally (docker-compose) the admin API is on `localhost:8080`:
```bash
curl -X POST http://localhost:8080/admin/keys \
  -H "Authorization: Bearer <ADMIN_KEY>" \
  -H "Content-Type: application/json" \
  -d '{"label": "my-client", "invalid_at": 1893456000}'   # invalid_at optional; unix ts, future
# → {"id":"...","key":"gk_...","label":"my-client","created_at":...,"invalid_at":1893456000}
```

Add `rpm_limit` (requests per minute) to the create body to give a key a custom rate; omit it to
use the global `RATE_LIMIT_RPM` default. Each key is rate-limited on `POST /tasks`: over-limit requests
return `429 Too Many Requests` with a `Retry-After` header (seconds until the next request is
allowed). The limiter is a token bucket, not a strict rolling window — a key may burst up to its
full per-minute allowance at once, after which requests refill at roughly `rpm / 60` per second.
Counters are in-memory per router process and reset on restart.

On a Kubernetes deployment the `/admin/*` endpoints are **not** exposed through the public Ingress
(only `/tasks`, `/avs-metadata`, `/healthz` are — see `ingress.publicPaths` in the chart).
Reach them in-cluster. The `create_api_key` tool ships in the router image, defaults to the
in-cluster `http://localhost:8080`, and reads `ADMIN_KEY` from the pod env — so `kubectl exec`
needs no target flag:
```bash
POD=$(kubectl get pods -l app.kubernetes.io/component=router -o jsonpath='{.items[0].metadata.name}')
kubectl exec "$POD" -- create_api_key --label my-client --expires-at "7 days"
# fallback if the binary predates the image: curl localhost:8080/admin/keys with $ADMIN_KEY
```
Or `kubectl port-forward svc/<release>-router 8080:8080` and run the tool locally, reading
`ADMIN_KEY` from the Secret (it still defaults to `http://localhost:8080`):
```bash
ADMIN_KEY=$(kubectl get secret <release>-secret -o jsonpath='{.data.ADMIN_KEY}' | base64 -d) \
  create_api_key --label my-client --expires-at "7 days"
```
`--expires-at` accepts `never`, a relative duration like `7 days`, or a unix timestamp. The tool's
`--env prod`/`--env testnet` shortcuts target the public hostnames, so they work only if you have
deliberately added `/admin` to `ingress.publicPaths` — otherwise they 404 at the edge.

Then include the minted key as the Bearer token on task requests (revoke via the same in-cluster
admin path when no longer needed):
```bash
curl -X POST https://<host>/tasks \
  -H "Authorization: Bearer gk_..." \
  -H "Content-Type: application/json" \
  -d '...'
```

Use the `send_request` script for a complete end-to-end run against an ArraySummation contract.
Set `GAS_KILLER_API_KEY` to a minted key when the router requires auth, and
`GAS_KILLER_TASKS_URL` to submit somewhere other than the default
`http://localhost:8080/tasks`:
```bash
GAS_KILLER_API_KEY=gk_... cargo run -p scripts --bin send_request
GAS_KILLER_TASKS_URL=https://<host>/tasks GAS_KILLER_API_KEY=gk_... cargo run -p scripts --bin send_request
```

## Development

### Dependencies
- `alloy`: Ethereum interaction
- `commonware-avs-*` (git, `commonware-restaking`): BN254 p2p identity, EigenLayer operator discovery, and contract bindings
- `commonware-p2p`, `commonware-runtime`, `commonware-cryptography`, `commonware-codec`: P2P networking, runtime, and primitives
- `k256`: secp256k1 arithmetic for the MuSig2 implementation in `common/src/schnorr/`
- `gas-analyzer-evmsketch`: EVM gas analysis and storage update computation
- `eigen-*` / `ark-*`: EigenLayer SDK and BN254 curve arithmetic for the p2p identity

### Code Quality
```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
```

### Regenerating the OpenAPI documents

Generated from the `#[utoipa::path]` annotations on the ingress handlers. Rewrite after changing an
annotation or a type it exposes:

```bash
cargo run --bin openapi
```

- `router/docs/openapi.json`: the integrator API, rendered by the docs site.
- `router/docs/openapi.internal.json`: the same, plus `/admin/keys` and the operator port's
  `/healthz`, `/readyz` and `/metrics`.

The generator drops `Admin`- and `Health`-tagged operations from the published document, along
with the credential and types only they use, so the operator surface cannot reach the public
playground.

`cargo test` gates all of it: both committed documents against what the code produces, the
operator surface staying out of the published one, and each document's internal consistency.

### Testing

Run unit tests:
```bash
cargo test --lib
```

Run end-to-end tests:
```bash
chmod +x scripts/run_e2e_test.sh
./scripts/run_e2e_test.sh
```
