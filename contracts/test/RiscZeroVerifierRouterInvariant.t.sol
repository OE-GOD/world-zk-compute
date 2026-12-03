// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/RiscZeroVerifierRouter.sol";
import {Receipt as RiscZeroReceipt, VerificationFailed} from "risc0-ethereum/IRiscZeroVerifier.sol";
import {PassthroughVerifier, AlwaysFailVerifier} from "./RiscZeroVerifierAdapterTest.t.sol";

/// @dev Drives the router's admin functions over a small pool of selectors and verifiers and keeps
///      a model of what each selector should route to.
contract RouterHandler is Test {
    RiscZeroVerifierRouter public immutable router;
    address public immutable accepting;
    address public immutable rejecting;

    bytes4[3] internal sels = [bytes4(0xaaaaaaaa), bytes4(0xbbbbbbbb), bytes4(0xcccccccc)];

    // Model: what addVerifier / removeVerifier / setDefaultVerifier have done
    mapping(bytes4 => address) internal mVerifier;
    mapping(bytes4 => bool) internal mActive;
    address internal mDefault;

    constructor(RiscZeroVerifierRouter _router, address _accepting, address _rejecting) {
        router = _router;
        accepting = _accepting;
        rejecting = _rejecting;
    }

    function _verifierAt(uint8 v) internal view returns (address) {
        uint8 i = v % 3;
        if (i == 0) return accepting;
        if (i == 1) return rejecting;
        return address(0);
    }

    function selectorAt(uint256 i) external view returns (bytes4) {
        return sels[i];
    }

    function addVerifier(uint8 s, uint8 v) external {
        bytes4 sel = sels[s % 3];
        address ver = _verifierAt(v);
        router.addVerifier(sel, ver, "v");
        mVerifier[sel] = ver;
        mActive[sel] = true;
    }

    function removeVerifier(uint8 s) external {
        bytes4 sel = sels[s % 3];
        router.removeVerifier(sel);
        mActive[sel] = false;
    }

    function setDefaultVerifier(uint8 v) external {
        address ver = _verifierAt(v);
        router.setDefaultVerifier(ver);
        mDefault = ver;
    }

    /// @notice Expected outcome of verify for a selector: 0 accepted, 1 VerificationFailed,
    ///         2 VerifierNotActive (last added with a non-zero verifier, then removed),
    ///         3 NoVerifierFound. A selector last added with address(0) counts as not registered:
    ///         it goes to the default verifier whether or not it was removed afterwards.
    function expected(bytes4 sel) external view returns (uint8) {
        address v = mVerifier[sel];
        if (v != address(0) && !mActive[sel]) return 2;
        if (v == address(0)) v = mDefault;
        if (v == address(0)) return 3;
        return v == accepting ? 0 : 1;
    }
}

/// @notice For any sequence of addVerifier / removeVerifier / setDefaultVerifier calls, verify and
///         verifyIntegrity route every selector as the model says, and hasVerifier is true exactly
///         when verify would reach a verifier. A selector whose last addVerifier gave a non-zero
///         verifier and that was removed afterwards is refused, never sent to the default verifier.
///         A selector last added with address(0) is treated like one never added: it goes to the
///         default verifier, also after removeVerifier. The model restates the router's rule; the
///         known-answer tests below check that rule against hand-written outcomes.
contract RiscZeroVerifierRouterInvariantTest is Test {
    RiscZeroVerifierRouter internal router;
    RouterHandler internal handler;

    function setUp() public {
        PassthroughVerifier acc = new PassthroughVerifier();
        AlwaysFailVerifier rej = new AlwaysFailVerifier();
        router = new RiscZeroVerifierRouter(address(this));
        handler = new RouterHandler(router, address(acc), address(rej));
        // The handler becomes the admin so it can call the admin functions directly
        router.transferAdmin(address(handler));
        vm.prank(address(handler));
        router.acceptAdmin();

        targetContract(address(handler));
        bytes4[] memory actions = new bytes4[](3);
        actions[0] = RouterHandler.addVerifier.selector;
        actions[1] = RouterHandler.removeVerifier.selector;
        actions[2] = RouterHandler.setDefaultVerifier.selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: actions}));
    }

    function _outcome(bytes memory reason) internal pure returns (uint8) {
        bytes4 sel = bytes4(reason);
        if (sel == VerificationFailed.selector) return 1;
        if (sel == RiscZeroVerifierRouter.VerifierNotActive.selector) return 2;
        if (sel == RiscZeroVerifierRouter.NoVerifierFound.selector) return 3;
        return 255;
    }

    function invariant_routingMatchesModel() public view {
        for (uint256 i = 0; i < 3; i++) {
            bytes4 sel = handler.selectorAt(i);
            uint8 want = handler.expected(sel);
            bytes memory seal = abi.encodePacked(sel, bytes28(keccak256("seal")));

            uint8 got;
            try router.verify(seal, bytes32(0), bytes32(0)) {
                got = 0;
            } catch (bytes memory reason) {
                got = _outcome(reason);
            }
            assertEq(got, want, "verify routes as the model says");

            uint8 gotIntegrity;
            try router.verifyIntegrity(RiscZeroReceipt({seal: seal, claimDigest: bytes32(0)})) {
                gotIntegrity = 0;
            } catch (bytes memory reason) {
                gotIntegrity = _outcome(reason);
            }
            assertEq(gotIntegrity, want, "verifyIntegrity routes as the model says");

            assertEq(router.hasVerifier(sel), want <= 1, "hasVerifier agrees with verify");
        }
    }
}

/// @notice Fixed admin sequences with hand-written outcomes for verify, verifyIntegrity and
///         hasVerifier, so a wrong routing rule fails even if the invariant's model shares it.
contract RiscZeroVerifierRouterKnownAnswerTest is Test {
    RiscZeroVerifierRouter internal router;
    address internal acc;
    address internal rej;

    bytes4 internal constant SEL = bytes4(0xaaaaaaaa);
    bytes4 internal constant OTHER = bytes4(0xbbbbbbbb);

    uint8 internal constant OK = 0;
    uint8 internal constant FAILED = 1;
    uint8 internal constant NOT_ACTIVE = 2;
    uint8 internal constant NONE = 3;

    function setUp() public {
        acc = address(new PassthroughVerifier());
        rej = address(new AlwaysFailVerifier());
        router = new RiscZeroVerifierRouter(address(this));
    }

    function _outcome(bytes memory reason) internal pure returns (uint8) {
        bytes4 sel = bytes4(reason);
        if (sel == VerificationFailed.selector) return FAILED;
        if (sel == RiscZeroVerifierRouter.VerifierNotActive.selector) return NOT_ACTIVE;
        if (sel == RiscZeroVerifierRouter.NoVerifierFound.selector) return NONE;
        return 255;
    }

    function _check(bytes4 sel, uint8 want, string memory step) internal view {
        bytes memory seal = abi.encodePacked(sel, bytes28(keccak256("seal")));
        uint8 got;
        try router.verify(seal, bytes32(0), bytes32(0)) {
            got = OK;
        } catch (bytes memory reason) {
            got = _outcome(reason);
        }
        assertEq(got, want, string.concat(step, ": verify"));
        try router.verifyIntegrity(RiscZeroReceipt({seal: seal, claimDigest: bytes32(0)})) {
            got = OK;
        } catch (bytes memory reason) {
            got = _outcome(reason);
        }
        assertEq(got, want, string.concat(step, ": verifyIntegrity"));
        assertEq(router.hasVerifier(sel), want == OK || want == FAILED, string.concat(step, ": hasVerifier"));
    }

    function test_known_empty_router_has_no_verifier() public {
        _check(SEL, NONE, "empty");
        router.removeVerifier(SEL);
        _check(SEL, NONE, "removed, never added, no default");
    }

    function test_known_unregistered_selector_uses_the_default() public {
        router.setDefaultVerifier(acc);
        _check(SEL, OK, "default accepting");
        router.removeVerifier(SEL);
        _check(SEL, OK, "removed, never added");
        router.setDefaultVerifier(rej);
        _check(SEL, FAILED, "default rejecting");
        router.setDefaultVerifier(address(0));
        _check(SEL, NONE, "default cleared");
    }

    function test_known_registered_selector_ignores_the_default() public {
        router.setDefaultVerifier(acc);
        router.addVerifier(SEL, rej, "r");
        _check(SEL, FAILED, "own rejecting verifier over accepting default");
        _check(OTHER, OK, "other selector still uses the default");
        router.setDefaultVerifier(address(0));
        router.addVerifier(SEL, acc, "a");
        _check(SEL, OK, "re-added accepting, no default");
    }

    function test_known_removed_selector_is_refused_even_when_its_verifier_is_the_default() public {
        router.addVerifier(SEL, acc, "a");
        router.setDefaultVerifier(acc);
        router.removeVerifier(SEL);
        _check(SEL, NOT_ACTIVE, "removed, verifier equals default");
        _check(OTHER, OK, "other selector uses the default");
        router.setDefaultVerifier(address(0));
        _check(SEL, NOT_ACTIVE, "removed, no default");
    }

    function test_known_removed_selector_is_refused_with_another_default() public {
        router.addVerifier(SEL, rej, "r");
        router.removeVerifier(SEL);
        router.setDefaultVerifier(acc);
        _check(SEL, NOT_ACTIVE, "removed, accepting default");
        router.addVerifier(SEL, rej, "r");
        _check(SEL, FAILED, "re-added rejecting");
    }

    function test_known_zero_verifier_selector_goes_to_the_default_also_after_removal() public {
        router.addVerifier(SEL, address(0), "zero");
        _check(SEL, NONE, "added with zero, no default");
        router.setDefaultVerifier(rej);
        _check(SEL, FAILED, "added with zero, rejecting default");
        router.removeVerifier(SEL);
        _check(SEL, FAILED, "added with zero then removed, rejecting default");
    }

    function test_known_re_adding_with_zero_undoes_the_removal() public {
        router.addVerifier(SEL, rej, "r");
        router.removeVerifier(SEL);
        router.setDefaultVerifier(acc);
        _check(SEL, NOT_ACTIVE, "removed");
        router.addVerifier(SEL, address(0), "zero");
        _check(SEL, OK, "re-added with zero, accepting default");
    }
}
