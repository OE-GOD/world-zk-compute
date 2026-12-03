//! Property tests: general statements about the verifier, each checked over
//! many generated inputs. Every case is rejected (or computed) before the
//! expensive layer checks, so the file runs in a few seconds.

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Once, OnceLock};

use proptest::prelude::*;
use zkml_verifier::bundle::MAX_DECOMPRESSED_BUNDLE_BYTES;
use zkml_verifier::decode::ProofDecoder;
use zkml_verifier::ec::{ec_add, ec_mul, G1Point};
use zkml_verifier::field::{Fq, Fr, U256};
use zkml_verifier::gkr::{resolve_point, DAGCircuitDescription};
use zkml_verifier::hyrax::evaluate_mle_from_data;
use zkml_verifier::test_utils::encode_circuit_desc_from_json;
use zkml_verifier::{verify, verify_hybrid, verify_raw, ProofBundle, VerifyError};

struct Fixture {
    proof: Vec<u8>,
    gens: Vec<u8>,
    desc: serde_json::Value,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let path = format!(
            "{}/../../contracts/test/fixtures/phase1a_dag_fixture.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let hex_field = |key: &str| hex::decode(&json[key].as_str().unwrap()[2..]).unwrap();
        Fixture {
            proof: hex_field("proof_hex"),
            gens: hex_field("gens_hex"),
            desc: json["dag_circuit_description"].clone(),
        }
    })
}

fn bundle(proof: &[u8], gens: &[u8], desc: serde_json::Value) -> ProofBundle {
    ProofBundle {
        proof_hex: format!("0x{}", hex::encode(proof)),
        public_inputs_hex: String::new(),
        gens_hex: format!("0x{}", hex::encode(gens)),
        dag_circuit_description: desc,
        model_hash: None,
        timestamp: None,
        prover_version: None,
        circuit_hash: None,
    }
}

thread_local! {
    /// Set while this thread runs a closure whose panic is expected.
    static EXPECTING_PANIC: Cell<bool> = const { Cell::new(false) };
}

/// The panic message of `f`, or None when it returns.
///
/// The panic hook is replaced once, for the whole test binary, by one that stays
/// silent only on a thread inside this function and passes every other panic to
/// the previous hook, so tests running in parallel keep their panic output.
fn panic_message<R>(f: impl FnOnce() -> R) -> Option<String> {
    static QUIET_HOOK: Once = Once::new();
    QUIET_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !EXPECTING_PANIC.with(Cell::get) {
                previous(info);
            }
        }));
    });
    EXPECTING_PANIC.with(|e| e.set(true));
    let result = catch_unwind(AssertUnwindSafe(f));
    EXPECTING_PANIC.with(|e| e.set(false));
    match result {
        Ok(_) => None,
        Err(payload) => Some(
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        ),
    }
}

fn u256(limbs: [u64; 4]) -> U256 {
    U256(limbs)
}

/// The value modulo `m` by repeated subtraction (a 256-bit word holds at
/// most six multiples of a BN254 modulus).
fn reduce_by_subtraction(mut v: U256, m: &U256) -> U256 {
    while v.gte(m) {
        v = v.sub_no_mod(m);
    }
    v
}

fn generator() -> G1Point {
    G1Point {
        x: U256::from_u64(1),
        y: U256::from_u64(2),
    }
}

fn on_curve(x: &U256, y: &U256) -> bool {
    let (x, y) = (Fq(*x), Fq(*y));
    y.square() == x.square().mul(&x).add(&Fq::from_u64(3))
}

/// A word in [q, 2^256).
fn not_below_q() -> impl Strategy<Value = U256> {
    any::<[u64; 4]>().prop_map(|l| {
        let v = u256(l);
        if v.gte(&Fq::MODULUS) {
            v
        } else {
            // v < q < 2^256 - q, so v + q does not overflow and is >= q.
            let mut out = [0u64; 4];
            let mut carry = 0u128;
            for (i, o) in out.iter_mut().enumerate() {
                let s = v.0[i] as u128 + Fq::MODULUS.0[i] as u128 + carry;
                *o = s as u64;
                carry = s >> 64;
            }
            U256(out)
        }
    })
}

/// Byte offset, in the encoded description, of the length word of array
/// `index` (0 = layerTypes ... 10 = oracleExprCoeffs).
fn desc_array_len_offset(desc: &[u8], index: usize) -> usize {
    let mut off = 64; // numComputeLayers, numInputLayers
    for _ in 0..index {
        let len = u64::from_be_bytes(desc[off + 24..off + 32].try_into().unwrap()) as usize;
        off += 32 * (1 + len);
    }
    off
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Reading a 32-byte word as a field element gives the word modulo the
    /// field, below the modulus, however many multiples of it the word holds.
    #[test]
    fn field_from_be_bytes_reduces_fully(limbs in any::<[u64; 4]>()) {
        let w = u256(limbs);
        let bytes = w.to_be_bytes();
        let fq = Fq::from_be_bytes(&bytes).0;
        prop_assert!(!fq.gte(&Fq::MODULUS));
        prop_assert_eq!(fq, reduce_by_subtraction(w, &Fq::MODULUS));
        let fr = Fr::from_be_bytes(&bytes).0;
        prop_assert!(!fr.gte(&Fr::MODULUS));
        prop_assert_eq!(fr, reduce_by_subtraction(w, &Fr::MODULUS));
    }

    /// ec_add and ec_mul refuse a point off y^2 = x^3 + 3, as the precompiles
    /// do, also when the other operand is infinity or the scalar is zero.
    #[test]
    fn ec_ops_refuse_points_off_the_curve(
        x in any::<[u64; 4]>(),
        y in any::<[u64; 4]>(),
        s in any::<u64>(),
    ) {
        let x = reduce_by_subtraction(u256(x), &Fq::MODULUS);
        let y = reduce_by_subtraction(u256(y), &Fq::MODULUS);
        let infinity = x.is_zero() && y.is_zero();
        prop_assume!(!infinity && !on_curve(&x, &y));
        let p = G1Point { x, y };
        for (name, msg) in [
            ("add", panic_message(|| ec_add(&p, &generator()))),
            ("add to infinity", panic_message(|| ec_add(&G1Point::INFINITY, &p))),
            ("mul", panic_message(|| ec_mul(&p, &U256::from_u64(s)))),
            ("mul by zero", panic_message(|| ec_mul(&p, &U256::ZERO))),
        ] {
            prop_assert_eq!(msg.unwrap_or_default(), "ec: point not on the curve", "{}", name);
        }
    }

    /// Points on the curve are accepted, and infinity is the identity.
    #[test]
    fn ec_ops_accept_points_on_the_curve(k in 1u64..u64::MAX) {
        let p = ec_mul(&generator(), &U256::from_u64(k));
        prop_assert!(on_curve(&p.x, &p.y));
        prop_assert_eq!(ec_add(&p, &G1Point::INFINITY), p);
        prop_assert_eq!(ec_add(&G1Point::INFINITY, &p), p);
        prop_assert_eq!(ec_mul(&p, &U256::ZERO), G1Point::INFINITY);
    }

    /// A coordinate of q or more is refused by ec_add and ec_mul, in either
    /// position.
    #[test]
    fn ec_ops_refuse_coordinates_not_below_q(c in not_below_q(), use_y in any::<bool>()) {
        let p = if use_y {
            G1Point { x: U256::from_u64(1), y: c }
        } else {
            G1Point { x: c, y: U256::from_u64(2) }
        };
        let expected = "ec: point coordinate not below the field modulus";
        prop_assert_eq!(panic_message(|| ec_add(&generator(), &p)).unwrap_or_default(), expected);
        prop_assert_eq!(panic_message(|| ec_mul(&p, &U256::ONE)).unwrap_or_default(), expected);
    }

    /// The decoder takes a point coordinate only when it is below q.
    #[test]
    fn decoder_accepts_only_coordinates_below_q(c in any::<[u64; 4]>()) {
        let c = u256(c);
        let mut gens = Vec::new();
        gens.extend_from_slice(&U256::from_u64(1).to_be_bytes());
        for v in [U256::from_u64(1), U256::from_u64(2), U256::from_u64(1), c,
                  U256::from_u64(1), U256::from_u64(2)] {
            gens.extend_from_slice(&v.to_be_bytes());
        }
        let result = ProofDecoder::try_decode_pedersen_gens(&gens);
        if c.gte(&Fq::MODULUS) {
            let err = result.err();
            prop_assert!(
                matches!(&err, Some(VerifyError::DecodeError(m)) if m.contains("not below the field modulus")),
                "{:?}", err
            );
        } else {
            prop_assert_eq!(result.unwrap().scalar_gen.y, c);
        }
    }

    /// A point template is read only when it lies inside ptData; a template
    /// that does not is refused with one message, before anything is sized
    /// from it.
    #[test]
    fn point_template_is_read_only_inside_the_data(
        start in 0usize..40,
        end in 0usize..40,
        data_len in 0usize..30,
    ) {
        let desc = DAGCircuitDescription {
            num_compute_layers: 0,
            num_input_layers: 0,
            layer_types: Vec::new(),
            num_sumcheck_rounds: Vec::new(),
            atom_offsets: Vec::new(),
            atom_target_layers: Vec::new(),
            atom_commit_idxs: Vec::new(),
            pt_offsets: vec![start, end],
            pt_data: vec![0; data_len],
            input_is_committed: Vec::new(),
            oracle_product_offsets: Vec::new(),
            oracle_result_idxs: Vec::new(),
            oracle_expr_coeffs: Vec::new(),
        };
        let bindings = [U256::from_u64(7)];
        let mut point = None;
        let msg = panic_message(|| point = Some(resolve_point(0, &bindings, &desc)));
        if start == end {
            prop_assert!(point.unwrap().is_empty());
        } else if start < end && end <= data_len {
            prop_assert_eq!(point.unwrap().len(), end - start);
        } else {
            prop_assert_eq!(msg.unwrap_or_default(), "point template out of range");
        }
    }

    /// A point of word size or longer is refused by its own check, before
    /// the shifts that size the data index.
    #[test]
    fn mle_point_of_word_size_or_more_is_refused(extra in 0usize..200) {
        let point = vec![U256::ZERO; usize::BITS as usize + extra];
        let data = [U256::from_u64(5)];
        prop_assert_eq!(
            panic_message(|| evaluate_mle_from_data(&data, &point)).unwrap_or_default(),
            "public input point too long"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 32, ..ProptestConfig::default() })]

    /// The description fixes how many compute layers the proof has: any
    /// other count is refused before a layer is checked.
    #[test]
    fn compute_layer_count_other_than_the_proof_is_refused(n in 0u64..1000) {
        let f = fixture();
        prop_assume!(n != 88);
        let mut desc = f.desc.clone();
        desc["numComputeLayers"] = serde_json::json!(n);
        let b = bundle(&f.proof, &f.gens, desc);
        let err = verify(&b).err();
        prop_assert!(
            matches!(&err, Some(VerifyError::VerificationFailed(m))
                if m.contains(&format!("declares {n} compute layers but the proof has 88"))),
            "{:?}", err
        );
    }

    /// The description fixes how many sumcheck rounds each layer has: a
    /// layer whose proof carries another number of messages is refused,
    /// on the full and on the hybrid path.
    #[test]
    fn round_count_other_than_the_proof_is_refused(layer in 0usize..88, delta in -40i64..40) {
        prop_assume!(delta != 0);
        let f = fixture();
        let mut desc = f.desc.clone();
        let declared = desc["numSumcheckRounds"][layer].as_i64().unwrap();
        let changed = declared + delta;
        prop_assume!(changed >= 0);
        desc["numSumcheckRounds"][layer] = serde_json::json!(changed);
        let b = bundle(&f.proof, &f.gens, desc);
        let expected = format!("layer {layer}: circuit description declares {changed} sumcheck rounds");
        for (name, err) in [
            ("verify", verify(&b).err()),
            ("verify_hybrid", verify_hybrid(&b).err()),
        ] {
            prop_assert!(
                matches!(&err, Some(VerifyError::VerificationFailed(m)) if m.contains(&expected)),
                "{}: {:?}", name, err
            );
        }
    }

    /// An array length in the description that the remaining bytes cannot
    /// hold is refused when it is read, before it sizes an allocation.
    #[test]
    fn description_array_length_past_the_data_is_refused(
        index in 0usize..11,
        excess in 1usize..(1 << 20),
    ) {
        let f = fixture();
        let mut desc = encode_circuit_desc_from_json(&f.desc);
        let off = desc_array_len_offset(&desc, index);
        let len = (desc.len() - off - 32) / 32 + excess;
        desc[off..off + 32].copy_from_slice(&U256::from_u64(len as u64).to_be_bytes());
        let err = verify_raw(&f.proof, &f.gens, &desc).err();
        prop_assert!(
            matches!(&err, Some(VerifyError::DecodeError(m))
                if m.starts_with(&format!("array length {len} exceeds remaining input"))),
            "{:?}", err
        );
    }

    /// A proof cut anywhere is a decode error on the hybrid path, as on the
    /// full path: both decode with the same checked decoders.
    #[test]
    fn truncated_proof_is_the_same_decode_error_on_both_paths(cut_frac in 0.0f64..1.0) {
        let f = fixture();
        let cut = 36 + ((f.proof.len() - 36) as f64 * cut_frac) as usize;
        let b = bundle(&f.proof[..cut], &f.gens, f.desc.clone());
        let full = verify(&b).err();
        let hybrid = verify_hybrid(&b).err();
        prop_assert!(matches!(&full, Some(VerifyError::DecodeError(_))), "verify: {:?}", full);
        prop_assert_eq!(
            hybrid.map(|e| e.to_string()),
            full.map(|e| e.to_string())
        );
    }
}

/// A small bundle's JSON followed by spaces, `size` bytes long once
/// decompressed. The spaces are streamed into the encoder in 1 MiB pieces.
fn gzip_bundle_padded_to(size: usize) -> Vec<u8> {
    use std::io::Write;
    let b = bundle(&[0xAA; 40], &[], serde_json::json!({}));
    let json = serde_json::to_vec(&b).unwrap();
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&json).unwrap();
    let spaces = vec![b' '; 1 << 20];
    let mut left = size - json.len();
    while left > 0 {
        let n = left.min(spaces.len());
        enc.write_all(&spaces[..n]).unwrap();
        left -= n;
    }
    enc.finish().unwrap()
}

/// Whether `ProofBundle::from_bytes` handles a gzip bundle of `size`
/// decompressed bytes by the limit: parsed when `size` is at most the limit,
/// refused with the limit error when it is more.
fn check_gzip_bundle_of_size(size: usize) -> Result<(), TestCaseError> {
    let result = ProofBundle::from_bytes(&gzip_bundle_padded_to(size));
    if size <= MAX_DECOMPRESSED_BUNDLE_BYTES {
        prop_assert!(result.is_ok(), "size {}: {:?}", size, result.err());
    } else {
        prop_assert_eq!(
            result.err().map(|e| e.to_string()).unwrap_or_default(),
            "bundle parse error: gzip decompress: decompressed bundle exceeds 67108864 bytes",
            "size {}",
            size
        );
    }
    Ok(())
}

/// The limit itself: a gzip bundle of exactly limit - 1 and limit decompressed
/// bytes parses, and one of limit + 1 is refused.
#[test]
fn gzip_bundle_is_parsed_up_to_exactly_the_limit() {
    for size in [
        MAX_DECOMPRESSED_BUNDLE_BYTES - 1,
        MAX_DECOMPRESSED_BUNDLE_BYTES,
        MAX_DECOMPRESSED_BUNDLE_BYTES + 1,
    ] {
        check_gzip_bundle_of_size(size).unwrap();
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3, max_shrink_iters: 4, ..ProptestConfig::default() })]

    /// Sizes far from the limit: a gzip bundle of up to 1 MiB parses, and one
    /// 1 to 4 MiB over the limit is refused.
    #[test]
    fn gzip_bundle_far_from_the_limit_is_parsed_or_refused(
        size in prop_oneof![
            1usize << 10..1 << 20,
            MAX_DECOMPRESSED_BUNDLE_BYTES + (1 << 20)..MAX_DECOMPRESSED_BUNDLE_BYTES + (4 << 20),
        ],
    ) {
        check_gzip_bundle_of_size(size)?;
    }
}
