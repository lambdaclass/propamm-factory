// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/utils/math/Math.sol";

/// Row `row` of a size table out of order: its end not past the previous row's (the last row's
/// not zero), or its charge below the previous row's.
error InvalidSizeTable(uint256 row);
/// Word `word` of a size table with a bit set outside its rows and its row count, or a first
/// word counting no rows.
error MalformedSizeTable(uint256 word);

/// @title SizeTable
/// @notice The steps of a quote's size curve, carried in its `ext` under `FLAG_SIZE_TABLE`: rows
/// of (end, charge). The part of a block's fills in one direction that lies between the previous
/// row's end and this row's pays this row's charge on top of `delta`, so a fill pays the average
/// charge over the rows it spans.
/// @dev Ends are shares of the vault: what the block's fills in one direction are worth at mid,
/// over the vault's tokenOut balance when the first of them arrived. A row is 40 bits,
/// `end (20) | charge (20)`, both in millionths:
///     charge  of the fill (0.01 bp), up to 1,048,575. A row may charge the whole fill, which
///             caps the block's fills at its start.
///     end     of the vault, up to 1,048,575. 0 on the last row, which runs on without end.
/// The table is `ceil(n / 6)` words: row i sits in word i / 6 at bit 40 * (i % 6), and the
/// first word holds n, 1 to 255, in bits 240..247. Every other bit is zero. `PropAMM` checks all
/// of it before storing a table (`check`), so the readers below take it as well-formed.
library SizeTable {
    uint256 internal constant SCALE = 1e18;
    /// Charges and ends are published in millionths.
    uint256 internal constant UNIT = 1e12;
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
    /// @return firstCharge The first row's charge, at SCALE: what the smallest fill pays on top
    /// of `delta`.
    function check(uint256[] calldata w, uint256 n) internal pure returns (uint256 firstCharge) {
        uint256 prevEnd;
        uint256 prevCharge;
        for (uint256 k = 0; k < w.length; k++) {
            uint256 here = k + 1 < w.length ? ROWS_PER_WORD : n - ROWS_PER_WORD * k;
            uint256 word = k == 0 ? w[0] ^ (n << COUNT_SHIFT) : w[k];
            require(word >> (ROW_BITS * here) == 0, MalformedSizeTable(k));
            for (uint256 j = 0; j < here; j++) {
                uint256 i = ROWS_PER_WORD * k + j;
                uint256 r = word >> (ROW_BITS * j);
                uint256 charge = r & FIELD_MASK;
                uint256 end = (r >> FIELD_BITS) & FIELD_MASK;
                require(charge >= prevCharge && (i + 1 == n ? end == 0 : end > prevEnd), InvalidSizeTable(i));
                prevEnd = end;
                prevCharge = charge;
            }
        }
        return (w[0] & FIELD_MASK) * UNIT;
    }

    /// @notice The average charge, at SCALE and rounded up, over the shares [from, to) of the
    /// vault; when `to <= from`, the charge of the row `from` falls in.
    function average(uint256[] memory w, uint256 from, uint256 to) internal pure returns (uint256) {
        uint256 n = w[0] >> COUNT_SHIFT;
        uint256 total;
        uint256 start;
        for (uint256 i = 0; i < n; i++) {
            (uint256 end, uint256 charge) = _row(w, i);
            bool open = i + 1 == n;
            if (open || end > from) {
                if (to <= from) return charge * UNIT;
                uint256 lo = from > start ? from : start;
                uint256 hi = open || to < end ? to : end;
                total += charge * (hi - lo);
                if (open || end >= to) break;
            }
            start = end;
        }
        return Math.mulDiv(total, UNIT, to - from, Math.Rounding.Ceil);
    }

    /// @notice The most a fill may be worth at mid, after `filled` of the block's fills, for its
    /// output to stay within `capacity`. `ref` is the balance the shares are of. Along the way the
    /// output only rises, so every smaller fill fits too. Stops at the start of a row whose charge
    /// on top of `delta` takes the whole fill: past it a larger fill would pay out less.
    function fillable(uint256[] memory w, uint256 delta, uint256 filled, uint256 ref, uint256 capacity)
        internal
        pure
        returns (uint256 worth)
    {
        uint256 n = w[0] >> COUNT_SHIFT;
        uint256 pos = filled;
        for (uint256 i = 0; i < n; i++) {
            (uint256 end, uint256 charge) = _row(w, i);
            // Where the row ends, as worth at mid. Rounded down: a fill is charged the next row's
            // rate no later than `average` starts charging it.
            uint256 endAt = i + 1 == n ? type(uint256).max : Math.mulDiv(end, ref, SCALE);
            if (endAt > pos) {
                uint256 spread = delta + charge * UNIT;
                if (spread >= SCALE) return worth;
                uint256 rate = SCALE - spread;
                uint256 reach = Math.mulDiv(capacity, SCALE, rate);
                uint256 room = endAt - pos;
                if (reach <= room) return worth + reach;
                worth += room;
                capacity -= Math.mulDiv(room, rate, SCALE, Math.Rounding.Ceil);
                pos = endAt;
            }
        }
    }

    /// A row's end as a share at SCALE, and its charge in millionths.
    function _row(uint256[] memory w, uint256 i) private pure returns (uint256 end, uint256 charge) {
        uint256 r = w[i / ROWS_PER_WORD] >> (ROW_BITS * (i % ROWS_PER_WORD));
        charge = r & FIELD_MASK;
        end = ((r >> FIELD_BITS) & FIELD_MASK) * UNIT;
    }
}
