// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/access/Ownable2Step.sol";
import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import "@openzeppelin/contracts/utils/ReentrancyGuardTransient.sol";
import "@openzeppelin/contracts/utils/cryptography/ECDSA.sol";
import "@openzeppelin/contracts/utils/cryptography/MessageHashUtils.sol";
import "@openzeppelin/contracts/utils/introspection/IERC165.sol";
import {IFacilitator} from "./interfaces/IFacilitator.sol";
import {IPropAMM} from "./interfaces/IPropAMM.sol";
import {IPropAMMFillable} from "./interfaces/IPropAMMFillable.sol";
import {IPropAMMRouter} from "./interfaces/IPropAMMRouter.sol";

/// `attestation()` asked when no attestation holds for the call in progress.
error NoAttestation();
/// `addTrustedSigner` for the zero address, which no signature recovers to.
error InvalidTrustedSigner();
/// `addTrustedSigner` for a signer already on the list.
error TrustedSignerAlreadyAdded(address signer);
/// `removeTrustedSigner` for an address that is not on the list.
error NotTrustedSigner(address signer);

/// @notice The entry point for retail flow (see `IFacilitator`).
/// @dev It holds a token only inside `swapV1` and `swapViaVenueV1`, between taking the input
/// and the router pulling it; the output never passes through it. What it knows about a call
/// it keeps in transient storage, which the transaction's end clears, and it clears it itself
/// when the call returns.
///
/// It does not decide who is retail. It reports whose signature an order carries and whether
/// that signer is on its owner's list, and each propAMM decides whether to go by that list or
/// by its own. So one Facilitator serves any number of propAMMs and venues.
///
/// What a propAMM trusts it for: that the account it reports is the one the attestation was
/// checked against, that the signer it reports did sign, and, if the propAMM has no signers of
/// its own, which signers to believe. A propAMM sets the Facilitator it believes for that
/// reason, and asks nobody else.
contract Facilitator is IFacilitator, IERC165, Ownable2Step, ReentrancyGuardTransient {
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
    address transient _tokenIn;
    address transient _tokenOut;
    uint256 transient _maxAmountIn;

    /// @inheritdoc IFacilitator
    mapping(address signer => bool) public override trustedSigners;

    event TrustedSignerAdded(address indexed signer);
    event TrustedSignerRemoved(address indexed signer);

    constructor(address initialOwner) Ownable(initialOwner) {}

    /// @inheritdoc IFacilitator
    function attestation()
        external
        view
        override
        returns (
            address account,
            address signer,
            uint256 nonce,
            bytes32 label,
            bool trusted,
            address tokenIn,
            address tokenOut,
            uint256 maxAmountIn
        )
    {
        require(_attested, NoAttestation());
        return (_account, _signer, _nonce, _label, trustedSigners[_signer], _tokenIn, _tokenOut, _maxAmountIn);
    }

    /// @notice Adds a signer to the list propAMMs with no signers of their own go by.
    /// @dev Reverts for one already on it, so every event records a real change.
    function addTrustedSigner(address signer) external onlyOwner {
        require(signer != address(0), InvalidTrustedSigner());
        require(!trustedSigners[signer], TrustedSignerAlreadyAdded(signer));
        trustedSigners[signer] = true;
        emit TrustedSignerAdded(signer);
    }

    /// @notice Removes a signer from the list: its attestations stop counting on every propAMM
    /// that goes by it, at once.
    function removeTrustedSigner(address signer) external onlyOwner {
        require(trustedSigners[signer], NotTrustedSigner(signer));
        trustedSigners[signer] = false;
        emit TrustedSignerRemoved(signer);
    }

    /// @inheritdoc IFacilitator
    /// @dev The input is paid before the attestation is put up, so it stands for the propAMM's
    /// `swap` and nothing else: a token that calls out while it moves finds none.
    ///
    /// Not reentrant, and it shares its guard with the quotes: an attestation stands for one
    /// call.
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

    /// @inheritdoc IFacilitator
    /// @dev The input is taken from the caller before the attestation is put up; the router
    /// pulls it from here while it is up. Once it returns, its approval is cleared and any
    /// input it did not use goes back to the caller.
    function swapV1(
        address router,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 amountOut, address executedVenue) {
        IERC20(tokenIn).safeTransferFrom(msg.sender, address(this), amountIn);
        IERC20(tokenIn).forceApprove(router, amountIn);
        _presentToRouter(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);
        (amountOut, executedVenue) =
            IPropAMMRouter(router).swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);
        _attested = false;
        _refundUnused(tokenIn, router);
    }

    /// @inheritdoc IFacilitator
    function quoteV1(
        address router,
        address tokenIn,
        address tokenOut,
        uint256 amount,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 bestQuote, address venue) {
        _presentToRouter(attestation_, signature, tokenIn, tokenOut, amount, recipient);
        (bestQuote, venue) = IPropAMMRouter(router).quoteV1(tokenIn, tokenOut, amount);
        _attested = false;
    }

    /// @inheritdoc IFacilitator
    /// @dev Like `swapV1`.
    function swapViaVenueV1(
        address router,
        address venue,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 amountOut, address executedVenue) {
        IERC20(tokenIn).safeTransferFrom(msg.sender, address(this), amountIn);
        IERC20(tokenIn).forceApprove(router, amountIn);
        _presentToRouter(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);
        (amountOut, executedVenue) = IPropAMMRouter(router)
            .swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);
        _attested = false;
        _refundUnused(tokenIn, router);
    }

    /// @inheritdoc IFacilitator
    function quoteVenueV1(
        address router,
        address venue,
        address tokenIn,
        address tokenOut,
        uint256 amount,
        address recipient,
        RetailAttestation calldata attestation_,
        bytes calldata signature
    ) external override nonReentrant returns (uint256 amountOut, address quotedVenue) {
        _presentToRouter(attestation_, signature, tokenIn, tokenOut, amount, recipient);
        (amountOut, quotedVenue) = IPropAMMRouter(router).quoteVenueV1(venue, tokenIn, tokenOut, amount);
        _attested = false;
    }

    /// @notice ERC-165: `IFacilitator`, which `PropAMM.setFacilitator` asks for.
    function supportsInterface(bytes4 interfaceId) external pure override returns (bool) {
        return interfaceId == type(IFacilitator).interfaceId || interfaceId == type(IERC165).interfaceId;
    }

    /// @notice The EIP-712 domain separator attestations for this Facilitator are signed under.
    /// @dev Computed on each call from the chain id and this contract's address, so it follows
    /// a fork.
    function domainSeparator() public view returns (bytes32) {
        return keccak256(
            abi.encode(EIP712_DOMAIN_TYPEHASH, keccak256("Facilitator"), keccak256("1"), block.chainid, address(this))
        );
    }

    /// @notice Clears the router's approval and returns to the caller any input it did not use.
    /// @dev Nothing is kept here between calls, and no two run at once, so what is left is the
    /// caller's. Tokens sent here by mistake go to the next caller that sells them.
    function _refundUnused(address tokenIn, address router) internal {
        IERC20(tokenIn).forceApprove(router, 0);
        uint256 left = IERC20(tokenIn).balanceOf(address(this));
        if (left != 0) IERC20(tokenIn).safeTransfer(msg.sender, left);
    }

    /// @notice `_present` for a call that goes through the router: `a` has to name the recipient.
    /// @dev A propAMM fills at the retail price for the router only when the output goes to the
    /// account. A quote gives it no recipient to check, so without this it would promise a price
    /// the swap does not get.
    function _presentToRouter(
        RetailAttestation calldata a,
        bytes calldata signature,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient
    ) internal {
        if (a.account != recipient) return;
        _present(a, signature, tokenIn, tokenOut, amountIn, recipient);
    }

    /// @notice Puts `a` up for the call in progress, if it holds for this caller and order.
    /// @dev What it takes to hold:
    ///
    /// - It has not expired, is for this pair and direction, and covers `amountIn`.
    /// - Its `account` is the caller or the recipient. The caller is known first-hand only
    ///   here: the propAMM sees this contract or the router as its caller. Whoever lifts an
    ///   attestation out of the mempool is not the account, and can only name the account as
    ///   recipient, which pays the account the output of a swap the copier funded.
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
        _tokenIn = a.tokenIn;
        _tokenOut = a.tokenOut;
        _maxAmountIn = a.maxAmountIn;
    }
}
