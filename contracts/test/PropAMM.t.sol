// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Test, Vm} from "forge-std/Test.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {ERC1967Utils} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Utils.sol";
import {OwnableUpgradeable} from "@openzeppelin/contracts-upgradeable/access/OwnableUpgradeable.sol";
import {
    PropAMM,
    IdenticalTokens,
    NoUpdater,
    NoVault,
    NotAToken,
    PairAlreadyExists,
    PauserAlreadyAuthorized,
    PauserNotAuthorized,
    StaleQuote,
    UnsupportedDecimals,
    UnsupportedPair,
    UpdaterAlreadyAuthorized,
    UpdaterNotAuthorized,
    VaultUnchanged
} from "../src/PropAMM.sol";
import {IPropAMM} from "../src/interfaces/IPropAMM.sol";
import {MockERC20} from "./mocks/MockERC20.sol";
import {Quotes} from "./utils/Quotes.sol";

/// A contract with code whose every call reverts, `decimals()` included: listed, it could never
/// be quoted, since `_pricing` reads its decimals on every quote.
contract NoDecimalsToken {
    fallback() external {
        revert();
    }
}

contract PropAMMTest is Quotes {
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    /// keccak256(token0 ++ token1) over the sorted pair: the key of `pairVaults` and of the
    /// pair's quote.
    uint256 constant USDC_USDT_KEY = uint256(keccak256(abi.encodePacked(USDC, USDT)));

    address owner = makeAddr("owner");
    address vault = makeAddr("vault");
    address otherVault = makeAddr("other-vault");
    address updater = makeAddr("updater");
    address secondUpdater = makeAddr("second-updater");
    PropAMM propAmm;

    function setUp() public {
        // A bare test chain has no code at the two tokens' addresses, and `_addPair` refuses a
        // token address without code.
        vm.etch(USDC, address(new MockERC20()).code);
        vm.etch(USDT, address(new MockERC20()).code);

        propAmm = _deploy(_only(updater), new PropAMM.PairConfig[](0));
    }

    //------------------------------
    // initialize
    //------------------------------

    /// The updaters an instance starts with, and no others.
    function test_initialize_authorizesItsUpdaters() public {
        address[] memory updaters = new address[](2);
        updaters[0] = updater;
        updaters[1] = secondUpdater;
        PropAMM instance = _deploy(updaters, new PropAMM.PairConfig[](0));
        assertTrue(instance.isUpdater(updater));
        assertTrue(instance.isUpdater(secondUpdater));
        assertFalse(instance.isUpdater(owner));
    }

    /// An instance may start with nobody allowed to push quotes; the owner adds updaters later.
    function test_initialize_acceptsNoUpdaters() public {
        PropAMM instance = _deploy(new address[](0), _one(USDC, USDT, vault));
        assertFalse(instance.isUpdater(updater));
        assertEq(instance.getPairs().length, 1);
    }

    /// The updaters and pairs an instance starts with are on its own log, like the ones added
    /// later: each updater, then each pair.
    function test_initialize_logsEachUpdaterThenEachPair() public {
        // The implementation's CREATE must not be the call the expectation guards.
        address implementation = address(new PropAMM());
        address[] memory updaters = new address[](2);
        updaters[0] = updater;
        updaters[1] = secondUpdater;
        // `_proxy` deploys the proxy with this contract's next CREATE, so the emitter is known.
        address proxy = vm.computeCreateAddress(address(this), vm.getNonce(address(this)));
        vm.expectEmit(true, true, true, true, proxy);
        emit PropAMM.UpdaterAuthorized(updater);
        vm.expectEmit(true, true, true, true, proxy);
        emit PropAMM.UpdaterAuthorized(secondUpdater);
        vm.expectEmit(true, true, true, true, proxy);
        emit PropAMM.PairAdded(USDC, USDT, vault);
        PropAMM instance = _proxy(implementation, updaters, _one(USDC, USDT, vault));
        assertEq(address(instance), proxy, "predicted emitter");
    }

    /// `initialize` adds updaters the way `addUpdater` does: a duplicate or the zero address is
    /// refused rather than logged.
    function test_initialize_refusesADuplicateOrZeroUpdater() public {
        address implementation = address(new PropAMM());
        address[] memory twice = new address[](2);
        twice[0] = updater;
        twice[1] = updater;
        vm.expectRevert(abi.encodeWithSelector(UpdaterAlreadyAuthorized.selector, updater));
        _proxy(implementation, twice, new PropAMM.PairConfig[](0));

        vm.expectRevert(NoUpdater.selector);
        _proxy(implementation, _only(address(0)), new PropAMM.PairConfig[](0));
    }

    function test_initialize_listsThePairsItIsGivenWithTheirVaults() public {
        // The implementation is deployed before the expectation is set: a CREATE between
        // expectEmit and the call it guards would consume the expectation itself.
        address implementation = address(new PropAMM());
        // Reversed on purpose: initialize canonicalizes exactly like addPair does, and the event
        // carries the canonical order. The emitter is the proxy, whose address is not known until
        // it exists, so the expectation is not pinned to an address.
        vm.expectEmit(true, true, true, true);
        emit PropAMM.PairAdded(USDC, USDT, vault);
        PropAMM instance = _proxy(implementation, new address[](0), _one(USDT, USDC, vault));

        IPropAMM.TokenPair[] memory pairs = instance.getPairs();
        assertEq(pairs.length, 1);
        assertEq(pairs[0].token0, USDC);
        assertEq(pairs[0].token1, USDT);
        assertEq(instance.vaultFor(USDT, USDC), vault);
        assertEq(instance.vaultFor(USDC, USDT), vault);
        assertEq(instance.pairVaults(USDC_USDT_KEY), vault);
    }

    function test_initialize_refusesAPairWithNoVault() public {
        // Same as above: the implementation's CREATE must not be the call expectRevert guards.
        address implementation = address(new PropAMM());
        vm.expectRevert(abi.encodeWithSelector(NoVault.selector, USDC, USDT));
        _proxy(implementation, new address[](0), _one(USDC, USDT, address(0)));
    }

    function test_initialize_refusesAPairOfOneToken() public {
        address implementation = address(new PropAMM());
        vm.expectRevert(abi.encodeWithSelector(IdenticalTokens.selector, USDC));
        _proxy(implementation, new address[](0), _one(USDC, USDC, vault));
    }

    /// `initialize` runs `__Pausable_init`, and an instance upgraded onto this implementation
    /// without re-running it lands on the same default: open for business.
    function test_initialize_startsUnpaused() public view {
        assertFalse(propAmm.paused());
    }

    function test_initialize_startsWithNoPauser() public {
        assertFalse(propAmm.isPauser(owner));
        assertFalse(propAmm.isPauser(makeAddr("pauser")));
    }

    //------------------------------
    // pairs
    //------------------------------

    function test_getPairs_isEmptyUntilAPairIsAdded() public view {
        assertEq(propAmm.getPairs().length, 0);
    }

    function test_addPair_storesTheCanonicalPairAndItsVault() public {
        vm.expectEmit(true, true, true, true, address(propAmm));
        emit PropAMM.PairAdded(USDC, USDT, vault);
        vm.prank(owner);
        propAmm.addPair(USDT, USDC, vault);

        IPropAMM.TokenPair[] memory pairs = propAmm.getPairs();
        assertEq(pairs.length, 1);
        // Stored canonically ordered, whatever order they were passed in.
        assertEq(pairs[0].token0, USDC);
        assertEq(pairs[0].token1, USDT);
        assertEq(propAmm.pairVaults(USDC_USDT_KEY), vault);
        assertEq(propAmm.vaultFor(USDC, USDT), vault);
    }

    function test_addPair_refusesAZeroVault() public {
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(NoVault.selector, USDC, USDT));
        propAmm.addPair(USDC, USDT, address(0));
    }

    /// `getPairs` promises `token0 < token1`; a pair of one token would be listed as
    /// `token0 == token1`.
    function test_addPair_refusesTheSameTokenTwice() public {
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(IdenticalTokens.selector, USDC));
        propAmm.addPair(USDC, USDC, vault);
    }

    function test_addPair_refusesADuplicateInEitherOrder() public {
        vm.startPrank(owner);
        propAmm.addPair(USDC, USDT, vault);
        vm.expectRevert(abi.encodeWithSelector(PairAlreadyExists.selector, USDC, USDT));
        propAmm.addPair(USDT, USDC, otherVault);
        vm.stopPrank();
    }

    /// A token address with no code (a typo, another chain's token, zero) would be listed and
    /// reported active while every quote reverts on `decimals()`, and would trade at the lane's
    /// price for whatever is deployed there later.
    function test_addPair_refusesATokenWithoutCode() public {
        address ghost = makeAddr("ghost");
        vm.startPrank(owner);
        vm.expectRevert(abi.encodeWithSelector(NotAToken.selector, ghost));
        propAmm.addPair(ghost, USDT, vault);
        vm.expectRevert(abi.encodeWithSelector(NotAToken.selector, address(0)));
        propAmm.addPair(address(0), USDT, vault);
        vm.stopPrank();
        assertEq(propAmm.getPairs().length, 0);
    }

    /// Each side of the pair is checked, whichever the bad token sorts as: paired with a token at
    /// a lower address it is token1, and with one at a higher address, token0.
    function test_addPair_refusesATokenWithoutCodeOnEitherSide() public {
        address ghost = makeAddr("ghost");
        (address below, address above) = _tokensAroundAnyAddress();
        vm.startPrank(owner);
        vm.expectRevert(abi.encodeWithSelector(NotAToken.selector, ghost));
        propAmm.addPair(ghost, below, vault);
        vm.expectRevert(abi.encodeWithSelector(NotAToken.selector, ghost));
        propAmm.addPair(ghost, above, vault);
        vm.stopPrank();
    }

    /// The vault is an account, not a token: an EOA that holds inventory is a valid vault.
    function test_addPair_acceptsAVaultWithoutCode() public {
        vm.prank(owner);
        propAmm.addPair(USDC, USDT, makeAddr("eoa-vault"));
        assertEq(propAmm.getPairs().length, 1);
    }

    /// `_pricing` multiplies by `10**decimals`; past 36 a pair can overflow on every quote, so it
    /// is refused when listed rather than discovered at the first quote.
    function test_addPair_refusesMoreThan36Decimals() public {
        MockERC20 wide = new MockERC20();
        wide.setMeta("W", "W", 37);
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedDecimals.selector, address(wide), uint8(37)));
        propAmm.addPair(address(wide), USDT, vault);
    }

    /// On either side of the pair, like the check for code.
    function test_addPair_refusesMoreThan36DecimalsOnEitherSide() public {
        MockERC20 wide = new MockERC20();
        wide.setMeta("W", "W", 37);
        (address below, address above) = _tokensAroundAnyAddress();
        bytes memory tooWide = abi.encodeWithSelector(UnsupportedDecimals.selector, address(wide), uint8(37));
        vm.startPrank(owner);
        vm.expectRevert(tooWide);
        propAmm.addPair(address(wide), below, vault);
        vm.expectRevert(tooWide);
        propAmm.addPair(address(wide), above, vault);
        vm.stopPrank();
    }

    function test_addPair_accepts36Decimals() public {
        MockERC20 wide = new MockERC20();
        wide.setMeta("W", "W", 36);
        vm.prank(owner);
        propAmm.addPair(address(wide), USDT, vault);
        assertEq(propAmm.getPairs().length, 1);
    }

    function test_addPair_refusesATokenWithoutDecimals() public {
        address bad = address(new NoDecimalsToken());
        vm.prank(owner);
        vm.expectRevert();
        propAmm.addPair(bad, USDT, vault);
    }

    //------------------------------
    // setPairVault
    //------------------------------

    function test_setPairVault_movesThePairToAnotherVault() public {
        vm.startPrank(owner);
        propAmm.addPair(USDC, USDT, vault);

        vm.expectEmit(true, true, true, true, address(propAmm));
        emit PropAMM.PairVaultChanged(USDC, USDT, otherVault);
        propAmm.setPairVault(USDT, USDC, otherVault);
        vm.stopPrank();

        assertEq(propAmm.vaultFor(USDC, USDT), otherVault);
        assertEq(propAmm.pairVaults(USDC_USDT_KEY), otherVault);
        // The listing itself is untouched: same pair, new account behind it.
        assertEq(propAmm.getPairs().length, 1);
    }

    function test_setPairVault_refusesAnUnregisteredPair() public {
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedPair.selector, USDC, USDT));
        propAmm.setPairVault(USDC, USDT, vault);
    }

    function test_setPairVault_refusesAZeroVault() public {
        vm.startPrank(owner);
        propAmm.addPair(USDC, USDT, vault);
        vm.expectRevert(abi.encodeWithSelector(NoVault.selector, USDC, USDT));
        propAmm.setPairVault(USDC, USDT, address(0));
        vm.stopPrank();
    }

    /// Naming the vault the pair already has changes nothing, so it is refused: `PairVaultChanged`
    /// is what indexers move a pair's inventory on. In either token order, as everywhere.
    function test_setPairVault_refusesTheVaultThePairAlreadyHas() public {
        vm.startPrank(owner);
        propAmm.addPair(USDC, USDT, vault);

        vm.expectRevert(abi.encodeWithSelector(VaultUnchanged.selector, USDC, USDT, vault));
        propAmm.setPairVault(USDC, USDT, vault);
        vm.expectRevert(abi.encodeWithSelector(VaultUnchanged.selector, USDC, USDT, vault));
        propAmm.setPairVault(USDT, USDC, vault);
        vm.stopPrank();
    }

    //------------------------------
    // removePair
    //------------------------------

    function test_removePair_clearsTheVaultAndEmits() public {
        vm.startPrank(owner);
        propAmm.addPair(USDC, USDT, vault);

        vm.expectEmit(true, true, false, true, address(propAmm));
        emit PropAMM.PairRemoved(USDC, USDT);
        propAmm.removePair(USDT, USDC);
        vm.stopPrank();

        assertEq(propAmm.getPairs().length, 0);
        // Cleared, not left behind: the zero vault is what unregisters the pair, and one re-added
        // later must name its vault again rather than silently inherit this one.
        assertEq(propAmm.pairVaults(USDC_USDT_KEY), address(0));
        vm.expectRevert(abi.encodeWithSelector(UnsupportedPair.selector, USDC, USDT));
        propAmm.vaultFor(USDC, USDT);
    }

    /// A pair's quote goes with it, so one listed again in the same block is not priced from it.
    /// The updaters stay: they belong to the instance, not to the pair.
    /// Removing a pair leaves the updaters alone, and listing it again in the same block starts
    /// with no quote: listing clears the one it had.
    function test_removePair_keepsTheUpdatersAndRelistingStartsClean() public {
        vm.prank(owner);
        propAmm.addPair(USDC, USDT, vault);
        _pushQuote(propAmm, updater, USDC, USDT, 5e14, 1e18);
        MockERC20(USDT).mint(vault, 1e6);
        assertTrue(propAmm.isActive(USDC, USDT));

        vm.prank(owner);
        propAmm.removePair(USDC, USDT);
        assertFalse(propAmm.isActive(USDC, USDT), "unlisted");
        assertTrue(propAmm.isUpdater(updater), "the updater stays");
        // The quote is never priced from, but `latestQuote` does not check the listing: it
        // returns the quote as it was, and an updater can still replace it.
        (uint256 listed,) = _quote(5e14, 1e18);
        (uint256 kept, uint256[] memory keptExt) = propAmm.latestQuote(USDC_USDT_KEY);
        assertEq(kept, listed, "removal leaves the quote readable");
        assertEq(keptExt.length, 0);
        _pushQuote(propAmm, updater, USDC, USDT, 1e14, 2e18);
        (uint256 replaced,) = _quote(1e14, 2e18);
        (kept,) = propAmm.latestQuote(USDC_USDT_KEY);
        assertEq(kept, replaced, "an unlisted pair's quote can be replaced");
        assertFalse(propAmm.isActive(USDC, USDT));
        vm.expectRevert(abi.encodeWithSelector(UnsupportedPair.selector, USDC, USDT));
        propAmm.quote(USDC, USDT, 1e6);

        vm.prank(owner);
        propAmm.addPair(USDC, USDT, vault);
        (uint256 header,) = propAmm.latestQuote(USDC_USDT_KEY);
        assertEq(header, 0, "listing clears the quote");
        assertFalse(propAmm.isActive(USDC, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, USDC_USDT_KEY, 0));
        propAmm.quote(USDC, USDT, 1e6);
    }

    function test_removePair_refusesAnUnregisteredPair() public {
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedPair.selector, USDC, USDT));
        propAmm.removePair(USDC, USDT);
    }

    //------------------------------
    // access
    //------------------------------

    function test_nonOwnerCannotManageVaults() public {
        vm.prank(owner);
        propAmm.addPair(USDC, USDT, vault);
        // Real tokens, so the only reason `addPair` can revert below is the caller. Deployed up
        // front: a CREATE between expectRevert and the call it guards would consume the expectation.
        address tokenA = address(new MockERC20());
        address tokenB = address(new MockERC20());

        address rando = makeAddr("rando");
        // The exact error, not any revert, so a revert for any other reason cannot pass for
        // access control.
        bytes memory notOwner = abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, rando);
        vm.startPrank(rando);
        vm.expectRevert(notOwner);
        propAmm.addPair(tokenA, tokenB, vault);
        vm.expectRevert(notOwner);
        propAmm.setPairVault(USDC, USDT, rando);
        vm.expectRevert(notOwner);
        propAmm.removePair(USDC, USDT);
        vm.expectRevert(notOwner);
        propAmm.addUpdater(rando);
        vm.expectRevert(notOwner);
        propAmm.removeUpdater(updater);
        vm.stopPrank();
    }

    //------------------------------
    // Updaters
    //------------------------------

    function test_addUpdater_authorizesAndEmits() public {
        vm.expectEmit(true, true, true, true, address(propAmm));
        emit PropAMM.UpdaterAuthorized(secondUpdater);
        vm.prank(owner);
        propAmm.addUpdater(secondUpdater);
        assertTrue(propAmm.isUpdater(secondUpdater));
        assertTrue(propAmm.isUpdater(updater), "the first one stays");
    }

    /// Adding an updater it already has changes nothing, so it is refused rather than logged.
    function test_addUpdater_refusesAnUpdaterItHas() public {
        vm.prank(owner);
        vm.expectRevert(abi.encodeWithSelector(UpdaterAlreadyAuthorized.selector, updater));
        propAmm.addUpdater(updater);
    }

    /// Zero is never an updater: `update` would otherwise take a call with no `from`.
    function test_addUpdater_refusesTheZeroAddress() public {
        vm.prank(owner);
        vm.expectRevert(NoUpdater.selector);
        propAmm.addUpdater(address(0));
        assertFalse(propAmm.isUpdater(address(0)));
    }

    function test_removeUpdater_revokesAndEmits() public {
        vm.expectEmit(true, true, true, true, address(propAmm));
        emit PropAMM.UpdaterRevoked(updater);
        vm.prank(owner);
        propAmm.removeUpdater(updater);
        assertFalse(propAmm.isUpdater(updater));
    }

    /// Revoking an account that is not an updater would log a change that did not happen.
    function test_removeUpdater_refusesAnAccountThatIsNotOne() public {
        vm.startPrank(owner);
        vm.expectRevert(abi.encodeWithSelector(UpdaterNotAuthorized.selector, secondUpdater));
        propAmm.removeUpdater(secondUpdater);
        vm.expectRevert(abi.encodeWithSelector(UpdaterNotAuthorized.selector, address(0)));
        propAmm.removeUpdater(address(0));
        vm.stopPrank();
    }

    /// Rotating a key with no gap: add the new one, switch the updater to it, remove the old one.
    function test_updaters_rotateWithNoGap() public {
        vm.startPrank(owner);
        propAmm.addUpdater(secondUpdater);
        propAmm.removeUpdater(updater);
        vm.stopPrank();
        assertTrue(propAmm.isUpdater(secondUpdater));
        assertFalse(propAmm.isUpdater(updater));
    }

    //------------------------------
    // withdrawERC20
    //------------------------------

    function test_withdrawERC20_movesTheTokensAndEmits() public {
        MockERC20 token = new MockERC20();
        token.mint(address(propAmm), 1_000);
        address to = makeAddr("recipient");

        vm.expectEmit(true, true, false, true, address(propAmm));
        emit PropAMM.ERC20Withdrawn(address(token), to, 400);
        vm.prank(owner);
        propAmm.withdrawERC20(address(token), to, 400);
        assertEq(token.balanceOf(to), 400);
        assertEq(token.balanceOf(address(propAmm)), 600);
    }

    /// Refused for not being the owner's, by name. The withdrawal is of a token the instance
    /// holds, so with the owner check gone it would go through, not revert for want of a balance.
    function test_nonOwnerCannotWithdrawFunds() public {
        MockERC20 token = new MockERC20();
        token.mint(address(propAmm), 1_000);
        address rando = makeAddr("rando");
        vm.prank(rando);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, rando));
        propAmm.withdrawERC20(address(token), rando, 1);
    }

    /// The instance logs a change before it calls out to make it, so whatever the callee logs
    /// (or anything it calls back into) comes after, in the order things happened: a token's
    /// Transfer follows the withdrawal that caused it.
    function test_eventsComeBeforeTheCallsTheyAnnounce() public {
        MockERC20 token = new MockERC20();
        token.mint(address(propAmm), 1_000);
        vm.recordLogs();
        vm.prank(owner);
        propAmm.withdrawERC20(address(token), owner, 400);
        _assertInstanceLoggedFirst(PropAMM.ERC20Withdrawn.selector, address(token));
    }

    //------------------------------
    // addPauser / removePauser
    //------------------------------

    function test_addPauser_grantsAndEmits() public {
        address pauser = makeAddr("pauser");
        vm.expectEmit(true, false, false, true, address(propAmm));
        emit PropAMM.PauserAdded(pauser);
        vm.prank(owner);
        propAmm.addPauser(pauser);
        assertTrue(propAmm.isPauser(pauser));
    }

    function test_addPauser_keepsThePausersAlreadyThere() public {
        address first = makeAddr("first-pauser");
        address second = makeAddr("second-pauser");
        vm.startPrank(owner);
        propAmm.addPauser(first);
        propAmm.addPauser(second);
        vm.stopPrank();

        assertTrue(propAmm.isPauser(first));
        assertTrue(propAmm.isPauser(second));
    }

    function test_addPauser_refusesAPauserItAlreadyHas() public {
        address pauser = makeAddr("pauser");
        vm.startPrank(owner);
        propAmm.addPauser(pauser);
        vm.expectRevert(abi.encodeWithSelector(PauserAlreadyAuthorized.selector, pauser));
        propAmm.addPauser(pauser);
        vm.stopPrank();
        assertTrue(propAmm.isPauser(pauser));
    }

    function test_removePauser_revokesOnlyThatPauserAndEmits() public {
        address first = makeAddr("first-pauser");
        address second = makeAddr("second-pauser");
        vm.startPrank(owner);
        propAmm.addPauser(first);
        propAmm.addPauser(second);

        vm.expectEmit(true, false, false, true, address(propAmm));
        emit PropAMM.PauserRemoved(first);
        propAmm.removePauser(first);
        vm.stopPrank();

        assertFalse(propAmm.isPauser(first));
        assertTrue(propAmm.isPauser(second));
    }

    function test_removePauser_refusesAnAccountThatIsNotAPauser() public {
        address pauser = makeAddr("pauser");
        vm.startPrank(owner);
        vm.expectRevert(abi.encodeWithSelector(PauserNotAuthorized.selector, pauser));
        propAmm.removePauser(pauser);

        propAmm.addPauser(pauser);
        propAmm.removePauser(pauser);
        vm.expectRevert(abi.encodeWithSelector(PauserNotAuthorized.selector, pauser));
        propAmm.removePauser(pauser);
        vm.stopPrank();
    }

    /// Pins the layout: `isPauser` stays at slot 3, right after the retired registry slot, which
    /// it leaves alone, and a pauser does not read as an updater.
    function test_addPauser_writesSlotThreeAndLeavesSlotTwoAlone() public {
        address pauser = makeAddr("pauser");
        bytes32 slotTwo = vm.load(address(propAmm), bytes32(uint256(2)));
        vm.prank(owner);
        propAmm.addPauser(pauser);

        bytes32 entry = keccak256(abi.encode(pauser, uint256(3)));
        assertEq(uint256(vm.load(address(propAmm), entry)), 1);
        assertEq(vm.load(address(propAmm), bytes32(uint256(2))), slotTwo);
        assertFalse(propAmm.isUpdater(pauser));
    }

    function test_addAndRemovePauser_workWhilePaused() public {
        vm.prank(owner);
        propAmm.pause();

        address pauser = makeAddr("pauser");
        vm.startPrank(owner);
        propAmm.addPauser(pauser);
        assertTrue(propAmm.isPauser(pauser));
        propAmm.removePauser(pauser);
        vm.stopPrank();
        assertFalse(propAmm.isPauser(pauser));
    }

    function test_addAndRemovePauser_onlyTheOwner() public {
        address pauser = makeAddr("pauser");
        address other = makeAddr("other-pauser");
        vm.startPrank(owner);
        propAmm.addPauser(pauser);
        propAmm.addPauser(other);
        vm.stopPrank();

        address rando = makeAddr("rando");
        vm.prank(rando);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, rando));
        propAmm.addPauser(rando);
        vm.prank(rando);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, rando));
        propAmm.removePauser(pauser);

        vm.prank(pauser);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, pauser));
        propAmm.addPauser(rando);
        vm.prank(pauser);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, pauser));
        propAmm.removePauser(other);

        assertFalse(propAmm.isPauser(rando));
        assertTrue(propAmm.isPauser(pauser));
        assertTrue(propAmm.isPauser(other));
    }

    /// An existing instance can upgrade and add a pauser in one transaction.
    function test_addPauser_inTheUpgradeTransaction() public {
        address pauser = makeAddr("pauser");
        address newImplementation = address(new PropAMM());

        vm.prank(owner);
        propAmm.upgradeToAndCall(newImplementation, abi.encodeCall(PropAMM.addPauser, (pauser)));

        assertEq(
            address(uint160(uint256(vm.load(address(propAmm), ERC1967Utils.IMPLEMENTATION_SLOT)))), newImplementation
        );
        assertTrue(propAmm.isPauser(pauser));

        vm.prank(pauser);
        propAmm.pause();
        assertTrue(propAmm.paused());
    }

    //------------------------------
    // Helpers
    //------------------------------

    /// Reads the logs recorded since the last read, which must be exactly two: the instance's
    /// `topic0`, then one from `callee`.
    function _assertInstanceLoggedFirst(bytes32 topic0, address callee) internal view {
        Vm.Log[] memory logs = vm.getRecordedLogs();
        assertEq(logs.length, 2, "expected the instance's event and the callee's");
        assertEq(logs[0].emitter, address(propAmm), "the callee logged first");
        assertEq(logs[0].topics[0], topic0);
        assertEq(logs[1].emitter, callee);
    }

    /// Two tokens that any ordinary address sorts between: one just past the precompiles' range,
    /// one at the highest address there is. Call it before setting an expectation, since it
    /// deploys.
    function _tokensAroundAnyAddress() internal returns (address below, address above) {
        below = address(0x1000);
        above = address(type(uint160).max);
        bytes memory code = address(new MockERC20()).code;
        vm.etch(below, code);
        vm.etch(above, code);
    }

    function _deploy(address[] memory updaters, PropAMM.PairConfig[] memory pairs) internal returns (PropAMM) {
        return _proxy(address(new PropAMM()), updaters, pairs);
    }

    /// PropAMM is UUPS: the implementation holds no state, all calls go through the proxy. Split
    /// from `_deploy` so a test can put the implementation's CREATE before a cheatcode expectation
    /// and leave the proxy's CREATE, which runs initialize, as the call the expectation guards.
    function _proxy(address implementation, address[] memory updaters, PropAMM.PairConfig[] memory pairs)
        internal
        returns (PropAMM)
    {
        return PropAMM(
            address(new ERC1967Proxy(implementation, abi.encodeCall(PropAMM.initialize, (owner, updaters, pairs))))
        );
    }

    function _one(address tokenX, address tokenY, address vault_)
        internal
        pure
        returns (PropAMM.PairConfig[] memory pairs)
    {
        pairs = new PropAMM.PairConfig[](1);
        pairs[0] = _pair(tokenX, tokenY, vault_);
    }
}
