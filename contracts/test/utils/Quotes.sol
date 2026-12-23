// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Test} from "forge-std/Test.sol";
import {PropAMM} from "../../src/PropAMM.sol";

/// Writing quotes into an instance's own oracle, the way the updater does, for tests that price.
/// Block numbers and timestamps go through `vm.getBlockNumber` / `vm.getBlockTimestamp`: under
/// via-IR, `block.number` read in a test can come back from before a `vm.roll` in the same test.
abstract contract Quotes is Test {
    uint256 internal constant UPDATE_VERSION = 1;
    uint256 internal constant FLAG_WIDE_MID = 0x01;
    uint256 internal constant FLAG_SIZE_TABLE = 0x02;
    uint256 internal constant FLAG_RETAIL_DELTA = 0x04;
    uint256 internal constant FLAG_ASYM_TABLE = 0x08;

    /// A quote header from its fields, with no range checks, so tests can build bad ones.
    function _header(uint256 blockNumber, uint256 version, uint256 flags, uint256 delta, uint256 mid)
        internal
        pure
        returns (uint256)
    {
        return (blockNumber << 208) | (version << 200) | (flags << 192) | (delta << 128) | mid;
    }

    /// The header and `ext` the updater sends for `delta` and `mid` in this block: `mid` inline
    /// when it fits 128 bits, else in `ext[0]` under `FLAG_WIDE_MID`.
    function _quote(uint256 delta, uint256 mid) internal view returns (uint256 header, uint256[] memory ext) {
        if (mid > type(uint128).max) {
            header = _header(vm.getBlockNumber(), UPDATE_VERSION, FLAG_WIDE_MID, delta, 0);
            ext = new uint256[](1);
            ext[0] = mid;
        } else {
            header = _header(vm.getBlockNumber(), UPDATE_VERSION, 0, delta, mid);
        }
    }

    /// `_quote` with a retail delta: its word goes after the wide `mid`, when there is one, under
    /// `FLAG_RETAIL_DELTA`.
    function _quoteWithRetail(uint256 delta, uint256 retailDelta, uint256 mid)
        internal
        view
        returns (uint256 header, uint256[] memory ext)
    {
        (header, ext) = _quote(delta, mid);
        return _withRetail(header, ext, retailDelta);
    }

    /// `_quoteWithTable` with a retail delta: its word is the last, after the table's.
    function _quoteWithTableAndRetail(uint256 delta, uint256 retailDelta, uint256 mid, uint256[] memory rows)
        internal
        view
        returns (uint256 header, uint256[] memory ext)
    {
        (header, ext) = _quoteWithTable(delta, mid, rows);
        return _withRetail(header, ext, retailDelta);
    }

    /// A quote with a retail delta added as its last word.
    function _withRetail(uint256 header, uint256[] memory base, uint256 retailDelta)
        internal
        pure
        returns (uint256, uint256[] memory ext)
    {
        ext = new uint256[](base.length + 1);
        for (uint256 i = 0; i < base.length; i++) {
            ext[i] = base[i];
        }
        ext[base.length] = retailDelta;
        return (header | (FLAG_RETAIL_DELTA << 192), ext);
    }

    /// One pair's quote for this block with a retail delta, sent by `updater`.
    function _pushRetailQuote(
        PropAMM amm,
        address updater,
        address tokenX,
        address tokenY,
        uint256 delta,
        uint256 retailDelta,
        uint256 mid
    ) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithRetail(delta, retailDelta, mid);
        vm.prank(updater);
        amm.update(_keyOf(tokenX, tokenY), header, uint64(vm.getBlockTimestamp()), ext, "");
    }

    /// One size-table row: where it ends, in millionths of the vault (0 on the last row), and what
    /// it charges, in millionths (0.01 bp).
    function _row(uint256 end, uint256 charge) internal pure returns (uint256) {
        return (end << 20) | charge;
    }

    /// A size table's words as the updater packs them: the row count in bits 240..247 of the
    /// first, then six 40-bit rows to a word.
    function _tableWords(uint256[] memory rows) internal pure returns (uint256[] memory words) {
        words = new uint256[]((rows.length + 5) / 6);
        words[0] = rows.length << 240;
        for (uint256 i = 0; i < rows.length; i++) {
            words[i / 6] |= rows[i] << (40 * (i % 6));
        }
    }

    /// `_quote` with a size table: `FLAG_SIZE_TABLE` set and the table's words after any wide `mid`.
    function _quoteWithTable(uint256 delta, uint256 mid, uint256[] memory rows)
        internal
        view
        returns (uint256 header, uint256[] memory ext)
    {
        uint256[] memory base;
        (header, base) = _quote(delta, mid);
        header |= FLAG_SIZE_TABLE << 192;
        uint256[] memory table = _tableWords(rows);
        ext = new uint256[](base.length + table.length);
        for (uint256 i = 0; i < base.length; i++) {
            ext[i] = base[i];
        }
        for (uint256 i = 0; i < table.length; i++) {
            ext[base.length + i] = table[i];
        }
    }

    /// `_quoteWithTable` with a table per side: `rows0` for takers selling token0, then, under
    /// `FLAG_ASYM_TABLE`, `rows1`'s words for takers selling token1.
    function _quoteWithTables(uint256 delta, uint256 mid, uint256[] memory rows0, uint256[] memory rows1)
        internal
        view
        returns (uint256 header, uint256[] memory ext)
    {
        (header, ext) = _quoteWithTable(delta, mid, rows0);
        return _withSecondTable(header, ext, rows1);
    }

    /// `_quoteWithTables` with a retail delta: its word goes between the two tables.
    function _quoteWithTablesAndRetail(
        uint256 delta,
        uint256 retailDelta,
        uint256 mid,
        uint256[] memory rows0,
        uint256[] memory rows1
    ) internal view returns (uint256 header, uint256[] memory ext) {
        (header, ext) = _quoteWithTableAndRetail(delta, retailDelta, mid, rows0);
        return _withSecondTable(header, ext, rows1);
    }

    /// A quote with `rows1` added under `FLAG_ASYM_TABLE`, its words the last.
    function _withSecondTable(uint256 header, uint256[] memory base, uint256[] memory rows1)
        internal
        pure
        returns (uint256, uint256[] memory ext)
    {
        uint256[] memory second = _tableWords(rows1);
        ext = new uint256[](base.length + second.length);
        for (uint256 i = 0; i < base.length; i++) {
            ext[i] = base[i];
        }
        for (uint256 i = 0; i < second.length; i++) {
            ext[base.length + i] = second[i];
        }
        return (header | (FLAG_ASYM_TABLE << 192), ext);
    }

    function _keyOf(address tokenX, address tokenY) internal pure returns (uint256) {
        (address token0, address token1) = tokenX < tokenY ? (tokenX, tokenY) : (tokenY, tokenX);
        return uint256(keccak256(abi.encodePacked(token0, token1)));
    }

    /// One pair's quote for this block, sent by `updater`.
    function _pushQuote(PropAMM amm, address updater, address tokenX, address tokenY, uint256 delta, uint256 mid)
        internal
    {
        (uint256 header, uint256[] memory ext) = _quote(delta, mid);
        vm.prank(updater);
        amm.update(_keyOf(tokenX, tokenY), header, uint64(vm.getBlockTimestamp()), ext, "");
    }

    /// The same quote for every pair in `keys`, in one `updateMany` sent by `updater`.
    function _pushQuotes(PropAMM amm, address updater, uint256[] memory keys, uint256 delta, uint256 mid) internal {
        (uint256 header, uint256[] memory one) = _quote(delta, mid);
        uint256[] memory headers = new uint256[](keys.length);
        uint256[] memory ext = new uint256[](one.length * keys.length);
        for (uint256 i = 0; i < keys.length; i++) {
            headers[i] = header;
            if (one.length != 0) ext[i] = one[0];
        }
        vm.prank(updater);
        amm.updateMany(keys, headers, uint64(vm.getBlockTimestamp()), ext, "");
    }

    /// The next block, twelve seconds on: every quote stored so far is stale.
    function _nextBlock() internal {
        vm.roll(vm.getBlockNumber() + 1);
        vm.warp(vm.getBlockTimestamp() + 12);
    }

    function _pair(address tokenX, address tokenY, address vault_) internal pure returns (PropAMM.PairConfig memory) {
        return PropAMM.PairConfig({token0: tokenX, token1: tokenY, vault: vault_});
    }

    /// A list of one updater, for `initialize`.
    function _only(address updater_) internal pure returns (address[] memory updaters) {
        updaters = new address[](1);
        updaters[0] = updater_;
    }
}
