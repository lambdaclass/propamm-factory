// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import "@openzeppelin/contracts/utils/ReentrancyGuardTransient.sol";
import "@openzeppelin/contracts/utils/cryptography/ECDSA.sol";
import "@openzeppelin/contracts/utils/cryptography/MessageHashUtils.sol";
import {IFacilitator} from "./interfaces/IFacilitator.sol";
import {IPropAMM} from "./interfaces/IPropAMM.sol";
import {IPropAMMFillable} from "./interfaces/IPropAMMFillable.sol";

/// `attestation()` asked when no attestation holds for the call in progress.
error NoAttestation();

/// @notice The entry point for retail flow (see `IFacilitator`).
/// @dev It has no owner, no storage and nothing to configure, and it never holds a token: the
/// input goes from the caller to the propAMM and the output from the propAMM to the recipient.
/// What it knows about a call it keeps in transient storage, which the transaction's end
/// clears, and it clears it itself when the call returns.
///
/// It does not decide who is retail. It reports whose signature an order carries, and each
/// propAMM decides whether that signer's word counts. So one Facilitator serves any number of
/// propAMMs and venues, none of which has to be registered here.
///
/// What a propAMM trusts it for: that the account it reports is the one the attestation was
/// checked against, and that the signer it reports did sign. A propAMM lists the Facilitators
/// it believes for that reason, and asks nobody else.
contract Facilitator is IFacilitator, ReentrancyGuardTransient {
    using SafeERC20 for IERC20;

    bytes32 constant EIP712_DOMAIN_TYPEHASH =
        keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    bytes32 constant RETAIL_ATTESTATION_TYPEHASH = keccak256(
        "RetailAttestation(address account,address tokenIn,address tokenOut,uint256 maxAmountIn,uint256 expiry,uint256 nonce,bytes32 label)"
    );

    /// @dev The attestation that holds for the call in progress, when `_attested`.
    bool transient _attested;
    address transient _account;
    address transient _signer;
    uint256 transient _nonce;
    bytes32 transient _label;

    /// @inheritdoc IFacilitator
    function attestation()
        external
        view
        override
        returns (address account, address signer, uint256 nonce, bytes32 label)
    {
        require(_attested, NoAttestation());
        return (_account, _signer, _nonce, _label);
    }

    /// @inheritdoc IFacilitator
    /// @dev The input is paid before the attestation is put up, so it stands for the propAMM's
    /// `swap` and nothing else: a token that calls out while it moves finds none.
    ///
    /// Not reentrant, and it shares its guard with the two quotes: an attestation stands for
    /// one call to one propAMM.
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
    ) external override nonReentrant returns (uint256 amountOut) {
        IERC20(tokenIn).safeTransferFrom(msg.sender, propAMM, amountIn);
        _present(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);
        amountOut = IPropAMM(propAMM).swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline);
        _attested = false;
    }

    /// @inheritdoc IFacilitator
    function quote(
        address propAMM,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 amountOut) {
        _present(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);
        amountOut = IPropAMM(propAMM).quote(tokenIn, tokenOut, amountIn);
        _attested = false;
    }

    /// @inheritdoc IFacilitator
    function quoteFillable(
        address propAMM,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 fillableAmountIn, uint256 amountOut) {
        _present(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);
        (fillableAmountIn, amountOut) = IPropAMMFillable(propAMM).quoteFillable(tokenIn, tokenOut, amountIn);
        _attested = false;
    }

    /// @notice The EIP-712 domain separator attestations for this Facilitator are signed under.
    /// @dev Computed on each call from the chain id and this contract's address, so it follows
    /// a fork.
    function domainSeparator() public view returns (bytes32) {
        return keccak256(
            abi.encode(EIP712_DOMAIN_TYPEHASH, keccak256("Facilitator"), keccak256("1"), block.chainid, address(this))
        );
    }

    /// @notice Puts `a` up for the call in progress, if it holds for this caller and order.
    /// @dev What it takes to hold:
    ///
    /// - It has not expired, is for this pair and direction, and covers `amountIn`.
    /// - Its `account` is the caller or the recipient. The caller is known first-hand here,
    ///   which is why this check is made here and not by the propAMM, whose caller is this
    ///   contract. Whoever lifts an attestation out of the mempool is not the account, and
    ///   can only name the account as recipient, which pays the account the output of a swap
    ///   the copier funded.
    /// - Its signature is well formed. Whose it is does not matter here: the signer is
    ///   reported as found, and a propAMM that does not trust it prices as if there were none.
    ///   A signature over anything but `a` recovers to some other address, so an attestation
    ///   changed after signing is reported under a signer nobody trusts.
    ///
    /// One that does not hold is left out and the call goes on without it.
    function _present(
        RetailAttestation calldata a,
        bytes calldata signature,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient
    ) internal {
        if (a.expiry < block.timestamp) return;
        if (a.tokenIn != tokenIn || a.tokenOut != tokenOut) return;
        if (amountIn > a.maxAmountIn) return;
        if (a.account != msg.sender && a.account != recipient) return;

        bytes32 structHash = keccak256(abi.encode(RETAIL_ATTESTATION_TYPEHASH, a));
        (address signer, ECDSA.RecoverError err,) =
            ECDSA.tryRecoverCalldata(MessageHashUtils.toTypedDataHash(domainSeparator(), structHash), signature);
        if (err != ECDSA.RecoverError.NoError) return;

        _attested = true;
        _account = a.account;
        _signer = signer;
        _nonce = a.nonce;
        _label = a.label;
    }
}
