// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {FilledOverflow, InsufficientVaultBalance, PropAMM, SpreadTooWide} from "../src/PropAMM.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {Quotes} from "./utils/Quotes.sol";

/// Size tables where rounding is not lost in the noise: two tokens with no decimals, so a unit
/// of worth is a whole token, and vaults small enough that a row ends partway through one. Here
/// the invariants hold exactly, with no allowance for rounding: a fill `quoteFillable` offers
/// pays out no more than the vault can move, a split pays no more than the whole, a smaller fill
/// gets at least its share, and a larger one no less.
contract PropAMMSizeTableUnitsTest is Quotes {
    address constant A = address(uint160(0xA0000)); // token0
    address constant B = address(uint160(0xB0000));
    uint256 constant ONE = 1e18;
    uint256 constant FILL_MASK = (1 << 104) - 1;

    address owner = makeAddr("owner");
    address vault = makeAddr("vault");
    address updater = makeAddr("updater");
    address recipient = makeAddr("recipient");

    PropAMM amm;
    uint256 key;

    function setUp() public {
        _deployToken(A);
        _deployToken(B);
        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](1);
        pairs[0] = _pair(A, B, vault);
        amm = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, _only(updater), pairs))
                )
            )
        );
        key = _keyOf(A, B);
    }

    /// A row ending at 10.9 units ends at 10 for pricing and sizing alike, so the fill offered
    /// pays out no more than the allowance.
    function test_quoteFillableStaysWithinTheAllowanceWhereARowEndsMidUnit() public {
        _vault(109, 11);
        _publish(0.995e18, 0, _rows2(100_000, 0, 900_000));
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 20);
        assertLe(out, 11);
        assertGt(fillable, 0);
        assertEq(_swap(fillable), out);
    }

    /// Four fills worth 2.5 each against one worth 10: each counts for 3 units, so the split
    /// starts each fill no earlier in the table than the whole does and pays no more: 2 + 2 + 2
    /// in the first 25% of 40, then 1.5 at 60% plus 0.4 back on the one unit left there, 1.
    function test_aSplitPaysNoMoreThanTheWholeAtUnitScale() public {
        _vault(40, type(uint256).max);
        _publish(2.5e18, 0, _rows2(250_000, 0, 400_000));
        assertEq(amm.quote(A, B, 4), 10);
        uint256 parts;
        for (uint256 i = 0; i < 4; i++) {
            parts += _swap(1);
        }
        assertEq(parts, 7);
        assertEq(amm.fills(vault, B) & FILL_MASK, 12, "each fill counts for its worth rounded up");
    }

    /// Splitting a row in two at the same charge changes nothing a fill is priced at, so it must
    /// change nothing `quoteFillable` offers either.
    function test_aRedundantRowChangesNothingOffered() public {
        _vault(10, 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 500_000);
        _publish(ONE, 0, one);
        (uint256 fillOne, uint256 outOne) = amm.quoteFillable(A, B, 10);

        _publish(ONE, 0, _rows2(100_000, 500_000, 500_000));
        (uint256 fillTwo, uint256 outTwo) = amm.quoteFillable(A, B, 10);
        assertEq(fillTwo, fillOne);
        assertEq(outTwo, outOne);
        assertEq(outOne, 1);
    }

    /// What `quoteFillable` offers, `swap` takes: never a fill whose worth would carry the
    /// block's count past the bits it is kept in.
    function test_quoteFillableNeverOffersAFillTheCountCannotHold() public {
        _vault(FILL_MASK, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 500_000);
        _publish(ONE, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, FILL_MASK + 1);
        assertLe(fillable, FILL_MASK);
        assertEq(amm.quote(A, B, fillable), out);
        assertEq(_swap(fillable), out);
    }

    /// No row may take the whole spread: a fill inside it would pay nothing, and `isActive`
    /// would answer true for a direction every trade reverts on.
    function test_update_refusesARowThatLeavesAFillNothing() public {
        _vault(1000, type(uint256).max);
        (uint256 header, uint256[] memory ext) = _quoteWithTable(0, ONE, _rows2(300_000, 0, 1_000_000));
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(SpreadTooWide.selector, ONE));
        amm.update(key, header, _now(), ext, "");

        (header, ext) = _quoteWithTable(0.5e18, ONE, _rows2(300_000, 0, 500_000));
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(SpreadTooWide.selector, ONE));
        amm.update(key, header, _now(), ext, "");

        (header, ext) = _quoteWithTable(0.5e18 - 1, ONE, _rows2(300_000, 0, 500_000));
        vm.prank(updater);
        amm.update(key, header, _now(), ext, "");
    }

    /// A fill worth a fraction of a unit past the most whole units that fit still fits: 1 A at
    /// 1.5 pays out 1.5, floored to the allowance of 1.
    function test_quoteFillableOffersAFillWorthAFractionOfAUnitMore() public {
        _vault(2, 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(1.5e18, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 1);
        assertEq(fillable, 1);
        assertEq(out, 1);
        assertEq(_swap(1), 1);
    }

    /// An order is compared to the cap on its exact worth, fraction included: 3 A at 1.3 is
    /// worth 3.9, past the 3.33 that 60% of it may be, and would pay out 2 against an
    /// allowance of 1; 2 A, worth 2.6, pays out 1.
    function test_quoteFillableComparesAnOrdersFractionOfAUnit() public {
        _vault(10, 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 400_000);
        _publish(1.3e18, 0, one);
        assertEq(amm.quote(A, B, 3), 2);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 3);
        assertEq(fillable, 2);
        assertEq(out, 1);
    }

    /// A fill fits while its exact payout stays below one unit more than the vault can send, a
    /// fraction short of it included: 2 A at a hair over 1, less a hair of spread, pays out
    /// 1.999...9, rounded down to the allowance of 1. 3 A pays 2.
    function test_quoteFillableTakesAPayoutAFractionShortOfAUnitMore() public {
        _vault(2, 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(ONE + 1, 1, one);
        assertEq(amm.quote(A, B, 2), 1);
        assertEq(amm.quote(A, B, 3), 2);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 2);
        assertEq(fillable, 2);
        assertEq(out, 1);
        (fillable, out) = amm.quoteFillable(A, B, 3);
        assertEq(fillable, 2);
        assertEq(out, 1);
    }

    /// Without a table, a request worth a fraction over the most a word holds is clipped to the
    /// cap, not refused for overflowing: here the cap is that most, `_midCap`'s peak.
    function test_quoteFillableClipsAnOrderPastAWordWithoutATable() public {
        uint256 most = type(uint256).max;
        _vault(most, most);
        (uint256 header, uint256[] memory ext) = _quote(ONE + 2 - 2 * 1e14, ONE + 1);
        vm.prank(updater);
        amm.update(key, header, _now(), ext, "");
        uint256 under = most / (ONE + 1) * ONE + (most % (ONE + 1)) * ONE / (ONE + 1);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, under + 1);
        assertEq(fillable, under);
        assertEq(out, amm.quote(A, B, under));
        assertGt(out, 0);
    }

    /// A request worth more at mid than a word holds, or whose worth times a row's rate is, is
    /// clipped to what fits, not refused.
    function test_quoteFillableClipsARequestTooLargeToPrice() public {
        _vault(100, 100);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(2e18, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, type(uint256).max);
        assertEq(fillable, 50);
        assertEq(out, 100);
        (fillable, out) = amm.quoteFillable(A, B, 1 << 200);
        assertEq(fillable, 50);
        assertEq(out, 100);
    }

    /// Where a unit of A moves the payout by a quarter of its last unit at SCALE (a mid of one
    /// wei of B, a rate of a quarter), an order whose payout is a fraction short of the next
    /// unit is answered whole, not with the most A that fits, which is more than it asked.
    function test_quoteFillableNeverOffersMoreThanTheOrder() public {
        _vault(2, 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(1, 0.75e18, one);
        // 8e18 - 1 A is the most that pays out 1; 8e18 - 3 pays it too, its payout a quarter
        // short of the most's.
        assertEq(amm.quote(A, B, 8e18 - 1), 1);
        assertEq(amm.quote(A, B, 8e18), 2);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 8e18 - 3);
        assertEq(fillable, 8e18 - 3);
        assertEq(out, 1);
        (fillable, out) = amm.quoteFillable(A, B, 8e18);
        assertEq(fillable, 8e18 - 1);
        assertEq(out, 1);
    }

    /// Selling B, at a mid so wide that a whole order of B, the most a word holds, is worth a
    /// hair under 2 A, and a spread leaving a rate of one: its payout floors to the capacity of
    /// 1, a fraction short of the next unit, so it fits whole, compared on the floor.
    function test_quoteFillableTakesTheLargestOrderWhosePayoutFloorsToTheCap() public {
        MockToken(A).mint(vault, 1);
        vm.prank(vault);
        MockToken(A).approve(address(amm), 1);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(1 << 255, ONE - 1, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(B, A, type(uint256).max);
        assertEq(fillable, type(uint256).max);
        assertEq(out, 1);
    }

    /// Converting a cap back past a word rounds up twice, once over `midNum` and once over the
    /// rate: at a mid a wei under 1e30, one unit of A pays 1e12 - 1, and fits a capacity of
    /// that exactly; at 1e30, it pays 1e12, a unit past it.
    function test_quoteFillableConvertsTheCapBackPastAWordRoundingUp() public {
        MockToken(A).setDecimals(36);
        MockToken(B).setDecimals(36);
        _vault(1e12 - 1, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(1e30 - 1, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 5);
        assertEq(fillable, 1);
        assertEq(out, 1e12 - 1);
        _nextBlock();
        _publish(1e30, 0, one);
        (fillable, out) = amm.quoteFillable(A, B, 5);
        assertEq(fillable, 0);
        assertEq(out, 0);
    }

    /// At 36 decimals and a mid of 1e30 a unit of A is worth 1e12 of B, and `midNum` times a
    /// row's rate passes a word: the cap converts back to A all the same.
    function test_quoteFillableConvertsTheCapBackPastAWord() public {
        MockToken(A).setDecimals(36);
        MockToken(B).setDecimals(36);
        _vault(1e24, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 0);
        _publish(1e30, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 1e30);
        assertEq(fillable, 1e12);
        assertEq(out, 1e24);
    }

    /// What the block has filled of a token leaves that much less room in the vault's count of it:
    /// `quoteFillable` offers no more than the rest of it.
    function test_quoteFillableLeavesRoomForTheBlocksEarlierFills() public {
        _vault(FILL_MASK, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 500_000);
        _publish(ONE, 0, one);
        _swap(1000);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, FILL_MASK);
        assertEq(fillable, FILL_MASK - 1000);
        assertEq(_swap(fillable), out);
        assertEq(amm.fills(vault, B) & FILL_MASK, FILL_MASK);
    }

    /// The room is the vault's: after a fill on A/B, a fill paying out B on B/C, where B sorts
    /// first, is offered no more than the rest of the count either.
    function test_quoteFillableLeavesRoomForAnotherPairsFills() public {
        address c = address(uint160(0xC0000));
        _deployToken(c);
        vm.prank(owner);
        amm.addPair(B, c, vault);
        _vault(FILL_MASK, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 500_000);
        _publish(ONE, 0, one);
        (uint256 header, uint256[] memory ext) = _quoteWithTable(0, ONE, one);
        vm.prank(updater);
        amm.update(_keyOf(B, c), header, _now(), ext, "");

        _swap(1000);
        (uint256 fillable, uint256 out) = amm.quoteFillable(c, B, FILL_MASK);
        assertEq(fillable, FILL_MASK - 1000);
        MockToken(c).mint(address(amm), fillable);
        assertEq(amm.swap(c, B, fillable, 0, recipient, block.timestamp), out);
        assertEq(amm.fills(vault, B) & FILL_MASK, FILL_MASK);
    }

    /// The largest table prices exactly, row by row: a fill reaching into the 255th row pays
    /// each row's charge on its part, against a sum taken here row by row.
    function test_theLargestTablePricesEveryRow() public {
        uint256 balance = 10_000_000;
        _vault(balance, type(uint256).max);
        uint256[] memory rows = new uint256[](255);
        for (uint256 i = 0; i < 255; i++) {
            rows[i] = _row(i + 1 == 255 ? 0 : (i + 1) * 4000, i * 3000);
        }
        _publish(ONE, 0, rows);
        uint256 fill = balance * 1025 / 1000;
        uint256 sum;
        uint256 start;
        for (uint256 i = 0; i < 255; i++) {
            uint256 end = i + 1 == 255 ? fill : (i + 1) * 4000 * balance / 1e6;
            sum += (end - start) * (ONE - i * 3000 * 1e12);
            start = end;
        }
        assertEq(amm.quote(A, B, fill), sum / ONE);
    }

    /// A row ends at its share of the vault rounded down: 10% of 109 is 10 units, so a fill of
    /// 11 pays the second row's 90% on its last unit, and 1.1 + 9 comes out at 10.
    function test_aRowEndsAtItsShareRoundedDown() public {
        _vault(109, type(uint256).max);
        _publish(ONE, 0, _rows2(100_000, 0, 900_000));
        assertEq(amm.quote(A, B, 10), 10);
        assertEq(amm.quote(A, B, 11), 10);
    }

    /// A fill whose last counted unit is a row's last pays that row's charge on all of it, not
    /// the next row's on its fraction and that row's on whole units: 13 A at 0.7 is worth 9.1
    /// and counts for 10, all inside the first 50% of 20, and pays out 9.1 at 95%, 8. Worth
    /// 10.5, counting for 11, its last unit is the next row's: 9.49999 back on the first 10.
    function test_aFillEndingOnARowsEndPaysThatRow() public {
        _vault(20, type(uint256).max);
        _publish(0.7e18, 0, _rows2(500_000, 50_000, 999_999));
        assertEq(amm.quote(A, B, 13), 8);
        assertEq(amm.quote(A, B, 15), 9);
    }

    /// `quoteFillable` offers the largest fill that pays out no more than the vault can send,
    /// floored as the payout is: worth 21 at 50% pays out 10.5, floored to 10; worth 22 pays 11.
    function test_quoteFillableOffersTheLargestFillThatFits() public {
        _vault(10, type(uint256).max);
        uint256[] memory one = new uint256[](1);
        one[0] = _row(0, 500_000);
        _publish(ONE, 0, one);
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 30);
        assertEq(fillable, 21);
        assertEq(out, 10);
        vm.expectRevert(abi.encodeWithSelector(InsufficientVaultBalance.selector, B, 11, 10));
        amm.quote(A, B, 22);
    }

    /// What a row's last unit leaves of what the fill may pay out still buys units in the rows
    /// after it, which pay out less each: one unit at 0% and nine at 90% pay out 1.9, floored
    /// to the allowance of 1.
    function test_quoteFillableWalksPastARowItFillsExactly() public {
        _vault(10, 1);
        _publish(ONE, 0, _rows2(100_000, 0, 900_000));
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, 20);
        assertEq(fillable, 10);
        assertEq(out, 1);
        assertEq(amm.quote(A, B, 11), 2);
    }

    function testFuzz_quoteFillableNeverOverdrawsASmallVault(
        uint256 seed,
        uint256 balance,
        uint256 allowance,
        uint256 mid,
        uint256 delta,
        uint256 want,
        uint256 before
    ) public {
        balance = bound(balance, 1, 1e6);
        allowance = bound(allowance, 1, balance + 10);
        // Whole B per A a third of the time, where a unit of A is whole units of worth, and a
        // hair over it a third, where a payout lands just short of a whole unit.
        if (mid % 3 == 0) mid = (1 + mid % 7) * ONE;
        else if (mid % 3 == 1) mid = (1 + mid % 7) * ONE + 1 + (mid >> 8) % 3;
        else mid = bound(mid, 0.1e18, 10e18);
        _vault(balance, allowance);
        delta = _publishRandom(seed, mid, delta);
        if (_most(balance, mid) == 0) return;
        if (before % 3 != 0) _fill(bound(before, 1, _most(balance, mid)));

        want = bound(want, 1, 2 * _most(balance, mid));
        (uint256 fillable, uint256 out) = amm.quoteFillable(A, B, want);
        uint256 capacity = _allowance() < _balance() ? _allowance() : _balance();
        assertLe(fillable, want);
        assertLe(out, capacity);
        // Exact: one unit of A more overdraws, or, the answer being nothing, the most that fits
        // pays nothing.
        if (fillable < want && _quoteOrOver(fillable + 1) <= capacity) {
            assertEq(fillable, 0, "one unit more fits");
            assertEq(_quoteOrOver(_mostFitting(fillable + 1, want, capacity)), 0, "a fill that pays fits");
        }
        if (fillable == 0) return assertEq(out, 0);
        assertEq(amm.quote(A, B, fillable), out);
        if (out != 0) assertEq(_swap(fillable), out);
    }

    function testFuzz_aSplitNeverBeatsTheWhole(
        uint256 seed,
        uint256 balance,
        uint256 mid,
        uint256 delta,
        uint256 x,
        uint256 y,
        uint256 z
    ) public {
        balance = bound(balance, 1, 1e6);
        mid = bound(mid, 0.1e18, 10e18);
        _vault(balance, type(uint256).max);
        _publishRandom(seed, mid, delta);
        uint256 most = _most(balance, mid);
        if (most == 0) return;
        x = bound(x, 1, most);
        y = bound(y, 0, most - x);
        z = bound(z, 0, most - x - y);
        uint256 whole = amm.quote(A, B, x + y + z);
        uint256 parts = _fill(x) + _fill(y) + _fill(z);
        assertLe(parts, whole);
    }

    function testFuzz_aSmallerFillGetsAtLeastItsShareAndNoMore(
        uint256 seed,
        uint256 balance,
        uint256 mid,
        uint256 delta,
        uint256 fill,
        uint256 leg,
        uint256 before
    ) public {
        balance = bound(balance, 1, 1e6);
        mid = bound(mid, 0.1e18, 10e18);
        _vault(balance, type(uint256).max);
        _publishRandom(seed, mid, delta);
        if (_most(balance, mid) == 0) return;
        if (before % 2 == 1) _fill(bound(before, 1, _most(balance, mid)));
        if (_most(_balance(), mid) == 0) return;
        fill = bound(fill, 1, _most(_balance(), mid));
        leg = bound(leg, 1, fill);
        uint256 out = amm.quote(A, B, fill);
        uint256 legOut = amm.quote(A, B, leg);
        assertGe(legOut, out * leg / fill);
        assertLe(legOut, out);
    }

    //------------------------------
    // Helpers
    //------------------------------

    /// The most A worth no more than `balance` of B at mid, where any table pays out less than
    /// the vault holds. Zero when a single unit is worth more.
    function _most(uint256 balance, uint256 mid) internal pure returns (uint256) {
        return balance * ONE / mid;
    }

    /// A random valid table at `mid`, every charge leaving `delta` below a whole unit.
    function _publishRandom(uint256 seed, uint256 mid, uint256 delta) internal returns (uint256) {
        delta = bound(delta, 0, 0.5e18);
        uint256 count = 1 + seed % 8;
        uint256[] memory rows = new uint256[](count);
        uint256 end;
        uint256 charge = (seed >> 8) % 1000;
        uint256 ceiling = (ONE - delta) / 1e12 - 1;
        for (uint256 i = 0; i < count; i++) {
            seed = uint256(keccak256(abi.encode(seed)));
            end += 1 + seed % 130_000;
            charge += (seed >> 32) % 200_000;
            if (charge > ceiling) charge = ceiling;
            rows[i] = _row(i + 1 == count ? 0 : end, charge);
        }
        _publish(mid, delta, rows);
        return delta;
    }

    function _rows2(uint256 end, uint256 first, uint256 rest) internal pure returns (uint256[] memory r) {
        r = new uint256[](2);
        r[0] = _row(end, first);
        r[1] = _row(0, rest);
    }

    function _publish(uint256 mid, uint256 delta, uint256[] memory rows) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithTable(delta, mid, rows);
        vm.prank(updater);
        amm.update(key, header, _now(), ext, "");
    }

    function _vault(uint256 balance, uint256 allowance) internal {
        MockToken(B).mint(vault, balance);
        vm.prank(vault);
        MockToken(B).approve(address(amm), allowance);
    }

    /// Swaps `amountIn` of A when it pays anything the vault lets the instance move, as a taker
    /// would; nothing otherwise.
    function _fill(uint256 amountIn) internal returns (uint256) {
        if (amountIn == 0) return 0;
        uint256 out = amm.quote(A, B, amountIn);
        if (out == 0 || out > _allowance()) return 0;
        return _swap(amountIn);
    }

    /// What `amountIn` of A pays out, or the most a word holds where `quote` refuses it for
    /// overdrawing the vault or its count.
    function _quoteOrOver(uint256 amountIn) internal view returns (uint256) {
        try amm.quote(A, B, amountIn) returns (uint256 out) {
            return out;
        } catch (bytes memory reason) {
            bytes4 selector = bytes4(reason);
            assertTrue(
                selector == InsufficientVaultBalance.selector || selector == FilledOverflow.selector, "quote reverted"
            );
            return type(uint256).max;
        }
    }

    /// The most A up to `hi` that pays out no more than `capacity`, `lo` being known to.
    function _mostFitting(uint256 lo, uint256 hi, uint256 capacity) internal view returns (uint256) {
        while (lo < hi) {
            uint256 m = lo + (hi - lo + 1) / 2;
            if (_quoteOrOver(m) <= capacity) lo = m;
            else hi = m - 1;
        }
        return lo;
    }

    function _balance() internal view returns (uint256) {
        return MockToken(B).balanceOf(vault);
    }

    function _allowance() internal view returns (uint256) {
        return MockToken(B).allowance(vault, address(amm));
    }

    function _swap(uint256 amountIn) internal returns (uint256) {
        MockToken(A).mint(address(amm), amountIn);
        return amm.swap(A, B, amountIn, 0, recipient, block.timestamp);
    }

    function _now() internal view returns (uint64) {
        return uint64(vm.getBlockTimestamp());
    }

    function _deployToken(address where) internal {
        vm.etch(where, address(new MockToken()).code);
        MockToken(where).setDecimals(0);
    }
}
