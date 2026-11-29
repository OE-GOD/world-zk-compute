// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Script.sol";
import "../src/tee/TEEMLVerifier.sol";

/// @title ResolveDisputeFromFixture
/// @notice Calls TEEMLVerifier.resolveDispute with the proof, public inputs and generators
///         of test/fixtures/phase1a_dag_fixture.json. The script reads the fixture itself:
///         the proof hex is about 268 KB, and Linux refuses a single command-line argument or
///         environment string longer than 128 KB, so `cast send` cannot pass it.
/// @dev Usage:
///   DEPLOYER_KEY=0x... TEE_VERIFIER=0x... RESULT_ID=0x... \
///     forge script script/ResolveDisputeFromFixture.s.sol:ResolveDisputeFromFixture \
///     --rpc-url $RPC_URL --broadcast --gas-limit 500000000
contract ResolveDisputeFromFixture is Script {
    function run() external {
        uint256 deployerKey = vm.envUint("DEPLOYER_KEY");
        address teeVerifier = vm.envAddress("TEE_VERIFIER");
        bytes32 resultId = vm.envBytes32("RESULT_ID");

        string memory json = vm.readFile("test/fixtures/phase1a_dag_fixture.json");
        bytes memory proof = vm.parseJsonBytes(json, ".proof_hex");
        bytes32 circuitHash = vm.parseJsonBytes32(json, ".circuit_hash_raw");
        bytes memory publicInputs = vm.parseJsonBytes(json, ".public_inputs_hex");
        bytes memory gens = vm.parseJsonBytes(json, ".gens_hex");

        vm.startBroadcast(deployerKey);
        TEEMLVerifier(payable(teeVerifier)).resolveDispute(resultId, proof, circuitHash, publicInputs, gens);
        vm.stopBroadcast();
    }
}
