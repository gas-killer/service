//! Manual slashing: decide whether a signed round was fraudulent and, if it was, render the
//! `GasKillerSlasher.slash` call that ejects its signers.
//!
//! There is no watcher. An operator with the `ADMIN_KEY` asks about one task
//! (`POST /admin/slash/check`, or `cargo run -p scripts --bin slash`) and gets back a verdict:
//!
//! - **honest**: re-executing the task's signed inputs reproduces the signed digest.
//! - **fraud**: it doesn't, or the call reverts or changes nothing at the anchor, so an honest
//!   trace has nothing to sign. The report carries the evidence and the `slash` calldata for the
//!   slashing authority (a multisig) to submit. The router never sends it.
//! - **inconclusive**: the task can never be judged here, so nobody should be slashed for it: its
//!   anchor block was reorged; the simulation endpoint doesn't have the signed anchor, or the
//!   round's own trace ran at another hash than the signed one (a fork never has it, so a
//!   deployment simulating on one can't convict); the router now runs a different encoding,
//!   simulation profile, gas-analyzer revision or nesting cost model than the round did; the
//!   round predates the recorded trace context, its gas limits, its analyzer revision or the
//!   hash its trace ran at; the re-execution resolved
//!   other gas limits than the round's; an honest trace splits the call into frames the round
//!   signed as one (both settle the same call, so the split alone shows no wrong state); or the
//!   trace failed deterministically for another reason.
//! - **retry**: a transient failure (an RPC error, an endpoint lagging or mid-reorg, a check
//!   past its timeout or queued too long behind another) stopped the check; running it again may
//!   reach a verdict.
//!
//! Checks run one at a time on a runtime of their own ([`SlashChecker`]). Naming the signers of
//! a fraud reads the registry's state at the round's reference block and searches back for its
//! deployment block, so the chain RPC must be an archive node: a pruned one answers `retry` for
//! every fraud, saying so. It also replays the registry's membership events since deployment;
//! what a check reads is kept ([`OperatorSets`]), so a later check reads only newer blocks, and
//! one that ran out of time carries on where it stopped when it is run again.
//!
//! The re-execution is the same trace the operators ran (`GasKillerValidator::retrace`), at the
//! signed anchor block and under the gas limits an honest party resolves there, so the verdict is
//! as trustworthy as this
//! router's RPC. `GasKillerSlasher` then proves on-chain that the accused
//! are exactly the signers of the digest; it can't check the verdict itself.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::{SolCall, SolEvent};
use gas_killer_common::bindings::gaskillersdk::GasKillerSDK;
use gas_killer_common::bindings::gaskillerslasher::GasKillerSlasher;
use gas_killer_common::config::{
    self, sim_profile, sim_profile_label, state_encoding, state_encoding_label,
};
use gas_killer_common::{
    BundleProof, GasKillerTaskData, GasKillerValidator, NestedSpec, TaskBundle, TraceContext,
    TracePool, ValidationErrorClass, has_nothing_to_sign, nothing_to_sign_under,
};
use serde::{Deserialize, Serialize};

use crate::store::SqliteStore;

sol! {
    event OperatorRegistered(address indexed operator, uint256 weight);
    event OperatorDeregistered(address indexed operator, uint256 weight);
}

/// What a re-execution concluded about a signed round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Honest,
    Fraud,
    /// The round can never be judged here; nobody should be slashed for it.
    Inconclusive,
    /// The check hit a transient failure (an RPC error, a lagging or reorging endpoint); running
    /// it again may reach a verdict.
    Retry,
}

/// The fields of `GasKillerSlasher`'s `SlashEvidence` and `TracedInputs`, flattened, as the
/// slashing authority submits them to `slash`. `inputs_hash` is the commitment as signed;
/// `caller`, `anchor_block_*`, `call_data` and the gas limits are its preimage, with an empty
/// authorization list (a task never carries one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SlashEvidenceView {
    #[schema(value_type = gas_killer_common::openapi::Address)]
    pub target: Address,
    pub transition_index: u64,
    #[schema(value_type = gas_killer_common::openapi::HexBytes)]
    pub target_function: Bytes,
    #[schema(value_type = gas_killer_common::openapi::HexBytes)]
    pub inputs_hash: B256,
    #[schema(value_type = gas_killer_common::openapi::HexBytes)]
    pub storage_updates: Bytes,
    #[schema(value_type = gas_killer_common::openapi::HexUint256)]
    pub value: U256,
    #[schema(value_type = gas_killer_common::openapi::Address)]
    pub caller: Address,
    pub anchor_block_number: u64,
    #[schema(value_type = gas_killer_common::openapi::HexBytes)]
    pub anchor_block_hash: B256,
    #[schema(value_type = gas_killer_common::openapi::HexBytes)]
    pub call_data: Bytes,
    /// The transaction gas limit the call was traced under.
    pub gas_limit: u64,
    /// The block gas limit it was traced under, or zero for the anchor block's own.
    pub block_gas_limit: u64,
    #[schema(value_type = gas_killer_common::openapi::HexUint256)]
    pub s: U256,
    #[schema(value_type = gas_killer_common::openapi::Address)]
    pub r_addr: Address,
    #[schema(value_type = Vec<gas_killer_common::openapi::Address>)]
    pub non_signers: Vec<Address>,
    pub ref_block: u64,
}

/// The answer to `POST /admin/slash/check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SlashCheckReport {
    pub verdict: Verdict,
    /// Why the verdict is what it is, in a sentence.
    pub reason: String,
    pub task_id: String,
    /// The digest the quorum signed.
    #[schema(value_type = Option<gas_killer_common::openapi::HexBytes>)]
    pub signed_digest: Option<B256>,
    /// The digest an honest trace of the signed inputs produces, when the trace ran.
    #[schema(value_type = Option<gas_killer_common::openapi::HexBytes>)]
    pub recomputed_digest: Option<B256>,
    /// The signed inputs and signature, once the stored record reproduces the signed digest.
    pub evidence: Option<SlashEvidenceView>,
    /// For a fraud verdict: every operator that signed, ascending, i.e. the `accused` argument.
    #[schema(value_type = Vec<gas_killer_common::openapi::Address>)]
    pub signers: Vec<Address>,
    /// For a fraud verdict: `GasKillerSlasher.slash(evidence, inputs, signers, reasonUri)` calldata.
    #[schema(value_type = Option<gas_killer_common::openapi::HexBytes>)]
    pub slash_calldata: Option<Bytes>,
}

/// The longest one check may run, once it has its turn, before it answers `retry`.
pub const SLASH_CHECK_TIMEOUT: Duration = Duration::from_secs(300);
/// The longest a check waits for the one before it to finish before it answers `retry`.
pub const SLASH_QUEUE_TIMEOUT: Duration = Duration::from_secs(300);

/// Runs slash checks off the router's signing runtime, one at a time, each bounded by a timeout.
///
/// A check is a full trace plus a replay of the registry's history, and an admin asking about
/// many tasks at once must not hold the workers or the trace slots that drive the signing rounds.
/// So the router gives checks a runtime of their own ([`TracePool`] of one), and every read a
/// check makes, on either RPC, runs inside its timeout: an endpoint that stops answering ends
/// the check with `retry` rather than hanging the request.
#[derive(Clone)]
pub struct SlashChecker {
    validator: Arc<GasKillerValidator>,
    /// Where checks run; `None` runs them on the caller's runtime (tests).
    runtime: Option<TracePool>,
    /// One check at a time.
    gate: Arc<tokio::sync::Semaphore>,
    queue_timeout: Duration,
    timeout: Duration,
    /// The registries' replayed membership, kept between checks.
    operator_sets: Arc<OperatorSets>,
}

impl SlashChecker {
    pub fn new(validator: Arc<GasKillerValidator>, runtime: Option<TracePool>) -> Self {
        Self {
            validator,
            runtime,
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            queue_timeout: SLASH_QUEUE_TIMEOUT,
            timeout: SLASH_CHECK_TIMEOUT,
            operator_sets: Arc::default(),
        }
    }

    /// Overrides how long a check may wait for its turn, and then run.
    pub fn with_timeouts(mut self, queue: Duration, run: Duration) -> Self {
        self.queue_timeout = queue;
        self.timeout = run;
        self
    }

    pub fn validator(&self) -> &GasKillerValidator {
        &self.validator
    }

    /// Runs `work`, the check of `task_id`, once the checks before it are done, on the checks'
    /// runtime. Waiting too long for its turn, or running too long once it has it, answers
    /// `retry`; the run's clock starts only once it has its turn.
    async fn bounded<F>(&self, task_id: &str, work: F) -> Result<SlashCheckReport, CheckError>
    where
        F: Future<Output = Result<SlashCheckReport, CheckError>> + Send + 'static,
    {
        let retry = |reason: String| {
            Ok(SlashCheckReport {
                verdict: Verdict::Retry,
                reason,
                task_id: task_id.to_owned(),
                signed_digest: None,
                recomputed_digest: None,
                evidence: None,
                signers: Vec::new(),
                slash_calldata: None,
            })
        };
        let gate = Arc::clone(&self.gate);
        let Ok(turn) = tokio::time::timeout(self.queue_timeout, gate.acquire_owned()).await else {
            return retry(format!(
                "another slash check held the router for {}s; run this one again",
                self.queue_timeout.as_secs()
            ));
        };
        let turn = turn.expect("the slash gate is never closed");
        // The turn goes with the work: a check aborted at its deadline gives up its turn only
        // once it has actually stopped, which may be after the timeout if it was mid-computation,
        // so the next check never waits on its runtime with its own clock running.
        let work = async move {
            let _turn = turn;
            work.await
        };
        let run = async {
            match &self.runtime {
                Some(runtime) => runtime.run(work).await,
                None => work.await,
            }
        };
        // Dropping `run` at the deadline aborts the check, wherever it is waiting.
        match tokio::time::timeout(self.timeout, run).await {
            Ok(report) => report,
            Err(_) => retry(format!(
                "the check did not finish within {}s (an RPC that stopped answering, a trace \
                 too heavy for the budget, or a long registry history to replay: the part \
                 replayed is kept, so running the check again carries on from there)",
                self.timeout.as_secs()
            )),
        }
    }
}

/// Why a check couldn't run at all, as opposed to concluding `inconclusive`.
#[derive(Debug)]
pub enum CheckError {
    NotFound,
    NoSignedRound,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for CheckError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e)
    }
}

/// Re-executes task `task_id`'s signed inputs and reports whether the quorum signed what they
/// produce. `reason_uri` is embedded in the rendered `slash` call.
///
/// Runs through `checker`: after any check already running, off the signing runtime, and within
/// its timeout ([`SlashChecker`]).
pub async fn check_task(
    store: &SqliteStore,
    checker: &SlashChecker,
    task_id: &str,
    reason_uri: &str,
) -> Result<SlashCheckReport, CheckError> {
    let (store, validator) = (store.clone(), Arc::clone(&checker.validator));
    let sets = Arc::clone(&checker.operator_sets);
    let (id, reason_uri) = (task_id.to_owned(), reason_uri.to_owned());
    checker
        .bounded(task_id, async move {
            run_check(&store, &validator, &sets, &id, &reason_uri).await
        })
        .await
}

/// [`check_task`]'s check itself.
async fn run_check(
    store: &SqliteStore,
    validator: &GasKillerValidator,
    operator_sets: &OperatorSets,
    task_id: &str,
    reason_uri: &str,
) -> Result<SlashCheckReport, CheckError> {
    let task = store.get_task(task_id).await?.ok_or(CheckError::NotFound)?;
    let bundle: TaskBundle = match task.bundle.as_deref() {
        Some(json) => {
            serde_json::from_str(json).map_err(|e| anyhow::anyhow!("stored bundle: {e}"))?
        }
        None => return Err(CheckError::NoSignedRound),
    };

    let mut report = SlashCheckReport {
        verdict: Verdict::Inconclusive,
        reason: String::new(),
        task_id: task_id.to_owned(),
        signed_digest: Some(bundle.msg_hash),
        recomputed_digest: None,
        evidence: None,
        signers: Vec::new(),
        slash_calldata: None,
    };
    let inconclusive = |mut report: SlashCheckReport, reason: String| {
        report.reason = reason;
        Ok(report)
    };
    let retry = |mut report: SlashCheckReport, reason: String| {
        report.verdict = Verdict::Retry;
        report.reason = reason;
        Ok(report)
    };

    if bundle.nested.is_some() {
        return inconclusive(
            report,
            "nested trees sign a Merkle root, which the slasher does not accept yet".into(),
        );
    }
    let Some(trace) = bundle.trace.clone() else {
        return inconclusive(
            report,
            "the round predates recorded trace context (SDK v0.3.0)".into(),
        );
    };
    let Some(gas) = trace.gas else {
        return inconclusive(
            report,
            "the round predates the inputs commitment binding its gas limits".into(),
        );
    };
    let BundleProof::Schnorr {
        s,
        r_addr,
        non_signers,
    } = bundle.proof.clone()
    else {
        return inconclusive(
            report,
            "the round is not an aggregate Schnorr signature".into(),
        );
    };

    let signed = GasKillerTaskData {
        storage_updates: bundle.storage_updates.clone(),
        transition_index: bundle.transition_index,
        target_address: bundle.target_address,
        call_data: task.request.call_data.clone(),
        from_address: task.request.from_address,
        value: bundle.value,
        block_height: trace.block_height,
        block_hash: trace.block_hash,
        chain_id: bundle.chain_id,
    };

    // The stored record must reproduce the signed digest, or there is nothing to hold anyone to.
    let rebuilt = B256::from(signed.build_payload_hash(&bundle.storage_updates, gas).0);
    if signed.inputs_hash(gas) != bundle.inputs_hash || rebuilt != bundle.msg_hash {
        return inconclusive(
            report,
            "the stored task does not reproduce the signed digest".into(),
        );
    }

    // From here on the record opens the signed commitment, so it is evidence a slasher accepts.
    report.evidence = Some(SlashEvidenceView {
        target: bundle.target_address,
        transition_index: bundle.transition_index,
        target_function: Bytes::copy_from_slice(bundle.target_function.as_slice()),
        inputs_hash: bundle.inputs_hash,
        storage_updates: bundle.storage_updates.clone(),
        value: bundle.value,
        caller: signed.from_address,
        anchor_block_number: trace.block_height,
        anchor_block_hash: trace.block_hash,
        call_data: Bytes::from(signed.call_data.clone()),
        gas_limit: gas.gas_limit,
        block_gas_limit: gas.block_gas_limit,
        s,
        r_addr,
        non_signers: non_signers.clone(),
        ref_block: u64::from(bundle.reference_block_number),
    });

    // Re-executing under different consensus parameters would convict honest operators.
    let encoding = state_encoding_label(state_encoding());
    let profile = sim_profile_label(sim_profile());
    if trace.state_encoding != encoding || trace.sim_profile != profile {
        return inconclusive(
            report,
            format!(
                "the round ran under STATE_ENCODING={} GK_SIM_PROFILE={}, this router runs {encoding}/{profile}",
                trace.state_encoding, trace.sim_profile
            ),
        );
    }

    // The analyzer derives the program, and for a tree the cost model decides the split: under
    // others an honest round can re-trace to other bytes.
    let analyzer = config::GAS_ANALYZER_REV;
    match trace.analyzer_rev.as_deref() {
        None => {
            return inconclusive(
                report,
                "the round predates recording its gas-analyzer revision".into(),
            );
        }
        Some(rev) if rev != analyzer || analyzer == "unknown" => {
            return inconclusive(
                report,
                format!("the round ran gas-analyzer {rev}, this router runs {analyzer}"),
            );
        }
        Some(_) => {}
    }

    if let Err(reason) = traced_at_anchor(&trace) {
        return inconclusive(report, reason);
    }
    if trace.nested_expiry.is_some() {
        let model = config::nesting_cost_model_label();
        if trace.nesting_cost_model.as_deref() != Some(model.as_str()) {
            return inconclusive(
                report,
                format!(
                    "the round priced its frames with nesting cost model {:?}, this router \
                     uses {model}",
                    trace.nesting_cost_model
                ),
            );
        }
    }

    let chain = match validator
        .detect_chain_for_address(signed.target_address)
        .await
    {
        Ok(chain) => chain,
        Err(e) => return retry(report, format!("reading the target's chain: {e:#}")),
    };
    let canonical = match validator.block_hash(chain, signed.block_height).await {
        Ok(hash) => hash,
        Err(e) => return retry(report, format!("reading the anchor block's hash: {e:#}")),
    };
    if canonical != signed.block_hash {
        return inconclusive(
            report,
            format!(
                "block {} was reorged: the round anchored to {}, the chain now has {canonical}",
                signed.block_height, signed.block_hash
            ),
        );
    }

    // The re-execution runs on the simulation endpoint, which may be a separate node or a fork.
    // Only a trace at the signed block itself can judge the round, so its hash there must be the
    // signed one; a fork's never is.
    match validator.sim_block_hash(chain, signed.block_height).await {
        Ok(hash) if hash == signed.block_hash => {}
        Ok(hash) => {
            return inconclusive(
                report,
                format!(
                    "the simulation endpoint has block {} at {hash}, not the signed anchor {}: \
                     its state there isn't the round's (a fork, or a diverged node)",
                    signed.block_height, signed.block_hash
                ),
            );
        }
        Err(e) => {
            return retry(
                report,
                format!("reading the anchor on the simulation endpoint: {e:#}"),
            );
        }
    }

    // Re-execute the round exactly as it was traced (a round announced for nested settlement was
    // traced as a tree even when it came out as one frame), under the gas limits an honest party
    // resolves at the anchor, so a revert or out-of-gas is the signed call's own.
    let nested = trace
        .nested_expiry
        .map(|expiry_block| NestedSpec { expiry_block });
    let retraced = validator
        .retrace(&signed, nested.as_ref())
        .await
        .map(|r| (r.digest, r.gas, r.split));
    // An honest trace that has nothing to sign (the call reverts, or changes nothing, at a valid
    // anchor) convicts the quorum as surely as one that signs other bytes. A transient failure
    // is worth a retry; any other says nothing about the signers.
    let fraud_reason = match retraced {
        Ok((recomputed, retraced_gas, split)) => {
            // The limits follow from the anchor block and the profile, both checked above. A round
            // signed under others wasn't traced as an honest party traces, and judging it under
            // the honest limits would judge a different call than the quorum signed.
            if retraced_gas != gas {
                return inconclusive(
                    report,
                    format!(
                        "the re-execution ran under gas limits {retraced_gas:?}, the round under \
                         {gas:?}"
                    ),
                );
            }
            // The round settled flat (a nested bundle stops the check above), so a split here
            // means only the frames differ. Flat or nested, the callee's effects land: run
            // natively or replayed from its frame. The split alone shows no wrong state.
            if let Some(frames) = split {
                return inconclusive(
                    report,
                    format!(
                        "an honest trace splits the call into {frames} frames, the round signed \
                         one; both settle the same call, so the split alone shows no wrong state"
                    ),
                );
            }
            let recomputed = B256::from(recomputed.0);
            report.recomputed_digest = Some(recomputed);
            if recomputed == bundle.msg_hash {
                report.verdict = Verdict::Honest;
                report.reason =
                    "re-executing the signed inputs reproduces the signed program".into();
                return Ok(report);
            }
            "re-executing the signed inputs produces a different program than the quorum signed"
                .to_owned()
        }
        // Only a failure observed on the signed call at the signed anchor, under the round's gas,
        // convicts: the endpoint could have moved between the anchor check above and the trace.
        Err(e) if has_nothing_to_sign(&e) => match nothing_to_sign_under(&e) {
            Some(failed_gas) if failed_gas == gas => format!(
                "re-executing the signed inputs leaves nothing to sign, yet the quorum signed a \
                 program: {e:#}"
            ),
            Some(failed_gas) => {
                return inconclusive(
                    report,
                    format!(
                        "the re-execution found nothing to sign under gas limits {failed_gas:?}, \
                         the round ran under {gas:?}: {e:#}"
                    ),
                );
            }
            None => {
                return inconclusive(
                    report,
                    format!(
                        "the re-execution found nothing to sign, but in a trace not confirmed to \
                         be of the signed call at its anchor: {e:#}"
                    ),
                );
            }
        },
        Err(e) => {
            let reason = format!("the re-execution failed: {e:#}");
            return match ValidationErrorClass::of(&e) {
                ValidationErrorClass::Deterministic => inconclusive(report, reason),
                ValidationErrorClass::Infra | ValidationErrorClass::Timeout => {
                    retry(report, reason)
                }
            };
        }
    };

    // Fraud: name every signer and render the slash.
    let provider = validator
        .chain_provider(chain)
        .ok_or_else(|| anyhow::anyhow!("no provider for chain {chain}"))?
        .clone();
    // The registry the round was signed against: the target may have switched since.
    let reference_block = u64::from(bundle.reference_block_number);
    let registry = match GasKillerSDK::new(signed.target_address, provider.clone())
        .schnorrRegistry()
        .call()
        .block(reference_block.into())
        .await
    {
        Ok(registry) => registry,
        Err(e) => {
            return retry(
                report,
                format!(
                    "schnorrRegistry() on {} at block {reference_block}: {e} {ARCHIVE_NOTE}",
                    signed.target_address
                ),
            );
        }
    };
    let members = match operator_set_at(
        &provider,
        operator_sets,
        bundle.chain_id,
        registry,
        reference_block,
    )
    .await
    {
        Ok(members) => members,
        Err(e) => {
            return retry(
                report,
                format!(
                    "replaying the operator set: {e:#} {ARCHIVE_NOTE} The part replayed is \
                     kept, so running the check again carries on from there."
                ),
            );
        }
    };
    let non_signer_set: BTreeSet<Address> = non_signers.iter().copied().collect();
    if !non_signer_set.is_subset(&members) {
        return inconclusive(
            report,
            "a recorded non-signer was not in the operator set at the reference block".into(),
        );
    }
    let signers: Vec<Address> = members.difference(&non_signer_set).copied().collect();
    // The slasher reverts on an empty signer list, and a quorum of nobody signed nothing: the
    // replayed operator set must be wrong.
    if signers.is_empty() {
        return inconclusive(
            report,
            format!(
                "{fraud_reason}, but replaying registry {registry}'s operator set at block \
                 {reference_block} leaves no signers to name"
            ),
        );
    }

    let evidence = report.evidence.clone().expect("set above");
    report.slash_calldata = Some(slash_calldata(&evidence, &signers, reason_uri));
    report.signers = signers;
    report.verdict = Verdict::Fraud;
    report.reason = fraud_reason;
    Ok(report)
}

/// Appended to a failed read of the registry's history: naming the signers reads the registry's
/// state at the round's reference block and searches back for its deployment block, which a
/// pruned node can't serve.
const ARCHIVE_NOTE: &str = "(naming the signers reads the registry's state at the round's \
                            reference block and earlier, so the chain RPC must be an archive \
                            node)";

/// The most blocks one `eth_getLogs` call spans. Hosted RPCs cap the range or the result count
/// of a single call, so the replay pages; a page the RPC still refuses is halved and retried.
const LOG_PAGE_BLOCKS: u64 = 10_000;

/// How far below the chain head a replay's progress is kept between checks: nearer blocks may
/// still be reorged, so they are read afresh each time.
const REPLAY_SETTLED_DEPTH: u64 = 128;

/// One registry's membership changes replayed so far, kept between checks.
#[derive(Debug, Clone)]
struct RegistryReplay {
    /// The registry's deployment block, where the replay starts.
    deployed: u64,
    /// The first block not yet read.
    next: u64,
    /// Every membership change read so far, in chain order: block, operator, registered.
    changes: Vec<(u64, Address, bool)>,
}

/// The registries' replayed membership, kept between slash checks so that each replays only the
/// blocks since the last, and a check that runs out of time keeps the pages it read: the next
/// one carries on from there instead of starting over. Held in memory only; a restarted router
/// replays again.
#[derive(Debug, Default)]
pub struct OperatorSets {
    replays: std::sync::Mutex<HashMap<(u64, Address), RegistryReplay>>,
}

impl OperatorSets {
    fn get(&self, key: (u64, Address)) -> Option<RegistryReplay> {
        self.lock().get(&key).cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(u64, Address), RegistryReplay>> {
        // A panic mid-update leaves at worst a replay whose last page is missing its `next`
        // bump, which is re-read: the map stays usable.
        self.replays.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The membership changes in `logs`, in their order.
fn membership_changes(
    logs: Vec<alloy::rpc::types::Log>,
) -> anyhow::Result<Vec<(u64, Address, bool)>> {
    let mut changes = Vec::new();
    for log in logs {
        let topics = log.topics();
        let (Some(&signature), Some(&operator)) = (topics.first(), topics.get(1)) else {
            continue;
        };
        let block = log
            .block_number
            .ok_or_else(|| anyhow::anyhow!("eth_getLogs returned a log without its block"))?;
        changes.push((
            block,
            Address::from_word(operator),
            signature == OperatorRegistered::SIGNATURE_HASH,
        ));
    }
    Ok(changes)
}

/// The registry's operator set in force at `block` on chain `chain_id`: every identity registered
/// and not since deregistered by the end of that block, replayed from its events. Ascending, as
/// the slasher expects. A slash deregisters too, so it needs no event of its own here.
///
/// The replay starts at the registry's deployment block, found by [`deployment_block`], and
/// reads its logs a page at a time ([`logs_paged`]). What it reads up to
/// [`REPLAY_SETTLED_DEPTH`] below the head is kept in `sets`, page by page.
pub async fn operator_set_at<P: Provider>(
    provider: &P,
    sets: &OperatorSets,
    chain_id: u64,
    registry: Address,
    block: u64,
) -> anyhow::Result<BTreeSet<Address>> {
    operator_set_paged(
        provider,
        sets,
        (chain_id, registry),
        block,
        LOG_PAGE_BLOCKS,
        LOG_RETRY_BACKOFF,
    )
    .await
}

/// [`operator_set_at`], reading up to `page` blocks per call.
async fn operator_set_paged<P: Provider>(
    provider: &P,
    sets: &OperatorSets,
    key: (u64, Address),
    block: u64,
    page: u64,
    backoff: Duration,
) -> anyhow::Result<BTreeSet<Address>> {
    let registry = key.1;
    let filter = Filter::new().address(registry).event_signature(vec![
        OperatorRegistered::SIGNATURE_HASH,
        OperatorDeregistered::SIGNATURE_HASH,
    ]);
    let replay = match sets.get(key) {
        Some(replay) => replay,
        None => {
            let deployed = deployment_block(provider, registry, block).await?;
            let replay = RegistryReplay {
                deployed,
                next: deployed,
                changes: Vec::new(),
            };
            sets.lock().entry(key).or_insert(replay).clone()
        }
    };
    if block < replay.deployed {
        anyhow::bail!("{registry} has no code at block {block}");
    }

    // Read and keep the settled blocks up to `block`, page by page.
    let head = provider
        .get_block_number()
        .await
        .map_err(|e| anyhow::anyhow!("eth_blockNumber: {e}"))?;
    let settled = block.min(head.saturating_sub(REPLAY_SETTLED_DEPTH));
    if replay.next <= settled {
        logs_paged_into(
            provider,
            &filter,
            replay.next,
            settled,
            page,
            backoff,
            |end, logs| {
                let changes = membership_changes(logs)?;
                let mut replays = sets.lock();
                let kept = replays
                    .get_mut(&key)
                    .ok_or_else(|| anyhow::anyhow!("the replay of {registry} was dropped"))?;
                kept.changes.extend(changes);
                kept.next = end + 1;
                Ok(())
            },
        )
        .await?;
    }
    let kept = sets
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("the replay of {registry} was dropped"))?;

    // Blocks past what is kept, read afresh.
    let mut recent = Vec::new();
    if kept.next <= block {
        let logs = logs_paged(provider, &filter, kept.next, block, page, backoff).await?;
        recent = membership_changes(logs)?;
    }

    let mut members = BTreeSet::new();
    for (at, operator, registered) in kept.changes.into_iter().chain(recent) {
        if at > block {
            break;
        }
        if registered {
            members.insert(operator);
        } else {
            members.remove(&operator);
        }
    }
    Ok(members)
}

/// The first block at which `contract` has code, at or before `upto`, over `eth_getCode`.
///
/// It steps back from `upto` in doubling strides until it finds a block without code, then
/// binary-searches the last stride: about 2 log2(age) reads, all within the contract's own
/// lifetime and one stride before it. A node that can't serve very old blocks (a history floor,
/// pre-Bedrock state on an OP chain) is then only asked for them when the contract is that old.
/// Fails if it has no code at `upto`.
async fn deployment_block<P: Provider>(
    provider: &P,
    contract: Address,
    upto: u64,
) -> anyhow::Result<u64> {
    let has_code = |block: u64| async move {
        let code = provider
            .get_code_at(contract)
            .block_id(block.into())
            .await
            .map_err(|e| anyhow::anyhow!("eth_getCode({contract}) at block {block}: {e}"))?;
        Ok::<_, anyhow::Error>(!code.is_empty())
    };
    if !has_code(upto).await? {
        anyhow::bail!("{contract} has no code at block {upto}");
    }
    // Invariant: code at `hi`; none below `lo`.
    let mut hi = upto;
    let mut stride = 1u64;
    let mut lo = loop {
        let probe = hi.saturating_sub(stride);
        if probe == hi {
            break 0;
        }
        if has_code(probe).await? {
            hi = probe;
            stride = stride.saturating_mul(2);
        } else {
            break probe + 1;
        }
    };
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if has_code(mid).await? {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(hi)
}

/// Whether the round's own trace ran at the signed anchor, or why not.
///
/// Off the chain RPC a round doesn't check its trace's anchor hash against the signed one (a
/// fork's never matches), so a simulation node briefly on an orphaned block can have traced other
/// state than the signed anchor's. Only a round that recorded tracing at the signed hash can be
/// judged by a trace there.
fn traced_at_anchor(trace: &TraceContext) -> Result<(), String> {
    match trace.traced_hash {
        Some(hash) if hash == trace.block_hash => Ok(()),
        Some(hash) => Err(format!(
            "the round traced block {} at {hash}, not the signed anchor {}",
            trace.block_height, trace.block_hash
        )),
        None => Err("the round predates recording the hash its trace ran at".into()),
    }
}

/// How many times one page is read before its error counts as lasting.
const LOG_PAGE_ATTEMPTS: u32 = 4;
/// The wait before a page's first retry; it doubles with each further one.
const LOG_RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// How an `eth_getLogs` error reads.
#[derive(Debug, PartialEq, Eq)]
enum LogsRefusal {
    /// The RPC caps a call's block range or result count: a smaller page may pass.
    Cap,
    /// The RPC is throttling: only waiting helps, and a smaller page means more calls.
    RateLimited,
    /// Anything else, possibly transient.
    Other,
}

impl LogsRefusal {
    fn of(error: &str) -> Self {
        let error = error.to_lowercase();
        let any = |needles: &[&str]| needles.iter().any(|n| error.contains(n));
        // Throttling first: a throttling message can say "more than N requests". The status is
        // matched only as one, since a cap error can name block numbers whose digits contain
        // "429".
        if any(&[
            "http 429",
            "status 429",
            "error 429",
            "429 too many",
            "(429)",
            "rate limit",
            "too many requests",
            "throttl",
            "per second",
            "compute unit",
            "requests",
        ]) {
            Self::RateLimited
        } else if any(&[
            "block range",
            "range too",
            "range is too",
            "range exceeds",
            "exceeds max block",
            "more than",
            "too many results",
            "too many logs",
            "response size",
            "too large",
            "limit exceeded for results",
        ]) {
            Self::Cap
        } else {
            Self::Other
        }
    }
}

/// Every log `filter` matches in `from..=to`, in chain order, read up to `page` blocks at a time.
///
/// A page the RPC refuses as too large ([`LogsRefusal::Cap`]) is halved at once, down to a
/// single block. Any other error is retried, waiting `backoff` and then twice as long each time,
/// [`LOG_PAGE_ATTEMPTS`] times in all; if it persists, a page is halved anyway in case the cap
/// is worded in a way not recognized, except when the RPC is throttling, which fails. After each
/// page read, the span doubles back toward `page`, so one bad stretch doesn't leave the rest of
/// the replay crawling, but never past the span the last halving left: an RPC with a fixed range
/// cap, recognized or not, would otherwise refuse every other page.
async fn logs_paged<P: Provider>(
    provider: &P,
    filter: &Filter,
    from: u64,
    to: u64,
    page: u64,
    backoff: Duration,
) -> anyhow::Result<Vec<alloy::rpc::types::Log>> {
    let mut logs = Vec::new();
    logs_paged_into(provider, filter, from, to, page, backoff, |_, page_logs| {
        logs.extend(page_logs);
        Ok(())
    })
    .await?;
    Ok(logs)
}

/// [`logs_paged`], handing each page to `sink` as it is read, with the last block it covers, so
/// a caller can keep what was read before a later page fails or the read is aborted.
async fn logs_paged_into<P: Provider>(
    provider: &P,
    filter: &Filter,
    from: u64,
    to: u64,
    page: u64,
    backoff: Duration,
    mut sink: impl FnMut(u64, Vec<alloy::rpc::types::Log>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let page = page.max(1);
    let mut start = from;
    let mut span = page;
    // The most a page may grow back to: lowered to the span a cap refusal halves to.
    let mut ceiling = page;
    let mut attempts = 0;
    while start <= to {
        let end = start.saturating_add(span - 1).min(to);
        let window = filter.clone().from_block(start).to_block(end);
        let error = match provider.get_logs(&window).await {
            Ok(page_logs) => {
                sink(end, page_logs)?;
                start = end + 1;
                span = span.saturating_mul(2).min(ceiling);
                attempts = 0;
                continue;
            }
            Err(e) => e,
        };
        let refusal = LogsRefusal::of(&error.to_string());
        if refusal == LogsRefusal::Cap && span > 1 {
            span /= 2;
            ceiling = span;
            attempts = 0;
            continue;
        }
        attempts += 1;
        if attempts < LOG_PAGE_ATTEMPTS {
            tokio::time::sleep(backoff * 2u32.pow(attempts - 1)).await;
            continue;
        }
        if refusal == LogsRefusal::Other && span > 1 {
            span /= 2;
            ceiling = span;
            attempts = 0;
            continue;
        }
        anyhow::bail!("eth_getLogs over blocks {start}..={end}: {error}");
    }
    Ok(())
}

/// `GasKillerSlasher.slash(e, t, accused, reasonURI)` calldata: a wrong transition, with the
/// signed `inputsHash` opened by the traced call.
///
/// The slasher's other offense, `slashUnopened` (an `inputsHash` no honest trace opens), is never
/// rendered here: the router only signs commitments it can open, so a check of its own record
/// can't find one.
pub fn slash_calldata(e: &SlashEvidenceView, accused: &[Address], reason_uri: &str) -> Bytes {
    let mut selector = [0u8; 4];
    let n = 4.min(e.target_function.len());
    selector[..n].copy_from_slice(&e.target_function[..n]);
    GasKillerSlasher::slashCall {
        e: GasKillerSlasher::SlashEvidence {
            target: e.target,
            transitionIndex: U256::from(e.transition_index),
            targetFunction: selector.into(),
            inputsHash: e.inputs_hash,
            storageUpdates: e.storage_updates.clone(),
            value: e.value,
            s: e.s,
            Raddr: e.r_addr,
            nonSigners: e.non_signers.clone(),
            refBlock: U256::from(e.ref_block),
        },
        t: GasKillerSlasher::TracedInputs {
            caller: e.caller,
            anchorBlockNumber: U256::from(e.anchor_block_number),
            anchorBlockHash: e.anchor_block_hash,
            callData: e.call_data.clone(),
            gasLimit: U256::from(e.gas_limit),
            blockGasLimit: U256::from(e.block_gas_limit),
            authorizations: Vec::new(),
        },
        accused: accused.to_vec(),
        reasonURI: reason_uri.to_owned(),
    }
    .abi_encode()
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checker(queue: Duration, run: Duration) -> SlashChecker {
        SlashChecker::new(
            Arc::new(GasKillerValidator::with_rpc_url("http://127.0.0.1:1")),
            None,
        )
        .with_timeouts(queue, run)
    }

    fn honest(task_id: &str) -> Result<SlashCheckReport, CheckError> {
        Ok(SlashCheckReport {
            verdict: Verdict::Honest,
            reason: String::new(),
            task_id: task_id.to_owned(),
            signed_digest: None,
            recomputed_digest: None,
            evidence: None,
            signers: Vec::new(),
            slash_calldata: None,
        })
    }

    /// A check that never finishes (an RPC that accepts and never answers, at any step) ends
    /// with `retry` at the checker's timeout.
    #[tokio::test]
    async fn a_hung_check_times_out_as_retry() {
        let checker = checker(Duration::from_secs(5), Duration::from_millis(50));
        let report = checker.bounded("t", std::future::pending()).await.unwrap();
        assert_eq!(report.verdict, Verdict::Retry);
        assert!(
            report.reason.contains("did not finish"),
            "{}",
            report.reason
        );
    }

    /// A check queued behind a slow one gets its whole budget once its turn comes, and one that
    /// waits too long for its turn answers `retry`.
    /// The clock is paused, so the timings are exact rather than at the mercy of a busy host.
    #[tokio::test(start_paused = true)]
    async fn a_queued_check_gets_its_whole_budget() {
        let checker = checker(Duration::from_secs(5), Duration::from_millis(300));
        let slow = {
            let checker = checker.clone();
            tokio::spawn(async move {
                checker
                    .bounded("slow", async {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        honest("slow")
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let queued = checker
            .bounded("queued", async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                honest("queued")
            })
            .await
            .unwrap();
        assert_eq!(queued.verdict, Verdict::Honest, "{}", queued.reason);
        assert_eq!(slow.await.unwrap().unwrap().verdict, Verdict::Honest);

        let impatient = checker
            .clone()
            .with_timeouts(Duration::from_millis(20), Duration::from_secs(5));
        let _held = checker.gate.clone().acquire_owned().await.unwrap();
        let report = impatient.bounded("t", async { honest("t") }).await.unwrap();
        assert_eq!(report.verdict, Verdict::Retry);
        assert!(
            report.reason.contains("another slash check"),
            "{}",
            report.reason
        );
    }

    /// The rendered call is the slasher's own `slash` and decodes back to the same evidence.
    #[test]
    fn slash_calldata_round_trips() {
        let e = SlashEvidenceView {
            target: Address::repeat_byte(0xa1),
            transition_index: 7,
            target_function: Bytes::from_static(&[0x12, 0x34, 0x56, 0x78]),
            inputs_hash: B256::repeat_byte(0x33),
            storage_updates: Bytes::from_static(&[0xc0, 0xff, 0xee]),
            value: U256::from(5),
            caller: Address::repeat_byte(0x0b),
            anchor_block_number: 1060,
            anchor_block_hash: B256::repeat_byte(0x44),
            call_data: Bytes::from_static(&[0x12, 0x34, 0x56, 0x78, 0x01]),
            gas_limit: 3_000_000,
            block_gas_limit: 0,
            s: U256::from(42),
            r_addr: Address::repeat_byte(0x55),
            non_signers: vec![Address::repeat_byte(0x66)],
            ref_block: 1070,
        };
        let accused = vec![Address::repeat_byte(0x11), Address::repeat_byte(0x22)];
        let data = slash_calldata(&e, &accused, "ipfs://why");
        assert_eq!(&data[..4], GasKillerSlasher::slashCall::SELECTOR.as_slice());

        let call = GasKillerSlasher::slashCall::abi_decode(&data).unwrap();
        assert_eq!(call.accused, accused);
        assert_eq!(call.reasonURI, "ipfs://why");
        assert_eq!(call.e.target, e.target);
        assert_eq!(call.e.targetFunction.as_slice(), &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(call.e.inputsHash, e.inputs_hash);
        assert_eq!(call.t.caller, e.caller);
        assert_eq!(call.t.anchorBlockHash, e.anchor_block_hash);
        assert_eq!(call.t.callData, e.call_data);
        assert_eq!(call.t.gasLimit, U256::from(3_000_000));
        assert_eq!(call.t.blockGasLimit, U256::ZERO);
        assert!(call.t.authorizations.is_empty());
        assert_eq!(call.e.refBlock, U256::from(1070));
    }

    fn mocked() -> (
        alloy::providers::RootProvider,
        alloy::providers::mock::Asserter,
    ) {
        let asserter = alloy::providers::mock::Asserter::new();
        let provider = alloy::providers::ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_mocked_client(asserter.clone());
        (provider, asserter)
    }

    fn read_all(asserter: &alloy::providers::mock::Asserter) -> bool {
        asserter.read_q().is_empty()
    }

    /// A page refused as too large is halved at once and stays under the cap it hit; a transient
    /// failure is retried as is. Every block is read exactly once.
    #[tokio::test]
    async fn logs_are_read_in_pages_that_shrink_on_refusal_and_stay_under_the_cap() {
        let (provider, asserter) = mocked();
        let empty: Vec<alloy::rpc::types::Log> = Vec::new();
        // 0..=7 refused as too large: halved to 4, which is now the most a page grows to.
        // 0..=3 and 4..=7 read; 8..=11 fails once and its retry reads it; 12..=15, 16..=19 and
        // 20..=21 read. Growing back to 8 would have been refused again.
        asserter.push_failure_msg("query exceeds max block range");
        asserter.push_success(&empty);
        asserter.push_success(&empty);
        asserter.push_failure_msg("connection reset");
        for _ in 0..4 {
            asserter.push_success(&empty);
        }
        let logs = logs_paged(&provider, &Filter::new(), 0, 21, 8, Duration::ZERO)
            .await
            .unwrap();
        assert!(logs.is_empty());
        assert!(
            read_all(&asserter),
            "every response consumed: a page grown back past the cap would read fewer"
        );
    }

    /// Throttling is waited out without shrinking the page, and fails if it persists rather
    /// than crawling down to single blocks.
    #[tokio::test]
    async fn a_throttled_page_is_retried_whole() {
        let (provider, asserter) = mocked();
        let empty: Vec<alloy::rpc::types::Log> = Vec::new();
        for _ in 0..LOG_PAGE_ATTEMPTS - 1 {
            asserter.push_failure_msg("HTTP error 429 Too Many Requests");
        }
        asserter.push_success(&empty);
        logs_paged(&provider, &Filter::new(), 0, 7, 8, Duration::ZERO)
            .await
            .expect("the last attempt reads the whole page");
        assert!(read_all(&asserter));

        let (provider, asserter) = mocked();
        for _ in 0..LOG_PAGE_ATTEMPTS {
            asserter.push_failure_msg("rate limit exceeded");
        }
        let error = logs_paged(&provider, &Filter::new(), 0, 7, 8, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("blocks 0..=7"), "not halved: {error}");
        assert!(read_all(&asserter));
    }

    #[tokio::test]
    async fn a_single_block_the_rpc_refuses_fails() {
        let (provider, asserter) = mocked();
        for _ in 0..LOG_PAGE_ATTEMPTS {
            asserter.push_failure_msg("nope");
        }
        let error = logs_paged(&provider, &Filter::new(), 7, 7, 1, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("blocks 7..=7"), "{error}");
    }

    /// A registry membership change at `block`.
    fn change(registered: bool, operator: Address, block: u64) -> alloy::rpc::types::Log {
        let event = if registered {
            OperatorRegistered::SIGNATURE_HASH
        } else {
            OperatorDeregistered::SIGNATURE_HASH
        };
        alloy::rpc::types::Log {
            inner: alloy::primitives::Log::new_unchecked(
                Address::repeat_byte(0xee),
                vec![event, operator.into_word()],
                Bytes::new(),
            ),
            block_number: Some(block),
            ..Default::default()
        }
    }

    /// A replay that fails partway keeps the pages it read, and the next one carries on from
    /// there; a set at an earlier block comes from what is kept, with no read but the head's.
    #[tokio::test]
    async fn a_replay_carries_on_where_the_last_stopped() {
        let (a, b) = (Address::repeat_byte(0xa), Address::repeat_byte(0xb));
        let key = (1, Address::repeat_byte(0xee));
        let sets = OperatorSets::default();
        // Deployed at 0, so the deployment search is skipped.
        sets.lock().insert(
            key,
            RegistryReplay {
                deployed: 0,
                next: 0,
                changes: Vec::new(),
            },
        );

        // Head far past block 20, so all of 0..=20 is settled. 0..=7 reads A's registration,
        // then 8..=15 is throttled until the read gives up.
        let (provider, asserter) = mocked();
        asserter.push_success(&1_000u64);
        asserter.push_success(&vec![change(true, a, 3)]);
        for _ in 0..LOG_PAGE_ATTEMPTS {
            asserter.push_failure_msg("rate limit exceeded");
        }
        operator_set_paged(&provider, &sets, key, 20, 8, Duration::ZERO)
            .await
            .expect_err("throttled");
        assert!(read_all(&asserter));
        assert_eq!(sets.get(key).unwrap().next, 8, "the first page is kept");

        // The next replay starts at 8: B registers at 9, A deregisters at 17.
        let (provider, asserter) = mocked();
        asserter.push_success(&1_000u64);
        asserter.push_success(&vec![change(true, b, 9)]);
        asserter.push_success(&vec![change(false, a, 17)]);
        let members = operator_set_paged(&provider, &sets, key, 20, 8, Duration::ZERO)
            .await
            .unwrap();
        assert!(read_all(&asserter), "nothing before block 8 read again");
        assert_eq!(members, BTreeSet::from([b]));

        let (provider, asserter) = mocked();
        asserter.push_success(&1_000u64);
        let earlier = operator_set_paged(&provider, &sets, key, 12, 8, Duration::ZERO)
            .await
            .unwrap();
        assert!(read_all(&asserter));
        assert_eq!(earlier, BTreeSet::from([a, b]));
    }

    /// Blocks near the head may still be reorged: they are read but not kept.
    #[tokio::test]
    async fn blocks_near_the_head_are_read_afresh() {
        let a = Address::repeat_byte(0xa);
        let key = (1, Address::repeat_byte(0xee));
        let sets = OperatorSets::default();
        sets.lock().insert(
            key,
            RegistryReplay {
                deployed: 0,
                next: 0,
                changes: Vec::new(),
            },
        );
        // Head 20 + the settled depth: only 0..=20 is settled, 21..=30 read afresh.
        let (provider, asserter) = mocked();
        asserter.push_success(&(20 + REPLAY_SETTLED_DEPTH));
        asserter.push_success(&Vec::<alloy::rpc::types::Log>::new());
        asserter.push_success(&vec![change(true, a, 25)]);
        let members = operator_set_paged(&provider, &sets, key, 30, 100, Duration::ZERO)
            .await
            .unwrap();
        assert!(read_all(&asserter));
        assert_eq!(members, BTreeSet::from([a]));
        let kept = sets.get(key).unwrap();
        assert_eq!(kept.next, 21);
        assert!(kept.changes.is_empty(), "the unsettled change isn't kept");
    }

    /// A page halved after an unrecognized error persists doesn't grow back past the span that
    /// worked: an RPC whose cap message isn't recognized would refuse every other page.
    #[tokio::test]
    async fn a_page_halved_on_an_unrecognized_refusal_stays_halved() {
        let (provider, asserter) = mocked();
        let empty: Vec<alloy::rpc::types::Log> = Vec::new();
        // 0..=7 fails every attempt: halved to 4. 0..=3, 4..=7 and 8..=11 read.
        for _ in 0..LOG_PAGE_ATTEMPTS {
            asserter.push_failure_msg("eth_getLogs is limited to 4 blocks");
        }
        for _ in 0..3 {
            asserter.push_success(&empty);
        }
        logs_paged(&provider, &Filter::new(), 0, 11, 8, Duration::ZERO)
            .await
            .unwrap();
        assert!(
            read_all(&asserter),
            "every response consumed: a page grown back to 8 would read fewer"
        );
    }

    #[test]
    fn log_refusals_are_told_apart() {
        assert_eq!(
            LogsRefusal::of("query returned more than 10000 results"),
            LogsRefusal::Cap
        );
        assert_eq!(LogsRefusal::of("block range is too wide"), LogsRefusal::Cap);
        assert_eq!(
            LogsRefusal::of("rate limit exceeded"),
            LogsRefusal::RateLimited
        );
        assert_eq!(LogsRefusal::of("connection reset"), LogsRefusal::Other);
        assert_eq!(
            LogsRefusal::of("block range too large, try 14290000-14300000"),
            LogsRefusal::Cap,
            "a block number with 429 in it is not throttling"
        );
        assert_eq!(
            LogsRefusal::of("HTTP error 429 Too Many Requests"),
            LogsRefusal::RateLimited
        );
        assert_eq!(
            LogsRefusal::of("you have exceeded more than 330 compute units per second"),
            LogsRefusal::RateLimited,
            "throttling that names a count is not a cap"
        );
        assert_eq!(
            LogsRefusal::of("exceeded: more than 25 requests in 1s"),
            LogsRefusal::RateLimited
        );
    }

    /// Only a round whose own trace ran at the signed anchor hash can be judged.
    #[test]
    fn a_round_is_judged_only_if_traced_at_the_signed_anchor() {
        let anchor = B256::repeat_byte(0x44);
        let trace = |traced_hash| TraceContext {
            traced_hash,
            ..TraceContext::current(9, anchor, gas_killer_common::TraceGas::default(), None)
        };
        assert_eq!(traced_at_anchor(&trace(Some(anchor))), Ok(()));
        let orphaned = traced_at_anchor(&trace(Some(B256::repeat_byte(0x45)))).unwrap_err();
        assert!(orphaned.contains("not the signed anchor"), "{orphaned}");
        let unrecorded = traced_at_anchor(&trace(None)).unwrap_err();
        assert!(unrecorded.contains("predates"), "{unrecorded}");
    }

    /// The search lands on the first block with code.
    #[tokio::test]
    async fn the_deployment_block_is_the_first_with_code() {
        let (provider, asserter) = mocked();
        let code = Bytes::from_static(&[0x60]);
        // Deployed at 3. upto = 8 has code; stepping back: 7 (code), 5 (code), 1 (none); then
        // the search over 2..=5 probes 3 (code), 2 (none).
        for has in [true, true, true, false, true, false] {
            asserter.push_success(&if has { code.clone() } else { Bytes::new() });
        }
        let found = deployment_block(&provider, Address::repeat_byte(1), 8)
            .await
            .unwrap();
        assert_eq!(found, 3);
        assert!(read_all(&asserter), "no other block read");
    }

    /// The slasher rebuilds the digest from the evidence with the same `inputsHash` the service
    /// signs: the evidence a report carries is the preimage of the signed commitment.
    #[test]
    fn evidence_inputs_are_the_signed_commitment() {
        let task = GasKillerTaskData {
            call_data: vec![0x12, 0x34, 0x56, 0x78, 0xc0, 0xff, 0xee],
            from_address: Address::left_padding_from(&[0x0b, 0x0b]),
            block_height: 1060,
            block_hash: alloy::primitives::keccak256("block"),
            ..Default::default()
        };
        let gas = gas_killer_common::TraceGas {
            gas_limit: 3_000_000,
            block_gas_limit: 0,
        };
        let recomputed = gas_analyzer::nested::inputs_hash(
            task.from_address,
            task.block_height,
            task.block_hash,
            alloy::primitives::keccak256(&task.call_data),
            gas.gas_limit,
            gas.block_gas_limit,
            gas_analyzer::nested::authorizations_hash(&[]),
        );
        assert_eq!(recomputed, task.inputs_hash(gas));
    }
}
