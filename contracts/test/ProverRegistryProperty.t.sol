// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/ProverRegistry.sol";
import {FuzzMockToken} from "./ProverRegistryFuzz.t.sol";

/// @notice Properties of ProverRegistry checked over random inputs: the slash rate cap holds for
///         every way a rate can be set, and a commit-reveal selection is only fulfilled while the
///         block hash its seed uses is available.
contract ProverRegistryPropertyTest is Test {
    /// @dev Mirrors ProverRegistry.MAX_SLASH_BASIS_POINTS (private there)
    uint256 internal constant MAX_SLASH_BPS = 5000;
    uint256 internal constant MIN_STAKE = 100 ether;

    event SelectionFulfilled(uint256 indexed requestId, address indexed prover, uint256 seed);

    FuzzMockToken internal token;

    function setUp() public {
        token = new FuzzMockToken();
    }

    function _deploy(uint256 slashBps) external returns (ProverRegistry) {
        return new ProverRegistry(address(token), MIN_STAKE, slashBps);
    }

    /// @notice The constructor and setSlashBasisPoints accept exactly the same rates, those up to the
    ///         cap, and a registry never holds a rate above the cap. One slash then takes at most
    ///         half of any stake.
    function testFuzz_slashRateCapSameForConstructorAndSetter(uint256 slashBps, uint256 stake) public {
        slashBps = bound(slashBps, 0, 4 * MAX_SLASH_BPS);
        stake = bound(stake, MIN_STAKE, 1e30);

        bool expected = slashBps <= MAX_SLASH_BPS;

        ProverRegistry deployed;
        bool constructed;
        try this._deploy(slashBps) returns (ProverRegistry r) {
            deployed = r;
            constructed = true;
        } catch (bytes memory reason) {
            assertEq(bytes4(reason), ProverRegistry.SlashBasisPointsTooHigh.selector, "constructor revert reason");
        }
        assertEq(constructed, expected, "constructor accepts exactly the rates up to the cap");

        ProverRegistry ref = new ProverRegistry(address(token), MIN_STAKE, 0);
        bool set;
        try ref.setSlashBasisPoints(slashBps) {
            set = true;
        } catch {}
        assertEq(set, constructed, "constructor and setter accept the same rates");

        if (!constructed) return;
        assertLe(deployed.slashBasisPoints(), MAX_SLASH_BPS, "stored rate within the cap");

        address prover = address(0xA11CE);
        token.mint(prover, stake);
        vm.startPrank(prover);
        token.approve(address(deployed), stake);
        deployed.register(stake, "http://p");
        vm.stopPrank();
        deployed.slash(prover, "fuzz");
        assertGe(deployed.getProver(prover).stake * 2, stake, "one slash takes at most half the stake");
    }

    /// @notice For any commit block, reveal offset and secret, fulfillProverSelection succeeds exactly
    ///         when blockhash(commit block + 1) is available under EVM rules (that block is in the
    ///         past and among the 256 most recent), and the seed it emits mixes the secret with that
    ///         hash. Outside the window the seed would use a zero hash known at commit time.
    function testFuzz_revealOnlyWhileSeedBlockhashAvailable(uint256 commitBlock, uint256 offset, bytes32 secret)
        public
    {
        commitBlock = bound(commitBlock, 1, 1e12);
        offset = bound(offset, 0, 600);

        ProverRegistry registry = new ProverRegistry(address(token), MIN_STAKE, 500);
        address prover = address(0xB0B);
        token.mint(prover, MIN_STAKE);
        vm.startPrank(prover);
        token.approve(address(registry), MIN_STAKE);
        registry.register(MIN_STAKE, "http://p");
        vm.stopPrank();

        vm.roll(commitBlock);
        uint256 requestId = registry.requestProverSelection(keccak256(abi.encodePacked(secret)));
        vm.roll(commitBlock + offset);

        uint256 seedBlock = commitBlock + 1;
        bool hashAvailable = seedBlock < block.number && block.number - seedBlock <= 256;

        vm.recordLogs();
        (bool ok, bytes memory ret) =
            address(registry).call(abi.encodeCall(ProverRegistry.fulfillProverSelection, (requestId, secret)));
        assertEq(ok, hashAvailable, "fulfilled exactly while blockhash(commit block + 1) is available");

        if (!ok) {
            bytes4 sel = bytes4(ret);
            assertTrue(
                sel == ProverRegistry.SameBlockReveal.selector || sel == ProverRegistry.RevealTooLate.selector,
                "revert reason names the window"
            );
            return;
        }

        Vm.Log[] memory logs = vm.getRecordedLogs();
        uint256 seed;
        bool found;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics[0] == SelectionFulfilled.selector) {
                seed = abi.decode(logs[i].data, (uint256));
                found = true;
            }
        }
        assertTrue(found, "SelectionFulfilled emitted");
        assertEq(seed, uint256(keccak256(abi.encodePacked(secret, blockhash(seedBlock)))), "seed uses the block hash");
    }
}
