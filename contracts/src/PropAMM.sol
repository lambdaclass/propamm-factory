// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/extensions/IERC20Metadata.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import "@openzeppelin/contracts/utils/introspection/ERC165Checker.sol";
import "@openzeppelin/contracts/utils/math/Math.sol";
import "@openzeppelin/contracts/utils/ReentrancyGuardTransient.sol";
import "@openzeppelin/contracts-upgradeable/access/Ownable2StepUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/proxy/utils/UUPSUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/utils/PausableUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/utils/introspection/ERC165Upgradeable.sol";
import {IPrioUpdateRegistry} from "./interfaces/IPrioUpdateRegistry.sol";
import {IPropAMM} from "./interfaces/IPropAMM.sol";
import {IPropAMMFillable} from "./interfaces/IPropAMMFillable.sol";
import {IPropAMMPullPayment} from "./interfaces/IPropAMMPullPayment.sol";
import {IFacilitator} from "./interfaces/IFacilitator.sol";

error Expired();
error InsufficientOutput(uint256 expectedOutput, uint256 receivedAmount);
error UnsupportedPair(address tokenIn, address tokenOut);
error PairAlreadyExists(address tokenA, address tokenB);
error InsufficientOracleData(uint256 pairKey, uint256 slots);
error InvalidMid(uint256 pairKey);
error EmptyVault(address token);
error SpreadTooWide(uint256 spread);
error InsufficientVaultBalance(address token, uint256 needed, uint256 available);
/// A zero vault passed to `addPair` or `setPairVault`: a pair always names the account it fills
/// from, because that account is also what registers it (see `pairVaults`).
error NoVault(address token0, address token1);
/// The same token passed as both sides of a pair to `addPair` or `initialize`: `getPairs` lists
/// every pair with `token0 < token1`, which a pair of one token cannot satisfy.
error IdenticalTokens(address token);
/// An oracle address with no code, given to `initialize` or `setOracle`.
error InvalidOracle(address oracle);
/// A pair token with no code, given to `addPair` or `initialize`.
error NotAToken(address token);
/// A pair token whose `decimals()` is above `MAX_TOKEN_DECIMALS`.
error UnsupportedDecimals(address token, uint8 decimals);
/// `addUpdater` (or `initialize`) for a key `oracle` already authorizes for this instance: the
/// registry would ignore it, and the event would record a change that did not happen.
error UpdaterAlreadyAuthorized(address oracle, address updater);
/// `removeUpdater` (or `removeUpdaterFrom`) for a key `oracle` does not authorize for this
/// instance: the registry would ignore it, and the event would record a revocation that did not
/// happen.
error UpdaterNotAuthorized(address oracle, address updater);
/// `setPairVault` naming the vault the pair already fills from: nothing would change, and the
/// event would report a move that did not happen.
error VaultUnchanged(address token0, address token1, address vault);
/// The registry answered with an update that is not stamped with this block's timestamp. The
/// production registry never does, since it is asked for exactly that timestamp; one that serves
/// an older update anyway is refused here.
error StaleOracleData(uint256 pairKey, uint32 updatedAt);
/// A swap of nothing: it would move no token and still log a `Swapped`.
error ZeroAmountIn();
/// A swap whose input is worth less than one wei of `tokenOut`: the taker would pay for nothing.
error ZeroAmountOut();
/// A swap to the zero address, which some tokens (USDT) accept and burn the output on, or to the
/// pair's own vault, where the output leg is a transfer from the vault to itself and delivers
/// nothing.
error InvalidRecipient(address recipient);
/// `setOracle` naming the registry the instance already reads: nothing would change, and the
/// event would report a move that did not happen.
error OracleUnchanged(address oracle);
/// `pause` called by an account that is neither the owner nor a pauser.
error UnauthorizedPauser(address account);
/// `addPauser` for an account that is already a pauser.
error PauserAlreadyAuthorized(address pauser);
/// `removePauser` for an account that is not a pauser.
error PauserNotAuthorized(address pauser);
/// `addRetailSigner` for the zero address, which no signature recovers to.
error InvalidRetailSigner();
/// `addRetailSigner` for a signer the instance already has: the event would record a change that
/// did not happen.
error RetailSignerAlreadyAdded(address signer);
/// `removeRetailSigner` for an address that is not a retail signer.
error NotRetailSigner(address signer);
/// `setFacilitator` for a nonzero address that does not report `IFacilitator` through ERC-165.
error InvalidFacilitator(address facilitator);
/// `setFacilitator` for the Facilitator the instance already has.
error FacilitatorUnchanged(address facilitator);
/// An update whose retail delta is above its `delta`: retail flow never pays more than the rest.
error RetailDeltaAboveDelta(uint256 retailDelta, uint256 delta);

/// @notice Push payment (see `IPropAMM`) is atomic only inside the caller's transaction: tokens
/// left on an instance between transactions can be swapped by anyone, and `withdrawERC20`
/// recovers them only if the owner gets there first.
/// @dev `ERC165Upgradeable` holds no state, so adding it moved no storage slot. Neither did
/// `ReentrancyGuardTransient`, whose flag lives in transient storage.
contract PropAMM is
    IPropAMM,
    IPropAMMFillable,
    IPropAMMPullPayment,
    ERC165Upgradeable,
    PausableUpgradeable,
    Ownable2StepUpgradeable,
    UUPSUpgradeable,
    ReentrancyGuardTransient
{
    using SafeERC20 for IERC20;

    /// @notice A pair and the vault it fills from, as given to `initialize` and to the factory.
    /// @dev Input only. `getPairs` keeps returning `IPropAMM.TokenPair`, the router-facing
    /// standard, which knows nothing about vaults. `token0`/`token1` may come in either order;
    /// both are canonicalized on entry.
    struct PairConfig {
        address token0;
        address token1;
        address vault;
    }

    /// @notice What `_pricing` reads for one pair in one direction, for `_amountOut` to price with.
    /// @dev A fill's worth at mid, in tokenOut units, is `amountIn * midNum / midDen`.
    struct Pricing {
        address vault;
        uint256 vaultBalance;
        uint256 delta;
        uint256 midNum;
        uint256 midDen;
    }

    /// @dev Every pair mutation announces itself, in canonical token order, so pair and vault
    /// state has one on-chain source: this instance's own log. The factory's creation event
    /// carries neither pairs nor vaults for that reason.
    event PairAdded(address indexed token0, address indexed token1, address indexed vault);
    event PairRemoved(address indexed token0, address indexed token1);
    event PairVaultChanged(address indexed token0, address indexed token1, address indexed vault);
    event OracleChanged(address indexed newOracle);
    /// @dev Both name the registry the change was made on: authorizations live per registry, and
    /// a key revoked on one stays live on any other this instance has used. Not `UpdaterAdded` /
    /// `UpdaterRemoved`: with two addresses those would share topic0 with the registry's own
    /// `UpdaterAdded(target, updater)` / `UpdaterRemoved(target, updater)`, logged in the same
    /// transaction with the fields in other positions.
    event UpdaterAuthorized(address indexed updater, address indexed oracle);
    event UpdaterRevoked(address indexed updater, address indexed oracle);
    event ERC20Withdrawn(address indexed token, address indexed to, uint256 amount);
    event PauserAdded(address indexed pauser);
    event PauserRemoved(address indexed pauser);
    event RetailSignerAdded(address indexed signer);
    event RetailSignerRemoved(address indexed signer);
    event FacilitatorChanged(address indexed facilitator);
    /// @notice Emitted once per retail swap, before its `Swapped`.
    /// @param signer The retail signer whose attestation the swap used.
    /// @param account The account the attestation named.
    /// @param nonce The nonce the swap spent.
    /// @param label What the signer asked to have recorded with the fill.
    event RetailFill(address indexed signer, address indexed account, uint256 nonce, bytes32 label);

    /// @dev Fixed-point scale the oracle publishes `mid` in. A `mid` of 1e18 means one whole
    /// token0 is worth one whole token1, whatever decimals the two tokens use, so `_quote`
    /// converts through this scale and the tokens' decimals on the way in and out.
    uint256 constant PRICE_SCALE = 1e18;
    /// @dev Fixed-point scale of the fractions the mid price is discounted by: the oracle's
    /// `delta` and the price impact. Being fractions rather than absolute prices, they mean the
    /// same thing on every pair: a `delta` of 5e14 is 5 basis points whatever the pair trades at.
    uint256 constant SPREAD_SCALE = 1e18;
    /// @dev Price impact charged on a fill that would consume the vault's whole `tokenOut`
    /// balance, as a fraction at SPREAD_SCALE. Impact is linear in the share the fill consumes.
    uint256 constant IMPACT_FACTOR = 1e14; // 1bps
    /// @dev The most decimals a pair token may have. `_pricing` multiplies `PRICE_SCALE` and `mid`
    /// by `10**decimals`; 36 keeps both products well inside a word for any realistic `mid`,
    /// where 60 already overflows `PRICE_SCALE * 10**decimals` on every quote.
    uint256 constant MAX_TOKEN_DECIMALS = 36;
    /// @dev `delta` keeps the low 64 bits of slot 0, which hold any fraction below one.
    uint256 constant DELTA_MASK = (1 << 64) - 1;
    /// @dev Where an update carries the retail delta: 32 bits of slot 0. The top bit says there is
    /// one, so a retail delta of zero can be told from none; the 31 below it are the delta in 1e-6.
    uint256 constant RETAIL_SHIFT = 64;
    uint256 constant RETAIL_SET = 1 << 31;
    uint256 constant RETAIL_SCALE = 1e6;

    TokenPair[] public tokenPairs;

    /// @dev The vault each pair fills from, by pair key, and the registry of pairs in one: a pair
    /// is registered exactly when its vault is nonzero. `_addPair` sets it, `removePair` clears
    /// it, and `setPairVault` never writes zero.
    mapping(uint256 pairKey => address) public pairVaults;
    /// @dev The registry this instance reads prices from and registers its updaters with. Set at
    /// creation rather than hardcoded, so an instance can be pointed at another registry (see
    /// `setOracle`) without a new implementation.
    IPrioUpdateRegistry public oracle;
    /// @dev Accounts besides the owner that can `pause`, and nothing else. Not enumerable: the
    /// `PauserAdded` / `PauserRemoved` logs are the list.
    mapping(address account => bool) public isPauser;

    /// @dev Retail flow's state, namespaced (ERC-7201) so it does not depend on the order of the
    /// variables above. Read through `retailSigners`, `retailNonces` and `retailFacilitator`.
    /// @custom:storage-location erc7201:propamm.storage.Retail
    struct RetailStorage {
        mapping(address signer => bool) signers;
        mapping(address signer => mapping(uint256 word => uint256)) nonces;
        address facilitator;
        uint256 signerCount;
    }

    // keccak256(abi.encode(uint256(keccak256("propamm.storage.Retail")) - 1)) & ~bytes32(uint256(0xff))
    bytes32 private constant RETAIL_STORAGE_LOCATION =
        0xad4b548462be47602120b25424457b0f2bd449a5ba68a7b955fe60f3c8607b00;

    function _retail() private pure returns (RetailStorage storage $) {
        assembly {
            $.slot := RETAIL_STORAGE_LOCATION
        }
    }

    constructor() {
        _disableInitializers();
    }

    /// @notice Sets up a proxy's instance of PropAMM.
    /// @dev `pairs` is here rather than left to `addPair` because the deployer is not the owner:
    /// `PropAMMFactory` creates an instance owned by its caller, so this is its only chance to
    /// list pairs. The registry scopes updater authorization to `msg.sender`, which under a
    /// proxy is the proxy itself, so the updaters registered here are the instance's own.
    /// Logs what `setOracle` and `addUpdater` would have: one `OracleChanged` and an
    /// `UpdaterAuthorized` per updater, so an instance logs the oracle and updaters it starts with,
    /// as it does its pairs. An instance upgraded to this implementation from one that did not
    /// log them has no such record.
    /// @param owner The account that will own the instance.
    /// @param updaters The addresses allowed to push price updates for the instance's lanes.
    /// @param oracle_ The oracle registry the instance will use for price updates. Reverts with
    /// `InvalidOracle` for an address with no code: with no updaters nothing here would call it,
    /// and the mistake would only show later, as an instance that never quotes.
    /// @param pairs The token pairs the instance starts out supporting, each with its vault.
    function initialize(address owner, address[] calldata updaters, address oracle_, PairConfig[] calldata pairs)
        external
        initializer
    {
        __Ownable2Step_init();
        __Ownable_init(owner);
        __Pausable_init();
        require(oracle_.code.length > 0, InvalidOracle(oracle_));
        oracle = IPrioUpdateRegistry(oracle_);
        emit OracleChanged(oracle_);
        for (uint256 i = 0; i < updaters.length; i++) {
            _addUpdater(updaters[i]);
        }
        for (uint256 i = 0; i < pairs.length; i++) {
            _addPair(pairs[i].token0, pairs[i].token1, pairs[i].vault);
        }
    }

    /// @inheritdoc IPropAMM
    /// @dev True when `quote` has what it needs to price the pair: the instance is not paused, the
    /// pair is listed, the registry holds an update for its lane stamped with this block's
    /// timestamp whose `delta` and `mid` pass `_pricing`'s checks, and the vault holds some
    /// `tokenOut`. So it is per direction: a vault holding one side only is active one way.
    ///
    /// Never reverts. `IPropAMM` offers this as the probe a router can make before
    /// it pays for a quote, and an off-chain caller may ask it of several instances in one
    /// batch; a revert would take the probe down, and the batch with it. So the registry and the
    /// token are asked with low-level calls and their answers read only once they are long
    /// enough: a registry without code, one that reverts and one whose answer is malformed all
    /// read as inactive. A registry or token answering megabytes can still exhaust the gas.
    ///
    /// It is not told the swap's size and sizes nothing: a vault holding a wei reads as active,
    /// and the allowance is not read. `quote` and `quoteFillable` answer for an amount. Two
    /// things `quote` reverts on are left to it as well: a token whose `decimals()` has stopped
    /// answering since it was listed, and a `mid` too large to scale by a token's decimals.
    function isActive(address tokenIn, address tokenOut) external view override returns (bool active) {
        if (paused()) return false;
        uint256 pairKey = _pairKey(tokenIn, tokenOut);
        address vault = pairVaults[pairKey];
        // A removed pair's lane can still hold a fresh update, and the zero address
        // holds a balance of most tokens, so the checks below would not turn it away.
        if (vault == address(0)) return false;

        bytes memory getState =
            abi.encodeCall(IPrioUpdateRegistry.getState, (pairKey, uint32(block.timestamp), uint32(block.timestamp)));
        (bool ok, bytes memory ret) = address(oracle).staticcall(getState);
        if (!ok || !_canPriceFrom(ret)) return false;

        // An empty vault fills nothing. Any balance will do: sizing is `quoteFillable`'s job.
        (ok, ret) = tokenOut.staticcall(abi.encodeCall(IERC20.balanceOf, (vault)));
        return ok && ret.length >= 32 && abi.decode(ret, (uint256)) != 0;
    }

    /// @notice Whether a registry's answer to `getState` is one `_pricing` would price from:
    /// stamped with this block's timestamp, with a `delta` below one and a `mid` that is not zero.
    /// @dev For `isActive`, so it must not revert, which the ABI decoder does on an answer it
    /// cannot follow. `(uint32, uint256[])` carrying the two slots `_pricing` needs is five words
    /// or more: the stamp, the array's offset, its length, `delta`, `mid`. Decoding five words
    /// out of 160 bytes or more cannot revert.
    ///
    /// The offset has to be 64, where every Solidity registry puts the array. The decoder would
    /// follow any offset; an answer laid out another way reads as not priceable here, which errs
    /// toward the router skipping the pair.
    function _canPriceFrom(bytes memory answer) internal view returns (bool) {
        if (answer.length < 160) return false;
        (uint256 stamp, uint256 offset, uint256 count, uint256 delta, uint256 mid) =
            abi.decode(answer, (uint256, uint256, uint256, uint256, uint256));
        // The decoder wants every slot the length announces to be present, not only the two read.
        bool wellFormed = offset == 64 && count >= 2 && count <= (answer.length - 96) / 32;
        delta &= DELTA_MASK;
        return wellFormed && stamp == uint32(block.timestamp) && delta < SPREAD_SCALE && mid != 0;
    }

    /// @inheritdoc IPropAMM
    function getPairs() external view override returns (TokenPair[] memory pairs) {
        return tokenPairs;
    }

    /// @inheritdoc IPropAMM
    /// @dev Revert if the contract is paused following the IPropAMM interface's
    /// requirement "MUST revert if the propAMM is inactive for the pair."
    ///
    /// Priced as `swap` would price the same call: at the retail delta when a retail signer's
    /// unspent attestation stands behind it (see `_attested`), and at `delta` otherwise.
    function quote(address tokenIn, address tokenOut, uint256 amountIn)
        external
        view
        override
        whenNotPaused
        returns (uint256 amountOut)
    {
        (bool retail,,,,) = _attested(tokenIn, tokenOut, amountIn);
        return _quote(tokenIn, tokenOut, amountIn, retail);
    }

    /// @inheritdoc IPropAMM
    /// @dev `amountOut` is what `recipient` received, measured as a balance delta, and it is what
    /// `minAmountOut` is checked against: a fee-on-transfer `tokenOut` delivers less than `quote`
    /// and can revert here. A fee-on-transfer `tokenIn` is not supported: the instance receives
    /// less than `amountIn`, so the swap reverts unless the instance already holds the shortfall,
    /// and then the vault is paid `amountIn` less the token's fee (see the contract-level note on
    /// push payment).
    ///
    /// Reverts `ZeroAmountIn` for a swap of nothing and `ZeroAmountOut` for one whose quote
    /// rounds to nothing, so a `Swapped` is never logged for a trade priced at zero, and
    /// `InvalidRecipient` for the zero address or the pair's own vault. The instance itself is a
    /// valid recipient: a router taking two hops on one instance names it for the first, which
    /// leaves the output where push payment wants the second hop's input, inside the same
    /// transaction (see the contract-level note).
    ///
    /// Not reentrant: `Swapped` is emitted after delivery, as `IPropAMM` specifies, and a token
    /// that called back into `swap` from one of the transfers would otherwise log its nested
    /// swap ahead of the one that contains it. Two swaps one after the other are not nested.
    ///
    /// A swap with a retail signer's unspent attestation behind it, made by the Facilitator or
    /// paying the attested account (see `_spendAttestation`), is retail flow: it fills at the
    /// update's retail delta in place of `delta` (see `_pricing`), spends the attestation's
    /// nonce and logs a `RetailFill`. Everything else about it is the
    /// same swap: the same push payment, the same checks and the same `Swapped`. An attestation
    /// that does not make the swap retail is no error: the swap fills at `delta`, and
    /// `minAmountOut` is what stands between the taker and a price it did not expect.
    function swap(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline
    ) external override nonReentrant whenNotPaused returns (uint256 amountOut) {
        bool retail = _spendAttestation(tokenIn, tokenOut, amountIn, recipient);
        return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, address(this), retail);
    }

    /// @notice Whether the call in progress is retail flow, and the attestation that makes it so.
    /// @dev Retail flow is a call that all of these hold for:
    ///
    /// - The `retailFacilitator` answers `attestation()`: an attestation holds for the call it
    ///   is making. It is asked whoever the caller is, so a quote that reaches this instance
    ///   through a router the Facilitator called sees the attestation too. With no Facilitator
    ///   set nobody is asked, and a call costs one storage read and is priced at `delta`.
    /// - The attestation covers this leg: the same pair and direction, and `amountIn` within
    ///   its `maxAmountIn`. The Facilitator checked the order it was given, and a router may
    ///   ask this instance for something else while that order's attestation is up.
    /// - The signer it reports is one of `retailSigners`, or, when this instance has none, one
    ///   the Facilitator reports as trusted. Its own list replaces the Facilitator's: a maker
    ///   that keeps one decides alone whose word counts.
    /// - The attestation's nonce is unspent for that signer.
    ///
    /// Asked with a low-level call and read only if it is long enough, so a Facilitator that
    /// reverts, which is how it says there is no attestation, reads as none.
    ///
    /// Whether the flow is retail is the signer's word. Nothing here can check it, which is why
    /// every fill logs the signer that vouched for it.
    function _attested(address tokenIn, address tokenOut, uint256 amountIn)
        internal
        view
        returns (bool retail, address signer, address account, uint256 nonce, bytes32 label)
    {
        RetailStorage storage $ = _retail();
        address facilitator = $.facilitator;
        if (facilitator == address(0)) return (false, signer, account, nonce, label);
        (bool ok, bytes memory answer) = facilitator.staticcall(abi.encodeCall(IFacilitator.attestation, ()));
        if (!ok || answer.length < 256) return (false, signer, account, nonce, label);
        bool trusted;
        address attestedIn;
        address attestedOut;
        uint256 maxAmountIn;
        (account, signer, nonce, label, trusted, attestedIn, attestedOut, maxAmountIn) =
            abi.decode(answer, (address, address, uint256, bytes32, bool, address, address, uint256));
        if ($.signerCount > 0) trusted = $.signers[signer];
        retail = attestedIn == tokenIn && attestedOut == tokenOut && amountIn <= maxAmountIn && trusted
            && $.nonces[signer][nonce >> 8] & (1 << (nonce & 0xff)) == 0;
    }

    /// @notice `_attested` for a swap: says whether it is retail flow, and when it is, spends
    /// the attestation's nonce and logs the fill.
    /// @dev A swap the Facilitator makes itself was checked there against its caller and
    /// recipient. Any other caller, such as a router the Facilitator called, must pay the
    /// attested account: otherwise whoever sits in between could fill its own swap at the
    /// retail price while the attestation is up.
    ///
    /// Spending the nonce is what makes an attestation good for one swap on this
    /// instance, whatever part of its amount the swap filled. It is spent before anything is
    /// priced or moved, and a swap that reverts takes that back with it, so an attestation is
    /// used up only by a swap that happened.
    function _spendAttestation(address tokenIn, address tokenOut, uint256 amountIn, address recipient)
        internal
        returns (bool retail)
    {
        address signer;
        address account;
        uint256 nonce;
        bytes32 label;
        (retail, signer, account, nonce, label) = _attested(tokenIn, tokenOut, amountIn);
        if (!retail || (msg.sender != _retail().facilitator && recipient != account)) return false;
        _retail().nonces[signer][nonce >> 8] |= 1 << (nonce & 0xff);
        emit RetailFill(signer, account, nonce, label);
    }

    /// @notice The addresses whose attestation makes a swap retail (see `_attested`): keys the
    /// retail venues sign with for swaps they have confirmed are retail. One set for the whole
    /// instance, whatever the pair. While it is empty, the Facilitator's `trustedSigners` count
    /// instead.
    function retailSigners(address signer) external view returns (bool) {
        return _retail().signers[signer];
    }

    /// @notice How many `retailSigners` this instance has: zero means it goes by the
    /// Facilitator's list.
    function retailSignerCount() external view returns (uint256) {
        return _retail().signerCount;
    }

    /// @notice The attestation nonces each signer has spent, 256 to a word: nonce `n` is bit
    /// `n & 0xff` of word `n >> 8`. Per signer, so one venue cannot spend another's. See
    /// `retailNonceUsed`.
    function retailNonces(address signer, uint256 word) external view returns (uint256) {
        return _retail().nonces[signer][word];
    }

    /// @notice Whether `signer`'s attestation nonce `nonce` has been spent.
    function retailNonceUsed(address signer, uint256 nonce) external view returns (bool) {
        return _retail().nonces[signer][nonce >> 8] & (1 << (nonce & 0xff)) != 0;
    }

    /// @notice The Facilitator this instance believes (see `IFacilitator`), or zero for none: the
    /// contract it asks whether an attestation stands behind a swap or quote.
    /// Believing it is taking its word for who signed an attestation and for whom, so it is as
    /// much a matter of trust as a retail signer is.
    function retailFacilitator() external view returns (address) {
        return _retail().facilitator;
    }

    /// @inheritdoc IPropAMMPullPayment
    /// @dev Takes `tokenIn` straight from `msg.sender` to the vault, so nothing ever sits on the instance.
    /// Prices and logs what the vault received, so a fee-on-transfer `tokenIn` is supported.
    /// Never retail flow, whoever calls: a Facilitator pays by push, through `swap`.
    function swapPull(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline
    ) external override nonReentrant whenNotPaused returns (uint256 amountOut) {
        return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, msg.sender, false);
    }

    /// @notice `swap` and `swapPull`, once it is known whether the swap is retail flow.
    /// @dev `payer == address(this)` is push payment: `tokenIn` is already on the instance.
    function _swap(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        address recipient,
        uint256 deadline,
        address payer,
        bool retail
    ) private returns (uint256) {
        require(deadline >= block.timestamp, Expired());
        require(amountIn != 0, ZeroAmountIn());
        require(recipient != address(0), InvalidRecipient(recipient));

        // One vault per pair, so the account the quote is priced against is the one both legs
        // move through.
        (address vault,) = _vaultFor(tokenIn, tokenOut);
        // Paid to the vault it comes out of, the output would move nothing.
        require(recipient != vault, InvalidRecipient(recipient));

        // Paid before pricing so a pulled fee-on-transfer `tokenIn` is priced at what the vault
        // received. Safe because pricing reads the vault's `tokenOut` balance only.
        if (payer == address(this)) {
            IERC20(tokenIn).safeTransfer(vault, amountIn);
        } else {
            uint256 held = IERC20(tokenIn).balanceOf(vault);
            IERC20(tokenIn).safeTransferFrom(payer, vault, amountIn);
            amountIn = IERC20(tokenIn).balanceOf(vault) - held;
        }

        uint256 realAmountOut = _quote(tokenIn, tokenOut, amountIn, retail);
        require(realAmountOut != 0, ZeroAmountOut());
        require(realAmountOut >= minAmountOut, InsufficientOutput(minAmountOut, realAmountOut));

        // What `recipient` holds before, so the output is measured, not assumed: a token that
        // charges a fee on transfer delivers less than `realAmountOut`.
        uint256 before = IERC20(tokenOut).balanceOf(recipient);
        IERC20(tokenOut).safeTransferFrom(vault, recipient, realAmountOut);
        uint256 delivered = IERC20(tokenOut).balanceOf(recipient) - before;
        require(delivered >= minAmountOut, InsufficientOutput(minAmountOut, delivered));

        emit Swapped(msg.sender, tokenIn, tokenOut, amountIn, delivered, recipient);

        return delivered;
    }

    /// @inheritdoc IPropAMMFillable
    /// @dev Lets `PropAMMRouter.swapSplitV1` take the part of an order the vault can fill. Without
    /// it the router probes `quote` at the order and at half of it, and `quote` reverts once a fill
    /// outgrows the vault, so an order over about twice the vault's depth would skip this instance.
    ///
    /// Capacity is what `swap` can move out of the pair's vault: the lesser of its tokenOut
    /// balance and its allowance to this instance. `quote` checks only the balance. Here the
    /// allowance counts too, because the router builds a leg around the answer, and a leg that
    /// reverts sends its input to the Uniswap remainder, which has no minimum output of its own.
    ///
    /// Reverts wherever `quote` does for any reason but size (paused, unlisted pair, stale or
    /// malformed oracle data, empty vault), and for a `delta` so close to one that even the
    /// best-paying fill spreads past it. The router reads a revert as no candidate.
    ///
    /// Answers `(0, 0)` when the fill would pay nothing: a capacity of a wei or so can be worth
    /// less than a wei of tokenOut, and `swap` refuses such a fill, so it is not offered.
    ///
    /// Sized and priced as `swap` would price the same call, like `quote`: at the retail delta
    /// when a retail signer's unspent attestation stands behind it.
    function quoteFillable(address tokenIn, address tokenOut, uint256 amountIn)
        external
        view
        override
        whenNotPaused
        returns (uint256 fillableAmountIn, uint256 amountOut)
    {
        (bool retail,,,,) = _attested(tokenIn, tokenOut, amountIn);
        return _quoteFillable(tokenIn, tokenOut, amountIn, retail);
    }

    /// @notice `quoteFillable`, once it is known whether the call is retail flow.
    function _quoteFillable(address tokenIn, address tokenOut, uint256 amountIn, bool retail)
        internal
        view
        returns (uint256 fillableAmountIn, uint256 amountOut)
    {
        Pricing memory p = _pricing(tokenIn, tokenOut, retail);
        uint256 capacity = Math.min(p.vaultBalance, IERC20(tokenOut).allowance(p.vault, address(this)));
        uint256 midCap = _midCap(p, capacity);

        // Compared at mid before converting the cap back to tokenIn. The conversion overflows for
        // a vault worth more than 2^256 wei of tokenIn, which any order fits inside; past this
        // comparison the cap is below `amountIn`, so it fits a word. Rounded up, so an order
        // taken whole is worth at most `midCap` exactly, not just after flooring.
        fillableAmountIn = Math.mulDiv(amountIn, p.midNum, p.midDen, Math.Rounding.Ceil) <= midCap
            ? amountIn
            : Math.mulDiv(midCap, p.midDen, p.midNum);
        amountOut = _amountOut(p, tokenOut, fillableAmountIn);
        if (amountOut == 0) fillableAmountIn = 0;
    }

    /// @notice ERC-165. `PropAMMRouter` checks for `IPropAMMFillable` here before pricing this
    /// instance through `quoteFillable`. `IPropAMMPullPayment` is reported for callers that pay
    /// through `swapPull`, and `IPropAMM` for off-chain discovery.
    function supportsInterface(bytes4 interfaceId) public view override returns (bool) {
        return interfaceId == type(IPropAMMFillable).interfaceId || interfaceId == type(IPropAMM).interfaceId
            || interfaceId == type(IPropAMMPullPayment).interfaceId || super.supportsInterface(interfaceId);
    }

    /// @notice The vault a pair fills from.
    /// @dev Reverts `UnsupportedPair` for a pair the instance does not list. Off-chain readers
    /// use this, in either token order, instead of a per-instance vault getter; `pairVaults`
    /// answers the same by key without reverting.
    function vaultFor(address tokenX, address tokenY) external view returns (address vault) {
        (vault,) = _vaultFor(tokenX, tokenY);
    }

    /// @notice Puts two token addresses in canonical order, the order every pair is stored,
    /// keyed and reported in.
    function _sortTokens(address tokenX, address tokenY) internal pure returns (address token0, address token1) {
        return uint160(tokenX) < uint160(tokenY) ? (tokenX, tokenY) : (tokenY, tokenX);
    }

    /// @notice The key of an already-sorted pair: the registry lane, and the key of `pairVaults`.
    function _keyOf(address token0, address token1) internal pure returns (uint256) {
        return uint256(keccak256(abi.encodePacked(token0, token1)));
    }

    /// @notice Computes a unique key for a token pair, independent of the order of the tokens.
    /// @param tokenX The first token in the pair.
    /// @param tokenY The second token in the pair.
    /// @return A unique uint256 key representing the token pair.
    function _pairKey(address tokenX, address tokenY) internal pure returns (uint256) {
        (address token0, address token1) = _sortTokens(tokenX, tokenY);
        return _keyOf(token0, token1);
    }

    /// @notice Sorts, keys and checks that a pair is registered: the preamble every owner
    /// function that acts on an existing pair shares, so the `UnsupportedPair` convention (the
    /// caller's token order) is written once.
    function _registeredPair(address tokenX, address tokenY)
        internal
        view
        returns (address token0, address token1, uint256 pairKey)
    {
        (token0, token1) = _sortTokens(tokenX, tokenY);
        pairKey = _keyOf(token0, token1);
        require(pairVaults[pairKey] != address(0), UnsupportedPair(tokenX, tokenY));
    }

    /// @notice Resolves the vault a pair fills from, and the pair's key while at it.
    /// @dev Both quote and swap go through here. One storage read answers both questions,
    /// because a nonzero vault is what registration means. `UnsupportedPair` keeps the caller's
    /// token order, like every other revert that names the tokens a caller passed.
    function _vaultFor(address tokenX, address tokenY) internal view returns (address vault, uint256 pairKey) {
        pairKey = _pairKey(tokenX, tokenY);
        vault = pairVaults[pairKey];
        require(vault != address(0), UnsupportedPair(tokenX, tokenY));
    }

    /// @notice Quotes the amount of tokens out for a given amount of tokens in.
    /// @param tokenIn The token being sent.
    /// @param tokenOut The token being received.
    /// @param amountIn The amount of tokens being sent.
    /// @param retail Whether the call is retail flow, to be quoted at the retail delta.
    /// @return amountOut The amount of tokens that will be received.
    function _quote(address tokenIn, address tokenOut, uint256 amountIn, bool retail)
        internal
        view
        returns (uint256 amountOut)
    {
        return _amountOut(_pricing(tokenIn, tokenOut, retail), tokenOut, amountIn);
    }

    /// @notice Reads what pricing a fill on a pair, in one direction, needs from outside this
    /// contract: the pair's vault and its tokenOut balance, the oracle's `delta`, and `mid`
    /// folded together with both tokens' decimals into one tokenIn-to-tokenOut conversion.
    /// @dev Kept apart from `_amountOut` so `quoteFillable` can price two sizes off one read.
    ///
    /// An update may carry a retail delta in slot 0, above `delta`. A `retail` read prices with
    /// it in place of `delta`; an update that carries none prices retail at `delta`. One above
    /// `delta` is refused, for retail reads only: the rest are not priced from it.
    ///
    /// A price is good for one block: the registry is asked for the update stamped with this
    /// block's timestamp and no other, and the stamp it answers with is checked as well, so a
    /// registry that hands back an older update is not priced from. That holds for a registry
    /// that stamps its answers truthfully; one that misreports the stamp is believed. Fresh
    /// means the same timestamp, which is the same block only where timestamps strictly
    /// increase, as on mainnet.
    ///
    /// The registry keeps timestamps in 32 bits, hence the casts. They wrap on 7 February 2106,
    /// and this implementation is not meant to quote past that date.
    ///
    /// Both tokens' `decimals()` are read on every call rather than stored at listing, so a
    /// token that changes its decimals and rescales its balances to match is still priced
    /// correctly. A token that reports decimals its balances do not follow is priced wrong by
    /// the matching power of ten. Nothing here can tell the two apart: listing a token means
    /// trusting it, its `decimals()` included.
    function _pricing(address tokenIn, address tokenOut, bool retail) internal view returns (Pricing memory p) {
        uint256 pairKey;
        (p.vault, pairKey) = _vaultFor(tokenIn, tokenOut);

        (uint32 updatedAt, uint256[] memory slots) =
            oracle.getState(pairKey, uint32(block.timestamp), uint32(block.timestamp));
        require(updatedAt == uint32(block.timestamp), StaleOracleData(pairKey, updatedAt));
        require(slots.length >= 2, InsufficientOracleData(pairKey, slots.length));

        // Checked here, once, so `quote`, `swap` and `quoteFillable` refuse an out-of-range
        // `delta` for the same reason. `delta` keeps the low 64 bits of its slot, with the retail
        // delta above them.
        p.delta = slots[0] & DELTA_MASK;
        require(p.delta < SPREAD_SCALE, SpreadTooWide(p.delta));
        if (retail) {
            uint256 retailField = (slots[0] >> RETAIL_SHIFT) & type(uint32).max;
            if (retailField & RETAIL_SET != 0) {
                uint256 retailDelta = (retailField ^ RETAIL_SET) * (SPREAD_SCALE / RETAIL_SCALE);
                require(retailDelta <= p.delta, RetailDeltaAboveDelta(retailDelta, p.delta));
                p.delta = retailDelta;
            }
        }
        uint256 mid = slots[1];
        require(mid != 0, InvalidMid(pairKey));

        uint256 decimalsMultiplierIn = 10 ** IERC20Metadata(tokenIn).decimals();
        uint256 decimalsMultiplierOut = 10 ** IERC20Metadata(tokenOut).decimals();

        p.vaultBalance = IERC20(tokenOut).balanceOf(p.vault);
        require(p.vaultBalance != 0, EmptyVault(tokenOut));

        // `mid` prices one whole token0 in whole token1, so selling token0 multiplies by it and
        // buying token0 divides by it.
        (p.midNum, p.midDen) = tokenIn < tokenOut
            ? (mid * decimalsMultiplierOut, PRICE_SCALE * decimalsMultiplierIn)
            : (PRICE_SCALE * decimalsMultiplierOut, mid * decimalsMultiplierIn);
    }

    /// @notice Prices `amountIn` against what `_pricing` read.
    function _amountOut(Pricing memory p, address tokenOut, uint256 amountIn)
        internal
        pure
        returns (uint256 amountOut)
    {
        // What the fill is worth at mid, before any spread.
        uint256 midAmountOut = Math.mulDiv(amountIn, p.midNum, p.midDen);

        // The taker pays the spread either way, as a fraction taken off the mid fill, so both
        // directions are discounted identically and a round trip costs exactly (1 - spread)^2.
        uint256 spread = p.delta + _priceImpact(midAmountOut, p.vaultBalance);
        require(spread < SPREAD_SCALE, SpreadTooWide(spread));

        // Rounded once: amountIn * midNum * (S - spread) / (midDen * S), floored, rather than
        // flooring `midAmountOut` and then the spread off it. Flooring twice loses up to a wei
        // whatever the fill's size, and a router that floors a partial leg at its pro-rata share
        // of this quote (`PropAMMRouter.swapSplitV1`) can then find the smaller leg a wei short.
        // Floored once, the output is a non-increasing rate times the size, and no smaller fill
        // falls under its share.
        //
        // Taken in two steps so no product past `amountIn * midNum` (which mulDiv holds in 512
        // bits) has to fit a word: multiplying `midNum` by the spread's scale first would overflow
        // for prices 1e18 times smaller than `_pricing` accepts. With amountIn * midNum =
        // midAmountOut * midDen + rem, the exact value is midAmountOut * c / S plus
        // rem * c / (midDen * S), and the second term, under c / S <= 1, adds one unit at most.
        uint256 c = SPREAD_SCALE - spread;
        amountOut = Math.mulDiv(midAmountOut, c, SPREAD_SCALE);
        uint256 rem = mulmod(amountIn, p.midNum, p.midDen);
        if (mulmod(midAmountOut, c, SPREAD_SCALE) + Math.mulDiv(rem, c, p.midDen) >= SPREAD_SCALE) amountOut += 1;

        require(amountOut <= p.vaultBalance, InsufficientVaultBalance(tokenOut, amountOut, p.vaultBalance));
    }

    /// @notice Prices the impact a fill has, on top of the oracle's spread.
    /// @dev Linear in the share of the vault's `tokenOut` balance the fill consumes: a fill that
    /// would take the whole balance is charged `IMPACT_FACTOR`, half the balance half of it.
    /// Both arguments are in `tokenOut` units, so the share is what carries the mid price and
    /// the impact itself comes out as a plain fraction.
    /// @param midAmountOut What the fill is worth at `mid`, in `tokenOut` units.
    /// @param vaultBalance The vault's `tokenOut` balance.
    /// @return impact The fraction to discount the fill by, at `SPREAD_SCALE`.
    function _priceImpact(uint256 midAmountOut, uint256 vaultBalance) internal pure returns (uint256 impact) {
        return Math.mulDiv(IMPACT_FACTOR, midAmountOut, vaultBalance);
    }

    /// @notice The most a fill may be worth at mid, in tokenOut wei, for it and every smaller fill
    /// to price at no more than `capacity`: the largest such worth, short of rounding.
    /// @dev Inverts `_amountOut`. With S = SPREAD_SCALE, B the vault balance and u a fill's exact,
    /// unrounded worth at mid (`amountIn * midNum / midDen`), `_amountOut` never exceeds the
    /// concave quadratic
    ///     f(u) = (a*u - IMPACT_FACTOR*u^2/B) / S,    a = S - delta + 1 + ceil(IMPACT_FACTOR/B)
    /// The extra terms in `a` cover `_priceImpact` flooring a floored `midAmountOut`, which can
    /// charge up to 1 + IMPACT_FACTOR/B units of spread less than the exact curve would. f rises
    /// to a peak at u = a*B / (2*IMPACT_FACTOR), and past it a larger fill pays less.
    ///
    /// When the peak is above `capacity`, the cap is the smaller root of f(u) = capacity, written as
    ///     u = 2*capacity*S / (a + sqrt(a^2 - 4*IMPACT_FACTOR*S*capacity/B))
    /// rather than the textbook (a - sqrt(...))*B / (2*IMPACT_FACTOR), which subtracts two nearly
    /// equal numbers and loses most of its precision doing it. When it is not (only for a `delta`
    /// within about 2% of S), no fill can overdraw, and the cap is the peak itself: the most the
    /// pair can pay. A cap past it would pay less than a smaller fill, and far enough past, take
    /// the spread over one.
    ///
    /// Either way the cap is on f's rising side, so every smaller fill is under `capacity` too:
    /// the router can trim the leg to whatever its better-ranked venues left over and it still
    /// fits the vault. Fitting is all the cap promises: a leg trimmed until it is worth less
    /// than a wei of tokenOut is refused by `swap` for paying nothing. Every step rounds toward
    /// a smaller cap.
    function _midCap(Pricing memory p, uint256 capacity) internal pure returns (uint256) {
        // `_pricing` only returns a `delta` below SPREAD_SCALE, so this does not underflow.
        uint256 a = SPREAD_SCALE - p.delta + 1 + Math.ceilDiv(IMPACT_FACTOR, p.vaultBalance);
        // 4*IMPACT_FACTOR*S*capacity/B, at most 4e32 since capacity <= B. Floored, which keeps the
        // peak test exact (a^2 is an integer) and only grows the root below.
        uint256 k = Math.mulDiv(4 * IMPACT_FACTOR * SPREAD_SCALE, capacity, p.vaultBalance);
        if (a * a <= k) return Math.mulDiv(a, p.vaultBalance, 2 * IMPACT_FACTOR);
        uint256 root = Math.sqrt(a * a - k, Math.Rounding.Ceil);
        return Math.mulDiv(capacity, 2 * SPREAD_SCALE, a + root);
    }

    //------------------------------
    // Management functions
    //------------------------------

    /// @notice Pauses the contract, preventing swaps from being executed. Owner or any pauser.
    function pause() external {
        require(msg.sender == owner() || isPauser[msg.sender], UnauthorizedPauser(msg.sender));
        _pause();
    }

    /// @notice Unpauses the contract, allowing swaps to be executed.
    function unpause() external onlyOwner {
        _unpause();
    }

    /// @notice Lets `pauser` pause the contract.
    function addPauser(address pauser) external onlyOwner {
        require(!isPauser[pauser], PauserAlreadyAuthorized(pauser));
        emit PauserAdded(pauser);
        isPauser[pauser] = true;
    }

    /// @notice Revokes `pauser`'s right to pause the contract.
    function removePauser(address pauser) external onlyOwner {
        require(isPauser[pauser], PauserNotAuthorized(pauser));
        emit PauserRemoved(pauser);
        isPauser[pauser] = false;
    }

    /// @notice Adds a token pair, filled from `vault`.
    /// @dev Reverts `NotAToken` if either token has no code, and `UnsupportedDecimals` if either
    /// reports more than `MAX_TOKEN_DECIMALS`; a token whose `decimals()` reverts is refused too.
    /// The vault may be an EOA.
    ///
    /// Listing a token means trusting it. Its `decimals()` is checked here and read again on
    /// every quote (see `_pricing`), so the instance believes whatever the token reports.
    /// @param tokenX The first token in the pair.
    /// @param tokenY The second token in the pair.
    /// @param vault The account that holds this pair's inventory and has approved this instance.
    function addPair(address tokenX, address tokenY, address vault) external onlyOwner {
        _addPair(tokenX, tokenY, vault);
    }

    /// @notice Registers a pair, canonically ordered. Shared by `addPair` and `initialize`, so
    /// a pair listed at creation is stored exactly like one added later.
    function _addPair(address tokenX, address tokenY, address vault) internal {
        (address token0, address token1) = _sortTokens(tokenX, tokenY);
        require(token0 != token1, IdenticalTokens(token0));
        require(vault != address(0), NoVault(token0, token1));
        require(token0.code.length > 0, NotAToken(token0));
        require(token1.code.length > 0, NotAToken(token1));
        uint8 decimals0 = IERC20Metadata(token0).decimals();
        require(decimals0 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token0, decimals0));
        uint8 decimals1 = IERC20Metadata(token1).decimals();
        require(decimals1 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token1, decimals1));

        uint256 pairKey = _keyOf(token0, token1);
        require(pairVaults[pairKey] == address(0), PairAlreadyExists(token0, token1));

        tokenPairs.push(TokenPair({token0: token0, token1: token1}));
        pairVaults[pairKey] = vault;
        emit PairAdded(token0, token1, vault);
    }

    /// @notice Moves a registered pair to another vault.
    /// @dev Fund the new vault and have it approve this instance for both tokens *before* calling
    /// this, or every swap on the pair reverts on the output leg until you do. Reverts
    /// `VaultUnchanged` for the vault the pair already has, for the reason `removePair` refuses
    /// an unregistered pair: the event would report a change that did not happen.
    function setPairVault(address tokenX, address tokenY, address vault) external onlyOwner {
        (address token0, address token1, uint256 pairKey) = _registeredPair(tokenX, tokenY);
        require(vault != address(0), NoVault(token0, token1));
        require(vault != pairVaults[pairKey], VaultUnchanged(token0, token1, vault));

        pairVaults[pairKey] = vault;
        emit PairVaultChanged(token0, token1, vault);
    }

    /// @notice Removes a token pair from the list of supported pairs, and forgets its vault.
    /// @dev Reverts for an unregistered pair rather than no-oping: it emits an event indexers act
    /// on, and an event for a removal that did not happen would be a lie.
    function removePair(address tokenX, address tokenY) external onlyOwner {
        (address token0, address token1, uint256 pairKey) = _registeredPair(tokenX, tokenY);

        delete pairVaults[pairKey];
        for (uint256 i = 0; i < tokenPairs.length; i++) {
            if (tokenPairs[i].token0 == token0 && tokenPairs[i].token1 == token1) {
                tokenPairs[i] = tokenPairs[tokenPairs.length - 1];
                tokenPairs.pop();
                break;
            }
        }
        emit PairRemoved(token0, token1);
    }

    /// @notice Updates the oracle address used for price updates.
    /// @dev Moves pricing and updater management to `newOracle`. Authorizations on the old
    /// registry are not copied and not revoked: they stay live there for this instance, so
    /// pointing back at it re-enables them. Revoke each old key with
    /// `removeUpdaterFrom(oldRegistry, key)`; the old registry's own `UpdaterAdded(target,
    /// updater)` log lists them. Authorize the keys the new registry needs with `addUpdater`
    /// after this call.
    /// @param newOracle The new oracle address. Reverts with `InvalidOracle` for an address with
    /// no code, and with `OracleUnchanged` for the registry the instance already reads.
    function setOracle(address newOracle) external onlyOwner {
        require(newOracle.code.length > 0, InvalidOracle(newOracle));
        require(newOracle != address(oracle), OracleUnchanged(newOracle));
        oracle = IPrioUpdateRegistry(newOracle);
        emit OracleChanged(newOracle);
    }

    /// @notice Adds a new updater to the oracle registry.
    /// @dev Reverts if the change would be a no-op on the current registry, so every event
    /// records a real change. The event names the registry.
    /// @param updater The address of the new updater.
    function addUpdater(address updater) external onlyOwner {
        _addUpdater(updater);
    }

    /// @notice Removes an updater from the oracle registry.
    /// @dev Reverts if the change would be a no-op on the current registry, so every event
    /// records a real change. The event names the registry.
    /// @param updater The address of the updater to remove.
    function removeUpdater(address updater) external onlyOwner {
        _removeUpdater(oracle, updater);
    }

    /// @notice Revokes `updater` on `registry`, which need not be the current oracle.
    /// @dev The registry scopes authorizations to this instance's address, so keys stay live on a
    /// registry the instance has moved away from until revoked here, and would price it again if
    /// it ever pointed back. Reverts like `removeUpdater` for a key `registry` does not hold.
    /// @param registry The registry to revoke on.
    /// @param updater The address of the updater to remove.
    function removeUpdaterFrom(address registry, address updater) external onlyOwner {
        _removeUpdater(IPrioUpdateRegistry(registry), updater);
    }

    /// @notice Authorizes `updater` on the current registry. Shared by `addUpdater` and
    /// `initialize`, so a key listed at creation is checked and logged like one added later.
    /// @dev The registry is silent about a duplicate add, so its own `isUpdater` is asked first.
    /// The event comes before the call that makes the change, here and wherever an event does
    /// not depend on what the callee answers: a callee that calls back in then logs after the
    /// call it interrupted, in the order things happened.
    function _addUpdater(address updater) internal {
        IPrioUpdateRegistry registry = oracle;
        require(!registry.isUpdater(address(this), updater), UpdaterAlreadyAuthorized(address(registry), updater));
        emit UpdaterAuthorized(updater, address(registry));
        registry.addUpdater(updater);
    }

    /// @notice Revokes `updater` on `registry`, which need not be the current oracle.
    /// @dev The registry is silent about removing a key it does not have, so its own `isUpdater`
    /// is asked first, and a key it says it does not hold is refused. Revoking must stay possible
    /// on a registry that cannot answer (an older build without `isUpdater`): when the question
    /// itself reverts, the removal is forwarded unchecked, since a key that cannot be revoked is
    /// worse than one event that may record a no-op.
    function _removeUpdater(IPrioUpdateRegistry registry, address updater) internal {
        // Without code the `isUpdater` call below would fail in decoding, with no reason given.
        require(address(registry).code.length > 0, InvalidOracle(address(registry)));
        try registry.isUpdater(address(this), updater) returns (bool authorized) {
            require(authorized, UpdaterNotAuthorized(address(registry), updater));
        } catch {}
        emit UpdaterRevoked(updater, address(registry));
        registry.removeUpdater(updater);
    }

    /// @notice Adds a retail signer: from here on a swap with its attestation behind it fills at
    /// the retail price.
    /// @dev Adding a signer is trusting a venue to say which flow is retail. Adding the first
    /// one stops the Facilitator's list from counting. Reverts for one the instance already
    /// has, so every event records a real change.
    function addRetailSigner(address signer) external onlyOwner {
        RetailStorage storage $ = _retail();
        require(signer != address(0), InvalidRetailSigner());
        require(!$.signers[signer], RetailSignerAlreadyAdded(signer));
        $.signers[signer] = true;
        $.signerCount++;
        emit RetailSignerAdded(signer);
    }

    /// @notice Removes a retail signer: every attestation it has signed stops working at once,
    /// spent or not.
    /// @dev Its spent nonces are kept, so adding the signer back does not revive an attestation
    /// that was already used. Removing the last one hands the decision to the Facilitator's
    /// list, which may have the same signer on it.
    function removeRetailSigner(address signer) external onlyOwner {
        RetailStorage storage $ = _retail();
        require($.signers[signer], NotRetailSigner(signer));
        $.signers[signer] = false;
        $.signerCount--;
        emit RetailSignerRemoved(signer);
    }

    /// @notice Sets the Facilitator asked for an attestation (see `_attested`), replacing the one
    /// before. Zero turns retail flow off.
    /// @dev Setting one is trusting it to report truthfully who signed an attestation and for
    /// which account: one that lied could name any retail signer. Reverts for a nonzero address
    /// that does not report `IFacilitator` through ERC-165, which catches a wrong address but
    /// not a contract that lies, and for the one already set, so every event records a real
    /// change.
    function setFacilitator(address facilitator) external onlyOwner {
        RetailStorage storage $ = _retail();
        require(
            facilitator == address(0) || ERC165Checker.supportsInterface(facilitator, type(IFacilitator).interfaceId),
            InvalidFacilitator(facilitator)
        );
        require(facilitator != $.facilitator, FacilitatorUnchanged(facilitator));
        $.facilitator = facilitator;
        emit FacilitatorChanged(facilitator);
    }

    /// @notice Withdraws ERC20 tokens from the contract to a specified address.
    /// @dev This function allows the owner to withdraw any ERC20 tokens that may have been sent to the contract by mistake or for other reasons.
    /// @param token The address of the ERC20 token to withdraw.
    /// @param to The address to send the withdrawn tokens to.
    /// @param amount The amount of tokens to withdraw.
    function withdrawERC20(address token, address to, uint256 amount) external onlyOwner {
        emit ERC20Withdrawn(token, to, amount);
        IERC20(token).safeTransfer(to, amount);
    }

    function _authorizeUpgrade(address newImplementation) internal override onlyOwner {}
}
