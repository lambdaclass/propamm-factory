// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

/// @title IPropAMMOracle
/// @notice How every PropAMM takes its prices: each instance stores its own quotes, written by
/// its updaters, any of which may quote any pair. Part of the PropAMM, not an optional extension,
/// so it is not advertised through ERC-165.
/// @dev A quote is a 256-bit header and, for the features its `flags` turn on, `ext` words:
///
///     bit 255        208 207   200 199   192 191     128 127          0
///         | blockNumber | version | flags |   delta   |      mid      |
///         |   48 bits   |  8 bits | 8 bits|  64 bits  |    128 bits   |
///
/// `delta` and `mid` are at 1e18. A quote prices only in the block its `blockNumber` names.
/// Every update carries a pair's full state for that block, never a diff: in builder mode an
/// update lands only if someone trades in that block, so the previous one may never have landed.
interface IPropAMMOracle {
    /// @notice Stores one pair's quote for this block.
    /// @param pairKey keccak256(token0 ++ token1) over the sorted pair.
    /// @param header The quote header, stored as given.
    /// @param maxTs The latest `block.timestamp` the quote may land at.
    /// @param ext The words `header`'s `flags` call for, in flag-bit order.
    /// @param meta Off-chain data (e.g. a quote id), ignored on chain.
    function update(uint256 pairKey, uint256 header, uint64 maxTs, uint256[] calldata ext, bytes calldata meta) external;

    /// @notice Stores several pairs' quotes for this block, all or none.
    /// @param pairKeys One key per quote.
    /// @param headers One header per quote, in `pairKeys` order.
    /// @param maxTs The latest `block.timestamp` the batch may land at.
    /// @param ext Every quote's `ext` words, concatenated in `pairKeys` order. Each header's
    /// `flags` say how many words are its own.
    /// @param meta Off-chain data, ignored on chain.
    function updateMany(
        uint256[] calldata pairKeys,
        uint256[] calldata headers,
        uint64 maxTs,
        uint256[] calldata ext,
        bytes calldata meta
    ) external;

    /// @notice The last quote stored for a pair, fresh or not. Never reverts: `(0, [])` for a
    /// pair with none.
    function latestQuote(uint256 pairKey) external view returns (uint256 header, uint256[] memory ext);

    /// @notice Whether `account` may push quotes, for any pair.
    function isUpdater(address account) external view returns (bool);
}
