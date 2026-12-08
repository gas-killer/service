use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use gas_killer_common::ReadOnlyProvider;
use gas_killer_common::bindings::gaskillersdk::GasKillerSDK;
use reqwest::Client;
use scripts::deployment::{TARGET_ADDRESS_KEY, target_address};
use scripts::task_payload::{
    submit_payload, submitter_key, task_status_url, wait_for_ready_payload,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;
use url::Url;

// ── Config types ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default = "default_router_url")]
    router_url: String,
    /// Required when any request uses `block_height = 0` or `verify = true`.
    http_rpc: Option<String>,
    /// API key sent as `Authorization: Bearer <key>` on every `/tasks` request. Mint one with
    /// the `create_api_key` tool. Falls back to the `GAS_KILLER_API_KEY` environment variable
    /// when unset; leave empty for a router that does not require auth.
    api_key: Option<String>,
    #[serde(default = "default_ingress_timeout_secs")]
    ingress_timeout_secs: u64,
    #[serde(default)]
    scenarios: Vec<Scenario>,
}

fn default_router_url() -> String {
    "http://localhost:8080".to_string()
}

fn default_ingress_timeout_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Default)]
enum TransitionIndex {
    #[default]
    Auto,
    Fixed(u64),
}

impl<'de> serde::Deserialize<'de> for TransitionIndex {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = TransitionIndex;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, r#"an integer or "auto""#)
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(TransitionIndex::Fixed(v))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map(TransitionIndex::Fixed)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(v), &self))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v == "auto" {
                    Ok(TransitionIndex::Auto)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(v), &self))
                }
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Serial,
    Parallel,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Serial => write!(f, "serial"),
            Mode::Parallel => write!(f, "parallel"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Scenario {
    name: String,
    #[serde(default)]
    mode: Mode,
    /// Milliseconds to wait between requests in serial mode (ignored for parallel).
    #[serde(default)]
    delay_between_ms: u64,
    requests: Vec<RequestConfig>,
}

#[derive(Debug, Deserialize, Clone)]
struct RequestConfig {
    /// Human-readable label for output. Defaults to "request N".
    label: Option<String>,
    target_address: String,
    /// ABI-encoded call data, as either a 0x-prefixed hex string ("0xdeadbeef")
    /// or a bracketed decimal byte array ("[222,173,190,239]").
    call_data: String,
    from_address: String,
    /// State transition sequence number. Set to "auto" or omit to let the server assign the next available slot.
    #[serde(default)]
    transition_index: TransitionIndex,
    /// Wei value as a decimal or 0x-prefixed hex string (default: "0").
    #[serde(default = "default_value")]
    value: String,
    /// Set to 0 to auto-fetch the current block from `http_rpc`.
    #[serde(default)]
    block_height: u64,
    /// When true, poll `GET /tasks/{id}` after a 202 and submit the rendered payload.
    ///
    /// The router renders a `verifyAndUpdate` transaction rather than broadcasting it, so
    /// nothing reaches the chain until a caller signs and sends that payload. `verify` therefore
    /// requires this; see [`check_verify_submits`]. Signing uses `$FUNDED_KEY`, falling back to
    /// `$PRIVATE_KEY`, so it spends real funds on a live chain.
    #[serde(default)]
    submit: bool,
    /// When true, poll stateTransitionCount() after a 202 to confirm verifyAndUpdate ran.
    #[serde(default)]
    verify: bool,
    /// How long to wait, in seconds, for the payload to render and for the on-chain effect to
    /// appear. Covers both waits when `submit = true` (default: 150).
    #[serde(default = "default_verify_timeout")]
    verify_timeout_secs: u64,
}

fn default_value() -> String {
    "0".to_string()
}

fn default_verify_timeout() -> u64 {
    150
}

// ── API wire types ────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
struct ApiRequestBody {
    target_address: String,
    call_data: Vec<u8>,
    /// `None` serializes as JSON `null` → server resolves the index at dequeue time.
    transition_index: Option<u64>,
    from_address: String,
    value: String,
    block_height: u64,
}

#[derive(Debug, Serialize)]
struct ApiRequest {
    body: ApiRequestBody,
}

/// Body returned by `POST /tasks` when a task is accepted for aggregation.
#[derive(Debug, Deserialize)]
struct AcceptedResponse {
    task_id: String,
    status: String,
}

// ── Result types ──────────────────────────────────────────────────────────────

enum OnChainResult {
    Confirmed { elapsed: Duration },
    TimedOut { elapsed: Duration },
    Error(String),
}

struct RequestResult {
    label: String,
    status: u16,
    api_success: bool,
    message: String,
    elapsed: Duration,
    on_chain: Option<OnChainResult>,
}

impl RequestResult {
    fn passed(&self) -> bool {
        if !self.api_success || self.status != 202 {
            return false;
        }
        match &self.on_chain {
            None => true,
            Some(OnChainResult::Confirmed { .. }) => true,
            Some(OnChainResult::TimedOut { .. }) | Some(OnChainResult::Error(_)) => false,
        }
    }
}

// ── On-chain verification ─────────────────────────────────────────────────────

async fn verify_on_chain(
    provider: &ReadOnlyProvider,
    target: Address,
    initial_count: u64,
    timeout: Duration,
) -> OnChainResult {
    let contract = GasKillerSDK::new(target, provider.clone());
    let poll_interval = Duration::from_secs(10);
    let start = Instant::now();

    loop {
        match contract.stateTransitionCount().call().await {
            Ok(count) => {
                let count = count.to::<u64>();
                println!(
                    "       stateTransitionCount: {} (initial: {}, elapsed: {:.0}s)",
                    count,
                    initial_count,
                    start.elapsed().as_secs_f64(),
                );
                if count > initial_count {
                    return OnChainResult::Confirmed {
                        elapsed: start.elapsed(),
                    };
                }
            }
            Err(e) => {
                return OnChainResult::Error(format!("stateTransitionCount call failed: {e}"));
            }
        }

        if start.elapsed() >= timeout {
            return OnChainResult::TimedOut {
                elapsed: start.elapsed(),
            };
        }

        sleep(poll_interval).await;
    }
}

// ── Endpoints ─────────────────────────────────────────────────────────────────

/// Where and how to reach the router and the chain, for the lifetime of a run.
///
/// Held behind `Arc`s so parallel-mode requests, which are spawned onto their own tasks and so
/// must own everything they touch, can clone it cheaply.
#[derive(Clone)]
struct Endpoints {
    client: Arc<Client>,
    router_url: Arc<String>,
    api_key: Arc<Option<String>>,
    /// `None` when no request needs an RPC endpoint.
    http_rpc: Arc<Option<String>>,
    /// Every payload is submitted from the one funded key, and each submission reads the pending
    /// nonce afresh, so parallel requests take turns here or two of them send the same nonce.
    submit_turn: Arc<tokio::sync::Mutex<()>>,
}

impl Endpoints {
    fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|k| !k.is_empty())
    }

    /// Waits for the router to render the task's payload, then signs and submits it.
    ///
    /// This is the step that actually puts `verifyAndUpdate` on-chain in ingress mode; the
    /// router only prepares the transaction. Uses `FUNDED_KEY` in preference to `PRIVATE_KEY`.
    async fn submit_rendered_payload(
        &self,
        task_id: &str,
        ready_timeout_secs: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let http_rpc = self
            .http_rpc
            .as_deref()
            .ok_or("`http_rpc` is required when `submit = true`")?;
        let status_url = task_status_url(&self.router_url, task_id)?;
        let payload = wait_for_ready_payload(
            &self.client,
            &status_url,
            self.api_key(),
            task_id,
            ready_timeout_secs,
        )
        .await?;
        let _turn = self.submit_turn.lock().await;
        submit_payload(&payload, http_rpc, &submitter_key()?).await
    }
}

// ── Core execution ────────────────────────────────────────────────────────────

/// Rejects any request that sets `verify` without `submit`, naming each one.
///
/// The router only renders the `verifyAndUpdate` payload; the runner is what sends it. Without
/// `submit` the transition count never moves, and `verify` would spend its whole timeout before
/// failing in a way that looks like a broken deployment.
fn check_verify_submits(config: &Config) -> Result<(), String> {
    let offenders: Vec<String> = config
        .scenarios
        .iter()
        .flat_map(|s| {
            s.requests
                .iter()
                .enumerate()
                .filter(|(_, r)| r.verify && !r.submit)
                .map(|(i, r)| {
                    let label = r
                        .label
                        .clone()
                        .unwrap_or_else(|| format!("request {}", i + 1));
                    format!("{}/{label}", s.name)
                })
        })
        .collect();
    if offenders.is_empty() {
        return Ok(());
    }
    Err(format!(
        "`verify = true` needs `submit = true`, since the router renders the verifyAndUpdate \
         payload but never sends it: {}",
        offenders.join(", ")
    ))
}

async fn send_request(
    endpoints: &Endpoints,
    cfg: &RequestConfig,
    current_block: u64,
    provider: Option<&ReadOnlyProvider>,
    index: usize,
) -> RequestResult {
    let label = request_label(cfg, index);

    let block_height = if cfg.block_height == 0 {
        current_block
    } else {
        cfg.block_height
    };

    let call_data = match parse_call_data(&cfg.call_data) {
        Ok(b) => b,
        Err(e) => {
            return RequestResult {
                label,
                status: 0,
                api_success: false,
                message: format!("invalid call_data: {e}"),
                elapsed: Duration::ZERO,
                on_chain: None,
            };
        }
    };

    // Fetch stateTransitionCount only when needed as a verify baseline.
    // Auto transition_index is now resolved server-side; no client-side fetch required.
    let on_chain_count: Option<u64> = if cfg.verify {
        let addr = match cfg.target_address.parse::<Address>() {
            Ok(a) => a,
            Err(e) => {
                return RequestResult {
                    label,
                    status: 0,
                    api_success: false,
                    message: format!("invalid target_address: {e}"),
                    elapsed: Duration::ZERO,
                    on_chain: None,
                };
            }
        };
        match provider {
            Some(p) => match GasKillerSDK::new(addr, p.clone())
                .stateTransitionCount()
                .call()
                .await
            {
                Ok(v) => Some(v.to::<u64>()),
                Err(e) => {
                    return RequestResult {
                        label,
                        status: 0,
                        api_success: false,
                        message: format!("failed to read stateTransitionCount: {e}"),
                        elapsed: Duration::ZERO,
                        on_chain: None,
                    };
                }
            },
            None => {
                return RequestResult {
                    label,
                    status: 0,
                    api_success: false,
                    message: "`http_rpc` is required when `verify = true`".to_string(),
                    elapsed: Duration::ZERO,
                    on_chain: None,
                };
            }
        }
    } else {
        None
    };

    // None → server resolves the next available slot; Some(n) → explicit fixed index.
    let transition_index: Option<u64> = match cfg.transition_index {
        TransitionIndex::Fixed(n) => Some(n),
        TransitionIndex::Auto => None,
    };

    let payload = ApiRequest {
        body: ApiRequestBody {
            target_address: cfg.target_address.clone(),
            call_data,
            transition_index,
            from_address: cfg.from_address.clone(),
            value: cfg.value.clone(),
            block_height,
        },
    };

    let url = format!("{}/tasks", endpoints.router_url.trim_end_matches('/'));
    let start = Instant::now();
    let mut req = endpoints.client.post(&url).json(&payload);
    if let Some(key) = endpoints.api_key() {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let resp = req.send().await;
    let elapsed = start.elapsed();

    // The router acknowledges an accepted submission with `202 Accepted` and a
    // `{ task_id, status }` body; any other status carries an error envelope, surfaced verbatim
    // in the report.
    let (status, api_success, message, task_id) = match resp {
        Err(e) => (0u16, false, format!("connection error: {e}"), None),
        Ok(r) => {
            let status = r.status().as_u16();
            match r.text().await {
                Ok(body_text) if status == 202 => {
                    match serde_json::from_str::<AcceptedResponse>(&body_text) {
                        Ok(body) => (
                            status,
                            true,
                            format!("{} (task {})", body.status, body.task_id),
                            Some(body.task_id),
                        ),
                        Err(e) => {
                            let trimmed = body_text.trim();
                            let msg = if trimmed.is_empty() {
                                format!("202 with empty body; parse error: {e}")
                            } else {
                                format!("{trimmed} (unparseable 202: {e})")
                            };
                            (status, false, msg, None)
                        }
                    }
                }
                Ok(body_text) => {
                    let trimmed = body_text.trim();
                    let msg = if trimmed.is_empty() {
                        format!("HTTP {status} with empty body")
                    } else {
                        trimmed.to_string()
                    };
                    (status, false, msg, None)
                }
                Err(e) => (
                    status,
                    false,
                    format!("failed to read response body: {e}"),
                    None,
                ),
            }
        }
    };

    // Land the rendered payload before checking for its effect. Ordering matters: the verify
    // poll below watches for a state transition that only this submission can cause.
    if cfg.submit && api_success && status == 202 {
        let outcome = match task_id.as_deref() {
            Some(id) => {
                println!("       Waiting for the rendered payload, then submitting...");
                endpoints
                    .submit_rendered_payload(id, cfg.verify_timeout_secs)
                    .await
                    .map_err(|e| format!("submit failed: {e}"))
            }
            None => Err("`submit = true` but the 202 carried no task_id".to_string()),
        };
        if let Err(e) = outcome {
            return RequestResult {
                label,
                status,
                api_success,
                message,
                elapsed,
                on_chain: Some(OnChainResult::Error(e)),
            };
        }
    }

    // Verify on-chain only if the API accepted the request
    let on_chain = if cfg.verify && api_success && status == 202 {
        if let (Some(p), Some(count), Ok(addr)) = (
            provider,
            on_chain_count,
            cfg.target_address.parse::<Address>(),
        ) {
            println!("       Waiting for on-chain confirmation...");
            Some(
                verify_on_chain(p, addr, count, Duration::from_secs(cfg.verify_timeout_secs)).await,
            )
        } else {
            None
        }
    } else {
        None
    };

    RequestResult {
        label,
        status,
        api_success,
        message,
        elapsed,
        on_chain,
    }
}

fn print_result(result: &RequestResult, index: usize, total: usize) {
    let icon = if result.passed() { "✅" } else { "❌" };
    let status_str = if result.status == 0 {
        "—".to_string()
    } else {
        result.status.to_string()
    };
    println!(
        "  [{}/{}] {}  {} ({})  {:.0}ms  \"{}\"",
        index + 1,
        total,
        icon,
        result.label,
        status_str,
        result.elapsed.as_millis(),
        result.message,
    );
    match &result.on_chain {
        Some(OnChainResult::Confirmed { elapsed }) => {
            println!(
                "         ⛓️  verifyAndUpdate confirmed  ({:.0}s)",
                elapsed.as_secs_f64()
            );
        }
        Some(OnChainResult::TimedOut { elapsed }) => {
            println!(
                "         ⛓️  ❌ verifyAndUpdate not seen after {:.0}s",
                elapsed.as_secs_f64()
            );
        }
        Some(OnChainResult::Error(e)) => {
            println!("         ⛓️  ❌ on-chain check failed: {e}");
        }
        None => {}
    }
}

fn request_label(cfg: &RequestConfig, index: usize) -> String {
    cfg.label
        .clone()
        .unwrap_or_else(|| format!("request {}", index + 1))
}

/// The result for a request that was never sent because the chain head couldn't be read.
fn head_read_failed(cfg: &RequestConfig, index: usize, error: &str) -> RequestResult {
    RequestResult {
        label: request_label(cfg, index),
        status: 0,
        api_success: false,
        message: format!("not sent: couldn't read the chain head to anchor it: {error}"),
        elapsed: Duration::ZERO,
        on_chain: None,
    }
}

/// The chain head, for requests with `block_height = 0`. Returns `0` when no request in
/// `requests` needs it; `send_request` only reads the value for a `block_height = 0` request.
async fn head_block_for(
    requests: &[RequestConfig],
    provider: Option<&ReadOnlyProvider>,
) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    if !requests.iter().any(|r| r.block_height == 0) {
        return Ok(0);
    }
    let provider = provider.ok_or("`http_rpc` is required when block_height = 0")?;
    Ok(provider.get_block_number().await?)
}

/// Runs one scenario. A request with `block_height = 0` is anchored at the chain head read just
/// before it is sent (#357):
/// - serial: per request, since a request that settles mines a block (`send_request` waits for
///   the receipt), and anchoring the next one at the old head would expire its payload;
/// - parallel: once for the scenario, shared by all its requests. So a parallel scenario with more
///   than one `submit = true`, `block_height = 0` request still expires all but the first to
///   settle; put those in a serial scenario.
///
/// A head that can't be read fails the requests it would have anchored, without sending them,
/// and the run goes on.
async fn run_scenario(
    endpoints: &Endpoints,
    scenario: &Scenario,
    provider: Option<Arc<ReadOnlyProvider>>,
) -> Vec<RequestResult> {
    let total = scenario.requests.len();
    let delay_str = if scenario.mode == Mode::Serial && scenario.delay_between_ms > 0 {
        format!(", {}ms delay", scenario.delay_between_ms)
    } else {
        String::new()
    };
    println!(
        "\n━━━  {}  [{}{}, {} requests]  ━━━",
        scenario.name, scenario.mode, delay_str, total,
    );

    match scenario.mode {
        Mode::Serial => {
            let mut results = Vec::with_capacity(total);
            for (i, req_cfg) in scenario.requests.iter().enumerate() {
                let result = match head_block_for(
                    std::slice::from_ref(req_cfg),
                    provider.as_deref(),
                )
                .await
                {
                    Ok(current_block) => {
                        if req_cfg.block_height == 0 {
                            println!("  [{}/{total}] anchored at block {current_block}", i + 1);
                        }
                        send_request(endpoints, req_cfg, current_block, provider.as_deref(), i)
                            .await
                    }
                    Err(e) => head_read_failed(req_cfg, i, &e.to_string()),
                };
                print_result(&result, i, total);
                results.push(result);
                if i + 1 < total && scenario.delay_between_ms > 0 {
                    sleep(Duration::from_millis(scenario.delay_between_ms)).await;
                }
            }
            results
        }
        Mode::Parallel => {
            let current_block = match head_block_for(&scenario.requests, provider.as_deref()).await
            {
                Ok(block) => block,
                Err(e) => {
                    let error = e.to_string();
                    let results: Vec<_> = scenario
                        .requests
                        .iter()
                        .enumerate()
                        .map(|(i, req_cfg)| head_read_failed(req_cfg, i, &error))
                        .collect();
                    for (i, result) in results.iter().enumerate() {
                        print_result(result, i, total);
                    }
                    return results;
                }
            };
            if scenario.requests.iter().any(|r| r.block_height == 0) {
                println!("  anchored at block {current_block}");
            }
            let handles: Vec<_> = scenario
                .requests
                .iter()
                .enumerate()
                .map(|(i, req_cfg)| {
                    let endpoints = endpoints.clone();
                    let req_cfg = req_cfg.clone();
                    let provider = provider.clone();
                    tokio::spawn(async move {
                        send_request(&endpoints, &req_cfg, current_block, provider.as_deref(), i)
                            .await
                    })
                })
                .collect();

            let mut results = Vec::with_capacity(total);
            for handle in handles {
                results.push(handle.await.expect("task panicked"));
            }
            for (i, result) in results.iter().enumerate() {
                print_result(result, i, total);
            }
            results
        }
    }
}

fn print_scenario_summary(results: &[RequestResult]) {
    let passed = results.iter().filter(|r| r.passed()).count();
    let total = results.len();
    let verified = results
        .iter()
        .filter(|r| matches!(&r.on_chain, Some(OnChainResult::Confirmed { .. })))
        .count();
    let verify_requested = results.iter().filter(|r| r.on_chain.is_some()).count();

    if passed == total {
        if verify_requested > 0 {
            println!(
                "  Summary: {}/{} passed ✅  ({}/{} on-chain verified)",
                passed, total, verified, verify_requested
            );
        } else {
            println!("  Summary: {}/{} passed ✅", passed, total);
        }
    } else if verify_requested > 0 {
        println!(
            "  Summary: {}/{} passed ❌  ({}/{} on-chain verified)",
            passed, total, verified, verify_requested
        );
    } else {
        println!("  Summary: {}/{} passed ❌", passed, total);
    }
}

/// Parse the `call_data` field into raw bytes. Accepts either a 0x-prefixed hex
/// string ("0xdeadbeef") or a bracketed decimal byte array ("[222,173,190,239]").
/// A trailing comma in the byte array is tolerated.
fn parse_call_data(s: &str) -> Result<Vec<u8>, String> {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let inner = rest
            .strip_suffix(']')
            .ok_or_else(|| "malformed byte array: missing closing ']'".to_string())?;
        inner
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<u8>().map_err(|e| format!("byte \"{t}\": {e}")))
            .collect()
    } else {
        let stripped = trimmed.trim_start_matches("0x").trim_start_matches("0X");
        alloy::hex::decode(stripped).map_err(|e| e.to_string())
    }
}

/// Replace `$VAR_NAME` tokens in `s` with values from the environment.
fn interpolate_env(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let mut name = String::new();
        while let Some(&nc) = chars.peek() {
            if nc.is_ascii_alphanumeric() || nc == '_' {
                name.push(nc);
                chars.next();
            } else {
                break;
            }
        }
        if name.is_empty() {
            out.push('$');
        } else {
            match std::env::var(&name) {
                Ok(val) => out.push_str(&val),
                Err(_) => return Err(format!("env var ${name} is not set")),
            }
        }
    }
    Ok(out)
}

/// Parse a `kubectl` target_address sentinel into `(configmap, key)`.
///
/// Returns `None` for any other value (i.e. a literal address). Supported forms:
///   "kubectl"                    → configmap "gas-killer-smoke-target", key "target"
///   "kubectl:<configmap>"        → key "target"
///   "kubectl:<configmap>/<key>"
fn parse_kubectl_sentinel(value: &str) -> Option<(String, String)> {
    let rest = if value == "kubectl" {
        ""
    } else {
        value.strip_prefix("kubectl:")?
    };
    let (configmap, key) = if rest.is_empty() {
        ("gas-killer-smoke-target", "target")
    } else if let Some((cm, k)) = rest.split_once('/') {
        (cm, k)
    } else {
        (rest, "target")
    };
    Some((configmap.to_string(), key.to_string()))
}

/// Read a value from a Kubernetes ConfigMap via the local `kubectl`.
/// Namespace follows the current kube-context unless `SMOKE_TARGET_NAMESPACE` is set.
fn fetch_configmap_value(configmap: &str, key: &str) -> Result<String, String> {
    let mut cmd = std::process::Command::new("kubectl");
    // Bracket notation so keys containing '.' or '-' (valid ConfigMap key chars) are taken
    // literally instead of being misparsed as nested fields by kubectl's jsonpath.
    cmd.args([
        "get",
        "configmap",
        configmap,
        "-o",
        &format!("jsonpath={{.data['{key}']}}"),
    ]);
    if let Ok(ns) = std::env::var("SMOKE_TARGET_NAMESPACE")
        && !ns.is_empty()
    {
        cmd.args(["-n", &ns]);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run kubectl (is it installed and on PATH?): {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "`kubectl get configmap {configmap}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        return Err(format!(
            "configmap '{configmap}' has no value at key '{key}' — has the deploy-target job run?"
        ));
    }
    Ok(value)
}

/// Parse a `local` target_address sentinel into the deployment-JSON key it maps to.
///
/// Returns `None` for any other value (i.e. a literal address). Supported forms:
///   "local"        → the deployed-target key
///   "local:<key>"  → that key under `addresses`
fn parse_local_sentinel(value: &str) -> Option<String> {
    let rest = if value == "local" {
        ""
    } else {
        value.strip_prefix("local:")?
    };
    Some(if rest.is_empty() {
        TARGET_ADDRESS_KEY.to_string()
    } else {
        rest.to_string()
    })
}

/// Read an address from the local deployment JSON under `addresses.<key>`.
/// Path follows `AVS_DEPLOYMENT_PATH`, defaulting to the file the local stack writes.
fn fetch_local_deploy_address(key: &str) -> Result<String, String> {
    let path = match std::env::var("AVS_DEPLOYMENT_PATH") {
        Ok(p) if !p.trim().is_empty() => p,
        _ => "config/.nodes/avs_deploy.json".to_string(),
    };
    let content = std::fs::read_to_string(&path).map_err(|e| {
        format!("failed to read deployment JSON at '{path}' (set AVS_DEPLOYMENT_PATH?): {e}")
    })?;
    let json: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("failed to parse '{path}': {e}"))?;
    // The deployed-target key resolves through the shared lookup so it picks up the same
    // fallback every other tool uses; any other key is read verbatim.
    let address = if key == TARGET_ADDRESS_KEY {
        target_address(&json)
    } else {
        json.get("addresses")
            .and_then(|a| a.get(key))
            .and_then(|v| v.as_str())
    };
    address.map(str::to_string).ok_or_else(|| {
        format!("deployment JSON '{path}' has no addresses.{key} — has the deploy run?")
    })
}

/// Derive the address of the `PRIVATE_KEY` the local stack signs with.
/// Resolves a `from_address = "local"` sentinel to whatever key the local config uses.
fn local_from_address() -> Result<String, String> {
    let key = std::env::var("PRIVATE_KEY")
        .map_err(|_| "PRIVATE_KEY must be set to resolve from_address \"local\"".to_string())?;
    let signer: PrivateKeySigner = key
        .parse()
        .map_err(|e| format!("PRIVATE_KEY is not a valid private key: {e}"))?;
    Ok(signer.address().to_string())
}

/// Resolve a `target_address` value, expanding `kubectl`/`local` sentinels to a live
/// address. Returns `Ok(None)` for a literal address (left unchanged). `cache` memoizes
/// each distinct sentinel so repeated requests don't redo the lookup.
fn resolve_target_address(
    value: &str,
    cache: &mut HashMap<String, String>,
) -> Result<Option<String>, String> {
    enum Source {
        Kubectl(String, String),
        Local(String),
    }
    let source = if let Some((configmap, key)) = parse_kubectl_sentinel(value) {
        Source::Kubectl(configmap, key)
    } else if let Some(key) = parse_local_sentinel(value) {
        Source::Local(key)
    } else {
        return Ok(None);
    };

    if let Some(v) = cache.get(value) {
        return Ok(Some(v.clone()));
    }

    let resolved = match source {
        Source::Kubectl(configmap, key) => fetch_configmap_value(&configmap, &key),
        Source::Local(key) => fetch_local_deploy_address(&key),
    }
    .map_err(|e| format!("resolving target_address \"{value}\": {e}"))?;

    resolved.parse::<Address>().map_err(|e| {
        format!("target_address \"{value}\" resolved to {resolved:?}, not a valid address: {e}")
    })?;
    println!("Resolved target_address \"{value}\" → {resolved}");
    cache.insert(value.to_string(), resolved.clone());
    Ok(Some(resolved))
}

/// Resolve a `from_address` value, expanding the `local` sentinel (derive from
/// `PRIVATE_KEY`). Returns `Ok(None)` for a literal address (left unchanged).
fn resolve_from_address(
    value: &str,
    cache: &mut HashMap<String, String>,
) -> Result<Option<String>, String> {
    if value != "local" {
        return Ok(None);
    }
    if let Some(v) = cache.get(value) {
        return Ok(Some(v.clone()));
    }
    let resolved =
        local_from_address().map_err(|e| format!("resolving from_address \"{value}\": {e}"))?;
    println!("Resolved from_address \"{value}\" → {resolved}");
    cache.insert(value.to_string(), resolved.clone());
    Ok(Some(resolved))
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    gas_killer_common::tls::install_crypto_provider();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: run_scenario <config.toml> [--scenarios <name1,name2,...>]");
        eprintln!(
            "Example: cargo run -p scripts --bin run_scenario -- scripts/scenarios/example.toml"
        );
        eprintln!(
            "Example: cargo run -p scripts --bin run_scenario -- scripts/scenarios/example.toml --scenarios smoke,stress"
        );
        std::process::exit(1);
    }

    dotenv::dotenv().ok();

    let config_path = &args[1];
    let raw = std::fs::read_to_string(config_path)
        .map_err(|e| format!("failed to read {config_path}: {e}"))?;
    let config_str = interpolate_env(&raw).map_err(|e| format!("config error: {e}"))?;
    let mut config: Config =
        toml::from_str(&config_str).map_err(|e| format!("failed to parse config: {e}"))?;

    check_verify_submits(&config)?;

    if let Some(pos) = args.iter().position(|a| a == "--scenarios") {
        let names: Vec<&str> = args
            .get(pos + 1)
            .ok_or("--scenarios requires a comma-separated list of names")?
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        config
            .scenarios
            .retain(|s| names.contains(&s.name.as_str()));
        if config.scenarios.is_empty() {
            eprintln!("No scenarios matched: {}", names.join(", "));
            std::process::exit(1);
        }
    }

    if config.scenarios.is_empty() {
        eprintln!("No scenarios defined in config.");
        std::process::exit(1);
    }

    // Resolve `kubectl`/`local` sentinels in target_address and from_address to live values.
    // `kubectl` reads the smoke target published to `gas-killer-smoke-target` by the
    // deploy-target job; `local` reads the local deploy JSON (target) or derives from
    // `PRIVATE_KEY` (from). This lets the toml carry `"local"` / `"kubectl"` instead of a
    // hardcoded address. Each distinct sentinel is resolved once and cached.
    {
        let mut target_cache: HashMap<String, String> = HashMap::new();
        let mut from_cache: HashMap<String, String> = HashMap::new();
        for scenario in &mut config.scenarios {
            for req in &mut scenario.requests {
                if let Some(resolved) =
                    resolve_target_address(&req.target_address, &mut target_cache)?
                {
                    req.target_address = resolved;
                }
                if let Some(resolved) = resolve_from_address(&req.from_address, &mut from_cache)? {
                    req.from_address = resolved;
                }
            }
        }
    }

    // `submit` needs the RPC to send the rendered payload, the same way `verify` needs it to
    // read the target's transition count.
    let needs_rpc = config
        .scenarios
        .iter()
        .flat_map(|s| s.requests.iter())
        .any(|r| r.block_height == 0 || r.verify || r.submit);

    let provider: Option<Arc<ReadOnlyProvider>> = if needs_rpc {
        let rpc = config.http_rpc.as_deref().ok_or(
            "`http_rpc` is required when block_height = 0, verify = true, or submit = true",
        )?;
        Some(Arc::new(
            ProviderBuilder::new().connect_http(Url::parse(rpc)?),
        ))
    } else {
        None
    };

    let mut client_builder = Client::builder();
    if config.ingress_timeout_secs > 0 {
        client_builder = client_builder.timeout(Duration::from_secs(config.ingress_timeout_secs));
    }
    // The config field takes precedence; fall back to the environment so CI/automation can inject
    // a key without editing the scenario file.
    let api_key = config
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .or_else(|| std::env::var("GAS_KILLER_API_KEY").ok())
        .filter(|k| !k.is_empty());

    println!("Router: {}", config.router_url);
    println!(
        "API key: {}",
        if api_key.is_some() {
            "configured"
        } else {
            "none"
        }
    );

    let endpoints = Endpoints {
        client: Arc::new(client_builder.build()?),
        router_url: Arc::new(config.router_url.clone()),
        api_key: Arc::new(api_key),
        http_rpc: Arc::new(config.http_rpc.clone()),
        submit_turn: Arc::default(),
    };

    let mut all_results: Vec<RequestResult> = Vec::new();

    for scenario in &config.scenarios {
        let results = run_scenario(&endpoints, scenario, provider.clone()).await;
        print_scenario_summary(&results);
        all_results.extend(results);
    }

    let total = all_results.len();
    let passed = all_results.iter().filter(|r| r.passed()).count();
    let failed = total - passed;

    println!("\n━━━  Overall: {}/{} passed", passed, total);
    if failed > 0 {
        println!("     Failed requests:");
        for r in all_results.iter().filter(|r| !r.passed()) {
            println!("       ❌ {}  ({})  \"{}\"", r.label, r.status, r.message);
        }
        std::process::exit(1);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with_block(block_height: u64) -> RequestConfig {
        toml::from_str(&format!(
            r#"
            target_address = "0x0000000000000000000000000000000000000001"
            call_data = "0xdeadbeef"
            from_address = "0x0000000000000000000000000000000000000002"
            block_height = {block_height}
            "#
        ))
        .unwrap()
    }

    /// Each call reads the head again, so a serial scenario anchors every `block_height = 0`
    /// request at the head as of that request, not the head when the file started (#357).
    #[tokio::test]
    async fn head_block_is_read_on_every_call() {
        use alloy::providers::mock::Asserter;
        let asserter = Asserter::new();
        asserter.push_success(&alloy::primitives::U64::from(100u64));
        asserter.push_success(&alloy::primitives::U64::from(101u64));
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let requests = [request_with_block(0)];

        assert_eq!(
            head_block_for(&requests, Some(&provider)).await.unwrap(),
            100
        );
        assert_eq!(
            head_block_for(&requests, Some(&provider)).await.unwrap(),
            101
        );
    }

    /// A head that can't be read fails the requests it would have anchored, unsent, instead of
    /// ending the run: serial per request, parallel for the whole scenario.
    #[tokio::test]
    async fn a_failed_head_read_fails_the_requests_not_the_run() {
        use alloy::providers::mock::Asserter;
        let endpoints = Endpoints {
            client: Arc::new(Client::new()),
            router_url: Arc::new("http://127.0.0.1:9".into()),
            api_key: Arc::default(),
            http_rpc: Arc::default(),
            submit_turn: Arc::default(),
        };
        for mode in ["serial", "parallel"] {
            let asserter = Asserter::new();
            asserter.push_failure_msg("rate limited");
            asserter.push_failure_msg("rate limited");
            let provider = Arc::new(ProviderBuilder::new().connect_mocked_client(asserter));
            let scenario: Scenario = toml::from_str(&format!(
                r#"
                name = "{mode}"
                mode = "{mode}"
                [[requests]]
                target_address = "0x0000000000000000000000000000000000000001"
                call_data = "0xdeadbeef"
                from_address = "0x0000000000000000000000000000000000000002"
                [[requests]]
                label = "second"
                target_address = "0x0000000000000000000000000000000000000001"
                call_data = "0xdeadbeef"
                from_address = "0x0000000000000000000000000000000000000002"
                "#
            ))
            .unwrap();

            let results = run_scenario(&endpoints, &scenario, Some(provider)).await;

            assert_eq!(results.len(), 2, "{mode}");
            assert_eq!(results[1].label, "second", "{mode}");
            for result in &results {
                assert!(!result.passed(), "{mode}");
                assert!(
                    result.message.contains("rate limited"),
                    "{mode}: {}",
                    result.message
                );
            }
        }
    }

    /// A request with a fixed `block_height` needs no head, so none is read.
    #[tokio::test]
    async fn no_head_is_read_without_an_auto_block_request() {
        let requests = [request_with_block(50)];
        assert_eq!(head_block_for(&requests, None).await.unwrap(), 0);
    }

    #[test]
    fn local_sentinel_defaults_to_the_target_key() {
        assert_eq!(
            parse_local_sentinel("local").as_deref(),
            Some(TARGET_ADDRESS_KEY)
        );
    }

    /// Existing scenario files predate `submit` and must keep their current behaviour: the
    /// runner posts the task and never sends a transaction of its own.
    #[test]
    fn submit_defaults_to_false_when_absent() {
        let config: Config = toml::from_str(
            r#"
            [[scenarios]]
            name = "smoke"

              [[scenarios.requests]]
              target_address = "local"
              call_data      = "0xdeadbeef"
              from_address   = "local"
            "#,
        )
        .unwrap();

        let request = &config.scenarios[0].requests[0];
        assert!(!request.submit);
        assert!(!request.verify);
        assert_eq!(request.verify_timeout_secs, 150);
    }

    #[test]
    fn submit_is_read_from_the_config() {
        let config: Config = toml::from_str(
            r#"
            [[scenarios]]
            name = "generated"

              [[scenarios.requests]]
              target_address = "local:onchainLife"
              call_data      = "0xdeadbeef"
              from_address   = "local"
              submit         = true
              verify         = true
            "#,
        )
        .unwrap();

        let request = &config.scenarios[0].requests[0];
        assert!(request.submit);
        assert!(request.verify);
    }

    fn parse(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn verify_without_submit_is_rejected_by_name() {
        let config = parse(
            r#"
            [[scenarios]]
            name = "smoke"

              [[scenarios.requests]]
              label          = "checked"
              target_address = "local"
              call_data      = "0xdeadbeef"
              from_address   = "local"
              submit         = true
              verify         = true

              [[scenarios.requests]]
              target_address = "local"
              call_data      = "0xdeadbeef"
              from_address   = "local"
              verify         = true

              [[scenarios.requests]]
              target_address = "local"
              call_data      = "0xdeadbeef"
              from_address   = "local"
            "#,
        );
        let err = check_verify_submits(&config).unwrap_err();
        assert!(err.contains("smoke/request 2"), "{err}");
        assert!(!err.contains("checked"), "{err}");
        assert!(!err.contains("request 3"), "{err}");
    }

    /// Every checked-in scenario must load past the check. Generated scenarios are untracked
    /// local output; `deploy_example`'s own tests cover what it renders.
    #[test]
    fn checked_in_scenarios_submit_whatever_they_verify() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "toml") {
                let config = parse(&std::fs::read_to_string(&path).unwrap());
                check_verify_submits(&config).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn local_sentinel_accepts_explicit_key() {
        assert_eq!(
            parse_local_sentinel("local:avsServiceManagerWrapper").as_deref(),
            Some("avsServiceManagerWrapper")
        );
    }

    #[test]
    fn literal_address_is_not_a_local_sentinel() {
        assert_eq!(
            parse_local_sentinel("0x912AEF8290516Ab2941B531990c89D0e7FABD98D"),
            None
        );
        // `kubectl` sentinels must not be swallowed by the `local` parser.
        assert_eq!(parse_local_sentinel("kubectl"), None);
    }

    #[test]
    fn parse_call_data_accepts_hex() {
        assert_eq!(
            parse_call_data("0xdeadbeef").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
        // The 0x prefix is optional.
        assert_eq!(
            parse_call_data("deadbeef").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(parse_call_data("0x").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn parse_call_data_accepts_byte_array() {
        assert_eq!(
            parse_call_data("[131,68,247,113]").unwrap(),
            vec![131, 68, 247, 113]
        );
        // Whitespace and a trailing comma are tolerated.
        assert_eq!(parse_call_data("[ 1, 2, 3, ]").unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_call_data("[]").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn parse_call_data_rejects_invalid_input() {
        // Byte out of u8 range.
        assert!(parse_call_data("[256]").is_err());
        // Non-numeric byte.
        assert!(parse_call_data("[1,foo,3]").is_err());
        // Malformed hex.
        assert!(parse_call_data("0xzz").is_err());
        // A leading '[' commits to the byte-array form, so a missing ']'
        // reports a malformed-array error rather than falling through to hex.
        let err = parse_call_data("[1,2,3").unwrap_err();
        assert!(err.contains("malformed byte array"), "got: {err}");
    }
}
