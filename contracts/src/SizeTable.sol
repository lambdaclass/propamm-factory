// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

/// Row `row` of a size table out of order: its end not past the previous row's (the last row's
/// not zero), or its charge below the previous row's.
error InvalidSizeTable(uint256 row);
/// Word `word` of a size table with a bit set outside its rows and its row count, or a first
/// word counting no rows.
error MalformedSizeTable(uint256 word);

/// @title SizeTable
/// @notice The steps of a quote's size curve, carried in its `ext` under `FLAG_SIZE_TABLE`: rows
/// of (end, charge). The part of a block's fills paying out one token from one vault that lies
/// between the previous row's end and this row's pays this row's charge on top of `delta`, so a
/// fill pays the charges of the rows it spans, each on its part.
/// @dev Ends are shares of the vault: what the block's fills paying out tokenOut are worth at mid,
/// over the vault's tokenOut balance when the first of them arrived (`ref`). A row is 40 bits,
/// `end (20) | charge (20)`, both in millionths:
///     charge  of the fill (0.01 bp), up to 1,048,575. Every row leaves the fill something: with
///             `delta`, the last row's charge is below a whole unit.
///     end     of the vault, up to 1,048,575. 0 on the last row, which runs on without end.
/// The table is `ceil(n / 6)` words: row i sits in word i / 6 at bit 40 * (i % 6), and the
/// first word holds n, 1 to 255, in bits 240..247. Every other bit is zero. `PropAMM` checks all
/// of it before storing a table (`check`), so the readers below take it as well-formed.
///
/// Pricing and `fillable` work on one grid: whole units of tokenOut worth, a row ending at
/// `end * ref / 1e6` rounded down (`_boundary`), and a fill counted from where the block's
/// fills stopped over its worth rounded up to a whole unit.
library SizeTable {
    uint256 internal constant SCALE = 1e18;
    /// Charges and ends are published in millionths.
    uint256 internal constant UNIT = 1e12;
    uint256 private constant MILLION = 1e6;
    uint256 private constant ROWS_PER_WORD = 6;
    uint256 private constant ROW_BITS = 40;
    uint256 private constant FIELD_BITS = 20;
    uint256 private constant FIELD_MASK = (1 << 20) - 1;
    uint256 private constant COUNT_SHIFT = 240;
    uint256 private constant MAX_ROWS = 255;

    /// @notice The row count a table's first word holds, and the words the table takes.
    function size(uint256 first) internal pure returns (uint256 n, uint256 words) {
        n = first >> COUNT_SHIFT;
        require(n != 0 && n <= MAX_ROWS, MalformedSizeTable(0));
        words = (n + ROWS_PER_WORD - 1) / ROWS_PER_WORD;
    }

    /// @notice Checks a table of `n` rows, its words exactly as `size` counts them: no bit set
    /// outside the rows and the count, ends rising, the last row's zero, charges never falling.
    /// @return topCharge The last row's charge, at SCALE: the most any part of a fill pays on top
    /// of `delta`.
    function check(uint256[] calldata w, uint256 n) internal pure returns (uint256 topCharge) {
        uint256 prevEnd;
        uint256 prevCharge;
        for (uint256 k = 0; k < w.length; k++) {
            uint256 here = k + 1 < w.length ? ROWS_PER_WORD : n - ROWS_PER_WORD * k;
            uint256 word = k == 0 ? w[0] ^ (n << COUNT_SHIFT) : w[k];
            require(word >> (ROW_BITS * here) == 0, MalformedSizeTable(k));
            for (uint256 j = 0; j < here; j++) {
                uint256 i = ROWS_PER_WORD * k + j;
                uint256 r = word >> (ROW_BITS * j);
                uint256 c = r & FIELD_MASK;
                uint256 end = (r >> FIELD_BITS) & FIELD_MASK;
                require(c >= prevCharge && (i + 1 == n ? end == 0 : end > prevEnd), InvalidSizeTable(i));
                prevEnd = end;
                prevCharge = c;
            }
        }
        return prevCharge * UNIT;
    }

    /// @notice The charges on a fill counted as `counted` units from `filled`: `marginal`, at
    /// SCALE, is the charge of the row its last unit falls in (for `counted == 0`, the row
    /// `filled` falls in), and `refund`, at SCALE per unit of worth, what the rows before that
    /// one charge less than it on their part of the fill.
    /// @dev A fill worth w pays out (w * (SCALE - delta - marginal) + refund) / SCALE: every row
    /// but the last charged on its whole units, the last on the rest of w, exactly.
    function charge(uint256[] memory w, uint256 ref, uint256 filled, uint256 counted)
        internal
        pure
        returns (uint256 marginal, uint256 refund)
    {
        uint256 n = w[0] >> COUNT_SHIFT;
        uint256 edge = filled + (counted == 0 ? 1 : counted);
        uint256 start;
        uint256 units;
        uint256 sum;
        for (uint256 i = 0;; i++) {
            (uint256 end, uint256 c) = _row(w, i);
            uint256 endAt = i + 1 == n ? type(uint256).max : _boundary(end, ref);
            if (endAt >= edge) return (c * UNIT, (c * units - sum) * UNIT);
            if (endAt > filled) {
                uint256 part = endAt - (start > filled ? start : filled);
                units += part;
                sum += c * part;
            }
            start = endAt;
        }
    }

    /// @notice Which fills, after `filled` of the block's fills, pay out no more than
    /// `capacity`: exactly those whose worth at mid `x` has `floor(x * per) <= cap`, every
    /// smaller fill with them. `ref` is the balance the shares are of.
    /// @dev A fill pays out its exact payout at SCALE, rounded down, so it fits while that payout
    /// stays below `(capacity + 1) * SCALE`. Past its whole units a fill's worth pays the row it
    /// ends in on its fraction: with `worth` the units before that row and `budget` what the rows
    /// before it leave, one short of the bound, the fill fits while `(x - worth) * rate` is below
    /// `budget + 1`, which is `floor(x * rate) <= worth * rate + budget`.
    function fillable(uint256[] memory w, uint256 delta, uint256 filled, uint256 ref, uint256 capacity)
        internal
        pure
        returns (uint256 cap, uint256 per)
    {
        uint256 n = w[0] >> COUNT_SHIFT;
        // What the fill may pay out, at SCALE, so no row rounds what it spends: anything short
        // of `capacity + 1`, which the payout's rounding down takes to `capacity`.
        uint256 budget = (capacity + 1) * SCALE - 1;
        uint256 pos = filled;
        uint256 worth;
        for (uint256 i = 0;; i++) {
            (uint256 end, uint256 c) = _row(w, i);
            uint256 endAt = i + 1 == n ? type(uint256).max : _boundary(end, ref);
            if (endAt > pos) {
                uint256 rate = SCALE - delta - c * UNIT;
                // Not `<=`: what a row's last unit leaves may still buy units in the rows after
                // it, which charge more and so spend less of the budget each.
                if (budget / rate < endAt - pos) return (worth * rate + budget, rate);
                worth += endAt - pos;
                budget -= (endAt - pos) * rate;
                pos = endAt;
            }
        }
    }

    /// Where a row ending at `end` millionths of `ref` ends, in whole units of worth.
    function _boundary(uint256 end, uint256 ref) private pure returns (uint256) {
        return end * ref / MILLION;
    }

    /// A row's end and charge, both in millionths.
    function _row(uint256[] memory w, uint256 i) private pure returns (uint256 end, uint256 c) {
        uint256 r = w[i / ROWS_PER_WORD] >> (ROW_BITS * (i % ROWS_PER_WORD));
        c = r & FIELD_MASK;
        end = (r >> FIELD_BITS) & FIELD_MASK;
    }
}
