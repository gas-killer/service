//! Digest resolution for the Schnorr participant: what digest does this node vouch for?
//!
//! The coordinator's `CommitRequest` carries the task; the node recomputes its storage updates
//! with EVMSketch and hashes the expected payload, retrying errors with backoff. Every honest
//! operator derives the same digest, because the digest of a task is deterministic:
//! `GasKillerValidator::trace_digest(task, nested)`. The caller's deadline bounds the whole
//! resolution, queueing and slow traces included, before the node declines to commit; it never
//! changes the digest value.
//!
//! A traced digest is held per height for the session's later attempts and pruned with the
//! session, so the node keeps digests only for sessions that can still ask for them.

use commonware_cryptography::sha256::Digest;
use gas_killer_common::{
    DigestKey, GasKillerTaskData, GasKillerValidator, NestedSpec, TracePool, ValidationErrorClass,
    digest_key,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// First retry delay after a validation error; doubles per attempt.
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// Ceiling for the exponential retry backoff.
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Wait before retrying a deterministic failure: one slot, long enough for an endpoint on a
/// losing fork at the head to reorg onto the canonical block. A sooner retry would trace the same
/// state.
const DETERMINISTIC_RETRY_DELAY: Duration = Duration::from_secs(12);

/// Where a height stands after a deterministic failure. Shared by every attempt of the height,
/// since the coordinator escalates to a new attempt while an earlier one still waits to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Failed once; the one retry runs at `at`.
    Retrying { at: ::tokio::time::Instant },
    /// The retry reproduced the failure.
    Declined,
}

/// What an attempt does before tracing, given its height's [`Verdict`].
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Trace,
    WaitUntil(::tokio::time::Instant),
    Decline,
}

/// The outcome of one pass through [`DigestResolver::resolve`]'s loop.
enum Pass {
    Digest(Digest),
    /// The trace failed; retry after this delay.
    Retry(Duration),
    /// The trace failed with no retry left, already reported.
    GaveUp,
    /// Another attempt of the height scheduled its deterministic retry while this one waited.
    Wait,
    /// Another attempt of the height settled it as declined while this one waited.
    Declined,
}

/// One height's digest for one task. Its lock is held for the whole trace, so a later attempt
/// of the height waits on a running trace instead of starting its own. A failed trace leaves it
/// empty, and the next attempt traces again.
type DigestSlot = Arc<::tokio::sync::Mutex<Option<Digest>>>;

/// What an attempt found in its height's [`DigestSlot`].
enum Claim {
    Known(Digest),
    /// The slot is empty and this attempt holds it: trace, and fill it on success.
    Trace(::tokio::sync::OwnedMutexGuard<Option<Digest>>),
}

/// Resolves a task to the digest this node is willing to sign. Cheap to clone.
#[derive(Clone)]
pub(crate) struct DigestResolver {
    /// Recomputes storage updates via EVMSketch and hashes the expected payload.
    validator: Arc<GasKillerValidator>,
    /// Where traces run, and how many at once.
    traces: TracePool,
    /// Heights that failed deterministically, pruned with their sessions.
    verdicts: Arc<Mutex<HashMap<u64, Verdict>>>,
    /// Traced digests of live sessions. Keyed by the task's identity too, so a height can never
    /// hand one task's digest to another.
    slots: Arc<Mutex<HashMap<(u64, DigestKey), DigestSlot>>>,
}

impl DigestResolver {
    pub fn new(validator: Arc<GasKillerValidator>, traces: TracePool) -> Self {
        Self {
            validator,
            traces,
            verdicts: Arc::default(),
            slots: Arc::default(),
        }
    }

    /// Forgets the verdicts and digests of heights below `floor`.
    pub fn prune_below(&self, floor: u64) {
        self.verdicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|h, _| *h >= floor);
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|(h, _), _| *h >= floor);
        self.observe_slots(slots.len());
    }

    fn observe_slots(&self, count: usize) {
        if let Some(metrics) = self.validator.metrics() {
            metrics
                .digest_cache_entries
                .set(i64::try_from(count).unwrap_or(i64::MAX));
        }
    }

    /// The height's digest for `task` if a trace already produced it, or else the right to
    /// trace it, once any attempt already tracing it has finished.
    async fn claim(
        &self,
        height: u64,
        task: &GasKillerTaskData,
        nested: Option<&NestedSpec>,
    ) -> Claim {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = Arc::clone(slots.entry((height, digest_key(task, nested))).or_default());
            self.observe_slots(slots.len());
            slot
        };
        let (guard, waited) = match Arc::clone(&slot).try_lock_owned() {
            Ok(guard) => (guard, false),
            Err(_) => (slot.lock_owned().await, true),
        };
        let metrics = self.validator.metrics();
        match *guard {
            Some(digest) => {
                if let Some(metrics) = metrics {
                    metrics.observe_digest_cache(true);
                    if waited {
                        metrics.digest_flight_coalesced.inc();
                    }
                }
                Claim::Known(digest)
            }
            None => {
                if let Some(metrics) = metrics {
                    metrics.observe_digest_cache(false);
                }
                Claim::Trace(guard)
            }
        }
    }

    fn gate(&self, height: u64) -> Gate {
        let verdicts = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        match verdicts.get(&height) {
            None => Gate::Trace,
            Some(Verdict::Declined) => Gate::Decline,
            Some(Verdict::Retrying { at }) if ::tokio::time::Instant::now() < *at => {
                Gate::WaitUntil(*at)
            }
            Some(Verdict::Retrying { .. }) => Gate::Trace,
        }
    }

    /// Whether a nested request's expiry is one this node will sign: no further ahead of its own
    /// chain head than `NESTED_MAX_EXPIRY_BLOCKS`. A head that cannot be read declines too,
    /// since the bound cannot be checked.
    pub async fn expiry_within_bound(&self, task: &GasKillerTaskData, spec: &NestedSpec) -> bool {
        let bound = gas_killer_common::nested_max_expiry_blocks();
        let head = async {
            let chain = self
                .validator
                .detect_chain_for_address(task.target_address)
                .await?;
            self.validator.chain_head(chain).await
        };
        match head.await {
            Ok(head) if spec.expiry_block <= head.saturating_add(bound) => true,
            Ok(head) => {
                warn!(
                    expiry_block = spec.expiry_block,
                    head, bound, "nested expiry beyond this node's bound; declining to commit"
                );
                false
            }
            Err(error) => {
                warn!(error = %format!("{error:#}"), "cannot read the chain head to bound a nested expiry; declining to commit");
                false
            }
        }
    }

    /// The digest this node vouches for `task` at `height`, or `None` when it cannot be
    /// derived by `deadline` or the task is deterministically invalid. A trace still running at
    /// the deadline is aborted. Every attempt of a session must share one deadline, the end of
    /// the router's round: one set per attempt would let a later attempt trace the task afresh
    /// after the round it was for is over.
    ///
    /// Infra errors are retried with backoff until the deadline. A deterministic one (see
    /// [`ValidationErrorClass`]) declines once a second trace, a slot later, reproduces it. The
    /// router runs the same checks before it creates a task, so a node that fails one usually
    /// traced a different state than the router did — an endpoint on another fork at the head,
    /// which a reorg clears — and one retry is cheap next to retrying until the round ends.
    pub async fn resolve(
        &self,
        height: u64,
        task: &GasKillerTaskData,
        nested: Option<NestedSpec>,
        deadline: Instant,
    ) -> Option<Digest> {
        let validator = Arc::clone(&self.validator);
        self.resolve_with(height, task, nested, deadline, move |task, nested| {
            let validator = Arc::clone(&validator);
            async move { validator.trace_digest(&task, nested.as_ref()).await }
        })
        .await
    }

    /// [`Self::resolve`], tracing with `trace`.
    async fn resolve_with<T, F>(
        &self,
        height: u64,
        task: &GasKillerTaskData,
        nested: Option<NestedSpec>,
        deadline: Instant,
        trace: T,
    ) -> Option<Digest>
    where
        T: Fn(GasKillerTaskData, Option<NestedSpec>) -> F,
        F: Future<Output = anyhow::Result<Digest>> + Send + 'static,
    {
        if task.block_height == 0 {
            // Deterministic: validation requires a fork height, and every honest node rejects
            // this identically. No point burning the retry budget.
            warn!(height, "task has no block height; declining to commit");
            return None;
        }
        if task.block_hash.is_zero() {
            // Deterministic too: the digest commits to the anchor's hash, so a task without one
            // can't be signed by anyone.
            warn!(height, "task has no anchor block hash; declining to commit");
            return None;
        }

        let deadline = ::tokio::time::Instant::from_std(deadline);
        let mut backoff = INITIAL_RETRY_BACKOFF;
        loop {
            match self.gate(height) {
                Gate::Trace => {}
                Gate::Decline => {
                    debug!(
                        height,
                        "an earlier attempt declined this height; declining to commit"
                    );
                    return None;
                }
                Gate::WaitUntil(at) if at >= deadline => {
                    debug!(
                        height,
                        "the pending retry falls past the round; declining to commit"
                    );
                    return None;
                }
                Gate::WaitUntil(at) => {
                    ::tokio::time::sleep_until(at).await;
                    continue;
                }
            }
            // The task's flight is claimed before a trace slot, so a later attempt of a session
            // whose first trace is still queued or running waits for that trace, not behind
            // unrelated ones, and never holds a slot to do nothing.
            let outcome = ::tokio::time::timeout_at(deadline, async {
                let mut turn = match self.claim(height, task, nested.as_ref()).await {
                    Claim::Known(digest) => return Some(Pass::Digest(digest)),
                    Claim::Trace(turn) => turn,
                };
                // Errors are not shared through the flight, so an attempt that waited on
                // another's failed trace would otherwise trace the same state again at once.
                match self.gate(height) {
                    Gate::Trace => {}
                    Gate::Decline => return Some(Pass::Declined),
                    Gate::WaitUntil(_) => return Some(Pass::Wait),
                }
                // `timeout_at` polls this before its timer, so a turn handed over in the tick
                // the round ends would otherwise start a trace before the timeout lands.
                if ::tokio::time::Instant::now() >= deadline {
                    return None;
                }
                Some(match self.traces.run(trace(task.clone(), nested)).await {
                    Ok(digest) => {
                        *turn = Some(digest);
                        Pass::Digest(digest)
                    }
                    // Recorded before the turn is released, so the attempt waiting on it gates
                    // on this failure's verdict.
                    Err(error) => match self.retry_delay(height, &error, backoff, deadline) {
                        Some(delay) => Pass::Retry(delay),
                        None => Pass::GaveUp,
                    },
                })
            })
            .await
            .ok()
            .flatten();
            let Some(outcome) = outcome else {
                self.validator
                    .observe_validation_error(ValidationErrorClass::Timeout);
                warn!(
                    height,
                    class = ValidationErrorClass::Timeout.as_str(),
                    "task validation ran past its round; declining to commit"
                );
                return None;
            };
            match outcome {
                Pass::Declined => {
                    debug!(
                        height,
                        "an earlier attempt declined this height; declining to commit"
                    );
                    return None;
                }
                Pass::Digest(digest) => {
                    debug!(
                        height,
                        transition_index = task.transition_index,
                        ?digest,
                        "validated task"
                    );
                    return Some(digest);
                }
                Pass::Retry(delay) => {
                    ::tokio::time::sleep(delay).await;
                    backoff = (backoff * 2).min(MAX_RETRY_BACKOFF);
                }
                Pass::GaveUp => return None,
                Pass::Wait => {}
            }
        }
    }

    /// Records a failed attempt and returns how long to wait before retrying it, or `None` to
    /// decline. Infra errors wait `backoff`. A height's first deterministic failure schedules
    /// its one retry [`DETERMINISTIC_RETRY_DELAY`] later, for every attempt of the height; a
    /// failure at or after that retry declines the height.
    fn retry_delay(
        &self,
        height: u64,
        error: &anyhow::Error,
        backoff: Duration,
        deadline: ::tokio::time::Instant,
    ) -> Option<Duration> {
        let class = ValidationErrorClass::of(error);
        self.validator.observe_validation_error(class);
        let now = ::tokio::time::Instant::now();
        let delay = if class == ValidationErrorClass::Deterministic {
            let mut verdicts = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
            match verdicts.get(&height).copied() {
                None => {
                    verdicts.insert(
                        height,
                        Verdict::Retrying {
                            at: now + DETERMINISTIC_RETRY_DELAY,
                        },
                    );
                    DETERMINISTIC_RETRY_DELAY
                }
                Some(Verdict::Retrying { at }) if now < at => at - now,
                Some(_) => {
                    verdicts.insert(height, Verdict::Declined);
                    warn!(
                        height,
                        error = %format!("{error:#}"),
                        class = class.as_str(),
                        "task failed the same way on a second trace; declining to commit"
                    );
                    return None;
                }
            }
        } else {
            backoff
        };
        if now + delay >= deadline {
            warn!(
                height,
                error = %format!("{error:#}"),
                class = class.as_str(),
                "task validation failed with no time left in its round; declining to commit"
            );
            return None;
        }
        debug!(
            height,
            error = %format!("{error:#}"),
            class = class.as_str(),
            delay_ms = delay.as_millis() as u64,
            "task validation failed; retrying"
        );
        Some(delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::B256;
    use gas_killer_common::{DeterministicFailure, TraceRuntime, ValidatorMetrics};

    /// A task every honest node rejects the same way gets no commit, so it can never reach a
    /// quorum; it must not wait out the retry budget first.
    #[tokio::test]
    async fn a_task_without_a_block_height_is_declined_at_once() {
        let runtime = TraceRuntime::new(1).unwrap();
        let resolver = DigestResolver::new(
            Arc::new(GasKillerValidator::with_rpc_url("http://localhost:1")),
            runtime.pool(),
        );
        let task = GasKillerTaskData {
            block_height: 0,
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(600);
        let resolved = tokio::time::timeout(
            Duration::from_secs(1),
            resolver.resolve(7, &task, None, deadline),
        )
        .await
        .expect("declining must not wait out the deadline");
        assert!(resolved.is_none());
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// A later attempt of a session starts while the first attempt's trace is still running
    /// when the coordinator's commit stage runs out first. It must wait for that trace, not
    /// take a slot to do nothing or queue behind unrelated tasks.
    async fn a_second_resolve_of_a_task_in_flight_waits_outside_the_queue(concurrency: usize) {
        // Accepts connections into its backlog and never answers them, so traces hang.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let runtime = TraceRuntime::new(concurrency).unwrap();
        let metrics = Arc::new(ValidatorMetrics::new());
        let resolver = DigestResolver::new(
            Arc::new(GasKillerValidator::with_rpc_url(url)),
            runtime.pool().with_metrics(Arc::clone(&metrics)),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        let task = GasKillerTaskData {
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };
        let unrelated = GasKillerTaskData {
            block_height: 2,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };

        let resolve = |task: GasKillerTaskData| {
            let resolver = resolver.clone();
            tokio::spawn(async move { resolver.resolve(7, &task, None, deadline).await })
        };
        let leader = resolve(task.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        let follower = resolve(task);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let other = resolve(unrelated);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Only the unrelated task can be short of a slot, and only when the leader holds the
        // last one.
        assert_eq!(
            metrics.validation_queue_depth.get(),
            i64::from(concurrency == 1)
        );

        for handle in [leader, follower, other] {
            assert!(handle.await.unwrap().is_none());
        }
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn with_one_slot_a_second_resolve_does_not_queue_behind_unrelated_tasks() {
        a_second_resolve_of_a_task_in_flight_waits_outside_the_queue(1).await;
    }

    #[tokio::test]
    async fn with_two_slots_a_second_resolve_leaves_the_other_slot_to_an_unrelated_task() {
        a_second_resolve_of_a_task_in_flight_waits_outside_the_queue(2).await;
    }

    /// A trace that neither answers nor errors must not outlive the round: the node gives up at
    /// the deadline instead of holding a trace slot for a session that is already over.
    #[tokio::test]
    async fn a_trace_that_never_answers_is_abandoned_at_the_deadline() {
        // Accepts connections into its backlog and never answers them.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let (resolver, metrics, runtime) = resolver_with_metrics(&url);
        let task = GasKillerTaskData {
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };
        let started = Instant::now();
        let resolved = tokio::time::timeout(
            Duration::from_secs(5),
            resolver.resolve(7, &task, None, started + Duration::from_millis(300)),
        )
        .await
        .expect("the deadline must bound a trace that never answers");
        assert!(resolved.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        // A hung provider raises no error, so only the timeout class can show it.
        assert_eq!(validation_errors(&metrics, "timeout"), 1);
        assert_eq!(validation_errors(&metrics, "infra"), 0);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// A turn claimed once the round is already over must not start a trace. `timeout_at`
    /// polls its future before its timer, so without a check of its own a waiter that takes the
    /// turn in the tick the deadline fires would take a slot and spawn a trace before the
    /// timeout cancelled it.
    #[tokio::test]
    async fn a_turn_claimed_after_the_deadline_starts_no_trace() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let runtime = TraceRuntime::new(1).unwrap();
        let metrics = Arc::new(ValidatorMetrics::new());
        let resolver = DigestResolver::new(
            Arc::new(GasKillerValidator::with_rpc_url(url)),
            runtime.pool().with_metrics(Arc::clone(&metrics)),
        );
        let task = GasKillerTaskData {
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };

        let over = Instant::now() - Duration::from_millis(1);
        assert!(resolver.resolve(7, &task, None, over).await.is_none());
        assert_eq!(slots_requested(&metrics), None);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    fn task_at(transition_index: u64) -> GasKillerTaskData {
        GasKillerTaskData {
            transition_index,
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        }
    }

    fn metric(metrics: &ValidatorMetrics, series: &str) -> Option<String> {
        let prefix = format!("{series} ");
        metrics
            .encode()
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()).map(str::to_owned))
    }

    /// Stands in for a finished trace: claims the slot and fills it with `digest`.
    async fn fill(
        resolver: &DigestResolver,
        height: u64,
        task: &GasKillerTaskData,
        digest: Digest,
    ) {
        let Claim::Trace(mut turn) = resolver.claim(height, task, None).await else {
            panic!("the slot is already filled");
        };
        *turn = Some(digest);
    }

    #[tokio::test]
    async fn a_later_attempt_of_a_height_reuses_its_digest() {
        let (resolver, metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(3);
        let digest = task.build_payload_hash(&[0xaa], gas_killer_common::TraceGas::default());
        fill(&resolver, 7, &task, digest).await;

        assert!(matches!(resolver.claim(7, &task, None).await, Claim::Known(d) if d == digest));
        assert_eq!(
            metric(
                &metrics,
                "gas_killer_evmsketch_digest_cache_total{result=\"hit\"}"
            )
            .as_deref(),
            Some("1")
        );
        assert_eq!(
            metric(
                &metrics,
                "gas_killer_evmsketch_digest_cache_total{result=\"miss\"}"
            )
            .as_deref(),
            Some("1")
        );
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// An attempt arriving while the height's trace runs waits for it and reads its digest,
    /// rather than tracing the task a second time.
    #[tokio::test]
    async fn a_concurrent_attempt_waits_on_the_running_trace() {
        let (resolver, metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(3);
        let digest = task.build_payload_hash(&[0xaa], gas_killer_common::TraceGas::default());
        let Claim::Trace(mut turn) = resolver.claim(7, &task, None).await else {
            panic!("nothing is traced yet");
        };
        let follower = tokio::spawn({
            let (resolver, task) = (resolver.clone(), task.clone());
            async move { matches!(resolver.claim(7, &task, None).await, Claim::Known(d) if d == digest) }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !follower.is_finished(),
            "the follower must wait for the trace"
        );

        *turn = Some(digest);
        drop(turn);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), follower)
                .await
                .expect("finishing the trace must wake the follower")
                .unwrap(),
            "the follower must read the leader's digest"
        );
        assert_eq!(
            metric(
                &metrics,
                "gas_killer_evmsketch_digest_flight_coalesced_total"
            )
            .as_deref(),
            Some("1")
        );
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_trace_leaves_the_slot_for_the_next_attempt() {
        let (resolver, _metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(3);
        let Claim::Trace(turn) = resolver.claim(7, &task, None).await else {
            panic!("nothing is traced yet");
        };
        drop(turn);
        assert!(
            matches!(resolver.claim(7, &task, None).await, Claim::Trace(_)),
            "the next attempt must trace again rather than inherit the failure"
        );
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// A slot answers only for the task and height it was traced for.
    #[tokio::test]
    async fn a_digest_is_not_reused_for_another_task_or_height() {
        let (resolver, _metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(3);
        fill(
            &resolver,
            7,
            &task,
            task.build_payload_hash(&[0xaa], gas_killer_common::TraceGas::default()),
        )
        .await;

        assert!(matches!(
            resolver.claim(7, &task_at(4), None).await,
            Claim::Trace(_)
        ));
        assert!(matches!(
            resolver.claim(8, &task, None).await,
            Claim::Trace(_)
        ));
        let nested = NestedSpec { expiry_block: 99 };
        assert!(matches!(
            resolver.claim(7, &task, Some(&nested)).await,
            Claim::Trace(_)
        ));
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_pruned_session_drops_its_digest() {
        let (resolver, metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(3);
        fill(
            &resolver,
            7,
            &task,
            task.build_payload_hash(&[0xaa], gas_killer_common::TraceGas::default()),
        )
        .await;
        fill(
            &resolver,
            9,
            &task,
            task.build_payload_hash(&[0xbb], gas_killer_common::TraceGas::default()),
        )
        .await;
        assert_eq!(
            metric(&metrics, "gas_killer_evmsketch_digest_cache_entries").as_deref(),
            Some("2")
        );

        resolver.prune_below(8);
        assert_eq!(
            metric(&metrics, "gas_killer_evmsketch_digest_cache_entries").as_deref(),
            Some("1")
        );
        assert!(matches!(
            resolver.claim(7, &task, None).await,
            Claim::Trace(_)
        ));
        assert!(matches!(
            resolver.claim(9, &task, None).await,
            Claim::Known(_)
        ));
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// End to end through `resolve`: an attempt behind a running trace resolves from its result.
    /// The RPC is unreachable, so a second trace would fail rather than return the digest.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resolve_behind_a_running_trace_returns_its_digest() {
        let (resolver, _metrics, runtime) = resolver_with_metrics("http://127.0.0.1:1");
        let task = task_at(3);
        let digest = task.build_payload_hash(&[0x01, 0x02], gas_killer_common::TraceGas::default());
        let Claim::Trace(mut turn) = resolver.claim(7, &task, None).await else {
            panic!("nothing is traced yet");
        };
        let follower = tokio::spawn({
            let (resolver, task) = (resolver.clone(), task.clone());
            async move {
                resolver
                    .resolve(7, &task, None, Instant::now() + Duration::from_secs(30))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !follower.is_finished(),
            "a second attempt must wait, not trace"
        );

        *turn = Some(digest);
        drop(turn);
        let resolved = tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .expect("the follower must be released when the trace ends")
            .unwrap();
        assert_eq!(resolved, Some(digest));
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    fn validation_errors(metrics: &ValidatorMetrics, class: &str) -> u64 {
        let prefix = format!("gas_killer_validation_errors_total{{class=\"{class}\"}} ");
        metrics
            .encode()
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()).map(str::to_owned))
            .map_or(0, |count| count.parse().unwrap())
    }

    fn resolver_with_metrics(url: &str) -> (DigestResolver, Arc<ValidatorMetrics>, TraceRuntime) {
        let runtime = TraceRuntime::new(1).unwrap();
        let metrics = Arc::new(ValidatorMetrics::new());
        let validator =
            GasKillerValidator::with_rpc_url(url).with_validator_metrics(Arc::clone(&metrics));
        let resolver = DigestResolver::new(Arc::new(validator), runtime.pool());
        (resolver, metrics, runtime)
    }

    /// A deterministic failure is retried once, in case this node's endpoint traced a state
    /// that has since moved, and declined when the retry reproduces it.
    #[tokio::test(start_paused = true)]
    async fn a_deterministic_failure_is_declined_once_a_retry_reproduces_it() {
        let (resolver, metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let error = anyhow::Error::new(DeterministicFailure::new("no state updates"))
            .context("Gas analysis failed");
        let deadline = ::tokio::time::Instant::now() + Duration::from_secs(600);

        assert_eq!(
            resolver.retry_delay(7, &error, INITIAL_RETRY_BACKOFF, deadline),
            Some(DETERMINISTIC_RETRY_DELAY),
            "the retry waits out a reorg at the head, not the infra backoff"
        );
        ::tokio::time::advance(DETERMINISTIC_RETRY_DELAY).await;
        assert_eq!(
            resolver.retry_delay(7, &error, INITIAL_RETRY_BACKOFF, deadline),
            None
        );
        assert_eq!(validation_errors(&metrics, "deterministic"), 2);
        assert_eq!(resolver.gate(7), Gate::Decline);

        // A round too short to wait out the delay declines rather than retrying early.
        let soon = ::tokio::time::Instant::now() + DETERMINISTIC_RETRY_DELAY / 2;
        assert_eq!(
            resolver.retry_delay(8, &error, INITIAL_RETRY_BACKOFF, soon),
            None
        );
        assert_eq!(validation_errors(&metrics, "infra"), 0);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// Every attempt of a height shares its one deterministic retry. A later attempt waits for
    /// the scheduled retry instead of tracing at once, and once the retry reproduces the failure
    /// it declines without tracing at all.
    #[tokio::test(start_paused = true)]
    async fn attempts_of_one_height_share_its_deterministic_retry() {
        let (resolver, metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let error = anyhow::Error::new(DeterministicFailure::new("no state updates"));
        let deadline = ::tokio::time::Instant::now() + Duration::from_secs(600);

        // Attempt 1 fails and schedules the retry.
        let retry_at = ::tokio::time::Instant::now() + DETERMINISTIC_RETRY_DELAY;
        assert_eq!(
            resolver.retry_delay(7, &error, INITIAL_RETRY_BACKOFF, deadline),
            Some(DETERMINISTIC_RETRY_DELAY)
        );

        // Attempt 2 arrives mid-wait: it waits for that retry rather than tracing now.
        ::tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(resolver.gate(7), Gate::WaitUntil(retry_at));
        // One already tracing when the retry was scheduled fails into the same wait, not a
        // fresh one.
        assert_eq!(
            resolver.retry_delay(7, &error, INITIAL_RETRY_BACKOFF, deadline),
            Some(retry_at - ::tokio::time::Instant::now())
        );

        // The retry reproduces the failure; every attempt of the height then declines.
        ::tokio::time::advance(Duration::from_secs(7)).await;
        assert_eq!(resolver.gate(7), Gate::Trace);
        assert_eq!(
            resolver.retry_delay(7, &error, INITIAL_RETRY_BACKOFF, deadline),
            None
        );
        assert_eq!(resolver.gate(7), Gate::Decline);
        assert_eq!(validation_errors(&metrics, "deterministic"), 3);

        // Other heights are unaffected, and pruning forgets the verdict.
        assert_eq!(resolver.gate(8), Gate::Trace);
        resolver.prune_below(8);
        assert_eq!(resolver.gate(7), Gate::Trace);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// An attempt waiting on the slot while the leader's trace fails deterministically must not
    /// trace the same state the moment it takes the slot. Here the retry falls past the round,
    /// so the task is traced exactly once.
    #[tokio::test]
    async fn a_waiting_attempt_does_not_trace_again_after_a_deterministic_failure() {
        let (resolver, _metrics, runtime) = resolver_with_metrics("http://localhost:1");
        let task = task_at(0);
        let deadline = Instant::now() + Duration::from_secs(2);
        let traces = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(::tokio::sync::Notify::new());

        let resolve = || {
            let (resolver, task) = (resolver.clone(), task.clone());
            let (traces, release) = (Arc::clone(&traces), Arc::clone(&release));
            tokio::spawn(async move {
                resolver
                    .resolve_with(7, &task, None, deadline, move |_, _| {
                        traces.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let release = Arc::clone(&release);
                        async move {
                            release.notified().await;
                            Err(anyhow::Error::new(DeterministicFailure::new("reverted")))
                        }
                    })
                    .await
            })
        };
        let leader = resolve();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let follower = resolve();
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.notify_waiters();

        assert!(leader.await.unwrap().is_none());
        assert!(follower.await.unwrap().is_none());
        assert_eq!(traces.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    /// An endpoint that refuses every connection is an outage, not a verdict on the task: the
    /// node keeps retrying until the round ends, and counts every attempt as infra.
    #[tokio::test]
    async fn an_unreachable_endpoint_is_retried_as_infra_until_the_deadline() {
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", refused.local_addr().unwrap());
        drop(refused);
        let (resolver, metrics, runtime) = resolver_with_metrics(&url);
        let task = GasKillerTaskData {
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };
        let started = Instant::now();
        let resolved = resolver
            .resolve(7, &task, None, started + Duration::from_millis(1600))
            .await;

        assert!(resolved.is_none());
        assert!(
            started.elapsed() >= Duration::from_millis(1000),
            "gave up early"
        );
        assert!(validation_errors(&metrics, "infra") >= 2, "retried");
        assert_eq!(validation_errors(&metrics, "deterministic"), 0);
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }

    fn slots_requested(metrics: &ValidatorMetrics) -> Option<String> {
        metrics
            .encode()
            .lines()
            .find_map(|line| line.strip_prefix("gas_killer_validation_queue_wait_seconds_count "))
            .map(str::to_owned)
            .filter(|count| count != "0")
    }

    /// A later attempt of a session shares the first attempt's deadline, so once the first
    /// attempt's trace is aborted at the end of the round the later one gives up too, rather
    /// than taking the turn and tracing afresh for a session nobody will sign.
    #[tokio::test]
    async fn a_later_attempt_gives_up_with_the_first_instead_of_tracing_again() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let runtime = TraceRuntime::new(1).unwrap();
        let metrics = Arc::new(ValidatorMetrics::new());
        let resolver = DigestResolver::new(
            Arc::new(GasKillerValidator::with_rpc_url(url)),
            runtime.pool().with_metrics(Arc::clone(&metrics)),
        );
        let task = GasKillerTaskData {
            block_height: 1,
            block_hash: B256::repeat_byte(1),
            ..Default::default()
        };
        let round_ends = Instant::now() + Duration::from_millis(300);

        let first = tokio::spawn({
            let (resolver, task) = (resolver.clone(), task.clone());
            async move { resolver.resolve(7, &task, None, round_ends).await }
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let later = tokio::spawn({
            let (resolver, task) = (resolver.clone(), task.clone());
            async move { resolver.resolve(7, &task, None, round_ends).await }
        });

        assert!(first.await.unwrap().is_none());
        let started = Instant::now();
        assert!(later.await.unwrap().is_none());
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(
            slots_requested(&metrics).as_deref(),
            Some("1"),
            "only the first attempt may ever have asked for a trace slot"
        );
        drop(resolver);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
    }
}
