//! Pins the aggregate-Schnorr parity fixture against drift (#351).
//!
//! The Solidity SDK verifies a copy of `tests/fixtures/schnorr-parity.json` on-chain. Its vectors
//! are internally consistent, so they keep verifying there even after the Rust signing convention
//! changes; nothing downstream can notice. This test regenerates them and fails if they no longer
//! match the committed file, so drift fails here, in the repo that owns the convention.

#[path = "../examples/schnorr_parity_fixture.rs"]
mod generator;

use generator::{CONVENTION_VERSION, FIXTURE_PATH, Fixture, GENERATOR, vectors};

fn committed() -> Fixture {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_PATH);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parsing {}: {e}", path.display()))
}

const REGENERATE: &str = "If the change is intended, bump CONVENTION_VERSION in \
     common/examples/schnorr_parity_fixture.rs, run `cargo run -p gas-killer-common --example \
     schnorr_parity_fixture -- --write`, and copy the file to the Solidity SDK's \
     test/fixtures/schnorr-parity.json";

#[test]
fn the_committed_vectors_match_the_signing_convention() {
    let fixture = committed();
    assert_eq!(
        fixture.vectors,
        vectors(),
        "the signing convention no longer produces the committed parity vectors. {REGENERATE}."
    );
}

#[test]
fn the_committed_metadata_matches_the_generator() {
    let fixture = committed();
    assert_eq!(fixture.generator, GENERATOR);
    assert_eq!(
        fixture.convention_version, CONVENTION_VERSION,
        "the committed fixture is from another convention version. {REGENERATE}."
    );
}
