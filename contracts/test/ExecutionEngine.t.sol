// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/ExecutionEngine.sol";
import "../src/ProgramRegistry.sol";
import "../src/mocks/MockRiscZeroVerifier.sol";
import "../src/ProverReputation.sol";
import {IProofVerifier} from "../src/IProofVerifier.sol";
import {IRiscZeroVerifier, Receipt} from "risc0-ethereum/IRiscZeroVerifier.sol";
import {Ownable} from "@openzeppelin/contracts/access/Ownable.sol";
import {Pausable} from "@openzeppelin/contracts/utils/Pausable.sol";

/// @notice RISC Zero verifier that rejects every proof
contract RejectingRiscZeroVerifier is IRiscZeroVerifier {
    error ProofRejected();

    function verify(bytes calldata, bytes32, bytes32) external pure override {
        revert ProofRejected();
    }

    function verifyIntegrity(Receipt calldata) external pure override {
        revert ProofRejected();
    }
}

/// @notice Program-specific verifier that rejects every proof
contract RejectingProofVerifier is IProofVerifier {
    error ProofRejected();

    function verify(bytes calldata, bytes32, bytes calldata) external pure override {
        revert ProofRejected();
    }

    function proofSystem() external pure override returns (string memory) {
        return "rejecting-mock";
    }
}

contract MockCallback is IExecutionCallback {
    uint256 public lastRequestId;
    bytes32 public lastImageId;
    bytes public lastJournal;

    function onExecutionComplete(uint256 requestId, bytes32 imageId, bytes calldata journal) external {
        lastRequestId = requestId;
        lastImageId = imageId;
        lastJournal = journal;
    }
}

/// @notice Mock callback that always reverts with a reason string
contract RevertingCallback is IExecutionCallback {
    function onExecutionComplete(uint256, bytes32, bytes calldata) external pure {
        revert("callback failed intentionally");
    }
}

/// @notice Mock callback that reverts with a custom error
contract CustomErrorCallback is IExecutionCallback {
    error CustomCallbackError(uint256 code);

    function onExecutionComplete(uint256, bytes32, bytes calldata) external pure {
        revert CustomCallbackError(42);
    }
}

/// @notice Mock callback that reverts with no data (empty revert)
contract EmptyRevertCallback is IExecutionCallback {
    function onExecutionComplete(uint256, bytes32, bytes calldata) external pure {
        revert();
    }
}

contract ExecutionEngineTest is Test {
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

    // Re-declare events for vm.expectEmit usage in tests
    event Paused(address account);
    event Unpaused(address account);
    event CallbackFailed(uint256 indexed requestId, address indexed callbackContract, bytes reason);

    function setUp() public {
        vm.startPrank(deployer);

        // Deploy contracts
        verifier = new MockRiscZeroVerifier();
        registry = new ProgramRegistry(deployer);
        engine = new ExecutionEngine(deployer, address(registry), address(verifier), feeRecipient);

        // Register a test program
        registry.registerProgram(imageId, "Test Program", "https://example.com/test.elf", bytes32(0));

        vm.stopPrank();

        // Fund accounts
        vm.deal(requester, 10 ether);
        vm.deal(prover, 1 ether);
    }

    // ========================================================================
    // REQUEST TESTS
    // ========================================================================

    function testRequestExecution() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        assertEq(requestId, 1);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.requester, requester);
        assertEq(req.imageId, imageId);
        assertEq(req.inputDigest, inputDigest);
        assertEq(req.tip, 0.1 ether);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
    }

    function testRequestExecutionInsufficientTip() public {
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.InsufficientTip.selector);
        engine.requestExecution{value: 0.00001 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
    }

    function testRequestExecutionInactiveProgram() public {
        bytes32 fakeImageId = bytes32(uint256(999));

        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ProgramNotActive.selector);
        engine.requestExecution{value: 0.1 ether}(fakeImageId, inputDigest, inputUrl, address(0), 3600);
    }

    function testCancelExecution() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        uint256 balanceBefore = requester.balance;

        vm.prank(requester);
        engine.cancelExecution(requestId);

        uint256 balanceAfter = requester.balance;
        assertEq(balanceAfter - balanceBefore, 0.1 ether);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Cancelled));
    }

    // ========================================================================
    // CLAIM TESTS
    // ========================================================================

    function testClaimExecution() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.claimedBy, prover);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
    }

    function testClaimExecutionExpiredRequest() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // Fast forward past expiration
        vm.warp(block.timestamp + 3601);

        vm.prank(prover);
        vm.expectRevert(ExecutionEngine.RequestExpired.selector);
        engine.claimExecution(requestId);
    }

    function testReclaimAfterDeadline() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // First prover claims
        vm.prank(prover);
        engine.claimExecution(requestId);

        // Fast forward past claim deadline (10 minutes)
        vm.warp(block.timestamp + 601);

        // Second prover can reclaim
        address prover2 = address(5);
        vm.prank(prover2);
        engine.claimExecution(requestId);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.claimedBy, prover2);
    }

    // ========================================================================
    // PROOF SUBMISSION TESTS
    // ========================================================================

    function testSubmitProof() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        bytes memory seal = hex"deadbeef";
        bytes memory journal = hex"cafebabe";

        uint256 proverBalanceBefore = prover.balance;
        uint256 feeRecipientBalanceBefore = feeRecipient.balance;

        vm.prank(prover);
        engine.submitProof(requestId, seal, journal);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));

        // Check prover got paid (minus 2.5% fee)
        uint256 expectedPayout = 0.1 ether * 9750 / 10000; // 97.5%
        uint256 expectedFee = 0.1 ether * 250 / 10000; // 2.5%

        assertApproxEqAbs(prover.balance - proverBalanceBefore, expectedPayout, 0.001 ether);
        assertApproxEqAbs(feeRecipient.balance - feeRecipientBalanceBefore, expectedFee, 0.001 ether);
    }

    function testSubmitProofNotClaimant() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        address attacker = address(6);
        vm.prank(attacker);
        vm.expectRevert(ExecutionEngine.NotClaimant.selector);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");
    }

    function testSubmitProofAfterDeadline() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Fast forward past claim deadline
        vm.warp(block.timestamp + 601);

        vm.prank(prover);
        vm.expectRevert(ExecutionEngine.ClaimDeadlinePassed.selector);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");
    }

    /// @notice Default path: program has no custom verifier, so the engine's RISC Zero verifier decides
    function test_submitProof_reverts_when_default_verifier_rejects() public {
        RejectingRiscZeroVerifier rejecting = new RejectingRiscZeroVerifier();
        ExecutionEngine rejectingEngine =
            new ExecutionEngine(deployer, address(registry), address(rejecting), feeRecipient);

        vm.prank(requester);
        uint256 requestId =
            rejectingEngine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        rejectingEngine.claimExecution(requestId);

        uint256 proverBalanceBefore = prover.balance;
        uint256 feeRecipientBalanceBefore = feeRecipient.balance;

        vm.prank(prover);
        vm.expectRevert(RejectingRiscZeroVerifier.ProofRejected.selector);
        rejectingEngine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = rejectingEngine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        assertEq(req.claimedBy, prover);
        assertEq(prover.balance, proverBalanceBefore, "prover balance changed");
        assertEq(feeRecipient.balance, feeRecipientBalanceBefore, "fee recipient balance changed");
        (uint256 completed, uint256 earnings) = rejectingEngine.getProverStats(prover);
        assertEq(completed, 0);
        assertEq(earnings, 0);
    }

    /// @notice Custom path: program registered with its own verifier, which decides
    function test_submitProof_reverts_when_custom_verifier_rejects() public {
        RejectingProofVerifier rejecting = new RejectingProofVerifier();
        bytes32 customImageId = bytes32(uint256(2));

        vm.prank(deployer);
        registry.registerProgramWithVerifier(
            customImageId,
            "Rejecting Program",
            "https://example.com/reject.elf",
            bytes32(0),
            address(rejecting),
            "rejecting-mock"
        );

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(customImageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        uint256 proverBalanceBefore = prover.balance;
        uint256 feeRecipientBalanceBefore = feeRecipient.balance;

        vm.prank(prover);
        vm.expectRevert(RejectingProofVerifier.ProofRejected.selector);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        assertEq(req.claimedBy, prover);
        assertEq(prover.balance, proverBalanceBefore, "prover balance changed");
        assertEq(feeRecipient.balance, feeRecipientBalanceBefore, "fee recipient balance changed");
        (uint256 completed, uint256 earnings) = engine.getProverStats(prover);
        assertEq(completed, 0);
        assertEq(earnings, 0);
    }

    // ========================================================================
    // TIP DECAY TESTS
    // ========================================================================

    function testTipDecay() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // At t=0, tip should be max
        uint256 tip0 = engine.getCurrentTip(requestId);
        assertEq(tip0, 0.1 ether);

        // At t=15 minutes, tip should be ~75%
        vm.warp(block.timestamp + 15 minutes);
        uint256 tip15 = engine.getCurrentTip(requestId);
        assertApproxEqAbs(tip15, 0.075 ether, 0.001 ether);

        // At t=30+ minutes, tip should be at floor (50%)
        vm.warp(block.timestamp + 30 minutes);
        uint256 tip30 = engine.getCurrentTip(requestId);
        assertEq(tip30, 0.05 ether);
    }

    // ========================================================================
    // PROVER STATS TESTS
    // ========================================================================

    function testProverStats() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        (uint256 completed, uint256 earnings) = engine.getProverStats(prover);
        assertEq(completed, 1);
        assertGt(earnings, 0);
    }

    // ========================================================================
    // VIEW FUNCTION TESTS
    // ========================================================================

    function testGetPendingRequests() public {
        // Create 3 requests
        vm.startPrank(requester);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
        vm.stopPrank();

        uint256[] memory pending = engine.getPendingRequests(0, 10);
        assertEq(pending.length, 3);
    }

    // ========================================================================
    // PACKED STRUCT LAYOUT TESTS
    // ========================================================================

    /// @dev Storage slot of the `requests` mapping (forge inspect ExecutionEngine storageLayout)
    uint256 internal constant REQUESTS_SLOT = 4;

    /// @dev Raw storage word `offset` of request `requestId` in the `requests` mapping
    function _loadRequestSlot(uint256 requestId, uint256 offset) internal view returns (bytes32) {
        bytes32 base = keccak256(abi.encode(requestId, REQUESTS_SLOT));
        return vm.load(address(engine), bytes32(uint256(base) + offset));
    }

    /// @dev Expected word for address(20) + uint48(6) + uint48(6), packed from the low bytes
    function _packAddrTwoUint48(address a, uint256 x, uint256 y) internal pure returns (bytes32) {
        return bytes32(uint256(uint160(a)) | (x << 160) | (y << 208));
    }

    /// @dev Expected word for address(20) + RequestStatus(1), packed from the low bytes
    function _packAddrStatus(address a, ExecutionEngine.RequestStatus status) internal pure returns (bytes32) {
        return bytes32(uint256(uint160(a)) | (uint256(status) << 160));
    }

    function testPackedStructFieldsAfterRequest() public {
        vm.warp(1000);

        address callback = address(0xBEEF);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(
            imageId,
            inputDigest,
            inputUrl,
            callback,
            7200 // 2h expiration
        );

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);

        // Slot 0
        assertEq(req.id, 1);
        // Slot 1
        assertEq(req.imageId, imageId);
        // Slot 2
        assertEq(req.inputDigest, inputDigest);
        // Slot 3 (packed: requester + createdAt + expiresAt)
        assertEq(req.requester, requester);
        assertEq(req.createdAt, 1000);
        assertEq(req.expiresAt, 1000 + 7200);
        // Slot 4 (packed: callbackContract + status)
        assertEq(req.callbackContract, callback);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
        // Slot 5 (packed: claimedBy + claimedAt + claimDeadline)
        assertEq(req.claimedBy, address(0));
        assertEq(req.claimedAt, 0);
        assertEq(req.claimDeadline, 0);
        // Slot 6
        assertEq(req.tip, 0.1 ether);
        // Slot 7
        assertEq(req.maxTip, 0.1 ether);

        // Raw storage: 8 slots, packed as above
        assertEq(uint256(_loadRequestSlot(requestId, 0)), 1, "slot 0");
        assertEq(_loadRequestSlot(requestId, 1), imageId, "slot 1");
        assertEq(_loadRequestSlot(requestId, 2), inputDigest, "slot 2");
        assertEq(_loadRequestSlot(requestId, 3), _packAddrTwoUint48(requester, 1000, 1000 + 7200), "slot 3");
        assertEq(
            _loadRequestSlot(requestId, 4), _packAddrStatus(callback, ExecutionEngine.RequestStatus.Pending), "slot 4"
        );
        assertEq(_loadRequestSlot(requestId, 5), bytes32(0), "slot 5");
        assertEq(uint256(_loadRequestSlot(requestId, 6)), 0.1 ether, "slot 6");
        assertEq(uint256(_loadRequestSlot(requestId, 7)), 0.1 ether, "slot 7");
        assertEq(_loadRequestSlot(requestId, 8), bytes32(0), "slot 8 must be unused");
    }

    function testPackedStructFieldsAfterClaim() public {
        vm.warp(2000);

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.warp(2100);
        vm.prank(prover);
        engine.claimExecution(requestId);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);

        // Slot 3 unchanged from request
        assertEq(req.requester, requester);
        assertEq(req.createdAt, 2000);
        assertEq(req.expiresAt, 2000 + 3600);
        // Slot 4 status updated
        assertEq(req.callbackContract, address(0));
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        // Slot 5 fully populated
        assertEq(req.claimedBy, prover);
        assertEq(req.claimedAt, 2100);
        assertEq(req.claimDeadline, 2100 + 600); // CLAIM_WINDOW = 10 min

        // Raw storage
        assertEq(_loadRequestSlot(requestId, 3), _packAddrTwoUint48(requester, 2000, 2000 + 3600), "slot 3");
        assertEq(
            _loadRequestSlot(requestId, 4), _packAddrStatus(address(0), ExecutionEngine.RequestStatus.Claimed), "slot 4"
        );
        assertEq(_loadRequestSlot(requestId, 5), _packAddrTwoUint48(prover, 2100, 2100 + 600), "slot 5");
    }

    function testPackedStructFieldsAfterSubmitProof() public {
        MockCallback callback = new MockCallback();

        vm.warp(3000);
        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(callback), 3600);

        vm.warp(3100);
        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.warp(3200);
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);

        // Slot 3 unchanged
        assertEq(req.requester, requester);
        assertEq(req.createdAt, 3000);
        assertEq(req.expiresAt, 3000 + 3600);
        // Slot 4: status updated to Completed, callback intact
        assertEq(req.callbackContract, address(callback));
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
        // Slot 5 unchanged from claim
        assertEq(req.claimedBy, prover);
        assertEq(req.claimedAt, 3100);
        assertEq(req.claimDeadline, 3100 + 600);

        // Raw storage
        assertEq(_loadRequestSlot(requestId, 3), _packAddrTwoUint48(requester, 3000, 3000 + 3600), "slot 3");
        assertEq(
            _loadRequestSlot(requestId, 4),
            _packAddrStatus(address(callback), ExecutionEngine.RequestStatus.Completed),
            "slot 4"
        );
        assertEq(_loadRequestSlot(requestId, 5), _packAddrTwoUint48(prover, 3100, 3100 + 600), "slot 5");
    }

    function testUint48MaxTimestamp() public {
        uint48 nearMax = type(uint48).max - 3600;
        vm.warp(uint256(nearMax));

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.createdAt, nearMax);
        assertEq(req.expiresAt, nearMax + 3600);

        vm.warp(uint256(nearMax) + 100);
        vm.prank(prover);
        engine.claimExecution(requestId);

        req = engine.getRequest(requestId);
        assertEq(req.claimedAt, nearMax + 100);
        assertEq(req.claimDeadline, nearMax + 100 + 600);

        // Raw storage: the uint48 fields stay in their packed slots
        assertEq(
            _loadRequestSlot(requestId, 3),
            _packAddrTwoUint48(requester, uint256(nearMax), uint256(nearMax) + 3600),
            "slot 3"
        );
        assertEq(
            _loadRequestSlot(requestId, 5),
            _packAddrTwoUint48(prover, uint256(nearMax) + 100, uint256(nearMax) + 100 + 600),
            "slot 5"
        );
    }

    function testStatusEnumPacksWithCallbackAddress() public {
        MockCallback callback = new MockCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(callback), 3600);

        // Pending: callback intact
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.callbackContract, address(callback));
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
        assertEq(
            _loadRequestSlot(requestId, 4), _packAddrStatus(address(callback), ExecutionEngine.RequestStatus.Pending)
        );

        // Claimed: callback still intact
        vm.prank(prover);
        engine.claimExecution(requestId);
        req = engine.getRequest(requestId);
        assertEq(req.callbackContract, address(callback));
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        assertEq(
            _loadRequestSlot(requestId, 4), _packAddrStatus(address(callback), ExecutionEngine.RequestStatus.Claimed)
        );

        // Completed: callback still intact
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");
        req = engine.getRequest(requestId);
        assertEq(req.callbackContract, address(callback));
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
        assertEq(
            _loadRequestSlot(requestId, 4), _packAddrStatus(address(callback), ExecutionEngine.RequestStatus.Completed)
        );
    }

    function testInputUrlEmittedNotStored() public {
        string memory testInputUrl = "ipfs://QmTestInputData12345";

        vm.recordLogs();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, testInputUrl, address(0), 3600);

        Vm.Log[] memory logs = vm.getRecordedLogs();

        // Find the ExecutionRequested event
        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (
                logs[i].topics[0]
                    == keccak256("ExecutionRequested(uint256,address,bytes32,bytes32,string,uint8,uint256,uint256)")
            ) {
                (bytes32 evInputDigest, string memory evInputUrl, uint8 evInputType, uint256 evTip,) =
                    abi.decode(logs[i].data, (bytes32, string, uint8, uint256, uint256));
                assertEq(evInputUrl, testInputUrl);
                assertEq(evInputDigest, inputDigest);
                assertEq(evInputType, 0);
                assertEq(evTip, 0.1 ether);
                found = true;
                break;
            }
        }
        assertTrue(found, "ExecutionRequested event not found");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.id, requestId);
    }

    function testPrivateInputRequestEmitsInputType1() public {
        vm.recordLogs();

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(
            imageId, inputDigest, "https://auth.example.com/inputs", address(0), 3600, 1
        );

        Vm.Log[] memory logs = vm.getRecordedLogs();

        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (
                logs[i].topics[0]
                    == keccak256("ExecutionRequested(uint256,address,bytes32,bytes32,string,uint8,uint256,uint256)")
            ) {
                (,, uint8 evInputType,,) = abi.decode(logs[i].data, (bytes32, string, uint8, uint256, uint256));
                assertEq(evInputType, 1);
                found = true;
                break;
            }
        }
        assertTrue(found, "ExecutionRequested event not found");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.id, requestId);
        assertEq(req.tip, 0.1 ether);
    }

    function testBackwardCompatibleOverloadEmitsInputType0() public {
        vm.recordLogs();

        vm.prank(requester);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        Vm.Log[] memory logs = vm.getRecordedLogs();

        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (
                logs[i].topics[0]
                    == keccak256("ExecutionRequested(uint256,address,bytes32,bytes32,string,uint8,uint256,uint256)")
            ) {
                (,, uint8 evInputType,,) = abi.decode(logs[i].data, (bytes32, string, uint8, uint256, uint256));
                assertEq(evInputType, 0);
                found = true;
                break;
            }
        }
        assertTrue(found, "ExecutionRequested event not found");
    }

    function testMultipleRequestsIsolation() public {
        address callback1 = address(0xAAAA);
        address callback2 = address(0xBBBB);

        vm.warp(5000);
        vm.prank(requester);
        uint256 id1 = engine.requestExecution{value: 0.2 ether}(imageId, inputDigest, inputUrl, callback1, 3600);

        vm.warp(6000);
        vm.prank(requester);
        uint256 id2 = engine.requestExecution{value: 0.3 ether}(imageId, inputDigest, inputUrl, callback2, 7200);

        ExecutionEngine.ExecutionRequest memory req1 = engine.getRequest(id1);
        ExecutionEngine.ExecutionRequest memory req2 = engine.getRequest(id2);

        assertEq(req1.createdAt, 5000);
        assertEq(req1.expiresAt, 5000 + 3600);
        assertEq(req1.tip, 0.2 ether);
        assertEq(req1.callbackContract, callback1);

        assertEq(req2.createdAt, 6000);
        assertEq(req2.expiresAt, 6000 + 7200);
        assertEq(req2.tip, 0.3 ether);
        assertEq(req2.callbackContract, callback2);

        vm.warp(6100);
        vm.prank(prover);
        engine.claimExecution(id1);

        req1 = engine.getRequest(id1);
        req2 = engine.getRequest(id2);

        assertEq(uint256(req1.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        assertEq(req1.claimedBy, prover);
        assertEq(req1.claimedAt, 6100);

        assertEq(uint256(req2.status), uint256(ExecutionEngine.RequestStatus.Pending));
        assertEq(req2.claimedBy, address(0));
        assertEq(req2.claimedAt, 0);
        assertEq(req2.createdAt, 6000);
        assertEq(req2.tip, 0.3 ether);
        assertEq(req2.callbackContract, callback2);
    }

    // ========================================================================
    // OWNABLE2STEP TESTS
    // ========================================================================

    function testOwnerIsDeployer() public view {
        assertEq(engine.owner(), deployer);
    }

    function testTransferOwnership2Step() public {
        address newOwner = address(0xABCD);

        // Step 1: current owner initiates transfer
        vm.prank(deployer);
        engine.transferOwnership(newOwner);

        // Owner has NOT changed yet
        assertEq(engine.owner(), deployer);
        assertEq(engine.pendingOwner(), newOwner);

        // Step 2: new owner accepts
        vm.prank(newOwner);
        engine.acceptOwnership();

        // Now ownership has transferred
        assertEq(engine.owner(), newOwner);
        assertEq(engine.pendingOwner(), address(0));
    }

    function testTransferOwnershipRevertsForNonOwner() public {
        address attacker = address(0xBAD);
        vm.prank(attacker);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, attacker));
        engine.transferOwnership(address(0xABCD));
    }

    function testAcceptOwnershipRevertsForNonPendingOwner() public {
        address newOwner = address(0xABCD);
        address attacker = address(0xBAD);

        vm.prank(deployer);
        engine.transferOwnership(newOwner);

        vm.prank(attacker);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, attacker));
        engine.acceptOwnership();
    }

    function testNewOwnerCanCallAdminFunctions() public {
        address newOwner = address(0xABCD);

        // Transfer ownership
        vm.prank(deployer);
        engine.transferOwnership(newOwner);
        vm.prank(newOwner);
        engine.acceptOwnership();

        // Old owner can NOT call admin functions
        vm.prank(deployer);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, deployer));
        engine.setProtocolFee(100);

        // New owner CAN call admin functions
        vm.prank(newOwner);
        engine.setProtocolFee(100);
        assertEq(engine.protocolFeeBps(), 100);
    }

    // ========================================================================
    // PAUSABLE TESTS
    // ========================================================================

    function testPauseAndUnpause() public {
        vm.prank(deployer);
        engine.pause();
        assertTrue(engine.paused());

        vm.prank(deployer);
        engine.unpause();
        assertFalse(engine.paused());
    }

    function testPausedClaimExecutionReverts() public {
        // Create request before pausing
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(deployer);
        engine.pause();

        vm.prank(prover);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.claimExecution(requestId);
    }

    function testPausedSubmitProofReverts() public {
        // Create request and claim before pausing
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.prank(deployer);
        engine.pause();

        vm.prank(prover);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");
    }

    function testCancelExecutionWorksWhilePaused() public {
        // Create request before pausing
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(deployer);
        engine.pause();

        // Cancel should still work -- users must always be able to recover funds
        uint256 balanceBefore = requester.balance;
        vm.prank(requester);
        engine.cancelExecution(requestId);

        uint256 balanceAfter = requester.balance;
        assertEq(balanceAfter - balanceBefore, 0.1 ether);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Cancelled));
    }

    function testUnpauseRestoresNormalOperation() public {
        vm.prank(deployer);
        engine.pause();

        vm.prank(deployer);
        engine.unpause();

        // Request should work again after unpause
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
        assertEq(requestId, 1);
    }

    // ========================================================================
    // INPUT VALIDATION TESTS
    // ========================================================================

    function testZeroImageIdReverts() public {
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ZeroImageId.selector);
        engine.requestExecution{value: 0.1 ether}(bytes32(0), inputDigest, inputUrl, address(0), 3600);
    }

    function testZeroImageIdRevertsWithInputType() public {
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ZeroImageId.selector);
        engine.requestExecution{value: 0.1 ether}(bytes32(0), inputDigest, inputUrl, address(0), 3600, 1);
    }

    // ========================================================================
    // ADMIN FUNCTION TESTS (onlyOwner via Ownable2Step)
    // ========================================================================

    function testSetProtocolFeeByOwner() public {
        vm.prank(deployer);
        engine.setProtocolFee(500);
        assertEq(engine.protocolFeeBps(), 500);
    }

    function testSetProtocolFeeRevertsForNonOwner() public {
        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.setProtocolFee(500);
    }

    function testSetProtocolFeeTooHighReverts() public {
        vm.prank(deployer);
        vm.expectRevert(ExecutionEngine.FeeTooHigh.selector);
        engine.setProtocolFee(1001);
    }

    function testSetProtocolFeeEmitsEvent() public {
        vm.recordLogs();
        vm.prank(deployer);
        engine.setProtocolFee(500);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics[0] == keccak256("ProtocolFeeUpdated(uint256,uint256)")) {
                (uint256 oldFee, uint256 newFee) = abi.decode(logs[i].data, (uint256, uint256));
                assertEq(oldFee, 250);
                assertEq(newFee, 500);
                found = true;
                break;
            }
        }
        assertTrue(found, "ProtocolFeeUpdated event not found");
    }

    function testSetFeeRecipientByOwner() public {
        address newRecipient = address(0xFEE);
        vm.prank(deployer);
        engine.setFeeRecipient(newRecipient);
        assertEq(engine.feeRecipient(), newRecipient);
    }

    function testSetFeeRecipientRevertsForNonOwner() public {
        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.setFeeRecipient(address(0xFEE));
    }

    function testSetFeeRecipientZeroAddressReverts() public {
        vm.prank(deployer);
        vm.expectRevert(ExecutionEngine.ZeroAddress.selector);
        engine.setFeeRecipient(address(0));
    }

    function testSetFeeRecipientEmitsEvent() public {
        address newRecipient = address(0xFEE);
        vm.recordLogs();
        vm.prank(deployer);
        engine.setFeeRecipient(newRecipient);

        Vm.Log[] memory logs = vm.getRecordedLogs();
        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics[0] == keccak256("FeeRecipientUpdated(address,address)")) {
                found = true;
                break;
            }
        }
        assertTrue(found, "FeeRecipientUpdated event not found");
    }

    function testSetReputationByOwner() public {
        address rep = address(0x5E70);
        vm.prank(deployer);
        engine.setReputation(rep);
        assertEq(address(engine.reputation()), rep);
    }

    function testSetReputationRevertsForNonOwner() public {
        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.setReputation(address(0x5E70));
    }

    // ========================================================================
    // CONSTRUCTOR VALIDATION TESTS
    // ========================================================================

    function testConstructorZeroAdminReverts() public {
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableInvalidOwner.selector, address(0)));
        new ExecutionEngine(address(0), address(registry), address(verifier), feeRecipient);
    }

    function testConstructorZeroRegistryReverts() public {
        vm.expectRevert(ExecutionEngine.ZeroAddress.selector);
        new ExecutionEngine(deployer, address(0), address(verifier), feeRecipient);
    }

    function testConstructorZeroVerifierReverts() public {
        vm.expectRevert(ExecutionEngine.ZeroAddress.selector);
        new ExecutionEngine(deployer, address(registry), address(0), feeRecipient);
    }

    function testConstructorZeroFeeRecipientReverts() public {
        vm.expectRevert(ExecutionEngine.ZeroAddress.selector);
        new ExecutionEngine(deployer, address(registry), address(verifier), address(0));
    }

    // ========================================================================
    // FULL FLOW TEST: PAUSE -> CANCEL -> UNPAUSE -> RESUME
    // ========================================================================

    function testFullPauseCancelUnpauseFlow() public {
        // 1. Create a request
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // 2. Pause the engine
        vm.prank(deployer);
        engine.pause();

        // 3. User can still cancel and recover funds
        uint256 balanceBefore = requester.balance;
        vm.prank(requester);
        engine.cancelExecution(requestId);
        assertEq(requester.balance - balanceBefore, 0.1 ether);

        // 4. New requests are blocked
        vm.prank(requester);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // 5. Unpause
        vm.prank(deployer);
        engine.unpause();

        // 6. Normal operation resumes
        vm.prank(requester);
        uint256 newRequestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);
        assertGt(newRequestId, 0);

        vm.prank(prover);
        engine.claimExecution(newRequestId);

        vm.prank(prover);
        engine.submitProof(newRequestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(newRequestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    // ========================================================================
    // T458: PAUSABLE MODIFIER COVERAGE TESTS
    // ========================================================================

    function testPausedViewFunctionsStillWork() public {
        // Create a request before pausing
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(deployer);
        engine.pause();

        // All view functions should still work when paused
        uint256 tip = engine.getCurrentTip(requestId);
        assertGt(tip, 0, "getCurrentTip should work when paused");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(req.id, requestId, "getRequest should work when paused");

        uint256[] memory pending = engine.getPendingRequests(0, 10);
        assertEq(pending.length, 1, "getPendingRequests should work when paused");

        (uint256 completed, uint256 earnings) = engine.getProverStats(prover);
        assertEq(completed, 0, "getProverStats should work when paused");
        assertEq(earnings, 0);

        // Constants should be readable
        assertEq(engine.MIN_TIP(), 0.0001 ether);
        assertEq(engine.DEFAULT_EXPIRATION(), 1 hours);
        assertEq(engine.CLAIM_WINDOW(), 10 minutes);

        // State getters should work
        assertEq(engine.nextRequestId(), 2);
        assertEq(engine.protocolFeeBps(), 250);
        assertEq(engine.feeRecipient(), feeRecipient);
        assertTrue(engine.paused());
    }

    /// @notice T458: verify whenNotPaused modifier on requestExecution (both overloads)
    function test_requestExecution_reverts_when_paused() public {
        vm.prank(deployer);
        engine.pause();

        // 5-param overload
        vm.prank(requester);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        // 6-param overload with inputType
        vm.prank(requester);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600, 1);
    }

    /// @notice T458: vm.expectEmit for Paused(address) event
    function test_pause_emits_event() public {
        // Paused event: no indexed topics beyond the signature, data = (address account)
        vm.expectEmit(false, false, false, true, address(engine));
        emit Paused(deployer);

        vm.prank(deployer);
        engine.pause();
    }

    /// @notice T458: vm.expectEmit for Unpaused(address) event
    function test_unpause_emits_event() public {
        vm.prank(deployer);
        engine.pause();

        vm.expectEmit(false, false, false, true, address(engine));
        emit Unpaused(deployer);

        vm.prank(deployer);
        engine.unpause();
    }

    /// @notice T458: pausing when already paused should revert with EnforcedPause
    function test_double_pause_reverts() public {
        vm.prank(deployer);
        engine.pause();
        assertTrue(engine.paused(), "should be paused after first call");

        vm.prank(deployer);
        vm.expectRevert(Pausable.EnforcedPause.selector);
        engine.pause();
    }

    /// @notice T458: unpausing when not paused should revert with ExpectedPause
    function test_unpause_when_not_paused_reverts() public {
        // Contract starts in unpaused state -- calling unpause should revert
        assertFalse(engine.paused(), "precondition: contract should not be paused");

        vm.prank(deployer);
        vm.expectRevert(Pausable.ExpectedPause.selector);
        engine.unpause();
    }

    /// @notice T458: non-owner address cannot call pause()
    function test_non_owner_cannot_pause() public {
        address attacker = address(0xBAD);

        vm.prank(attacker);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, attacker));
        engine.pause();

        // Also verify requester (a funded but non-owner address) cannot pause
        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.pause();
    }

    /// @notice T458: non-owner address cannot call unpause()
    function test_non_owner_cannot_unpause() public {
        vm.prank(deployer);
        engine.pause();

        address attacker = address(0xBAD);

        vm.prank(attacker);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, attacker));
        engine.unpause();

        // Also verify requester cannot unpause
        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.unpause();
    }

    function testPausedAdminFunctionsStillWork() public {
        vm.prank(deployer);
        engine.pause();

        // Admin functions should work even when paused
        vm.startPrank(deployer);
        engine.setProtocolFee(500);
        assertEq(engine.protocolFeeBps(), 500, "setProtocolFee should work when paused");

        engine.setFeeRecipient(address(0xFEE));
        assertEq(engine.feeRecipient(), address(0xFEE), "setFeeRecipient should work when paused");

        engine.setReputation(address(0x5E70));
        assertEq(address(engine.reputation()), address(0x5E70), "setReputation should work when paused");

        // Can also unpause
        engine.unpause();
        assertFalse(engine.paused(), "unpause should work");
        vm.stopPrank();
    }

    function testPausedSetProtocolFeeRevertsForNonOwner() public {
        vm.prank(deployer);
        engine.pause();

        vm.prank(requester);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, requester));
        engine.setProtocolFee(500);
    }

    // ========================================================================
    // T462: CALLBACK FAILURE EVENT EMISSION TESTS
    // ========================================================================

    function testCallbackFailureEmitsEventWithReason() public {
        RevertingCallback revertingCallback = new RevertingCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(revertingCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.recordLogs();
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Proof should succeed even though callback failed
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));

        // Check CallbackFailed event was emitted with reason bytes
        Vm.Log[] memory logs = vm.getRecordedLogs();
        bool foundCallback = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics[0] == keccak256("CallbackFailed(uint256,address,bytes)")) {
                assertEq(uint256(logs[i].topics[1]), requestId, "requestId mismatch");
                assertEq(
                    address(uint160(uint256(logs[i].topics[2]))),
                    address(revertingCallback),
                    "callback address mismatch"
                );
                // Decode reason from data
                bytes memory reason = abi.decode(logs[i].data, (bytes));
                assertTrue(reason.length > 0, "reason should not be empty for string revert");
                foundCallback = true;
                break;
            }
        }
        assertTrue(foundCallback, "CallbackFailed event not emitted");
    }

    function testCallbackFailureWithCustomError() public {
        CustomErrorCallback customCallback = new CustomErrorCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(customCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.recordLogs();
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Should complete successfully
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));

        // Check event
        Vm.Log[] memory logs = vm.getRecordedLogs();
        bool found = false;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].topics[0] == keccak256("CallbackFailed(uint256,address,bytes)")) {
                bytes memory reason = abi.decode(logs[i].data, (bytes));
                assertTrue(reason.length > 0, "reason should contain custom error data");
                found = true;
                break;
            }
        }
        assertTrue(found, "CallbackFailed event not emitted for custom error");
    }

    function testCallbackSuccessDoesNotEmitCallbackFailed() public {
        MockCallback successCallback = new MockCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(successCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.recordLogs();
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Callback should have been called successfully
        assertEq(successCallback.lastRequestId(), requestId);

        // No CallbackFailed event should be emitted
        Vm.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i = 0; i < logs.length; i++) {
            assertTrue(
                logs[i].topics[0] != keccak256("CallbackFailed(uint256,address,bytes)"),
                "CallbackFailed should not be emitted on success"
            );
        }
    }

    function testCallbackFailureDoesNotRevertTransaction() public {
        RevertingCallback revertingCallback = new RevertingCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(revertingCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        uint256 proverBalanceBefore = prover.balance;

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Prover should still get paid
        uint256 proverBalanceAfter = prover.balance;
        assertGt(proverBalanceAfter, proverBalanceBefore, "prover should be paid despite callback failure");

        // Request should be completed
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    /// @notice T462: vm.expectEmit test for CallbackFailed event with string revert reason
    function test_callbackFailed_emits_event_with_reason() public {
        RevertingCallback revertingCallback = new RevertingCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(revertingCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Expect CallbackFailed event: check indexed requestId and callbackContract, skip non-indexed data
        vm.expectEmit(true, true, false, false, address(engine));
        emit CallbackFailed(requestId, address(revertingCallback), "");

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Verify proof still succeeds despite callback failure
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    /// @notice T462: vm.expectEmit test for CallbackFailed event with custom error
    function test_callbackFailed_emits_event_with_custom_error() public {
        CustomErrorCallback customCallback = new CustomErrorCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(customCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Expect CallbackFailed event with matching indexed fields
        vm.expectEmit(true, true, false, false, address(engine));
        emit CallbackFailed(requestId, address(customCallback), "");

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    /// @notice T462: vm.expectEmit test for CallbackFailed event with empty revert
    function test_callbackFailed_emits_event_with_empty_revert() public {
        EmptyRevertCallback emptyCallback = new EmptyRevertCallback();

        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(emptyCallback), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Expect CallbackFailed with empty reason bytes
        vm.expectEmit(true, true, false, true, address(engine));
        emit CallbackFailed(requestId, address(emptyCallback), "");

        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    /// @notice T462: address(0) callback skips the call entirely, no CallbackFailed event
    function test_zero_address_callback_skips_call() public {
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.recordLogs();
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Verify no CallbackFailed event was emitted
        Vm.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i = 0; i < logs.length; i++) {
            assertTrue(
                logs[i].topics[0] != keccak256("CallbackFailed(uint256,address,bytes)"),
                "CallbackFailed must not be emitted for address(0) callback"
            );
        }

        // Proof should still complete
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Completed));
    }

    // ========================================================================
    // T398: EXPIRATION BOUNDS TESTS
    // ========================================================================

    /// @notice T398: expiration > 30 days should revert with ExpirationTooLong (5-param overload)
    function testRequestExecutionExpirationTooLong() public {
        uint256 tooLong = 30 days + 1;
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ExpirationTooLong.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), tooLong);
    }

    /// @notice T398: expiration > 30 days should revert with ExpirationTooLong (6-param overload)
    function testRequestExecutionExpirationTooLong6Param() public {
        uint256 tooLong = 30 days + 1;
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ExpirationTooLong.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), tooLong, 0);
    }

    /// @notice T398: expiration < 1 minute should revert with ExpirationTooShort (5-param overload)
    function testRequestExecutionExpirationTooShort() public {
        uint256 tooShort = 30; // 30 seconds, below MIN_EXPIRATION of 60 seconds
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ExpirationTooShort.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), tooShort);
    }

    /// @notice T398: expiration < 1 minute should revert with ExpirationTooShort (6-param overload)
    function testRequestExecutionExpirationTooShort6Param() public {
        uint256 tooShort = 30; // 30 seconds, below MIN_EXPIRATION of 60 seconds
        vm.prank(requester);
        vm.expectRevert(ExecutionEngine.ExpirationTooShort.selector);
        engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), tooShort, 1);
    }

    /// @notice T398: expiration exactly at 30 days should succeed
    function testRequestExecutionExpirationAtMax() public {
        uint256 exactly30Days = 30 days;
        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), exactly30Days);
        assertGt(requestId, 0, "Request should be created with exactly 30 days expiration");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        // forge-lint: disable-next-line(unsafe-typecast)
        assertEq(req.expiresAt, uint48(block.timestamp + exactly30Days), "expiresAt should match");
    }

    /// @notice T398: expiration exactly at 1 minute should succeed
    function testRequestExecutionExpirationAtMin() public {
        uint256 exactly1Min = 1 minutes;
        vm.prank(requester);
        uint256 requestId =
            engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), exactly1Min);
        assertGt(requestId, 0, "Request should be created with exactly 1 minute expiration");

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        // forge-lint: disable-next-line(unsafe-typecast)
        assertEq(req.expiresAt, uint48(block.timestamp + exactly1Min), "expiresAt should match");
    }

    // ========================================================================
    // REPORT BAD PROOF TESTS
    // ========================================================================

    event BadProofReported(uint256 indexed requestId, address indexed prover, address indexed reporter);

    /// @notice Helper: set up reputation contract and authorize engine as reporter
    function _setupReputation() internal returns (ProverReputation) {
        vm.startPrank(deployer);
        ProverReputation rep = new ProverReputation();
        rep.authorizeReporter(address(engine));
        engine.setReputation(address(rep));
        vm.stopPrank();
        return rep;
    }

    /// @notice Helper: create a claimed request and advance past claim deadline
    function _createExpiredClaim() internal returns (uint256 requestId) {
        vm.prank(requester);
        requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Advance past claim deadline (CLAIM_WINDOW = 10 minutes)
        vm.warp(block.timestamp + 11 minutes);
    }

    function test_reportBadProof_recordsFailureAndResetsToPending() public {
        ProverReputation rep = _setupReputation();

        // Register the prover in reputation system
        vm.prank(prover);
        rep.register();

        uint256 requestId = _createExpiredClaim();

        // Anyone can report
        address reporter = address(0xBEEF);
        vm.prank(reporter);
        engine.reportBadProof(requestId);

        // Request should be reset to Pending
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
        assertEq(req.claimedBy, address(0));
        assertEq(req.claimedAt, 0);
        assertEq(req.claimDeadline, 0);

        // Reputation should show failure
        ProverReputation.Reputation memory proverRep = rep.getReputation(prover);
        assertEq(proverRep.failedJobs, 1);
        assertEq(proverRep.totalJobs, 1);
    }

    function test_reportBadProof_emitsEvent() public {
        ProverReputation rep = _setupReputation();
        vm.prank(prover);
        rep.register();

        uint256 requestId = _createExpiredClaim();

        address reporter = address(0xBEEF);
        vm.prank(reporter);
        vm.expectEmit(true, true, true, true, address(engine));
        emit BadProofReported(requestId, prover, reporter);
        engine.reportBadProof(requestId);
    }

    function test_reportBadProof_revertsIfRequestNotFound() public {
        _setupReputation();

        vm.expectRevert(ExecutionEngine.RequestNotFound.selector);
        engine.reportBadProof(999);
    }

    function test_reportBadProof_revertsIfNotClaimed() public {
        _setupReputation();

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.expectRevert(ExecutionEngine.RequestNotClaimed.selector);
        engine.reportBadProof(requestId);
    }

    function test_reportBadProof_revertsIfDeadlineNotPassed() public {
        _setupReputation();

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Do NOT advance past deadline
        vm.expectRevert(ExecutionEngine.ClaimDeadlineNotPassed.selector);
        engine.reportBadProof(requestId);
    }

    function test_reportBadProof_revertsIfNoReputationContract() public {
        // Do NOT set up reputation
        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        vm.warp(block.timestamp + 11 minutes);

        vm.expectRevert(ExecutionEngine.ReputationNotConfigured.selector);
        engine.reportBadProof(requestId);
    }

    function test_reportBadProof_requestCanBeReclaimedAfterReport() public {
        ProverReputation rep = _setupReputation();
        vm.prank(prover);
        rep.register();

        uint256 requestId = _createExpiredClaim();

        // Report bad proof
        engine.reportBadProof(requestId);

        // Request is now Pending -- a new prover can claim it
        address newProver = address(0xCAFE);
        vm.prank(newProver);
        engine.claimExecution(requestId);

        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Claimed));
        assertEq(req.claimedBy, newProver);
    }

    function test_reportBadProof_cannotReportTwice() public {
        ProverReputation rep = _setupReputation();
        vm.prank(prover);
        rep.register();

        uint256 requestId = _createExpiredClaim();

        // First report succeeds
        engine.reportBadProof(requestId);

        // Second report fails because request is now Pending, not Claimed
        vm.expectRevert(ExecutionEngine.RequestNotClaimed.selector);
        engine.reportBadProof(requestId);
    }

    function test_reportBadProof_worksEvenIfProverNotRegisteredInReputation() public {
        _setupReputation();
        // Prover is NOT registered in the reputation system
        // recordFailure will revert inside try/catch, but reportBadProof should still succeed

        uint256 requestId = _createExpiredClaim();

        // Should succeed (try/catch swallows the reputation revert)
        engine.reportBadProof(requestId);

        // Request should be reset to Pending
        ExecutionEngine.ExecutionRequest memory req = engine.getRequest(requestId);
        assertEq(uint256(req.status), uint256(ExecutionEngine.RequestStatus.Pending));
    }

    function test_reportBadProof_revertsIfRequestCompleted() public {
        ProverReputation rep = _setupReputation();
        vm.prank(prover);
        rep.register();

        vm.prank(requester);
        uint256 requestId = engine.requestExecution{value: 0.1 ether}(imageId, inputDigest, inputUrl, address(0), 3600);

        vm.prank(prover);
        engine.claimExecution(requestId);

        // Submit valid proof
        vm.prank(prover);
        engine.submitProof(requestId, hex"deadbeef", hex"cafebabe");

        // Cannot report a completed request
        vm.expectRevert(ExecutionEngine.RequestNotClaimed.selector);
        engine.reportBadProof(requestId);
    }
}
