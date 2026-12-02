use alloy_provider::Provider;
use anyhow::Result;
use commonware_cryptography::sha256::Digest;
use commonware_runtime::telemetry::metrics::encoding::text::encode;
use commonware_runtime::telemetry::metrics::raw::{Counter, Family, Gauge, Histogram};
use commonware_runtime::telemetry::metrics::registry::Registry;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use alloy_primitives::{Address, B256, U256, keccak256};

use crate::ReadOnlyProvider;
use crate::config::{ChainRole, SpeculativePrebuildConfig};
use crate::nested::{NestedSpec, TreeTrace, build_tree_trace, nested_expiry};
use crate::task_data::{GasKillerTaskData, TraceGas};

use alloy::rpc::types::TransactionRequest;

/// A task's identity for its expected digest, used to reuse a traced digest across a signing
/// session's attempts.
///
/// The digest is `sha256(abi.encode(VERSION, transition_index, chain_id, target_address,
/// selector, inputs_hash, storage_updates[, value]))` (see
/// [`GasKillerTaskData::build_payload_hash`]). `storage_updates` and the trace's gas limits are
/// derived by EVMSketch from `(target_address, call_data, from_address, value, block_height)` on
/// that chain, and `inputs_hash` commits to the anchor's `block_hash` besides, so a reorg at the
/// same height is a different task. `transition_index`
/// is a *per-contract* counter, so keying on `(transition_index, block_height)` alone
/// would collide two tasks for *different* contracts that share the same index and
/// block — returning the wrong contract's digest. The key covers every field the
/// digest depends on, including the nested expiry, which a tree's root signs.
///
/// Calldata is held by its keccak256 so a key costs a fixed ~150 B rather than up to 128 KB.
pub type DigestKey = (
    u64,
    u64,
    u64,
    B256,
    Address,
    Address,
    U256,
    B256,
    Option<u64>,
);

pub fn digest_key(task: &GasKillerTaskData, nested: Option<&NestedSpec>) -> DigestKey {
    (
        task.chain_id,
        task.transition_index,
        task.block_height,
        task.block_hash,
        task.target_address,
        task.from_address,
        task.value,
        keccak256(&task.call_data),
        nested.map(|spec| spec.expiry_block),
    )
}

use gas_analyzer::{
    EncodePhaseTimings, EvmSketchExecutorCache, Extraction, TracedInputs,
    call_to_encoded_state_updates_with_evmsketch_profiled, call_to_frame_tree_with_evmsketch,
};

/// Label set scoping a phase histogram to the extractor that ran, rendered as
/// `extraction="prestate_net"`.
type ExtractionLabels = [(&'static str, String); 1];

/// A phase-duration histogram broken down by extractor. Cardinality is the three
/// `gas_analyzer::Extraction` variants.
pub type PerExtractionHistogram = Family<ExtractionLabels, Histogram>;

/// The label set naming `extraction`.
fn extraction_labels(extraction: Extraction) -> ExtractionLabels {
    [("extraction", extraction.as_str().to_string())]
}

/// Label set scoping a counter to a cache outcome, rendered as `result="hit"`.
type CacheResultLabels = [(&'static str, String); 1];

/// A counter broken down by cache outcome. Cardinality is two.
pub type PerCacheResultCounter = Family<CacheResultLabels, Counter<u64, AtomicU64>>;

/// The label set naming `result`, for a cache hit or miss.
fn cache_result_labels(hit: bool) -> CacheResultLabels {
    [("result", if hit { "hit" } else { "miss" }.to_string())]
}

/// Whether a validation error can clear on retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationErrorClass {
    /// The endpoint, the network or the node itself; a retry may succeed.
    Infra,
    /// Raised from a completed trace rather than by the endpoint: a property of the state the
    /// trace saw. On every node it is the task's; on one node alone, that node's endpoint
    /// disagrees with the router's.
    Deterministic,
    /// The round ended before the attempt did: an endpoint that hangs, or a trace too heavy for
    /// the round. Never returned by [`Self::of`], since no error was raised.
    Timeout,
}

impl ValidationErrorClass {
    /// Classifies `error` by whether its chain carries a [`DeterministicFailure`] or a call the
    /// EVM failed ([`gas_analyzer::EvmFailure`]). Anything unmarked is infra: declining early on
    /// an error that could have cleared costs this node its signature, so only failures known to
    /// recur skip the retries.
    pub fn of(error: &anyhow::Error) -> Self {
        if error.chain().any(|cause| {
            cause.is::<DeterministicFailure>()
                || cause.is::<AppliesNothing>()
                || cause.is::<gas_analyzer::EvmFailure>()
        }) {
            Self::Deterministic
        } else {
            Self::Infra
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Infra => "infra",
            Self::Deterministic => "deterministic",
            Self::Timeout => "timeout",
        }
    }
}

/// A validation failure raised from a completed trace, so retrying against the same state
/// reproduces it.
#[derive(Debug)]
pub struct DeterministicFailure(String);

impl std::fmt::Display for DeterministicFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DeterministicFailure {}

impl DeterministicFailure {
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

/// The call, traced at its anchor, changes no state: there is no program an honest quorum could
/// sign for it. Deterministic, like [`gas_analyzer::EvmFailure`] (a call the EVM failed), and
/// like it, typed so a slashing check can tell "an honest trace has nothing to sign" apart from
/// a trace that could not run.
#[derive(Debug)]
pub struct AppliesNothing(String);

impl std::fmt::Display for AppliesNothing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppliesNothing {}

/// Whether `error` says an honest trace of the call has no program to sign: the EVM failed it
/// ([`gas_analyzer::EvmFailure`]) or it changes nothing ([`AppliesNothing`]).
pub fn has_nothing_to_sign(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<AppliesNothing>() || cause.is::<gas_analyzer::EvmFailure>())
}

/// A flat trace of a task: its program, the gas limits it ran under, and the hash its anchor
/// block had on the endpoint it ran on. Off the chain RPC that hash isn't checked against the
/// task's during a round (a fork's never matches), so the router records it for a later slashing
/// check, which can judge the round only if the trace ran at the signed anchor.
#[derive(Debug, Clone)]
pub struct FlatTrace {
    pub program: Vec<u8>,
    pub gas: TraceGas,
    pub anchor_hash: B256,
}

/// Context on a [`has_nothing_to_sign`] failure, attached once the trace that found nothing to
/// sign is checked against the task ([`GasKillerTaskData::trace_gas`]): it ran on the task's
/// call, at its anchor block, under these gas limits. With `same_endpoint` the anchor's hash was
/// checked too.
///
/// A slashing check convicts on a failure only with this context, and only when the gas is the
/// round's: an endpoint that reorged or switched backends between the anchor check and the trace
/// would otherwise report a revert from some other state.
#[derive(Debug, Clone, Copy)]
pub struct NothingToSignUnder(pub TraceGas);

impl std::fmt::Display for NothingToSignUnder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "traced on the task's call at its anchor under gas limit {} (block gas limit {})",
            self.0.gas_limit, self.0.block_gas_limit
        )
    }
}

/// The gas limits a [`has_nothing_to_sign`] failure was observed under, when its trace was
/// checked to be of the task at its anchor ([`NothingToSignUnder`]).
pub fn nothing_to_sign_under(error: &anyhow::Error) -> Option<TraceGas> {
    if !has_nothing_to_sign(error) {
        return None;
    }
    error
        .downcast_ref::<NothingToSignUnder>()
        .map(|under| under.0)
}

/// Checks a failed trace of `task` against it before the failure is believed. A call the EVM
/// failed is only the task's own failure if gas-analyzer traced it on the task's call at its
/// anchor ([`gas_analyzer::failed_trace_inputs`]): then it gains [`NothingToSignUnder`]. A trace
/// of anything else answers with the mismatch instead, which is retryable when the anchor's hash
/// moved. Any other error is returned as is.
fn checked_failure(
    task: &GasKillerTaskData,
    error: anyhow::Error,
    same_endpoint: bool,
) -> anyhow::Error {
    let Some(inputs) = gas_analyzer::failed_trace_inputs(&error) else {
        return error;
    };
    match task.trace_gas(inputs, same_endpoint) {
        Ok(gas) => error.context(NothingToSignUnder(gas)),
        Err(mismatch) => mismatch.context(format!(
            "a trace that failed in the EVM wasn't of this task at its anchor ({error:#})"
        )),
    }
}

/// Wraps a gas-analyzer error as context rather than restringifying it, so
/// [`ValidationErrorClass::of`] can still find an [`gas_analyzer::EvmFailure`] in its chain.
fn gas_analysis_failed(error: anyhow::Error) -> anyhow::Error {
    error.context("Gas analysis failed")
}

/// An [`anyhow::Error`] marked as a [`DeterministicFailure`].
pub(crate) fn deterministic(reason: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(DeterministicFailure::new(reason))
}

/// Label set scoping a counter to a [`ValidationErrorClass`], rendered as `class="infra"`.
type ValidationErrorLabels = [(&'static str, String); 1];

// Per-phase bucket constructors. A `Family` of histograms needs a plain `fn` to build each new
// series (`Histogram` has no meaningful default), and each phase gets its own buckets because
// they span very different scales — one shared set would leave most samples in a single bucket.

/// Network plus remote node CPU, and a struct-log trace can be enormous.
fn trace_fetch_buckets() -> Histogram {
    Histogram::new([
        0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 2400.0,
        3600.0,
    ])
}

/// Local CPU, `O(execution steps)`.
fn parse_buckets() -> Histogram {
    Histogram::new([
        0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0,
    ])
}

/// Tens of milliseconds on a miss, near zero on a hit — so the low end needs resolution.
fn executor_build_buckets() -> Histogram {
    Histogram::new([0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0])
}

/// One `eth_getProof` round-trip per hinted address.
fn state_prefetch_buckets() -> Histogram {
    Histogram::new([0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0])
}

/// Local revm, plus any cold-miss state reads the prefetch did not cover.
fn revm_estimate_buckets() -> Histogram {
    Histogram::new([0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0])
}

/// Prometheus metrics for validator timing, exposed on the /metrics endpoint of whichever
/// binary owns the validator.
///
/// Both the router and the operators run gas analysis, and both attach one of these, so every
/// series here carries the same names on both sides and is separated by the scrape target.
///
/// The per-phase histograms exist because the total tells you a task was slow without telling
/// you what to do about it. The fetch phases are network plus *remote* node CPU; the parse and
/// estimate phases are local CPU with no yield points. Which dominates for a given workload
/// decides whether to buy bandwidth or cores, and whether `prestate-net` is worth defaulting to.
pub struct ValidatorMetrics {
    registry: Registry,
    /// Duration of the EVMSketch gas-analysis call (cache-miss path only).
    pub evmsketch_duration_seconds: Histogram,
    /// Time awaiting trace RPCs: `debug_traceCall` on the struct-log path, or the two cheap
    /// tracers on the prestate path.
    pub trace_fetch_seconds: PerExtractionHistogram,
    /// Time turning struct logs into state updates. Never observed on the net form, which
    /// fetches no struct-log trace, so an empty `prestate_net` series is the expected shape.
    pub parse_seconds: PerExtractionHistogram,
    /// Time building the revm executor. Read alongside
    /// [`Self::executor_cache`] — a hit makes this near zero.
    pub executor_build_seconds: PerExtractionHistogram,
    /// Time prefetching account and slot state for the gas estimate.
    pub state_prefetch_seconds: PerExtractionHistogram,
    /// Time executing the payload under revm to price it.
    pub revm_estimate_seconds: PerExtractionHistogram,
    /// Executor-cache outcomes. The speculative pre-build's whole purpose is to turn these into
    /// hits, so this is how its contribution becomes visible.
    pub executor_cache: PerCacheResultCounter,
    /// Digest-cache outcomes. A hit skips the entire analysis, so the phase histograms cannot be
    /// interpreted without knowing how often that happened.
    pub digest_cache: PerCacheResultCounter,
    /// Digest slots held for live signing sessions; pruned with them.
    pub digest_cache_entries: Gauge<i64, AtomicI64>,
    /// Callers that waited on another caller's trace of the same task and read its digest
    /// instead of tracing again.
    pub digest_flight_coalesced: Counter<u64, AtomicU64>,
    /// Traces waiting for a validation slot. Only a node bounds its traces, so this stays zero
    /// on the router.
    pub validation_queue_depth: Gauge<i64, AtomicI64>,
    /// How long each trace waited for a validation slot. Read with the phase histograms: a slow
    /// task that mostly queued needs a higher limit or more CPU, not a faster trace RPC.
    pub validation_queue_wait_seconds: Histogram,
    /// Failed validation attempts by class. A provider outage shows as `infra`, or as `timeout`
    /// when the provider hangs; a trace whose result cannot be signed shows as `deterministic`.
    pub validation_errors: Family<ValidationErrorLabels, Counter<u64, AtomicU64>>,
}

impl ValidatorMetrics {
    pub fn new() -> Self {
        let mut registry = Registry::default();
        let evmsketch_duration_seconds = Histogram::new([
            0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 2400.0, 3600.0,
        ]);
        registry.register(
            "gas_killer_node_evmsketch_duration_seconds",
            "Duration of gas analysis (EVMSketch + RPC calls), cache-miss path only. Excludes chain detection. Emitted by the router and the operators alike; the `node` in the name is historical, and the two are separated by the scrape target.",
            evmsketch_duration_seconds.clone(),
        );

        let trace_fetch_seconds =
            Family::new_with_constructor(trace_fetch_buckets as fn() -> Histogram);
        registry.register(
            "gas_killer_evmsketch_trace_fetch_seconds",
            "Time awaiting trace RPCs during gas analysis, by extractor",
            trace_fetch_seconds.clone(),
        );

        let parse_seconds = Family::new_with_constructor(parse_buckets as fn() -> Histogram);
        registry.register(
            "gas_killer_evmsketch_parse_seconds",
            "Time parsing struct logs into state updates, by extractor",
            parse_seconds.clone(),
        );

        let executor_build_seconds =
            Family::new_with_constructor(executor_build_buckets as fn() -> Histogram);
        registry.register(
            "gas_killer_evmsketch_executor_build_seconds",
            "Time resolving the revm executor from the cache or building it, by extractor",
            executor_build_seconds.clone(),
        );

        let state_prefetch_seconds =
            Family::new_with_constructor(state_prefetch_buckets as fn() -> Histogram);
        registry.register(
            "gas_killer_evmsketch_state_prefetch_seconds",
            "Time prefetching account and slot state for the gas estimate, by extractor",
            state_prefetch_seconds.clone(),
        );

        let revm_estimate_seconds =
            Family::new_with_constructor(revm_estimate_buckets as fn() -> Histogram);
        registry.register(
            "gas_killer_evmsketch_revm_estimate_seconds",
            "Time executing the payload under revm to price it, by extractor",
            revm_estimate_seconds.clone(),
        );

        let executor_cache = Family::default();
        registry.register(
            "gas_killer_evmsketch_executor_cache",
            "Total executor-cache lookups by outcome",
            executor_cache.clone(),
        );

        let digest_cache = Family::default();
        registry.register(
            "gas_killer_evmsketch_digest_cache",
            "Total digest-cache lookups by outcome; a hit skips the whole analysis",
            digest_cache.clone(),
        );

        let digest_cache_entries = Gauge::default();
        registry.register(
            "gas_killer_evmsketch_digest_cache_entries",
            "Digest slots held for live signing sessions, pruned with them",
            digest_cache_entries.clone(),
        );

        let digest_flight_coalesced = Counter::default();
        registry.register(
            "gas_killer_evmsketch_digest_flight_coalesced",
            "Total digest lookups that waited on a concurrent trace of the same task and reused its result",
            digest_flight_coalesced.clone(),
        );

        let validation_queue_depth = Gauge::default();
        registry.register(
            "gas_killer_validation_queue_depth",
            "Task traces waiting for a validation slot (GK_VALIDATION_CONCURRENCY)",
            validation_queue_depth.clone(),
        );

        let validation_queue_wait_seconds = Histogram::new([
            0.01, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 2400.0,
        ]);
        registry.register(
            "gas_killer_validation_queue_wait_seconds",
            "Time a task trace waited for a validation slot",
            validation_queue_wait_seconds.clone(),
        );

        let validation_errors = Family::default();
        registry.register(
            "gas_killer_validation_errors",
            "Total failed task validation attempts, by class (infra, deterministic, timeout)",
            validation_errors.clone(),
        );

        Self {
            registry,
            evmsketch_duration_seconds,
            trace_fetch_seconds,
            parse_seconds,
            executor_build_seconds,
            state_prefetch_seconds,
            revm_estimate_seconds,
            executor_cache,
            digest_cache,
            digest_cache_entries,
            digest_flight_coalesced,
            validation_queue_depth,
            validation_queue_wait_seconds,
            validation_errors,
        }
    }

    /// Records one analysis run's phase costs and cache outcome.
    ///
    /// Kept here rather than at the call site so the router and the operators cannot drift in
    /// what they observe.
    pub fn observe_analysis(&self, phases: &AnalysisPhases) {
        let labels = extraction_labels(phases.extraction);
        self.trace_fetch_seconds
            .get_or_create(&labels)
            .observe(phases.timings.trace_fetch.as_secs_f64());
        // The net form never fetches a struct-log trace, so recording a zero would invent a
        // data point for work that did not happen.
        if phases.extraction != Extraction::PrestateNet {
            self.parse_seconds
                .get_or_create(&labels)
                .observe(phases.timings.parse.as_secs_f64());
        }
        self.executor_build_seconds
            .get_or_create(&labels)
            .observe(phases.timings.executor_build.as_secs_f64());
        self.state_prefetch_seconds
            .get_or_create(&labels)
            .observe(phases.timings.prefetch.as_secs_f64());
        self.revm_estimate_seconds
            .get_or_create(&labels)
            .observe(phases.timings.revm_estimate.as_secs_f64());
        self.executor_cache
            .get_or_create(&cache_result_labels(phases.executor_cache_hit))
            .inc();
    }

    /// Records one failed validation attempt.
    pub fn observe_validation_error(&self, class: ValidationErrorClass) {
        self.validation_errors
            .get_or_create(&[("class", class.as_str().to_string())])
            .inc();
    }

    /// Records one digest-cache lookup.
    pub fn observe_digest_cache(&self, hit: bool) {
        self.digest_cache
            .get_or_create(&cache_result_labels(hit))
            .inc();
    }

    pub fn encode(&self) -> String {
        let mut output = String::new();
        encode(&mut output, &self.registry).expect("metrics encoding failed");
        output
    }
}

impl Default for ValidatorMetrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Refuses an analysis whose program applies nothing.
///
/// Applying such a program is a no-op on the target's storage, yet it still costs gas and —
/// because `verifyAndUpdate` is itself tracked — still advances `stateTransitionCount`,
/// invalidating every other payload outstanding for that target. There is no reason to ask the
/// quorum to sign one.
///
/// The count comes from the analyzer, which reports it alongside the encoded program: emptiness
/// is not visible in the payload itself, since a program with no operations still encodes to a
/// fixed non-empty blob.
fn ensure_program_applies_something(
    update_count: usize,
    contract_address: Address,
    block_height: u64,
) -> Result<()> {
    if update_count == 0 {
        return Err(anyhow::Error::new(AppliesNothing(format!(
            "analysis produced no state updates: the call to {contract_address} at block \
             {block_height} changes nothing, so its payload would spend gas to apply nothing \
             while still advancing the target's transition count"
        ))));
    }
    Ok(())
}

/// What one gas-analysis run cost, and which extractor produced it.
///
/// `trace_fetch` and `executor_build` in [`Self::timings`] overlap — they are the two branches of
/// one `try_join!` inside the analyzer — so they must never be summed. See
/// [`gas_analyzer::EncodePhaseTimings`].
#[derive(Debug, Clone, Copy)]
pub struct AnalysisPhases {
    /// Which extractor produced the state-update program.
    pub extraction: Extraction,
    /// Whether the revm executor came from the cache instead of being built.
    pub executor_cache_hit: bool,
    /// What each phase of the run cost.
    pub timings: EncodePhaseTimings,
}

/// What re-executing a signed round produced ([`GasKillerValidator::retrace`]).
#[derive(Debug, Clone)]
pub struct Retrace {
    /// The digest an honest trace signs: a tree's root when it split, else the flat digest.
    pub digest: Digest,
    /// The gas limits the re-execution ran under.
    pub gas: TraceGas,
    /// How many frames the call split into, when it did.
    pub split: Option<usize>,
}

/// The request tracing `task`'s call, pinned to `gas_limit` when given.
fn task_request(task: &GasKillerTaskData, gas_limit: Option<u64>) -> TransactionRequest {
    let request = TransactionRequest::default()
        .from(task.from_address)
        .to(task.target_address)
        .value(task.value)
        .input(alloy::primitives::Bytes::copy_from_slice(&task.call_data).into());
    match gas_limit {
        Some(gas) => request.gas_limit(gas),
        None => request,
    }
}

/// Result of gas analysis containing storage updates and gas information
#[derive(Debug, Clone)]
pub struct AnalysisResult {
    /// The storage updates extracted from the transaction.
    pub storage_updates: Vec<u8>,
    /// How many operations the program carries; zero means the call changes nothing.
    pub update_count: usize,
    /// The gas estimate from gas-analyzer
    #[allow(dead_code)]
    pub gas_estimate: u64,
    /// The block height at which the analysis was performed
    pub block_height: u64,
    /// What the run cost, by phase.
    pub phases: AnalysisPhases,
    /// What the call was traced with, which the signed digest commits to.
    pub inputs: TracedInputs,
}

/// Extra executor-cache slots per chain beyond the staleness window.
///
/// Covers on-demand entries (a freshly requested block not yet pre-built) without
/// evicting the speculative window.
const EXECUTOR_CACHE_SLACK_PER_CHAIN: usize = 4;

/// LRU capacity for the executor cache.
///
/// Sized to retain a full `BLOCK_STALE_MEASURE` window per chain so any in-window
/// `block_height` — whether pre-built by the speculative loop or requested on demand —
/// hits the cache. Entries are small (anchor header + provider handle, a few KB), so a
/// few-hundred-entry window costs single-digit MB.
fn executor_cache_capacity(num_chains: usize) -> usize {
    let per_chain = crate::config::block_stale_measure() as usize + EXECUTOR_CACHE_SLACK_PER_CHAIN;
    per_chain * num_chains.max(1)
}

/// Whether the speculative pre-build should run for `chain`.
///
/// The executor cache is keyed by RPC URL and analysis builds against the simulation URL, so a
/// pre-build against the chain URL can only hit when the two are the same. Pre-building against
/// the simulation URL instead is not an option: the re-fork proxy re-forks Anvil whenever a block
/// past its fork is requested, so polling every block would force a reset every block.
fn prebuild_applies(
    chain_rpc_urls: &HashMap<ChainRole, String>,
    sim_rpc_urls: &HashMap<ChainRole, String>,
    chain: ChainRole,
) -> bool {
    match sim_rpc_urls.get(&chain) {
        Some(sim) => chain_rpc_urls.get(&chain) == Some(sim),
        None => true,
    }
}

/// Validator implementation for the gas killer use case with multi-chain support
#[derive(Clone)]
pub struct GasKillerValidator {
    /// RPC URLs per chain for the gas analyzer
    chain_rpc_urls: HashMap<ChainRole, String>,
    /// RPC URLs per chain that extraction and gas estimation run against. Defaults to
    /// `chain_rpc_urls`; `SIM_HTTP_RPC` points it at a node with a lifted `debug_traceCall` cap,
    /// which `SimProfile::Unbounded` needs and hosted endpoints clamp silently.
    sim_rpc_urls: HashMap<ChainRole, String>,
    /// Read-only providers per chain for chain detection and `stateTransitionCount` reads.
    providers: Arc<HashMap<ChainRole, ReadOnlyProvider>>,
    /// Default chain for backwards compatibility
    default_chain: ChainRole,
    /// LRU cache of pre-built EvmSketch executors keyed by (rpc_url, block_number).
    /// Eliminates the 2× eth_getBlockByNumber build cost (~80–120 ms) for the
    /// 2nd…Nth request at the same block height.
    executor_cache: Arc<EvmSketchExecutorCache>,
    /// Optional Prometheus metrics — injected on the node, absent on the router.
    validator_metrics: Option<Arc<ValidatorMetrics>>,
    /// Storage-update encoding. Must be identical on the node and router (it
    /// changes `storage_updates`, hence the digest); the production `new()` path
    /// reads it from `STATE_ENCODING` on both binaries. See
    /// [`crate::config::state_encoding`].
    state_encoding: gas_analyzer::StateEncoding,
    /// Gas limits the tracked function is simulated under. Like `state_encoding` it must be
    /// identical on the node and router (it changes the derived `storage_updates`, hence the
    /// digest); the production `new()` path reads it from `GK_SIM_PROFILE` on both binaries.
    /// See [`crate::config::sim_profile`].
    sim_profile: gas_analyzer::SimProfile,
}

impl GasKillerValidator {
    /// Creates a new GasKillerValidator with multi-chain support.
    ///
    /// Reads RPC URLs from environment variables:
    /// - `HTTP_RPC` for L1 (required)
    /// - `L2_HTTP_RPC` for L2 (optional)
    /// - `SIM_HTTP_RPC` / `L2_SIM_HTTP_RPC` for simulation (optional, default to the above)
    ///
    /// Returns an error if L1 RPC is not set.
    pub fn new() -> Result<Self> {
        let chain_rpc_urls = crate::chain_rpc_urls_from_env()?;
        let sim_rpc_urls = crate::sim_rpc_urls_from_env(&chain_rpc_urls)?;
        let sim_profile = crate::config::sim_profile();
        crate::log_sim_endpoints(&chain_rpc_urls, &sim_rpc_urls, sim_profile);
        let capacity = executor_cache_capacity(chain_rpc_urls.len());
        let providers = Arc::new(crate::build_read_providers(&chain_rpc_urls));
        if !providers.contains_key(&ChainRole::L1) {
            anyhow::bail!("HTTP_RPC is set but is not a valid URL");
        }

        Ok(Self {
            sim_rpc_urls,
            chain_rpc_urls,
            providers,
            default_chain: ChainRole::L1,
            executor_cache: Arc::new(EvmSketchExecutorCache::new(capacity)),
            validator_metrics: None,
            // Production path: node and router both call `new()`, so reading the
            // env here keeps their encoding (and therefore their digests) in sync.
            state_encoding: crate::config::state_encoding(),
            sim_profile,
        })
    }

    /// Creates a new GasKillerValidator with a specific RPC URL (for default chain).
    ///
    /// Useful for testing without modifying environment variables.
    pub fn with_rpc_url(rpc_url: impl Into<String>) -> Self {
        let mut chain_rpc_urls = HashMap::new();
        chain_rpc_urls.insert(ChainRole::L1, rpc_url.into());
        let capacity = executor_cache_capacity(chain_rpc_urls.len());
        let providers = Arc::new(crate::build_read_providers(&chain_rpc_urls));
        Self {
            sim_rpc_urls: chain_rpc_urls.clone(),
            chain_rpc_urls,
            providers,
            default_chain: ChainRole::L1,
            executor_cache: Arc::new(EvmSketchExecutorCache::new(capacity)),
            validator_metrics: None,
            state_encoding: gas_analyzer::StateEncoding::Legacy,
            sim_profile: gas_analyzer::SimProfile::Chain,
        }
    }

    /// Creates a new GasKillerValidator with RPC URLs for multiple chains.
    pub fn with_chain_rpc_urls(chain_rpc_urls: HashMap<ChainRole, String>) -> Self {
        let capacity = executor_cache_capacity(chain_rpc_urls.len());
        let providers = Arc::new(crate::build_read_providers(&chain_rpc_urls));
        Self {
            sim_rpc_urls: chain_rpc_urls.clone(),
            chain_rpc_urls,
            providers,
            default_chain: ChainRole::L1,
            executor_cache: Arc::new(EvmSketchExecutorCache::new(capacity)),
            validator_metrics: None,
            state_encoding: gas_analyzer::StateEncoding::Legacy,
            sim_profile: gas_analyzer::SimProfile::Chain,
        }
    }

    /// Attaches Prometheus metrics; call this on the node before passing the validator to the contributor.
    pub fn with_validator_metrics(mut self, metrics: Arc<ValidatorMetrics>) -> Self {
        self.validator_metrics = Some(metrics);
        self
    }

    /// Records a failed validation attempt in the metrics, when there are any.
    pub fn observe_validation_error(&self, class: ValidationErrorClass) {
        if let Some(metrics) = &self.validator_metrics {
            metrics.observe_validation_error(class);
        }
    }

    /// Returns the RPC URL for the default chain
    pub fn rpc_url(&self) -> &str {
        self.chain_rpc_urls
            .get(&self.default_chain)
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    /// Returns the RPC URL for a specific chain
    pub fn rpc_url_for_chain(&self, chain_id: ChainRole) -> Option<&str> {
        self.chain_rpc_urls.get(&chain_id).map(|s| s.as_str())
    }

    /// Returns the RPC URL a tracked function is simulated against for a specific chain.
    ///
    /// Equal to [`Self::rpc_url_for_chain`] unless `SIM_HTTP_RPC` is set. Every party that
    /// re-derives a task's `storage_updates` must read the same one, or the router and the nodes
    /// sign different digests.
    pub fn sim_rpc_url_for_chain(&self, chain_id: ChainRole) -> Option<&str> {
        self.sim_rpc_urls.get(&chain_id).map(|s| s.as_str())
    }

    /// Returns whether a chain is supported
    pub fn supports_chain(&self, chain_id: ChainRole) -> bool {
        self.chain_rpc_urls.contains_key(&chain_id)
    }

    /// Returns the actual EVM chain ID (from `eth_chainId`) for the given chain role's RPC.
    pub async fn get_chain_id_for(&self, chain: ChainRole) -> Result<u64> {
        self.providers
            .get(&chain)
            .ok_or_else(|| anyhow::anyhow!("No provider configured for chain role: {}", chain))?
            .get_chain_id()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch chain ID for chain {}: {}", chain, e))
    }

    /// Returns all supported chains
    pub fn supported_chains(&self) -> Vec<ChainRole> {
        self.chain_rpc_urls.keys().copied().collect()
    }

    /// Detects which chain has code deployed at the given address.
    ///
    /// Checks each supported chain to see if the address has contract code.
    /// Returns the first chain where code is found, or an error if no chain has code.
    pub async fn detect_chain_for_address(
        &self,
        address: alloy::primitives::Address,
    ) -> Result<ChainRole> {
        debug!(
            address = %address,
            "Detecting chain for address"
        );

        let supported = self.supported_chains();
        // Clone the Arc so the closure doesn't borrow self
        let providers = Arc::clone(&self.providers);

        crate::config::detect_chain_for_address(address, &supported, |chain_id, addr| {
            let providers = Arc::clone(&providers);
            async move {
                let provider = providers
                    .get(&chain_id)
                    .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?;
                let code = provider.get_code_at(addr).await?;
                Ok(code)
            }
        })
        .await
    }

    /// Fetches the current `stateTransitionCount()` from the contract on a known chain.
    ///
    /// Skips chain detection — use this when the chain has already been identified (e.g.
    /// from `detect_chain_for_address`) to avoid a redundant `eth_getCode` round-trip.
    pub async fn get_state_transition_count_on_chain(
        &self,
        address: alloy::primitives::Address,
        chain_id: ChainRole,
    ) -> Result<u64> {
        use crate::bindings::gaskillersdk::GasKillerSDK;

        let provider = match self.providers.get(&chain_id) {
            Some(p) => p.clone(),
            None => {
                if let Some(rpc_url) = self.chain_rpc_urls.get(&chain_id) {
                    anyhow::bail!(
                        "RPC URL for chain {} is not a valid URL (provider was not built): {}",
                        chain_id,
                        rpc_url
                    );
                }
                anyhow::bail!("No RPC URL configured for chain {}", chain_id);
            }
        };
        let count = GasKillerSDK::new(address, provider)
            .stateTransitionCount()
            .call()
            .await
            .map_err(|e| anyhow::anyhow!("stateTransitionCount call failed: {}", e))?;
        count
            .try_into()
            .map_err(|_| anyhow::anyhow!("stateTransitionCount overflow"))
    }

    /// `stateTransitionCount()` of `address` as of `block`, on a known chain.
    ///
    /// A trace taken at `block` only describes the contract's present state while this equals
    /// the count at head; comparing the two is how a task traced against old state is caught
    /// before it is signed.
    pub async fn state_transition_count_at(
        &self,
        address: Address,
        chain_id: ChainRole,
        block: u64,
    ) -> Result<u64> {
        use crate::bindings::gaskillersdk::GasKillerSDK;

        let provider = self
            .providers
            .get(&chain_id)
            .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?
            .clone();
        let count = GasKillerSDK::new(address, provider)
            .stateTransitionCount()
            .block(alloy::eips::BlockId::number(block))
            .call()
            .await
            .map_err(|e| anyhow::anyhow!("stateTransitionCount call at {block} failed: {}", e))?;
        count
            .try_into()
            .map_err(|_| anyhow::anyhow!("stateTransitionCount overflow"))
    }

    /// The nested spec for a task rooted at `root`, or `None` when the root cannot settle a tree.
    ///
    /// The expiry is fixed before anything is traced: head plus `buffer`, kept inside the root's
    /// `blockStaleMeasure()` so a payload referencing the block before head stays fresh for its
    /// whole life, and below the registry's mutation horizon so the set that signs it still
    /// verifies it.
    pub async fn nested_spec_for(
        &self,
        root: Address,
        chain_id: ChainRole,
        buffer: u64,
    ) -> Result<Option<NestedSpec>> {
        use crate::bindings::GAS_KILLER_NESTED_INTERFACE_ID;
        use crate::bindings::gaskillersdk::GasKillerSDK;
        use crate::bindings::schnorrstakeregistry::ISchnorrStakeRegistry;

        let provider = self
            .providers
            .get(&chain_id)
            .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?
            .clone();
        let sdk = GasKillerSDK::new(root, provider.clone());
        // A contract without ERC-165, or one on an older SDK, settles flat; neither is an error.
        if !sdk
            .supportsInterface(GAS_KILLER_NESTED_INTERFACE_ID)
            .call()
            .await
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let (head, measure, registry) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(provider.get_block_number().await?) },
            async { Ok(sdk.blockStaleMeasure().call().await?) },
            async { Ok(sdk.schnorrRegistry().call().await?) },
        )?;
        let horizon = ISchnorrStakeRegistry::new(registry, provider)
            .nextPossibleMutationBlock()
            .call()
            .await?;
        let measure = u64::try_from(measure).unwrap_or(u64::MAX);
        let horizon = u64::try_from(horizon).unwrap_or(u64::MAX);
        let expiry_block = nested_expiry(head, buffer, measure, horizon);
        if expiry_block <= head {
            anyhow::bail!(
                "the operator set can change at block {horizon}, before a tree announced at \
                 {head} could settle; resubmit once the change applies"
            );
        }
        Ok(Some(NestedSpec { expiry_block }))
    }

    /// The current head of `chain_id`.
    pub async fn chain_head(&self, chain_id: ChainRole) -> Result<u64> {
        let provider = self
            .providers
            .get(&chain_id)
            .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?;
        Ok(provider.get_block_number().await?)
    }

    /// The read-only chain RPC provider for `chain_id`.
    pub fn chain_provider(&self, chain_id: ChainRole) -> Option<&ReadOnlyProvider> {
        self.providers.get(&chain_id)
    }

    /// The hash of block `number` on `chain_id`'s chain RPC: the anchor a task's
    /// [`GasKillerTaskData::inputs_hash`] commits to.
    pub async fn block_hash(&self, chain_id: ChainRole, number: u64) -> Result<B256> {
        let provider = self
            .providers
            .get(&chain_id)
            .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?;
        let block = provider
            .get_block_by_number(number.into())
            .await?
            .ok_or_else(|| anyhow::anyhow!("block {number} not found on chain {chain_id}"))?;
        Ok(block.header.hash)
    }

    /// Fails unless the task's signed anchor is the block this node sees at its height.
    ///
    /// The digest commits to `block_hash`, so signing a task anchored to a block this node never
    /// traced against would vouch for state it did not see. A mismatch is a reorg (or a router on
    /// another fork); the node declines rather than sign, retrying while the round allows.
    pub async fn check_anchor(&self, task: &GasKillerTaskData) -> Result<()> {
        if task.block_hash == B256::ZERO {
            return Err(deterministic("task has no anchor block hash"));
        }
        let chain = self.detect_chain_for_address(task.target_address).await?;
        let seen = self.block_hash(chain, task.block_height).await?;
        if seen != task.block_hash {
            // Not deterministic: one side may be on a block about to be orphaned, and the two
            // usually converge within seconds. A retry re-reads; a node on a lasting fork declines
            // once the round's deadline passes.
            anyhow::bail!(
                "anchor mismatch at block {}: task names {}, this node sees {seen}",
                task.block_height,
                task.block_hash
            );
        }
        Ok(())
    }

    /// Whether `chain` simulates on its chain RPC itself, so a trace's anchor hash is comparable
    /// with the one [`Self::block_hash`] reads. The URLs are compared normalized, so a trailing
    /// slash, host case or explicit default port can't switch the reorg check off.
    pub fn sim_is_chain_rpc(&self, chain: ChainRole) -> bool {
        match (
            self.sim_rpc_url_for_chain(chain),
            self.chain_rpc_urls.get(&chain),
        ) {
            (Some(sim), Some(rpc)) => normalized_url(sim) == normalized_url(rpc),
            _ => false,
        }
    }

    /// Waits up to `timeout` for the simulation endpoint of `chain_id` to import `block`.
    ///
    /// A trace at a block the endpoint lacks fails outright ("header not found"), and a separate
    /// simulation node can trail the chain RPC that [`Self::chain_head`] reads.
    pub async fn wait_for_sim_block(
        &self,
        chain_id: ChainRole,
        block: u64,
        timeout: Duration,
    ) -> Result<()> {
        let Some(sim_url) = self.sim_rpc_url_for_chain(chain_id) else {
            return Ok(());
        };
        if self
            .chain_rpc_urls
            .get(&chain_id)
            .is_some_and(|url| url == sim_url)
        {
            return Ok(());
        }
        let provider = alloy_provider::ProviderBuilder::new().connect_http(sim_url.parse()?);
        wait_for_block(
            &provider,
            "simulation endpoint",
            block,
            timeout,
            SIM_BLOCK_POLL,
        )
        .await
    }

    /// The hash of block `number` on `chain_id`'s chain RPC, retrying for up to `timeout` while
    /// the read fails or the block is missing. A client may anchor a task at a block a faster node
    /// already has, and behind a load balancer one backend can report a head another hasn't
    /// imported yet, so a few seconds of lag or one failed read says nothing lasting.
    pub async fn anchor_block_hash(
        &self,
        chain_id: ChainRole,
        number: u64,
        timeout: Duration,
    ) -> Result<B256> {
        let provider = self
            .providers
            .get(&chain_id)
            .ok_or_else(|| anyhow::anyhow!("No provider for chain {}", chain_id))?;
        block_hash_within(provider, number, timeout, SIM_BLOCK_POLL).await
    }

    /// Fetches the current `stateTransitionCount()` from the contract.
    ///
    /// Detects which chain the contract lives on, then calls the view function.
    /// Prefer [`get_state_transition_count_on_chain`] when the chain is already known.
    pub async fn get_state_transition_count(
        &self,
        address: alloy::primitives::Address,
    ) -> Result<u64> {
        let chain_id = self.detect_chain_for_address(address).await?;
        self.get_state_transition_count_on_chain(address, chain_id)
            .await
    }

    /// Performs the core gas analysis using gas-analyzer.
    ///
    /// Uses the shared executor cache to skip the 2× `eth_getBlockByNumber` build
    /// cost (~80–120 ms) when a request arrives at the same block height as a
    /// recent prior request.
    ///
    /// Takes an explicit RPC URL parameter for flexibility.
    /// Forks at the specified block for deterministic results.
    ///
    /// An analysis that extracts no state updates is an error rather than a result: see
    /// [`ensure_program_applies_something`].
    pub async fn analyze_transaction(
        &self,
        rpc_url: &str,
        contract_address: alloy::primitives::Address,
        call_data: &[u8],
        from_address: Option<alloy::primitives::Address>,
        value: Option<alloy::primitives::U256>,
        block_height: u64,
    ) -> Result<AnalysisResult> {
        debug!(
            block_number = block_height,
            contract = %contract_address,
            call_data_len = call_data.len(),
            "Analyzing transaction at block"
        );

        // Build transaction request
        let from = from_address.unwrap_or(alloy::primitives::Address::ZERO);
        let tx_value = value.unwrap_or(alloy::primitives::U256::ZERO);

        let tx_request = TransactionRequest::default()
            .from(from)
            .to(contract_address)
            .value(tx_value)
            .input(alloy::primitives::Bytes::copy_from_slice(call_data).into());
        let analysis = self
            .analyze_request(rpc_url, tx_request, block_height)
            .await?;
        ensure_program_applies_something(analysis.update_count, contract_address, block_height)?;
        Ok(analysis)
    }

    /// [`Self::analyze_transaction`] for a built request, which may pin its gas.
    async fn analyze_request(
        &self,
        rpc_url: &str,
        tx_request: TransactionRequest,
        block_height: u64,
    ) -> Result<AnalysisResult> {
        // Call gas-analyzer to get storage updates and gas estimate using EvmSketch.
        // The executor cache eliminates the build cost on repeated requests at the
        // same block height.
        let started = Instant::now();
        let analysis = call_to_encoded_state_updates_with_evmsketch_profiled(
            &self.executor_cache,
            rpc_url,
            tx_request,
            block_height,
            self.state_encoding,
            self.sim_profile,
        )
        .await
        .map_err(gas_analysis_failed)?;
        let phases = AnalysisPhases {
            extraction: analysis.extraction,
            executor_cache_hit: analysis.executor_cache_hit,
            timings: analysis.timings,
        };
        // Observed here rather than in either caller so the router and the operators cannot
        // measure different intervals for the same work.
        if let Some(metrics) = &self.validator_metrics {
            metrics
                .evmsketch_duration_seconds
                .observe(started.elapsed().as_secs_f64());
            metrics.observe_analysis(&phases);
        }

        debug!(
            "Analysis complete: storage_updates_len={}, update_count={}, gas_estimate={}, block_height={}",
            analysis.storage_updates.len(),
            analysis.update_count,
            analysis.gas_estimate,
            block_height
        );

        Ok(AnalysisResult {
            storage_updates: analysis.storage_updates.to_vec(),
            update_count: analysis.update_count,
            gas_estimate: analysis.gas_estimate,
            block_height,
            phases,
            inputs: analysis.inputs,
        })
    }

    /// Watches each chain's head and speculatively pre-builds the EVMSketch executor for the
    /// latest block, populating the shared executor cache so a task's first validation skips the
    /// live `build()` cost (~80–120 ms) on the critical path.
    ///
    /// Runs forever; intended to be spawned as a background task. Per-chain loops run
    /// concurrently, each with at most one build in flight. Build failures are logged at `WARN`
    /// and never propagate — a miss simply falls back to the on-demand build path.
    ///
    /// The cached executor only feeds the (discarded) gas estimate, never the signed
    /// `storage_updates`, so pre-building at the unconfirmed tip cannot affect consensus.
    pub async fn run_speculative_prebuild(&self, config: SpeculativePrebuildConfig) {
        if !config.enabled {
            debug!("Speculative executor pre-build disabled");
            return;
        }

        let (eligible, skipped): (Vec<_>, Vec<_>) =
            self.chain_rpc_urls.iter().partition(|(chain, _)| {
                prebuild_applies(&self.chain_rpc_urls, &self.sim_rpc_urls, **chain)
            });
        for (chain, _) in &skipped {
            info!(
                ?chain,
                "Speculative pre-build skipped: analysis runs on a separate simulation RPC"
            );
        }

        let loops = eligible
            .into_iter()
            .filter_map(|(chain, rpc_url)| {
                let Some(provider) = self.providers.get(chain) else {
                    warn!(
                        ?chain,
                        "Speculative pre-build skipped: no provider for chain"
                    );
                    return None;
                };
                Some(self.prebuild_chain_loop(*chain, rpc_url, provider, config))
            })
            .collect::<Vec<_>>();

        if loops.is_empty() {
            if !skipped.is_empty() {
                return;
            }
            warn!("Speculative pre-build: no chains with providers; loop not started");
            return;
        }

        info!(
            chains = loops.len(),
            poll_ms = config.poll_interval.as_millis() as u64,
            confirmations = config.confirmation_depth,
            "Starting speculative executor pre-build"
        );
        futures::future::join_all(loops).await;
    }

    /// Per-chain pre-build loop: poll the head, build the target block's executor if it changed.
    async fn prebuild_chain_loop(
        &self,
        chain: ChainRole,
        rpc_url: &str,
        provider: &ReadOnlyProvider,
        config: SpeculativePrebuildConfig,
    ) {
        let mut last_built: Option<u64> = None;
        loop {
            match provider.get_block_number().await {
                Ok(head) => {
                    if let Some(target) = Self::speculative_target(head, config.confirmation_depth)
                        && last_built != Some(target)
                    {
                        match self.executor_cache.get_or_build(rpc_url, target).await {
                            Ok(_) => {
                                last_built = Some(target);
                                debug!(chain = %chain, block = target, "Speculative pre-build cached executor");
                            }
                            Err(e) => {
                                warn!(chain = %chain, block = target, error = %e, "Speculative pre-build failed");
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(chain = %chain, error = %e, "Speculative pre-build: failed to read chain head");
                }
            }
            tokio::time::sleep(config.poll_interval).await;
        }
    }

    /// The block to pre-build for a given chain `head` and confirmation depth.
    ///
    /// Returns `None` when the depth would reach at or below genesis (nothing useful to build).
    fn speculative_target(head: u64, confirmation_depth: u64) -> Option<u64> {
        head.checked_sub(confirmation_depth).filter(|&b| b > 0)
    }

    /// Computes storage updates by running local analysis, with the gas limits the trace ran
    /// under ([`GasKillerTaskData::trace_gas`], which also checks the trace ran on this task's
    /// call and anchor). Automatically detects which chain the target address is on.
    /// Uses the block_height from task_data to ensure deterministic results matching the router.
    pub async fn compute_storage_updates(
        &self,
        task_data: &GasKillerTaskData,
    ) -> Result<(Vec<u8>, TraceGas)> {
        let trace = self.flat_trace(task_data, false).await?;
        Ok((trace.program, trace.gas))
    }

    /// [`Self::compute_storage_updates`], requiring the trace's anchor hash to be the task's even
    /// on a separate simulation endpoint when `strict_anchor`.
    async fn flat_trace(
        &self,
        task_data: &GasKillerTaskData,
        strict_anchor: bool,
    ) -> Result<FlatTrace> {
        if task_data.block_height == 0 {
            return Err(deterministic("block_height is required for validation"));
        }

        // Detect which chain has the contract
        let chain_id = self
            .detect_chain_for_address(task_data.target_address)
            .await?;

        // Get the RPC URL for the detected chain
        let rpc_url = self
            .sim_rpc_url_for_chain(chain_id)
            .ok_or_else(|| anyhow::anyhow!("No RPC URL configured for chain: {}", chain_id))?;

        debug!(
            chain_id = %chain_id,
            target_address = %task_data.target_address,
            "Computing storage updates for detected chain"
        );

        let same_endpoint = strict_anchor || self.sim_is_chain_rpc(chain_id);
        self.flat_trace_at(rpc_url, task_data, None, same_endpoint)
            .await
    }

    /// Traces `task` flat on `rpc_url`, under `gas_limit` when given, returning its program and
    /// the gas limits it ran under. `same_endpoint` says `rpc_url` is the chain RPC the task's
    /// anchor hash was read from ([`GasKillerTaskData::trace_gas`]).
    ///
    /// Every path that produces a signable flat program (the router's trace and each node's
    /// independent recomputation) comes through here. A trace is checked to be of the task at
    /// its anchor before anything it found counts: before an empty program is refused
    /// ([`AppliesNothing`]), and before a call the EVM failed is believed ([`checked_failure`]).
    /// So a reorged anchor stays a retryable mismatch on both sides, rather than a refusal.
    pub async fn flat_trace_at(
        &self,
        rpc_url: &str,
        task: &GasKillerTaskData,
        gas_limit: Option<u64>,
        same_endpoint: bool,
    ) -> Result<FlatTrace> {
        let result = self
            .analyze_request(rpc_url, task_request(task, gas_limit), task.block_height)
            .await
            .map_err(|e| checked_failure(task, e, same_endpoint))?;
        let gas = task.trace_gas(&result.inputs, same_endpoint)?;
        ensure_program_applies_something(
            result.update_count,
            task.target_address,
            task.block_height,
        )
        .map_err(|e| e.context(NothingToSignUnder(gas)))?;
        Ok(FlatTrace {
            program: result.storage_updates,
            gas,
            anchor_hash: result.inputs.anchor_block_hash,
        })
    }

    /// Traces `task` as a nested tree under `spec`: the frames, the contracts it pins, and the
    /// digest the quorum signs. Shared by the router and every node so they split the trace
    /// the same way.
    pub async fn trace_tree(
        &self,
        task: &GasKillerTaskData,
        spec: &NestedSpec,
    ) -> Result<TreeTrace> {
        self.tree_trace(task, spec, false).await
    }

    /// [`Self::trace_tree`], requiring the trace's anchor hash to be the task's even on a separate
    /// simulation endpoint when `strict_anchor`.
    async fn tree_trace(
        &self,
        task: &GasKillerTaskData,
        spec: &NestedSpec,
        strict_anchor: bool,
    ) -> Result<TreeTrace> {
        if task.block_height == 0 {
            return Err(deterministic("block_height is required for validation"));
        }
        let chain = self.detect_chain_for_address(task.target_address).await?;
        let rpc_url = self
            .sim_rpc_url_for_chain(chain)
            .ok_or_else(|| anyhow::anyhow!("No RPC URL configured for chain: {}", chain))?;

        let same_endpoint = strict_anchor || self.sim_is_chain_rpc(chain);
        let started = Instant::now();
        let tree = call_to_frame_tree_with_evmsketch(
            &self.executor_cache,
            rpc_url,
            task_request(task, None),
            task.block_height,
            self.state_encoding,
            self.sim_profile,
            &crate::config::NESTING_COST_MODEL,
        )
        .await
        .map_err(|e| checked_failure(task, gas_analysis_failed(e), same_endpoint))?;
        if let Some(metrics) = &self.validator_metrics {
            metrics
                .evmsketch_duration_seconds
                .observe(started.elapsed().as_secs_f64());
            metrics.observe_analysis(&AnalysisPhases {
                extraction: tree.extraction,
                executor_cache_hit: tree.executor_cache_hit,
                timings: tree.timings,
            });
        }

        // The trace must be of this task, at its anchor, before what it found means anything.
        let gas = task.trace_gas(&tree.inputs, same_endpoint)?;
        let update_count: usize = tree.frames.iter().map(|f| f.updates.len()).sum();
        ensure_program_applies_something(update_count, task.target_address, task.block_height)
            .map_err(|e| e.context(NothingToSignUnder(gas)))?;
        let mut traced = build_tree_trace(task, tree.frames, tree.counter_moves, gas, spec)?;
        traced.anchor_hash = Some(tree.inputs.anchor_block_hash);
        Ok(traced)
    }

    /// Re-executes a signed round for a slashing check: traced exactly as the round was (as a
    /// tree under `nested`'s expiry when it was traced as one), under the gas limits an honest
    /// party resolves (a task carries none, so a round's are the profile's at the anchor), and
    /// only at the signed anchor block itself, whatever endpoint it runs on. A trace whose anchor
    /// hash differs fails retryably. The caller compares [`Retrace::gas`] with the round's: a
    /// round signed under other limits was not traced as an honest party traces it.
    ///
    /// A failure carrying [`gas_analyzer::EvmFailure`] or [`AppliesNothing`] means the call
    /// reverts or changes nothing; [`nothing_to_sign_under`] reads the gas limits it did so
    /// under, and is set only when that trace ran on the signed call at the signed anchor hash.
    pub async fn retrace(
        &self,
        task: &GasKillerTaskData,
        nested: Option<&NestedSpec>,
    ) -> Result<Retrace> {
        match nested {
            Some(spec) => {
                let tree = self.tree_trace(task, spec, true).await?;
                Ok(Retrace {
                    digest: tree.digest,
                    gas: tree.gas,
                    split: tree.is_nested().then_some(tree.frames.len()),
                })
            }
            None => {
                let trace = self.flat_trace(task, true).await?;
                Ok(Retrace {
                    digest: task.build_payload_hash(&trace.program, trace.gas),
                    gas: trace.gas,
                    split: None,
                })
            }
        }
    }

    /// The hash of block `number` on `chain`'s simulation endpoint, where re-executions run.
    pub async fn sim_block_hash(&self, chain: ChainRole, number: u64) -> Result<B256> {
        if self.sim_is_chain_rpc(chain) {
            return self.block_hash(chain, number).await;
        }
        let url = self
            .sim_rpc_url_for_chain(chain)
            .ok_or_else(|| anyhow::anyhow!("No RPC URL configured for chain: {}", chain))?;
        let provider = alloy_provider::ProviderBuilder::new().connect_http(url.parse()?);
        let block = provider
            .get_block_by_number(number.into())
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("block {number} not found on chain {chain}'s simulation endpoint")
            })?;
        Ok(block.header.hash)
    }

    /// Validates a task and returns the digest a correct node is expected to sign for it.
    ///
    /// This is the single place where storage updates are recomputed (via EVMSketch at
    /// `task.block_height`) to avoid double computation: the recomputed updates are hashed
    /// with [`GasKillerTaskData::build_payload_hash`], so a task whose announced
    /// `storage_updates` diverge from local re-execution yields a different digest and the
    /// dishonest announcement never reaches quorum.
    ///
    /// Every call traces. A node reuses a digest across a session's attempts in its own session
    /// state, and the router traces each task once.
    pub async fn expected_digest_for_task(&self, task: &GasKillerTaskData) -> Result<Digest> {
        self.trace_digest(task, None).await
    }

    /// [`Self::expected_digest_for_task`] for a task that may settle as a nested tree: with
    /// `nested`, the digest is the tree's root when the call reaches other consumers, and
    /// today's digest when it does not.
    pub async fn trace_digest(
        &self,
        task: &GasKillerTaskData,
        nested: Option<&NestedSpec>,
    ) -> Result<Digest> {
        self.check_anchor(task).await?;
        Ok(match nested {
            Some(spec) => self.trace_tree(task, spec).await?.digest,
            None => {
                let (storage_updates, gas) = self.compute_storage_updates(task).await?;
                task.build_payload_hash(&storage_updates, gas)
            }
        })
    }

    /// The metrics this validator reports to, when it has any.
    pub fn metrics(&self) -> Option<&Arc<ValidatorMetrics>> {
        self.validator_metrics.as_ref()
    }
}

/// `url` as [`url::Url`] serializes it (lowercase scheme and host, default port dropped), without
/// a trailing slash; `url` itself when it doesn't parse.
fn normalized_url(url: &str) -> String {
    let normalized = url::Url::parse(url).map_or_else(|_| url.to_owned(), |u| u.to_string());
    normalized.trim_end_matches('/').to_owned()
}

/// How often [`GasKillerValidator::wait_for_sim_block`] re-reads the simulation endpoint's head.
const SIM_BLOCK_POLL: Duration = Duration::from_millis(500);

/// Polls `provider` until its head reaches `block`, failing once `timeout` passes. A failed read
/// is retried like a lagging head, since either can clear within the wait.
async fn wait_for_block(
    provider: &impl Provider,
    endpoint: &str,
    block: u64,
    timeout: Duration,
    poll: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let head = provider.get_block_number().await;
        if let Ok(head) = head
            && head >= block
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(match head {
                Ok(head) => anyhow::anyhow!(
                    "the {endpoint} is at block {head}, {} behind block {block} the task is \
                     traced at",
                    block - head
                ),
                Err(e) => anyhow::anyhow!("cannot read the {endpoint}'s head: {e}"),
            });
        }
        tokio::time::sleep(poll).await;
    }
}

/// Reads block `number`'s hash, polling every `poll` for up to `timeout` while the read fails or
/// the block is missing.
async fn block_hash_within(
    provider: &impl Provider,
    number: u64,
    timeout: Duration,
    poll: Duration,
) -> Result<B256> {
    // The deadline bounds each read too: an RPC that holds a request open without answering
    // must not hold the caller past it.
    let mut failure = None;
    let read = async {
        loop {
            match provider.get_block_by_number(number.into()).await {
                Ok(Some(block)) => return block.header.hash,
                Ok(None) => failure = Some(anyhow::anyhow!("block {number} not found")),
                Err(e) => failure = Some(anyhow::anyhow!("reading block {number}: {e}")),
            }
            tokio::time::sleep(poll).await;
        }
    };
    let outcome = tokio::time::timeout(timeout, read).await;
    outcome.map_err(|_| {
        failure
            .unwrap_or_else(|| anyhow::anyhow!("reading block {number} got no answer"))
            .context(format!(
                "no hash for block {number} within {}s",
                timeout.as_secs()
            ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, U256};
    use alloy_provider::{ProviderBuilder, mock::Asserter};

    /// A failed read and a missing block are retried until the block's hash arrives; a block
    /// that never arrives fails at the deadline.
    #[tokio::test]
    async fn an_anchor_hash_read_retries_until_the_block_arrives() {
        let hash = B256::repeat_byte(0xab);
        let mut block = alloy::rpc::types::Block::<alloy::rpc::types::Transaction>::default();
        block.header.hash = hash;
        let asserter = Asserter::new();
        asserter.push_failure_msg("backend unavailable");
        asserter.push_success(&serde_json::Value::Null);
        asserter.push_success(&block);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let read = block_hash_within(&provider, 7, Duration::from_secs(5), Duration::ZERO).await;
        assert_eq!(read.unwrap(), hash);

        let asserter = Asserter::new();
        for _ in 0..1000 {
            asserter.push_success(&serde_json::Value::Null);
        }
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let error = block_hash_within(
            &provider,
            7,
            Duration::from_millis(20),
            Duration::from_millis(1),
        )
        .await
        .expect_err("the block never arrives");
        assert!(
            error.to_string().contains("no hash for block 7"),
            "{error:#}"
        );
    }

    /// A read the RPC never answers is cut off at the deadline rather than holding the caller.
    #[tokio::test]
    async fn an_anchor_hash_read_the_rpc_never_answers_ends_at_the_deadline() {
        // Accepts connections (the backlog does) and never replies.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let provider = ProviderBuilder::new().connect_http(url.parse().unwrap());
        let started = std::time::Instant::now();
        let error = block_hash_within(
            &provider,
            7,
            Duration::from_millis(200),
            Duration::from_millis(10),
        )
        .await
        .expect_err("nothing answers");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cut off at the deadline"
        );
        assert!(
            error.to_string().contains("no hash for block 7"),
            "{error:#}"
        );
    }

    fn heads(blocks: &[u64]) -> impl Provider {
        let asserter = Asserter::new();
        for block in blocks {
            asserter.push_success(&alloy::primitives::U64::from(*block));
        }
        ProviderBuilder::new().connect_mocked_client(asserter)
    }

    #[tokio::test]
    async fn a_lagging_sim_endpoint_is_waited_for_until_it_imports_the_block() {
        let provider = heads(&[98, 99, 100]);
        wait_for_block(
            &provider,
            "simulation endpoint",
            100,
            Duration::from_secs(5),
            Duration::ZERO,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_sim_endpoint_still_behind_at_the_timeout_names_the_lag() {
        let provider = heads(&[97, 97, 97, 97, 97, 97, 97, 97, 97, 97]);
        let error = wait_for_block(
            &provider,
            "simulation endpoint",
            100,
            Duration::from_millis(20),
            Duration::from_millis(5),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("3 behind block 100"), "{error}");
    }

    /// Without `SIM_HTTP_RPC` the trace reads the chain RPC itself, which has every block its own
    /// head names, so nothing is read.
    #[tokio::test]
    async fn a_sim_endpoint_that_is_the_chain_rpc_is_not_waited_for() {
        let validator = GasKillerValidator::with_rpc_url("http://127.0.0.1:1/unreachable");
        validator
            .wait_for_sim_block(ChainRole::L1, u64::MAX, Duration::from_secs(5))
            .await
            .unwrap();
    }

    fn create_test_task_data() -> GasKillerTaskData {
        GasKillerTaskData {
            storage_updates: vec![0x01, 0x02, 0x03, 0x04].into(),
            transition_index: 1,
            target_address: Address::from([1u8; 20]),
            call_data: vec![0x12, 0x34, 0x56, 0x78, 0x00, 0x00, 0x00, 0x01],
            from_address: Address::from([2u8; 20]),
            value: U256::from(1000),
            block_height: 12345,
            block_hash: Default::default(),
            chain_id: 1u64,
        }
    }

    #[tokio::test]
    async fn test_validator_creation() {
        let _validator =
            GasKillerValidator::with_rpc_url("https://ethereum-sepolia.publicnode.com");
    }

    #[test]
    fn digest_key_distinguishes_different_contracts() {
        // Two tasks for DIFFERENT contracts at the same (transition_index,
        // block_height) — the exact collision the key must avoid so one task's
        // cached digest is never returned for the other.
        let a = create_test_task_data();
        let mut b = a.clone();
        b.target_address = Address::from([9u8; 20]);
        assert_ne!(digest_key(&a, None), digest_key(&b, None));

        // Differing call_data (same contract) must also key distinctly, since it
        // changes the computed storage updates and therefore the digest.
        let mut c = a.clone();
        c.call_data = vec![0xde, 0xad, 0xbe, 0xef];
        assert_ne!(digest_key(&a, None), digest_key(&c, None));

        // Identical task identity keys identically (cache hit is intended here).
        assert_eq!(digest_key(&a, None), digest_key(&a.clone(), None));
    }

    /// The digest binds the chain id, so the same target, index and height on two chains must
    /// not share a cached digest.
    #[test]
    fn digest_key_distinguishes_chains() {
        let task = create_test_task_data();
        let mut other = task.clone();
        other.chain_id = task.chain_id + 1;
        assert_ne!(digest_key(&task, None), digest_key(&other, None));
    }

    #[test]
    fn urls_compare_normalized() {
        assert_eq!(
            normalized_url("http://Node:80/"),
            normalized_url("http://node")
        );
        assert_eq!(
            normalized_url("http://node:8545/rpc/"),
            normalized_url("http://node:8545/rpc")
        );
        assert_ne!(
            normalized_url("http://node:8545"),
            normalized_url("http://node:8546")
        );
    }

    /// The digest commits to the anchor's hash, so a task re-resolved after a reorg at the same
    /// height must be traced again rather than served the orphaned anchor's digest.
    #[test]
    fn digest_key_distinguishes_anchor_hashes() {
        let task = create_test_task_data();
        let mut other = task.clone();
        other.block_hash = B256::repeat_byte(0xee);
        assert_ne!(digest_key(&task, None), digest_key(&other, None));
    }

    #[test]
    fn digest_key_distinguishes_calldata() {
        let task = create_test_task_data();
        let mut other = task.clone();
        other.call_data.push(0x00);
        assert_ne!(digest_key(&task, None), digest_key(&other, None));
    }

    /// A tree's root signs its expiry, so the same task signed flat or under two expiries
    /// yields three different digests and must never share a cache entry.
    #[test]
    fn digest_key_distinguishes_nested_expiries() {
        let task = create_test_task_data();
        let early = NestedSpec { expiry_block: 10 };
        let late = NestedSpec { expiry_block: 11 };
        assert_ne!(digest_key(&task, None), digest_key(&task, Some(&early)));
        assert_ne!(
            digest_key(&task, Some(&early)),
            digest_key(&task, Some(&late))
        );
    }

    #[test]
    fn test_providers_prebuilt_for_each_chain() {
        let mut urls = HashMap::new();
        urls.insert(ChainRole::L1, "https://example.com".to_string());
        urls.insert(ChainRole::L2, "https://l2.example.com".to_string());
        let validator = GasKillerValidator::with_chain_rpc_urls(urls);

        assert!(validator.providers.contains_key(&ChainRole::L1));
        assert!(validator.providers.contains_key(&ChainRole::L2));
    }

    #[test]
    fn test_speculative_target() {
        // depth 0 → build the tip
        assert_eq!(GasKillerValidator::speculative_target(100, 0), Some(100));
        // depth N → N blocks behind head
        assert_eq!(GasKillerValidator::speculative_target(100, 3), Some(97));
        // head - depth == 0 (genesis) → nothing to build
        assert_eq!(GasKillerValidator::speculative_target(2, 2), None);
        // depth deeper than head → no underflow
        assert_eq!(GasKillerValidator::speculative_target(1, 5), None);
    }

    #[test]
    fn prebuild_runs_only_where_analysis_uses_the_chain_rpc() {
        let chain = HashMap::from([
            (ChainRole::L1, "https://l1.example".to_string()),
            (ChainRole::L2, "https://l2.example".to_string()),
        ]);
        let sim = HashMap::from([
            (ChainRole::L1, "http://sim-node:8545".to_string()),
            (ChainRole::L2, "https://l2.example".to_string()),
        ]);
        assert!(!prebuild_applies(&chain, &sim, ChainRole::L1));
        assert!(prebuild_applies(&chain, &sim, ChainRole::L2));
        assert!(prebuild_applies(&chain, &HashMap::new(), ChainRole::L1));
    }

    #[test]
    fn test_executor_cache_capacity_covers_window_per_chain() {
        let window = crate::config::block_stale_measure() as usize;
        let one = executor_cache_capacity(1);
        let two = executor_cache_capacity(2);
        // Each chain gets at least a full staleness window of slots.
        assert!(one >= window);
        assert_eq!(two, one * 2);
    }

    /// Two tasks identical but for `msg.value` trace the same storage updates, yet the contract
    /// checks a digest that binds the value, so neither may reuse the other's.
    #[test]
    fn the_digest_key_and_digest_bind_the_task_value() {
        let storage_updates = vec![0x01, 0x02, 0x03, 0x04];
        let funded = create_test_task_data();
        let unfunded = GasKillerTaskData {
            value: U256::ZERO,
            ..funded.clone()
        };
        assert_ne!(digest_key(&funded, None), digest_key(&unfunded, None));
        assert_ne!(
            funded.build_payload_hash(&storage_updates, TraceGas::default()),
            unfunded.build_payload_hash(&storage_updates, TraceGas::default())
        );
    }

    /// A local anvil, killed when dropped.
    struct LocalAnvil {
        child: std::process::Child,
        url: String,
    }

    impl Drop for LocalAnvil {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    const SEPOLIA: u64 = 11_155_111;

    /// Spawns anvil as Sepolia, whose fork schedule gas-analyzer knows, and waits for it.
    async fn spawn_anvil() -> LocalAnvil {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        let child = std::process::Command::new("anvil")
            .args([
                "--port",
                &port.to_string(),
                "--chain-id",
                &SEPOLIA.to_string(),
            ])
            // As gas-analyzer's own anvil tests run it.
            .args(["--hardfork", "osaka", "--silent"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("anvil on PATH");
        let anvil = LocalAnvil {
            child,
            url: format!("http://127.0.0.1:{port}"),
        };
        let provider = ProviderBuilder::new().connect_http(anvil.url.parse().unwrap());
        for _ in 0..100 {
            if provider.get_block_number().await.is_ok() {
                return anvil;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("anvil did not start");
    }

    /// Full validation against a local chain: the anchor check, the trace and the digest.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "spawns a local anvil; requires foundry on PATH"]
    async fn test_full_validation_with_rpc() {
        let anvil = spawn_anvil().await;
        let provider = ProviderBuilder::new().connect_http(anvil.url.parse().unwrap());
        let target = Address::from([0x11; 20]);
        // SSTORE(0, 1), then STOP.
        let code = alloy::primitives::Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x00]);
        provider
            .raw_request::<_, ()>("anvil_setCode".into(), (target, code))
            .await
            .expect("anvil_setCode");
        provider
            .raw_request::<_, serde_json::Value>("evm_mine".into(), ())
            .await
            .expect("evm_mine");
        let height = provider.get_block_number().await.unwrap();
        let anchor = provider
            .get_block_by_number(height.into())
            .await
            .unwrap()
            .unwrap()
            .header
            .hash;
        let task = GasKillerTaskData {
            target_address: target,
            value: U256::ZERO,
            block_height: height,
            block_hash: anchor,
            chain_id: SEPOLIA,
            ..create_test_task_data()
        };
        let validator = GasKillerValidator::with_rpc_url(anvil.url.clone());

        let digest = validator
            .expected_digest_for_task(&task)
            .await
            .expect("a call that writes has a digest");
        assert_ne!(digest, Digest::from([0u8; 32]));

        let reorged = GasKillerTaskData {
            block_hash: B256::repeat_byte(0xee),
            ..task
        };
        let error = validator
            .expected_digest_for_task(&reorged)
            .await
            .expect_err("the node sees another block at the anchor height");
        assert_eq!(
            ValidationErrorClass::of(&error),
            ValidationErrorClass::Infra
        );
    }

    /// A call the EVM fails counts as the task's own only once its trace is checked against the
    /// task: then it carries the gas it failed under, and a trace at another anchor hash is a
    /// retryable mismatch rather than a failure to sign.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "spawns a local anvil; requires foundry on PATH"]
    async fn a_failed_call_is_the_tasks_only_at_its_anchor() {
        let anvil = spawn_anvil().await;
        let provider = ProviderBuilder::new().connect_http(anvil.url.parse().unwrap());
        let target = Address::from([0x10; 20]);
        // SSTORE(0, 1), then REVERT: a write the EVM rolls back.
        let code = alloy::primitives::Bytes::from_static(&[
            0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xfd,
        ]);
        provider
            .raw_request::<_, ()>("anvil_setCode".into(), (target, code))
            .await
            .expect("anvil_setCode");
        provider
            .raw_request::<_, serde_json::Value>("evm_mine".into(), ())
            .await
            .expect("evm_mine");
        let height = provider.get_block_number().await.unwrap();
        let anchor = provider
            .get_block_by_number(height.into())
            .await
            .unwrap()
            .unwrap()
            .header
            .hash;
        let task = GasKillerTaskData {
            target_address: target,
            call_data: vec![0xde, 0xad, 0xbe, 0xef],
            value: U256::ZERO,
            block_height: height,
            block_hash: anchor,
            chain_id: SEPOLIA,
            ..create_test_task_data()
        };
        let validator = GasKillerValidator::with_rpc_url(anvil.url.clone());

        let error = validator
            .flat_trace_at(&anvil.url, &task, Some(1_000_000), true)
            .await
            .expect_err("the call reverts");
        assert!(has_nothing_to_sign(&error), "{error:#}");
        assert_eq!(
            nothing_to_sign_under(&error),
            Some(TraceGas {
                gas_limit: 1_000_000,
                block_gas_limit: 0
            }),
            "{error:#}"
        );

        let elsewhere = GasKillerTaskData {
            block_hash: B256::repeat_byte(0xee),
            ..task.clone()
        };
        let error = validator
            .flat_trace_at(&anvil.url, &elsewhere, Some(1_000_000), true)
            .await
            .expect_err("the trace's anchor isn't the task's");
        assert!(!has_nothing_to_sign(&error), "{error:#}");
        assert_eq!(
            ValidationErrorClass::of(&error),
            ValidationErrorClass::Infra
        );
        assert!(crate::anchor_moved(&error), "{error:#}");

        let error = validator
            .tree_trace(
                &elsewhere,
                &NestedSpec {
                    expiry_block: height + 10,
                },
                true,
            )
            .await
            .expect_err("the trace's anchor isn't the task's");
        assert!(!has_nothing_to_sign(&error), "{error:#}");
    }

    #[test]
    fn an_analysis_that_applies_nothing_is_refused() {
        let target = Address::from([7u8; 20]);
        let err = ensure_program_applies_something(0, target, 4242)
            .expect_err("a program with no operations must not reach the quorum");
        let message = err.to_string();
        // The task's stored error is what the client reads, so it has to name the call it refused.
        assert!(
            message.contains(&target.to_string()) && message.contains("4242"),
            "the refusal should name the call it applies to: {message}"
        );
        assert_eq!(
            ValidationErrorClass::of(&err),
            ValidationErrorClass::Deterministic
        );
    }

    #[test]
    fn a_deterministic_failure_is_recognised_under_added_context() {
        let err = deterministic("no state updates").context("Gas analysis failed");
        assert_eq!(
            ValidationErrorClass::of(&err),
            ValidationErrorClass::Deterministic
        );
    }

    /// A reverted or halted call fails the same way at the same block on every node.
    #[test]
    fn an_evm_failure_is_deterministic() {
        let err = gas_analysis_failed(anyhow::Error::new(gas_analyzer::EvmFailure::new(
            "reverted",
        )));
        assert_eq!(
            ValidationErrorClass::of(&err),
            ValidationErrorClass::Deterministic
        );
    }

    /// An unmarked error may be the endpoint's fault, so it must stay retryable.
    #[test]
    fn an_unmarked_error_is_infra() {
        let err = anyhow::anyhow!("Gas analysis failed: error sending request");
        assert_eq!(ValidationErrorClass::of(&err), ValidationErrorClass::Infra);
    }

    #[test]
    fn an_analysis_that_applies_one_operation_is_accepted() {
        ensure_program_applies_something(1, Address::from([7u8; 20]), 4242)
            .expect("a single operation is work worth signing");
    }

    #[test]
    fn test_build_payload_hash_deterministic() {
        let task_data = create_test_task_data();
        let storage_updates = vec![0x01, 0x02, 0x03, 0x04];

        let hash1 = task_data.build_payload_hash(&storage_updates, TraceGas::default());
        let hash2 = task_data.build_payload_hash(&storage_updates, TraceGas::default());

        assert_eq!(hash1, hash2);
        assert_ne!(hash1, Digest::from([0u8; 32]));
    }

    #[test]
    fn test_build_payload_hash_different_inputs() {
        let task_data = create_test_task_data();

        let hash1 = task_data.build_payload_hash(&[0x01, 0x02], TraceGas::default());
        let hash2 = task_data.build_payload_hash(&[0x03, 0x04], TraceGas::default());

        assert_ne!(hash1, hash2);
    }

    fn phases(extraction: Extraction, executor_cache_hit: bool) -> AnalysisPhases {
        AnalysisPhases {
            extraction,
            executor_cache_hit,
            timings: EncodePhaseTimings {
                trace_fetch: Duration::from_millis(1500),
                parse: Duration::from_millis(300),
                executor_build: Duration::from_millis(80),
                prefetch: Duration::from_millis(40),
                revm_estimate: Duration::from_millis(60),
            },
        }
    }

    #[test]
    fn the_struct_log_path_reports_every_phase_under_its_extraction_label() {
        let metrics = ValidatorMetrics::new();
        metrics.observe_analysis(&phases(Extraction::StructLog, false));

        let output = metrics.encode();
        for phase in [
            "trace_fetch",
            "parse",
            "executor_build",
            "state_prefetch",
            "revm_estimate",
        ] {
            assert!(
                output.contains(&format!(
                    "gas_killer_evmsketch_{phase}_seconds_count{{extraction=\"struct_log\"}} 1"
                )),
                "{phase} must be observed on the struct-log path"
            );
        }
        assert!(output.contains("gas_killer_evmsketch_executor_cache_total{result=\"miss\"} 1"));
    }

    /// The net form fetches no struct-log trace, so it must leave the parse series untouched
    /// rather than observing a zero. An invented zero would drag the parse percentiles down and
    /// hide exactly the saving this label exists to measure.
    #[test]
    fn the_net_form_leaves_the_parse_series_empty() {
        let metrics = ValidatorMetrics::new();
        metrics.observe_analysis(&phases(Extraction::PrestateNet, true));

        let output = metrics.encode();
        assert!(
            output.contains(
                "gas_killer_evmsketch_trace_fetch_seconds_count{extraction=\"prestate_net\"} 1"
            ),
            "the net form still reads two tracers"
        );
        assert!(
            !output
                .contains("gas_killer_evmsketch_parse_seconds_count{extraction=\"prestate_net\"}"),
            "no parse series may exist for a path that never parses"
        );
        assert!(output.contains("gas_killer_evmsketch_executor_cache_total{result=\"hit\"} 1"));
    }

    /// A fallback pays for both paths, so it must report a parse cost — under its own label, so
    /// it never masquerades as a cheap net-form run.
    #[test]
    fn a_prestate_fallback_reports_a_parse_cost_under_its_own_label() {
        let metrics = ValidatorMetrics::new();
        metrics.observe_analysis(&phases(Extraction::PrestateFallback, false));

        let output = metrics.encode();
        assert!(output.contains(
            "gas_killer_evmsketch_parse_seconds_count{extraction=\"prestate_fallback\"} 1"
        ));
        assert!(
            !output.contains("extraction=\"prestate_net\""),
            "a fallback is not a net-form run"
        );
    }

    #[test]
    fn digest_cache_outcomes_are_counted_separately() {
        let metrics = ValidatorMetrics::new();
        metrics.observe_digest_cache(true);
        metrics.observe_digest_cache(true);
        metrics.observe_digest_cache(false);

        let output = metrics.encode();
        assert!(output.contains("gas_killer_evmsketch_digest_cache_total{result=\"hit\"} 2"));
        assert!(output.contains("gas_killer_evmsketch_digest_cache_total{result=\"miss\"} 1"));
    }
}
