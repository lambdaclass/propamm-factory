// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Test} from "forge-std/Test.sol";
import {Ownable} from "@openzeppelin/contracts/access/Ownable.sol";
import {Initializable} from "@openzeppelin/contracts-upgradeable/proxy/utils/Initializable.sol";
import {PropAMM, NotAToken, UnauthorizedPauser, UpdaterAlreadyAuthorized} from "../src/PropAMM.sol";
import {CreationIsDisabled, PropAMMFactory} from "../src/PropAMMFactory.sol";
import {IPropAMM} from "../src/interfaces/IPropAMM.sol";
import {MockERC20} from "./mocks/MockERC20.sol";

contract PropAMMFactoryTest is Test {
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;

    /// The owner every test creates with: the test contract itself, so it can call the instance's
    /// owner-only functions without pranking. Creating one for someone else, which is what the
    /// parameter is for, is covered by test_createPropAMM_ownerIsTheParamNotTheCreator.
    address owner = address(this);
    /// The factory's own owner, the one account that can disable creation. Deliberately not
    /// `owner`, so tests can tell the two apart.
    address factoryOwner = makeAddr("factory-owner");
    address vault = makeAddr("vault");
    address updater = makeAddr("updater");
    address secondUpdater = makeAddr("second-updater");
    PropAMMFactory factory;
    /// The updaters every test creates with, more than one so the plural path is the default.
    address[] updaters;
    /// The pairs every test creates with: USDC/USDT on `vault`.
    PropAMM.PairConfig[] pairs;
    /// MockERC20's runtime, etched wherever a test lists a token: `_addPair` refuses a token
    /// address without code, and the mainnet addresses below have none on a bare test chain.
    bytes tokenCode;

    function setUp() public {
        tokenCode = address(new MockERC20()).code;
        vm.etch(USDC, tokenCode);
        vm.etch(USDT, tokenCode);
        factory = new PropAMMFactory(factoryOwner);
        updaters.push(updater);
        updaters.push(secondUpdater);
        pairs.push(PropAMM.PairConfig({token0: USDC, token1: USDT, vault: vault}));
    }

    function test_createPropAMM_deploysAtComputedAddress() public {
        address predicted = factory.computeAddress(address(this), owner, updaters, pairs);
        address propAmm = factory.createPropAMM(owner, updaters, pairs);
        assertEq(propAmm, predicted);
        assertGt(propAmm.code.length, 0);
    }

    function test_createPropAMM_registersInstance() public {
        address propAmm = factory.createPropAMM(owner, updaters, pairs);
        assertEq(factory.allPropAMMsLength(), 1);
        assertEq(factory.allPropAMMs(0), propAmm);
        address[] memory mine = factory.propAMMsOf(address(this));
        assertEq(mine.length, 1);
        assertEq(mine[0], propAmm);
    }

    function test_createPropAMM_setsPairsAndVault() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        IPropAMM.TokenPair[] memory got = propAmm.getPairs();
        assertEq(got.length, 1);
        assertEq(got[0].token0, USDC);
        assertEq(got[0].token1, USDT);
        assertEq(propAmm.vaultFor(USDC, USDT), vault);
    }

    /// The updaters are the instance's own, not the factory's: the factory is never one.
    function test_createPropAMM_authorizesEveryUpdater() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        assertTrue(propAmm.isUpdater(updater));
        assertTrue(propAmm.isUpdater(secondUpdater));
        // Only the addresses passed in, nothing else.
        assertFalse(propAmm.isUpdater(address(this)));
        assertFalse(propAmm.isUpdater(address(factory)));
    }

    /// An instance may start out with nobody allowed to push quotes; the owner can add updaters
    /// later, so an empty set is a valid way to create one.
    function test_createPropAMM_acceptsNoUpdaters() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, new address[](0), pairs));
        assertFalse(propAmm.isUpdater(updater));
    }

    /// Pairs listed at creation go through the same `_addPair` check as `addPair`.
    function test_createPropAMM_refusesATokenWithoutCode() public {
        address ghost = makeAddr("ghost");
        PropAMM.PairConfig[] memory p = new PropAMM.PairConfig[](1);
        p[0] = PropAMM.PairConfig({token0: ghost, token1: USDC, vault: vault});
        vm.expectRevert(abi.encodeWithSelector(NotAToken.selector, ghost));
        factory.createPropAMM(owner, updaters, p);
    }

    /// `initialize` adds updaters the way `addUpdater` does, so one listed twice is refused rather
    /// than logged twice.
    function test_createPropAMM_refusesADuplicateUpdater() public {
        address[] memory twice = new address[](2);
        twice[0] = updater;
        twice[1] = updater;
        vm.expectRevert(abi.encodeWithSelector(UpdaterAlreadyAuthorized.selector, updater));
        factory.createPropAMM(owner, twice, pairs);
    }

    /// A creation's events, in this order: the instance's own configuration (each updater, then
    /// each pair; emitted inside initialize, so from the predicted address, before the proxy
    /// constructor returns), then the factory's PropAMMCreated. The creation event names neither
    /// updaters, pairs nor vaults; the instance's own events are where indexers read them.
    function test_createPropAMM_emitsTheInstancesConfigurationThenCreated() public {
        address predicted = factory.computeAddress(address(this), owner, updaters, pairs);
        vm.expectEmit(true, true, true, true, predicted);
        emit PropAMM.UpdaterAuthorized(updater);
        vm.expectEmit(true, true, true, true, predicted);
        emit PropAMM.UpdaterAuthorized(secondUpdater);
        vm.expectEmit(true, true, true, true, predicted);
        emit PropAMM.PairAdded(USDC, USDT, vault);
        vm.expectEmit(true, true, true, true, address(factory));
        emit PropAMMFactory.PropAMMCreated(predicted, address(this), owner);
        factory.createPropAMM(owner, updaters, pairs);
    }

    /// The event names the owner the creator chose, not the creator: an owner finds the instances
    /// made for it by the event's third topic, whoever sent the transaction.
    function test_createPropAMM_createdEventNamesTheOwner() public {
        address theirOwner = makeAddr("their-owner");
        address predicted = factory.computeAddress(address(this), theirOwner, updaters, pairs);
        vm.expectEmit(true, true, true, true, address(factory));
        emit PropAMMFactory.PropAMMCreated(predicted, address(this), theirOwner);
        factory.createPropAMM(theirOwner, updaters, pairs);
    }

    function test_createPropAMM_revertsOnDuplicate() public {
        factory.createPropAMM(owner, updaters, pairs);
        vm.expectRevert();
        factory.createPropAMM(owner, updaters, pairs);
    }

    function test_createPropAMM_differentCreatorsGetDifferentAddresses() public {
        address propAmm = factory.createPropAMM(owner, updaters, pairs);
        vm.prank(makeAddr("someone-else"));
        address other = factory.createPropAMM(owner, updaters, pairs);
        assertTrue(propAmm != other);
    }

    /// The address commits to the updater set, so the same creator can deploy one instance per
    /// set, and the order they list them in is part of that set; computeAddress predicts each.
    /// (The initialize call alone already tells the sets apart; this does not check the salt.)
    function test_createPropAMM_differentUpdaterSetsGetDifferentAddresses() public {
        address propAmm = factory.createPropAMM(owner, updaters, pairs);

        address[] memory justOne = new address[](1);
        justOne[0] = updater;
        address fewer = factory.createPropAMM(owner, justOne, pairs);

        address[] memory reversed = new address[](2);
        reversed[0] = secondUpdater;
        reversed[1] = updater;
        address swapped = factory.createPropAMM(owner, reversed, pairs);

        assertTrue(propAmm != fewer);
        assertTrue(propAmm != swapped);
        assertTrue(fewer != swapped);
        assertEq(factory.computeAddress(address(this), owner, updaters, pairs), propAmm);
        assertEq(factory.computeAddress(address(this), owner, justOne, pairs), fewer);
        assertEq(factory.computeAddress(address(this), owner, reversed, pairs), swapped);
    }

    /// Every instance is a proxy over the factory's single implementation, but keeps its own
    /// state, so one instance's pairs are invisible to another.
    function test_instancesShareTheImplementationButNotState() public {
        PropAMM first = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        vm.prank(makeAddr("someone-else"));
        PropAMM second = PropAMM(factory.createPropAMM(owner, updaters, pairs));

        assertGt(address(factory.implementation()).code.length, 0);
        assertEq(first.getPairs().length, 1);

        vm.prank(address(this));
        first.addPair(_token("token-a"), _token("token-b"), vault);
        assertEq(first.getPairs().length, 2);
        assertEq(second.getPairs().length, 1);
    }

    /// Ownership comes from the parameter, not the caller: one account can create an instance for
    /// another, and keeps no rights over what it deployed.
    function test_createPropAMM_ownerIsTheParamNotTheCreator() public {
        address theirOwner = makeAddr("their-owner");
        address tokenA = _token("token-a");
        address tokenB = _token("token-b");
        PropAMM propAmm = PropAMM(factory.createPropAMM(theirOwner, updaters, pairs));

        assertEq(propAmm.owner(), theirOwner);

        // The creator is not the owner, so the owner-only functions are closed to it.
        vm.expectRevert();
        propAmm.addPair(tokenA, tokenB, vault);

        // The factory's index is keyed on whoever created the instance, not on its owner.
        address[] memory created = factory.propAMMsOf(address(this));
        assertEq(created.length, 1);
        assertEq(created[0], address(propAmm));
        assertEq(factory.propAMMsOf(theirOwner).length, 0);
    }

    /// The salt commits to the owner too, so one creator can deploy an instance per owner with
    /// otherwise identical parameters.
    function test_createPropAMM_differentOwnersGetDifferentAddresses() public {
        address propAmm = factory.createPropAMM(owner, updaters, pairs);
        address other = factory.createPropAMM(makeAddr("another-owner"), updaters, pairs);
        assertTrue(propAmm != other);
    }

    /// The salt commits to each pair's vault, so the same pairs behind a different account are a
    /// different instance, and computeAddress predicts each correctly.
    function test_createPropAMM_differentVaultsGetDifferentAddresses() public {
        address otherVault = makeAddr("other-vault");
        PropAMM.PairConfig[] memory elsewhere = new PropAMM.PairConfig[](1);
        elsewhere[0] = PropAMM.PairConfig({token0: USDC, token1: USDT, vault: otherVault});

        address predictedHere = factory.computeAddress(address(this), owner, updaters, pairs);
        address predictedThere = factory.computeAddress(address(this), owner, updaters, elsewhere);
        assertTrue(predictedHere != predictedThere);

        address here = factory.createPropAMM(owner, updaters, pairs);
        address there = factory.createPropAMM(owner, updaters, elsewhere);
        assertEq(here, predictedHere);
        assertEq(there, predictedThere);
        assertEq(PropAMM(here).vaultFor(USDC, USDT), vault);
        assertEq(PropAMM(there).vaultFor(USDC, USDT), otherVault);
    }

    /// Several pairs at creation, each on its own vault, and one pair may reuse another's.
    function test_createPropAMM_listsEachPairWithItsOwnVault() public {
        address wbtc = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
        address weth = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
        address vaultB = makeAddr("vault-b");
        vm.etch(wbtc, tokenCode);
        vm.etch(weth, tokenCode);
        PropAMM.PairConfig[] memory three = new PropAMM.PairConfig[](3);
        three[0] = PropAMM.PairConfig({token0: USDC, token1: USDT, vault: vault});
        three[1] = PropAMM.PairConfig({token0: weth, token1: USDC, vault: vaultB});
        three[2] = PropAMM.PairConfig({token0: wbtc, token1: USDC, vault: vaultB});

        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, three));
        assertEq(propAmm.getPairs().length, 3);
        assertEq(propAmm.vaultFor(USDC, USDT), vault);
        assertEq(propAmm.vaultFor(weth, USDC), vaultB);
        assertEq(propAmm.vaultFor(wbtc, USDC), vaultB);
    }

    /// Rotating a key with no gap: add the new one, then remove the old.
    function test_ownerCanManageUpdaters() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address newUpdater = makeAddr("new-updater");
        propAmm.addUpdater(newUpdater);
        propAmm.removeUpdater(updater);
        assertTrue(propAmm.isUpdater(newUpdater));
        assertFalse(propAmm.isUpdater(updater));
    }

    function test_ownerCanManagePairs() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address tokenA = _token("token-a");
        address tokenB = _token("token-b");
        propAmm.addPair(tokenA, tokenB, vault);
        assertEq(propAmm.getPairs().length, 2);
        propAmm.removePair(USDC, USDT);
        IPropAMM.TokenPair[] memory got = propAmm.getPairs();
        assertEq(got.length, 1);
        (address token0, address token1) = uint160(tokenA) < uint160(tokenB) ? (tokenA, tokenB) : (tokenB, tokenA);
        assertEq(got[0].token0, token0);
        assertEq(got[0].token1, token1);
    }

    function test_ownerCanUpgradeTheirInstance() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address newImplementation = address(new PropAMM());

        propAmm.upgradeToAndCall(newImplementation, "");

        // State survives, and the instance is no longer on the factory's implementation.
        assertEq(propAmm.getPairs().length, 1);
        assertEq(propAmm.owner(), address(this));
        assertTrue(newImplementation != address(factory.implementation()));
    }

    function test_nonOwnerCannotManage() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address rando = makeAddr("rando");
        // Deployed up front: a CREATE between expectRevert and the call it guards would consume
        // the expectation itself.
        address newImplementation = address(new PropAMM());

        // A token the instance holds, so the withdrawal below has something to take: against a
        // token with no code it would revert whoever called, and prove nothing about access.
        MockERC20 held = new MockERC20();
        held.mint(address(propAmm), 1e18);
        // Real tokens: `addPair` refuses an address without code whoever calls.
        address tokenA = _token("token-a");
        address tokenB = _token("token-b");
        // The reason is pinned on every call: a bare expectRevert passes on any failure, the
        // owner check or not.
        bytes memory notOwner = abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, rando);

        vm.startPrank(rando);
        vm.expectRevert(notOwner);
        propAmm.addUpdater(rando);
        vm.expectRevert(notOwner);
        propAmm.removeUpdater(updater);
        vm.expectRevert(notOwner);
        propAmm.addPair(tokenA, tokenB, vault);
        vm.expectRevert(notOwner);
        propAmm.removePair(USDC, USDT);
        vm.expectRevert(notOwner);
        propAmm.setPairVault(USDC, USDT, rando);
        vm.expectRevert(notOwner);
        propAmm.upgradeToAndCall(newImplementation, "");
        // `pause` is open to pausers too, so it has its own error.
        vm.expectRevert(abi.encodeWithSelector(UnauthorizedPauser.selector, rando));
        propAmm.pause();
        vm.expectRevert(notOwner);
        propAmm.unpause();
        vm.expectRevert(notOwner);
        propAmm.addPauser(rando);
        vm.expectRevert(notOwner);
        propAmm.removePauser(rando);
        vm.expectRevert(notOwner);
        propAmm.withdrawERC20(address(held), rando, 1);
        vm.expectRevert(notOwner);
        propAmm.transferOwnership(rando);
        vm.stopPrank();
    }

    /// An instance is set up once, by the factory, and nobody can set it up again: not with
    /// `initialize`, and not with a migration step. An instance re-initialized by a caller would
    /// be theirs, with keys of their choosing pricing fills out of vaults that have approved it.
    function test_nobodyCanReinitializeAFactoryInstance() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address rando = makeAddr("rando");

        // No pairs, so nothing but the initializer guard can refuse the call.
        vm.startPrank(rando);
        vm.expectRevert(Initializable.InvalidInitialization.selector);
        propAmm.initialize(rando, _rando(rando), new PropAMM.PairConfig[](0));
        vm.stopPrank();
        // The migration step `reinitializeV2(address)` is gone: its selector appears nowhere in
        // the implementation's code, so no dispatch can reach it, and the owner's call reverts.
        bytes4 gone = bytes4(keccak256("reinitializeV2(address)"));
        bytes memory code = address(factory.implementation()).code;
        for (uint256 i = 0; i + 4 <= code.length; i++) {
            bytes4 word = bytes4(code[i]) | (bytes4(code[i + 1]) >> 8) | (bytes4(code[i + 2]) >> 16)
                | (bytes4(code[i + 3]) >> 24);
            assertTrue(word != gone, "reinitializeV2's selector is in the implementation");
        }
        vm.prank(owner);
        (bool ok,) = address(propAmm).call(abi.encodeWithSelector(gone, rando));
        assertFalse(ok);

        assertEq(propAmm.owner(), owner);
        assertFalse(propAmm.isUpdater(rando));
    }

    function test_constructor_setsFactoryOwnerWithCreationOpen() public view {
        assertEq(factory.owner(), factoryOwner);
        assertFalse(factory.creationDisabled());
    }

    function test_constructor_revertsOnZeroOwner() public {
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableInvalidOwner.selector, address(0)));
        new PropAMMFactory(address(0));
    }

    /// The factory's owner can stop creation, and has no say over the instances themselves.
    function test_factoryOwnerCannotManageInstances() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        vm.prank(factoryOwner);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, factoryOwner));
        propAmm.addPair(_token("token-a"), _token("token-b"), vault);
    }

    function test_disableCreation_emitsAndStopsCreation() public {
        vm.expectEmit(true, true, true, true, address(factory));
        emit PropAMMFactory.CreationDisabled();
        vm.prank(factoryOwner);
        factory.disableCreation();

        assertTrue(factory.creationDisabled());
        vm.expectRevert(CreationIsDisabled.selector);
        factory.createPropAMM(owner, updaters, pairs);
        assertEq(factory.allPropAMMsLength(), 0);
    }

    /// Only the factory's owner: not an outsider, and not the owner of an instance it created.
    function test_disableCreation_onlyFactoryOwner() public {
        factory.createPropAMM(owner, updaters, pairs);
        address rando = makeAddr("rando");

        vm.prank(rando);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, rando));
        factory.disableCreation();
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, owner));
        factory.disableCreation();

        assertFalse(factory.creationDisabled());
        factory.createPropAMM(makeAddr("another-owner"), updaters, pairs);
        assertEq(factory.allPropAMMsLength(), 2);
    }

    /// Disabling is one-way: calling it again reverts rather than emitting a second event, and a
    /// new owner inherits a factory that stays disabled, with no way to turn creation back on.
    function test_disableCreation_isIrrevocable() public {
        vm.prank(factoryOwner);
        factory.disableCreation();

        vm.prank(factoryOwner);
        vm.expectRevert(CreationIsDisabled.selector);
        factory.disableCreation();

        address newOwner = makeAddr("new-factory-owner");
        vm.prank(factoryOwner);
        factory.transferOwnership(newOwner);
        vm.prank(newOwner);
        factory.acceptOwnership();

        assertEq(factory.owner(), newOwner);
        assertTrue(factory.creationDisabled());
        vm.prank(newOwner);
        vm.expectRevert(CreationIsDisabled.selector);
        factory.createPropAMM(owner, updaters, pairs);
    }

    /// Disabling stops new instances only. Those already created stay listed and stay their
    /// owners' to manage and upgrade, and computeAddress still names where they live.
    function test_disableCreation_leavesExistingInstancesAlone() public {
        PropAMM propAmm = PropAMM(factory.createPropAMM(owner, updaters, pairs));
        address newImplementation = address(new PropAMM());

        vm.prank(factoryOwner);
        factory.disableCreation();

        assertEq(factory.allPropAMMsLength(), 1);
        assertEq(factory.allPropAMMs(0), address(propAmm));
        assertEq(factory.propAMMsOf(address(this))[0], address(propAmm));
        assertEq(factory.computeAddress(address(this), owner, updaters, pairs), address(propAmm));

        propAmm.addPair(_token("token-a"), _token("token-b"), vault);
        assertEq(propAmm.getPairs().length, 2);
        propAmm.upgradeToAndCall(newImplementation, "");
        assertEq(propAmm.owner(), owner);
    }

    /// Ownership moves in two steps: the account named holds no power until it accepts.
    function test_transferOwnership_isTwoStep() public {
        address newOwner = makeAddr("new-factory-owner");
        vm.prank(factoryOwner);
        factory.transferOwnership(newOwner);

        assertEq(factory.owner(), factoryOwner);
        assertEq(factory.pendingOwner(), newOwner);
        vm.prank(newOwner);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, newOwner));
        factory.disableCreation();

        vm.prank(newOwner);
        factory.acceptOwnership();
        assertEq(factory.owner(), newOwner);

        vm.prank(factoryOwner);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, factoryOwner));
        factory.disableCreation();
        vm.prank(newOwner);
        factory.disableCreation();
        assertTrue(factory.creationDisabled());
    }

    /// Renouncing ownership is the opposite commitment: nobody can disable creation afterwards,
    /// so the factory stays open for good.
    function test_renounceOwnership_leavesCreationOpenForGood() public {
        vm.prank(factoryOwner);
        factory.renounceOwnership();

        assertEq(factory.owner(), address(0));
        vm.prank(factoryOwner);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, factoryOwner));
        factory.disableCreation();

        assertFalse(factory.creationDisabled());
        factory.createPropAMM(owner, updaters, pairs);
        assertEq(factory.allPropAMMsLength(), 1);
    }

    /// A labelled address with token code, so `_addPair` accepts it. Etches only (no CREATE), so
    /// it is safe between a cheatcode expectation and the call it guards.
    function _token(string memory label) internal returns (address t) {
        t = makeAddr(label);
        vm.etch(t, tokenCode);
    }

    /// A list of one updater.
    function _rando(address account) internal pure returns (address[] memory list) {
        list = new address[](1);
        list[0] = account;
    }
}
