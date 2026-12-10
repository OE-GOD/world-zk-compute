//! XGBoost Decision Tree Inference with Remainder (GKR+Hyrax)
//!
//! This example demonstrates:
//! 1. Building a GKR circuit for XGBoost decision tree inference
//! 2. Generating a Hyrax polynomial commitment proof (zero-knowledge)
//! 3. Verifying the proof in Rust
//! 4. Serializing the proof to ABI format for on-chain verification
//!
//! Modes:
//! - One-shot: `--model model.json --input input.json` (build circuit + prove once)
//! - Warm server: `--model model.json --serve` (build circuit once, serve proofs via HTTP)

use anyhow::Result;
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tracing::Level;

use xgboost_remainder::{circuit, detect, lightgbm, mlp, model, random_forest, server};

/// XGBoost Remainder prover CLI
#[derive(Parser)]
#[command(name = "xgboost-remainder")]
struct Cli {
    /// Path to model JSON file
    #[arg(long)]
    model: PathBuf,

    /// Path to input features JSON (required for one-shot mode)
    #[arg(long)]
    input: Option<PathBuf>,

    /// Output path for ABI-encoded proof (one-shot mode)
    #[arg(long, default_value = "proof_output.json")]
    output: PathBuf,

    /// Only run inference without proving (one-shot mode)
    #[arg(long)]
    execute_only: bool,

    /// Model format: "auto" (detect from JSON), "xgboost", "lightgbm", or "random_forest"
    #[arg(long, default_value = "auto")]
    model_format: String,

    /// Start warm prover HTTP server instead of one-shot mode
    #[arg(long)]
    serve: bool,

    /// Host to bind the HTTP server to (default: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Port for the HTTP server (default: 3000)
    #[arg(long, default_value_t = 3000)]
    port: u16,

    /// Optional API key for authenticating /prove requests.
    /// When set, POST routes require `Authorization: Bearer <key>` header.
    /// GET /health remains unauthenticated.
    #[arg(long)]
    api_key: Option<String>,

    /// Max requests per minute per IP (0 = unlimited)
    #[arg(long, default_value_t = 60)]
    rate_limit: u32,

    /// Burst allowance above the per-minute rate
    #[arg(long, default_value_t = 10)]
    rate_limit_burst: u32,

    /// Request timeout in seconds (0 = no timeout). Default: 120.
    #[arg(long, default_value_t = 120)]
    request_timeout: u64,

    /// Enable CORS headers for browser clients.
    #[arg(long)]
    enable_cors: bool,

    /// Allowed CORS origins (comma-separated). Only used when --enable-cors is set.
    /// If not specified, allows all origins.
    #[arg(long, value_delimiter = ',')]
    cors_origins: Option<Vec<String>>,

    /// Output a self-contained ProofBundle JSON (proof + generators + circuit desc + metadata).
    /// When set, --output produces a bundle that can be verified by zkml-verifier.
    #[arg(long)]
    bundle: bool,

    /// Do not verify each proof before writing or serving it. Saves about half
    /// the proving time; a prover bug then shows up only at the verifier.
    #[arg(long)]
    skip_self_verify: bool,
}

/// Standard input format for the XGBoost circuit
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XgboostInput {
    /// Feature vector (private input)
    pub features: Vec<f64>,
    /// Expected prediction class (public, for verification)
    pub expected_class: u32,
}

/// Proof output containing all data needed for on-chain verification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofOutput {
    /// Serialized proof bytes (hex)
    pub proof_hex: String,
    /// Circuit description hash
    pub circuit_hash: String,
    /// Public inputs (hex)
    pub public_inputs_hex: String,
    /// Predicted class
    pub predicted_class: u32,
    /// Proof size in bytes
    pub proof_size_bytes: usize,
    /// Proving time in milliseconds
    pub prove_time_ms: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::fmt().with_max_level(Level::INFO).init();

    run(Cli::parse()).await
}

/// Print how long proving took and how large the encoded proof is.
fn print_proof_stats(prove_time: std::time::Duration, proof_size_bytes: usize) {
    println!(
        "Proof generated and verified in {:.2}s",
        prove_time.as_secs_f64()
    );
    println!("Proof size: {} bytes", proof_size_bytes);
}

/// Run the CLI: load the model, then start the server or prove one input.
async fn run(cli: Cli) -> Result<()> {
    // Load model (supports XGBoost, LightGBM, and Random Forest JSON formats)
    let detected_format = if cli.model_format == "auto" {
        let fmt = detect::detect_model_format_from_file(&cli.model)
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        println!("Auto-detected model format: {}", fmt);
        fmt
    } else {
        cli.model_format.clone()
    };
    let model = match detected_format.as_str() {
        "xgboost" => model::load_xgboost_json(&cli.model).map_err(|e| anyhow::anyhow!("{}", e))?,
        "lightgbm" => {
            lightgbm::load_lightgbm_json(&cli.model).map_err(|e| anyhow::anyhow!("{}", e))?
        }
        "random_forest" => random_forest::load_random_forest_json(&cli.model)
            .map_err(|e| anyhow::anyhow!("{}", e))?,
        // The tree conversion for logistic regression is a placeholder (one leaf, weights
        // ignored): it predicts the wrong class and panics in circuit construction.
        "logistic_regression" => {
            anyhow::bail!("Model format 'logistic_regression' is not supported by this CLI")
        }
        "mlp" => mlp::load_mlp_json(&cli.model).map_err(|e| anyhow::anyhow!("{}", e))?,
        other => anyhow::bail!(
            "Unknown model format '{}'. Supported: auto, xgboost, lightgbm, random_forest, mlp",
            other
        ),
    };
    model::validate_model(&model).map_err(|e| anyhow::anyhow!("{}", e))?;
    println!(
        "Loaded {} model: {} trees, {} features, max_depth={}",
        detected_format,
        model.trees.len(),
        model.num_features,
        model.max_depth
    );

    if cli.serve {
        // Warm prover server mode
        let config = server::ServerConfig {
            host: cli.host,
            port: cli.port,
            api_key: cli.api_key,
            rate_limit: cli.rate_limit,
            rate_limit_burst: cli.rate_limit_burst,
            request_timeout_secs: cli.request_timeout,
            enable_cors: cli.enable_cors,
            cors_origins: cli.cors_origins,
            self_verify: !cli.skip_self_verify,
        };
        server::run_server_with_config(model, config).await?;
        return Ok(());
    }

    // One-shot mode: require --input
    let input_path = cli.input.ok_or_else(|| {
        anyhow::anyhow!("--input is required in one-shot mode. Use --serve for server mode.")
    })?;

    // Load input
    let input_json = std::fs::read_to_string(&input_path)?;
    let input: XgboostInput = serde_json::from_str(&input_json)?;
    println!("Input features: {:?}", input.features);

    model::check_feature_count(&model, &input.features).map_err(|e| anyhow::anyhow!("{}", e))?;

    // Run inference (no proof)
    let predicted_class = model::predict(&model, &input.features);
    println!("Predicted class: {}", predicted_class);

    if cli.execute_only {
        println!("Execute-only mode, skipping proof generation");
        return Ok(());
    }

    // Build circuit and generate Hyrax proof (one proof in either output mode)
    println!("Building GKR circuit and generating Hyrax proof...");
    let start = std::time::Instant::now();

    if cli.bundle {
        // Build self-contained ProofBundle JSON with generators and circuit description
        use sha2::Digest;
        let bundle_data = circuit::build_and_prove_bundle_with_self_verify(
            &model,
            &input.features,
            predicted_class,
            !cli.skip_self_verify,
        )?;
        print_proof_stats(start.elapsed(), bundle_data.proof_bytes.len());
        let model_bytes = std::fs::read(&cli.model)?;

        let bundle = serde_json::json!({
            "proof_hex": format!("0x{}", hex::encode(&bundle_data.proof_bytes)),
            "gens_hex": format!("0x{}", hex::encode(&bundle_data.gens_bytes)),
            "public_inputs_hex": format!("0x{}", hex::encode(&bundle_data.public_inputs)),
            "dag_circuit_description": hex::encode(&bundle_data.circuit_desc_bytes),
            "model_hash": format!("0x{}", hex::encode(sha2::Sha256::digest(&model_bytes))),
            "timestamp": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            "prover_version": env!("CARGO_PKG_VERSION"),
            "circuit_hash": format!("0x{}", hex::encode(&bundle_data.circuit_hash)),
        });

        let output_json = serde_json::to_string_pretty(&bundle)?;
        std::fs::write(&cli.output, &output_json)?;
        println!(
            "ProofBundle written to {} ({} bytes proof, {} bytes gens)",
            cli.output.display(),
            bundle_data.proof_bytes.len(),
            bundle_data.gens_bytes.len()
        );
    } else {
        let (proof_bytes, circuit_hash, public_inputs) = circuit::build_and_prove_with_self_verify(
            &model,
            &input.features,
            predicted_class,
            !cli.skip_self_verify,
        )?;
        let prove_time = start.elapsed();
        print_proof_stats(prove_time, proof_bytes.len());

        // Legacy output format
        let output = ProofOutput {
            proof_hex: hex::encode(&proof_bytes),
            circuit_hash: hex::encode(&circuit_hash),
            public_inputs_hex: hex::encode(&public_inputs),
            predicted_class,
            proof_size_bytes: proof_bytes.len(),
            prove_time_ms: prove_time.as_millis() as u64,
        };

        let output_json = serde_json::to_string_pretty(&output)?;
        std::fs::write(&cli.output, &output_json)?;
        println!("Proof output written to {}", cli.output.display());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// Set in the child process of `test_bundle_mode_proves_once`: where to write the bundle.
    const CHILD_OUTPUT_ENV: &str = "XGBOOST_REMAINDER_TEST_BUNDLE_OUTPUT";

    /// `--bundle` generates one proof, and the printed proof size is that of the
    /// proof written to the bundle.
    ///
    /// The number of proofs is only visible in what the CLI prints, so the test
    /// runs itself again as a child process that executes the CLI, and reads the
    /// child's stdout.
    #[test]
    fn test_bundle_mode_proves_once() {
        if let Some(output) = std::env::var_os(CHILD_OUTPUT_ENV) {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let cli = Cli::parse_from([
                OsString::from("xgboost-remainder"),
                "--model".into(),
                manifest_dir.join("sample_model.json").into(),
                "--input".into(),
                manifest_dir.join("sample_input.json").into(),
                "--output".into(),
                output,
                "--bundle".into(),
            ]);
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(run(cli))
                .unwrap();
            return;
        }

        let output = std::env::temp_dir().join(format!(
            "xgboost-remainder-bundle-test-{}.json",
            std::process::id()
        ));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::test_bundle_mode_proves_once",
                "--nocapture",
            ])
            .env(CHILD_OUTPUT_ENV, &output)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        // Read and remove the file first, so a failing child leaves nothing behind.
        let bundle_json = std::fs::read_to_string(&output);
        std::fs::remove_file(&output).ok();
        assert!(
            child.status.success(),
            "child failed:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&child.stderr)
        );

        let bundle: serde_json::Value = serde_json::from_str(&bundle_json.unwrap()).unwrap();
        let proof_hex = bundle["proof_hex"].as_str().unwrap();
        let proof_size = proof_hex.trim_start_matches("0x").len() / 2;

        assert_eq!(
            stdout.matches("Generating Hyrax proof...").count(),
            1,
            "expected one proof:\n{}",
            stdout
        );
        assert!(
            stdout.contains(&format!("Proof size: {} bytes\n", proof_size)),
            "printed proof size is not that of the bundle ({} bytes):\n{}",
            proof_size,
            stdout
        );
    }

    /// Set in the child process of `test_skip_self_verify_flag`: "skip" or "verify",
    /// then a tab and the output path.
    const CHILD_SELF_VERIFY_ENV: &str = "XGBOOST_REMAINDER_TEST_SELF_VERIFY";

    /// One-shot mode verifies the proof before writing it, and
    /// `--skip-self-verify` writes it without that check. Like
    /// `test_bundle_mode_proves_once`, it reads the CLI's output from a child run
    /// of itself.
    #[test]
    fn test_skip_self_verify_flag() {
        if let Some(spec) = std::env::var_os(CHILD_SELF_VERIFY_ENV) {
            let spec = spec.into_string().unwrap();
            let (mode, output) = spec.split_once('\t').unwrap();
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let mut args: Vec<OsString> = vec![
                "xgboost-remainder".into(),
                "--model".into(),
                manifest_dir.join("sample_model.json").into(),
                "--input".into(),
                manifest_dir.join("sample_input.json").into(),
                "--output".into(),
                output.into(),
            ];
            if mode == "skip" {
                args.push("--skip-self-verify".into());
            }
            let cli = Cli::parse_from(args);
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(run(cli))
                .unwrap();
            return;
        }

        for mode in ["verify", "skip"] {
            let output = std::env::temp_dir().join(format!(
                "xgboost-remainder-self-verify-test-{}-{}.json",
                mode,
                std::process::id()
            ));
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::test_skip_self_verify_flag",
                    "--nocapture",
                ])
                .env(
                    CHILD_SELF_VERIFY_ENV,
                    format!("{}\t{}", mode, output.display()),
                )
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout).into_owned();
            let written = std::fs::read_to_string(&output);
            std::fs::remove_file(&output).ok();
            assert!(
                child.status.success(),
                "{mode}: child failed:\n{}\n{}",
                stdout,
                String::from_utf8_lossy(&child.stderr)
            );
            let proof: serde_json::Value = serde_json::from_str(&written.unwrap()).unwrap();
            assert!(!proof["proof_hex"].as_str().unwrap().is_empty(), "{mode}");

            let verified = stdout.contains("Verifying proof in Rust...")
                && stdout.contains("Proof verified successfully in Rust!");
            let skipped = stdout.contains("Skipping the self-verification of the proof");
            if mode == "verify" {
                assert!(verified && !skipped, "{mode}:\n{stdout}");
            } else {
                assert!(
                    skipped && !stdout.contains("Verifying proof"),
                    "{mode}:\n{stdout}"
                );
            }
        }
    }

    /// The server verifies proofs unless it is told not to.
    #[test]
    fn test_server_config_verifies_by_default() {
        assert!(server::ServerConfig::default().self_verify);
        let cli = Cli::parse_from(["xgboost-remainder", "--model", "m.json"]);
        assert!(!cli.skip_self_verify);
        let cli = Cli::parse_from([
            "xgboost-remainder",
            "--model",
            "m.json",
            "--skip-self-verify",
        ]);
        assert!(cli.skip_self_verify);
    }

    /// Run the CLI on a model and an input written to a temporary directory.
    fn run_on(
        name: &str,
        model: &model::XgboostModel,
        features: &[f64],
        args: &[&str],
    ) -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "xgboost-remainder-cli-test-{}-{}",
            name,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let model_path = dir.join("model.json");
        let input_path = dir.join("input.json");
        std::fs::write(&model_path, serde_json::to_vec(model).unwrap()).unwrap();
        let input = XgboostInput {
            features: features.to_vec(),
            expected_class: 1,
        };
        std::fs::write(&input_path, serde_json::to_vec(&input).unwrap()).unwrap();

        let mut argv: Vec<OsString> = vec![
            "xgboost-remainder".into(),
            "--model".into(),
            model_path.into(),
            "--input".into(),
            input_path.into(),
            "--output".into(),
            dir.join("output.json").into(),
        ];
        argv.extend(args.iter().map(OsString::from));
        let result = std::panic::catch_unwind(|| {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(run(Cli::parse_from(argv)))
        });
        std::fs::remove_dir_all(&dir).unwrap();
        result.expect("the CLI panicked")
    }

    #[test]
    fn test_unprovable_model_is_an_error() {
        let features = [0.6, 0.2, 0.8, 0.5, 0.3];

        let mut bad_feature = model::sample_model();
        bad_feature.trees[0].nodes[0].feature_index = 5;
        let mut no_trees = model::sample_model();
        no_trees.trees.clear();

        for args in [&[][..], &["--execute-only"], &["--bundle"]] {
            let err = run_on("bad-feature", &bad_feature, &features, args).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Tree 0: node 0 splits on feature 5, but the model has 5 features"
            );
        }
        let err = run_on(
            "no-trees",
            &no_trees,
            &features,
            &["--serve", "--port", "0"],
        );
        assert_eq!(err.unwrap_err().to_string(), "Model has no trees");
    }

    #[test]
    fn test_wrong_feature_count_is_an_error() {
        let model = model::sample_model();
        for args in [&[][..], &["--execute-only"], &["--bundle"]] {
            let err = run_on("feature-count", &model, &[0.6, 0.2], args).unwrap_err();
            assert_eq!(err.to_string(), "Expected 5 features, got 2");
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn mode() -> impl Strategy<Value = &'static [&'static str]> {
            prop_oneof![
                Just(&[][..]),
                Just(&["--execute-only"][..]),
                Just(&["--bundle"][..]),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            /// The CLI refuses an input of any wrong length, in every output mode,
            /// with an error instead of a panic, before proving.
            #[test]
            fn prop_cli_refuses_any_wrong_feature_count(len in 0usize..12, args in mode()) {
                prop_assume!(len != 5);
                let model = model::sample_model();
                let err = run_on("prop-feature-count", &model, &vec![0.4; len], args)
                    .err()
                    .map(|e| e.to_string());
                prop_assert_eq!(err, Some(format!("Expected 5 features, got {}", len)));
            }

            /// The CLI refuses, with validate_model's error, every model that
            /// validate_model refuses: here the sample model with one split's feature
            /// or child out of range, a shared child, a wrong max_depth field or too
            /// many classes.
            #[test]
            fn prop_cli_refuses_what_validate_model_refuses(
                kind in 0usize..5,
                tree in 0usize..2,
                k in 0usize..6,
            ) {
                let mut model = model::sample_model();
                let n = model.trees[tree].nodes.len();
                match kind {
                    0 => model.trees[tree].nodes[0].feature_index = (5 + k) as i32,
                    1 => model.trees[tree].nodes[0].right_child = n + k,
                    2 => model.trees[tree].nodes[0].right_child = model.trees[tree].nodes[0].left_child,
                    3 => model.max_depth += 1 + k,
                    _ => model.num_classes = 3 + k,
                }
                let expected = model::validate_model(&model).err();
                prop_assert!(expected.is_some());
                let features = [0.6, 0.2, 0.8, 0.5, 0.3];
                let err = run_on("prop-bad-model", &model, &features, &["--execute-only"])
                    .err()
                    .map(|e| e.to_string());
                prop_assert_eq!(err, expected);
            }
        }
    }
}
