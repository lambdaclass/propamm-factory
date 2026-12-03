// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {IPropAMM} from "./IPropAMM.sol";

/// @title IPropAMMPullPayment
/// @notice Optional extension of {IPropAMM} for callers that pay by allowance instead of pushing
/// `tokenIn` first.
interface IPropAMMPullPayment is IPropAMM {
    /// @notice Same as {IPropAMM-swap}, but takes `amountIn` of `tokenIn` from `msg.sender`, which
    /// must have approved this propAMM for it.
    /// @return amountOut The amount of `tokenOut` received by `recipient`.
    function swapPull(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline
    ) external returns (uint256 amountOut);
}
