# Vendored: Remainder `shared-types`

This is the `shared_types` crate of
[worldcoin/Remainder_CE](https://github.com/worldcoin/Remainder_CE) at commit
`c7ffef1f7d5f26984e497d4d3360a665b7f56ed6` (the revision the other Remainder
crates in `../../Cargo.toml` are pinned to), with the changes below. Licenses:
`LICENSE-APACHE` and `LICENSE-MIT`, copied from that repository.

`examples/xgboost-remainder/Cargo.toml` replaces the upstream crate with this
copy through `[patch."https://github.com/worldcoin/Remainder_CE.git"]`, so
`frontend`, `remainder`, `hyrax` and `ligero` all use it.

## Changes from upstream

They change how commitments are computed, not what they are: the results are
the same group elements, so proofs and verification are unchanged. Two public
items change for other users of the crate: `PrimeOrderCurve` gains the required
method `ct_select`, and `scalar_mult_pippenger` runs its windows in parallel
for every caller.

1. `src/pedersen.rs`: fixed-base tables (4-bit windows) for the blinding
   generator and the first 16 message generators, built on first use. The
   blinding factor is multiplied with the table, and vectors of up to 16 values
   are committed with the tables instead of Pippenger. Each table lookup reads
   every entry of its window through a constant-time select, because blinding
   factors are secret.
2. `src/curves.rs`: `PrimeOrderCurve::ct_select` (constant-time select), used
   by those lookups; implemented for BN254 with `subtle`.
3. `src/utils/pippengers.rs`: the windows of an MSM of 16 or more points are
   computed in parallel with rayon.
4. `src/pedersen/tests.rs`: tests (`vendored_changes`) that compare the new
   code paths with plain scalar multiplication.

On a 64-tree, depth-6 model (a 15-core Apple silicon Mac) a proof with
self-verification went from 12.1 s to 8.0 s.

## Updating

When the Remainder revision changes, copy the new upstream `shared_types` here,
reapply the changes above (a diff against the upstream directory shows them),
and run `cargo test --manifest-path examples/xgboost-remainder/Cargo.toml -p
shared-types` (CI runs it too; `vendored_changes` are the tests of the changes). To drop the
copy, remove the `[patch]` section and this directory.
