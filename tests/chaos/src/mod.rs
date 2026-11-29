//! Chaos / fault injection tests for the operator and enclave services.
//!
//! Each module is also a `[[test]]` target (see Cargo.toml) and keeps its
//! tests in a `#[cfg(test)]` module, so this library compiles to empty
//! modules and holds no shared utilities. `operator_chaos`, `enclave_chaos`
//! and `fault_scenarios` need no external services. `e2e_lifecycle` starts
//! Anvil and deploys contracts from `contracts/out`; its tests are ignored
//! unless run with `--ignored`.

pub mod e2e_lifecycle;
pub mod enclave_chaos;
pub mod fault_scenarios;
pub mod operator_chaos;
