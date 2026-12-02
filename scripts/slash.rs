//! Manually slash the operators who signed a fraudulent round.
//!
//! Asks the router to re-execute one task's signed inputs (`POST /admin/slash/check`), prints the
//! verdict, and on `fraud` either prints the `GasKillerSlasher.slash` transaction for the slashing
//! authority (a multisig) to submit, or submits it directly with `--send` (dev and testnet, where
//! the authority is a plain key).
//!
//! ```text
//! # In-cluster, through a port-forward to the router (ADMIN_KEY from the Secret):
//! ADMIN_KEY=... cargo run -p scripts --bin slash -- --task-id <uuid> --slasher 0x...
//!
//! # Local anvil, authority = deployer key:
//! ADMIN_KEY=... SLASHER_PRIVATE_KEY=0x... HTTP_RPC=http://localhost:8545 \
//!   cargo run -p scripts --bin slash -- --task-id <uuid> --slasher 0x... --send
//! ```
//!
//! Exit status: 0 for `honest`, 1 for `fraud` (whether or not it was sent), 2 for
//! `inconclusive`, 3 when the check couldn't run or the arguments are inconsistent (`--send`
//! without `--slasher`), and 4 for `retry` (a transient failure: run it again), so a batch over
//! many tasks can tell them apart.

use std::env;
use std::process::ExitCode;

use alloy::network::EthereumWallet;
use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use clap::Parser;
use gas_killer_router::slash::{SlashCheckReport, Verdict};

#[derive(Parser)]
#[command(about = "Check a Gas Killer task for fraud and slash its signers")]
struct Args {
    /// The task whose signed round to check.
    #[arg(long)]
    task_id: String,
    /// Router base URL (the admin API is in-cluster only; port-forward to it).
    #[arg(long, default_value = "http://localhost:8080")]
    url: String,
    /// Where the re-execution is published; embedded in the slash call.
    #[arg(long)]
    reason_uri: Option<String>,
    /// The `GasKillerSlasher` to call (`addresses.gasKillerSlasher` in avs_deploy.json).
    #[arg(long)]
    slasher: Option<Address>,
    /// Submit the slash with `SLASHER_PRIVATE_KEY` over `HTTP_RPC` instead of printing it.
    /// Needs `--slasher`.
    #[arg(long)]
    send: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    // clap's own usage errors exit 2, the `inconclusive` status, so a bad invocation could pass
    // for a verdict: they exit 3 here. `--help` and `--version` still exit 0.
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(e) if e.use_stderr() => {
            let _ = e.print();
            return ExitCode::from(3);
        }
        Err(e) => {
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
    };
    match run(args).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("❌ {e}");
            ExitCode::from(3)
        }
    }
}

async fn run(args: Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    // Refused before the check, so a fraud can't exit 1 unsent.
    if args.send && args.slasher.is_none() {
        return Err("--send needs --slasher <address>".into());
    }
    let admin_key = env::var("ADMIN_KEY").map_err(|_| "ADMIN_KEY must be set")?;
    let mut body = serde_json::json!({ "task_id": args.task_id });
    if let Some(uri) = &args.reason_uri {
        body["reason_uri"] = serde_json::json!(uri);
    }
    let response = reqwest::Client::new()
        .post(format!(
            "{}/admin/slash/check",
            args.url.trim_end_matches('/')
        ))
        .bearer_auth(admin_key)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        return Err(format!("router answered {status}: {text}").into());
    }
    let report: SlashCheckReport = serde_json::from_str(&text)?;

    println!("task:     {}", report.task_id);
    println!("verdict:  {:?}", report.verdict);
    println!("reason:   {}", report.reason);
    if let Some(d) = report.signed_digest {
        println!("signed:   {d}");
    }
    if let Some(d) = report.recomputed_digest {
        println!("honest:   {d}");
    }

    match report.verdict {
        Verdict::Honest => return Ok(ExitCode::SUCCESS),
        Verdict::Inconclusive => return Ok(ExitCode::from(2)),
        Verdict::Retry => return Ok(ExitCode::from(4)),
        Verdict::Fraud => {}
    }

    println!("signers:  {}", report.signers.len());
    for signer in &report.signers {
        println!("  {signer}");
    }
    let calldata = report
        .slash_calldata
        .clone()
        .ok_or("a fraud report without slash calldata")?;

    let Some(slasher) = args.slasher else {
        println!("\nslash calldata (to GasKillerSlasher, from its authority):\n{calldata}");
        println!("\npass --slasher <address> to name the target, and --send to submit it");
        return Ok(ExitCode::from(1));
    };
    if !args.send {
        println!("\nto:   {slasher}\ndata: {calldata}");
        println!("\nsubmit from the slashing authority, or rerun with --send");
        return Ok(ExitCode::from(1));
    }

    let rpc = env::var("HTTP_RPC").map_err(|_| "--send needs HTTP_RPC")?;
    let key = env::var("SLASHER_PRIVATE_KEY").map_err(|_| "--send needs SLASHER_PRIVATE_KEY")?;
    let signer: PrivateKeySigner = key.trim().parse()?;
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(signer))
        .connect_http(rpc.parse()?);
    let receipt = provider
        .send_transaction(
            TransactionRequest::default()
                .to(slasher)
                .input(calldata.into()),
        )
        .await?
        .get_receipt()
        .await?;
    if !receipt.status() {
        return Err(format!("slash transaction {} reverted", receipt.transaction_hash).into());
    }
    println!("\n🔪 slashed in {}", receipt.transaction_hash);
    Ok(ExitCode::from(1))
}
