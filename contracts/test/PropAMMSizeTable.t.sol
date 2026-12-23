// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {Math} from "@openzeppelin/contracts/utils/math/Math.sol";
import {PropAMM, FilledOverflow, InvalidExtLength, SpreadTooWide, UnsupportedUpdateFlags} from "../src/PropAMM.sol";
import {InvalidSizeTable, MalformedSizeTable} from "../src/SizeTable.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {Quotes} from "./utils/Quotes.sol";

/// A quote that carries a size table (`FLAG_SIZE_TABLE`): what `update` accepts, how the rows
/// price a fill, how a block's fills add up, and what `quoteFillable` makes of it. One WETH/USDT
/// pair, a vault holding the same worth of both at `MID`, plus WETH/USDC for batches.
contract PropAMMSizeTableTest is Quotes {
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2; // token0 of WETH/USDT
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    uint256 constant MID = 1600e18;
    uint256 constant DELTA = 5e14;
    uint256 constant SPREAD_SCALE = 1e18;
    /// `fills` follows the quotes, after every slot an upgraded instance already uses.
    uint256 constant QUOTES_SLOT = 5;
    uint256 constant FILLS_SLOT = 6;

    address owner = makeAddr("owner");
    address vault = makeAddr("vault");
    address updater = makeAddr("updater");
    address trader = makeAddr("trader");
    address recipient = makeAddr("recipient");

    PropAMM amm;
    uint256 wethUsdt;
    uint256 wethUsdc;

    function setUp() public {
        _deployToken(USDC, 6);
        _deployToken(WETH, 18);
        _deployToken(USDT, 6);

        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](2);
        pairs[0] = _pair(WETH, USDT, vault);
        pairs[1] = _pair(WETH, USDC, vault);
        amm = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, _only(updater), pairs))
                )
            )
        );
        wethUsdt = _keyOf(WETH, USDT);
        wethUsdc = _keyOf(WETH, USDC);

        // 64,000,000 USDT and 40,000 WETH: the same worth at MID.
        MockToken(USDT).mint(vault, 64_000_000e6);
        MockToken(USDC).mint(vault, 64_000_000e6);
        MockToken(WETH).mint(vault, 40_000e18);
        vm.startPrank(vault);
        MockToken(USDT).approve(address(amm), type(uint256).max);
        MockToken(USDC).approve(address(amm), type(uint256).max);
        MockToken(WETH).approve(address(amm), type(uint256).max);
        vm.stopPrank();
    }

    //------------------------------
    // update: what is accepted and stored
    //------------------------------

    /// The table's words are stored after the header, and `latestQuote` hands them back as sent.
    function test_update_storesTheTableAndLatestQuoteReturnsIt() public {
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, MID, _steps());
        _send(wethUsdt, header, ext);

        (uint256 storedHeader, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(storedHeader, header, "header");
        assertEq(stored, ext, "ext");
        bytes32 base = keccak256(abi.encode(wethUsdt, QUOTES_SLOT));
        assertEq(uint256(vm.load(address(amm), bytes32(uint256(base) + 1))), ext[0], "inlineExt[0]");
    }

    /// Under a wide `mid` the table starts at the second word, and words past the fourth spill to
    /// `overflowExt`, keyed by their place in the quote's `ext`. Thirty rows are five words.
    function test_update_aTableAfterAWideMidSpillsPastTheFourthWord() public {
        uint256[] memory rows = _ladder(30);
        uint256 wideMid = uint256(type(uint128).max) + 1;
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, wideMid, rows);
        assertEq(ext.length, 6);
        assertEq(ext[0], wideMid);
        _send(wethUsdt, header, ext);

        (, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(stored, ext, "ext");
        bytes32 base = keccak256(abi.encode(wethUsdt, QUOTES_SLOT));
        for (uint256 i = 0; i < 4; i++) {
            assertEq(uint256(vm.load(address(amm), bytes32(uint256(base) + 1 + i))), ext[i], "inlineExt");
        }
        bytes32 overflow = bytes32(uint256(base) + 5);
        assertEq(uint256(vm.load(address(amm), keccak256(abi.encode(4, overflow)))), ext[4], "overflowExt[4]");
        assertEq(uint256(vm.load(address(amm), keccak256(abi.encode(5, overflow)))), ext[5], "overflowExt[5]");

        // A fill worth 90% of the vault spans every row: see `_ladder`.
        uint256 amountIn = Math.mulDiv(57_600_000e6, 1e36, wideMid * 1e6);
        uint256 atMid = Math.mulDiv(amountIn, wideMid * 1e6, 1e36);
        uint256 charge = _ladderAverage(atMid);
        assertEq(amm.quote(WETH, USDT, amountIn), Math.mulDiv(atMid, SPREAD_SCALE - DELTA - charge, SPREAD_SCALE));
    }

    /// The same five-word table, without a wide `mid`: its fifth word is the first in
    /// `overflowExt`, and a fill reaching its last rows reads it.
    function test_quote_readsTheRowsPastTheFourthWord() public {
        _publish(DELTA, _ladder(30));
        // 36,000 WETH is worth 57.6M USDT, 90% of the vault.
        assertEq(amm.quote(WETH, USDT, 36_000e18), _usdt(36_000, DELTA + _ladderAverage(57_600_000e6)));
        // 1.45 bp over delta: rows 0..28 cover 87% at 0 to 2.8 bp, row 29 the last 3% at 2.9 bp.
        assertEq(_ladderAverage(57_600_000e6), 1.45e14);
    }

    function test_update_refusesATableCountingNoRowsOrTooMany() public {
        uint256[] memory ext = new uint256[](1);
        ext[0] = _row(0, 100);
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 0));
        // The count is eight bits; one past them is not a count of 256 rows but a malformed word.
        ext[0] = (uint256(256) << 240) | _row(0, 100);
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 0));
    }

    /// Every bit that is not a row or the count is zero: above the last row in each word, and the
    /// top sixteen bits of every word past the first.
    function test_update_refusesBitsOutsideTheRows() public {
        uint256[] memory three = _tableWords(_steps());
        uint256[] memory ext = _copy(three);
        ext[0] |= 1 << 120; // just above row 2
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 0));
        ext = _copy(three);
        ext[0] |= 1 << 239; // just below the count
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 0));

        uint256[] memory eight = _tableWords(_ladder(8));
        ext = _copy(eight);
        ext[1] |= 1 << 80; // above row 7, the second word's last
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 1));
        uint256[] memory twelve = _tableWords(_ladder(12));
        ext = _copy(twelve);
        ext[1] |= 1 << 240; // a count in a word that is not the first
        _expectRefused(ext, abi.encodeWithSelector(MalformedSizeTable.selector, 1));

        // The same tables, clean, are taken.
        _send(wethUsdt, _tableHeader(DELTA), three);
        _send(wethUsdt, _tableHeader(DELTA), eight);
        _send(wethUsdt, _tableHeader(DELTA), twelve);
    }

    function test_update_refusesRowsOutOfOrder() public {
        uint256[] memory rows = _steps();
        rows[1] = _row(100_000, 200); // ends where the row before it does
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 1));
        rows[1] = _row(50_000, 200); // ends before it
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 1));
        rows = _steps();
        rows[1] = _row(300_000, 0);
        rows[0] = _row(100_000, 300); // the second row charges less than the first
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 1));
        rows = _steps();
        rows[2] = _row(500_000, 500); // the last row has an end
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 2));
        rows = _steps();
        rows[0] = _row(0, 0); // a row before the last has none
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 0));
        // The seventh row, in the second word, is checked against the sixth, in the first.
        rows = _ladder(8);
        rows[6] = _row(10_000, 60);
        _expectRefused(_tableWords(rows), abi.encodeWithSelector(InvalidSizeTable.selector, 6));
    }

    /// Every row's charge on top of `delta` must stay below one: a fill inside a row that took
    /// it all would pay nothing, and `isActive` would answer for a direction every trade refuses.
    /// Charges never fall, so the last row is the one checked.
    function test_update_refusesARowThatTakesTheWholeSpread() public {
        uint256[] memory rows = new uint256[](1);
        rows[0] = _row(0, 500);
        uint256 delta = SPREAD_SCALE - 500e12;
        _expectRefused(delta, _tableWords(rows), abi.encodeWithSelector(SpreadTooWide.selector, SPREAD_SCALE));
        _send(wethUsdt, _tableHeader(delta - 1), _tableWords(rows));

        rows = _steps();
        rows[2] = _row(0, 1_000_000);
        _expectRefused(0, _tableWords(rows), abi.encodeWithSelector(SpreadTooWide.selector, SPREAD_SCALE));
        rows[2] = _row(0, 999_500);
        _expectRefused(DELTA, _tableWords(rows), abi.encodeWithSelector(SpreadTooWide.selector, DELTA + 999_500e12));
        _send(wethUsdt, _tableHeader(DELTA - 1), _tableWords(rows));
    }

    /// The most rows a table can count, 255 over 43 words, is taken and priced from.
    function test_update_takesTheLargestTable() public {
        uint256[] memory rows = _random(7, 255);
        uint256[] memory words = _tableWords(rows);
        assertEq(words.length, 43);
        _send(wethUsdt, _tableHeader(DELTA), words);
        (, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(stored, words);
        assertGt(amm.quote(WETH, USDT, 30_000e18), 0);
    }

    /// The flag calls for the table's words, as many as its count says, and no more.
    function test_update_refusesExtTheTableDoesNotSpend() public {
        uint256 header = _tableHeader(DELTA);
        vm.startPrank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 1, 0));
        amm.update(wethUsdt, header, _now(), new uint256[](0), "");

        uint256[] memory eight = _tableWords(_ladder(8));
        uint256[] memory short = new uint256[](1);
        short[0] = eight[0];
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 2, 1));
        amm.update(wethUsdt, header, _now(), short, "");

        uint256[] memory long = new uint256[](3);
        long[0] = eight[0];
        long[1] = eight[1];
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 2, 3));
        amm.update(wethUsdt, header, _now(), long, "");
        vm.stopPrank();
    }

    /// `update` takes a table exactly when a check written apart from the contract's does: tables
    /// of one to 255 rows, half of them with one bit flipped, a word dropped or one added.
    function testFuzz_update_takesExactlyTheTablesThatAreWellFormed(uint256 seed, uint256 rowCount, uint256 fault)
        public
    {
        uint256[] memory words = _tableWords(_random(seed, bound(rowCount, 1, 255)));
        fault = bound(fault, 0, 7);
        if (fault == 1) {
            words = _copy(words);
            words[0] = 0;
        } else if (fault == 2 || fault == 3) {
            // One word fewer, or one more.
            uint256[] memory resized = new uint256[](fault == 2 ? words.length - 1 : words.length + 1);
            for (uint256 i = 0; i < resized.length && i < words.length; i++) {
                resized[i] = words[i];
            }
            words = resized;
        } else if (fault >= 4) {
            uint256 word = uint256(keccak256(abi.encode(seed, "word"))) % words.length;
            words[word] ^= 1 << (uint256(keccak256(abi.encode(seed, "bit"))) % 256);
        }
        uint256 delta = bound(seed >> 128, 0, SPREAD_SCALE - 1);
        bool wellFormed = _wellFormed(words, delta);

        vm.prank(updater);
        try amm.update(wethUsdt, _tableHeader(delta), _now(), words, "") {
            assertTrue(wellFormed, "took a malformed table");
            (, uint256[] memory stored) = amm.latestQuote(wethUsdt);
            assertEq(stored, words, "stored");
            assertTrue(amm.isActive(WETH, USDT));
        } catch {
            assertFalse(wellFormed, "refused a well-formed table");
        }
    }

    /// Each quote in a batch reads its own table from `ext`, after its own wide `mid`, and a
    /// quote without one reads none. WETH/USDC is quoted twice and keeps its second quote.
    function test_updateMany_givesEachQuoteItsOwnTable() public {
        uint256[] memory keys = new uint256[](3);
        keys[0] = wethUsdc;
        keys[1] = wethUsdt;
        keys[2] = wethUsdc;
        uint256[] memory headers = new uint256[](3);
        uint256[] memory steps;
        uint256[] memory wideLadder;
        (headers[0],) = _quote(DELTA, MID);
        (headers[1], steps) = _quoteWithTable(DELTA, MID, _steps());
        (headers[2], wideLadder) = _quoteWithTable(DELTA, uint256(type(uint128).max) + 1, _ladder(8));
        uint256[] memory ext = new uint256[](steps.length + wideLadder.length);
        ext[0] = steps[0];
        for (uint256 i = 0; i < wideLadder.length; i++) {
            ext[steps.length + i] = wideLadder[i];
        }
        vm.prank(updater);
        amm.updateMany(keys, headers, _now(), ext, "");

        (uint256 usdtHeader, uint256[] memory usdtExt) = amm.latestQuote(wethUsdt);
        assertEq(usdtHeader, headers[1]);
        assertEq(usdtExt, steps);
        (uint256 usdcHeader, uint256[] memory usdcExt) = amm.latestQuote(wethUsdc);
        assertEq(usdcHeader, headers[2]);
        assertEq(usdcExt, wideLadder);
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));

        // A word the batch does not spend.
        uint256[] memory extra = new uint256[](ext.length + 1);
        for (uint256 i = 0; i < ext.length; i++) {
            extra[i] = ext[i];
        }
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, ext.length, extra.length));
        amm.updateMany(keys, headers, _now(), extra, "");
    }

    /// The size-table vector shared with `quote-updater` (`size_table.rs`), `10:0, 30:2, rest:5`
    /// at block 24,000,000.
    function test_vectors_sizeTable() public {
        vm.roll(24_000_000);
        uint256 header = 0x0000016e360001020001c6bf526340000000000000000056bc75e2d631000000;
        uint256[] memory ext = new uint256[](1);
        ext[0] = 0x000300000000000000000000000000000000000001f4493e0000c8186a000000;
        (uint256 built, uint256[] memory builtExt) = _quoteWithTable(DELTA, MID, _steps());
        assertEq(header, built, "header");
        assertEq(ext, builtExt, "ext");
        _send(wethUsdt, header, ext);
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
    }

    //------------------------------
    // Pricing
    //------------------------------

    function test_aFillPaysTheAverageOfTheRowsItSpans() public {
        _publish(DELTA, _steps());
        // 4,000 WETH is worth 6.4M USDT, 10% of the vault: all in the free row.
        assertEq(amm.quote(WETH, USDT, 4_000e18), _usdt(4_000, DELTA));
        // 8,000 WETH is 20%: half free, half at 2 bp, so 1 bp over delta.
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
        // 16,000 WETH is 40%: 10% free, 20% at 2 bp, 10% at 5 bp, so 2.25 bp.
        assertEq(amm.quote(WETH, USDT, 16_000e18), _usdt(16_000, DELTA + 2.25e14));
        // The other direction prices against the vault's WETH with the same table.
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), uint256(8_000e18) * (SPREAD_SCALE - DELTA - 1e14) / 1e18);
    }

    /// One row is one charge at every size; `rest:0` charges nothing at all, where a quote with
    /// no table pays the fixed impact.
    function test_aSingleRowChargesEverySizeAlike() public {
        uint256[] memory rows = new uint256[](1);
        rows[0] = _row(0, 300);
        _publish(DELTA, rows);
        assertEq(amm.quote(WETH, USDT, 400e18), _usdt(400, DELTA + 3e14));
        assertEq(amm.quote(WETH, USDT, 36_000e18), _usdt(36_000, DELTA + 3e14));

        rows[0] = _row(0, 0);
        _publish(DELTA, rows);
        assertEq(amm.quote(WETH, USDT, 36_000e18), _usdt(36_000, DELTA));
    }

    function test_anUpdateWithoutATablePricesAsBeforeAndCountsNothing() public {
        _pushQuote(amm, updater, WETH, USDT, DELTA, MID);
        // The fixed impact: 1 bp for the whole vault, so 0.1 bp for 10% of it.
        assertEq(amm.quote(WETH, USDT, 4_000e18), _usdt(4_000, DELTA + 1e13));
        _swap(WETH, USDT, 4_000e18);
        assertEq(amm.fills(vault, USDT), 0, "nothing is counted");
    }

    function test_aPairWithATableIsActive() public {
        _publish(DELTA, _steps());
        assertTrue(amm.isActive(WETH, USDT));
        assertTrue(amm.isActive(USDT, WETH));
    }

    function test_aBlocksFillsContinueWhereTheLastStopped() public {
        _publish(DELTA, _steps());
        uint256 whole = amm.quote(WETH, USDT, 8_000e18);
        // The first 10% is free. The second starts at 10% and pays 2 bp on all of it, though the
        // vault it draws on is smaller by then: both are shares of what the block started with.
        uint256 first = _swap(WETH, USDT, 4_000e18);
        assertEq(first, _usdt(4_000, DELTA));
        uint256 second = _swap(WETH, USDT, 4_000e18);
        assertEq(second, _usdt(4_000, DELTA + 2e14));
        assertApproxEqAbs(first + second, whole, 2);
        // The other direction has fills of its own to count: none yet.
        assertEq(amm.quote(USDT, WETH, 6_400_000e6), uint256(4_000e18) * (SPREAD_SCALE - DELTA) / 1e18);
    }

    /// `swapPull` counts its fill as `swap` does, at what the vault received.
    function test_swapPullCountsItsFill() public {
        _publish(DELTA, _steps());
        MockToken(WETH).mint(trader, 8_000e18);
        vm.startPrank(trader);
        MockToken(WETH).approve(address(amm), type(uint256).max);
        uint256 first = amm.swapPull(WETH, USDT, 4_000e18, 0, recipient, block.timestamp);
        uint256 second = amm.swapPull(WETH, USDT, 4_000e18, 0, recipient, block.timestamp);
        vm.stopPrank();
        assertEq(first, _usdt(4_000, DELTA));
        assertEq(second, _usdt(4_000, DELTA + 2e14));
    }

    /// The vault counts each token it pays out apart: a large fill paying out WETH moves nothing a
    /// fill paying out USDT is priced at, on a pair from the same vault.
    function test_aVaultCountsEachTokenItPaysOutApart() public {
        _publish(DELTA, _steps());
        // USDC sorts first, so this pair's mid prices a USDC in WETH.
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, 1e36 / MID, _steps());
        _send(wethUsdc, header, ext);
        // Checked on the direction paying out USDT, a balance the USDC/WETH fill leaves alone.
        uint256 before = amm.quote(WETH, USDT, 8_000e18);

        _swap(USDC, WETH, 12_800_000e6);
        assertGt(amm.fills(vault, WETH) & ((1 << 104) - 1), 0);
        assertEq(amm.fills(vault, USDT), 0);
        assertEq(amm.quote(WETH, USDT, 8_000e18), before);

        _swap(WETH, USDT, 8_000e18);
        assertLt(amm.quote(WETH, USDT, 8_000e18), before, "its own fills do move it");
    }

    /// A vault's pairs that pay out the same token share its count, whichever pair a fill comes
    /// through and whichever of its tokens sorts first: 10% of the vault's WETH bought with USDC
    /// moves the next WETH bought with USDT to the second row, and 20% more bought with USDT moves
    /// the next bought with USDC to the last. Split across pairs, an order gains no cheap rows it
    /// would not get whole.
    function test_aVaultsPairsShareTheCountOfTheTokenTheyPayOut() public {
        _publish(DELTA, _steps());
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, 1e36 / MID, _steps());
        _send(wethUsdc, header, ext);
        uint256 first = 1e18 * (SPREAD_SCALE - DELTA) / 1e18;
        assertEq(amm.quote(USDT, WETH, 1_600e6), first, "the first row");

        _swap(USDC, WETH, 6_400_000e6);
        assertEq(amm.fills(vault, WETH) & ((1 << 104) - 1), 4_000e18);
        uint256 second = 1e18 * (SPREAD_SCALE - DELTA - 2e14) / 1e18;
        assertEq(amm.quote(USDC, WETH, 1_600e6), second, "the same pair");
        assertEq(amm.quote(USDT, WETH, 1_600e6), second, "the other pair");
        (, uint256 fillable) = amm.quoteFillable(USDT, WETH, 1_600e6);
        assertEq(fillable, second, "quoteFillable on the other pair");

        _swap(USDT, WETH, 12_800_000e6);
        assertEq(amm.fills(vault, WETH) & ((1 << 104) - 1), 12_000e18);
        uint256 last = 1e18 * (SPREAD_SCALE - DELTA - 5e14) / 1e18;
        assertEq(amm.quote(USDC, WETH, 1_600e6), last, "back on the first pair");
    }

    /// Each fill is priced by its own pair's table, from where the vault's count stands: past 10%
    /// of the vault, a flat table charges its one row and the stepped one its second.
    function test_eachPairPricesTheSharedCountByItsOwnTable() public {
        uint256[] memory flat = new uint256[](1);
        flat[0] = _row(0, 300);
        _publish(DELTA, flat);
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, 1e36 / MID, _steps());
        _send(wethUsdc, header, ext);
        _swap(USDT, WETH, 6_400_000e6);
        assertEq(amm.quote(USDT, WETH, 1_600e6), 1e18 * (SPREAD_SCALE - DELTA - 3e14) / 1e18);
        assertEq(amm.quote(USDC, WETH, 1_600e6), 1e18 * (SPREAD_SCALE - DELTA - 2e14) / 1e18);
    }

    /// A fill on a pair without a table adds nothing to the count, but it moves the vault's
    /// balance: before the block's first table fill, the balance the table's rows are shares of;
    /// after it, not where the count stands.
    function test_aFillWithoutATableMovesOnlyTheBalance() public {
        _pushQuote(amm, updater, WETH, USDT, DELTA, MID);
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, 1e36 / MID, _steps());
        _send(wethUsdc, header, ext);
        uint256 before = vm.snapshotState();
        // 4,000 WETH, 10% of the vault: the whole first row.
        uint256 free = 4_000e18 * (SPREAD_SCALE - DELTA) / 1e18;
        assertEq(amm.quote(USDC, WETH, 6_400_000e6), free, "rows of the whole vault");

        // First: half the vault's WETH goes untabled, so the rows are shares of the half left,
        // and the same 4,000 WETH reach the second row.
        _swap(USDT, WETH, 32_000_000e6);
        assertEq(amm.fills(vault, WETH), 0, "nothing is counted");
        // The first row ends at 10% of what is left; the rest of the 4,000 pays the second's 2 bp.
        uint256 firstRow = MockToken(WETH).balanceOf(vault) / 10;
        uint256 shrunk = (4_000e18 * (SPREAD_SCALE - DELTA - 2e14) + firstRow * 2e14) / 1e18;
        assertEq(amm.quote(USDC, WETH, 6_400_000e6), shrunk, "rows of the rest");

        // After: the count and its balance are taken first, and the untabled fill leaves both.
        vm.revertToState(before);
        _swap(USDC, WETH, 1_600e6);
        uint256 counted = amm.fills(vault, WETH);
        _swap(USDT, WETH, 32_000_000e6);
        assertEq(amm.fills(vault, WETH), counted, "the count stands");
        // The first row still ends at 10% of the whole vault: 3,999 WETH more fill it exactly.
        assertEq(amm.quote(USDC, WETH, 6_398_400e6), 3_999e18 * (SPREAD_SCALE - DELTA) / 1e18, "rows of the whole");
        // And no further: the 4,000th WETH more is the second row's.
        uint256 past = (4_000e18 * (SPREAD_SCALE - DELTA - 2e14) + 3_999e18 * 2e14) / 1e18;
        assertEq(amm.quote(USDC, WETH, 6_400_000e6), past, "the second row starts there");
    }

    /// The count is the vault's: a pair filling from another vault starts its own.
    function test_pairsOnOtherVaultsCountApart() public {
        address other = makeAddr("other vault");
        MockToken(WETH).mint(other, 40_000e18);
        vm.prank(other);
        MockToken(WETH).approve(address(amm), type(uint256).max);
        vm.prank(owner);
        amm.setPairVault(WETH, USDC, other);
        _publish(DELTA, _steps());
        (uint256 header, uint256[] memory ext) = _quoteWithTable(DELTA, 1e36 / MID, _steps());
        _send(wethUsdc, header, ext);

        _swap(USDT, WETH, 32_000_000e6);
        assertEq(amm.quote(USDC, WETH, 1_600e6), 1e18 * (SPREAD_SCALE - DELTA) / 1e18);
    }

    /// Where `fills` lives and what it holds: slot 6, one word per vault and token it pays out,
    /// the block number above the vault's balance at the block's first fill above what the fills
    /// are worth.
    function test_storage_fillsSitAfterTheQuotes() public {
        _publish(DELTA, _steps());
        _swap(USDT, WETH, 1_600_000e6);
        uint256 recorded = (vm.getBlockNumber() << 208) | (uint256(40_000e18) << 104) | 1_000e18;
        assertEq(amm.fills(vault, WETH), recorded, "getter");
        bytes32 slot = keccak256(abi.encode(WETH, keccak256(abi.encode(vault, FILLS_SLOT))));
        assertEq(uint256(vm.load(address(amm), slot)), recorded, "slot");
        assertEq(amm.fills(vault, USDT), 0, "the other direction");
    }

    function test_theNextBlockStartsOverAgainstWhatTheVaultHoldsThen() public {
        _publish(DELTA, _steps());
        uint256 first = _swap(WETH, USDT, 4_000e18);
        _nextBlock();
        _publish(DELTA, _steps());
        // The vault paid out 10% of its USDT, so the same 4,000 WETH is now more than 10% of
        // it and its last part pays 2 bp.
        uint256 next = amm.quote(WETH, USDT, 4_000e18);
        assertLt(next, first);
        assertGt(next, _usdt(4_000, DELTA + 2e14));
    }

    /// The count is the block's, not the quote's: a second update landing in the same block
    /// continues it.
    function test_aSecondUpdateInTheBlockKeepsTheCount() public {
        _publish(DELTA, _steps());
        _swap(WETH, USDT, 4_000e18);
        _publish(DELTA, _steps());
        assertEq(amm.quote(WETH, USDT, 4_000e18), _usdt(4_000, DELTA + 2e14));
    }

    /// At block zero an unwritten count reads as one for this block. It holds no balance, which
    /// is how it is told apart from a real one.
    function test_anUnwrittenCountAtBlockZeroIsNothingFilled() public {
        vm.roll(0);
        _publish(DELTA, _steps());
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
    }

    function test_aVaultTooLargeToCountIsRefused() public {
        _publish(DELTA, _steps());
        uint256 balance = 64_000_000e6 + (1 << 104);
        MockToken(USDT).mint(vault, 1 << 104);
        vm.expectRevert(abi.encodeWithSelector(FilledOverflow.selector, balance));
        amm.quote(WETH, USDT, 1e18);
    }

    /// A fill can be worth more at mid than the vault holds, when its charge takes most of it:
    /// a count past the bits `fills` keeps it in is refused rather than wrapped, by `quote` as
    /// by `swap`, and `quoteFillable` offers no more than the count can still hold.
    function test_aBlocksFillsPastTheCountsBitsAreRefused() public {
        uint256[] memory rows = new uint256[](1);
        rows[0] = _row(0, 900_000);
        _publish(DELTA, rows);
        MockToken(USDT).mint(vault, (1 << 104) - 1 - 64_000_000e6);
        // Worth twice the vault at mid, paying out a fifth of it.
        uint256 amountIn = Math.mulDiv(uint256(2) << 104, 1e36, MID * 1e6);
        uint256 counted = Math.mulDiv(amountIn, MID * 1e6, 1e36, Math.Rounding.Ceil);
        vm.expectRevert(abi.encodeWithSelector(FilledOverflow.selector, counted));
        amm.quote(WETH, USDT, amountIn);
        MockToken(WETH).mint(address(amm), amountIn);
        vm.expectRevert(abi.encodeWithSelector(FilledOverflow.selector, counted));
        amm.swap(WETH, USDT, amountIn, 0, recipient, block.timestamp);

        (uint256 fillable, uint256 out) = amm.quoteFillable(WETH, USDT, amountIn);
        assertLe(Math.mulDiv(fillable, MID * 1e6, 1e36, Math.Rounding.Ceil), (1 << 104) - 1);
        assertGt(fillable, amountIn / 3);
        assertEq(_swap(WETH, USDT, fillable), out);
    }

    function test_quoteFillableStopsWhereTheVaultRunsOut() public {
        _publish(DELTA, _steps());
        // An order worth twice the vault: the fill is what the vault can pay, to the unit.
        (uint256 fillable, uint256 out) = amm.quoteFillable(WETH, USDT, 80_000e18);
        assertLt(fillable, 80_000e18);
        assertApproxEqAbs(out, 64_000_000e6, 1);
        assertEq(amm.quote(WETH, USDT, fillable), out);
        assertEq(_swap(WETH, USDT, fillable), out);
    }

    function testFuzz_aSplitPaysWhatTheWholePays(uint256 seed, uint256 x, uint256 y, bool sell0) public {
        _publish(DELTA, _random(seed, 1 + seed % 15));
        (address tokenIn, address tokenOut) = _tokens(sell0);
        x = _amount(sell0, x);
        y = _amount(sell0, y);
        uint256 whole = amm.quote(tokenIn, tokenOut, x + y);
        uint256 parts = _swap(tokenIn, tokenOut, x) + _swap(tokenIn, tokenOut, y);
        assertLe(parts, whole);
        // And loses no more than the rounding of the parts: a unit each, and the unit the
        // second leg's count starts past the first's worth.
        assertGe(parts + 3, whole);
    }

    /// What `PropAMMRouter` holds a venue to when it trims a leg: the floored pro-rata share
    /// of the quote it ranked the venue by.
    function testFuzz_aSmallerLegGetsAtLeastItsShare(
        uint256 seed,
        uint256 fill,
        uint256 leg,
        bool sell0,
        uint256 before
    ) public {
        _publish(DELTA, _random(seed, 1 + seed % 15));
        (address tokenIn, address tokenOut) = _tokens(sell0);
        if (before % 2 == 1) _swap(tokenIn, tokenOut, _amount(sell0, before));
        fill = _amount(sell0, fill);
        leg = bound(leg, 1, fill);
        uint256 out = amm.quote(tokenIn, tokenOut, fill);
        assertGe(amm.quote(tokenIn, tokenOut, leg), out * leg / fill);
    }

    function testFuzz_quoteFillableNeverOverdraws(
        uint256 seed,
        uint256 want,
        uint256 cap,
        uint256 leg,
        bool sell0,
        uint256 delta,
        uint256 before
    ) public {
        delta = bound(delta, 0, 9e17);
        _publish(delta, _random(seed, 1 + seed % 15));
        (address tokenIn, address tokenOut) = _tokens(sell0);
        if (before % 2 == 1) {
            (uint256 room,) = amm.quoteFillable(tokenIn, tokenOut, _amount(sell0, before));
            if (room != 0 && amm.quote(tokenIn, tokenOut, room) != 0) _swap(tokenIn, tokenOut, room);
        }
        want = _amount(sell0, want);
        // The vault lets the instance move only `cap` of tokenOut.
        cap = sell0 ? bound(cap, 1, 30_000_000e6) : bound(cap, 1, 18_000e18);
        vm.prank(vault);
        MockToken(tokenOut).approve(address(amm), cap);

        (uint256 fillable, uint256 out) = amm.quoteFillable(tokenIn, tokenOut, want);
        assertLe(fillable, want);
        assertLe(out, cap);
        if (fillable == 0) return;
        assertEq(amm.quote(tokenIn, tokenOut, fillable), out);
        // Not overly cautious: a fill one part in a million larger would overdraw.
        if (fillable < want) {
            uint256 more = fillable + fillable / 1e6 + (sell0 ? 1e12 : 1e4);
            if (more <= want) assertGt(amm.quote(tokenIn, tokenOut, more), cap, "a larger fill fits");
        }
        // Every smaller leg gets at least its share, floored as the router floors it, and swaps.
        leg = bound(leg, 1, fillable);
        uint256 legOut = amm.quote(tokenIn, tokenOut, leg);
        assertGe(legOut, out * leg / fillable);
        // A leg worth less than a unit of tokenOut is one `swap` refuses.
        if (legOut != 0) assertEq(_swap(tokenIn, tokenOut, leg), legOut);
    }

    function testFuzz_outputRisesWithSize(uint256 seed, uint256 x, uint256 y, bool sell0) public {
        _publish(DELTA, _random(seed, 1 + seed % 15));
        (address tokenIn, address tokenOut) = _tokens(sell0);
        x = _amount(sell0, x);
        y = _amount(sell0, y);
        if (x > y) (x, y) = (y, x);
        assertLe(amm.quote(tokenIn, tokenOut, x), amm.quote(tokenIn, tokenOut, y));
    }

    //------------------------------
    // FLAG_ASYM_TABLE: a table per side
    //------------------------------

    /// The per-side vector shared with `quote-updater` (`update.rs`): the size-table vector with
    /// `rest:3` for takers selling token1.
    function test_vectors_tablePerSide() public {
        vm.roll(24_000_000);
        uint256 header = 0x0000016e3600010a0001c6bf526340000000000000000056bc75e2d631000000;
        uint256[] memory ext = new uint256[](2);
        ext[0] = 0x000300000000000000000000000000000000000001f4493e0000c8186a000000;
        ext[1] = 0x000100000000000000000000000000000000000000000000000000000000012c;
        (uint256 built, uint256[] memory builtExt) = _quoteWithTables(DELTA, MID, _steps(), _flat(300));
        assertEq(header, built, "header");
        assertEq(ext, builtExt, "ext");
        _send(wethUsdt, header, ext);
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 3e14));
    }

    /// The same vector with a retail delta of 1 bp, its word between the two tables, byte for byte
    /// as `quote-updater/src/update.rs` encodes it. Each side still prices from its own table.
    function test_vectors_tablePerSideAndRetailDelta() public {
        vm.roll(24_000_000);
        uint256 header = 0x0000016e3600010e0001c6bf526340000000000000000056bc75e2d631000000;
        uint256[] memory ext = new uint256[](3);
        ext[0] = 0x000300000000000000000000000000000000000001f4493e0000c8186a000000;
        ext[1] = 0x00000000000000000000000000000000000000000000000000005af3107a4000;
        ext[2] = 0x000100000000000000000000000000000000000000000000000000000000012c;
        _send(wethUsdt, header, ext);
        (uint256 storedHeader, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(storedHeader, header, "header");
        assertEq(stored, ext, "ext");
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 3e14));
    }

    /// Takers selling token0 (WETH here) pay the first table, takers selling token1 the second.
    function test_asym_eachSideReadsItsOwnTable() public {
        _publishBySide(DELTA, _steps(), _flat(300));
        // 8,000 WETH is 20% of the USDT: half free, half at 2 bp.
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
        // 12.8M USDT is 20% of the WETH, at 3 bp all the way.
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 3e14));

        _publishBySide(DELTA, _flat(300), _steps());
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 3e14));
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 1e14));
    }

    /// Each side prices, fills, counts and caps exactly as a quote carrying only its own table:
    /// the same answers from `quote`, `quoteFillable` and `swap`, one fill after another.
    function testFuzz_asym_eachSideIsItsOwnTableAlone(uint256 seed, uint256 x, uint256 y, uint256 want, bool sell0)
        public
    {
        uint256[] memory rows0 = _random(seed, 1 + seed % 15);
        uint256[] memory rows1 = _random(uint256(keccak256(abi.encode(seed, "side 1"))), 1 + (seed >> 4) % 15);
        uint256 before = vm.snapshotState();
        _publishBySide(DELTA, rows0, rows1);
        uint256[] memory bySide = _sideAnswers(sell0, x, y, want);
        vm.revertToState(before);
        _publish(DELTA, sell0 ? rows0 : rows1);
        assertEq(bySide, _sideAnswers(sell0, x, y, want));
    }

    /// The second table starts where the first ends, after any wide `mid`: with a wide `mid` and a
    /// three-word first table it is `ext[4]`, the first word in `overflowExt`. `latestQuote` hands
    /// both back as sent, a second table of two words too, and each side prices from its own.
    function test_asym_theSecondTableStartsWhereTheFirstEnds() public {
        for (uint256 wide = 0; wide < 2; wide++) {
            for (uint256 words0 = 1; words0 <= 3; words0++) {
                for (uint256 words1 = 1; words1 <= 2; words1++) {
                    _theSecondTableStartsWhereTheFirstEnds(wide, words0, words1);
                }
            }
        }
    }

    function _theSecondTableStartsWhereTheFirstEnds(uint256 wide, uint256 words0, uint256 words1) internal {
        _nextBlock();
        uint256 mid = wide == 1 ? uint256(type(uint128).max) + 1 : MID;
        uint256[] memory rows1 = words1 == 1 ? _flat(300) : _ladder(12);
        (uint256 header, uint256[] memory ext) = _quoteWithTables(DELTA, mid, _ladder(6 * words0), rows1);
        assertEq(ext.length, wide + words0 + words1);
        _send(wethUsdt, header, ext);

        (uint256 storedHeader, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(storedHeader, header, "header");
        assertEq(stored, ext, "ext");
        assertEq(_storedExt(wethUsdt, wide + words0), ext[wide + words0], "second table's word");

        // Worth 1.6 USDT at MID; one wei is worth about 340 at the wide `mid`.
        uint256 weth = wide == 1 ? 1 : 1e15;
        vm.record();
        uint256 sold0 = amm.quote(WETH, USDT, weth);
        (bytes32[] memory reads,) = vm.accesses(address(amm));
        assertFalse(_reads(reads, _extSlot(wethUsdt, wide + words0)), "side 0 reads the second table");
        vm.record();
        uint256 sold1 = amm.quote(USDT, WETH, 12_800_000e6);
        (reads,) = vm.accesses(address(amm));
        assertTrue(_reads(reads, _extSlot(wethUsdt, wide)), "side 1 skips the first table's first word");
        for (uint256 k = 1; k < words0; k++) {
            assertFalse(_reads(reads, _extSlot(wethUsdt, wide + k)), "side 1 reads more of the first table");
        }
        assertTrue(_reads(reads, _extSlot(wethUsdt, wide + words0)), "side 1 skips its table");
        uint256 before = vm.snapshotState();
        (header, ext) = _quoteWithTable(DELTA, mid, _ladder(6 * words0));
        _send(wethUsdt, header, ext);
        assertEq(amm.quote(WETH, USDT, weth), sold0, "side 0");
        (header, ext) = _quoteWithTable(DELTA, mid, rows1);
        _send(wethUsdt, header, ext);
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), sold1, "side 1");
        vm.revertToState(before);
    }

    /// A quote's flags say which stored words are its tables, whatever earlier quotes left behind.
    function test_asym_aLaterQuoteReadsOnlyItsOwnTables() public {
        _publishBySide(DELTA, _ladder(12), _flat(300));

        // One table: both sides read it, and the second table's word left in storage is not read.
        _nextBlock();
        _publish(DELTA, _steps());
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 1e14));
        (, uint256[] memory stored) = amm.latestQuote(wethUsdt);
        assertEq(stored.length, 1);

        // Two tables again, the first now one word: the second lands where the first's second
        // word was.
        _nextBlock();
        _publishBySide(DELTA, _steps(), _flat(500));
        assertEq(amm.quote(WETH, USDT, 8_000e18), _usdt(8_000, DELTA + 1e14));
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 5e14));
        (, stored) = amm.latestQuote(wethUsdt);
        assertEq(stored.length, 2);
    }

    /// `FLAG_ASYM_TABLE` adds a table to `FLAG_SIZE_TABLE`'s; alone it is a flag this
    /// implementation cannot price, beside a retail delta too.
    function test_asym_refusesASecondTableWithoutAFirst() public {
        uint256[] memory words = _tableWords(_steps());
        _expectFlagsRefused(FLAG_ASYM_TABLE, words);
        _expectFlagsRefused(FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE, _concat(new uint256[](1), words));
    }

    /// The second table is checked as the first is: its count, its rows, its top charge with
    /// `delta`, and the words its count calls for.
    function test_asym_refusesAMalformedSecondTable() public {
        uint256[] memory first = _tableWords(_steps());
        uint256[] memory none = new uint256[](1);
        none[0] = _row(0, 100);
        _expectBySideRefused(DELTA, _concat(first, none), abi.encodeWithSelector(MalformedSizeTable.selector, 0));

        uint256[] memory unordered = _steps();
        unordered[1] = _row(50_000, 200);
        _expectBySideRefused(
            DELTA, _concat(first, _tableWords(unordered)), abi.encodeWithSelector(InvalidSizeTable.selector, 1)
        );

        _expectBySideRefused(
            DELTA,
            _concat(first, _tableWords(_flat(999_500))),
            abi.encodeWithSelector(SpreadTooWide.selector, DELTA + 999_500e12)
        );
        // The first table's top charge is fine at that delta; the second's is not.
        _expectBySideRefused(
            SPREAD_SCALE - 400e12,
            _concat(_tableWords(_flat(100)), _tableWords(_flat(400))),
            abi.encodeWithSelector(SpreadTooWide.selector, SPREAD_SCALE)
        );

        _expectBySideRefused(DELTA, first, abi.encodeWithSelector(InvalidExtLength.selector, 2, 1));
        uint256[] memory eight = _tableWords(_ladder(8));
        uint256[] memory short = new uint256[](1);
        short[0] = eight[0];
        _expectBySideRefused(DELTA, _concat(first, short), abi.encodeWithSelector(InvalidExtLength.selector, 3, 2));

        // A word past both tables.
        uint256[] memory extra = _concat(_concat(first, _tableWords(_flat(300))), new uint256[](1));
        _expectBySideRefused(DELTA, extra, abi.encodeWithSelector(InvalidExtLength.selector, 2, 3));
    }

    /// In a batch each quote reads its own tables, two or one, and the next quote's words start
    /// after them.
    function test_asym_updateManyReadsEachQuotesTables() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdt;
        keys[1] = wethUsdc;
        uint256[] memory headers = new uint256[](2);
        uint256[] memory first;
        uint256[] memory second;
        (headers[0], first) = _quoteWithTables(DELTA, MID, _ladder(8), _flat(300));
        (headers[1], second) = _quoteWithTables(DELTA, uint256(type(uint128).max) + 1, _flat(100), _steps());
        vm.prank(updater);
        amm.updateMany(keys, headers, _now(), _concat(first, second), "");

        (uint256 usdtHeader, uint256[] memory usdtExt) = amm.latestQuote(wethUsdt);
        assertEq(usdtHeader, headers[0]);
        assertEq(usdtExt, first);
        (uint256 usdcHeader, uint256[] memory usdcExt) = amm.latestQuote(wethUsdc);
        assertEq(usdcHeader, headers[1]);
        assertEq(usdcExt, second);
        assertEq(amm.quote(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 3e14));
    }

    /// Of every flags byte, the update takes exactly the wide `mid`, one table, the retail delta,
    /// and a second table beside a first, in any mix with each other, and refuses the rest before
    /// reading `ext`.
    function test_asym_takesExactlyTheFlagsItCanPrice() public {
        uint256 wideMid = uint256(type(uint128).max) + 1;
        uint256 table = _tableWords(_steps())[0];
        for (uint256 flags = 0; flags < 256; flags++) {
            bool priced = flags < 0x08 || flags == 0x0a || flags == 0x0b || flags == 0x0e || flags == 0x0f;
            uint256 n = (flags & 1) + (flags >> 1 & 1) + (flags >> 2 & 1) + (flags >> 3 & 1);
            uint256[] memory ext = new uint256[](n);
            uint256 k = 0;
            if (flags & FLAG_WIDE_MID != 0) ext[k++] = wideMid;
            if (flags & FLAG_SIZE_TABLE != 0) ext[k++] = table;
            if (flags & FLAG_RETAIL_DELTA != 0) ext[k++] = DELTA;
            if (flags & FLAG_ASYM_TABLE != 0) ext[k++] = table;
            uint256 header =
                _header(vm.getBlockNumber(), UPDATE_VERSION, flags, DELTA, flags & FLAG_WIDE_MID != 0 ? 0 : MID);
            if (!priced) {
                // Refused before `ext` is read: with none of the words the flags call for, too.
                vm.prank(updater);
                vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, flags));
                amm.update(wethUsdt, header, _now(), new uint256[](0), "");
                vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, flags));
            }
            vm.prank(updater);
            amm.update(wethUsdt, header, _now(), ext, "");
            if (priced) {
                (uint256 stored, uint256[] memory storedExt) = amm.latestQuote(wethUsdt);
                assertEq(stored, header);
                assertEq(storedExt, ext);
            }
        }
    }

    /// A quote with one table after a quote with two reads one: the flag is each header's own.
    function test_asym_updateManyReadsOneTableAfterTwo() public {
        uint256[] memory keys = new uint256[](2);
        keys[0] = wethUsdc;
        keys[1] = wethUsdt;
        uint256[] memory headers = new uint256[](2);
        uint256[] memory first;
        uint256[] memory second;
        (headers[0], first) = _quoteWithTables(DELTA, MID, _flat(100), _flat(300));
        (headers[1], second) = _quoteWithTable(DELTA, MID, _steps());
        vm.prank(updater);
        amm.updateMany(keys, headers, _now(), _concat(first, second), "");

        (, uint256[] memory usdcExt) = amm.latestQuote(wethUsdc);
        assertEq(usdcExt, first);
        (uint256 usdtHeader, uint256[] memory usdtExt) = amm.latestQuote(wethUsdt);
        assertEq(usdtHeader, headers[1]);
        assertEq(usdtExt, second);
        assertEq(amm.quote(USDT, WETH, 3_200_000e6), _weth(2_000, DELTA));
    }

    /// A pair's two sides pay out different tokens, so a fill on either leaves the other's count,
    /// and where it prices in its table, where it started.
    function test_asym_eachSideCountsOnItsOwnTable() public {
        uint256 before = vm.snapshotState();
        _publishBySide(DELTA, _steps(), _steps());
        _swap(WETH, USDT, 12_000e18);
        assertEq(amm.fills(vault, WETH), 0, "selling WETH");
        assertEq(amm.quote(USDT, WETH, 6_400_000e6), _weth(4_000, DELTA));
        assertEq(amm.quote(WETH, USDT, 4_000e18), _usdt(4_000, DELTA + 5e14));

        vm.revertToState(before);
        _publishBySide(DELTA, _steps(), _steps());
        _swap(USDT, WETH, 19_200_000e6);
        assertEq(amm.fills(vault, USDT), 0, "buying WETH");
        assertEq(amm.quote(WETH, USDT, 4_000e18), _usdt(4_000, DELTA));
        assertEq(amm.quote(USDT, WETH, 6_400_000e6), _weth(4_000, DELTA + 5e14));
    }

    /// Tables per side price from the vault's count of the token paid out, shared by its pairs:
    /// WETH bought on WETH/USDC, where the taker sells token0, and on WETH/USDT, where it sells
    /// token1, continue one count, each fill priced by its own pair's table for its side: 0, 2
    /// and 5 bp on WETH/USDC, 0, 1.5 and 4 bp on WETH/USDT. Neither counts for the token taken in.
    function test_asym_aVaultsPairsShareTheCountAcrossSides() public {
        uint256[] memory buyingOnUsdt = new uint256[](3);
        buyingOnUsdt[0] = _row(100_000, 0);
        buyingOnUsdt[1] = _row(300_000, 150);
        buyingOnUsdt[2] = _row(0, 400);
        _publishBySide(DELTA, _flat(300), buyingOnUsdt);
        (uint256 header, uint256[] memory ext) = _quoteWithTables(DELTA, 1e36 / MID, _steps(), _flat(400));
        _send(wethUsdc, header, ext);

        assertEq(_swap(USDC, WETH, 6_400_000e6), _weth(4_000, DELTA), "WETH/USDC's first row");
        assertEq(amm.fills(vault, WETH) & ((1 << 104) - 1), 4_000e18);
        assertEq(amm.fills(vault, USDC), 0, "USDC taken in");

        assertEq(_swap(USDT, WETH, 12_800_000e6), _weth(8_000, DELTA + 1.5e14), "WETH/USDT's second row");
        assertEq(amm.fills(vault, WETH) & ((1 << 104) - 1), 12_000e18);
        assertEq(amm.fills(vault, USDT), 0, "USDT taken in");

        assertEq(amm.quote(USDC, WETH, 1_600e6), _weth(1, DELTA + 5e14), "WETH/USDC's last row");
        assertEq(amm.quote(USDT, WETH, 1_600e6), _weth(1, DELTA + 4e14), "WETH/USDT's last row");
        assertEq(amm.quote(WETH, USDT, 1e18), _usdt(1, DELTA + 3e14), "selling WETH on WETH/USDT");
        assertEq(amm.quote(WETH, USDC, 1e18), _usdt(1, DELTA + 4e14), "selling WETH on WETH/USDC");
    }

    //------------------------------
    // Helpers
    //------------------------------

    /// One row: `charge` millionths at every size.
    function _flat(uint256 charge) internal pure returns (uint256[] memory r) {
        r = new uint256[](1);
        r[0] = _row(0, charge);
    }

    function _publishBySide(uint256 delta, uint256[] memory rows0, uint256[] memory rows1) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithTables(delta, MID, rows0, rows1);
        _send(wethUsdt, header, ext);
    }

    /// What one side answers: a quote, the fillable part of `want` and its output, then a fill of
    /// `x` and a quote of `y` after it.
    function _sideAnswers(bool sell0, uint256 x, uint256 y, uint256 want) internal returns (uint256[] memory r) {
        (address tokenIn, address tokenOut) = _tokens(sell0);
        x = _amount(sell0, x);
        y = _amount(sell0, y);
        r = new uint256[](5);
        r[0] = amm.quote(tokenIn, tokenOut, x);
        (r[1], r[2]) =
            amm.quoteFillable(tokenIn, tokenOut, sell0 ? bound(want, 1, 80_000e18) : bound(want, 1, 128_000_000e6));
        r[3] = _swap(tokenIn, tokenOut, x);
        r[4] = amm.quote(tokenIn, tokenOut, y);
    }

    /// Word `i` of a pair's stored `ext`, read from storage: `inlineExt` for the first four,
    /// `overflowExt` past them.
    function _storedExt(uint256 key, uint256 i) internal view returns (uint256) {
        return uint256(vm.load(address(amm), _extSlot(key, i)));
    }

    function _extSlot(uint256 key, uint256 i) internal pure returns (bytes32) {
        bytes32 base = keccak256(abi.encode(key, QUOTES_SLOT));
        if (i < 4) return bytes32(uint256(base) + 1 + i);
        return keccak256(abi.encode(i, bytes32(uint256(base) + 5)));
    }

    function _reads(bytes32[] memory reads, bytes32 slot) internal pure returns (bool) {
        for (uint256 i = 0; i < reads.length; i++) {
            if (reads[i] == slot) return true;
        }
        return false;
    }

    function _expectFlagsRefused(uint256 flags, uint256[] memory ext) internal {
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(UnsupportedUpdateFlags.selector, flags));
        amm.update(wethUsdt, _header(vm.getBlockNumber(), UPDATE_VERSION, flags, DELTA, MID), _now(), ext, "");
    }

    function _expectBySideRefused(uint256 delta, uint256[] memory ext, bytes memory reason) internal {
        uint256 header = _header(vm.getBlockNumber(), UPDATE_VERSION, FLAG_SIZE_TABLE | FLAG_ASYM_TABLE, delta, MID);
        vm.prank(updater);
        vm.expectRevert(reason);
        amm.update(wethUsdt, header, _now(), ext, "");
    }

    function _concat(uint256[] memory a, uint256[] memory b) internal pure returns (uint256[] memory c) {
        c = new uint256[](a.length + b.length);
        for (uint256 i = 0; i < a.length; i++) {
            c[i] = a[i];
        }
        for (uint256 i = 0; i < b.length; i++) {
            c[a.length + i] = b[i];
        }
    }

    /// The expected WETH out of selling `weth` whole WETH's worth of USDT at `spread`.
    function _weth(uint256 weth, uint256 spread) internal pure returns (uint256) {
        return weth * 1e18 * (SPREAD_SCALE - spread) / 1e18;
    }

    /// First 10% of the vault free, 10% to 30% at 2 bp, above that 5 bp.
    function _steps() internal pure returns (uint256[] memory r) {
        r = new uint256[](3);
        r[0] = _row(100_000, 0);
        r[1] = _row(300_000, 200);
        r[2] = _row(0, 500);
    }

    /// `count` rows, each 3% of the vault wide and charging 0.1 bp more than the last, from 0.
    function _ladder(uint256 count) internal pure returns (uint256[] memory r) {
        r = new uint256[](count);
        for (uint256 i = 0; i < count; i++) {
            r[i] = _row(i + 1 == count ? 0 : (i + 1) * 30_000, i * 10);
        }
    }

    /// The thirty-row ladder's average charge, at 1e18, over a fill worth `atMid` of USDT from
    /// an untouched 64M vault, worked out row by row and rounded up as the contract rounds.
    function _ladderAverage(uint256 atMid) internal pure returns (uint256) {
        uint256 to = Math.mulDiv(atMid, 1e18, 64_000_000e6, Math.Rounding.Ceil);
        uint256 total;
        for (uint256 i = 0; i < 30; i++) {
            uint256 start = i * 3e16;
            if (start >= to) break;
            uint256 end = i == 29 ? to : Math.min((i + 1) * 3e16, to);
            total += i * 10 * (end - start);
        }
        return Math.mulDiv(total, 1e12, to, Math.Rounding.Ceil);
    }

    /// A valid table of `count` rows: each ending up to 8% of the vault past the last (less for
    /// long tables, which must fit 20 bits), charges never falling and never above 11%.
    function _random(uint256 seed, uint256 count) internal pure returns (uint256[] memory r) {
        r = new uint256[](count);
        uint256 end;
        uint256 step = count > 12 ? 1_000_000 / count : 80_000;
        uint256 charge = (seed >> 8) % 50;
        for (uint256 i = 0; i < count; i++) {
            seed = uint256(keccak256(abi.encode(seed)));
            end += 1 + seed % step;
            charge += (seed >> 32) % 400;
            r[i] = _row(i + 1 == count ? 0 : end, charge);
        }
    }

    /// The table rules, written apart from `SizeTable.check`.
    function _wellFormed(uint256[] memory words, uint256 delta) internal pure returns (bool) {
        if (words.length == 0) return false;
        uint256 n = words[0] >> 240;
        if (n == 0 || n > 255 || words.length != (n + 5) / 6) return false;
        uint256 prevEnd;
        uint256 prevCharge;
        for (uint256 i = 0; i < 6 * words.length; i++) {
            uint256 r = (words[i / 6] >> (40 * (i % 6))) & ((1 << 40) - 1);
            if (i >= n) {
                if (r != 0) return false;
                continue;
            }
            uint256 end = r >> 20;
            uint256 charge = r & ((1 << 20) - 1);
            if (charge < prevCharge) return false;
            if (i + 1 == n ? end != 0 : end <= prevEnd) return false;
            if (delta + charge * 1e12 >= SPREAD_SCALE) return false;
            (prevEnd, prevCharge) = (end, charge);
        }
        for (uint256 k = 1; k < words.length; k++) {
            if (words[k] >> 240 != 0) return false;
        }
        return true;
    }

    function _publish(uint256 delta, uint256[] memory rows) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithTable(delta, MID, rows);
        _send(wethUsdt, header, ext);
    }

    function _send(uint256 key, uint256 header, uint256[] memory ext) internal {
        vm.prank(updater);
        amm.update(key, header, _now(), ext, "");
    }

    function _tableHeader(uint256 delta) internal view returns (uint256) {
        return _header(vm.getBlockNumber(), UPDATE_VERSION, FLAG_SIZE_TABLE, delta, MID);
    }

    function _expectRefused(uint256[] memory ext, bytes memory reason) internal {
        _expectRefused(DELTA, ext, reason);
    }

    function _expectRefused(uint256 delta, uint256[] memory ext, bytes memory reason) internal {
        vm.prank(updater);
        vm.expectRevert(reason);
        amm.update(wethUsdt, _tableHeader(delta), _now(), ext, "");
    }

    function _copy(uint256[] memory a) internal pure returns (uint256[] memory b) {
        b = new uint256[](a.length);
        for (uint256 i = 0; i < a.length; i++) {
            b[i] = a[i];
        }
    }

    function _swap(address tokenIn, address tokenOut, uint256 amountIn) internal returns (uint256) {
        MockToken(tokenIn).mint(address(amm), amountIn);
        return amm.swap(tokenIn, tokenOut, amountIn, 0, recipient, block.timestamp);
    }

    function _tokens(bool sell0) internal pure returns (address tokenIn, address tokenOut) {
        return sell0 ? (WETH, USDT) : (USDT, WETH);
    }

    /// Up to 30% of the vault either way, and never so little that it is worth less than a unit
    /// of tokenOut, which `swap` refuses.
    function _amount(bool sell0, uint256 x) internal pure returns (uint256) {
        return sell0 ? bound(x, 1e12, 12_000e18) : bound(x, 1, 19_200_000e6);
    }

    /// The expected output of `weth` whole WETH at `spread`.
    function _usdt(uint256 weth, uint256 spread) internal pure returns (uint256) {
        return weth * 1600e6 * (SPREAD_SCALE - spread) / 1e18;
    }

    function _now() internal view returns (uint64) {
        return uint64(vm.getBlockTimestamp());
    }

    function _deployToken(address where, uint8 decimals) internal {
        vm.etch(where, address(new MockToken()).code);
        MockToken(where).setDecimals(decimals);
    }
}
