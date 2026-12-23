// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

/// @title IFacilitator
/// @notice The entry point for retail flow: a swap a venue has vouched for comes in here, and
/// the propAMM it is sent to asks this contract who vouched for it.
/// @dev A venue that has confirmed a swap is retail signs an attestation for it. The user sends
/// the swap here with the attestation. The Facilitator checks that the attestation is for this
/// user and this order, keeps what it found for the length of the call, and calls the propAMM's
/// ordinary `IPropAMM.swap`. A propAMM that prices retail flow asks its caller `attestation()`
/// from inside `swap`, and gives the retail price when the signer is one it trusts.
///
/// So the two checks are made where each can be made first-hand. The Facilitator is the
/// contract the user calls, and sees who that is. The propAMM knows which signers it trusts,
/// and which of their attestations it has already filled.
///
/// A propAMM that does not price retail flow is called the same way and fills at its usual
/// price.
interface IFacilitator {
    /// @notice What a venue signs to mark one order as retail. EIP-712 typed data, under the
    /// domain `(name "Facilitator", version "1", chainId, verifyingContract)` of the Facilitator
    /// the order goes through, so it is good through that Facilitator and on that chain only.
    /// @param account The account the attestation is for: the caller of the Facilitator, or the
    /// recipient of the swap's output. It ties the attestation to someone, so a copy lifted from
    /// the mempool gets nobody else the retail price: sent by another caller it does not hold,
    /// and with the account named as recipient it pays the account the output of a swap the
    /// copier funded, though that spends the attestation. Never a contract anyone can call:
    /// every swap made through one would pass as that account.
    /// @param tokenIn The token the order sells.
    /// @param tokenOut The token the order buys.
    /// @param maxAmountIn The most `tokenIn` the order may sell. A maximum, not the amount.
    /// @param expiry Unix timestamp after which the attestation is no longer valid.
    /// @param nonce Picked by the signer. A propAMM fills one swap per signer and nonce: the
    /// swap that uses an attestation spends its nonce there, whatever part of `maxAmountIn` it
    /// filled. Nonces need not be used in order.
    /// @param label Anything the signer wants recorded with the fill, such as which of its
    /// products the order came from. Nothing on-chain acts on it; a propAMM logs it.
    struct RetailAttestation {
        address account;
        address tokenIn;
        address tokenOut;
        uint256 maxAmountIn;
        uint256 expiry;
        uint256 nonce;
        bytes32 label;
    }

    /// @notice The attestation that holds for the call in progress: what a propAMM asks its
    /// caller from inside `swap` or a quote.
    /// @dev Reverts when there is none: outside a call to this contract, or inside one whose
    /// attestation did not hold. `signer` is whoever's signature it is, and nothing here says
    /// that signer is to be believed. That is for the propAMM to decide, against its own list.
    /// @return account The account the attestation names.
    /// @return signer The address that signed it.
    /// @return nonce The attestation's nonce.
    /// @return label The attestation's label.
    function attestation() external view returns (address account, address signer, uint256 nonce, bytes32 label);

    /// @notice Sells `amountIn` of `tokenIn` on `propAMM`, as `IPropAMM.swap` does, with
    /// `attestation_` standing behind the swap while it runs.
    /// @dev Takes `amountIn` from the caller, who has approved this contract for it, and pays
    /// it to `propAMM` before calling its `swap`. The output goes from the propAMM straight to
    /// `recipient`, and `minAmountOut` and `deadline` are the propAMM's to enforce.
    ///
    /// An attestation that does not hold is not an error. It holds when it has not expired, is
    /// for this pair and direction, covers `amountIn`, names the caller or `recipient`, and
    /// carries a well-formed signature. Otherwise the swap goes through with nothing standing
    /// behind it and fills at the propAMM's usual price, which `minAmountOut` is there for.
    /// @param propAMM The propAMM to swap on.
    /// @param attestation_ What the venue signed.
    /// @param signature The signer's 65-byte ECDSA signature over `attestation_`.
    /// @return amountOut What `recipient` received.
    function swap(
        address propAMM,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external returns (uint256 amountOut);

    /// @notice `IPropAMM.quote` on `propAMM`, as `swap` would be priced: with `attestation_`
    /// standing behind it. Moves nothing and spends nothing.
    /// @dev Meant to be simulated (`eth_call`) from the account that will send the swap, since
    /// whether the attestation holds depends on the caller. `recipient` is the one the swap
    /// will name.
    function quote(
        address propAMM,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external returns (uint256 amountOut);

    /// @notice `IPropAMMFillable.quoteFillable` on `propAMM`, as `swap` would be priced.
    /// @dev Like `quote`. For a propAMM that does not implement `IPropAMMFillable` it reverts.
    function quoteFillable(
        address propAMM,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external returns (uint256 fillableAmountIn, uint256 amountOut);
}
