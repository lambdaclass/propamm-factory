// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Test} from "forge-std/Test.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {IERC20Errors} from "@openzeppelin/contracts/interfaces/draft-IERC6093.sol";
import {PropAMM, InsufficientOutput} from "../src/PropAMM.sol";
import {IPropAMM} from "../src/interfaces/IPropAMM.sol";
import {MockPUR} from "./mocks/MockPUR.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {PropAMMSwapper} from "./mocks/PropAMMSwapper.sol";

/// The swapper against real PropAMM instances: two of them, each with its own vault, priced by
/// the mock registry, so a swap shows it reaches the instance it names and no other.
contract PropAMMSwapperTest is Test {
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    address constant ORACLE = 0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81;

    address owner = makeAddr("owner");
    address vaultA = makeAddr("vault-a");
    address vaultB = makeAddr("vault-b");
    address trader = makeAddr("trader");
    address stranger = makeAddr("stranger");

    PropAMM ammA;
    PropAMM ammB;
    PropAMMSwapper swapper;

    function setUp() public {
        vm.etch(ORACLE, address(new MockPUR()).code);
        _deployToken(WETH, 18);
        _deployToken(USDT, 6);

        ammA = _deployAmm(vaultA);
        ammB = _deployAmm(vaultB);
        swapper = new PropAMMSwapper();

        // WETH at 1600 USDT, 5bps either side. The registry mock answers every lane with it.
        MockPUR(ORACLE).setState(5e14, 1600e18);

        MockToken(WETH).mint(trader, 10e18);
        vm.prank(trader);
        MockToken(WETH).approve(address(swapper), type(uint256).max);
    }

    function test_swap_fillsAgainstTheInstanceItNames() public {
        uint256 expected = ammA.quote(WETH, USDT, 1e18);

        vm.expectEmit(true, true, true, true, address(ammA));
        emit IPropAMM.Swapped(address(swapper), WETH, USDT, 1e18, expected, trader);
        vm.prank(trader);
        uint256 amountOut = swapper.swap(address(ammA), WETH, USDT, 1e18, expected, trader, block.timestamp);

        assertEq(amountOut, expected);
        assertEq(MockToken(USDT).balanceOf(trader), expected);
        assertEq(MockToken(WETH).balanceOf(trader), 9e18);
        // The WETH went through the instance to its vault, and the other instance saw nothing.
        assertEq(MockToken(WETH).balanceOf(vaultA), 1e18);
        assertEq(MockToken(WETH).balanceOf(vaultB), 0);
        assertEq(MockToken(USDT).balanceOf(vaultB), 1_000_000e6);
        // Nothing is left behind on the swapper or the instance.
        assertEq(MockToken(WETH).balanceOf(address(swapper)), 0);
        assertEq(MockToken(WETH).balanceOf(address(ammA)), 0);
    }

    /// One deployment serves several instances, one after the other.
    function test_swap_oneDeploymentServesEveryInstance() public {
        vm.startPrank(trader);
        uint256 outA = swapper.swap(address(ammA), WETH, USDT, 1e18, 0, trader, block.timestamp);
        uint256 outB = swapper.swap(address(ammB), WETH, USDT, 2e18, 0, trader, block.timestamp);
        vm.stopPrank();

        assertGt(outA, 0);
        assertGt(outB, outA);
        assertEq(MockToken(WETH).balanceOf(vaultA), 1e18);
        assertEq(MockToken(WETH).balanceOf(vaultB), 2e18);
        assertEq(MockToken(USDT).balanceOf(trader), outA + outB);
    }

    /// The tokens come from the caller and nobody else: an approval to the swapper cannot be spent
    /// by a third party, whichever instance it names.
    function test_swap_takesTheTokensFromTheCallerOnly() public {
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(IERC20Errors.ERC20InsufficientAllowance.selector, address(swapper), 0, 1e18)
        );
        swapper.swap(address(ammA), WETH, USDT, 1e18, 0, stranger, block.timestamp);

        assertEq(MockToken(WETH).balanceOf(trader), 10e18);
    }

    /// The instance's own checks still decide, and a refusal undoes the transfer in.
    function test_swap_revertsWithTheInstanceAndLeavesTheTokens() public {
        uint256 expected = ammA.quote(WETH, USDT, 1e18);

        vm.prank(trader);
        vm.expectRevert(abi.encodeWithSelector(InsufficientOutput.selector, expected + 1, expected));
        swapper.swap(address(ammA), WETH, USDT, 1e18, expected + 1, trader, block.timestamp);

        // A price from an earlier block is no price, which is why a swap has to share a block with
        // its update: the registry answers nothing for this one, and the instance cannot price.
        vm.warp(vm.getBlockTimestamp() + 12);
        vm.prank(trader);
        vm.expectRevert(MockPUR.StaleUpdate.selector);
        swapper.swap(address(ammA), WETH, USDT, 1e18, 0, trader, vm.getBlockTimestamp());

        assertEq(MockToken(WETH).balanceOf(trader), 10e18);
        assertEq(MockToken(WETH).balanceOf(address(ammA)), 0);
    }

    function _deployAmm(address vault) internal returns (PropAMM amm) {
        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](1);
        pairs[0] = PropAMM.PairConfig({token0: WETH, token1: USDT, vault: vault});
        amm = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, new address[](0), ORACLE, pairs))
                )
            )
        );
        MockToken(USDT).mint(vault, 1_000_000e6);
        vm.prank(vault);
        MockToken(USDT).approve(address(amm), type(uint256).max);
    }

    function _deployToken(address where, uint8 decimals) internal {
        vm.etch(where, address(new MockToken()).code);
        MockToken(where).setDecimals(decimals);
    }
}
