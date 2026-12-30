// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/extensions/IERC20Metadata.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import "@openzeppelin/contracts/utils/math/Math.sol";
import "@openzeppelin/contracts/utils/ReentrancyGuardTransient.sol";
import "@openzeppelin/contracts-upgradeable/access/Ownable2StepUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/proxy/utils/UUPSUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/utils/PausableUpgradeable.sol";
import "@openzeppelin/contracts-upgradeable/utils/introspection/ERC165Upgradeable.sol";
import {IPropAMM} from "./interfaces/IPropAMM.sol";
import {IPropAMMFillable} from "./interfaces/IPropAMMFillable.sol";
import {IPropAMMPullPayment} from "./interfaces/IPropAMMPullPayment.sol";
import {IPropAMMOracle} from "./interfaces/IPropAMMOracle.sol";
import {IFacilitator} from "./interfaces/IFacilitator.sol";
import {SizeTable} from "./SizeTable.sol";

error Expired();
error InsufficientOutput(uint256 expectedOutput, uint256 receivedAmount);
error UnsupportedPair(address tokenIn, address tokenOut);
error PairAlreadyExists(address tokenA, address tokenB);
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
/// A pair token with no code, given to `addPair` or `initialize`.
error NotAToken(address token);
/// A pair token whose `decimals()` is above `MAX_TOKEN_DECIMALS`.
error UnsupportedDecimals(address token, uint8 decimals);
/// `setPairVault` naming the vault the pair already fills from: nothing would change, and the
/// event would report a move that did not happen.
error VaultUnchanged(address token0, address token1, address vault);
/// No quote for this block: the pair's last stored quote is for `quotedBlock` (0 for none).
error StaleQuote(uint256 pairKey, uint256 quotedBlock);
/// A swap of nothing: it would move no token and still log a `Swapped`.
error ZeroAmountIn();
/// A swap whose input is worth less than one wei of `tokenOut`: the taker would pay for nothing.
error ZeroAmountOut();
/// A swap to the zero address, which some tokens (USDT) accept and burn the output on, or to the
/// pair's own vault, where the output leg is a transfer from the vault to itself and delivers
/// nothing.
error InvalidRecipient(address recipient);
/// `pause` called by an account that is neither the owner nor a pauser.
error UnauthorizedPauser(address account);
/// `addPauser` for an account that is already a pauser.
error PauserAlreadyAuthorized(address pauser);
/// `removePauser` for an account that is not a pauser.
error PauserNotAuthorized(address pauser);
/// `update` or `updateMany` from an account that is not one of the instance's updaters.
error UnauthorizedUpdater(address account);
/// A quote header naming another block than the one it lands in.
error WrongBlock(uint256 quotedBlock, uint256 currentBlock);
/// An update landing after its `maxTs`: on a missed slot the next block keeps the number the
/// quote was signed for, twelve seconds later.
error QuoteExpired(uint256 maxTs, uint256 timestamp);
/// A quote header `version` other than `UPDATE_VERSION`.
error UnsupportedUpdateVersion(uint256 version);
/// A quote header with a `flags` bit outside `SUPPORTED_FLAGS`, or `FLAG_ASYM_TABLE` without `FLAG_SIZE_TABLE`.
error UnsupportedUpdateFlags(uint256 flags);
/// A quote header whose fields contradict its flags: an inline `mid` next to `FLAG_WIDE_MID`.
error InvalidHeader(uint256 header);
/// `ext` holding other than the words the headers' flags call for: `expected` is how many the
/// headers read up to the point of failure.
error InvalidExtLength(uint256 expected, uint256 actual);
/// `updateMany` with no quotes, or with a different number of keys and headers.
error InvalidBatch(uint256 pairKeys, uint256 headers);
/// The zero address passed as an updater to `addUpdater` or `initialize`.
error NoUpdater();
/// `addUpdater` (or `initialize`) for an updater the instance already has: the event would record
/// a change that did not happen.
error UpdaterAlreadyAuthorized(address updater);
/// `removeUpdater` for an account that is not an updater: the event would record a revocation
/// that did not happen.
error UpdaterNotAuthorized(address updater);
/// `addRetailSigner` for the zero address, which no signature recovers to.
error InvalidRetailSigner();
/// `addRetailSigner` for a signer the instance already has: the event would record a change that
/// did not happen.
error RetailSignerAlreadyAdded(address signer);
/// `removeRetailSigner` for an address that is not a retail signer.
error NotRetailSigner(address signer);
/// `setFacilitator` for a nonzero address with no code.
error InvalidFacilitator(address facilitator);
/// `setFacilitator` for the Facilitator the instance already has.
error FacilitatorUnchanged(address facilitator);
/// An update whose retail delta is above its `delta`: retail flow never pays more than the rest.
error RetailDeltaAboveDelta(uint256 retailDelta, uint256 delta);
/// Under a size table: a vault's tokenOut balance, or what a block's fills paying it out are
/// worth, past the 104 bits `fills` keeps them in.
error FilledOverflow(uint256 amount);

/// @notice Push payment (see `IPropAMM`) is atomic only inside the caller's transaction: tokens
/// left on an instance between transactions can be swapped by anyone, and `withdrawERC20`
/// recovers them only if the owner gets there first.
/// @dev `ERC165Upgradeable` holds no state, so adding it moved no storage slot. Neither did
/// `ReentrancyGuardTransient`, whose flag lives in transient storage. The updaters and the quotes
/// were appended after the slots an upgraded instance already uses (see `isUpdater`).
contract PropAMM is
    IPropAMM,
    IPropAMMFillable,
    IPropAMMPullPayment,
    IPropAMMOracle,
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

    /// @notice One pair's last stored quote.
    /// @dev Word `i` of the quote's `ext` is stored at index `i`: `inlineExt[i]` for the first
    /// four, at fixed slots (no length slot, no hash), and `overflowExt[i]` past them (`_ext`,
    /// `_setExt`). The words follow each other in flag-bit order with no gaps, so where one sits
    /// depends on the flags below its own:
    ///
    ///     the full `mid`  (FLAG_WIDE_MID, 0x01)      1 word,          from index 0
    ///     the size table  (FLAG_SIZE_TABLE, 0x02)    ceil(n/6) words, after the wide `mid`
    ///     the retail delta (FLAG_RETAIL_DELTA, 0x04) 1 word,          after the size table
    ///     side 1's table  (FLAG_ASYM_TABLE, 0x08)    ceil(n/6) words, after the retail delta
    ///
    /// Every update writes all the words its flags call for, so an index that changes meaning
    /// from one quote to the next is always rewritten before it is read under the new one.
    /// Words a feature stops sending are left in place: they are never read without the flag
    /// that wrote them, and leaving them nonzero makes turning the feature back on cheaper.
    struct PairQuote {
        uint256 header;
        uint256[4] inlineExt;
        mapping(uint256 => uint256) overflowExt;
    }

    /// @notice What `_pricing` reads for one pair in one direction, for `_amountOut` to price with.
    /// @dev A fill's worth at mid, in tokenOut units, is `amountIn * midNum / midDen`.
    /// `tokenOut`, `filled` and `ref` are set only when the quote carries a size table.
    struct Pricing {
        address vault;
        uint256 vaultBalance;
        uint256 delta;
        uint256 midNum;
        uint256 midDen;
        uint256 pairKey;
        /// The size table that prices this direction (see `SizeTable`); empty when the quote has
        /// none.
        uint256[] table;
        /// The token the fill pays out: the vault's count of it in `fills` is this fill's.
        address tokenOut;
        /// What the block's fills priced under a size table have paid out of the vault in
        /// tokenOut, on every pair the vault fills, worth at mid.
        uint256 filled;
        /// The vault's tokenOut balance at the first of them, which the table's shares are of;
        /// the balance now when there has been none.
        uint256 ref;
    }

    /// @dev Every pair mutation announces itself, in canonical token order, so pair and vault
    /// state has one on-chain source: this instance's own log. The factory's creation event
    /// carries neither pairs nor vaults for that reason.
    event PairAdded(address indexed token0, address indexed token1, address indexed vault);
    event PairRemoved(address indexed token0, address indexed token1);
    event PairVaultChanged(address indexed token0, address indexed token1, address indexed vault);
    event UpdaterAuthorized(address indexed updater);
    event UpdaterRevoked(address indexed updater);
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

    /// @dev The quote header `version` this implementation reads. It never moves within the
    /// header; a breaking change to the fields below it would bump it.
    uint8 constant UPDATE_VERSION = 1;
    /// @dev Header flag: `mid` is too wide for the header's 128 bits, so the header carries zero
    /// there and the quote's first `ext` word is the full `mid`.
    uint256 constant FLAG_WIDE_MID = 0x01;
    /// @dev Header flag: the quote carries a size table (see `SizeTable`), in `ext` after the
    /// wide `mid` if there is one, which prices a fill in place of the fixed impact.
    uint256 constant FLAG_SIZE_TABLE = 0x02;
    /// @dev Header flag: the quote carries a retail delta, at 1e18 like `delta`, in the `ext` word
    /// after the wide `mid` and the size table, whichever of them it has. Retail flow fills at it
    /// in place of `delta`; without it, retail flow fills at `delta`.
    uint256 constant FLAG_RETAIL_DELTA = 0x04;
    /// @dev Header flag, only beside `FLAG_SIZE_TABLE`: the quote carries a second size table, in
    /// `ext` after the words of every lower flag, for takers selling token1. The first table then
    /// prices only takers selling token0.
    uint256 constant FLAG_ASYM_TABLE = 0x08;
    /// @dev Every flag this implementation understands. An update with any other bit reverts,
    /// so a feature this implementation cannot price is never stored.
    uint256 constant SUPPORTED_FLAGS = FLAG_WIDE_MID | FLAG_SIZE_TABLE | FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE;
    /// @dev The width of each amount in a `fills` word.
    uint256 constant FILL_MASK = (1 << 104) - 1;

    TokenPair[] public tokenPairs;

    /// @dev The vault each pair fills from, by pair key, and the registry of pairs in one: a pair
    /// is registered exactly when its vault is nonzero. `_addPair` sets it, `removePair` clears
    /// it, and `setPairVault` never writes zero.
    mapping(uint256 pairKey => address) public pairVaults;
    /// @dev Where an instance created before the in-contract oracle kept the registry it read
    /// prices from. Nothing reads or writes it any more; it stays declared so the slot is not
    /// reused: an upgraded instance still holds that registry's address here.
    address private __DEPRECATED_oracle;
    /// @dev Accounts besides the owner that can `pause`, and nothing else. Not enumerable: the
    /// `PauserAdded` / `PauserRemoved` logs are the list.
    mapping(address account => bool) public isPauser;
    /// @inheritdoc IPropAMMOracle
    /// @dev The accounts allowed to push quotes, for every pair the instance lists. Declared after
    /// `isPauser` so an upgraded instance's pausers keep their slot and never read as updaters.
    mapping(address account => bool) public override isUpdater;
    /// @dev Each pair's last stored quote, by pair key.
    mapping(uint256 pairKey => PairQuote) internal pairQuotes;
    /// @notice Per vault and token it pays out, what the block's fills priced under a size table
    /// add up to, on every pair the vault fills: bits 0..103 their worth at mid in that token,
    /// bits 104..207 the vault's balance of it at the first of them, bits 208..255 the block's
    /// number. A word from another block reads as nothing filled. Fills on a pair without a table
    /// add nothing.
    mapping(address vault => mapping(address token => uint256)) public fills;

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
    /// list updaters and pairs. Logs an `UpdaterAuthorized` per updater and a `PairAdded` per
    /// pair, as `addUpdater` and `addPair` would.
    /// @param owner The account that will own the instance.
    /// @param updaters The accounts allowed to push quotes, for every pair. May be empty, for
    /// updaters added later with `addUpdater`.
    /// @param pairs The token pairs the instance starts out supporting, each with its vault.
    function initialize(address owner, address[] calldata updaters, PairConfig[] calldata pairs) external initializer {
        __Ownable2Step_init();
        __Ownable_init(owner);
        __Pausable_init();
        for (uint256 i = 0; i < updaters.length; i++) {
            _addUpdater(updaters[i]);
        }
        for (uint256 i = 0; i < pairs.length; i++) {
            _addPair(pairs[i].token0, pairs[i].token1, pairs[i].vault);
        }
    }

    /// @inheritdoc IPropAMM
    /// @dev True when `quote` has what it needs to price the pair: the instance is not paused, the
    /// pair is listed, it has a quote for this block, and the vault holds some `tokenOut`. So it is
    /// per direction: a vault holding one side only is active one way. The quote needs no checks
    /// here: `update` refuses one `_quoteOf` could not price from before storing it.
    ///
    /// Never reverts. `IPropAMM` offers this as the probe a router can make before
    /// it pays for a quote, and an off-chain caller may ask it of several instances in one
    /// batch; a revert would take the probe down, and the batch with it. So the token is asked
    /// with a low-level call and its answer read only once it is long enough: a token without
    /// code, one that reverts and one whose answer is malformed all read as an empty vault. A
    /// token answering megabytes can still exhaust the gas.
    ///
    /// It is not told the swap's size and sizes nothing: a vault holding a wei reads as active,
    /// and the allowance is not read. `quote` and `quoteFillable` answer for an amount. Two
    /// things `quote` reverts on are left to it as well: a token whose `decimals()` has stopped
    /// answering since it was listed, and a wide `mid` too large to scale by a token's decimals
    /// (`update` makes no external call, so it cannot read them).
    function isActive(address tokenIn, address tokenOut) external view override returns (bool active) {
        if (paused()) return false;
        uint256 pairKey = _pairKey(tokenIn, tokenOut);
        address vault = pairVaults[pairKey];
        // The zero address holds a balance of most tokens, so the balance check below would not
        // turn an unlisted pair away.
        if (vault == address(0)) return false;
        if (pairQuotes[pairKey].header >> 200 != _thisBlock()) return false;

        // An empty vault fills nothing. Any balance will do: sizing is `quoteFillable`'s job.
        (bool ok, bytes memory ret) = tokenOut.staticcall(abi.encodeCall(IERC20.balanceOf, (vault)));
        return ok && ret.length >= 32 && abi.decode(ret, (uint256)) != 0;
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
    /// quote's retail delta in place of `delta` (see `_quoteOf`), spends the attestation's
    /// nonce and logs a `RetailFill`. Everything else about it is the
    /// same swap: the same push payment, the same checks and the same `Swapped`. An attestation
    /// that does not make the swap retail, or a quote with no retail delta, is no error: the
    /// swap fills at `delta` and no nonce is spent. `minAmountOut` is what stands between the
    /// taker and a price it did not expect.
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
        // With no retail delta published there is no retail price to give: the attestation is kept.
        if (uint8(pairQuotes[_pairKey(tokenIn, tokenOut)].header >> 192) & FLAG_RETAIL_DELTA == 0) return false;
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
            // At most the amount requested, even if the vault received more during the transfer.
            amountIn = Math.min(amountIn, IERC20(tokenIn).balanceOf(vault) - held);
        }

        Pricing memory p = _pricing(tokenIn, tokenOut, retail);
        uint256 realAmountOut = _amountOut(p, tokenOut, amountIn);
        require(realAmountOut != 0, ZeroAmountOut());
        require(realAmountOut >= minAmountOut, InsufficientOutput(minAmountOut, realAmountOut));
        // Counted before the output leaves, so the block's next fill continues the table from
        // where this one stopped.
        if (p.table.length != 0) _recordFill(p, amountIn);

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
    /// Under a size table the fill is found by walking its rows (`SizeTable.fillable`) from where
    /// the block's earlier fills of tokenOut from the vault left off; without one, by the closed
    /// form in `_midCap`.
    ///
    /// Reverts wherever `quote` does for any reason but size (paused, unlisted pair, stale or
    /// no quote for this block, empty vault), and for a `delta` so close to one that even the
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
        if (p.table.length == 0) {
            fillableAmountIn = _mostWorth(p, amountIn, _midCap(p, capacity));
        } else {
            (uint256 cap, uint256 per) = SizeTable.fillable(p.table, p.delta, p.filled, p.ref, capacity);
            // A fill counts for its worth rounded up, so the count holds a worth of at most
            // `FILL_MASK - filled`, a fraction past it included.
            fillableAmountIn =
                Math.min(_mostPaying(p, amountIn, cap, per), _mostWorth(p, amountIn, FILL_MASK - p.filled));
        }
        amountOut = _amountOut(p, tokenOut, fillableAmountIn);
        if (amountOut == 0) fillableAmountIn = 0;
    }

    /// @notice ERC-165. `PropAMMRouter` checks for `IPropAMMFillable` here before pricing this
    /// instance through `quoteFillable`. `IPropAMMPullPayment` is reported for callers that pay
    /// through `swapPull`, and `IPropAMM` for off-chain discovery. `IPropAMMOracle` is not: every
    /// PropAMM stores its own quotes, so there is nothing to detect.
    function supportsInterface(bytes4 interfaceId) public view override returns (bool) {
        return interfaceId == type(IPropAMMFillable).interfaceId || interfaceId == type(IPropAMM).interfaceId
            || interfaceId == type(IPropAMMPullPayment).interfaceId || super.supportsInterface(interfaceId);
    }

    //------------------------------
    // Quotes
    //------------------------------

    /// @inheritdoc IPropAMMOracle
    /// @dev Reverts unless `msg.sender` is an updater, `header` names this block and
    /// `block.timestamp <= maxTs`, and the quote is one `_quoteOf` can price from (see `_store`).
    /// Checking both the block and the time: on a missed slot the next block keeps the number
    /// the quote was signed for, twelve seconds later, and on chains where several blocks share
    /// a timestamp only the number tells them apart. Makes no external call and logs nothing.
    ///
    /// A quote for a pair the instance does not list is stored and never priced: `quote` and
    /// `isActive` turn an unlisted pair away before reading its quote, and listing the pair
    /// clears it. Checking the listing here would cost a storage read per quote to protect
    /// against the updater, which is trusted with every pair's price anyway.
    function update(uint256 pairKey, uint256 header, uint64 maxTs, uint256[] calldata ext, bytes calldata)
        external
        override
    {
        require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender));
        require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));
        uint256 used = _store(pairKey, header, ext, 0);
        require(used == ext.length, InvalidExtLength(used, ext.length));
    }

    /// @inheritdoc IPropAMMOracle
    /// @dev `update` for several pairs in one transaction, checked as `update` checks each, and
    /// atomic: one quote it would refuse reverts the batch, so storage never holds part of one.
    /// The caller is checked once for the whole batch. A pair listed twice keeps its last quote.
    function updateMany(
        uint256[] calldata pairKeys,
        uint256[] calldata headers,
        uint64 maxTs,
        uint256[] calldata ext,
        bytes calldata
    ) external override {
        require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender));
        require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));
        uint256 count = pairKeys.length;
        require(count != 0 && headers.length == count, InvalidBatch(count, headers.length));
        uint256 used = 0;
        for (uint256 i = 0; i < count; i++) {
            used = _store(pairKeys[i], headers[i], ext, used);
        }
        require(used == ext.length, InvalidExtLength(used, ext.length));
    }

    /// @inheritdoc IPropAMMOracle
    function latestQuote(uint256 pairKey) external view override returns (uint256 header, uint256[] memory ext) {
        PairQuote storage q = pairQuotes[pairKey];
        header = q.header;
        // `ext` ends with side 1's table, or with the retail delta when there is no second table.
        (uint256 offset, uint256 words,) = _tableSpan(q, header, 1);
        bool retailLast = uint8(header >> 192) & (FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE) == FLAG_RETAIL_DELTA;
        ext = new uint256[](offset + words + (retailLast ? 1 : 0));
        for (uint256 i = 0; i < ext.length; i++) {
            ext[i] = _ext(q, i);
        }
    }

    /// @notice Checks one quote and stores it, reading its `ext` words from `ext[cursor]` on.
    /// @dev Everything `_quoteOf` relies on is checked here, once, so a stored quote for this block
    /// is always one it can price from: the version, no flag this implementation cannot price, a
    /// `delta` below one, a nonzero `mid`, well-formed size tables whose last row's charge, with
    /// `delta`, stays below one, so every row pays at a positive rate (`SizeTable.check`), and a
    /// retail delta no greater than `delta`. A wide `mid` so large that `_pricing` overflows
    /// scaling it by a token's decimals is the exception: telling would take the tokens'
    /// `decimals()`, an external call. The header is stored as given, block number and version
    /// included, which is how `_quoteOf` tells this block's quote from an older one.
    /// @return The cursor past this quote's `ext` words.
    function _store(uint256 pairKey, uint256 header, uint256[] calldata ext, uint256 cursor)
        internal
        returns (uint256)
    {
        uint256 quotedBlock = header >> 208;
        require(quotedBlock == block.number, WrongBlock(quotedBlock, block.number));
        uint256 version = uint8(header >> 200);
        require(version == UPDATE_VERSION, UnsupportedUpdateVersion(version));
        uint256 flags = uint8(header >> 192);
        require(
            flags & ~SUPPORTED_FLAGS == 0 && (flags & FLAG_ASYM_TABLE == 0 || flags & FLAG_SIZE_TABLE != 0),
            UnsupportedUpdateFlags(flags)
        );
        uint256 delta = uint64(header >> 128);
        require(delta < SPREAD_SCALE, SpreadTooWide(delta));

        PairQuote storage q = pairQuotes[pairKey];
        uint256 first = cursor;
        if (flags & FLAG_WIDE_MID != 0) {
            require(uint128(header) == 0, InvalidHeader(header));
            require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));
            uint256 wideMid = ext[cursor];
            require(wideMid != 0, InvalidMid(pairKey));
            q.inlineExt[0] = wideMid;
            cursor++;
        } else {
            require(uint128(header) != 0, InvalidMid(pairKey));
        }
        if (flags & FLAG_SIZE_TABLE != 0) cursor = _storeTable(q, ext, cursor, cursor - first, delta);
        if (flags & FLAG_RETAIL_DELTA != 0) {
            require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));
            uint256 retailDelta = ext[cursor];
            require(retailDelta <= delta, RetailDeltaAboveDelta(retailDelta, delta));
            _setExt(q, cursor - first, retailDelta);
            cursor++;
        }
        if (flags & FLAG_ASYM_TABLE != 0) cursor = _storeTable(q, ext, cursor, cursor - first, delta);
        q.header = header;
        return cursor;
    }

    /// @notice Checks the size table at `ext[cursor]` and stores it from word `offset` of the quote's
    /// own `ext`.
    /// @return The cursor past the table.
    function _storeTable(PairQuote storage q, uint256[] calldata ext, uint256 cursor, uint256 offset, uint256 delta)
        internal
        returns (uint256)
    {
        require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));
        (uint256 n, uint256 words) = SizeTable.size(ext[cursor]);
        require(cursor + words <= ext.length, InvalidExtLength(cursor + words, ext.length));
        uint256 topCharge = SizeTable.check(ext[cursor:cursor + words], n);
        require(delta + topCharge < SPREAD_SCALE, SpreadTooWide(delta + topCharge));
        for (uint256 k = 0; k < words; k++) {
            _setExt(q, offset + k, ext[cursor + k]);
        }
        return cursor + words;
    }

    /// @notice The size table a stored quote prices `side` with (0: takers selling token0), empty
    /// when its header has none.
    function _tableOf(PairQuote storage q, uint256 header, uint256 side)
        internal
        view
        returns (uint256[] memory table)
    {
        if (uint8(header >> 192) & FLAG_SIZE_TABLE == 0) return table;
        (uint256 offset, uint256 words, uint256 first) = _tableSpan(q, header, side);
        table = new uint256[](words);
        table[0] = first;
        for (uint256 k = 1; k < words; k++) {
            table[k] = _ext(q, offset + k);
        }
    }

    /// @notice Where the table that prices `side` starts in a stored quote's `ext`, the words it
    /// takes and its first word: the first table, or under `FLAG_ASYM_TABLE` for side 1 the
    /// second, which follows the first's words and the retail delta if there is one. No words when
    /// the header carries no table, and then `offset` is where one would start.
    function _tableSpan(PairQuote storage q, uint256 header, uint256 side)
        internal
        view
        returns (uint256 offset, uint256 words, uint256 first)
    {
        uint256 flags = uint8(header >> 192);
        offset = flags & FLAG_WIDE_MID;
        if (flags & FLAG_SIZE_TABLE == 0) return (offset, 0, 0);
        first = _ext(q, offset);
        (, words) = SizeTable.size(first);
        if (side == 1 && flags & FLAG_ASYM_TABLE != 0) {
            offset += words;
            if (flags & FLAG_RETAIL_DELTA != 0) offset++;
            first = _ext(q, offset);
            (, words) = SizeTable.size(first);
        }
    }

    /// @notice Word `i` of a stored quote's `ext`.
    function _ext(PairQuote storage q, uint256 i) internal view returns (uint256) {
        return i < 4 ? q.inlineExt[i] : q.overflowExt[i];
    }

    function _setExt(PairQuote storage q, uint256 i, uint256 word) internal {
        if (i < 4) q.inlineExt[i] = word;
        else q.overflowExt[i] = word;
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

    /// @notice The key of an already-sorted pair: the key of `pairVaults` and of the pair's quote.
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

    /// @notice Reads what pricing a fill on a pair, in one direction, needs: the pair's vault and
    /// its tokenOut balance, the quote's `delta`, and `mid` folded together with both tokens'
    /// decimals into one tokenIn-to-tokenOut conversion.
    /// @dev Kept apart from `_amountOut` so `quoteFillable` can price two sizes off one read.
    ///
    /// With a size table it also reads the table and the vault's count of tokenOut in `fills`,
    /// which a count from another block leaves at nothing filled, against the balance now.
    ///
    /// Both tokens' `decimals()` are read on every call rather than stored at listing, so a
    /// token that changes its decimals and rescales its balances to match is still priced
    /// correctly. A token that reports decimals its balances do not follow is priced wrong by
    /// the matching power of ten. Nothing here can tell the two apart: listing a token means
    /// trusting it, its `decimals()` included.
    function _pricing(address tokenIn, address tokenOut, bool retail) internal view returns (Pricing memory p) {
        (p.vault, p.pairKey) = _vaultFor(tokenIn, tokenOut);
        uint256 mid;
        (p.delta, mid, p.table) = _quoteOf(p.pairKey, tokenIn < tokenOut ? 0 : 1, retail);

        uint256 decimalsMultiplierIn = 10 ** IERC20Metadata(tokenIn).decimals();
        uint256 decimalsMultiplierOut = 10 ** IERC20Metadata(tokenOut).decimals();

        p.vaultBalance = IERC20(tokenOut).balanceOf(p.vault);
        require(p.vaultBalance != 0, EmptyVault(tokenOut));
        if (p.table.length != 0) {
            require(p.vaultBalance <= FILL_MASK, FilledOverflow(p.vaultBalance));
            p.tokenOut = tokenOut;
            uint256 f = fills[p.vault][tokenOut];
            // A word `_recordFill` wrote is never zero, since its balance is not; an unwritten
            // one is, and would otherwise pass for block zero's.
            if (f >> 208 == block.number && f != 0) {
                p.filled = f & FILL_MASK;
                p.ref = (f >> 104) & FILL_MASK;
            } else {
                p.ref = p.vaultBalance;
            }
        }

        // `mid` prices one whole token0 in whole token1, so selling token0 multiplies by it and
        // buying token0 divides by it.
        (p.midNum, p.midDen) = tokenIn < tokenOut
            ? (mid * decimalsMultiplierOut, PRICE_SCALE * decimalsMultiplierIn)
            : (PRICE_SCALE * decimalsMultiplierOut, mid * decimalsMultiplierIn);
    }

    /// @notice The pair's `delta`, `mid` and the size table for `side` (empty for none) for this
    /// block, from its quote. For `retail` flow, the quote's retail delta in place of `delta` when
    /// it carries one.
    /// @dev A price is good for one block: the quote is fresh when its header names this block.
    /// `update` checked the rest before storing it, so it is read with no further checks, at one
    /// storage read (two for a wide `mid`), plus one per word of the side's size table, one more
    /// for side 1 under `FLAG_ASYM_TABLE`, to find where its table starts, and one for a retail
    /// read of a retail delta. Reverts `StaleQuote` otherwise, naming the block the last quote was
    /// for.
    function _quoteOf(uint256 pairKey, uint256 side, bool retail)
        internal
        view
        returns (uint256 delta, uint256 mid, uint256[] memory table)
    {
        PairQuote storage q = pairQuotes[pairKey];
        uint256 header = q.header;
        require(header >> 200 == _thisBlock(), StaleQuote(pairKey, header >> 208));
        delta = uint64(header >> 128);
        mid = uint8(header >> 192) & FLAG_WIDE_MID != 0 ? q.inlineExt[0] : uint256(uint128(header));
        table = _tableOf(q, header, side);
        if (retail && uint8(header >> 192) & FLAG_RETAIL_DELTA != 0) {
            // The retail delta follows the first table, whichever side is priced.
            (uint256 offset, uint256 words,) = _tableSpan(q, header, 0);
            delta = _ext(q, offset + words);
        }
    }

    /// @notice The top 56 bits of a header `update` stored in this block: its block number and
    /// version. Compared whole, so an unwritten header (all zero) is never fresh, not even at
    /// block zero.
    function _thisBlock() internal view returns (uint256) {
        return (block.number << 8) | UPDATE_VERSION;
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
        // Under a size table the spread is the charge of the row the fill ends in, and `refund`
        // gives back what the rows before it charge less, on their whole units.
        uint256 spread = p.delta;
        uint256 refund;
        if (p.table.length != 0) {
            uint256 counted = _counted(p, amountIn);
            require(p.filled + counted <= FILL_MASK, FilledOverflow(p.filled + counted));
            uint256 marginal;
            (marginal, refund) = SizeTable.charge(p.table, p.ref, p.filled, counted);
            spread += marginal;
        } else {
            spread += _priceImpact(midAmountOut, p.vaultBalance);
        }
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
        // A size table's `refund / S` is exact too, so the sum is floored once.
        uint256 c = SPREAD_SCALE - spread;
        uint256 rem = mulmod(amountIn, p.midNum, p.midDen);
        amountOut = Math.mulDiv(midAmountOut, c, SPREAD_SCALE)
            + (mulmod(midAmountOut, c, SPREAD_SCALE) + refund + Math.mulDiv(rem, c, p.midDen)) / SPREAD_SCALE;

        require(amountOut <= p.vaultBalance, InsufficientVaultBalance(tokenOut, amountOut, p.vaultBalance));
    }

    /// @notice `amountIn`, or the most tokenIn below it, worth at most `cap` units of tokenOut at
    /// mid, compared exactly however large the order.
    function _mostWorth(Pricing memory p, uint256 amountIn, uint256 cap) internal pure returns (uint256) {
        (uint256 inHigh, uint256 inLow) = Math.mul512(amountIn, p.midNum);
        (uint256 capHigh, uint256 capLow) = Math.mul512(cap, p.midDen);
        if (inHigh < capHigh || (inHigh == capHigh && inLow <= capLow)) return amountIn;
        // Below `amountIn`, so it fits a word.
        return Math.mulDiv(cap, p.midDen, p.midNum);
    }

    /// @notice `amountIn`, or the most tokenIn below it, whose worth at mid `x` has
    /// `floor(x * per) <= cap` (see `SizeTable.fillable`), compared exactly however large the
    /// order. That is `x * per < cap + 1`, so the most is
    /// `ceil((cap + 1) * midDen / (midNum * per)) - 1`.
    function _mostPaying(Pricing memory p, uint256 amountIn, uint256 cap, uint256 per) internal pure returns (uint256) {
        (uint256 high,) = Math.mul512(amountIn, p.midNum);
        if (high < p.midDen) {
            uint256 whole = Math.mulDiv(amountIn, p.midNum, p.midDen);
            // `cap` is below 2^165 and `per` at most SCALE, so past `whole <= cap` nothing
            // overflows.
            if (whole <= cap && whole * per + Math.mulDiv(mulmod(amountIn, p.midNum, p.midDen), per, p.midDen) <= cap) {
                return amountIn;
            }
        }
        // Below `amountIn` from here, so it fits a word.
        (uint256 wide, uint256 den) = Math.mul512(p.midNum, per);
        if (wide == 0) return Math.mulDiv(cap + 1, p.midDen, den, Math.Rounding.Ceil) - 1;
        // `midNum * per` past a word puts `(cap + 1) * midDen / midNum` below 2^225, and the
        // ceiling of a ceiling divided again is the ceiling of the whole.
        return Math.ceilDiv(Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil), per) - 1;
    }

    /// @notice What a fill of `amountIn` counts for in the vault's count of tokenOut: its worth at
    /// mid, rounded up to a whole unit, so fills split finer never count for less.
    function _counted(Pricing memory p, uint256 amountIn) internal pure returns (uint256) {
        return Math.mulDiv(amountIn, p.midNum, p.midDen, Math.Rounding.Ceil);
    }

    /// @notice Adds a fill to the vault's count of tokenOut for this block. `_amountOut` refused a count
    /// past `FILL_MASK`.
    function _recordFill(Pricing memory p, uint256 amountIn) internal {
        fills[p.vault][p.tokenOut] = (block.number << 208) | (p.ref << 104) | (p.filled + _counted(p, amountIn));
    }

    /// @notice Prices the impact a fill has, on top of the oracle's spread, when the quote carries
    /// no size table.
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
    function _addPair(address tokenX, address tokenY, address vault)
        internal
        returns (address token0, address token1, uint256 pairKey)
    {
        (token0, token1) = _sortTokens(tokenX, tokenY);
        require(token0 != token1, IdenticalTokens(token0));
        require(vault != address(0), NoVault(token0, token1));
        require(token0.code.length > 0, NotAToken(token0));
        require(token1.code.length > 0, NotAToken(token1));
        uint8 decimals0 = IERC20Metadata(token0).decimals();
        require(decimals0 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token0, decimals0));
        uint8 decimals1 = IERC20Metadata(token1).decimals();
        require(decimals1 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token1, decimals1));

        pairKey = _keyOf(token0, token1);
        require(pairVaults[pairKey] == address(0), PairAlreadyExists(token0, token1));

        // A quote stored while the pair was not listed, earlier in this block, must not price
        // the pair once it is.
        delete pairQuotes[pairKey].header;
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
    /// on, and an event for a removal that did not happen would be a lie. Its quote is never priced
    /// from while it is unlisted, though `latestQuote` still returns it and an updater can still
    /// replace it; listing the pair again clears it (see `_addPair`).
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

    /// @notice Authorizes `updater` to push quotes for every pair the instance lists.
    /// @dev Reverts `NoUpdater` for the zero address and `UpdaterAlreadyAuthorized` for an account
    /// that already is one, so every `UpdaterAuthorized` records a real change. Rotate a key with
    /// no gap: add the new one, switch the updater to it, remove the old one.
    function addUpdater(address updater) external onlyOwner {
        _addUpdater(updater);
    }

    /// @notice Revokes `updater`.
    /// @dev Reverts `UpdaterNotAuthorized` for an account that is not one. The quotes it landed
    /// in this block stay: revoking stops its next update, not its last. `pause` stops a bad
    /// quote from pricing within the block.
    function removeUpdater(address updater) external onlyOwner {
        require(isUpdater[updater], UpdaterNotAuthorized(updater));
        isUpdater[updater] = false;
        emit UpdaterRevoked(updater);
    }

    /// @notice Authorizes an updater. Shared by `addUpdater` and `initialize`, so an updater listed
    /// at creation is checked and logged like one added later.
    function _addUpdater(address updater) internal {
        require(updater != address(0), NoUpdater());
        require(!isUpdater[updater], UpdaterAlreadyAuthorized(updater));
        isUpdater[updater] = true;
        emit UpdaterAuthorized(updater);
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
    /// which account: one that lied could name any retail signer. All it has to have is
    /// `attestation()`: with a contract that lacks it, every swap fills at `delta`. Reverts for a
    /// nonzero address with no code, and for the one already set, so every event records a real
    /// change.
    function setFacilitator(address facilitator) external onlyOwner {
        RetailStorage storage $ = _retail();
        require(facilitator == address(0) || facilitator.code.length != 0, InvalidFacilitator(facilitator));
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
