// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/remainder/PoseidonSponge.sol";

/// @notice Cross-check PoseidonSponge outputs against the Rust sponge.
/// Expected values are the outputs of PoseidonSponge in crates/zkml-verifier/src/poseidon.rs
/// for the same absorb and squeeze calls; its test_cross_* tests check the same values.
contract PoseidonCrossCheckTest is Test {
    /// Test 1: squeeze with no absorb (just padding + permute from init state)
    function test_squeeze_no_absorb() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x140230d79a04f0bbdb0810e362cfd943e11c70de9b5978ae78532d0508f5d439);
    }

    /// Test 2: absorb(1), squeeze
    function test_absorb_1_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorb(s, 1);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x11b59b2a25b09e83a0565c77d56d22b06e1f08976f455c78d28fee1a8ebdd9dd);
    }

    /// Test 3: absorb(42), squeeze
    function test_absorb_42_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorb(s, 42);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x2294045aa6c16b1920a1fc2e0bbbce8d9f26c1c9f4bccc65830c63e4318c8f38);
    }

    /// Test 4: absorb(1), absorb(2), squeeze (triggers permute at rate boundary)
    function test_absorb_1_2_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorb(s, 1);
        PoseidonSponge.absorb(s, 2);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x2f09cecd4c83e5fb6d2e8b47816ae6f25e761689eef69952ddf98e89273d4d80);
    }

    /// Test 5: absorb(1), absorb(2), absorb(3), squeeze (rate overflow → permute, then more absorb)
    function test_absorb_1_2_3_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorb(s, 1);
        PoseidonSponge.absorb(s, 2);
        PoseidonSponge.absorb(s, 3);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x15fbbb5538ed972ffd9fe08c6dfb1a3a2f79a152b259cb836e832396d96c3206);
    }

    /// Test 6: squeeze, then squeeze again (double squeeze)
    function test_double_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorb(s, 99);
        uint256 result1 = PoseidonSponge.squeeze(s);
        uint256 result2 = PoseidonSponge.squeeze(s);
        assertEq(result1, 0x12c2ed9eacfae74b5b7bf67706ef11bd318b5171cbee83c22ab0a6f647c2d87c);
        assertEq(result2, 0x2d09ccf58cfb749f69a9b23b09987ab6913a5408ceb7e9e358b457c19d51aeb9);
    }

    /// Test 7: absorb a large field element
    function test_absorb_large() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        // Use Fq modulus - 1 as input
        uint256 large = 21888242871839275222246405745257275088696311157297823662689037894645226208582;
        PoseidonSponge.absorb(s, large);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x2e6a55fb23f60b6ad2d4100f78cdf4aff95fd3e58a654fcf9d4c47dc93844892);
    }

    /// Test 8: absorb pair then squeeze
    function test_absorb_pair_squeeze() public pure {
        PoseidonSponge.Sponge memory s = PoseidonSponge.init();
        PoseidonSponge.absorbPair(s, 100, 200);
        uint256 result = PoseidonSponge.squeeze(s);
        assertEq(result, 0x0c981642bd2f9e41ac5e44a991b2d9e5f67e12b4cbfd1e67189d7c1b13523cf2);
    }
}
