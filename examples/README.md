# Detection Algorithm Examples

This directory contains example detection algorithms that run on World ZK Compute.

## How It Works

```
┌─────────────────────────────────────────────────────────────────┐
│                    YOUR DETECTION ALGORITHM                      │
│                                                                  │
│  1. Write your algorithm as a RISC Zero guest program           │
│  2. Register it with ProgramRegistry                            │
│  3. Submit detection jobs via ExecutionEngine                   │
│  4. Provers execute and generate cryptographic proofs           │
│  5. Results are verified on-chain                               │
│                                                                  │
│  ┌──────────┐    ┌──────────┐    ┌──────────┐    ┌──────────┐  │
│  │  Input   │ →  │  Guest   │ →  │  Proof   │ →  │ On-chain │  │
│  │  Data    │    │ Program  │    │  (seal)  │    │ Verified │  │
│  └──────────┘    └──────────┘    └──────────┘    └──────────┘  │
└─────────────────────────────────────────────────────────────────┘
```

## Examples

### 1. Anomaly Detector (`anomaly-detector/`)

Statistical anomaly detection using z-score analysis.

**Use cases:**
- Detect unusual registration patterns
- Flag suspicious operator behavior
- Identify temporal anomalies

**Precompiles used:** SHA-256 (accelerated)

**Run the example:**
```bash
cd anomaly-detector
cargo run --bin anomaly-detector-host
```

### 2. Signature-Verified Detector (`signature-verified/`)

Detection with cryptographic verification of data source.

**Use cases:**
- Verify orb operator signed the biometric data
- Chain of custody verification
- Trusted data source validation

**Precompiles used:** SHA-256 + secp256k1 ECDSA (both accelerated, ~100x faster)

**Key features:**
- Verifies Ethereum ECDSA signature before processing
- Derives signer address from public key
- Only processes data from verified sources

**Run the example:**
```bash
cd signature-verified
cargo run --bin signature-verified-host
```

### 3. Sybil Detector (`sybil-detector/`)

World ID Sybil detection — analyzes registration patterns to detect coordinated fake identity creation.

**Use cases:**
- Detect temporal clustering of registrations at the same Orb
- Flag impossible travel speeds between registrations
- Identify suspiciously fast iris scan sessions
- Detect Orb rate abuse (too many registrations per hour)
- Flag statistical outliers in iris quality scores

**Precompiles used:** SHA-256 (accelerated)

**Detection heuristics (5 total):**
| Heuristic | Max Score | What it detects |
|-----------|-----------|-----------------|
| Temporal Clustering | 200 | Burst of registrations at same Orb within time window |
| Geographic Impossibility | 300 | Impossible travel speed between registrations |
| Session Anomaly | 250 | Suspiciously fast iris scan sessions |
| Orb Rate Abuse | 200 | Orb exceeding max registrations per hour |
| Quality Score Anomaly | 250 | Statistical outliers in iris quality scores |

Registrations scoring >= 500/1000 are flagged as suspicious.

**Run the E2E test:**
```bash
./scripts/e2e-test.sh --example sybil-detector
./scripts/e2e-test.sh --example sybil-detector --gpu
```

### 4. Rule Engine (`rule-engine/`)

Configurable rule evaluation engine covering four core analysis capabilities in a single guest program:

**Capabilities:**
1. **Pattern matching** — glob, contains, prefix, suffix on byte strings
2. **Aggregation** — count, sum, min, max over integer fields
3. **Comparison** — gt, gte, lt, lte, eq, neq on integer fields
4. **Rules** — logical AND/OR expressions combining multiple conditions

**Precompiles used:** SHA-256 (accelerated)

**Design:**
- Records have typed fields: `int_fields: Vec<i64>` and `str_fields: Vec<Vec<u8>>`
- Conditions dispatch on `cond_type` tag (flat struct, no Rust enums) for easy Python serialization
- Rules combine conditions with AND (all must match) or OR (any must match) short-circuit logic
- Aggregations optionally filter by a rule before computing count/sum/min/max

**Run the E2E test:**
```bash
./scripts/e2e-test.sh --example rule-engine
```

### 5. XGBoost Inference (`xgboost-inference/`)

XGBoost decision tree ensemble inference inside the zkVM — covers model-based analysis (capability 5).

**Use cases:**
- Run trained fraud detection models with provable correctness
- Flag samples exceeding a score threshold with cryptographic proof
- Verify model inference was applied consistently to all samples

**Precompiles used:** SHA-256 (accelerated)

**Design:**
- Trees are serialized as flat node arrays with `is_leaf` tag for dispatch
- Traversal is iterative (no recursion — friendlier to zkVM stack)
- Scores are raw logits: `base_score + sum(leaf_values)` — no sigmoid
- Threshold comparison is in raw logit space
- Uses f64 floats (proven to work in existing anomaly-detector guest)

**Run the E2E test:**
```bash
./scripts/e2e-test.sh --example xgboost-inference
```

### 6. XGBoost Remainder — GKR+Hyrax ZKML (`xgboost-remainder/`)

XGBoost decision tree inference proved with the Remainder GKR+Hyrax proof system (not RISC Zero).

**Key differences from `xgboost-inference/`:**
- Uses Remainder's GKR+Hyrax protocol instead of RISC Zero zkVM
- Native circuit representation (88-layer DAG topology)
- On-chain verification via `RemainderVerifier.sol` (direct, batch, or Groth16 hybrid)
- Optional gnark Groth16 wrapper for SNARK-compressed proofs

**Gas costs:**

| Mode | Gas | Transactions |
|------|-----|-------------|
| Direct GKR | ~7.6M | 1 |
| DAG Direct | ~213M | 1 |
| DAG Batch | 8.6-27.7M/tx (measured) | 19 |
| DAG Groth16 | ~252M | 1 |

```bash
cd xgboost-remainder
cargo test                            # 34 tests
cargo run --bin gen_dag_groth16_witness  # Generate Groth16 witness
```

### 7. Recursive Wrapper (`recursive-wrapper/`)

Recursive proof composition for aggregating multiple proofs into a single proof.

```bash
cd recursive-wrapper
cargo test
```

### SDK Quickstart Examples

| Example | Language | Directory |
|---------|----------|-----------|
| Python Quickstart | Python | `sdk-python-quickstart/` |
| TypeScript Quickstart | TypeScript | `sdk-typescript-quickstart/` |
| Rust Quickstart | Rust | `sdk-rust-quickstart/` |
| Sepolia Quickstart | Shell + SDK | `sepolia-quickstart/` |

## Multi-zkVM Benchmarks

The same detection algorithms can be run on multiple zkVMs for side-by-side comparison.
Currently supported: **RISC Zero** and **SP1**.

### SP1 Variants

| Example | RISC Zero | SP1 |
|---------|-----------|-----|
| Anomaly Detector | `anomaly-detector/` | `anomaly-detector-sp1/` |
| Rule Engine | `rule-engine/` | `rule-engine-sp1/` |

### Prerequisites

**RISC Zero** (already installed if you've been using the examples):
```bash
curl -L https://risczero.com/install | bash
rzup
```

**SP1:**
```bash
curl -L https://sp1.succinct.xyz | bash
sp1up
```

### Running the SP1 Anomaly Detector

```bash
# Execute only (no proof, fast — reports cycle count)
cd examples/anomaly-detector-sp1
cargo run --release -p anomaly-detector-sp1-script -- --execute

# Generate and verify proof
cargo run --release -p anomaly-detector-sp1-script -- --prove
```

### Running the Benchmark Comparison

```bash
# Execute-only comparison
./scripts/benchmark-zkvm.sh anomaly-detector

# Full comparison including proof generation
./scripts/benchmark-zkvm.sh anomaly-detector --prove
```

---

## Writing Your Own Detection Algorithm

### Step 1: Create Guest Program

The guest program runs inside the zkVM. It receives private input and produces public output.

```rust
// methods/guest/src/main.rs
#![no_main]
#![no_std]

use risc0_zkvm::guest::env;

risc0_zkvm::guest::entry!(main);

fn main() {
    // Read private input
    let input: YourInput = env::read();

    // Run your detection algorithm
    let result = your_detection_algorithm(&input);

    // Commit public output (this goes in the proof journal)
    env::commit(&result);
}
```

### Step 2: Create Host Program

The host program prepares input and submits jobs to the network.

```rust
// host/src/main.rs
async fn main() {
    // 1. Prepare detection input
    let input = prepare_input();

    // 2. Upload input data
    let input_url = upload_to_ipfs(&input).await;
    let input_hash = sha256(&input);

    // 3. Submit to World ZK Compute
    let engine = ExecutionEngine::new(ENGINE_ADDRESS);
    let request_id = engine
        .requestExecution(
            IMAGE_ID,      // Your program's image ID
            input_hash,    // Hash of input data
            input_url,     // Where to fetch input
            callback,      // Contract to receive results
            max_delay,     // Maximum time to wait
        )
        .value(bounty)     // Payment for provers
        .send()
        .await?;

    // 4. Wait for proof...
    // 5. Results are automatically verified on-chain!
}
```

### Step 3: Register Your Program

```bash
# Compute the image ID from your guest ELF: call
# risc0_zkvm::compute_image_id(elf_bytes) (see ../GUEST_PROGRAMS.md) or use the
# <NAME>_ID constant generated by your methods crate, then:
IMAGE_ID=0x...

# Register with ProgramRegistry
cast send $REGISTRY "registerProgram(bytes32,string,string,bytes32)" \
    $IMAGE_ID \
    "Your Detection Algorithm" \
    "https://your-storage/program.elf" \
    0x0 \
    --rpc-url $RPC_URL \
    --private-key $PRIVATE_KEY
```

### Step 4: Submit Detection Jobs

```bash
# Request execution
cast send $ENGINE "requestExecution(bytes32,bytes32,string,address,uint256)" \
    $IMAGE_ID \
    $INPUT_HASH \
    "ipfs://your-input-cid" \
    $CALLBACK_ADDRESS \
    3600 \
    --value 0.01ether \
    --rpc-url $RPC_URL \
    --private-key $PRIVATE_KEY
```

## Detection Algorithm Templates

### Sybil Detection
```rust
fn detect_sybil(registrations: &[Registration]) -> Vec<SybilCluster> {
    // Cluster by:
    // - Registration time patterns
    // - Geographic proximity
    // - Device fingerprints
    // - Behavioral patterns
}
```

### Presentation Attack Detection
```rust
fn detect_presentation_attack(biometric: &BiometricData) -> AttackScore {
    // Check for:
    // - Liveness indicators
    // - Image manipulation
    // - Replay attacks
    // - Synthetic media
}
```

### Operator Fraud Detection
```rust
fn detect_operator_fraud(operator_data: &OperatorData) -> FraudScore {
    // Analyze:
    // - Verification success rates
    // - Geographic patterns
    // - Temporal patterns
    // - Device consistency
}
```

## Input/Output Format Standards

### Input Format
```rust
struct DetectionInput<T> {
    // Data to analyze
    data: Vec<T>,
    // Detection parameters
    params: DetectionParams,
    // Threshold for flagging
    threshold: f64,
}
```

### Output Format
```rust
struct DetectionOutput {
    // Summary statistics
    total_analyzed: usize,
    anomalies_found: usize,
    // Flagged items (by ID hash, not raw data)
    flagged_ids: Vec<[u8; 32]>,
    // Overall risk score
    risk_score: f64,
    // Input hash for verification
    input_hash: [u8; 32],
}
```

## Privacy Guarantees

1. **Input data stays private** - Provers execute without seeing raw data
2. **Only results are public** - The proof journal contains only flagged IDs and scores
3. **Cryptographic verification** - Results are mathematically proven correct
4. **No trust required** - Anyone can verify the proof on-chain

## Performance Tips

1. **Use Precompiles** - 10-100x faster crypto operations (see `sdk/PRECOMPILES.md`)
2. **Use Bonsai** - 10-100x faster than local proving
3. **Use GPU** - Build with `--features cuda` or `--features metal`
4. **Batch inputs** - Process multiple items in one proof
5. **Optimize algorithm** - Fewer cycles = faster proofs
6. **Use SNARK conversion** - 90% cheaper on-chain verification

## Precompiles Guide

**IMPORTANT**: Use RISC Zero's accelerated crypto crates for 10-100x speedup!

See **[sdk/PRECOMPILES.md](../sdk/PRECOMPILES.md)** for the complete guide.

Quick example - in your guest's `Cargo.toml`:

```toml
# SLOW: Standard SHA-256 (~500K cycles)
# sha2 = "0.10"

# FAST: Accelerated SHA-256 (~5K cycles) - 100x faster!
sha2 = { git = "https://github.com/risc0/RustCrypto-hashes", tag = "sha2-v0.10.8-risczero.0" }

# FAST: Accelerated Ethereum ECDSA - 100x faster!
k256 = { git = "https://github.com/risc0/RustCrypto-elliptic-curves", tag = "k256-v0.13.4-risczero.1", features = ["ecdsa", "unstable"] }
```
