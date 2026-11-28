//! End-to-end integration test for the Stylus GKR DAG verifier.
//!
//! Loads the real 88-layer XGBoost proof fixture (the same one the Solidity
//! DAGBatchVerifierTest tests use) and runs the complete
//! verification pipeline in Rust: proof decoding, transcript setup, compute
//! layer verification, and input layer verification.

use gkr_verifier::test_utils::encode_circuit_desc_from_json;

/// Full E2E verification of the 88-layer XGBoost DAG proof.
///
/// This test exercises the complete Stylus GKR verifier pipeline using
/// the same fixture as the Solidity DAGBatchVerifierTest tests:
///   - 88 compute layers
///   - 2 input layers (1 committed, 1 public)
///   - 34 input groups with 34 eval proofs
///   - 7 public value claims
///
/// Run with: cargo test --release --no-default-features --target aarch64-apple-darwin -- test_e2e_dag_verify_xgboost
#[test]
fn test_e2e_dag_verify_xgboost() {
    let fixture_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contracts/test/fixtures/phase1a_dag_fixture.json"
    );
    let fixture_str =
        std::fs::read_to_string(fixture_path).expect("failed to read phase1a_dag_fixture.json");
    let fixture: serde_json::Value =
        serde_json::from_str(&fixture_str).expect("failed to parse fixture JSON");

    // 1. proof_data: hex decode (already has REM1 selector prefix)
    let proof_hex = fixture["proof_hex"].as_str().unwrap();
    let proof_data = hex::decode(&proof_hex[2..]).expect("invalid proof_hex");
    assert_eq!(
        &proof_data[0..4],
        b"REM1",
        "fixture must start with REM1 selector"
    );

    // 2. public_inputs: decode (unused by verifier but passed through)
    let pub_hex = fixture["public_inputs_hex"].as_str().unwrap();
    let public_inputs = hex::decode(&pub_hex[2..]).unwrap_or_default();

    // 3. gens_data: Pedersen generators
    let gens_hex = fixture["gens_hex"].as_str().unwrap();
    let gens_data = hex::decode(&gens_hex[2..]).expect("invalid gens_hex");

    // 4. circuit_desc_data: encode from JSON topology
    let circuit_desc_data = encode_circuit_desc_from_json(&fixture["dag_circuit_description"]);

    // Run verification
    let result = gkr_verifier::verify_dag_proof_inner(
        &proof_data,
        &public_inputs,
        &gens_data,
        &circuit_desc_data,
    );
    assert!(result, "DAG proof verification must succeed");
}

/// Verify the fixture data is well-formed before running verification.
#[test]
fn test_e2e_fixture_sanity_checks() {
    let fixture_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contracts/test/fixtures/phase1a_dag_fixture.json"
    );
    let fixture_str =
        std::fs::read_to_string(fixture_path).expect("failed to read phase1a_dag_fixture.json");
    let fixture: serde_json::Value =
        serde_json::from_str(&fixture_str).expect("failed to parse fixture JSON");

    // Check proof starts with REM1
    let proof_hex = fixture["proof_hex"].as_str().unwrap();
    let proof_data = hex::decode(&proof_hex[2..]).unwrap();
    assert_eq!(&proof_data[0..4], b"REM1");

    // Check circuit description
    let desc = &fixture["dag_circuit_description"];
    assert_eq!(desc["numComputeLayers"].as_u64().unwrap(), 88);
    assert_eq!(desc["numInputLayers"].as_u64().unwrap(), 2);

    // Check we have the expected number of layers
    let layer_types = desc["layerTypes"].as_array().unwrap();
    assert_eq!(layer_types.len(), 88);

    // Check inputIsCommitted: [true, false]
    let committed = desc["inputIsCommitted"].as_array().unwrap();
    assert_eq!(committed.len(), 2);
    assert!(committed[0].as_bool().unwrap());
    assert!(!committed[1].as_bool().unwrap());

    // Gens should decode properly
    let gens_hex = fixture["gens_hex"].as_str().unwrap();
    let gens_data = hex::decode(&gens_hex[2..]).unwrap();
    assert!(
        gens_data.len() > 64,
        "gens should contain at least one generator"
    );

    // Circuit desc should encode without errors
    let encoded = encode_circuit_desc_from_json(desc);
    assert!(!encoded.is_empty());
}

// ------------------------------------------------------------------
// Rejections of altered fixtures. Each one fails while decoding or before
// the first sumcheck, so none of them runs the EC work of a full verify.
// ------------------------------------------------------------------

struct Fixture {
    proof: Vec<u8>,
    public_inputs: Vec<u8>,
    gens: Vec<u8>,
    desc: serde_json::Value,
}

fn load_fixture() -> Fixture {
    let fixture_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contracts/test/fixtures/phase1a_dag_fixture.json"
    );
    let fixture: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture_path).expect("failed to read phase1a_dag_fixture.json"),
    )
    .expect("failed to parse fixture JSON");
    let hex_field = |key: &str| hex::decode(&fixture[key].as_str().unwrap()[2..]);
    Fixture {
        proof: hex_field("proof_hex").expect("invalid proof_hex"),
        public_inputs: hex_field("public_inputs_hex").unwrap_or_default(),
        gens: hex_field("gens_hex").expect("invalid gens_hex"),
        desc: fixture["dag_circuit_description"].clone(),
    }
}

fn verify(f: &Fixture, proof: &[u8], gens: &[u8], desc: &[u8]) -> bool {
    gkr_verifier::verify_dag_proof_inner(proof, &f.public_inputs, gens, desc)
}

/// Byte offset of the first entry of `key` in the encoded description.
fn desc_entry_offset(desc: &serde_json::Value, key: &str) -> usize {
    let order = [
        "layerTypes",
        "numSumcheckRounds",
        "atomOffsets",
        "atomTargetLayers",
        "atomCommitIdxs",
        "ptOffsets",
        "ptData",
        "inputIsCommitted",
    ];
    let mut off = 64; // numComputeLayers, numInputLayers
    for k in order {
        if k == key {
            return off + 32; // skip the length word
        }
        off += 32 * (1 + desc[k].as_array().unwrap().len());
    }
    panic!("unknown key {key}");
}

#[test]
#[should_panic(expected = "trailing bytes after encoded data")]
fn test_proof_with_trailing_bytes_is_rejected() {
    let f = load_fixture();
    let mut proof = f.proof.clone();
    proof.extend_from_slice(&[0xAB; 64]);
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "trailing bytes after encoded data")]
fn test_gens_with_trailing_bytes_are_rejected() {
    let f = load_fixture();
    let mut gens = f.gens.clone();
    gens.extend_from_slice(&[0xCD; 64]);
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &f.proof, &gens, &desc);
}

#[test]
#[should_panic(expected = "trailing bytes after encoded data")]
fn test_description_with_trailing_bytes_is_rejected() {
    let f = load_fixture();
    let mut desc = encode_circuit_desc_from_json(&f.desc);
    desc.extend_from_slice(&[0xEF; 64]);
    verify(&f, &f.proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "value does not fit in 64 bits")]
fn test_pt_data_entry_above_64_bits_is_rejected() {
    // ptData[0] + 2^64 used to be read as ptData[0].
    let f = load_fixture();
    let mut desc = encode_circuit_desc_from_json(&f.desc);
    desc[desc_entry_offset(&f.desc, "ptData") + 23] |= 1;
    verify(&f, &f.proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "value does not fit in 8 bits")]
fn test_layer_type_above_255_is_rejected() {
    // layerTypes[2] = 1 + 256 used to be read as 1.
    let f = load_fixture();
    let mut desc = encode_circuit_desc_from_json(&f.desc);
    desc[desc_entry_offset(&f.desc, "layerTypes") + 2 * 32 + 30] |= 1;
    verify(&f, &f.proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "bool value must be 0 or 1")]
fn test_input_is_committed_other_than_zero_or_one_is_rejected() {
    let f = load_fixture();
    let mut desc = encode_circuit_desc_from_json(&f.desc);
    desc[desc_entry_offset(&f.desc, "inputIsCommitted") + 31] = 2;
    verify(&f, &f.proof, &f.gens, &desc);
}

fn desc_with_rounds_changed(f: &Fixture, layer: usize, delta: i64) -> Vec<u8> {
    let mut d = f.desc.clone();
    let rounds = d["numSumcheckRounds"].as_array_mut().unwrap();
    let v = rounds[layer].as_i64().unwrap() + delta;
    rounds[layer] = serde_json::json!(v);
    encode_circuit_desc_from_json(&d)
}

#[test]
#[should_panic(expected = "sumcheck message count differs from numSumcheckRounds")]
fn test_round_count_above_proof_is_rejected() {
    let f = load_fixture();
    verify(&f, &f.proof, &f.gens, &desc_with_rounds_changed(&f, 5, 1));
}

#[test]
#[should_panic(expected = "sumcheck message count differs from numSumcheckRounds")]
fn test_output_layer_round_count_below_proof_is_rejected() {
    // Layer 0's count also sets how many output challenges are squeezed.
    let f = load_fixture();
    verify(&f, &f.proof, &f.gens, &desc_with_rounds_changed(&f, 0, -1));
}

#[test]
#[should_panic(expected = "sumcheck message count differs from numSumcheckRounds")]
fn test_hybrid_round_count_mismatch_is_rejected() {
    let f = load_fixture();
    let desc = desc_with_rounds_changed(&f, 87, 1);
    let _ = gkr_verifier::verify_dag_proof_hybrid_inner(&f.proof, &f.public_inputs, &f.gens, &desc);
}

/// Offsets in a REM1 proof (selector included) of the layer-proof count word,
/// of the start of each layer proof, and of the end of the last one. Walks the same layout as
/// ProofDecoder::decode_proof_common: circuit hash, public input sections,
/// output claim commitments, then the layer proofs.
fn layer_section(proof: &[u8]) -> (usize, Vec<usize>, usize) {
    let word = |o: usize| -> usize {
        let w = &proof[o..o + 32];
        assert!(w[..24].iter().all(|&b| b == 0), "count above 64 bits");
        u64::from_be_bytes(w[24..].try_into().unwrap()) as usize
    };
    let mut o = 4 + 32; // selector, circuit hash
    let sections = word(o);
    o += 32;
    for _ in 0..sections {
        o += 32 + 32 * word(o);
    }
    o += 32 + 64 * word(o); // output claim commitments
    let count_offset = o;
    let layers = word(o);
    o += 32;
    let mut starts = Vec::with_capacity(layers);
    for _ in 0..layers {
        starts.push(o);
        o += 64; // sum
        o += 32 + 64 * word(o); // messages
        o += 128; // PODP commitD, commitDDotA
        o += 32 + 32 * word(o) + 64; // PODP z vector, zDelta, zBeta
        o += 32 + 64 * word(o); // commitments
        o += 32 + (192 + 160) * word(o); // proofs of product
        let has_agg = word(o);
        o += 32;
        if has_agg == 1 {
            for size in [64, 128, 96] {
                o += 32 + size * word(o);
            }
        }
    }
    (count_offset, starts, o)
}

/// The fixture proof with a copy of its last layer proof appended as an
/// extra, unused layer proof, and the layer-proof count raised to match.
fn proof_with_extra_layer_proof(f: &Fixture) -> Vec<u8> {
    let (count_offset, starts, end) = layer_section(&f.proof);
    let layers = starts.len() as u64;
    assert_eq!(layers, f.desc["numComputeLayers"].as_u64().unwrap());
    let mut proof = f.proof.clone();
    proof[count_offset + 24..count_offset + 32].copy_from_slice(&(layers + 1).to_be_bytes());
    let last = f.proof[*starts.last().unwrap()..end].to_vec();
    proof.splice(end..end, last);
    proof
}

#[test]
#[should_panic(expected = "layer proof count differs from numComputeLayers")]
fn test_proof_with_extra_layer_proof_is_rejected() {
    // Only the first numComputeLayers layer proofs are read, so an extra one
    // used to be accepted as a second encoding of the same proof.
    let f = load_fixture();
    let proof = proof_with_extra_layer_proof(&f);
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "layer proof count differs from numComputeLayers")]
fn test_hybrid_proof_with_extra_layer_proof_is_rejected() {
    let f = load_fixture();
    let proof = proof_with_extra_layer_proof(&f);
    let desc = encode_circuit_desc_from_json(&f.desc);
    let _ = gkr_verifier::verify_dag_proof_hybrid_inner(&proof, &f.public_inputs, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "numSumcheckRounds length differs from numComputeLayers")]
fn test_extra_sumcheck_round_count_is_rejected() {
    // An unused round count after the last compute layer used to be ignored.
    let f = load_fixture();
    let mut d = f.desc.clone();
    let rounds = d["numSumcheckRounds"].as_array_mut().unwrap();
    let last = rounds.last().unwrap().clone();
    rounds.push(last);
    verify(&f, &f.proof, &f.gens, &encode_circuit_desc_from_json(&d));
}

// ------------------------------------------------------------------
// Rejections of one changed value in an otherwise well-formed proof. These
// get past decoding and the shape checks, so each runs the EC checks up to
// the one that rejects it.
// ------------------------------------------------------------------

/// Count stored in the 32-byte big-endian word at `o`.
fn word_at(proof: &[u8], o: usize) -> usize {
    let w = &proof[o..o + 32];
    assert!(w[..24].iter().all(|&b| b == 0), "count above 64 bits");
    u64::from_be_bytes(w[24..].try_into().unwrap()) as usize
}

/// Offsets of the PODP zDelta and of each proof of product in the layer
/// proof that starts at `start` (same layout as `layer_section`).
fn layer_value_offsets(proof: &[u8], start: usize) -> (usize, Vec<usize>) {
    let mut o = start + 64; // sum
    o += 32 + 64 * word_at(proof, o); // messages
    o += 128; // PODP commitD, commitDDotA
    o += 32 + 32 * word_at(proof, o); // PODP z vector
    let z_delta = o;
    o += 64; // zDelta, zBeta
    o += 32 + 64 * word_at(proof, o); // commitments
    let pops = word_at(proof, o);
    o += 32;
    (z_delta, (0..pops).map(|i| o + (192 + 160) * i).collect())
}

/// Offset of the first public value claim's value. The Fiat-Shamir claims
/// follow the layer proofs, then the public value claims.
fn first_public_claim_value(proof: &[u8]) -> usize {
    let (_, _, mut o) = layer_section(proof);
    let fs_claims = word_at(proof, o);
    o += 32;
    for _ in 0..fs_claims {
        o += 128; // value, blinding, commitment
        o += 32 + 32 * word_at(proof, o); // point
    }
    assert!(word_at(proof, o) > 0, "fixture has no public value claims");
    o + 32
}

/// Add the big-endian `addend` to the 32-byte word at `o`.
fn add_to_word(proof: &mut [u8], o: usize, addend: [u8; 32]) {
    let mut carry = 0u16;
    for i in (0..32).rev() {
        let s = proof[o + i] as u16 + addend[i] as u16 + carry;
        proof[o + i] = s as u8;
        carry = s >> 8;
    }
    assert_eq!(carry, 0, "word overflowed");
}

fn one() -> [u8; 32] {
    gkr_verifier::field::U256::ONE.to_be_bytes()
}

/// Index of the first layer proof that has a proof of product.
fn first_layer_with_pop(proof: &[u8]) -> usize {
    let (_, starts, _) = layer_section(proof);
    starts
        .iter()
        .position(|&s| !layer_value_offsets(proof, s).1.is_empty())
        .expect("fixture has no proof of product")
}

#[test]
#[should_panic(expected = "public input MLE mismatch")]
fn test_public_claim_value_plus_r_is_rejected() {
    // value + r has the same Pedersen commitment as value (r * g is the
    // identity), so the opening check passes and only the MLE check, which
    // compares the 256-bit value, rejects it.
    let f = load_fixture();
    let mut proof = f.proof.clone();
    let o = first_public_claim_value(&proof);
    let r = gkr_verifier::field::U256(gkr_verifier::field::FR_MOD).to_be_bytes();
    add_to_word(&mut proof, o, r);
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "sumcheck failed")]
fn test_changed_podp_z_delta_is_rejected() {
    // zDelta enters only the first PODP equation. It is also absorbed after
    // the PODP challenge, so if that equation were skipped the layer's
    // proof of product would fail instead ("PoP failed").
    let f = load_fixture();
    let (_, starts, _) = layer_section(&f.proof);
    let layer = first_layer_with_pop(&f.proof);
    let (z_delta, _) = layer_value_offsets(&f.proof, starts[layer]);
    let mut proof = f.proof.clone();
    add_to_word(&mut proof, z_delta, one());
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &proof, &f.gens, &desc);
}

#[test]
#[should_panic(expected = "PoP failed")]
fn test_changed_pop_response_is_rejected() {
    // z1 of the first proof of product. If the PoP result were ignored, the
    // next layer's sumcheck would fail instead.
    let f = load_fixture();
    let (_, starts, _) = layer_section(&f.proof);
    let layer = first_layer_with_pop(&f.proof);
    let (_, pops) = layer_value_offsets(&f.proof, starts[layer]);
    let mut proof = f.proof.clone();
    add_to_word(&mut proof, pops[0] + 192, one());
    let desc = encode_circuit_desc_from_json(&f.desc);
    verify(&f, &proof, &f.gens, &desc);
}

/// The flat circuit description this encoder writes for the fixture is the one
/// RemainderVerifier._encodeFlatCircuitDesc sends to Stylus: StylusAdapterTest's
/// test_verify_dag_proof_stylus_fixture_desc_matches_rust checks the same
/// length and keccak256 on the Solidity side.
#[test]
fn test_fixture_circuit_desc_encoding_known_answer() {
    use tiny_keccak::{Hasher, Keccak};
    let fixture = load_fixture();
    let desc = encode_circuit_desc_from_json(&fixture.desc);
    let mut hash = [0u8; 32];
    let mut k = Keccak::v256();
    k.update(&desc);
    k.finalize(&mut hash);
    assert_eq!(desc.len(), 52384);
    assert_eq!(
        hex::encode(hash),
        "f1e1926c67f38695d23c56354be2d39165347455061f1bcf98f39f575094e21d"
    );
}
