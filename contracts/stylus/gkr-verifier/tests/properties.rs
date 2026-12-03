//! Property tests on the committed 88-layer fixture: each changes the
//! proof, the generators or the circuit description in a generated way and
//! checks that the verifier refuses the result with the expected check.
//! Every refusal happens while decoding or before the first layer is
//! checked, so the cases are fast.

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Once, OnceLock};

use gkr_verifier::test_utils::encode_circuit_desc_from_json;
use proptest::prelude::*;

struct Fixture {
    proof: Vec<u8>,
    public_inputs: Vec<u8>,
    gens: Vec<u8>,
    desc_json: serde_json::Value,
    desc: Vec<u8>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contracts/test/fixtures/phase1a_dag_fixture.json"
        );
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let hex_field = |key: &str| hex::decode(&json[key].as_str().unwrap()[2..]);
        let desc_json = json["dag_circuit_description"].clone();
        Fixture {
            proof: hex_field("proof_hex").unwrap(),
            public_inputs: hex_field("public_inputs_hex").unwrap_or_default(),
            gens: hex_field("gens_hex").unwrap(),
            desc: encode_circuit_desc_from_json(&desc_json),
            desc_json,
        }
    })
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

/// The panic message of a full verification of the given parts.
fn full(proof: &[u8], gens: &[u8], desc: &[u8]) -> Option<String> {
    let f = fixture();
    panic_message(|| gkr_verifier::verify_dag_proof_inner(proof, &f.public_inputs, gens, desc))
}

fn hybrid(proof: &[u8], gens: &[u8], desc: &[u8]) -> Option<String> {
    let f = fixture();
    panic_message(|| {
        gkr_verifier::verify_dag_proof_hybrid_inner(proof, &f.public_inputs, gens, desc)
    })
}

/// Byte offset of entry `i` of array `key` in the encoded description.
fn desc_entry_offset(key: &str, i: usize) -> usize {
    let desc = &fixture().desc_json;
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
            return off + 32 + 32 * i;
        }
        off += 32 * (1 + desc[k].as_array().unwrap().len());
    }
    panic!("unknown key {key}");
}

fn desc_len(key: &str) -> usize {
    fixture().desc_json[key].as_array().unwrap().len()
}

/// Write `v` (as limbs, least significant first) into the word at `off`.
fn set_word(buf: &mut [u8], off: usize, limbs: [u64; 4]) {
    for (i, limb) in limbs.iter().enumerate() {
        let start = off + 24 - 8 * i;
        buf[start..start + 8].copy_from_slice(&limb.to_be_bytes());
    }
}

fn word_low(buf: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(buf[off + 24..off + 32].try_into().unwrap())
}

const TRAILING: &str = "trailing bytes after encoded data";

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 32, ..ProptestConfig::default() })]

    /// Bytes appended to the proof, the generators or the description give
    /// no second accepted encoding: every byte must be read.
    #[test]
    fn appended_bytes_are_refused(
        which in 0usize..3,
        extra in proptest::collection::vec(any::<u8>(), 1..129),
    ) {
        let f = fixture();
        let (mut proof, mut gens, mut desc) = (f.proof.clone(), f.gens.clone(), f.desc.clone());
        match which {
            0 => proof.extend_from_slice(&extra),
            1 => gens.extend_from_slice(&extra),
            _ => desc.extend_from_slice(&extra),
        }
        prop_assert_eq!(full(&proof, &gens, &desc).unwrap_or_default(), TRAILING);
    }

    /// A ptData entry is read whole: one with any bit above the low 64 set
    /// is refused, not read as its low 64 bits.
    #[test]
    fn pt_data_entry_above_64_bits_is_refused(
        i in 0usize..10_000,
        high in any::<[u64; 3]>(),
    ) {
        prop_assume!(high != [0, 0, 0]);
        let i = i % desc_len("ptData");
        let mut desc = fixture().desc.clone();
        let off = desc_entry_offset("ptData", i);
        let low = word_low(&desc, off);
        set_word(&mut desc, off, [low, high[0], high[1], high[2]]);
        prop_assert_eq!(
            full(&fixture().proof, &fixture().gens, &desc).unwrap_or_default(),
            "value does not fit in 64 bits"
        );
    }

    /// A layerTypes entry keeps all its bits: the entry plus any multiple of
    /// 256 that fits in 64 bits is refused, not read as its low byte.
    #[test]
    fn layer_type_above_255_is_refused(i in 0usize..88, k in 1u64..(1 << 55)) {
        let mut desc = fixture().desc.clone();
        let off = desc_entry_offset("layerTypes", i);
        let v = word_low(&desc, off) + 256 * k;
        set_word(&mut desc, off, [v, 0, 0, 0]);
        prop_assert_eq!(
            full(&fixture().proof, &fixture().gens, &desc).unwrap_or_default(),
            "value does not fit in 8 bits"
        );
    }

    /// inputIsCommitted entries are 0 or 1; anything else is refused, not
    /// read as true.
    #[test]
    fn input_is_committed_other_than_zero_or_one_is_refused(
        i in 0usize..100,
        v in 2u64..u64::MAX,
    ) {
        let i = i % desc_len("inputIsCommitted");
        let mut desc = fixture().desc.clone();
        set_word(&mut desc, desc_entry_offset("inputIsCommitted", i), [v, 0, 0, 0]);
        prop_assert_eq!(
            full(&fixture().proof, &fixture().gens, &desc).unwrap_or_default(),
            "bool value must be 0 or 1"
        );
    }

    /// The description fixes each layer's round count: a layer whose proof
    /// carries another number of messages is refused on both paths.
    #[test]
    fn round_count_other_than_the_proof_is_refused(
        layer in 0usize..88,
        delta in -40i64..40,
        on_hybrid in any::<bool>(),
    ) {
        prop_assume!(delta != 0);
        let f = fixture();
        let mut d = f.desc_json.clone();
        let changed = d["numSumcheckRounds"][layer].as_i64().unwrap() + delta;
        prop_assume!(changed >= 0);
        d["numSumcheckRounds"][layer] = serde_json::json!(changed);
        let desc = encode_circuit_desc_from_json(&d);
        let msg = if on_hybrid {
            hybrid(&f.proof, &f.gens, &desc)
        } else {
            full(&f.proof, &f.gens, &desc)
        };
        prop_assert_eq!(msg.unwrap_or_default(), "sumcheck message count differs from numSumcheckRounds");
    }
}
