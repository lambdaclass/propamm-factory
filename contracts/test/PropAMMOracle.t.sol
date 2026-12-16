// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Vm, stdError} from "forge-std/Test.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {Math} from "@openzeppelin/contracts/utils/math/Math.sol";
import {
    PropAMM,
    InvalidBatch,
    InvalidExtLength,
    InvalidHeader,
    InvalidMid,
    QuoteExpired,
    SpreadTooWide,
    StaleQuote,
    UnauthorizedUpdater,
    UnsupportedUpdateFlags,
    UnsupportedPair,
    UnsupportedUpdateVersion,
    WrongBlock
} from "../src/PropAMM.sol";
import {IPropAMMOracle} from "../src/interfaces/IPropAMMOracle.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {Quotes} from "./utils/Quotes.sol";

/// The instance's own quotes: who may write one, what `update` and `updateMany` accept, and how a
/// stored quote prices and goes stale. Tokens sit at their mainnet addresses, as in the pricing
/// tests:
///     WBTC (0x22) < USDC (0xA0) < WETH (0xC0) < USDT (0xdA)
contract PropAMMOracleTest is Quotes {
    address constant WBTC = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    /// The mainnet registry an instance created before the in-contract oracle read prices from,
    /// and still holds in slot 2 after the upgrade.
    address constant OLD_REGISTRY = 0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81;

    uint256 constant SPREAD_SCALE = 1e18;
    /// Where the updaters and the quotes live: appended after slots 0 to 3, which an upgraded
    /// instance already uses (slot 3 is `isPauser`).
    uint256 constant PAIRS_SLOT = 0;
    uint256 constant VAULTS_SLOT = 1;
    uint256 constant PAUSERS_SLOT = 3;
    uint256 constant UPDATERS_SLOT = 4;
    uint256 constant QUOTES_SLOT = 5;

    address owner = makeAddr("owner");
    address vault = makeAddr("vault");
    address updater = makeAddr("updater");
    address secondUpdater = makeAddr("second-updater");
    address stranger = makeAddr("stranger");

    PropAMM propAmm;
    uint256 wethUsdt;
    uint256 wethUsdc;
    uint256 wbtcUsdc;

    function setUp() public {
        _deployToken(WBTC, 8);
        _deployToken(USDC, 6);
        _deployToken(WETH, 18);
        _deployToken(USDT, 6);

        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](3);
        pairs[0] = _pair(WETH, USDT, vault);
        pairs[1] = _pair(WETH, USDC, vault);
        pairs[2] = _pair(WBTC, USDC, vault);
        propAmm = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, _only(updater), pairs))
                )
            )
        );
        wethUsdt = _keyOf(WETH, USDT);
        wethUsdc = _keyOf(WETH, USDC);
        wbtcUsdc = _keyOf(WBTC, USDC);

        MockToken(USDT).mint(vault, 1_600_000e6);
        MockToken(USDC).mint(vault, 1_600_000e6);
        vm.startPrank(vault);
        MockToken(USDT).approve(address(propAmm), type(uint256).max);
        MockToken(USDC).approve(address(propAmm), type(uint256).max);
        vm.stopPrank();
    }

    //------------------------------
    // Layout
    //------------------------------

    /// Every slot holds what an upgraded instance already keeps there, and the new state lands
    /// after it: the pair list at 0, the vaults at 1, the retired registry at 2 (never read),
    /// the pausers at 3, the updaters at 4 and the quotes at 5, a wide `mid` in `inlineExt[0]`
    /// right after its header.
    function test_storage_writesWhereTheLayoutSays() public {
        address pauser = makeAddr("pauser");
        vm.prank(owner);
        propAmm.addPauser(pauser);
        assertEq(vm.load(address(propAmm), bytes32(uint256(2))), bytes32(0), "a new instance leaves slot 2 empty");
        vm.store(address(propAmm), bytes32(uint256(2)), bytes32(uint256(uint160(OLD_REGISTRY))));
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1e40);
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");

        assertEq(uint256(vm.load(address(propAmm), bytes32(uint256(PAIRS_SLOT)))), 3, "tokenPairs.length");
        bytes32 firstPair = keccak256(abi.encode(PAIRS_SLOT));
        assertEq(address(uint160(uint256(vm.load(address(propAmm), firstPair)))), WETH < USDT ? WETH : USDT, "token0");
        bytes32 vaultSlot = keccak256(abi.encode(wethUsdt, VAULTS_SLOT));
        assertEq(address(uint160(uint256(vm.load(address(propAmm), vaultSlot)))), vault, "pairVaults");
        assertEq(vm.load(address(propAmm), bytes32(uint256(2))), bytes32(uint256(uint160(OLD_REGISTRY))), "slot 2");
        assertEq(uint256(vm.load(address(propAmm), keccak256(abi.encode(pauser, PAUSERS_SLOT)))), 1, "isPauser");
        assertEq(uint256(vm.load(address(propAmm), keccak256(abi.encode(updater, PAUSERS_SLOT)))), 0, "pauser");
        assertEq(uint256(vm.load(address(propAmm), keccak256(abi.encode(updater, UPDATERS_SLOT)))), 1, "isUpdater");
        assertEq(uint256(vm.load(address(propAmm), keccak256(abi.encode(pauser, UPDATERS_SLOT)))), 0, "updater");
        bytes32 quoteBase = keccak256(abi.encode(wethUsdt, QUOTES_SLOT));
        assertEq(uint256(vm.load(address(propAmm), quoteBase)), header, "header");
        assertEq(uint256(vm.load(address(propAmm), bytes32(uint256(quoteBase) + 1))), 1e40, "inlineExt[0]");
        assertFalse(propAmm.isUpdater(pauser), "a pauser is not an updater");
        assertFalse(propAmm.isPauser(updater), "an updater is not a pauser");
        assertEq(propAmm.quote(WETH, USDT, 0), 0, "prices with slot 2 set");
    }

    //------------------------------
    // update: what is stored, and how it prices
    //------------------------------

    /// The header is stored as given, and the pair prices from its `delta` and `mid`: 1 WETH at
    /// 1600 less 5 bps less a thousandth of the impact, as in the pricing tests.
    function test_update_storesTheHeaderAndPricesFromIt() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");

        (uint256 stored, uint256[] memory storedExt) = propAmm.latestQuote(wethUsdt);
        assertEq(stored, header);
        assertEq(storedExt.length, 0);
        assertTrue(propAmm.isActive(WETH, USDT));
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
    }

    /// A `mid` past 128 bits travels in `ext[0]`, and prices the same as it would inline.
    function test_update_storesAWideMidAndPricesFromIt() public {
        (uint256 header, uint256[] memory ext) = _quote(0, 1e60);
        assertEq(ext.length, 1);
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");
        MockToken(USDT).mint(vault, 1e50);

        (uint256 stored, uint256[] memory storedExt) = propAmm.latestQuote(wethUsdt);
        assertEq(stored, header);
        assertEq(storedExt.length, 1);
        assertEq(storedExt[0], 1e60);
        assertGt(propAmm.quote(WETH, USDT, 1e18), 0);
    }

    /// The last quote replaces the one before, ext included: after a wide `mid`, an inline one
    /// prices, and the wide word left in place is not read.
    function test_update_replacesTheLastQuote() public {
        _pushQuote(propAmm, updater, WETH, USDT, 0, 1e40);
        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        (, uint256[] memory ext) = propAmm.latestQuote(wethUsdt);
        assertEq(ext.length, 0);
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
    }

    /// `meta` is the updater's (a quote id, say): the contract stores nothing of it.
    function test_update_ignoresMeta() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, hex"0101000000000000abcd");
        (uint256 withMeta,) = propAmm.latestQuote(wethUsdt);
        uint256 quoted = propAmm.quote(WETH, USDT, 1e18);

        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");
        (uint256 withoutMeta,) = propAmm.latestQuote(wethUsdt);
        assertEq(withMeta, withoutMeta);
        assertEq(propAmm.quote(WETH, USDT, 1e18), quoted);
    }

    /// It logs nothing: a quote a block is no event worth paying for.
    function test_update_logsNothing() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        vm.recordLogs();
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");
        assertEq(vm.getRecordedLogs().length, 0);
    }

    /// The pause stops takers, not the updater: a quote landed while paused prices once the
    /// instance is unpaused in the same block.
    function test_update_isAcceptedWhilePaused() public {
        vm.prank(owner);
        propAmm.pause();
        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        assertFalse(propAmm.isActive(WETH, USDT));
        vm.prank(owner);
        propAmm.unpause();
        assertTrue(propAmm.isActive(WETH, USDT));
    }

    //------------------------------
    // update: who may write
    //------------------------------

    /// Any updater quotes any pair: a second one added later writes over the first one's quote.
    function test_update_acceptsAnyUpdaterForAnyPair() public {
        vm.prank(owner);
        propAmm.addUpdater(secondUpdater);
        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        _pushQuote(propAmm, secondUpdater, WETH, USDT, 6e14, 1601e18);
        _pushQuote(propAmm, secondUpdater, WBTC, USDC, 5e14, 60_000e18);
        (uint256 header,) = propAmm.latestQuote(wethUsdt);
        assertEq(uint64(header >> 128), 6e14);
        (header,) = propAmm.latestQuote(wbtcUsdc);
        assertEq(uint128(header), 60_000e18);
    }

    /// Anyone else is refused, the owner included.
    function test_update_refusesAnyoneButAnUpdater() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        address[2] memory others = [owner, stranger];
        for (uint256 i = 0; i < others.length; i++) {
            vm.prank(others[i]);
            vm.expectRevert(abi.encodeWithSelector(UnauthorizedUpdater.selector, others[i]));
            propAmm.update(wethUsdt, header, _now(), ext, "");
        }
    }

    /// Zero is never an updater (`addUpdater` refuses it): a call from the zero address (an
    /// `eth_call` with no `from`) writes nothing.
    function test_update_refusesTheZeroAddress() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        vm.prank(address(0));
        vm.expectRevert(abi.encodeWithSelector(UnauthorizedUpdater.selector, address(0)));
        propAmm.update(wethUsdt, header, _now(), ext, "");
    }

    /// A revoked updater writes no more. The quote it landed this block stays: revoking stops
    /// the next update, not the last one.
    function test_update_refusesARevokedUpdater() public {
        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        vm.prank(owner);
        propAmm.removeUpdater(updater);
        assertTrue(propAmm.isActive(WETH, USDT), "this block's quote stays");

        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(UnauthorizedUpdater.selector, updater));
        propAmm.update(wethUsdt, header, _now(), ext, "");
    }

    /// A quote for a pair the instance does not list is stored and never priced: `quote` and
    /// `isActive` turn the pair away before they read its quote, even with a balance at the zero
    /// address its missing vault reads as.
    function test_update_aQuoteForAnUnlistedPairNeverPrices() public {
        uint256 unlisted = _keyOf(WBTC, USDT);
        _pushQuote(propAmm, updater, WBTC, USDT, 5e14, 60_000e18);
        (uint256 header,) = propAmm.latestQuote(unlisted);
        assertEq(header >> 208, vm.getBlockNumber(), "stored");

        deal(USDT, address(0), 1e6);
        assertFalse(propAmm.isActive(WBTC, USDT));
        vm.expectRevert(abi.encodeWithSelector(UnsupportedPair.selector, WBTC, USDT));
        propAmm.quote(WBTC, USDT, 1e8);
    }

    //------------------------------
    // update: freshness
    //------------------------------

    /// A quote lands only in the block it names: not a block early, not a block late.
    function test_update_refusesAnotherBlock() public {
        vm.roll(100);
        uint256[2] memory blocks = [uint256(99), 101];
        for (uint256 i = 0; i < blocks.length; i++) {
            uint256 header = _header(blocks[i], 1, 0, 5e14, 1600e18);
            vm.prank(updater);
            vm.expectRevert(abi.encodeWithSelector(WrongBlock.selector, blocks[i], 100));
            propAmm.update(wethUsdt, header, _now(), new uint256[](0), "");
        }
    }

    /// `maxTs` is the latest timestamp the quote may land at, inclusive.
    function test_update_refusesALandingPastMaxTs() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        uint64 ts = _now();
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(QuoteExpired.selector, ts - 1, ts));
        propAmm.update(wethUsdt, header, ts - 1, ext, "");

        vm.prank(updater);
        propAmm.update(wethUsdt, header, ts, ext, "");
    }

    /// A missed slot: the next block keeps the number the quote was signed for, twelve seconds
    /// later. The block number alone would let it land; `maxTs` turns it away.
    function test_update_refusesAQuoteHeldOverAMissedSlot() public {
        (uint256 header, uint256[] memory ext) = _quote(5e14, 1600e18);
        uint64 slotTs = _now();
        vm.warp(slotTs + 12); // same block number, the next slot's time

        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(QuoteExpired.selector, slotTs, slotTs + 12));
        propAmm.update(wethUsdt, header, slotTs, ext, "");
    }

    /// Several blocks can share a timestamp on some chains: the block number keeps a quote from
    /// one of them pricing in the next.
    function test_quote_goesStaleOnTheNextBlockEvenAtTheSameTimestamp() public {
        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        uint256 quotedBlock = vm.getBlockNumber();
        vm.roll(quotedBlock + 1); // same timestamp

        assertFalse(propAmm.isActive(WETH, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, wethUsdt, quotedBlock));
        propAmm.quote(WETH, USDT, 1e18);
        // Still readable, for the updater to check what landed.
        (uint256 header,) = propAmm.latestQuote(wethUsdt);
        assertEq(header >> 208, quotedBlock);
    }

    /// A pair never quoted reverts naming block zero, and `latestQuote` answers zeros.
    function test_quote_withNoQuoteYetNamesBlockZero() public {
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, wethUsdt, 0));
        propAmm.quote(WETH, USDT, 1e18);
        (uint256 header, uint256[] memory ext) = propAmm.latestQuote(wethUsdt);
        assertEq(header, 0);
        assertEq(ext.length, 0);
    }

    //------------------------------
    // update: what a quote has to be
    //------------------------------

    function test_update_refusesAnyVersionButOne() public {
        uint256[3] memory versions = [uint256(0), 2, 255];
        for (uint256 i = 0; i < versions.length; i++) {
            uint256 header = _header(vm.getBlockNumber(), versions[i], 0, 5e14, 1600e18);
            vm.prank(updater);
            vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateVersion.selector, versions[i]));
            propAmm.update(wethUsdt, header, _now(), new uint256[](0), "");
        }
    }

    /// Every flag but the wide `mid` belongs to a feature this implementation cannot price, so
    /// a quote using one is refused before it is stored, whatever `ext` it carries.
    function test_update_refusesAnUnknownFlag() public {
        uint256[4] memory flagSets = [uint256(0x02), 0x03, 0x06, 0x80];
        for (uint256 i = 0; i < flagSets.length; i++) {
            uint256 header = _header(vm.getBlockNumber(), 1, flagSets[i], 5e14, 1600e18);
            vm.prank(updater);
            vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, flagSets[i]));
            propAmm.update(wethUsdt, header, _now(), new uint256[](1), "");
        }
    }

    function test_update_refusesADeltaOfOne() public {
        uint256 header = _header(vm.getBlockNumber(), 1, 0, SPREAD_SCALE, 1600e18);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(SpreadTooWide.selector, SPREAD_SCALE));
        propAmm.update(wethUsdt, header, _now(), new uint256[](0), "");

        // A hair under one is a quote, if not a useful one.
        _pushQuote(propAmm, updater, WETH, USDT, SPREAD_SCALE - 1, 1600e18);
    }

    function test_update_refusesAZeroMid() public {
        uint256 header = _header(vm.getBlockNumber(), 1, 0, 5e14, 0);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidMid.selector, wethUsdt));
        propAmm.update(wethUsdt, header, _now(), new uint256[](0), "");

        uint256 wide = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidMid.selector, wethUsdt));
        propAmm.update(wethUsdt, wide, _now(), new uint256[](1), "");
    }

    /// Under the wide flag the header's `mid` is zero: a quote with two `mid`s has no one price.
    function test_update_refusesAnInlineMidUnderTheWideFlag() public {
        uint256 header = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 1600e18);
        uint256[] memory ext = new uint256[](1);
        ext[0] = 1e40;
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidHeader.selector, header));
        propAmm.update(wethUsdt, header, _now(), ext, "");
    }

    /// `ext` holds exactly the words the flags call for: none without a flag, one under the wide
    /// `mid`.
    function test_update_refusesExtTheFlagsDoNotCallFor() public {
        uint256 inlineMid = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        uint256 wide = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        uint256[] memory one = new uint256[](1);
        one[0] = 1e40;
        uint256[] memory two = new uint256[](2);
        two[0] = 1e40;
        two[1] = 1e40;

        vm.startPrank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 0, 1));
        propAmm.update(wethUsdt, inlineMid, _now(), one, "");
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 1, 0));
        propAmm.update(wethUsdt, wide, _now(), new uint256[](0), "");
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 1, 2));
        propAmm.update(wethUsdt, wide, _now(), two, "");
        vm.stopPrank();
    }

    /// What `update` stores is a quote in range, stored exactly and active, and a refusal leaves
    /// nothing to price from. Runs in mode 0 send an arbitrary header; mode 3 one with every
    /// field in range but an arbitrary `ext` and inline `mid`; modes 1 and 2 a valid quote, which
    /// `update` must take. Mode 2's inline `mid` is near the fixture's price, and a 1,000 USDT
    /// fill is checked against `mid` less `delta`. Pricing from a wide `mid` is pinned by
    /// `test_quote_pricesAtTheTopOfThePriceDomain` and
    /// `test_update_storesAWideMidTooLargeForTheDecimals`.
    function testFuzz_update_storesOnlyQuotesInRange(uint256 header, uint256 extWord, bool withExt, uint8 mode) public {
        mode %= 4;
        bool valid = mode == 1 || mode == 2;
        if (mode != 0) {
            uint256 flags = mode == 2 ? 0 : uint8(header >> 192) & FLAG_WIDE_MID;
            uint256 inRange = bound(uint64(header >> 128), 0, SPREAD_SCALE - 1);
            uint256 mid = mode == 2 ? bound(uint128(header), 1e18, 1e24) : uint128(header);
            if (valid && flags == FLAG_WIDE_MID) {
                mid = 0;
                if (extWord == 0) extWord = 1;
            }
            if (valid && flags == 0 && mid == 0) mid = 1;
            header = _header(vm.getBlockNumber(), 1, flags, inRange, mid);
            if (valid) withExt = flags == FLAG_WIDE_MID;
        }
        uint256[] memory ext = new uint256[](withExt ? 1 : 0);
        if (withExt) ext[0] = extWord;

        vm.prank(updater);
        if (valid) {
            propAmm.update(wethUsdt, header, _now(), ext, "");
        } else {
            try propAmm.update(wethUsdt, header, _now(), ext, "") {}
            catch {
                assertFalse(propAmm.isActive(WETH, USDT), "a refused quote left something to price from");
                return;
            }
        }
        uint256 flags = uint8(header >> 192);
        uint256 mid = flags == FLAG_WIDE_MID ? extWord : uint128(header);
        uint256 delta = uint64(header >> 128);
        assertEq(header >> 208, vm.getBlockNumber(), "block");
        assertEq(uint8(header >> 200), 1, "version");
        assertLe(flags, FLAG_WIDE_MID, "flags");
        assertLt(delta, SPREAD_SCALE, "delta");
        assertGt(mid, 0, "mid");
        assertEq(flags == FLAG_WIDE_MID ? uint128(header) : 0, 0, "a wide quote's inline mid");
        assertEq(ext.length, flags == FLAG_WIDE_MID ? 1 : 0, "ext");
        (uint256 stored, uint256[] memory storedExt) = propAmm.latestQuote(wethUsdt);
        assertEq(stored, header, "stored header");
        assertEq(storedExt.length, ext.length, "stored ext");
        if (withExt) assertEq(storedExt[0], extWord, "stored ext word");
        assertTrue(propAmm.isActive(WETH, USDT), "a stored quote is active");
        if (mode != 2) return;
        // About 1,000 USDT at mid, against the vault's 1.6M: the impact is under 1e-7 of the
        // fill, so the quote is the fill at mid less `delta`, within that and rounding.
        uint256 amountIn = 1e39 / mid;
        if (delta + 1e11 >= SPREAD_SCALE) return;
        uint256 atMid = Math.mulDiv(amountIn, mid * 1e6, 1e36);
        uint256 expected = Math.mulDiv(atMid, SPREAD_SCALE - delta, SPREAD_SCALE);
        assertApproxEqAbs(propAmm.quote(WETH, USDT, amountIn), expected, expected / 1e6 + atMid / 1e7 + 1, "priced");
    }

    /// The one stored quote that does not price: a wide `mid` too large to scale by a token's
    /// decimals. `update` cannot read them (it makes no external call), so it stores the quote,
    /// `isActive` answers true, and `quote` reverts on the overflow, which a router reads as no
    /// candidate.
    function test_update_storesAWideMidTooLargeForTheDecimals() public {
        uint256 header = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 0, 0);
        uint256[] memory ext = new uint256[](1);
        ext[0] = type(uint256).max / 1e6 + 1;
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");

        assertTrue(propAmm.isActive(WETH, USDT));
        vm.expectRevert(stdError.arithmeticError);
        propAmm.quote(WETH, USDT, 0);
    }

    /// A quote stored for a pair before it is listed, in the same block, does not price it once
    /// listed: listing clears it.
    function test_addPair_clearsAQuoteStoredBeforeTheListing() public {
        uint256 key = _keyOf(WBTC, USDT);
        _pushQuote(propAmm, updater, WBTC, USDT, 5e14, 60_000e18);
        vm.prank(owner);
        propAmm.addPair(WBTC, USDT, vault);

        (uint256 header,) = propAmm.latestQuote(key);
        assertEq(header, 0, "cleared");
        assertFalse(propAmm.isActive(WBTC, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, key, 0));
        propAmm.quote(WBTC, USDT, 1e8);

        // A quote sent after the listing prices: 1 WBTC at 60,000 less 5 bps (59,970) and the
        // impact of 60,000 against the vault's 1.6M USDT.
        _pushQuote(propAmm, updater, WBTC, USDT, 5e14, 60_000e18);
        assertTrue(propAmm.isActive(WBTC, USDT));
        assertEq(propAmm.quote(WBTC, USDT, 1e8), 59_969_775_000);
    }

    /// At block zero an unwritten quote's header (zero) names block zero; it is still no quote.
    function test_quote_anUnwrittenQuoteIsStaleAtBlockZero() public {
        vm.roll(0);
        assertFalse(propAmm.isActive(WETH, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, wethUsdt, 0));
        propAmm.quote(WETH, USDT, 1e18);

        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        assertTrue(propAmm.isActive(WETH, USDT));
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
    }

    //------------------------------
    // updateMany
    //------------------------------

    /// Each wide quote in a batch takes its own `ext` word, in pair order.
    function test_updateMany_givesEachWideQuoteItsOwnWord() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        uint256[] memory headers = new uint256[](2);
        headers[0] = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        headers[1] = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        uint256[] memory ext = new uint256[](2);
        ext[0] = 1e40;
        ext[1] = 2e40;

        vm.prank(updater);
        propAmm.updateMany(keys, headers, _now(), ext, "");

        (, uint256[] memory first) = propAmm.latestQuote(wethUsdt);
        (, uint256[] memory second) = propAmm.latestQuote(wethUsdc);
        assertEq(first[0], 1e40);
        assertEq(second[0], 2e40);
    }

    /// Several pairs in one call, each priced from its own quote, `ext` words taken in pair order:
    /// a wide `mid` between two inline ones.
    function test_updateMany_storesEachPairsQuote() public {
        uint256[] memory keys = new uint256[](3);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        keys[2] = wethUsdt;
        uint256[] memory headers = new uint256[](3);
        headers[0] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1599e18);
        headers[1] = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 1e14, 0);
        headers[2] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        uint256[] memory ext = new uint256[](1);
        ext[0] = 625e12 * 2 ** 128; // past 128 bits on purpose

        vm.prank(updater);
        propAmm.updateMany(keys, headers, _now(), ext, "");

        // WETH/USDT listed twice keeps its last quote.
        (uint256 usdt,) = propAmm.latestQuote(wethUsdt);
        assertEq(usdt, headers[2]);
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
        (uint256 usdc, uint256[] memory usdcExt) = propAmm.latestQuote(wethUsdc);
        assertEq(usdc, headers[1]);
        assertEq(usdcExt[0], ext[0]);
        assertTrue(propAmm.isActive(WETH, USDC));
    }

    /// All or none: one quote it would refuse reverts the batch, and the quotes before it are not
    /// stored either.
    function test_updateMany_isAtomic() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        uint256[] memory headers = new uint256[](2);
        headers[0] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        headers[1] = _header(vm.getBlockNumber(), 1, 0, SPREAD_SCALE, 1600e18);

        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(SpreadTooWide.selector, SPREAD_SCALE));
        propAmm.updateMany(keys, headers, _now(), new uint256[](0), "");
        (uint256 stored,) = propAmm.latestQuote(wethUsdt);
        assertEq(stored, 0, "the first quote landed without the second");
    }

    /// One updater quotes every pair in a batch; anyone else is refused for the whole batch.
    function test_updateMany_takesAnUpdaterOnly() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wbtcUsdc;
        uint256[] memory headers = new uint256[](2);
        headers[0] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        headers[1] = _header(vm.getBlockNumber(), 1, 0, 5e14, 60_000e18);

        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(UnauthorizedUpdater.selector, stranger));
        propAmm.updateMany(keys, headers, _now(), new uint256[](0), "");

        vm.prank(updater);
        propAmm.updateMany(keys, headers, _now(), new uint256[](0), "");
        (uint256 usdt,) = propAmm.latestQuote(wethUsdt);
        (uint256 usdc,) = propAmm.latestQuote(wbtcUsdc);
        assertEq(usdt, headers[0]);
        assertEq(usdc, headers[1]);
    }

    /// Every check `update` makes, `updateMany` makes on each quote.
    function test_updateMany_checksEachQuoteLikeUpdate() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        uint256 good = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        uint256[5] memory bad = [
            _header(vm.getBlockNumber() + 1, 1, 0, 5e14, 1600e18),
            _header(vm.getBlockNumber(), 2, 0, 5e14, 1600e18),
            _header(vm.getBlockNumber(), 1, 0x02, 5e14, 1600e18),
            _header(vm.getBlockNumber(), 1, 0, 5e14, 0),
            _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 1600e18)
        ];
        bytes[5] memory reasons = [
            abi.encodeWithSelector(WrongBlock.selector, vm.getBlockNumber() + 1, vm.getBlockNumber()),
            abi.encodeWithSelector(UnsupportedUpdateVersion.selector, 2),
            abi.encodeWithSelector(UnsupportedUpdateFlags.selector, 0x02),
            abi.encodeWithSelector(InvalidMid.selector, wethUsdc),
            abi.encodeWithSelector(InvalidHeader.selector, bad[4])
        ];
        uint256[] memory headers = new uint256[](2);
        headers[0] = good;
        for (uint256 i = 0; i < bad.length; i++) {
            headers[1] = bad[i];
            vm.prank(updater);
            vm.expectRevert(reasons[i]);
            propAmm.updateMany(keys, headers, _now(), new uint256[](1), "");
        }
    }

    function test_updateMany_refusesALandingPastMaxTs() public {
        uint256[] memory keys = new uint256[](1);
        keys[0] = wethUsdt;
        uint256[] memory headers = new uint256[](1);
        headers[0] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);
        uint64 ts = _now();
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(QuoteExpired.selector, ts - 1, ts));
        propAmm.updateMany(keys, headers, ts - 1, new uint256[](0), "");
    }

    /// One header per key, and at least one quote.
    function test_updateMany_refusesAMalformedBatch() public {
        uint256[] memory two = new uint256[](2);
        two[0] = wethUsdt;
        two[1] = wethUsdc;
        uint256[] memory one = new uint256[](1);
        one[0] = _header(vm.getBlockNumber(), 1, 0, 5e14, 1600e18);

        vm.startPrank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidBatch.selector, 2, 1));
        propAmm.updateMany(two, one, _now(), new uint256[](0), "");
        vm.expectRevert(abi.encodeWithSelector(InvalidBatch.selector, 0, 0));
        propAmm.updateMany(new uint256[](0), new uint256[](0), _now(), new uint256[](0), "");
        vm.stopPrank();
    }

    /// `ext` is spent in pair order and has to come out exact: a word left over, or one missing,
    /// reverts.
    function test_updateMany_refusesExtTheHeadersDoNotSpend() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        uint256[] memory headers = new uint256[](2);
        headers[0] = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        headers[1] = _header(vm.getBlockNumber(), 1, FLAG_WIDE_MID, 5e14, 0);
        uint256[] memory ext = new uint256[](3);
        ext[0] = ext[1] = ext[2] = 1e40;
        uint256[] memory short = new uint256[](1);
        short[0] = 1e40;

        vm.startPrank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 2, 3));
        propAmm.updateMany(keys, headers, _now(), ext, "");
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 2, 1));
        propAmm.updateMany(keys, headers, _now(), short, "");
        vm.stopPrank();
    }

    //------------------------------
    // No registry, no extension
    //------------------------------

    /// An instance upgraded from the registry-era implementation still holds its old registry in
    /// slot 2. It never reads it: a pair with no quote of its own is stale, whatever the registry
    /// holds.
    function test_anUpgradedInstanceNeverAsksItsOldRegistry() public {
        vm.store(address(propAmm), bytes32(uint256(2)), bytes32(uint256(uint160(OLD_REGISTRY))));
        vm.expectCall(OLD_REGISTRY, "", 0);
        assertFalse(propAmm.isActive(WETH, USDT));
        vm.expectRevert(abi.encodeWithSelector(StaleQuote.selector, wethUsdt, 0));
        propAmm.quote(WETH, USDT, 1e18);

        _pushQuote(propAmm, updater, WETH, USDT, 5e14, 1600e18);
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
    }

    /// Storing its own quotes is what every PropAMM does, not an extension a caller detects, so
    /// ERC-165 does not report it.
    function test_supportsInterface_doesNotAdvertiseTheOracle() public view {
        assertFalse(propAmm.supportsInterface(type(IPropAMMOracle).interfaceId));
    }

    //------------------------------
    // The design's test vectors (docs/in-contract-oracle.md)
    //------------------------------

    uint256 constant VECTOR_BLOCK = 24_000_000;

    /// Base quote, `quote_id = 0xabcd` in `meta`: one slot.
    function test_vectors_baseQuote() public {
        vm.roll(VECTOR_BLOCK);
        uint256 header = 0x0000016e360001000001c6bf526340000000000000000056bc75e2d631000000;
        assertEq(header, _header(VECTOR_BLOCK, 1, 0, 5e14, 1600e18));
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), new uint256[](0), hex"0101000000000000abcd");
        assertEq(propAmm.quote(WETH, USDT, 1e18), 1_599_199_840);
    }

    /// Wide mid `1e40`: two slots.
    function test_vectors_wideMid() public {
        vm.roll(VECTOR_BLOCK);
        uint256 header = 0x0000016e360001010001c6bf5263400000000000000000000000000000000000;
        uint256[] memory ext = new uint256[](1);
        ext[0] = 0x0000000000000000000000000000001d6329f1c35ca4bfabb9f5610000000000;
        assertEq(header, _header(VECTOR_BLOCK, 1, FLAG_WIDE_MID, 5e14, 0));
        assertEq(ext[0], 1e40);
        vm.prank(updater);
        propAmm.update(wethUsdt, header, _now(), ext, "");
        (, uint256[] memory stored) = propAmm.latestQuote(wethUsdt);
        assertEq(stored[0], 1e40);
    }

    /// The future size table (`flags = 0x02`) and size table plus retail delta (`0x06`) are
    /// refused by this implementation.
    function test_vectors_futureFlagsAreRefused() public {
        vm.roll(VECTOR_BLOCK);
        uint256 table = 0x0000016e360001020001c6bf526340000000000000000056bc75e2d631000000;
        uint256[] memory tableExt = new uint256[](1);
        tableExt[0] = 0x000300000000000000000000000000000000000001f4493e0000c8186a000000;
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, 0x02));
        propAmm.update(wethUsdt, table, _now(), tableExt, "");

        uint256 tableAndRetail = 0x0000016e360001060001c6bf526340000000000000000056bc75e2d631000000;
        uint256[] memory both = new uint256[](2);
        both[0] = tableExt[0];
        both[1] = 0x00000000000000000000000000000000000000000000000000005af3107a4000;
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, 0x06));
        propAmm.update(wethUsdt, tableAndRetail, _now(), both, "");
    }

    //------------------------------
    // Helpers
    //------------------------------

    function _now() internal view returns (uint64) {
        return uint64(vm.getBlockTimestamp());
    }

    function _deployToken(address where, uint8 decimals) internal {
        vm.etch(where, address(new MockToken()).code);
        MockToken(where).setDecimals(decimals);
    }
}
