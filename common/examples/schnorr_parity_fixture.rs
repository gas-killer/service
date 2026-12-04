//! Generates the deterministic aggregate-Schnorr parity fixture,
//! `common/tests/fixtures/schnorr-parity.json`. The Solidity SDK's registry test loads a copy of
//! it, so the *same* aggregate signatures this Rust protocol assembles are verified through the
//! real on-chain path: a byte-for-byte Rust⇄Solidity guarantee.
//!
//! ```bash
//! # print the fixture
//! cargo run -p gas-killer-common --example schnorr_parity_fixture
//! # rewrite the committed file
//! cargo run -p gas-killer-common --example schnorr_parity_fixture -- --write
//! ```
//!
//! `common/tests/schnorr_parity.rs` regenerates the vectors on every `cargo test` and fails if
//! they no longer match the committed file, or no longer match the digest [`CONVENTIONS`] pins
//! for the current version, so a change to the signing convention can't leave the fixture stale
//! or keep its old version number. When the change is intended: append a new version to
//! [`CONVENTIONS`] with the new digest, rewrite the file with `--write`, and copy it to the SDK,
//! whose test checks the version it was written against.

use alloy_primitives::{Address, B256, hex, keccak256};
use gas_killer_common::schnorr::musig::{Coordinator, Participant};
use gas_killer_common::schnorr::{Entropy, PrivateKey, PublicKey};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use serde::{Deserialize, Serialize};

/// Every signing-convention version, with the digest of the vectors it produces (see
/// [`digest`]). Append-only: a change to the vectors adds a new version rather than editing an
/// entry, so every consumer has to opt in to the new vectors explicitly.
pub const CONVENTIONS: &[(u32, &str)] = &[(
    1,
    "0x609ee2d92f07207d68ee4df3471c62d868880070875ab221c6835fe0605b6a70",
)];

/// The version of the signing convention the vectors encode: the newest entry in [`CONVENTIONS`].
pub const CONVENTION_VERSION: u32 = CONVENTIONS[CONVENTIONS.len() - 1].0;

/// Names what produced the file, by role rather than by path.
pub const GENERATOR: &str = "gas-killer-common aggregate-Schnorr parity generator";

/// The committed fixture, relative to the `gas-killer-common` crate root.
pub const FIXTURE_PATH: &str = "tests/fixtures/schnorr-parity.json";

/// The fixture file. Field names are what the Solidity test reads with `stdJson`. 256-bit values
/// are 0x-prefixed, 64-digit hex strings.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Fixture {
    pub generator: String,
    pub convention_version: u32,
    #[serde(flatten)]
    pub vectors: Vectors,
}

/// Everything the generator derives, and the drift test compares.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Vectors {
    /// Each operator's public key (x, y), and the proof of possession it registers with.
    pub op_x: Vec<String>,
    pub op_y: Vec<String>,
    pub pop_s: Vec<String>,
    pub pop_r: Vec<Address>,
    /// `X_all = Σ X_i`, the aggregate the registry checkpoints.
    pub xall_x: String,
    pub xall_y: String,
    pub message: String,
    /// Full participation: every operator signs.
    pub full_signers: Vec<usize>,
    pub full_s: String,
    pub full_r: Address,
    /// A subset: operator 1 is offline and becomes a non-signer.
    pub sub_signers: Vec<usize>,
    pub sub_s: String,
    pub sub_r: Address,
}

fn seeded(seed: u64) -> impl Entropy {
    let mut rng = StdRng::seed_from_u64(seed);
    move |b: &mut [u8]| rng.fill_bytes(b)
}

fn h32(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

/// Runs a full MuSig round over `idxs` and returns the assembled signature as (s, R address).
fn sign(
    participants: &[Participant],
    idxs: &[usize],
    msg: &[u8; 32],
    seed: u64,
) -> (String, Address) {
    let mut fill = seeded(seed);
    let mut secnonces = Vec::new();
    let mut contributions = Vec::new();
    for &i in idxs {
        let (sec, pubn) = participants[i].new_nonce(&mut fill);
        contributions.push((participants[i].public_key(), pubn));
        secnonces.push((i, sec));
    }
    let ctx = Coordinator::build_context(&contributions, msg).expect("context");
    let partials: Vec<_> = secnonces
        .into_iter()
        .map(|(i, sec)| participants[i].sign(sec, &ctx).expect("signs"))
        .collect();
    let sig = Coordinator::assemble(&ctx, partials).expect("assembled");
    assert!(
        gas_killer_common::schnorr::verify_aggregate(&ctx.x_agg, msg, &sig),
        "fixture must self-verify via the ecrecover identity"
    );
    (h32(&sig.s.to_bytes()), sig.r_addr)
}

/// Derives the vectors. Deterministic: every key, nonce and PoP comes from a fixed seed.
pub fn vectors() -> Vectors {
    let keys: Vec<PrivateKey> = (0..3).map(|i| PrivateKey::from_seed(1000 + i)).collect();
    let participants: Vec<Participant> = keys.iter().cloned().map(Participant::new).collect();
    let pubs: Vec<PublicKey> = participants.iter().map(|p| p.public_key()).collect();
    let message = keccak256(b"gas-killer schnorr parity fixture v1").0;

    let (mut op_x, mut op_y, mut pop_s, mut pop_r) = (vec![], vec![], vec![], vec![]);
    for (i, (pk, sk)) in pubs.iter().zip(&keys).enumerate() {
        let pop = sk.prove_possession(&mut seeded(9000 + i as u64));
        assert!(pk.verify_possession(&pop));
        op_x.push(h32(&pk.x_bytes()));
        op_y.push(h32(&pk.y_bytes()));
        pop_s.push(h32(&pop.0.s.to_bytes()));
        pop_r.push(pop.0.r_addr);
    }
    let all = PublicKey::aggregate(&pubs).expect("aggregate");

    let full_signers = vec![0, 1, 2];
    let (full_s, full_r) = sign(&participants, &full_signers, &message, 1);
    let sub_signers = vec![0, 2];
    let (sub_s, sub_r) = sign(&participants, &sub_signers, &message, 2);

    Vectors {
        op_x,
        op_y,
        pop_s,
        pop_r,
        xall_x: h32(&all.x_bytes()),
        xall_y: h32(&all.y_bytes()),
        message: h32(&message),
        full_signers,
        full_s,
        full_r,
        sub_signers,
        sub_s,
        sub_r,
    }
}

/// keccak256 of the vectors' compact JSON: what [`CONVENTIONS`] pins for each version.
pub fn digest(vectors: &Vectors) -> B256 {
    keccak256(serde_json::to_vec(vectors).expect("serializes"))
}

#[allow(dead_code)] // The drift test includes this file as a module and never calls `main`.
fn main() {
    let fixture = Fixture {
        generator: GENERATOR.to_string(),
        convention_version: CONVENTION_VERSION,
        vectors: vectors(),
    };
    let json = serde_json::to_string_pretty(&fixture).expect("serializes") + "\n";
    if std::env::args().any(|a| a == "--write") {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_PATH);
        std::fs::create_dir_all(path.parent().expect("has a parent")).expect("creates the dir");
        std::fs::write(&path, json).expect("writes the fixture");
        eprintln!("wrote {}", path.display());
    } else {
        print!("{json}");
    }
}
