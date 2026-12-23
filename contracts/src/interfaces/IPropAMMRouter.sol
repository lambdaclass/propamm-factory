// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

/// @title IPropAMMRouter
/// @notice The part of the PropAMM router the Facilitator calls.
interface IPropAMMRouter {
    /// @notice Sells `amountIn` of `tokenIn` on the best venue, pulling it from the caller and
    /// sending the output to `recipient`.
    function swapV1(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline
    ) external payable returns (uint256 amountOut, address executedVenue);

    /// @notice The best output for `amount` of `tokenIn` across the router's venues, and the
    /// venue that gives it.
    function quoteV1(address tokenIn, address tokenOut, uint256 amount)
        external
        returns (uint256 bestQuote, address venue);

    /// @notice `swapV1` on `venue` instead of the best one. `venue` must be one of the router's.
    function swapViaVenueV1(
        address venue,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline
    ) external payable returns (uint256 amountOut, address executedVenue);

    /// @notice The output `venue` gives for `amount` of `tokenIn`. `venue` must be one of the
    /// router's.
    function quoteVenueV1(address venue, address tokenIn, address tokenOut, uint256 amount)
        external
        returns (uint256 amountOut, address quotedVenue);
}
