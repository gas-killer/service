//! Embeds the gas-analyzer revision this build links as `GAS_ANALYZER_REV`.
//!
//! The analyzer derives every signed program, so a round's re-execution is only meaningful under
//! the same revision (see `TraceContext::analyzer_rev`). The revision is read from the
//! workspace's `Cargo.lock`, which both Docker builds copy in: the `#<commit>` of the
//! `gas-analyzer-evmsketch` git source, or the whole source string for any other kind. Without a
//! lockfile entry it is `unknown`, which a slashing check never treats as a match.

use std::path::Path;

fn main() {
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let rev = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|lock| analyzer_source(&lock))
        .map(|source| match source.rsplit_once('#') {
            Some((_, commit)) => commit.to_owned(),
            None => source,
        })
        .unwrap_or_else(|| {
            println!("cargo:warning=no gas-analyzer-evmsketch entry in Cargo.lock; GAS_ANALYZER_REV=unknown");
            "unknown".to_owned()
        });
    println!("cargo:rustc-env=GAS_ANALYZER_REV={rev}");
}

/// The `source` of the `gas-analyzer-evmsketch` package in `lock`.
fn analyzer_source(lock: &str) -> Option<String> {
    lock.split("[[package]]")
        .find(|package| package.contains("name = \"gas-analyzer-evmsketch\""))?
        .lines()
        .find_map(|line| line.trim().strip_prefix("source = \""))
        .map(|source| source.trim_end_matches('"').to_owned())
}
