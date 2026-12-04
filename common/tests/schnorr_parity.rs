//! Pins the aggregate-Schnorr parity fixture against drift (#351).
//!
//! The Solidity SDK verifies a copy of `tests/fixtures/schnorr-parity.json` on-chain. Its vectors
//! are internally consistent, so they keep verifying there even after the Rust signing convention
//! changes; nothing downstream can notice. These tests regenerate them and fail if they no longer
//! match the committed file, or if they changed without a new convention version, so drift fails
//! here, in the repo that owns the convention.

#[path = "../examples/schnorr_parity_fixture.rs"]
mod generator;

use generator::{CONVENTION_VERSION, CONVENTIONS, FIXTURE_PATH, GENERATOR, digest, vectors};
use serde_json::Value;

/// The committed file as raw JSON, so every key and every byte of every value is compared: an
/// extra hand-added key, or a value differing only in case, fails rather than being skipped.
fn committed() -> serde_json::Map<String, Value> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_PATH);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => map,
        Ok(other) => panic!("{} is not a JSON object: {other}", path.display()),
        Err(e) => panic!("parsing {}: {e}", path.display()),
    }
}

const REGENERATE: &str = "If the change is intended, append a new version with the new digest to \
     CONVENTIONS in common/examples/schnorr_parity_fixture.rs, run `cargo run -p \
     gas-killer-common --example schnorr_parity_fixture -- --write`, and copy the file to the \
     Solidity SDK's test/fixtures/schnorr-parity.json";

#[test]
fn the_current_version_pins_the_vectors_it_produces() {
    let versions: Vec<u32> = CONVENTIONS.iter().map(|(v, _)| *v).collect();
    assert!(
        versions.windows(2).all(|w| w[0] < w[1]),
        "CONVENTIONS versions must strictly increase: {versions:?}"
    );
    let (_, pinned) = CONVENTIONS[CONVENTIONS.len() - 1];
    let actual = digest(&vectors()).to_string();
    assert_eq!(
        actual, pinned,
        "the signing convention no longer produces the vectors pinned for version \
         {CONVENTION_VERSION}. Don't edit that entry: {REGENERATE}."
    );
}

#[test]
fn the_committed_fixture_matches_the_generator() {
    let mut fixture = committed();
    assert_eq!(fixture.remove("generator"), Some(Value::from(GENERATOR)));
    assert_eq!(
        fixture.remove("conventionVersion"),
        Some(Value::from(CONVENTION_VERSION)),
        "the committed fixture is from another convention version. {REGENERATE}."
    );
    let Value::Object(expected) = serde_json::to_value(vectors()).expect("serializes") else {
        panic!("the vectors serialize to a JSON object");
    };
    assert_eq!(
        fixture, expected,
        "the committed fixture's vectors don't match the generator's. {REGENERATE}."
    );
}
