// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/ExecutionEngine.sol";
import "../src/ProgramRegistry.sol";
import "../src/mocks/MockRiscZeroVerifier.sol";
import {Ownable} from "@openzeppelin/contracts/access/Ownable.sol";

contract ExecutionEngineFuzzTest is Test {
    ExecutionEngine public engine;
    ProgramRegistry public registry;
    MockRiscZeroVerifier public verifier;

    address public deployer = address(1);
    address public requester = address(2);
    address public prover = address(3);
    address public feeRecipient = address(4);

    bytes32 public imageId = bytes32(uint256(1));
    bytes32 public inputDigest = keccak256("test inputs");
    string public inputUrl = "ipfs://QmTest";

    function setUp() public {
        vm.startPrank(deployer);
        verifier = new MockRiscZeroVerifier();
        registry = new ProgramRegistry(deployer);
        engine = new ExecutionEngine(deployer, address(registry), address(verifier), feeRecipient);
        registry.registerProgram(imageId, "Test Program", "https://example.com/test.elf", bytes32(0));
        vm.stopPrank();

        vm.deal(requester, 100 ether);
        vm.deal(prover, 10 ether);
    }

    // ========================================================================
    // 1. testFuzz_requestExecution_tip
    //    Bound to [0, 10 ether]. Below MIN_TIP reverts; at or above succeeds.
    // ========================================================================

    function testFuzz_requestExecution_tip(uint256 tip) public {
        tip = bound(tip, 0, 10 ether);

        if (tip < engine.MIN_TIP()) {
            vm.prank(requester);
            vm.expectRevert(ExecutionEngine.InsufficientTip.selector);
            engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);
        } else {
            vm.prank(requester);
            uint256 requestId = engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);

            ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
            assertEq(req.tip, tip, "Stored tip must match sent value");
            assertEq(req.requester, requester, "Requester must be msg.sender");
            assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending), "Status must be Pending");
        }
    }

    // ========================================================================
    // 2. testFuzz_requestExecution_zeroImageId
    //    Bound tip >= MIN_TIP. bytes32(0) imageId always reverts ZeroImageId.
    // ========================================================================

    function testFuzz_requestExecution_zeroImageId(uint256 tip) public {
        tip = bound(tip, engine.MIN_TIP(), 10 ether);

        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ZeroImageId.selector);
        engine.requestExecution{value: tip}(bytes32(0), inputDigest, inputUrl, address(0), 3600, 0);
    }

    // ========================================================================
    // 3. testFuzz_cancelExecution_refund
    //    Bound tip to [MIN_TIP, 1 ether]. Request, cancel, verify full refund.
    // ========================================================================

    function testFuzz_cancelExecution_refund(uint256 tip) public {
        tip = bound(tip, engine.MIN_TIP(), 1 ether);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);

        uint256 balanceBefore = requester.balance;

        vm.prank(requester);
        engine.cancelExecution(requestId);

        uint256 balanceAfter = requester.balance;
        assertEq(balanceAfter - balanceBefore, tip, "Full tip must be refunded on cancel");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Cancelled), "Status must be Cancelled");
    }

    // ========================================================================
    // 4. testFuzz_claimExecution_nonExistent
    //    Claim random requestId -- should revert RequestNotFound.
    // ========================================================================

    function testFuzz_claimExecution_nonExistent(uint256 requestId) public {
        vm.prank(prover);
        vm.expectRevert(ExecutionEngine.RequestNotFound.selector);
        engine.claimExecution(requestId);
    }

    // ========================================================================
    // 5. testFuzz_protocolFee_bounds
    //    If feeBps > 1000, expect revert. Otherwise, success. Call as owner.
    // ========================================================================

    function testFuzz_protocolFee_bounds(uint256 feeBps) public {
        vm.prank(deployer);
        if (feeBps > 1000) {
            vm.expectRevert(ExecutionEngine.FeeTooHigh.selector);
            engine.setProtocolFee(feeBps);
        } else {
            engine.setProtocolFee(feeBps);
            assertEq(engine.protocolFeeBps(), feeBps, "Protocol fee must be updated");
        }
    }

    // ========================================================================
    // 6. testFuzz_protocolFee_nonOwner
    //    Non-owner (not deployer) always reverts OwnableUnauthorizedAccount.
    // ========================================================================

    function testFuzz_protocolFee_nonOwner(address caller, uint256 feeBps) public {
        vm.assume(caller != deployer);

        vm.prank(caller);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, caller));
        engine.setProtocolFee(feeBps);
    }

    // ========================================================================
    // 7. testFuzz_setFeeRecipient
    //    If recipient == address(0), revert ZeroAddress. Otherwise success.
    // ========================================================================

    function testFuzz_setFeeRecipient(address recipient) public {
        vm.prank(deployer);
        if (recipient == address(0)) {
            vm.expectRevert(ExecutionEngine.ZeroAddress.selector);
            engine.setFeeRecipient(recipient);
        } else {
            engine.setFeeRecipient(recipient);
            assertEq(engine.feeRecipient(), recipient, "Fee recipient must be updated");
        }
    }

    // ========================================================================
    // 8. testFuzz_cancelExecution_notRequester
    //    Anyone other than requester cannot cancel. Bound tip >= MIN_TIP.
    // ========================================================================

    function testFuzz_cancelExecution_notRequester(address caller, uint256 tip) public {
        vm.assume(caller != requester);
        tip = bound(tip, engine.MIN_TIP(), 1 ether);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);

        vm.prank(caller);
        vm.expectRevert(ExecutionEngine.NotRequester.selector);
        engine.cancelExecution(requestId);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending), "Status must still be Pending");
    }

    // ========================================================================
    // 9. testFuzz_calculatePayout_tipDecay
    //    Verify tip decay math: linear from maxTip to maxTip/2 over 30 min,
    //    then flat at maxTip/2. Payout must always be in [maxTip/2, maxTip].
    // ========================================================================

    function testFuzz_calculatePayout_tipDecay(uint256 tip, uint256 elapsed) public {
        tip = bound(tip, engine.MIN_TIP(), 10 ether);
        elapsed = bound(elapsed, 0, 2 hours);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);

        // Advance time
        vm.warp(block.timestamp + elapsed);

        uint256 payout = engine.getCurrentTip(requestId);

        // Payout must be in range [maxTip/2, maxTip]
        assertGe(payout, tip / 2, "Payout must never drop below maxTip/2");
        assertLe(payout, tip, "Payout must never exceed maxTip");

        // Before decay period: payout should be > maxTip/2
        if (elapsed < engine.TIP_DECAY_PERIOD()) {
            assertGt(payout, tip / 2, "Payout should be above floor before decay period ends");
        }
        // After decay period: payout should be exactly maxTip/2
        if (elapsed >= engine.TIP_DECAY_PERIOD()) {
            assertEq(payout, tip / 2, "Payout should be exactly maxTip/2 after decay period");
        }
    }

    // ========================================================================
    // 10. testFuzz_feeSplit_invariant
    //     Request, wait a fuzzed time inside the decay window, claim, submit.
    //     Prover gets payout - fee and the fee recipient gets fee, where
    //     payout is the decayed tip and fee = payout * feeBps / 10000.
    // ========================================================================

    function testFuzz_feeSplit_invariant(uint256 tip, uint256 feeBps, uint256 elapsed) public {
        tip = bound(tip, engine.MIN_TIP(), 10 ether);
        feeBps = bound(feeBps, 0, 1000); // MAX_FEE_BPS
        elapsed = bound(elapsed, 0, engine.TIP_DECAY_PERIOD() - 1);

        vm.prank(deployer);
        engine.setProtocolFee(feeBps);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), 3600, 0);

        vm.warp(block.timestamp + elapsed);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Linear decay from tip to tip/2 over TIP_DECAY_PERIOD
        uint256 payout = tip - (tip * elapsed) / (engine.TIP_DECAY_PERIOD() * 2);
        uint256 fee = (payout * feeBps) / 10000;

        uint256 proverBalanceBefore = prover.balance;
        uint256 feeRecipientBalanceBefore = feeRecipient.balance;

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        uint256 proverReceived = prover.balance - proverBalanceBefore;
        uint256 feeReceived = feeRecipient.balance - feeRecipientBalanceBefore;

        assertEq(feeReceived, fee, "Fee recipient must get payout * feeBps / 10000");
        assertEq(proverReceived, payout - fee, "Prover must get payout - fee");
        assertEq(proverReceived + feeReceived, payout, "Prover + fee recipient must equal the decayed payout");

        (, uint256 earnings) = engine.getProverStats(prover);
        assertEq(earnings, payout - fee, "Prover earnings must match the amount paid");
    }

    // ========================================================================
    // 11. testFuzz_requestExecution_expirationBounds
    //     Fuzz expiration. Below MIN or above MAX reverts.
    // ========================================================================

    function testFuzz_requestExecution_expirationBounds(uint256 expiration) public {
        expiration = bound(expiration, 0, 60 days);
        uint256 tip = engine.MIN_TIP();

        vm.prank(requester);
        if (expiration > 0 && expiration < engine.MIN_EXPIRATION()) {
            vm.expectRevert(ExecutionEngine.ExpirationTooShort.selector);
            engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), expiration, 0);
        } else if (expiration > engine.MAX_EXPIRATION()) {
            vm.expectRevert(ExecutionEngine.ExpirationTooLong.selector);
            engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), expiration, 0);
        } else {
            uint256 requestId =
                engine.requestExecution{value: tip}(imageId, inputDigest, inputUrl, address(0), expiration, 0);
            ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
            assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
        }
    }
}
