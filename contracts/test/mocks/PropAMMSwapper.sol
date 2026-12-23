// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {IPropAMM} from "../../src/interfaces/IPropAMM.sol";

/// `Swapper` with the PropAMM named on each call instead of fixed at deployment, so one deployment
/// swaps against any instance and testing a new PropAMM on a live chain takes no new deployment.
/// A pull-style router used only for testing: it takes `amountIn` from the caller, forwards it to
/// `propamm` and swaps. Not part of the production deployment.
///
/// The tokens always come from `msg.sender`, whatever `propamm` is, so an approval given to this
/// contract can only ever be spent by the account that gave it. `propamm` gets the caller's
/// `amountIn` and is believed about what it delivered: name only an instance you trust.
contract PropAMMSwapper {
    using SafeERC20 for IERC20;

    function swap(
        address propamm,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline
    ) external returns (uint256 amountOut) {
        IERC20(tokenIn).safeTransferFrom(msg.sender, propamm, amountIn);

        return IPropAMM(propamm).swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline);
    }
}
