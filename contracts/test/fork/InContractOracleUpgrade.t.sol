// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

// Fork check for moving elzorro2 onto the in-contract oracle: one owner batch revokes its key on
// the registry (through the registry-era implementation it still runs), upgrades it onto the
// current source and authorizes the new updater; the pair then quotes only from its own
// storage. Not part of the suite: run with
//   FORK_RPC=<mainnet rpc> forge test --match-path test/fork/InContractOracleUpgrade.t.sol -vv

import {Test, console} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {PropAMM, StaleQuote} from "../../src/PropAMM.sol";
import {IPropAMM} from "../../src/interfaces/IPropAMM.sol";
import {IPrioUpdateRegistry} from "../../src/interfaces/IPrioUpdateRegistry.sol";

interface IUUPS {
    function upgradeToAndCall(address, bytes calldata) external payable;
}

/// What elzorro2's current, registry-era implementation answers to.
interface IRegistryEra {
    function oracle() external view returns (address);
    function removeUpdater(address updater) external;
}

contract InContractOracleUpgradeForkTest is Test {
    address constant PROXY = 0x034B3dd028DE501014f0062e5CFd846Fd21ce31b;
    address constant SAFE = 0xf8F38AdF69d51A0143089027c8c505E887C2ec0a;
    address constant REG = 0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81;
    address constant DUSK = 0x940a2dB1B7008B6C776d4faaCa729d6d4A4AA551;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    address constant VAULT = 0xb1141D21a7340FDfb8A2261E6c8Ca12196915140;
    address constant UPDATER = 0x2DD60376850cc49e2DAED74Ef17421b3bb664934;

    bytes32 constant IMPL_SLOT = 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;

    PropAMM amm = PropAMM(PROXY);
    address newKey = makeAddr("in-contract-updater");
    uint256 key;

    function setUp() public {
        string memory rpc = vm.envOr("FORK_RPC", string(""));
        if (bytes(rpc).length == 0) vm.skip(true);
        vm.createSelectFork(rpc);
        key = uint256(keccak256(abi.encodePacked(DUSK, USDT)));
    }

    /// The owner's batch, in order: revoke the registry key while the registry-era implementation
    /// can still do it, upgrade, authorize the new updater. `removeUpdater` and `addUpdater` share
    /// their selectors across the two implementations: the first call reaches the registry-era one,
    /// the second the new one.
    function _migrate() internal {
        address impl = address(new PropAMM());
        vm.startPrank(SAFE);
        IRegistryEra(PROXY).removeUpdater(UPDATER);
        IUUPS(PROXY).upgradeToAndCall(impl, "");
        amm.addUpdater(newKey);
        vm.stopPrank();
        assertEq(address(uint160(uint256(vm.load(PROXY, IMPL_SLOT)))), impl, "implementation");
    }

    /// The registry answering a fresh update for elzorro2's lane, as the registry-era
    /// implementation asks for it.
    function _mockLane(uint256 delta, uint256 mid) internal {
        uint256[] memory slots = new uint256[](2);
        slots[0] = delta;
        slots[1] = mid;
        uint32 ts = uint32(block.timestamp);
        vm.mockCall(REG, abi.encodeCall(IPrioUpdateRegistry.getState, (key, ts, ts)), abi.encode(ts, slots));
    }

    function _pushOwnQuote(uint256 delta, uint256 mid) internal {
        uint256 header = (vm.getBlockNumber() << 208) | (uint256(1) << 200) | (delta << 128) | mid;
        vm.prank(newKey);
        amm.update(key, header, uint64(vm.getBlockTimestamp()), new uint256[](0), "");
    }

    /// Everything a swap depends on reads the same through the new implementation: the owner, the
    /// pause, the pair list, the vault by either getter, and the vault's approvals.
    function test_upgradeKeepsPairsVaultsOwnerAndApprovals() public {
        address owner = amm.owner();
        address pending = amm.pendingOwner();
        bool paused = amm.paused();
        IPropAMM.TokenPair[] memory pairs = amm.getPairs();
        address vault = amm.vaultFor(DUSK, USDT);
        uint256 duskAllowance = IERC20(DUSK).allowance(VAULT, PROXY);
        uint256 usdtAllowance = IERC20(USDT).allowance(VAULT, PROXY);
        assertEq(IRegistryEra(PROXY).oracle(), REG, "elzorro2 reads the registry this test assumes");

        _migrate();

        assertEq(amm.owner(), owner, "owner");
        assertEq(amm.pendingOwner(), pending, "pendingOwner");
        assertEq(amm.paused(), paused, "paused");
        IPropAMM.TokenPair[] memory after_ = amm.getPairs();
        assertEq(after_.length, pairs.length, "pairs");
        for (uint256 i = 0; i < pairs.length; i++) {
            assertEq(after_[i].token0, pairs[i].token0);
            assertEq(after_[i].token1, pairs[i].token1);
        }
        assertEq(amm.vaultFor(USDT, DUSK), vault, "vaultFor");
        assertEq(amm.pairVaults(key), VAULT, "pairVaults");
        assertEq(IERC20(DUSK).allowance(VAULT, PROXY), duskAllowance, "DUSK approval");
        assertEq(IERC20(USDT).allowance(VAULT, PROXY), usdtAllowance, "USDT approval");
        assertTrue(amm.isUpdater(newKey), "new updater");
    }

    /// The batch revokes `UPDATER` on the registry. This checks that one key: finding every key the
    /// instance authorized, on every registry it used, is the runbook's log scan, not a fork test's.
    function test_migrationRevokesTheRegistryKey() public {
        assertTrue(IPrioUpdateRegistry(REG).isUpdater(PROXY, UPDATER), "the key this test revokes");
        _migrate();
        assertFalse(IPrioUpdateRegistry(REG).isUpdater(PROXY, UPDATER));
    }

    /// Between the upgrade and the pair's first own quote, the pair does not quote, however fresh
    /// its registry lane: the new implementation never asks the registry.
    function test_isStaleUntilItsFirstOwnQuote() public {
        _migrate();
        _mockLane(5e14, 0.05e18);
        vm.expectCall(REG, "", 0);
        assertFalse(amm.isActive(DUSK, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, key, 0));
        amm.quote(DUSK, USDT, 1000e18);
    }

    /// The same price quotes the same through the instance's own storage as it did through the
    /// registry: both directions, several sizes.
    function test_ownQuotePricesLikeTheRegistryDid() public {
        _mockLane(5e14, 0.05e18); // 5 bps, 1 DUSK = 0.05 USDT
        uint256[4] memory duskIn = [uint256(1e18), 100e18, 1000e18, 5000e18];
        uint256[4] memory usdtIn = [uint256(1e6), 10e6, 100e6, 300e6];
        uint256[8] memory before;
        for (uint256 i; i < 4; i++) {
            before[i] = amm.quote(DUSK, USDT, duskIn[i]);
            before[4 + i] = amm.quote(USDT, DUSK, usdtIn[i]);
        }

        _migrate();
        _pushOwnQuote(5e14, 0.05e18);

        for (uint256 i; i < 4; i++) {
            uint256 a = amm.quote(DUSK, USDT, duskIn[i]);
            uint256 b = amm.quote(USDT, DUSK, usdtIn[i]);
            console.log("DUSK->USDT in %e: registry %d own %d", duskIn[i], before[i], a);
            assertEq(a, before[i], "dusk->usdt");
            assertEq(b, before[4 + i], "usdt->dusk");
        }
        assertTrue(amm.isActive(DUSK, USDT));
    }
}
