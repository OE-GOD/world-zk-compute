//! Property tests: each statement is checked over many generated inputs, next
//! to the single-case regression tests in the modules.

use alloy::primitives::B256;
use proptest::prelude::*;
use world_zk_sdk::gas_estimation::estimate_input_groups;
use world_zk_sdk::{is_retryable, TransactionReverted};

/// Words that contain no transient-failure phrase, no digits and no "reverted".
fn filler() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec![
            "gas", "account", "hash", "unknown", "value", "block", "nonce", "call", "data", ":",
            "(", ")", ",", "-", "=", "/",
        ]),
        0..6,
    )
    .prop_map(|words| words.join(" "))
}

/// A phrase `is_retryable` treats as transient when it stands alone.
fn transient_phrase() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "connection refused",
        "connection reset by peer",
        "operation timed out",
        "request timeout",
        "broken pipe",
        "unexpected eof",
        "too many requests",
        "rate limit exceeded",
        "http error 429",
        "status 500",
        "502 bad gateway",
        "503 service unavailable",
        "(504)",
    ])
    .prop_map(String::from)
}

const STATUS_CODES: [&str; 5] = ["429", "500", "502", "503", "504"];

fn mixed_case(s: String, flips: Vec<bool>) -> String {
    s.chars()
        .zip(flips.into_iter().chain(std::iter::repeat(false)))
        .map(|(c, up)| if up { c.to_ascii_uppercase() } else { c })
        .collect()
}

proptest! {
    /// A status code inside a longer number or hex string (gas, address, hash)
    /// is not an HTTP status.
    #[test]
    fn status_code_inside_a_longer_token_is_not_retryable(
        before in filler(),
        after in filler(),
        prefix in "[0-9a-fA-F]{1,8}",
        suffix in "[0-9a-fA-F]{0,8}",
        code in prop::sample::select(STATUS_CODES.to_vec()),
        prefix_side in any::<bool>(),
    ) {
        // The code touches at least one hex digit on one side.
        let token = if prefix_side {
            format!("{prefix}{code}{suffix}")
        } else {
            format!("{suffix}{code}{prefix}")
        };
        let msg = format!("{before} 0x{token} {after}");
        prop_assert!(!is_retryable(&anyhow::anyhow!("{msg}")), "{msg}");
    }

    /// A revert is never retryable, whatever transient-looking text comes with it.
    #[test]
    fn revert_is_never_retryable(
        before in filler(),
        transient in transient_phrase(),
        revert in prop::sample::select(vec!["execution reverted", "reverted", "Execution Reverted"]),
        revert_first in any::<bool>(),
        flips in prop::collection::vec(any::<bool>(), 0..40),
    ) {
        let msg = if revert_first {
            format!("{before} {revert}: {transient}")
        } else {
            format!("{transient} {before} {revert}")
        };
        let msg = mixed_case(msg, flips);
        prop_assert!(!is_retryable(&anyhow::anyhow!("{msg}")), "{msg}");
    }

    /// A transient root cause is found under any number of context layers.
    #[test]
    fn transient_cause_is_found_under_contexts(
        transient in transient_phrase(),
        contexts in prop::collection::vec(filler(), 1..4),
    ) {
        let mut err = anyhow::anyhow!("{transient}");
        for ctx in contexts {
            err = err.context(format!("while doing {ctx}"));
        }
        prop_assert!(is_retryable(&err), "{err:#}");
    }

    /// A mined-and-reverted transaction is never retryable, whatever its block
    /// number, also under contexts and after being turned into a string.
    #[test]
    fn transaction_reverted_is_never_retryable(
        hash in any::<[u8; 32]>(),
        block_number in prop_oneof![
            prop::sample::select(vec![429u64, 500, 502, 503, 504]).prop_map(Some),
            any::<u64>().prop_map(Some),
            Just(None),
        ],
        gas_used in prop_oneof![
            prop::sample::select(vec![429u64, 500, 502, 503, 504]),
            any::<u64>(),
        ],
        contexts in prop::collection::vec(filler(), 0..3),
    ) {
        let reverted = TransactionReverted {
            transaction_hash: B256::from(hash),
            block_number,
            gas_used,
        };
        let as_text = reverted.to_string();
        let mut err = anyhow::Error::from(reverted);
        for ctx in &contexts {
            err = err.context(format!("finalizing {ctx}"));
        }
        prop_assert!(!is_retryable(&err), "{err:#}");
        prop_assert!(!is_retryable(&anyhow::anyhow!("finalize failed: {as_text}")), "{as_text}");
    }

    /// estimate_input_groups is ceil(2n / 5) for every u32, without overflow.
    #[test]
    fn input_groups_is_two_fifths_rounded_up(n in prop_oneof![
        any::<u32>(),
        (u32::MAX / 2 - 4)..=u32::MAX,
    ]) {
        let expected = (u128::from(n) * 2).div_ceil(5);
        prop_assert_eq!(u128::from(estimate_input_groups(n)), expected);
    }
}
