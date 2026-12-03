// SPDX-License-Identifier: Apache-2.0
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import "../src/Upgradeable.sol";
import {
    MinimalImpl,
    MinimalImplV2,
    NonUUPSImpl,
    WrongUUIDImpl,
    EmptyReturnImpl,
    RevertsWithSlotImpl
} from "./UpgradeableTest.t.sol";

/// @dev Answers every call, proxiableUUID() included, with the configured raw bytes, or reverts with them
contract ConfigurableUUIDImpl {
    bytes internal answer;
    bool internal reverts;

    constructor(bytes memory _answer, bool _reverts) {
        answer = _answer;
        reverts = _reverts;
    }

    fallback() external payable {
        bytes memory a = answer;
        if (reverts) {
            assembly {
                revert(add(a, 32), mload(a))
            }
        }
        assembly {
            return(add(a, 32), mload(a))
        }
    }
}

/// @notice Single-call properties of the UUPS upgrade checks and the engine implementation lock
contract UpgradeablePropertyTest is Test {
    UUPSProxy internal proxy;
    MinimalImpl internal proxied;

    function setUp() public {
        MinimalImpl impl = new MinimalImpl();
        proxy = new UUPSProxy(address(impl), abi.encodeCall(MinimalImpl.initialize, (address(this))));
        proxied = MinimalImpl(payable(address(proxy)));
    }

    /// @notice For any answer a target gives to proxiableUUID(), returned or reverted with, an upgrade
    ///         to it succeeds exactly when the call succeeds and its first 32 bytes are the ERC-1967
    ///         implementation slot. A refused upgrade leaves the proxy on its implementation.
    function testFuzz_upgradeAcceptedOnlyForUUPSAnswer(bytes memory tail, bool prefixSlot, bool reverts) public {
        vm.assume(tail.length <= 96);
        bytes memory answer = prefixSlot ? abi.encodePacked(StorageSlot.IMPLEMENTATION_SLOT, tail) : tail;
        ConfigurableUUIDImpl target = new ConfigurableUUIDImpl(answer, reverts);

        bool want = !reverts && answer.length >= 32 && bytes32(answer) == StorageSlot.IMPLEMENTATION_SLOT;
        address before = proxied.implementation();

        (bool ok, bytes memory ret) = address(proxy).call(abi.encodeCall(UUPSUpgradeable.upgradeTo, (address(target))));
        assertEq(ok, want, "upgrade accepted exactly for a UUPS answer");
        if (!ok) {
            assertEq(ret, abi.encodeWithSelector(UUPSUpgradeable.UpgradeToNonUUPS.selector, address(target)));
            assertEq(vm.load(address(proxy), StorageSlot.IMPLEMENTATION_SLOT), bytes32(uint256(uint160(before))));
        }
    }

    /// @notice The UpgradeableExecutionEngine implementation cannot be initialized by any caller with
    ///         any arguments, while a proxy on it can.
    function testFuzz_engineImplementationCannotBeInitialized(
        address caller,
        address registry,
        address verifier,
        address feeRecipient,
        address admin_
    ) public {
        vm.assume(registry != address(0) && verifier != address(0));
        vm.assume(feeRecipient != address(0) && admin_ != address(0));

        UpgradeableExecutionEngine impl = new UpgradeableExecutionEngine();
        vm.prank(caller);
        vm.expectRevert(UUPSUpgradeable.AlreadyInitialized.selector);
        impl.initialize(registry, verifier, feeRecipient, admin_);
        assertEq(impl.admin(), address(0), "implementation has no admin");

        UUPSProxy p = new UUPSProxy(
            address(impl),
            abi.encodeCall(UpgradeableExecutionEngine.initialize, (registry, verifier, feeRecipient, admin_))
        );
        assertEq(UpgradeableExecutionEngine(payable(address(p))).admin(), admin_, "proxy initialized");
    }
}

/// @dev Tries upgrades of one proxy, as its admin, to a pool of UUPS and non-UUPS targets
contract UpgradeHandler is Test {
    UUPSProxy public proxy;
    address[] public good;
    address[] public bad;
    uint256 public badAccepted;

    constructor() {
        MinimalImpl a = new MinimalImpl();
        MinimalImplV2 b = new MinimalImplV2();
        good.push(address(a));
        good.push(address(b));
        proxy = new UUPSProxy(address(a), abi.encodeCall(MinimalImpl.initialize, (address(this))));

        MinimalImpl otherImpl = new MinimalImpl();
        UUPSProxy otherProxy =
            new UUPSProxy(address(otherImpl), abi.encodeCall(MinimalImpl.initialize, (address(this))));

        bad.push(address(new NonUUPSImpl()));
        bad.push(address(new WrongUUIDImpl()));
        bad.push(address(new EmptyReturnImpl()));
        bad.push(address(new RevertsWithSlotImpl()));
        bad.push(address(proxy));
        bad.push(address(otherProxy));
    }

    function goodCount() external view returns (uint256) {
        return good.length;
    }

    function _target(uint256 i) internal view returns (address t, bool isGood) {
        i = i % (good.length + bad.length);
        if (i < good.length) return (good[i], true);
        return (bad[i - good.length], false);
    }

    function upgrade(uint256 i) external {
        (address t, bool isGood) = _target(i);
        try UUPSUpgradeable(address(proxy)).upgradeTo(t) {
            if (!isGood) badAccepted++;
        } catch {}
    }

    function upgradeAndCall(uint256 i, uint256 value) external {
        (address t, bool isGood) = _target(i);
        try UUPSUpgradeable(address(proxy)).upgradeToAndCall(t, abi.encodeCall(MinimalImpl.setValue, (value))) {
            if (!isGood) badAccepted++;
        } catch {}
    }

    function setValue(uint256 value) external {
        MinimalImpl(payable(address(proxy))).setValue(value);
    }
}

/// @notice Over any sequence of upgrade attempts to UUPS and non-UUPS targets (including the proxy
///         itself and another proxy), the proxy only ever runs a UUPS implementation, stays usable,
///         and its admin can still upgrade it.
contract UpgradeableInvariantTest is Test {
    UpgradeHandler internal handler;

    function setUp() public {
        handler = new UpgradeHandler();
        targetContract(address(handler));
        bytes4[] memory actions = new bytes4[](3);
        actions[0] = UpgradeHandler.upgrade.selector;
        actions[1] = UpgradeHandler.upgradeAndCall.selector;
        actions[2] = UpgradeHandler.setValue.selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: actions}));
    }

    function invariant_proxyOnlyRunsUUPSImplementation() public {
        assertEq(handler.badAccepted(), 0, "no upgrade to a non-UUPS target succeeded");

        address proxy = address(handler.proxy());
        address current = address(uint160(uint256(vm.load(proxy, StorageSlot.IMPLEMENTATION_SLOT))));
        bool isGood;
        for (uint256 i = 0; i < handler.goodCount(); i++) {
            if (handler.good(i) == current) isGood = true;
        }
        assertTrue(isGood, "implementation slot holds a UUPS implementation");

        // Still usable and still upgradeable by its admin
        MinimalImpl(payable(proxy)).value();
        address first = handler.good(0);
        vm.prank(address(handler));
        UUPSUpgradeable(proxy).upgradeTo(first);
        assertEq(UUPSUpgradeable(proxy).implementation(), first);
    }
}
