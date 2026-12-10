/// Tests for the Pedersen commitment scheme using the BN254 (aka BN256) curve and its scalar field (Fr).
use std::io::Read;

use super::*;
use crate::halo2curves::bn256::Fr;
use crate::halo2curves::bn256::G1 as Bn256;
use itertools::Itertools;

type Scalar = <Bn256 as PrimeOrderCurve>::Scalar;

#[test]
fn test_scalar_commit_triple() {
    let committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(10, "hellohellohellohellohellohellohello", None);
    let value = Fr::from(5u64);
    let blinding = Fr::from(4u64);
    let commitment = committer.scalar_commit(&value, &blinding);
    let triple = committer.committed_scalar(&value, &blinding);
    assert_eq!(commitment, triple.commitment);
    assert_eq!(value, triple.value);
    assert_eq!(blinding, triple.blinding);
}

#[test]
fn test_vector_commit_triple() {
    let committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(10, "hellohellohellohellohellohellohello", None);
    let vec = vec![Fr::from(5u64), Fr::from(7u64)];
    let blinding = Fr::from(4u64);
    let commitment = committer.vector_commit(&vec, &blinding);
    let triple = committer.committed_vector(&vec, &blinding);
    assert_eq!(commitment, triple.commitment);
    assert_eq!(vec, triple.value);
    assert_eq!(blinding, triple.blinding);
}

#[test]
/// tests whether when we run the generator sampling twice we still get the same generators
fn test_public_sampling() {
    let log_num_cols = 9;
    let public_string = "Modulus <3 Worldcoin: ZKML Self-Custody Edition";
    let vector_committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(1 << log_num_cols, public_string, None);
    let vector_committer_2: PedersenCommitter<Bn256> =
        PedersenCommitter::new(1 << log_num_cols, public_string, None);

    assert_eq!(vector_committer.generators, vector_committer_2.generators);
    assert_eq!(
        vector_committer.blinding_generator,
        vector_committer_2.blinding_generator
    );
}

#[test]
fn test_commitment_with_random_generators_isnt_identity() {
    let zero: Scalar = Fr::zero();
    let identity = Bn256::generator() * zero;
    let committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(2, "hellohellohellohellohellohellohello", None);
    let message: Vec<Scalar> = vec![Fr::from(5u64), Fr::from(7u64)];
    let commit = committer.vector_commit(&message, &Fr::from(4u64));
    assert!(commit != identity);
    let scalar: Scalar = Fr::from(5u64);
    let commit = committer.scalar_commit(&scalar, &Fr::from(4u64));
    assert!(commit != identity);
}

#[test]
fn test_blinding_generator_dependence() {
    let g0 = Bn256::generator();
    let g1 = Bn256::generator() * Fr::from(3u64);

    // test that if blinding generator is identity then no blinding
    let zero: Scalar = Fr::zero();
    let identity = Bn256::generator() * zero;
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], identity, None);
    let blinding_factor: Scalar = Fr::from(4u64);
    // for scalars
    let scalar: Scalar = Fr::from(5u64);
    let scalar_commit_not_blinded = committer.scalar_commit(&scalar, &blinding_factor);
    assert_eq!(scalar_commit_not_blinded, g1 * scalar);
    // for vectors
    let message: Vec<Scalar> = vec![Fr::from(5u64), Fr::from(7u64)];
    let vector_commit_not_blinded = committer.vector_commit(&message, &blinding_factor);
    assert_eq!(vector_commit_not_blinded, g0 * message[0] + g1 * message[1]);

    // test that non-identity blinding generator means blinding!
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], g1, None);
    // for scalars
    let scalar: Scalar = Fr::from(5u64);
    let scalar_commit_blinded = committer.scalar_commit(&scalar, &blinding_factor);
    assert!(scalar_commit_blinded != scalar_commit_not_blinded);
    // for vectors
    let message: Vec<Scalar> = vec![Fr::from(5u64), Fr::from(7u64)];
    let vector_commit_blinded = committer.vector_commit(&message, &blinding_factor);
    assert!(vector_commit_blinded != vector_commit_not_blinded);
}

#[test]
fn test_blinding_factor_dependence() {
    let g0 = Bn256::generator();
    let g1 = Bn256::generator() * Fr::from(3u64);
    let h = Bn256::generator() * Fr::from(13u64);
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], h, None);
    // check for scalar commitments
    let scalar: Scalar = Fr::from(5u64);
    let commit1 = committer.scalar_commit(&scalar, &Fr::from(4u64));
    let commit2 = committer.scalar_commit(&scalar, &Fr::from(5u64));
    assert!(commit1 != commit2);
    // check for vector commitments
    let message: Vec<Scalar> = vec![Fr::from(5u64), Fr::from(7u64)];
    let commit1 = committer.vector_commit(&message, &Fr::from(4u64));
    let commit2 = committer.vector_commit(&message, &Fr::from(5u64));
    assert!(commit1 != commit2);
}

#[test]
fn test_short_messages() {
    let g0 = Bn256::generator();
    let g1 = Bn256::generator() * Fr::from(3u64);
    let blinding_factor: Scalar = Fr::from(4u64);

    // test message can be shorter than the generators
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], g0, None);
    let _commit = committer.vector_commit(&[Fr::from(5u64)], &blinding_factor);
    // worked!

    // test degenerate case of message length 0
    let committer = PedersenCommitter::new_with_generators(vec![], g0, None);
    let commit = committer.vector_commit(&[], &blinding_factor);
    assert_eq!(commit, g0 * blinding_factor);
}

#[test]
#[should_panic]
fn test_too_long_messages_fail() {
    let committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(1, "byebyebyebyebyebyebyebyebyebyebyebye", None);
    let blinding_factor: Scalar = Fr::from(4u64);
    let message = vec![Fr::from(5u64), Fr::from(7u64)];
    let _commit = committer.vector_commit(&message, &blinding_factor);
}

#[test]
fn test_permutation() {
    let g0 = Bn256::generator();
    let g1 = Bn256::generator() * Fr::from(3u64);
    let h = Bn256::generator() * Fr::from(7u64);
    let blinding_factor: Scalar = Fr::from(4u64);

    // test that permuting the message changes the commitment
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], h, None);
    let message = vec![Fr::from(5u64), Fr::from(7u64)];
    let permuted_message = message.iter().rev().cloned().collect_vec();
    let commit = committer.vector_commit(&message, &blinding_factor);
    let permuted_message_commit = committer.vector_commit(&permuted_message, &blinding_factor);
    assert!(commit != permuted_message_commit);

    // test that simultaneously permuting the message and the generators doesn't change the commitment
    let permuted_committer = PedersenCommitter::new_with_generators(vec![g1, g0], h, None);
    let simul_permuted_commit =
        permuted_committer.vector_commit(&permuted_message, &blinding_factor);
    assert_eq!(commit, simul_permuted_commit);
}

#[test]
fn test_generator_extraction() {
    let g0 = Bn256::generator();
    let g1 = Bn256::generator() * Fr::from(3u64);
    let h = Bn256::generator() * Fr::from(7u64);

    // test that a one-hot message returns the corresponding generator (when blinding factor is zero)
    let committer = PedersenCommitter::new_with_generators(vec![g0, g1], h, None);
    // for vectors
    let commit = committer.vector_commit(&[Fr::zero(), Fr::one()], &Fr::zero());
    assert_eq!(commit, g1);
    // for scalars
    let commit = committer.scalar_commit(&Fr::one(), &Fr::zero());
    assert_eq!(commit, g1);

    // test that zero message with blinding factor one returns the blinding generator
    // for vectors
    let commit = committer.vector_commit(&[Fr::zero(), Fr::zero()], &Fr::one());
    assert_eq!(commit, h);
    // for scalars
    let commit = committer.scalar_commit(&Fr::zero(), &Fr::one());
    assert_eq!(commit, h);
}

#[test]
fn test_uint_vector_commit() {
    // check that we get the same commit using the precomputed generator powers and the binary decomposition as we do using the scalar field elements.
    let uint_message: Vec<u8> = vec![5, 1, 2, 255];
    let blinding_factor: Scalar = Fr::from(4u64);
    let committer: PedersenCommitter<Bn256> = PedersenCommitter::new(
        uint_message.len(),
        "testing uint vectortesting uint vectortesting uint vectortesting uint vector",
        Some(8usize),
    );
    let uint_vec_commit = committer.u8_vector_commit(&uint_message, &blinding_factor);
    let message: Vec<_> = uint_message.iter().map(|x| Fr::from(*x as u64)).collect();
    let vec_commit = committer.vector_commit(&message, &blinding_factor);
    assert_eq!(uint_vec_commit, vec_commit);
}

#[test]
fn test_signed_int_vector_commit() {
    // check that we get the same commit using the precomputed generator powers and the binary decomposition as we do using the scalar field elements.
    let int_message: Vec<i8> = vec![-5, 7, -128, 127];
    let committer: PedersenCommitter<Bn256> = PedersenCommitter::new(
        int_message.len(),
        "testing signed inttesting signed inttesting signed inttesting signed int",
        Some(8usize),
    );
    let blinding_factor: Scalar = Fr::from(4u64);
    let int_vec_commit = committer.i8_vector_commit(&int_message, &blinding_factor);
    let message = vec![
        Fr::from(5u64).neg(),
        Fr::from(7u64),
        Fr::from(128u64).neg(),
        Fr::from(127u64),
    ];
    let vec_commit = committer.vector_commit(&message, &blinding_factor);
    assert_eq!(int_vec_commit, vec_commit);
}

#[test]
fn test_build_powers() {
    let g = Bn256::generator();
    let powers = precompute_doublings(g, 3);
    assert_eq!(powers.len(), 3);
    assert_eq!(powers[0], g);
    assert_eq!(powers[1], g.double());
    assert_eq!(powers[2], g.double().double());
}

#[test]
fn test_bit_decomposition_lsb() {
    let uint: u8 = 5;
    let bits = binary_decomposition_le(uint);
    assert_eq!(
        bits,
        vec![true, false, true, false, false, false, false, false]
    );
}

/// Tests whether the generators which are generated in the current version
/// of Remainder(-Hyrax) match those generated by the Orb and deserialized
/// using the current version of Remainder(-Hyrax)
#[test]
fn test_against_orb_serialized_generators() {
    /// Helper function for buffered reading from file.
    fn read_bytes_from_file(filename: &str) -> Vec<u8> {
        let mut file = std::fs::File::open(filename).unwrap();
        let initial_buffer_size = file.metadata().map(|m| m.len() as usize + 1).unwrap_or(0);
        let mut bufreader = Vec::with_capacity(initial_buffer_size);
        file.read_to_end(&mut bufreader).unwrap();
        serde_json::de::from_slice(&bufreader[..]).unwrap()
    }

    // Read and deserialize the generators from file
    const SERIALIZED_GENERATORS_FILENAME: &str = "sample-generators.json";
    let generator_bytes_from_file = read_bytes_from_file(SERIALIZED_GENERATORS_FILENAME);
    let deserialized_generators_from_file = generator_bytes_from_file
        .chunks(34)
        .map(<Bn256 as PrimeOrderCurve>::from_bytes_compressed)
        .collect_vec();

    // These are stolen directly from the `remainder-hyrax-tfh`
    pub const PUBLIC_STRING: &str = "Modulus <3 Worldcoin: ZKML Self-Custody Edition";
    pub const LOG_NUM_COLS: usize = 9;
    let committer: PedersenCommitter<Bn256> =
        PedersenCommitter::new(1 << LOG_NUM_COLS, PUBLIC_STRING, None);

    // Check the deserialized generators against the ones we live-generated
    deserialized_generators_from_file
        .iter()
        .zip(committer.generators.iter())
        .for_each(|(deserialized_generator, live_generator)| {
            assert_eq!(deserialized_generator, live_generator);
        });
}

// Tests for the vendored-copy changes: fixed-base tables and parallel MSM
// windows must give exactly the same group elements as plain scalar
// multiplication.
mod vendored_changes {
    use super::super::{fixed_base_mul, fixed_base_table, PedersenCommitter, FIXED_BASE_GENERATORS};
    use crate::curves::PrimeOrderCurve;
    use crate::halo2curves::bn256::G1 as Bn256;
    use crate::utils::pippengers::scalar_mult_pippenger;
    use halo2curves::ff::Field;
    use rand::{rngs::StdRng, SeedableRng};

    type Scalar = <Bn256 as PrimeOrderCurve>::Scalar;

    fn edge_scalars() -> Vec<Scalar> {
        let mut v = vec![Scalar::ZERO, Scalar::ONE, -Scalar::ONE, Scalar::from(15), Scalar::from(16)];
        for k in [4u32, 63, 64, 127, 128, 200, 252] {
            let p = Scalar::from(2).pow([k as u64]);
            v.push(p);
            v.push(p - Scalar::ONE);
        }
        v
    }

    #[test]
    fn fixed_base_mul_equals_scalar_mul() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..4 {
            let g = Bn256::random(&mut rng);
            let table = fixed_base_table(g, Bn256::SCALAR_ELEM_BYTEWIDTH);
            let mut scalars = edge_scalars();
            scalars.extend((0..64).map(|_| Scalar::random(&mut rng)));
            for s in scalars {
                assert_eq!(fixed_base_mul(&table, &s), g * s, "scalar {s:?}");
            }
        }
    }

    #[test]
    fn vector_commit_equals_naive_for_every_length() {
        let mut rng = StdRng::seed_from_u64(2);
        let committer = PedersenCommitter::<Bn256>::new(64, "vendored-change test public string, 32+ bytes", None);
        for len in 0..=(FIXED_BASE_GENERATORS + 8) {
            for _ in 0..3 {
                let message: Vec<Scalar> = (0..len).map(|_| Scalar::random(&mut rng)).collect();
                let blinding = Scalar::random(&mut rng);
                let naive = message
                    .iter()
                    .zip(committer.generators.iter())
                    .fold(Bn256::zero(), |acc, (m, g)| acc + *g * *m)
                    + committer.blinding_generator * blinding;
                assert_eq!(committer.vector_commit(&message, &blinding), naive, "len {len}");
            }
        }
        // Edge scalars in a table-sized and a Pippenger-sized message.
        for len in [FIXED_BASE_GENERATORS, FIXED_BASE_GENERATORS + 1] {
            let edges = edge_scalars();
            let message: Vec<Scalar> = (0..len).map(|i| edges[i % edges.len()]).collect();
            let blinding = -Scalar::ONE;
            let naive = message
                .iter()
                .zip(committer.generators.iter())
                .fold(Bn256::zero(), |acc, (m, g)| acc + *g * *m)
                + committer.blinding_generator * blinding;
            assert_eq!(committer.vector_commit(&message, &blinding), naive, "edges len {len}");
        }
    }

    #[test]
    fn scalar_and_integer_commits_equal_naive() {
        let mut rng = StdRng::seed_from_u64(3);
        let committer = PedersenCommitter::<Bn256>::new(32, "vendored-change test public string, 32+ bytes", None);
        for _ in 0..16 {
            let m = Scalar::random(&mut rng);
            let r = Scalar::random(&mut rng);
            let g_last = committer.generators[committer.generators.len() - 1];
            assert_eq!(committer.scalar_commit(&m, &r), g_last * m + committer.blinding_generator * r);
            let ints: Vec<u64> = (0..20).map(|i| (i * 7919 + 13) as u64).collect();
            let naive = ints
                .iter()
                .zip(committer.generators.iter())
                .fold(Bn256::zero(), |acc, (v, g)| acc + *g * Scalar::from(*v))
                + committer.blinding_generator * r;
            assert_eq!(committer.unsigned_integer_vector_commit(&ints, &r), naive);
        }
    }

    #[test]
    fn parallel_pippenger_equals_naive() {
        let mut rng = StdRng::seed_from_u64(4);
        for n in [1usize, 8, 15, 16, 17, 31, 64, 200] {
            let bases: Vec<Bn256> = (0..n).map(|_| Bn256::random(&mut rng)).collect();
            let scalars: Vec<Scalar> = (0..n).map(|_| Scalar::random(&mut rng)).collect();
            let naive = scalars.iter().zip(&bases).fold(Bn256::zero(), |acc, (s, b)| acc + *b * *s);
            let c = std::cmp::max(1, (n as f64).log2() as usize);
            assert_eq!(scalar_mult_pippenger(c, &bases, &scalars), naive, "n {n}");
        }
    }
}
