//! Anomaly Detection Host Program
//!
//! This walks through the steps below. Only step 1 is real: the others are
//! printed, nothing is submitted, proven or verified.
//! 1. Prepare detection input data
//! 2. Submit a detection job to World ZK Compute
//! 3. Wait for the proof to be generated
//! 4. Verify the results on-chain
//!
//! Detection teams can use this as a template for integrating
//! their algorithms with the World ZK Compute network.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Detection input format (matches guest program)
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct DetectionInput {
    data_points: Vec<DataPoint>,
    threshold: f64,
    params: DetectionParams,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct DataPoint {
    id: [u8; 32],
    features: Vec<f64>,
    timestamp: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct DetectionParams {
    window_size: usize,
    min_cluster_size: usize,
    distance_threshold: f64,
}

/// Detection output format (matches guest program). Decode the journal of a
/// real proof into this; this example has none.
#[allow(dead_code)]
#[derive(Serialize, Deserialize, Debug)]
struct DetectionOutput {
    total_analyzed: usize,
    anomalies_found: usize,
    flagged_ids: Vec<[u8; 32]>,
    risk_score: f64,
    input_hash: [u8; 32],
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("=== World ZK Compute - Anomaly Detection Example ===\n");

    // Step 1: Prepare detection input
    println!("1. Preparing detection input...");
    let input = create_sample_input();
    let input_bytes = encode_input(&input)?;
    println!("   - {} data points to analyze", input.data_points.len());
    println!("   - Threshold: {}", input.threshold);

    // Step 2: Compute input hash
    let input_hash = compute_hash(&input_bytes);
    println!(
        "   - Input hash (SHA-256 of the uploaded bytes): 0x{}",
        hex::encode(input_hash)
    );

    // Step 3: Upload input to IPFS or data URL
    println!("\n2. Uploading input data (simulated: only builds a data: URL)...");
    let input_url = upload_input(&input_bytes).await?;
    println!("   - Input URL: {}", input_url);

    // Step 4: Get the program image ID
    // (This would be computed from the guest ELF)
    let image_id = get_program_image_id();
    println!(
        "\n3. Program image ID (placeholder): 0x{}",
        hex::encode(image_id)
    );

    // Step 5: Submit to World ZK Compute
    println!("\n4. Submitting detection job to World ZK Compute (simulated: nothing is sent)...");
    println!("   - Engine: {}", get_engine_address());
    println!("   - Bounty: 0.01 ETH");

    // In production, this would call the smart contract:
    // engine.requestExecution(imageId, inputHash, inputUrl, callback, maxDelay)

    println!("\n5. Waiting for proof (simulated)...");
    println!("   - A prover will claim and execute the job");
    println!("   - Proof generation: ~30s with Bonsai, ~30min local");

    // Step 6: Parse results from journal
    println!("\n6. Detection results (simulated): none, no proof was made");
    println!("   - A real run decodes DetectionOutput from the proof journal");

    println!("\n7. Verification (simulated): nothing was verified, on-chain or locally");
    println!("   - Inputs are visible to the prover and to anyone who can fetch the input URL;");
    println!("     this example's data: URL would put the whole input in the request");

    println!("\n=== Detection Complete ===");

    Ok(())
}

/// Create sample detection input
fn create_sample_input() -> DetectionInput {
    let mut data_points = Vec::new();

    // Normal data points
    for i in 0..8 {
        data_points.push(DataPoint {
            id: {
                let mut id = [0u8; 32];
                id[0] = i as u8;
                id
            },
            features: vec![
                100.0 + (i as f64 * 2.0), // Normal range: 100-116
                50.0 + (i as f64 * 0.5),  // Normal range: 50-54
                1.0,                      // Normal: 1.0
            ],
            timestamp: 1700000000 + (i as u64 * 3600),
        });
    }

    // Anomalous data points
    data_points.push(DataPoint {
        id: {
            let mut id = [0u8; 32];
            id[0] = 8;
            id
        },
        features: vec![500.0, 200.0, 10.0], // Way outside normal range
        timestamp: 1700000000 + 28800,
    });

    data_points.push(DataPoint {
        id: {
            let mut id = [0u8; 32];
            id[0] = 9;
            id
        },
        features: vec![-50.0, -10.0, 0.0], // Negative values (suspicious)
        timestamp: 1700000000 + 32400,
    });

    DetectionInput {
        data_points,
        threshold: 0.8,
        params: DetectionParams {
            window_size: 100,
            min_cluster_size: 3,
            distance_threshold: 0.5,
        },
    }
}

/// Encode the input the way the guest's `env::read()` expects it: risc0 serde
/// words, as little-endian bytes (the prover passes the bytes through as is).
fn encode_input(input: &DetectionInput) -> anyhow::Result<Vec<u8>> {
    let words = risc0_zkvm::serde::to_vec(input)?;
    Ok(words.iter().flat_map(|w| w.to_le_bytes()).collect())
}

/// Compute SHA256 hash
fn compute_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&result);
    hash
}

/// Upload input to storage (mock implementation)
async fn upload_input(data: &[u8]) -> anyhow::Result<String> {
    // In production, upload to IPFS, S3, or similar
    // For demo, use data URL
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    Ok(format!("data:application/octet-stream;base64,{}", b64))
}

/// Get program image ID (mock implementation)
fn get_program_image_id() -> [u8; 32] {
    // In production, compute from guest ELF:
    // risc0_zkvm::compute_image_id(GUEST_ELF)
    [0x42u8; 32]
}

/// Get engine contract address (mock implementation)
fn get_engine_address() -> &'static str {
    "0x9CFd1CF0e263420e010013373Ec4008d341a483e"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_input_decodes_as_the_guest_reads_it() {
        let input = create_sample_input();
        let bytes = encode_input(&input).unwrap();
        assert_eq!(bytes.len() % 4, 0);
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let decoded: DetectionInput = risc0_zkvm::serde::from_slice(&words).unwrap();
        assert_eq!(decoded, input);
    }

    fn data_point() -> impl proptest::strategy::Strategy<Value = DataPoint> {
        use proptest::prelude::*;
        (
            any::<[u8; 32]>(),
            prop::collection::vec(
                any::<f64>().prop_filter("NaN != NaN", |v| !v.is_nan()),
                0..6,
            ),
            any::<u64>(),
        )
            .prop_map(|(id, features, timestamp)| DataPoint {
                id,
                features,
                timestamp,
            })
    }

    proptest::proptest! {
        /// Any input, encoded for upload, is a whole number of little-endian words
        /// that risc0 serde (the guest's env::read) decodes back to the same input.
        #[test]
        fn prop_any_input_decodes_as_the_guest_reads_it(
            data_points in proptest::collection::vec(data_point(), 0..6),
            threshold in proptest::num::f64::NORMAL | proptest::num::f64::ZERO,
            window_size in 0usize..1_000_000,
            min_cluster_size: u32,
            distance_threshold in proptest::num::f64::NORMAL,
        ) {
            let input = DetectionInput {
                data_points,
                threshold,
                params: DetectionParams {
                    window_size,
                    min_cluster_size: min_cluster_size as usize,
                    distance_threshold,
                },
            };
            let bytes = encode_input(&input).unwrap();
            proptest::prop_assert_eq!(bytes.len() % 4, 0);
            let words: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                .collect();
            let decoded: Result<DetectionInput, _> = risc0_zkvm::serde::from_slice(&words);
            proptest::prop_assert_eq!(decoded.ok(), Some(input));
        }
    }
}
