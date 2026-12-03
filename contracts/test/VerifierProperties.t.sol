// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/remainder/RemainderVerifier.sol";
import "../src/remainder/PoseidonSponge.sol";
import "../src/remainder/SumcheckVerifier.sol";
import "../src/remainder/HyraxVerifier.sol";
import "../src/remainder/HybridStylusGroth16Verifier.sol";
import {GKRDAGVerifier} from "../src/remainder/GKRDAGVerifier.sol";
import {GKRDAGHybridVerifier} from "../src/remainder/GKRDAGHybridVerifier.sol";
import {GKRVerifier} from "../src/remainder/GKRVerifier.sol";
import {CommittedSumcheckVerifier} from "../src/remainder/CommittedSumcheckVerifier.sol";
import {DAGGroth16Verifier} from "../src/remainder/DAGRemainderGroth16Verifier.sol";
import {DeployRemainderVerifierHelper} from "./helpers/DeployRemainderVerifier.sol";
import {DAGProofLayerEditor} from "./helpers/DAGProofLayerEditor.sol";
import {HybridVerifierHarness, MockStylusHybridVerifier} from "./HybridStylusGroth16Verifier.t.sol";
import {InputGroupECHarness, PODP_CHALLENGE} from "./GKRDAGHybridInputTensor.t.sol";

// Property tests for the Remainder verifier contracts: each fuzz test states one
// rule and checks it on generated inputs. The ones that run a fixture proof set
// a lower run count, since each run verifies part of an 88-layer proof.

/// @dev Reads the DAG circuit description of a fixture
abstract contract FixtureDesc is Test {
    function _desc(string memory json) internal pure returns (GKRDAGVerifier.DAGCircuitDescription memory desc) {
        string memory p = ".dag_circuit_description";
        desc.numComputeLayers = vm.parseJsonUint(json, string.concat(p, ".numComputeLayers"));
        desc.numInputLayers = vm.parseJsonUint(json, string.concat(p, ".numInputLayers"));
        uint256[] memory types = vm.parseJsonUintArray(json, string.concat(p, ".layerTypes"));
        desc.layerTypes = new uint8[](types.length);
        for (uint256 i = 0; i < types.length; i++) {
            desc.layerTypes[i] = uint8(types[i]);
        }
        desc.numSumcheckRounds = vm.parseJsonUintArray(json, string.concat(p, ".numSumcheckRounds"));
        desc.atomOffsets = vm.parseJsonUintArray(json, string.concat(p, ".atomOffsets"));
        desc.atomTargetLayers = vm.parseJsonUintArray(json, string.concat(p, ".atomTargetLayers"));
        desc.atomCommitIdxs = vm.parseJsonUintArray(json, string.concat(p, ".atomCommitIdxs"));
        desc.ptOffsets = vm.parseJsonUintArray(json, string.concat(p, ".ptOffsets"));
        desc.ptData = vm.parseJsonUintArray(json, string.concat(p, ".ptData"));
        desc.inputIsCommitted = abi.decode(vm.parseJson(json, string.concat(p, ".inputIsCommitted")), (bool[]));
        desc.oracleProductOffsets = vm.parseJsonUintArray(json, string.concat(p, ".oracleProductOffsets"));
        desc.oracleResultIdxs = vm.parseJsonUintArray(json, string.concat(p, ".oracleResultIdxs"));
        bytes32[] memory coeffs = abi.decode(vm.parseJson(json, string.concat(p, ".oracleExprCoeffs")), (bytes32[]));
        desc.oracleExprCoeffs = new uint256[](coeffs.length);
        for (uint256 i = 0; i < coeffs.length; i++) {
            desc.oracleExprCoeffs[i] = uint256(coeffs[i]);
        }
    }

    /// @dev A two-layer description for paths that never read the proof (Stylus, setters)
    function _smallDesc() internal pure returns (GKRDAGVerifier.DAGCircuitDescription memory desc) {
        desc.numComputeLayers = 2;
        desc.numInputLayers = 1;
        desc.layerTypes = new uint8[](2);
        desc.numSumcheckRounds = new uint256[](2);
        desc.numSumcheckRounds[0] = 3;
        desc.numSumcheckRounds[1] = 3;
        desc.atomOffsets = new uint256[](3);
        desc.atomOffsets[1] = 1;
        desc.atomOffsets[2] = 2;
        desc.atomTargetLayers = new uint256[](2);
        desc.atomTargetLayers[0] = 1;
        desc.atomTargetLayers[1] = 2;
        desc.ptOffsets = new uint256[](3);
        desc.ptData = new uint256[](0);
        desc.inputIsCommitted = new bool[](1);
        desc.inputIsCommitted[0] = true;
        desc.atomCommitIdxs = new uint256[](2);
        desc.oracleProductOffsets = new uint256[](3);
        desc.oracleResultIdxs = new uint256[](0);
        desc.oracleExprCoeffs = new uint256[](0);
    }
}

/// @notice SumcheckVerifier.verify reports a round with fewer than two evaluations as an invalid
///         proof, wherever the round is, instead of reading past the evaluations
contract SumcheckShortRoundPropertyTest is Test {
    function testFuzz_short_round_is_invalid_not_a_panic(
        uint256 numRounds,
        uint256 shortIdx,
        uint256 shortLen,
        uint256 claim,
        uint256 seed
    ) public view {
        numRounds = bound(numRounds, 1, 6);
        shortIdx = bound(shortIdx, 0, numRounds - 1);
        shortLen = bound(shortLen, 0, 1);
        uint256 r = SumcheckVerifier.FR_MODULUS;
        claim = claim % r;

        // Rounds before shortIdx are consistent with the running claim, so the verifier reaches the
        // short round; the evaluations are linear, g(0) = a and g(1) = claim - a.
        SumcheckVerifier.RoundPoly[] memory rounds = new SumcheckVerifier.RoundPoly[](numRounds);
        PoseidonSponge.Sponge memory replay = PoseidonSponge.init();
        uint256 current = claim;
        for (uint256 i = 0; i < numRounds; i++) {
            if (i == shortIdx) {
                rounds[i].evals = new uint256[](shortLen);
                for (uint256 j = 0; j < shortLen; j++) {
                    rounds[i].evals[j] = current;
                }
                continue;
            }
            uint256 a = uint256(keccak256(abi.encode(seed, i))) % r;
            uint256[] memory evals = new uint256[](2);
            evals[0] = a;
            evals[1] = addmod(current, r - a, r);
            rounds[i].evals = evals;
            if (i < shortIdx) {
                PoseidonSponge.absorb(replay, evals[0]);
                PoseidonSponge.absorb(replay, evals[1]);
                current = SumcheckVerifier.evaluatePolynomial(evals, PoseidonSponge.squeeze(replay) % r);
            }
        }

        SumcheckVerifier.SumcheckProof memory proof = SumcheckVerifier.SumcheckProof({rounds: rounds, finalEval: 0});
        SumcheckVerifier.SumcheckResult memory result = SumcheckVerifier.verify(proof, claim, PoseidonSponge.init());
        assertFalse(result.valid, "a short round must make the proof invalid");
    }
}

/// @notice The Groth16 verifier setters take an address only when it holds code
contract Groth16SetterPropertyTest is FixtureDesc, DeployRemainderVerifierHelper {
    RemainderVerifier verifier;
    bytes32 constant DAG_HASH = bytes32(uint256(0xD46));

    function setUp() public {
        verifier = _deployRemainderVerifier(address(this));
        verifier.registerDAGCircuit(DAG_HASH, abi.encode(_smallDesc()), "setter-property", bytes32(0));
    }

    function testFuzz_setters_accept_only_addresses_with_code(address target, bool withCode, uint8 which) public {
        vm.assume(target != address(0) && target.code.length == 0);
        // Not a precompile or a cheatcode address, which vm.etch refuses
        vm.assume(uint160(target) > 0xff && target != address(vm) && target != CONSOLE);
        if (withCode) vm.etch(target, hex"00");

        which = which % 3;
        if (!withCode) vm.expectRevert(RemainderVerifier.ZeroAddress.selector);
        if (which == 0) {
            verifier.setGroth16Verifier(target);
        } else if (which == 1) {
            verifier.setDAGCircuitGroth16Verifier(DAG_HASH, target, 3416);
        } else {
            verifier.setDAGECGroth16Verifier(DAG_HASH, target, 6);
        }
        if (withCode && which == 0) assertEq(verifier.groth16Verifier(), target);
    }
}

/// @notice Chunked Groth16 public inputs follow the circuit's order, other input counts are
///         refused, and a verifier address without code is a failed verification
contract HybridGroth16PropertyTest is Test {
    HybridVerifierHarness harness;
    MockStylusHybridVerifier mockStylus;

    uint256 constant FR = 21888242871839275222246405745257275088548364400416034343698204186575808495617;

    function setUp() public {
        harness = new HybridVerifierHarness();
        mockStylus = new MockStylusHybridVerifier();
    }

    /// @dev circuitHash bytes 0..15 and 16..31, each read as a little-endian number: the
    ///      lowest byte of the number is the first byte of its half
    function _leHalves(bytes32 h) internal pure returns (uint256 lo, uint256 hi) {
        for (uint256 i = 0; i < 16; i++) {
            lo += uint256(uint8(h[i])) * (uint256(1) << (8 * i));
            hi += uint256(uint8(h[16 + i])) * (uint256(1) << (8 * i));
        }
    }

    /// @dev expectedCount kind 0 gives 0, kind 1 gives 6, kind 2 any other count
    function testFuzz_chunk_inputs_follow_the_circuit_order(
        bytes32 digest,
        bytes32 circuitHash,
        uint256 chunkIndex,
        uint256 totalChunks,
        uint256 opsDigest,
        uint8 countKind,
        uint256 otherCount
    ) public {
        uint256 expectedCount;
        uint256 kind = countKind % 3;
        if (kind == 0) {
            expectedCount = 0;
        } else if (kind == 1) {
            expectedCount = 6;
        } else {
            vm.assume(otherCount != 0 && otherCount != 6);
            expectedCount = otherCount;
            vm.expectRevert(HybridStylusGroth16Verifier.InvalidChunkCount.selector);
            harness.buildChunkedGroth16Inputs(digest, circuitHash, chunkIndex, totalChunks, opsDigest, expectedCount);
            return;
        }
        uint256[] memory inputs =
            harness.buildChunkedGroth16Inputs(digest, circuitHash, chunkIndex, totalChunks, opsDigest, expectedCount);
        (uint256 lo, uint256 hi) = _leHalves(circuitHash);
        assertEq(inputs.length, 6, "six inputs");
        assertEq(inputs[0], uint256(digest) % FR, "digest");
        assertEq(inputs[1], lo, "circuitHash bytes 0..15, little-endian");
        assertEq(inputs[2], hi, "circuitHash bytes 16..31, little-endian");
        assertEq(inputs[3], opsDigest, "opsDigest");
        assertEq(inputs[4], chunkIndex, "chunkIndex");
        assertEq(inputs[5], totalChunks, "totalChunks");
    }

    /// @notice Known answer for the circuit-hash halves: bytes 0x00..0x1f give
    ///         lo = 0x0f0e..0100 and hi = 0x1f1e..1110
    function test_chunk_inputs_circuit_hash_known_answer() public view {
        bytes32 h = 0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f;
        uint256[] memory inputs = harness.buildChunkedGroth16Inputs(bytes32(uint256(5)), h, 2, 3, 4, 6);
        assertEq(inputs[0], 5, "digest");
        assertEq(inputs[1], 0x0f0e0d0c0b0a09080706050403020100, "lo");
        assertEq(inputs[2], 0x1f1e1d1c1b1a19181716151413121110, "hi");
        assertEq(inputs[3], 4, "opsDigest");
        assertEq(inputs[4], 2, "chunkIndex");
        assertEq(inputs[5], 3, "totalChunks");
    }

    function _assumeNoCode(address target) internal view {
        vm.assume(target.code.length == 0);
        // Precompiles answer a call although they hold no code
        vm.assume(uint160(target) > 0xff);
    }

    function testFuzz_chunked_verifier_without_code_is_a_failure(address target, uint8 chunks) public {
        _assumeNoCode(target);
        uint256 n = bound(chunks, 1, 4);
        uint256[][] memory proofs = new uint256[][](n);
        for (uint256 i = 0; i < n; i++) {
            proofs[i] = new uint256[](8);
        }
        vm.expectRevert(HybridStylusGroth16Verifier.Groth16VerificationFailed.selector);
        harness.verifyAllChunks(target, 6, bytes32(uint256(1)), bytes32(uint256(2)), proofs, n, 42);
    }

    function testFuzz_single_verifier_without_code_is_a_failure(address target, uint256 out) public {
        _assumeNoCode(target);
        mockStylus.setResult(true, bytes32(uint256(7)), abi.encodePacked(out % FR));
        uint256[8] memory groth16Proof;
        vm.expectRevert(HybridStylusGroth16Verifier.Groth16VerificationFailed.selector);
        harness.verifyHybridTwoStep(
            address(mockStylus), target, 4, hex"", bytes32(uint256(3)), hex"", hex"", hex"", groth16Proof
        );
    }
}

/// @notice The hybrid input-layer check takes the L-tensor coefficients only when there are
///         2^(L-half bindings) commitment rows and one coefficient per row (one claim)
contract HybridInputTensorShapePropertyTest is Test {
    InputGroupECHarness harness;

    function setUp() public {
        harness = new InputGroupECHarness();
    }

    function testFuzz_tensor_shape_must_match_rows(uint256 rows, uint256 lHalfLen, uint256 coeffs) public {
        rows = bound(rows, 0, 9);
        lHalfLen = bound(lHalfLen, 0, 3);
        coeffs = bound(coeffs, 0, 9);

        HyraxVerifier.G1Point[] memory commitmentRows = new HyraxVerifier.G1Point[](rows);
        for (uint256 i = 0; i < rows; i++) {
            commitmentRows[i] = HyraxVerifier.G1Point(1, 2);
        }
        uint256[] memory lTensor = new uint256[](coeffs);
        uint256 sum;
        for (uint256 i = 0; i < coeffs; i++) {
            lTensor[i] = 2 + i;
            if (i < rows) sum += 2 + i;
        }
        // A dot-product proof for comX = (sum of the coefficients that meet a row) * G
        HyraxVerifier.PODPProof memory podp;
        podp.commitD = HyraxVerifier.G1Point(1, 2);
        podp.commitDDotA = HyraxVerifier.G1Point(1, 2);
        podp.zVector = new uint256[](1);
        podp.zVector[0] = PODP_CHALLENGE * sum + 1;

        if (rows != (uint256(1) << lHalfLen) || coeffs != rows) {
            vm.expectRevert(HyraxVerifier.LCoeffsLengthMismatch.selector);
            harness.check(commitmentRows, lTensor, lHalfLen, podp);
        } else {
            assertTrue(harness.check(commitmentRows, lTensor, lHalfLen, podp));
        }
    }
}

/// @notice A layer without sumcheck rounds keeps its check on the Groth16 DAG path: its claimed
///         sum cannot be replaced by any other curve point
contract ZeroRoundLayerPropertyTest is FixtureDesc, DeployRemainderVerifierHelper {
    RemainderVerifier verifier;
    bytes innerProof;
    bytes gensHex;
    bytes32 circuitHash;
    bytes publicInputsAbi;
    uint256[8] groth16Proof;
    uint256[] groth16Outputs;

    // Layer 4 of the fixture has no sumcheck rounds; its claimed sum starts at this byte
    uint256 constant ZERO_ROUND_LAYER_SUM_OFFSET = 9860;

    function setUp() public {
        verifier = _deployRemainderVerifier(address(this));
        DAGGroth16Verifier dagGroth16Verifier = new DAGGroth16Verifier();
        string memory json = vm.readFile("test/fixtures/dag_groth16_e2e_fixture.json");
        innerProof = vm.parseJsonBytes(json, ".inner_proof_hex");
        gensHex = vm.parseJsonBytes(json, ".gens_hex");
        circuitHash = vm.parseJsonBytes32(json, ".circuit_hash_raw");
        publicInputsAbi = vm.parseJsonBytes(json, ".public_values_abi");
        for (uint256 i = 0; i < 8; i++) {
            groth16Proof[i] = vm.parseJsonUint(json, string.concat(".groth16_proof[", vm.toString(i), "]"));
        }
        groth16Outputs = vm.parseJsonUintArray(json, ".groth16_outputs");
        verifier.registerDAGCircuit(circuitHash, abi.encode(_desc(json)), "zero-round-property", keccak256(gensHex));
        verifier.setDAGCircuitGroth16Verifier(circuitHash, address(dagGroth16Verifier), 3416);
    }

    /// forge-config: default.fuzz.runs = 6
    function testFuzz_zero_round_layer_sum_cannot_be_replaced(uint256 k) public {
        k = bound(k, 1, type(uint64).max);
        HyraxVerifier.G1Point memory p = HyraxVerifier.scalarMul(HyraxVerifier.G1Point(1, 2), k);
        bytes memory mutated = bytes.concat(innerProof);
        uint256 offset = ZERO_ROUND_LAYER_SUM_OFFSET;
        uint256 oldX;
        uint256 oldY;
        uint256 x = p.x;
        uint256 y = p.y;
        assembly {
            oldX := mload(add(add(mutated, 32), offset))
            oldY := mload(add(add(mutated, 64), offset))
            mstore(add(add(mutated, 32), offset), x)
            mstore(add(add(mutated, 64), offset), y)
        }
        vm.assume(x != oldX || y != oldY);

        vm.expectRevert(GKRDAGHybridVerifier.PODPEq2Failed.selector);
        verifier.verifyDAGWithGroth16(mutated, circuitHash, publicInputsAbi, gensHex, groth16Proof, groth16Outputs);
    }
}

/// @notice Batch sessions: every step checks the generators, batch start checks the number of
///         layer proofs, and a continue checks each layer's round count against the description
contract DAGBatchPropertyTest is FixtureDesc, DeployRemainderVerifierHelper {
    RemainderVerifier verifier;
    bytes proofHex;
    bytes gensHex;
    bytes32 circuitHash;
    bytes publicInputsHex;
    string json;

    function setUp() public {
        verifier = _deployRemainderVerifier(address(this));
        json = vm.readFile("test/fixtures/phase1a_dag_fixture.json");
        proofHex = vm.parseJsonBytes(json, ".proof_hex");
        gensHex = vm.parseJsonBytes(json, ".gens_hex");
        circuitHash = vm.parseJsonBytes32(json, ".circuit_hash_raw");
        publicInputsHex = vm.parseJsonBytes(json, ".public_inputs_hex");
    }

    function _register(GKRDAGVerifier.DAGCircuitDescription memory desc) internal {
        verifier.registerDAGCircuit(circuitHash, abi.encode(desc), "batch-property", keccak256(gensHex));
    }

    /// @dev The registered generators with one byte changed
    function _otherGens(uint256 index, uint8 delta) internal view returns (bytes memory gens) {
        gens = bytes.concat(gensHex);
        index = index % gens.length;
        gens[index] = bytes1(uint8(gens[index]) ^ (delta == 0 ? 1 : delta));
    }

    /// forge-config: default.fuzz.runs = 32
    function testFuzz_continue_refuses_other_generators(uint256 index, uint8 delta) public {
        _register(_desc(json));
        bytes32 sessionId = verifier.startDAGBatchVerify(proofHex, circuitHash, publicInputsHex, gensHex);
        bytes memory gens = _otherGens(index, delta);

        vm.expectRevert(RemainderVerifier.InvalidGenerators.selector);
        verifier.continueDAGBatchVerify(sessionId, proofHex, publicInputsHex, gens);
    }

    /// forge-config: default.fuzz.runs = 16
    function testFuzz_start_refuses_other_layer_proof_counts(uint8 change) public {
        _register(_desc(json));
        DAGProofLayerEditor editor = new DAGProofLayerEditor();
        uint256 k = bound(change, 1, 6);
        bytes memory proof = proofHex;
        for (uint256 i = 0; i < (k + 1) / 2; i++) {
            proof = k % 2 == 1 ? editor.withLastLayerProofRepeated(proof) : editor.withoutLastLayerProof(proof);
        }
        assertTrue(editor.layerProofCount(proof) != 88, "count changed");

        vm.expectRevert(GKRDAGVerifier.LayerProofCountMismatch.selector);
        verifier.startDAGBatchVerify(proof, circuitHash, publicInputsHex, gensHex);
    }

    /// forge-config: default.fuzz.runs = 16
    function testFuzz_continue_refuses_round_count_other_than_the_proof(uint256 layer, uint256 delta, bool up) public {
        GKRDAGVerifier.DAGCircuitDescription memory desc = _desc(json);
        // The first batch holds layers 0-5
        layer = bound(layer, 0, 5);
        uint256 rounds = desc.numSumcheckRounds[layer];
        if (up || rounds == 0) {
            desc.numSumcheckRounds[layer] = rounds + bound(delta, 1, 20);
        } else {
            desc.numSumcheckRounds[layer] = rounds - bound(delta, 1, rounds);
        }
        _register(desc);
        bytes32 sessionId = verifier.startDAGBatchVerify(proofHex, circuitHash, publicInputsHex, gensHex);

        vm.expectRevert(GKRDAGVerifier.SumcheckRoundCountMismatch.selector);
        verifier.continueDAGBatchVerify(sessionId, proofHex, publicInputsHex, gensHex);
    }
}

/// @notice Finalize checks the generators too (all compute batches run once, in setUp)
contract DAGBatchFinalizePropertyTest is FixtureDesc, DeployRemainderVerifierHelper {
    RemainderVerifier verifier;
    bytes proofHex;
    bytes gensHex;
    bytes publicInputsHex;
    bytes32 sessionId;

    function setUp() public {
        verifier = _deployRemainderVerifier(address(this));
        string memory json = vm.readFile("test/fixtures/phase1a_dag_fixture.json");
        proofHex = vm.parseJsonBytes(json, ".proof_hex");
        gensHex = vm.parseJsonBytes(json, ".gens_hex");
        bytes32 circuitHash = vm.parseJsonBytes32(json, ".circuit_hash_raw");
        publicInputsHex = vm.parseJsonBytes(json, ".public_inputs_hex");
        verifier.registerDAGCircuit(circuitHash, abi.encode(_desc(json)), "finalize-property", keccak256(gensHex));
        sessionId = verifier.startDAGBatchVerify(proofHex, circuitHash, publicInputsHex, gensHex);
        (,, uint256 totalBatches,,,) = verifier.getDAGBatchSession(sessionId);
        for (uint256 i = 0; i < totalBatches; i++) {
            verifier.continueDAGBatchVerify(sessionId, proofHex, publicInputsHex, gensHex);
        }
    }

    /// forge-config: default.fuzz.runs = 32
    function testFuzz_finalize_refuses_other_generators(uint256 index, uint8 delta) public {
        bytes memory gens = bytes.concat(gensHex);
        index = index % gens.length;
        gens[index] = bytes1(uint8(gens[index]) ^ (delta == 0 ? 1 : delta));

        vm.expectRevert(RemainderVerifier.InvalidGenerators.selector);
        verifier.finalizeDAGBatchVerify(sessionId, proofHex, publicInputsHex, gens);
    }
}

/// @dev Stylus verifier stand-in that returns a set result
contract SettableStylusVerifier {
    bool public result;

    function set(bool r) external {
        result = r;
    }

    function verifyDagProof(bytes calldata, bytes calldata, bytes calldata, bytes calldata)
        external
        view
        returns (bool)
    {
        return result;
    }
}

/// @notice The DAGProofVerified event of the Stylus path carries the result the call returns
contract StylusEventPropertyTest is FixtureDesc, DeployRemainderVerifierHelper {
    RemainderVerifier verifier;
    SettableStylusVerifier stylus;
    bytes32 constant HASH = bytes32(uint256(0x57));

    event DAGProofVerified(bytes32 indexed circuitHash, bool valid, string method);

    function setUp() public {
        verifier = _deployRemainderVerifier(address(this));
        stylus = new SettableStylusVerifier();
        verifier.registerDAGCircuit(HASH, abi.encode(_smallDesc()), "stylus-event-property", bytes32(0));
        verifier.setDAGStylusVerifier(HASH, address(stylus));
    }

    function testFuzz_stylus_event_reports_the_result(bool result, bytes32 body) public {
        stylus.set(result);
        // forge-lint: disable-next-line(unsafe-typecast)
        bytes memory proof = abi.encodePacked(bytes4("REM1"), body);

        vm.expectEmit(true, false, false, true);
        emit DAGProofVerified(HASH, result, "stylus");
        bool valid = verifier.verifyDAGProofStylus(proof, HASH, "", "");
        assertEq(valid, result);
    }
}
