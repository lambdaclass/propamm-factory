// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Test, Vm} from "forge-std/Test.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IERC20Errors} from "@openzeppelin/contracts/interfaces/draft-IERC6093.sol";
import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {OwnableUpgradeable} from "@openzeppelin/contracts-upgradeable/access/OwnableUpgradeable.sol";
import {PausableUpgradeable} from "@openzeppelin/contracts-upgradeable/utils/PausableUpgradeable.sol";
import {ReentrancyGuardTransient} from "@openzeppelin/contracts/utils/ReentrancyGuardTransient.sol";
import {
    PropAMM,
    InvalidRetailSigner,
    RetailSignerAlreadyAdded,
    NotRetailSigner,
    InvalidFacilitator,
    FacilitatorUnchanged,
    RetailDeltaAboveDelta,
    InvalidExtLength,
    InsufficientOutput
} from "../src/PropAMM.sol";
import {Ownable} from "@openzeppelin/contracts/access/Ownable.sol";
import {
    Facilitator,
    NoAttestation,
    InvalidTrustedSigner,
    TrustedSignerAlreadyAdded,
    NotTrustedSigner
} from "../src/Facilitator.sol";
import {IFacilitator} from "../src/interfaces/IFacilitator.sol";
import {IPropAMM} from "../src/interfaces/IPropAMM.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {ReentrantToken} from "./mocks/ReentrantToken.sol";
import {Quotes} from "./utils/Quotes.sol";

/// Stands where a propAMM would and writes down what its caller answers `attestation()` while
/// it is being called, and what it had been paid by then.
contract ProbeAMM {
    bool public attested;
    address public account;
    address public signer;
    uint256 public nonce;
    bytes32 public label;
    bool public trusted;
    address public attestedIn;
    address public attestedOut;
    uint256 public maxAmountIn;
    uint256 public held;

    function swap(address tokenIn, address, uint256, uint256, address, uint256) external returns (uint256) {
        held = IERC20(tokenIn).balanceOf(address(this));
        _ask();
        return 42;
    }

    function quote(address, address, uint256) external returns (uint256) {
        _ask();
        return 7;
    }

    function quoteFillable(address, address, uint256) external returns (uint256, uint256) {
        _ask();
        return (5, 6);
    }

    function _ask() internal {
        try IFacilitator(msg.sender).attestation() returns (
            address a, address s, uint256 n, bytes32 l, bool t, address i, address o, uint256 m
        ) {
            (attested, account, signer, nonce, label) = (true, a, s, n, l);
            (trusted, attestedIn, attestedOut, maxAmountIn) = (t, i, o, m);
        } catch {
            attested = false;
        }
    }
}

/// A caller a PropAMM can be told to believe, that answers `attestation()` with whatever the
/// test gives it: what a Facilitator's answer is trusted for, and what a broken one reads as.
contract StubFacilitator {
    bytes answer;
    bool fail;

    function set(bytes calldata answer_, bool fail_) external {
        (answer, fail) = (answer_, fail_);
    }

    function swap(PropAMM amm, address tokenIn, address tokenOut, uint256 amountIn, address recipient)
        external
        returns (uint256)
    {
        return amm.swap(tokenIn, tokenOut, amountIn, 0, recipient, block.timestamp);
    }

    function quote(PropAMM amm, address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256) {
        return amm.quote(tokenIn, tokenOut, amountIn);
    }

    /// Answers with `answer`, or reverts with it: a revert that carries what an attestation
    /// would is still a revert.
    fallback() external {
        bytes memory a = answer;
        bool failing = fail;
        assembly ("memory-safe") {
            if failing { revert(add(a, 0x20), mload(a)) }
            return(add(a, 0x20), mload(a))
        }
    }
}

/// Stands where the router would: quotes and swaps on the one propAMM it knows, as its caller,
/// pulling the input from its own caller and pushing it to the propAMM. `payTo` makes it send
/// the output somewhere other than where it was asked to, as a router that cheats would.
/// `shortBy` makes it pull and sell less than it was asked to.
contract MockRouter {
    PropAMM immutable amm;
    address public payTo;
    uint256 public shortBy;

    constructor(PropAMM amm_) {
        amm = amm_;
    }

    function setPayTo(address payTo_) external {
        payTo = payTo_;
    }

    function setShortBy(uint256 shortBy_) external {
        shortBy = shortBy_;
    }

    function quoteV1(address tokenIn, address tokenOut, uint256 amount) external view returns (uint256, address) {
        return (amm.quote(tokenIn, tokenOut, amount), address(amm));
    }

    function swapV1(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline
    ) external payable returns (uint256, address) {
        return _swap(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);
    }

    function quoteVenueV1(address venue, address tokenIn, address tokenOut, uint256 amount)
        external
        view
        returns (uint256, address)
    {
        require(venue == address(amm));
        return (amm.quote(tokenIn, tokenOut, amount), venue);
    }

    function swapViaVenueV1(
        address venue,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline
    ) external payable returns (uint256, address) {
        require(venue == address(amm));
        return _swap(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);
    }

    function _swap(
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        uint256 amountOutMin,
        address recipient,
        uint256 deadline
    ) internal returns (uint256, address) {
        uint256 pulled = amountIn - shortBy;
        IERC20(tokenIn).transferFrom(msg.sender, address(amm), pulled);
        address to = payTo == address(0) ? recipient : payTo;
        return (amm.swap(tokenIn, tokenOut, pulled, amountOutMin, to, deadline), address(amm));
    }
}

/// Retail flow: an update that carries a retail delta, the Facilitator that checks a venue's
/// attestation against the swap it comes with, and the PropAMM that asks the Facilitator and
/// prices by the answer. One WETH/USDT pair, a vault holding both.
contract PropAMMRetailTest is Quotes {
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2; // token0
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7; // token1
    uint256 constant MID = 1600e18;
    /// 5 bp for everyone, 2 bp for retail.
    uint256 constant DELTA = 5e14;
    uint256 constant RETAIL = 2e14;
    uint256 constant VAULT_USDT = 64_000_000e6;
    bytes32 constant LABEL = "mobile app";
    bytes32 constant TYPEHASH = keccak256(
        "RetailAttestation(address account,address tokenIn,address tokenOut,uint256 maxAmountIn,uint256 expiry,uint256 nonce,bytes32 label)"
    );

    address owner = makeAddr("owner");
    address updater = makeAddr("updater");
    address facOwner = makeAddr("facilitator owner");
    address vault = makeAddr("vault");
    address recipient = makeAddr("recipient");
    address user = makeAddr("user");
    address stranger = makeAddr("stranger");

    uint256 signerKey;
    address signer;

    PropAMM amm;
    Facilitator fac;

    function setUp() public {
        vm.warp(1_800_000_000);
        vm.etch(WETH, address(new MockToken()).code);
        MockToken(WETH).setDecimals(18);
        vm.etch(USDT, address(new MockToken()).code);
        MockToken(USDT).setDecimals(6);

        amm = _deploy();
        MockToken(USDT).mint(vault, VAULT_USDT);
        MockToken(WETH).mint(vault, 40_000e18);

        fac = new Facilitator(facOwner);
        (signer, signerKey) = makeAddrAndKey("venue");
        vm.startPrank(owner);
        amm.addRetailSigner(signer);
        amm.setFacilitator(address(fac));
        vm.stopPrank();

        _publish(DELTA, RETAIL);
    }

    function _deploy() internal returns (PropAMM instance) {
        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](1);
        pairs[0] = PropAMM.PairConfig({token0: WETH, token1: USDT, vault: vault});
        instance = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, _only(updater), pairs))
                )
            )
        );
        vm.startPrank(vault);
        MockToken(USDT).approve(address(instance), type(uint256).max);
        MockToken(WETH).approve(address(instance), type(uint256).max);
        vm.stopPrank();
    }

    /// This block's quote for the pair, with a retail delta.
    function _publish(uint256 delta, uint256 retail) internal {
        _pushRetailQuote(amm, updater, WETH, USDT, delta, retail, MID);
    }

    /// This block's quote for the pair, with no retail delta.
    function _publishWithoutRetail(uint256 delta) internal {
        _pushQuote(amm, updater, WETH, USDT, delta, MID);
    }

    /// The expected output of `weth` whole WETH at `spread`.
    function _usdt(uint256 weth, uint256 spread) internal pure returns (uint256) {
        return weth * 1600e6 * (1e18 - spread) / 1e18;
    }

    /// The fixed impact the contract charges `weth` whole WETH: 1 bp of its share of the vault.
    function _impact(uint256 weth) internal pure returns (uint256) {
        return 1e14 * weth * 1600e6 / VAULT_USDT;
    }

    function _attestation(address account, uint256 nonce)
        internal
        view
        returns (IFacilitator.RetailAttestation memory)
    {
        return IFacilitator.RetailAttestation({
            account: account,
            tokenIn: WETH,
            tokenOut: USDT,
            maxAmountIn: 10e18,
            expiry: block.timestamp + 30,
            nonce: nonce,
            label: LABEL
        });
    }

    /// The EIP-712 domain of a Facilitator, worked out here and not asked of it.
    function _domain(address facilitator) internal view returns (bytes32) {
        return keccak256(
            abi.encode(
                keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"),
                keccak256("Facilitator"),
                keccak256("1"),
                block.chainid,
                facilitator
            )
        );
    }

    function _sign(uint256 key, address facilitator, IFacilitator.RetailAttestation memory a)
        internal
        view
        returns (bytes memory)
    {
        bytes32 structHash = keccak256(
            abi.encode(TYPEHASH, a.account, a.tokenIn, a.tokenOut, a.maxAmountIn, a.expiry, a.nonce, a.label)
        );
        (uint8 v, bytes32 r, bytes32 s) =
            vm.sign(key, keccak256(abi.encodePacked("\x19\x01", _domain(facilitator), structHash)));
        return abi.encodePacked(r, s, v);
    }

    function _sign(IFacilitator.RetailAttestation memory a) internal view returns (bytes memory) {
        return _sign(signerKey, address(fac), a);
    }

    /// `caller` selling `amountIn` WETH through the Facilitator, the output going to `to`.
    function _swap(
        address caller,
        address to,
        uint256 amountIn,
        IFacilitator.RetailAttestation memory a,
        bytes memory signature
    ) internal returns (uint256) {
        MockToken(WETH).mint(caller, amountIn);
        vm.prank(caller);
        MockToken(WETH).approve(address(fac), amountIn);
        vm.prank(caller);
        return fac.swap(address(amm), WETH, USDT, amountIn, 0, to, block.timestamp, a, signature);
    }

    /// The same swap, required to have filled as retail flow: above what anyone else is quoted,
    /// with the nonce spent.
    function _retail(
        address caller,
        address to,
        uint256 amountIn,
        IFacilitator.RetailAttestation memory a,
        bytes memory signature
    ) internal returns (uint256 out) {
        uint256 plain = amm.quote(WETH, USDT, amountIn);
        out = _swap(caller, to, amountIn, a, signature);
        assertGt(out, plain, "filled at delta");
    }

    /// The user's own swap under their own attestation: the plain case.
    function _retail(uint256 amountIn, IFacilitator.RetailAttestation memory a) internal returns (uint256) {
        return _retail(user, recipient, amountIn, a, _sign(a));
    }

    /// The same swap, required to have filled like anyone else's: at what `quote` says, with
    /// the attestation's nonce as it was.
    function _plain(
        address caller,
        address to,
        uint256 amountIn,
        IFacilitator.RetailAttestation memory a,
        bytes memory signature
    ) internal returns (uint256 out) {
        uint256 plain = amm.quote(WETH, USDT, amountIn);
        bool spent = amm.retailNonceUsed(signer, a.nonce);
        vm.recordLogs();
        out = _swap(caller, to, amountIn, a, signature);
        assertEq(out, plain, "filled at the retail delta");
        assertEq(amm.retailNonceUsed(signer, a.nonce), spent, "spent the nonce");
        // One log from the PropAMM, its `Swapped`: no `RetailFill`.
        assertEq(_logsFrom(address(amm)), 1);
    }

    function _logsFrom(address emitter) internal returns (uint256 count) {
        Vm.Log[] memory logs = vm.getRecordedLogs();
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == emitter) count++;
        }
    }

    /// What a retail swap of `amountIn` would get: quoted through the Facilitator by the user,
    /// under an attestation of theirs.
    function _retailQuote(address tokenIn, address tokenOut, uint256 amountIn) internal returns (uint256) {
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(tokenIn, tokenOut, amountIn);
        vm.prank(user);
        return fac.quote(address(amm), tokenIn, tokenOut, amountIn, recipient, a, signature);
    }

    function _retailFillable(address tokenIn, address tokenOut, uint256 amountIn) internal returns (uint256, uint256) {
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(tokenIn, tokenOut, amountIn);
        vm.prank(user);
        return fac.quoteFillable(address(amm), tokenIn, tokenOut, amountIn, recipient, a, signature);
    }

    function _forQuote(address tokenIn, address tokenOut, uint256 amountIn)
        internal
        view
        returns (IFacilitator.RetailAttestation memory a, bytes memory signature)
    {
        a = _attestation(user, 999);
        (a.tokenIn, a.tokenOut, a.maxAmountIn) = (tokenIn, tokenOut, amountIn);
        signature = _sign(a);
    }

    // ------------------------------------------------------------------
    // The price
    // ------------------------------------------------------------------

    function test_retailQuotesAtTheRetailDeltaAndTheRestAtDelta() public {
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));
        assertEq(amm.quote(WETH, USDT, 4e18), _usdt(4, DELTA + _impact(4)));
        // The other direction too: 6,400 USDT buys 4 WETH at mid.
        assertEq(_retailQuote(USDT, WETH, 6_400e6), 4e18 * (1e18 - RETAIL - 1e10) / 1e18);
        assertEq(amm.quote(USDT, WETH, 6_400e6), 4e18 * (1e18 - DELTA - 1e10) / 1e18);
    }

    /// The quote the quote updater sends for block 24,000,000, `delta = 5 bp`, a retail delta of
    /// 2 bp and `mid = 1600`, byte for byte as `quote-updater/src/update.rs` encodes it, lands and
    /// prices retail at 2 bp.
    function test_theUpdatersRetailVectorLandsAndPrices() public {
        vm.roll(24_000_000);
        (uint256 header, uint256[] memory ext) = _quoteWithRetail(DELTA, RETAIL, MID);
        assertEq(header, 0x0000016e360001040001c6bf526340000000000000000056bc75e2d631000000);
        assertEq(ext.length, 1);
        assertEq(ext[0], 0xb5e620f48000);

        vm.prank(updater);
        amm.update(_keyOf(WETH, USDT), header, uint64(vm.getBlockTimestamp()), ext, "");
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));
        (uint256 storedHeader, uint256[] memory storedExt) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(storedHeader, header);
        assertEq(storedExt, ext);
    }

    function test_anUpdateWithoutARetailDeltaPricesRetailAtDelta() public {
        _publishWithoutRetail(DELTA);
        assertEq(_retailQuote(WETH, USDT, 4e18), amm.quote(WETH, USDT, 4e18));
        (uint256 fillable, uint256 out) = _retailFillable(WETH, USDT, 4e18);
        (uint256 plainFillable, uint256 plainOut) = amm.quoteFillable(WETH, USDT, 4e18);
        assertEq(fillable, plainFillable);
        assertEq(out, plainOut);
    }

    /// A swap under a quote with no retail delta fills like anyone else's and keeps the
    /// attestation, which is good once a retail delta is published.
    function test_aSwapWithoutARetailDeltaKeepsTheAttestation() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        _publishWithoutRetail(DELTA);
        _plain(user, recipient, 1e18, a, signature);
        assertFalse(amm.retailNonceUsed(signer, 0));

        _publish(DELTA, RETAIL);
        _retail(user, recipient, 1e18, a, signature);
        assertTrue(amm.retailNonceUsed(signer, 0));
    }

    /// The flag tells a retail delta of zero from none at all.
    function test_aRetailDeltaOfZeroIsOne() public {
        _publish(DELTA, 0);
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, _impact(4)));
    }

    /// The retail delta an earlier quote stored is not read once a quote without the flag
    /// replaces it.
    function test_aStoredRetailDeltaIsNotReadWithoutTheFlag() public {
        _publishWithoutRetail(DELTA);
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, DELTA + _impact(4)));
        (, uint256[] memory ext) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(ext.length, 0);
    }

    /// With a wide `mid`, the retail delta is the quote's second `ext` word, and retail prices
    /// from it exactly as from a quote whose `delta` it were.
    function test_aRetailDeltaFollowsAWideMid() public {
        uint256 wideMid = 1e40;
        _pushRetailQuote(amm, updater, WETH, USDT, DELTA, RETAIL, wideMid);
        (, uint256[] memory ext) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(ext.length, 2);
        assertEq(ext[0], wideMid);
        assertEq(ext[1], RETAIL);
        uint256 retail = _retailQuote(WETH, USDT, 1000);

        _pushQuote(amm, updater, WETH, USDT, RETAIL, wideMid);
        assertEq(retail, amm.quote(WETH, USDT, 1000));
    }

    // ------------------------------------------------------------------
    // Beside a size table: where each `ext` word is stored
    // ------------------------------------------------------------------

    /// Every mix of the three features, with tables of one to six words: each word of `ext` is
    /// stored at its own index, the first four in `inlineExt` and the rest in `overflowExt`, none
    /// over another, and both prices come from the right ones.
    function test_aRetailDeltaIsStoredAfterTheSizeTableAndNothingOverlaps() public {
        uint256[2] memory mids = [MID, uint256(type(uint128).max) + 1];
        uint256[5] memory rowCounts = [uint256(1), 6, 18, 24, 36];
        for (uint256 m = 0; m < mids.length; m++) {
            for (uint256 r = 0; r < rowCounts.length; r++) {
                _checkLayout(mids[m], _rows(rowCounts[r]));
            }
        }
    }

    function _checkLayout(uint256 mid, uint256[] memory rows) internal {
        uint256 wide = mid > type(uint128).max ? 1 : 0;
        // About a tenth of the vault either way, so the fill spans the table's rows.
        uint256 amountIn = wide == 1 ? 18_000 : 4_000e18;

        // What each side should pay: the same table under `delta` alone, and under the retail
        // delta alone.
        _send(DELTA, mid, rows);
        uint256 plain = amm.quote(WETH, USDT, amountIn);
        _send(RETAIL, mid, rows);
        uint256 retail = amm.quote(WETH, USDT, amountIn);

        (uint256 header, uint256[] memory ext) = _quoteWithTableAndRetail(DELTA, RETAIL, mid, rows);
        uint256 tableWords = (rows.length + 5) / 6;
        assertEq(ext.length, wide + tableWords + 1);
        assertEq(ext[ext.length - 1], RETAIL);
        _send(header, ext);

        for (uint256 i = 0; i < ext.length; i++) {
            assertEq(_storedExt(i), ext[i], "stored word");
        }
        (uint256 storedHeader, uint256[] memory stored) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(storedHeader, header);
        assertEq(stored, ext);
        assertEq(amm.quote(WETH, USDT, amountIn), plain, "the rest");
        assertEq(_retailQuote(WETH, USDT, amountIn), retail, "retail");
    }

    /// With a table per side the retail delta sits between the two, whatever their lengths. Each
    /// side, retail or not, prices as from a quote carrying only its own table and its own spread.
    function test_aRetailDeltaSitsBetweenTheTablesPerSide() public {
        uint256[2] memory mids = [MID, uint256(type(uint128).max) + 1];
        uint256[4] memory rowCounts = [uint256(1), 7, 18, 24];
        for (uint256 m = 0; m < mids.length; m++) {
            for (uint256 i = 0; i < rowCounts.length; i++) {
                for (uint256 j = 0; j < rowCounts.length; j++) {
                    // The second table charges 3 bp more, so no row of one prices like the other's.
                    _checkLayoutBySide(mids[m], _rows(rowCounts[i]), _rows(rowCounts[j], 300));
                }
            }
        }
    }

    function _checkLayoutBySide(uint256 mid, uint256[] memory rows0, uint256[] memory rows1) internal {
        uint256 wide = mid > type(uint128).max ? 1 : 0;
        // About a tenth of the vault's USDT; at the wide `mid` its worth in WETH is a few wei.
        uint256 weth = wide == 1 ? 18_000 : 4_000e18;
        uint256 usdt = 6_400_000e6;

        _send(DELTA, mid, rows0);
        uint256 plain0 = amm.quote(WETH, USDT, weth);
        _send(RETAIL, mid, rows0);
        uint256 retail0 = amm.quote(WETH, USDT, weth);
        _send(DELTA, mid, rows1);
        uint256 plain1 = amm.quote(USDT, WETH, usdt);
        _send(RETAIL, mid, rows1);
        uint256 retail1 = amm.quote(USDT, WETH, usdt);
        assertGt(retail0, plain0);
        assertGt(retail1, plain1);

        (uint256 header, uint256[] memory ext) = _quoteWithTablesAndRetail(DELTA, RETAIL, mid, rows0, rows1);
        assertEq(ext[wide + (rows0.length + 5) / 6], RETAIL);
        _send(header, ext);

        for (uint256 i = 0; i < ext.length; i++) {
            assertEq(_storedExt(i), ext[i], "stored word");
        }
        (uint256 storedHeader, uint256[] memory stored) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(storedHeader, header);
        assertEq(stored, ext);
        assertEq(amm.quote(WETH, USDT, weth), plain0, "side 0, the rest");
        assertEq(_retailQuote(WETH, USDT, weth), retail0, "side 0, retail");
        assertEq(amm.quote(USDT, WETH, usdt), plain1, "side 1, the rest");
        assertEq(_retailQuote(USDT, WETH, usdt), retail1, "side 1, retail");
    }

    /// The retail delta moves when the table before it changes size. Each quote is read by its own
    /// flags, never by what an earlier one left behind.
    function test_aRetailDeltaIsReadFromItsNewPlaceWhenTheTableChanges() public {
        uint256[4] memory rowCounts = [uint256(30), 1, 12, 1];
        for (uint256 i = 0; i < rowCounts.length; i++) {
            uint256[] memory rows = _rows(rowCounts[i]);
            uint256 retailDelta = RETAIL + i;
            _send(retailDelta, MID, rows);
            uint256 expected = amm.quote(WETH, USDT, 4_000e18);
            (uint256 header, uint256[] memory ext) = _quoteWithTableAndRetail(DELTA, retailDelta, MID, rows);
            _send(header, ext);
            assertEq(_retailQuote(WETH, USDT, 4_000e18), expected);
        }

        // Without a table the retail delta is the first word again, over the table's old one.
        _publish(DELTA, RETAIL);
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));
        // With a table and no retail delta, retail pays `delta`, not a word left from before.
        _send(DELTA, MID, _rows(1));
        assertEq(_retailQuote(WETH, USDT, 4_000e18), amm.quote(WETH, USDT, 4_000e18));
    }

    /// In a batch each quote's words are stored by their place in that quote, not in the batch.
    function test_updateManyStoresEachQuotesWordsByTheirPlaceInThatQuote() public {
        (uint256 first, uint256[] memory firstExt) = _quoteWithTableAndRetail(DELTA, RETAIL, MID, _rows(30));
        (uint256 second, uint256[] memory secondExt) = _quoteWithTableAndRetail(DELTA, RETAIL + 1, MID, _rows(7));
        uint256[] memory pairKeys = new uint256[](2);
        uint256[] memory headers = new uint256[](2);
        // The first pair is not listed, which `update` stores all the same.
        (pairKeys[0], pairKeys[1]) = (1, _keyOf(WETH, USDT));
        (headers[0], headers[1]) = (first, second);
        uint256[] memory ext = new uint256[](firstExt.length + secondExt.length);
        for (uint256 i = 0; i < ext.length; i++) {
            ext[i] = i < firstExt.length ? firstExt[i] : secondExt[i - firstExt.length];
        }
        vm.prank(updater);
        amm.updateMany(pairKeys, headers, uint64(vm.getBlockTimestamp()), ext, "");

        (, uint256[] memory stored) = amm.latestQuote(1);
        assertEq(stored, firstExt);
        (, stored) = amm.latestQuote(_keyOf(WETH, USDT));
        assertEq(stored, secondExt);
    }

    /// Retail flow's state sits in its ERC-7201 namespace, clear of the numbered slots.
    function test_storage_retailSitsInItsNamespace() public {
        uint256 root = uint256(keccak256(abi.encode(uint256(keccak256("propamm.storage.Retail")) - 1))) & ~uint256(0xff);
        assertEq(vm.load(address(amm), keccak256(abi.encode(signer, root))), bytes32(uint256(1)));
        assertEq(vm.load(address(amm), bytes32(root + 2)), bytes32(uint256(uint160(address(fac)))));
        assertEq(vm.load(address(amm), bytes32(root + 3)), bytes32(uint256(1)));

        // Nonce 258 is bit 2 of word 1.
        _publish(DELTA, RETAIL);
        _retail(1e18, _attestation(user, 258));
        bytes32 word = keccak256(abi.encode(uint256(1), keccak256(abi.encode(signer, root + 1))));
        assertEq(vm.load(address(amm), word), bytes32(uint256(1 << 2)));
    }

    /// `n` rows ending every half percent of the vault, each charging 0.1 bp more than the last.
    function _rows(uint256 n) internal pure returns (uint256[] memory) {
        return _rows(n, 0);
    }

    /// The same rows, the first charging `from` millionths.
    function _rows(uint256 n, uint256 from) internal pure returns (uint256[] memory rows) {
        rows = new uint256[](n);
        for (uint256 i = 0; i < n; i++) {
            rows[i] = _row(i + 1 == n ? 0 : (i + 1) * 5_000, from + i * 10);
        }
    }

    /// This block's quote for the pair with a size table and no retail delta.
    function _send(uint256 delta, uint256 mid, uint256[] memory rows) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithTable(delta, mid, rows);
        _send(header, ext);
    }

    function _send(uint256 header, uint256[] memory ext) internal {
        vm.prank(updater);
        amm.update(_keyOf(WETH, USDT), header, uint64(vm.getBlockTimestamp()), ext, "");
    }

    /// Word `i` of the pair's stored `ext`, straight from storage: `pairQuotes` is slot 5, and a
    /// `PairQuote` is its header, four inline words and the overflow mapping.
    function _storedExt(uint256 i) internal view returns (uint256) {
        uint256 base = uint256(keccak256(abi.encode(_keyOf(WETH, USDT), uint256(5))));
        bytes32 slot = i < 4 ? bytes32(base + 1 + i) : keccak256(abi.encode(i, base + 5));
        return uint256(vm.load(address(amm), slot));
    }

    /// The flag without its `ext` word is refused.
    function test_aRetailFlagWithoutItsWordIsRefused() public {
        (uint256 header,) = _quoteWithRetail(DELTA, RETAIL, MID);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(InvalidExtLength.selector, 1, 0));
        amm.update(_keyOf(WETH, USDT), header, uint64(vm.getBlockTimestamp()), new uint256[](0), "");
    }

    /// A retail delta is no part of `delta`: the rest are priced exactly as from a quote without
    /// one.
    function test_aRetailDeltaDoesNotChangeThePriceOfTheRest() public {
        uint256 withRetail = amm.quote(WETH, USDT, 4_000e18);
        _publishWithoutRetail(DELTA);
        assertEq(withRetail, amm.quote(WETH, USDT, 4_000e18));
        assertEq(withRetail, _usdt(4_000, DELTA + _impact(4_000)));
    }

    function test_aPairWithARetailDeltaIsActive() public view {
        assertTrue(amm.isActive(WETH, USDT));
        assertTrue(amm.isActive(USDT, WETH));
    }

    /// Retail never pays more than the rest: a quote that says otherwise is not stored, and the
    /// one before it stands.
    function test_aRetailDeltaAboveDeltaIsRefused() public {
        (uint256 header, uint256[] memory ext) = _quoteWithRetail(DELTA, DELTA + 1, MID);
        vm.prank(updater);
        vm.expectRevert(abi.encodeWithSelector(RetailDeltaAboveDelta.selector, DELTA + 1, DELTA));
        amm.update(_keyOf(WETH, USDT), header, uint64(vm.getBlockTimestamp()), ext, "");
        assertEq(_retailQuote(WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));

        // Equal to delta is not above it.
        _publish(DELTA, DELTA);
        assertEq(_retailQuote(WETH, USDT, 4e18), amm.quote(WETH, USDT, 4e18));
    }

    function testFuzz_retailNeverGetsLessThanTheRest(uint256 amountIn, uint256 retail, bool sell0) public {
        retail = bound(retail, 0, DELTA);
        _publish(DELTA, retail);
        (address tokenIn, address tokenOut) = sell0 ? (WETH, USDT) : (USDT, WETH);
        amountIn = sell0 ? bound(amountIn, 1e12, 12_000e18) : bound(amountIn, 1, 19_200_000e6);

        uint256 quoted = _retailQuote(tokenIn, tokenOut, amountIn);
        assertGe(quoted, amm.quote(tokenIn, tokenOut, amountIn));
        (uint256 fillable, uint256 out) = _retailFillable(tokenIn, tokenOut, amountIn);
        assertEq(fillable, amountIn);
        assertEq(out, quoted);
    }

    /// With the vault's allowance as the limit, the better price fills less input for the same
    /// output, and still pays what the retail quote says for it.
    function test_theRetailQuoteFillableSizesAtTheRetailPrice() public {
        vm.prank(vault);
        MockToken(USDT).approve(address(amm), 1_600_000e6);
        (uint256 fillable, uint256 out) = _retailFillable(WETH, USDT, 4_000e18);
        (uint256 plainFillable,) = amm.quoteFillable(WETH, USDT, 4_000e18);
        assertLt(fillable, plainFillable);
        assertLe(out, 1_600_000e6);
        assertEq(out, _retailQuote(WETH, USDT, fillable));
    }

    /// A quote says what the swap would get and uses nothing up: the swap after it is still
    /// retail. Once the nonce is spent, the quote says so too.
    function test_aQuoteSpendsNothingAndASpentNonceQuotesAtDelta() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 5);
        bytes memory signature = _sign(a);
        vm.prank(user);
        uint256 quoted = fac.quote(address(amm), WETH, USDT, 4e18, recipient, a, signature);
        assertEq(quoted, _usdt(4, RETAIL + _impact(4)));
        assertFalse(amm.retailNonceUsed(signer, 5));

        assertEq(_retail(user, recipient, 4e18, a, signature), quoted);

        vm.prank(user);
        assertEq(fac.quote(address(amm), WETH, USDT, 4e18, recipient, a, signature), amm.quote(WETH, USDT, 4e18));
        vm.prank(user);
        (, uint256 out) = fac.quoteFillable(address(amm), WETH, USDT, 4e18, recipient, a, signature);
        assertEq(out, amm.quote(WETH, USDT, 4e18));
    }

    function test_theQuotesRevertWhilePaused() public {
        vm.prank(owner);
        amm.pause();
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(WETH, USDT, 4e18);
        vm.prank(user);
        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        fac.quote(address(amm), WETH, USDT, 4e18, recipient, a, signature);
        vm.prank(user);
        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        fac.quoteFillable(address(amm), WETH, USDT, 4e18, recipient, a, signature);
    }

    // ------------------------------------------------------------------
    // The swap
    // ------------------------------------------------------------------

    function test_aSwapThroughTheFacilitatorFillsAtTheRetailPrice() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 7);
        bytes memory signature = _sign(a);
        uint256 quoted = _usdt(4, RETAIL + _impact(4));
        assertGt(quoted, amm.quote(WETH, USDT, 4e18));

        MockToken(WETH).mint(user, 4e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 4e18);
        vm.expectEmit(address(amm));
        emit PropAMM.RetailFill(signer, user, 7, LABEL);
        vm.expectEmit(address(amm));
        emit IPropAMM.Swapped(address(fac), WETH, USDT, 4e18, quoted, recipient);
        vm.prank(user);
        uint256 out = fac.swap(address(amm), WETH, USDT, 4e18, 0, recipient, block.timestamp, a, signature);

        assertEq(out, quoted);
        assertEq(MockToken(USDT).balanceOf(recipient), quoted);
        assertEq(MockToken(WETH).balanceOf(vault), 40_004e18);
        assertEq(MockToken(WETH).balanceOf(user), 0);
        assertTrue(amm.retailNonceUsed(signer, 7));
        assertFalse(amm.retailNonceUsed(signer, 6));
        // Nothing stays on the way.
        assertEq(MockToken(WETH).balanceOf(address(fac)), 0);
        assertEq(MockToken(USDT).balanceOf(address(fac)), 0);
        assertEq(MockToken(WETH).balanceOf(address(amm)), 0);
    }

    /// The input is the caller's, taken under their approval and no more than that.
    function test_theFacilitatorTakesTheInputFromItsCaller() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 4e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 4e18 - 1);
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(IERC20Errors.ERC20InsufficientAllowance.selector, address(fac), 4e18 - 1, 4e18)
        );
        fac.swap(address(amm), WETH, USDT, 4e18, 0, recipient, block.timestamp, a, signature);
    }

    /// `swap` called by anyone else fills at delta: the Facilitator has no attestation up.
    function test_aSwapFromAnyoneElseFillsAtDelta() public {
        MockToken(WETH).mint(address(amm), 4e18);
        vm.prank(user);
        assertEq(amm.swap(WETH, USDT, 4e18, 0, recipient, block.timestamp), _usdt(4, DELTA + _impact(4)));
    }

    /// A Facilitator the instance has not been told to believe is anyone else: the same
    /// attestation, signed for it by the same venue, buys nothing through it.
    function test_onlyTheSetFacilitatorIsAsked() public {
        Facilitator other = new Facilitator(facOwner);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(signerKey, address(other), a);
        uint256 plain = amm.quote(WETH, USDT, 4e18);

        MockToken(WETH).mint(user, 8e18);
        vm.prank(user);
        MockToken(WETH).approve(address(other), 8e18);
        vm.prank(user);
        assertEq(other.quote(address(amm), WETH, USDT, 4e18, recipient, a, signature), plain);
        vm.prank(user);
        assertEq(other.swap(address(amm), WETH, USDT, 4e18, 0, recipient, block.timestamp, a, signature), plain);
        assertFalse(amm.retailNonceUsed(signer, 0));

        vm.prank(owner);
        amm.setFacilitator(address(other));
        plain = amm.quote(WETH, USDT, 4e18);
        vm.prank(user);
        assertGt(other.swap(address(amm), WETH, USDT, 4e18, 0, recipient, block.timestamp, a, signature), plain);
    }

    /// The account the venue named has to be the Facilitator's caller, or the one the output
    /// goes to. Each is enough.
    function test_theAccountMayCallOrReceive() public {
        // Calls: the user's own swap, wherever the output goes.
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        _retail(user, stranger, 1e18, a, _sign(a));
        // Receives: someone else sends the swap and pays for it, and the output goes to the
        // account.
        a = _attestation(recipient, 1);
        _retail(stranger, recipient, 1e18, a, _sign(a));
    }

    /// Lifted out of the mempool, an attestation is of no use to another caller: it does not
    /// hold for their swap, which fills like anyone's.
    function test_anAttestationForSomeoneElseBuysNothing() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        _plain(stranger, stranger, 1e18, a, _sign(a));
        // The user's own swap under it is still to come.
        _retail(1e18, a);
    }

    /// One attestation, one swap: the nonce is spent by the first, and by a swap of only part of
    /// what it allowed. The second is not refused. It fills at delta.
    function test_anAttestationIsGoodOnce() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 3);
        bytes memory signature = _sign(a);
        _retail(user, recipient, 1e18, a, signature);
        assertTrue(amm.retailNonceUsed(signer, 3));
        _plain(user, recipient, 1e18, a, signature);

        // Its neighbours in the same word are untouched, and so is the same nonce one word up.
        _retail(1e18, _attestation(user, 2));
        _retail(1e18, _attestation(user, 4));
        _retail(1e18, _attestation(user, 3 + 256));
        assertFalse(amm.retailNonceUsed(signer, 5));
    }

    /// A swap that reverts takes the spending back with it: the attestation is still good.
    function test_aRevertedSwapDoesNotSpendTheAttestation() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        uint256 quoted = _usdt(1, RETAIL + _impact(1));
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 1e18);
        vm.prank(user);
        vm.expectRevert(abi.encodeWithSelector(InsufficientOutput.selector, quoted + 1, quoted));
        fac.swap(address(amm), WETH, USDT, 1e18, quoted + 1, recipient, block.timestamp, a, signature);

        assertFalse(amm.retailNonceUsed(signer, 0));
        vm.prank(user);
        assertEq(fac.swap(address(amm), WETH, USDT, 1e18, quoted, recipient, block.timestamp, a, signature), quoted);
    }

    /// Nonces are each signer's own: one venue cannot spend another's.
    function test_noncesArePerSigner() public {
        (address other, uint256 otherKey) = makeAddrAndKey("another venue");
        vm.prank(owner);
        amm.addRetailSigner(other);

        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        _retail(user, recipient, 1e18, a, _sign(otherKey, address(fac), a));
        assertTrue(amm.retailNonceUsed(other, 0));
        assertFalse(amm.retailNonceUsed(signer, 0));
        _retail(user, recipient, 1e18, a, _sign(a));
    }

    /// A nonce is spent on the instance that filled the swap. The same attestation is still
    /// good on another instance that trusts the same venue: it is signed for the Facilitator,
    /// not for one of them.
    function test_aNonceIsSpentPerInstance() public {
        PropAMM second = _deploy();
        vm.startPrank(owner);
        second.addRetailSigner(signer);
        second.setFacilitator(address(fac));
        vm.stopPrank();
        _pushRetailQuote(second, updater, WETH, USDT, DELTA, RETAIL, MID);

        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        _retail(user, recipient, 1e18, a, signature);

        uint256 plain = second.quote(WETH, USDT, 1e18);
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 1e18);
        vm.prank(user);
        assertGt(fac.swap(address(second), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature), plain);
        assertTrue(second.retailNonceUsed(signer, 0));
    }

    function test_anAttestationCoversUpToItsAmount() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        _plain(user, recipient, 10e18 + 1, a, signature);
        _retail(user, recipient, 10e18, a, signature);
    }

    function test_anAttestationIsForOnePairAndDirection() public {
        // An attestation to sell USDT for WETH, under a swap that sells WETH for USDT.
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        (a.tokenIn, a.tokenOut) = (USDT, WETH);
        _plain(user, recipient, 1e18, a, _sign(a));
        // Another token in, and another token out.
        a = _attestation(user, 0);
        a.tokenIn = address(0xdead);
        _plain(user, recipient, 1e18, a, _sign(a));
        a = _attestation(user, 0);
        a.tokenOut = address(0xdead);
        _plain(user, recipient, 1e18, a, _sign(a));

        a = _attestation(user, 0);
        _retail(1e18, a);
    }

    /// The Facilitator puts up no attestation for another pair, whatever the propAMM checks.
    function test_theFacilitatorPutsUpNoAttestationForAnotherPair() public {
        ProbeAMM probe = new ProbeAMM();
        MockToken(WETH).mint(user, 2e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 2e18);

        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        a.tokenIn = address(0xdead);
        vm.prank(user);
        fac.swap(address(probe), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, _sign(a));
        assertFalse(probe.attested());

        a = _attestation(user, 0);
        a.tokenOut = address(0xdead);
        vm.prank(user);
        fac.swap(address(probe), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, _sign(a));
        assertFalse(probe.attested());
    }

    function test_anAttestationExpires() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        uint256 expiry = a.expiry;

        // Good through its last second.
        vm.warp(expiry);
        _publish(DELTA, RETAIL);
        uint256 last = vm.snapshotState();
        _retail(user, recipient, 1e18, a, signature);

        vm.revertToState(last);
        vm.warp(expiry + 1);
        _publish(DELTA, RETAIL);
        _plain(user, recipient, 1e18, a, signature);
    }

    /// Only a retail signer's word counts, and only over the attestation the swap carries: one
    /// changed after signing recovers to some other address, which no instance trusts.
    function test_onlyARetailSignersAttestationCounts() public {
        (, uint256 otherKey) = makeAddrAndKey("not a venue");
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        _plain(user, recipient, 1e18, a, _sign(otherKey, address(fac), a));

        // Each field in turn, changed under a signature that does not cover the change.
        bytes memory signature = _sign(a);
        IFacilitator.RetailAttestation memory changed = _attestation(stranger, 0);
        _plain(stranger, recipient, 1e18, changed, signature);
        changed = _attestation(user, 0);
        changed.maxAmountIn = 20e18;
        _plain(user, recipient, 20e18, changed, signature);
        changed = _attestation(user, 0);
        changed.expiry += 1;
        _plain(user, recipient, 1e18, changed, signature);
        changed = _attestation(user, 1);
        _plain(user, recipient, 1e18, changed, signature);
        assertFalse(amm.retailNonceUsed(signer, 0));
        changed = _attestation(user, 0);
        changed.label = "another product";
        _plain(user, recipient, 1e18, changed, signature);

        // A signature that is not one at all.
        _plain(user, recipient, 1e18, a, "");
        _plain(user, recipient, 1e18, a, new bytes(65));

        // Unchanged, it is good.
        _retail(user, recipient, 1e18, a, signature);
    }

    /// An attestation is signed for one Facilitator on one chain, and is good nowhere else, even
    /// where the same signer is trusted and the other Facilitator is the one set.
    function test_anAttestationIsForOneFacilitatorAndChain() public {
        Facilitator other = new Facilitator(facOwner);
        vm.prank(owner);
        amm.setFacilitator(address(other));
        assertNotEq(other.domainSeparator(), fac.domainSeparator());

        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        uint256 plain = amm.quote(WETH, USDT, 1e18);
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(other), 1e18);
        vm.prank(user);
        assertEq(other.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature), plain);

        vm.prank(owner);
        amm.setFacilitator(address(fac));
        bytes32 here = fac.domainSeparator();
        vm.chainId(block.chainid + 1);
        assertNotEq(fac.domainSeparator(), here);
        _plain(user, recipient, 1e18, a, signature);
    }

    /// The domain is the standard EIP-712 one, so a wallet or a library signs for it as it is.
    function test_theDomainIsTheStandardOne() public view {
        assertEq(fac.domainSeparator(), _domain(address(fac)));
    }

    function test_aSwapThroughTheFacilitatorRevertsWhilePaused() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        vm.prank(owner);
        amm.pause();
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 1e18);
        vm.prank(user);
        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);
    }

    // ------------------------------------------------------------------
    // What the Facilitator answers, and when
    // ------------------------------------------------------------------

    /// What a propAMM is told while it is being called: the account, whoever signed, the nonce
    /// and the label. By then it has been paid.
    function test_theFacilitatorAnswersWhileItCallsThePropAMM() public {
        ProbeAMM probe = new ProbeAMM();
        IFacilitator.RetailAttestation memory a = _attestation(user, 11);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 3e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 3e18);

        vm.prank(user);
        assertEq(fac.swap(address(probe), WETH, USDT, 3e18, 0, recipient, block.timestamp, a, signature), 42);
        assertTrue(probe.attested());
        assertEq(probe.account(), user);
        assertEq(probe.signer(), signer);
        assertEq(probe.nonce(), 11);
        assertEq(probe.label(), LABEL);
        assertEq(probe.attestedIn(), WETH);
        assertEq(probe.attestedOut(), USDT);
        assertEq(probe.maxAmountIn(), 10e18);
        assertEq(probe.held(), 3e18);

        vm.prank(user);
        assertEq(fac.quote(address(probe), WETH, USDT, 3e18, recipient, a, signature), 7);
        assertTrue(probe.attested());
        vm.prank(user);
        (uint256 fillable, uint256 out) = fac.quoteFillable(address(probe), WETH, USDT, 3e18, recipient, a, signature);
        assertEq(fillable, 5);
        assertEq(out, 6);
        assertTrue(probe.attested());
    }

    /// It reports whoever signed. Whether that signer is to be believed is not its business.
    function test_theFacilitatorReportsASignerNobodyTrusts() public {
        ProbeAMM probe = new ProbeAMM();
        (address other, uint256 otherKey) = makeAddrAndKey("not a venue");
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(otherKey, address(fac), a);
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertTrue(probe.attested());
        assertEq(probe.signer(), other);
        assertFalse(probe.trusted());
    }

    /// `trusted` says whether the signer is on the Facilitator's own list.
    function test_theFacilitatorReportsWhetherItTrustsTheSigner() public {
        ProbeAMM probe = new ProbeAMM();
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertFalse(probe.trusted());

        vm.prank(facOwner);
        fac.addTrustedSigner(signer);
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertTrue(probe.trusted());
    }

    /// The account it reports is the one the attestation names, which need not be its caller.
    function test_theFacilitatorReportsTheAccountTheAttestationNames() public {
        ProbeAMM probe = new ProbeAMM();
        IFacilitator.RetailAttestation memory a = _attestation(recipient, 0);
        bytes memory signature = _sign(a);
        vm.prank(stranger);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertTrue(probe.attested());
        assertEq(probe.account(), recipient);
    }

    /// An attestation that does not hold is not reported at all.
    function test_theFacilitatorReportsNothingThatDoesNotHold() public {
        ProbeAMM probe = new ProbeAMM();
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);

        // Someone else's.
        vm.prank(stranger);
        fac.quote(address(probe), WETH, USDT, 1e18, stranger, a, signature);
        assertFalse(probe.attested());
        // For less than the order.
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 10e18 + 1, recipient, a, signature);
        assertFalse(probe.attested());
        // For the other direction.
        vm.prank(user);
        fac.quote(address(probe), USDT, WETH, 1e18, recipient, a, signature);
        assertFalse(probe.attested());
        // No signature.
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, "");
        assertFalse(probe.attested());
        // Expired.
        vm.warp(a.expiry + 1);
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertFalse(probe.attested());

        vm.warp(a.expiry);
        vm.prank(user);
        fac.quote(address(probe), WETH, USDT, 1e18, recipient, a, signature);
        assertTrue(probe.attested());
    }

    /// An attestation stands for the call it came with and is gone when that call returns: a
    /// later call in the same transaction finds none.
    function test_anAttestationDoesNotOutliveItsCall() public {
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();

        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        _retail(user, recipient, 1e18, a, signature);
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();

        vm.prank(user);
        fac.quote(address(amm), WETH, USDT, 1e18, recipient, a, signature);
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
        vm.prank(user);
        fac.quoteFillable(address(amm), WETH, USDT, 1e18, recipient, a, signature);
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
        vm.prank(user);
        fac.quoteV1(address(new MockRouter(amm)), WETH, USDT, 1e18, recipient, a, signature);
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
        a = _attestation(user, 1);
        _swapV1(new MockRouter(amm), user, user, 1e18, a, _sign(a));
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
    }

    /// The input is paid before the attestation is put up: a token that calls out while it moves
    /// finds none.
    function test_theInputMovesBeforeTheAttestationStands() public {
        vm.etch(WETH, address(new ReentrantToken()).code);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 1e18);

        ReentrantToken(WETH).arm(address(fac), abi.encodeCall(IFacilitator.attestation, ()));
        vm.prank(user);
        vm.expectRevert(NoAttestation.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);
    }

    /// An attestation stands for one call to one propAMM: the Facilitator cannot be entered
    /// again while it is in one, through a swap or through a quote.
    function test_theFacilitatorCannotBeReentered() public {
        vm.etch(WETH, address(new ReentrantToken()).code);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 3e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 3e18);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(
                    IFacilitator.swap, (address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature)
                )
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(IFacilitator.quote, (address(amm), WETH, USDT, 1e18, recipient, a, signature))
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(IFacilitator.quoteFillable, (address(amm), WETH, USDT, 1e18, recipient, a, signature))
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        address router = address(new MockRouter(amm));
        ReentrantToken(WETH)
            .arm(
                address(fac), abi.encodeCall(IFacilitator.quoteV1, (router, WETH, USDT, 1e18, recipient, a, signature))
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(
                    IFacilitator.swapV1, (router, WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature)
                )
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(
                    IFacilitator.quoteVenueV1, (router, address(amm), WETH, USDT, 1e18, recipient, a, signature)
                )
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);

        ReentrantToken(WETH)
            .arm(
                address(fac),
                abi.encodeCall(
                    IFacilitator.swapViaVenueV1,
                    (router, address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature)
                )
            );
        vm.prank(user);
        vm.expectRevert(ReentrancyGuardTransient.ReentrancyGuardReentrantCall.selector);
        fac.swap(address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);
    }

    // ------------------------------------------------------------------
    // What the PropAMM takes from a Facilitator
    // ------------------------------------------------------------------

    function _stub() internal returns (StubFacilitator stub) {
        stub = new StubFacilitator();
        vm.prank(owner);
        amm.setFacilitator(address(stub));
    }

    /// What a Facilitator answers for an attestation of `signer_` selling up to 10 WETH for USDT.
    function _answer(address account, address signer_, uint256 nonce, bool trusted)
        internal
        pure
        returns (bytes memory)
    {
        return abi.encode(account, signer_, nonce, LABEL, trusted, WETH, USDT, uint256(10e18));
    }

    function _answer(address account, address signer_, uint256 nonce) internal pure returns (bytes memory) {
        return _answer(account, signer_, nonce, false);
    }

    /// A Facilitator's answer is taken as it comes: it is trusted for the account and for the
    /// signer, which is what setting one means.
    function test_theFacilitatorsAnswerIsBelieved() public {
        StubFacilitator stub = _stub();
        stub.set(_answer(user, signer, 9), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));

        MockToken(WETH).mint(address(amm), 4e18);
        vm.expectEmit(address(amm));
        emit PropAMM.RetailFill(signer, user, 9, LABEL);
        assertEq(stub.swap(amm, WETH, USDT, 4e18, recipient), _usdt(4, RETAIL + _impact(4)));
        assertTrue(amm.retailNonceUsed(signer, 9));
    }

    /// One that says there is no attestation, by reverting, or that answers with less than an
    /// attestation, is read as none. The swap is not refused.
    function test_aFacilitatorWithNoAnswerReadsAsNoAttestation() public {
        StubFacilitator stub = _stub();
        uint256 plain = amm.quote(WETH, USDT, 4e18);

        stub.set(_answer(user, signer, 9), true);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), plain);
        stub.set(abi.encode(user, signer, uint256(9), LABEL, false, WETH, USDT), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), plain);
        stub.set("", false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), plain);

        MockToken(WETH).mint(address(amm), 4e18);
        vm.recordLogs();
        assertEq(stub.swap(amm, WETH, USDT, 4e18, recipient), plain);
        assertEq(_logsFrom(address(amm)), 1);
        assertFalse(amm.retailNonceUsed(signer, 9));
    }

    /// `swapPull` has no retail price: it fills at `delta` and spends nothing, even called by a
    /// Facilitator with an attestation `swap` would take.
    function test_swapPullFillsAtDelta() public {
        StubFacilitator stub = _stub();
        stub.set(_answer(user, signer, 9), false);
        MockToken(WETH).mint(address(stub), 4e18);

        vm.startPrank(address(stub));
        MockToken(WETH).approve(address(amm), 4e18);
        assertEq(amm.swapPull(WETH, USDT, 4e18, 0, recipient, block.timestamp), _usdt(4, DELTA + _impact(4)));
        vm.stopPrank();
        assertFalse(amm.retailNonceUsed(signer, 9));
    }

    /// A signer the instance does not trust, reported by a Facilitator it does. With signers of
    /// its own, the instance's list is the only one that counts, whatever the Facilitator says.
    function test_aFacilitatorsWordForAnUntrustedSignerBuysNothing() public {
        StubFacilitator stub = _stub();
        stub.set(_answer(user, stranger, 9), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), _usdt(4, DELTA + _impact(4)));
        stub.set(_answer(user, stranger, 9, true), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), _usdt(4, DELTA + _impact(4)));
    }

    /// With no signers of its own, the instance goes by the Facilitator's `trusted`.
    function test_withNoSignersOfItsOwnTheFacilitatorsWordCounts() public {
        StubFacilitator stub = _stub();
        vm.prank(owner);
        amm.removeRetailSigner(signer);
        assertEq(amm.retailSignerCount(), 0);

        stub.set(_answer(user, stranger, 9, false), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), _usdt(4, DELTA + _impact(4)));
        stub.set(_answer(user, stranger, 9, true), false);
        assertEq(stub.quote(amm, WETH, USDT, 4e18), _usdt(4, RETAIL + _impact(4)));
    }

    /// Another tokenIn, tokenOut or direction, or more than the attested amount, is priced at
    /// `delta` even though the attestation is up.
    function test_aSwapTheAttestationDoesNotCoverIsPricedAtDelta() public {
        StubFacilitator stub = _stub();
        uint256 plainBack = amm.quote(USDT, WETH, 6_400e6);
        uint256 plainOne = amm.quote(WETH, USDT, 1e18);
        uint256 plainOver = amm.quote(WETH, USDT, 10e18 + 1);

        stub.set(_answer(user, signer, 9), false);
        assertEq(stub.quote(amm, USDT, WETH, 6_400e6), plainBack);
        assertEq(stub.quote(amm, WETH, USDT, 10e18 + 1), plainOver);
        assertEq(stub.quote(amm, WETH, USDT, 10e18), _usdt(10, RETAIL + _impact(10)));

        stub.set(abi.encode(user, signer, 9, LABEL, false, address(0xdead), USDT, uint256(10e18)), false);
        assertEq(stub.quote(amm, WETH, USDT, 1e18), plainOne);
        stub.set(abi.encode(user, signer, 9, LABEL, false, WETH, address(0xdead), uint256(10e18)), false);
        assertEq(stub.quote(amm, WETH, USDT, 1e18), plainOne);
    }

    // ------------------------------------------------------------------
    // Through the router
    // ------------------------------------------------------------------

    /// The router quotes the propAMM as its own caller, and the propAMM still finds the
    /// attestation the Facilitator put up. The router asked directly quotes like anyone else.
    function test_quoteV1ThroughTheRouterIsRetail() public {
        MockRouter router = new MockRouter(amm);
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(WETH, USDT, 4e18);
        vm.prank(user);
        (uint256 quoted, address venue) = fac.quoteV1(address(router), WETH, USDT, 4e18, user, a, signature);
        assertEq(quoted, _usdt(4, RETAIL + _impact(4)));
        assertEq(venue, address(amm));
        assertFalse(amm.retailNonceUsed(signer, a.nonce));

        (uint256 plain,) = router.quoteV1(WETH, USDT, 4e18);
        assertEq(plain, _usdt(4, DELTA + _impact(4)));
    }

    /// An attestation that does not hold for the order is not put up for the router either.
    function test_quoteV1WithAnAttestationThatDoesNotHoldIsPlain() public {
        MockRouter router = new MockRouter(amm);
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(WETH, USDT, 4e18);
        vm.prank(stranger);
        (uint256 quoted,) = fac.quoteV1(address(router), WETH, USDT, 4e18, stranger, a, signature);
        assertEq(quoted, amm.quote(WETH, USDT, 4e18));
    }

    /// `caller` selling `amountIn` WETH through the Facilitator and `router`, the output going
    /// to `to`.
    function _swapV1(
        MockRouter router,
        address caller,
        address to,
        uint256 amountIn,
        IFacilitator.RetailAttestation memory a,
        bytes memory signature
    ) internal returns (uint256 out) {
        MockToken(WETH).mint(caller, amountIn);
        vm.prank(caller);
        MockToken(WETH).approve(address(fac), amountIn);
        vm.prank(caller);
        (out,) = fac.swapV1(address(router), WETH, USDT, amountIn, 0, to, block.timestamp, a, signature);
    }

    function test_swapV1ThroughTheRouterFillsAtTheRetailPrice() public {
        MockRouter router = new MockRouter(amm);
        IFacilitator.RetailAttestation memory a = _attestation(user, 7);
        bytes memory signature = _sign(a);
        uint256 quoted = _usdt(4, RETAIL + _impact(4));

        MockToken(WETH).mint(user, 4e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 4e18);
        vm.expectEmit(address(amm));
        emit PropAMM.RetailFill(signer, user, 7, LABEL);
        vm.expectEmit(address(amm));
        emit IPropAMM.Swapped(address(router), WETH, USDT, 4e18, quoted, user);
        vm.prank(user);
        (uint256 out, address venue) =
            fac.swapV1(address(router), WETH, USDT, 4e18, 0, user, block.timestamp, a, signature);

        assertEq(out, quoted);
        assertEq(venue, address(amm));
        assertEq(MockToken(USDT).balanceOf(user), quoted);
        assertTrue(amm.retailNonceUsed(signer, 7));
        // Nothing stays on the way, and the router keeps no approval.
        assertEq(MockToken(WETH).balanceOf(address(fac)), 0);
        assertEq(MockToken(WETH).allowance(address(fac), address(router)), 0);
    }

    /// The router is not the Facilitator, so the propAMM requires the output to go to the
    /// attested account: a user who calls with their own attestation and sends the output
    /// elsewhere fills at `delta` through the router.
    function test_throughTheRouterTheOutputMustGoToTheAccount() public {
        MockRouter router = new MockRouter(amm);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        uint256 plain = amm.quote(WETH, USDT, 1e18);
        assertEq(_swapV1(router, user, recipient, 1e18, a, signature), plain);
        assertFalse(amm.retailNonceUsed(signer, 0));
        // Paid by someone else, to the account, it is retail.
        assertGt(_swapV1(router, stranger, user, 1e18, a, signature), plain);
    }

    /// Through the router, a quote is what the swap fills at: the retail price when the output
    /// goes to the account, `delta` when the account only calls.
    function test_throughTheRouterTheQuoteIsWhatTheSwapGets() public {
        assertEq(_quoteThenSwapV1(user, 0), _usdt(4, RETAIL + _impact(4)));
        assertEq(_quoteThenSwapV1(recipient, 1), _usdt(4, DELTA + _impact(4)));
        assertEq(_quoteThenSwapViaVenueV1(user, 2), _usdt(4, RETAIL + _impact(4)));
        assertEq(_quoteThenSwapViaVenueV1(recipient, 3), _usdt(4, DELTA + _impact(4)));
    }

    /// `user` quotes and then swaps 4 WETH through the router under their own attestation, the
    /// output going to `to`. Undone afterwards, so each call starts from the same vault.
    function _quoteThenSwapV1(address to, uint256 nonce) internal returns (uint256 quoted) {
        uint256 snapshot = vm.snapshotState();
        MockRouter router = new MockRouter(amm);
        IFacilitator.RetailAttestation memory a = _attestation(user, nonce);
        bytes memory signature = _sign(a);
        vm.prank(user);
        (quoted,) = fac.quoteV1(address(router), WETH, USDT, 4e18, to, a, signature);
        assertEq(_swapV1(router, user, to, 4e18, a, signature), quoted);
        vm.revertToState(snapshot);
    }

    /// The same, on the venue the user picks.
    function _quoteThenSwapViaVenueV1(address to, uint256 nonce) internal returns (uint256 quoted) {
        uint256 snapshot = vm.snapshotState();
        address router = address(new MockRouter(amm));
        IFacilitator.RetailAttestation memory a = _attestation(user, nonce);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 4e18);
        vm.startPrank(user);
        MockToken(WETH).approve(address(fac), 4e18);
        (quoted,) = fac.quoteVenueV1(router, address(amm), WETH, USDT, 4e18, to, a, signature);
        (uint256 out,) =
            fac.swapViaVenueV1(router, address(amm), WETH, USDT, 4e18, 0, to, block.timestamp, a, signature);
        vm.stopPrank();
        assertEq(out, quoted);
        vm.revertToState(snapshot);
    }

    /// A router that pays itself, or anyone but the account, while the attestation is up
    /// gets the price everyone else gets, and leaves the nonce for the user.
    function test_aRouterThatPaysSomeoneElseGetsNoRetail() public {
        MockRouter router = new MockRouter(amm);
        router.setPayTo(stranger);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        uint256 plain = amm.quote(WETH, USDT, 1e18);
        assertEq(_swapV1(router, user, user, 1e18, a, signature), plain);
        assertEq(MockToken(USDT).balanceOf(stranger), plain);
        assertFalse(amm.retailNonceUsed(signer, 0));
    }

    /// The venue the caller picks is quoted at the retail price, as `quoteV1` quotes the best one.
    function test_quoteVenueV1ThroughTheRouterIsRetail() public {
        MockRouter router = new MockRouter(amm);
        (IFacilitator.RetailAttestation memory a, bytes memory signature) = _forQuote(WETH, USDT, 4e18);
        vm.prank(user);
        (uint256 quoted, address venue) =
            fac.quoteVenueV1(address(router), address(amm), WETH, USDT, 4e18, user, a, signature);
        assertEq(quoted, _usdt(4, RETAIL + _impact(4)));
        assertEq(venue, address(amm));
        assertFalse(amm.retailNonceUsed(signer, a.nonce));
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
    }

    function test_swapViaVenueV1ThroughTheRouterFillsAtTheRetailPrice() public {
        MockRouter router = new MockRouter(amm);
        IFacilitator.RetailAttestation memory a = _attestation(user, 7);
        bytes memory signature = _sign(a);
        uint256 quoted = _usdt(4, RETAIL + _impact(4));

        MockToken(WETH).mint(user, 4e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 4e18);
        vm.expectEmit(address(amm));
        emit PropAMM.RetailFill(signer, user, 7, LABEL);
        vm.prank(user);
        (uint256 out, address venue) =
            fac.swapViaVenueV1(address(router), address(amm), WETH, USDT, 4e18, 0, user, block.timestamp, a, signature);

        assertEq(out, quoted);
        assertEq(venue, address(amm));
        assertEq(MockToken(USDT).balanceOf(user), quoted);
        assertTrue(amm.retailNonceUsed(signer, 7));
        assertEq(MockToken(WETH).balanceOf(address(fac)), 0);
        assertEq(MockToken(WETH).allowance(address(fac), address(router)), 0);
        vm.expectRevert(NoAttestation.selector);
        fac.attestation();
    }

    /// A router that pulls less than it was approved for keeps no approval, and what it left
    /// goes back to the caller, not to the recipient.
    function test_aRouterThatPullsLessKeepsNoApprovalAndTheRestGoesBack() public {
        MockRouter router = new MockRouter(amm);
        router.setShortBy(1);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        _swapV1(router, user, recipient, 1e18, a, _sign(a));
        assertEq(MockToken(WETH).allowance(address(fac), address(router)), 0);
        assertEq(MockToken(WETH).balanceOf(user), 1);
        assertEq(MockToken(WETH).balanceOf(address(fac)), 0);

        a = _attestation(user, 1);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 1e18);
        vm.startPrank(user);
        MockToken(WETH).approve(address(fac), 1e18);
        fac.swapViaVenueV1(address(router), address(amm), WETH, USDT, 1e18, 0, recipient, block.timestamp, a, signature);
        vm.stopPrank();
        assertEq(MockToken(WETH).allowance(address(fac), address(router)), 0);
        assertEq(MockToken(WETH).balanceOf(user), 2);
        assertEq(MockToken(WETH).balanceOf(address(fac)), 0);
    }

    /// The router called directly, with no attestation up, fills like anyone else.
    function test_theRouterCalledDirectlyFillsAtDelta() public {
        MockRouter router = new MockRouter(amm);
        uint256 plain = amm.quote(WETH, USDT, 1e18);
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(router), 1e18);
        vm.prank(user);
        (uint256 out,) = router.swapV1(WETH, USDT, 1e18, 0, user, block.timestamp);
        assertEq(out, plain);
    }

    function test_swapV1TakesTheInputFromItsCaller() public {
        MockRouter router = new MockRouter(amm);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        MockToken(WETH).mint(user, 1e18);
        vm.prank(user);
        MockToken(WETH).approve(address(fac), 1e18 - 1);
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(IERC20Errors.ERC20InsufficientAllowance.selector, address(fac), 1e18 - 1, 1e18)
        );
        fac.swapV1(address(router), WETH, USDT, 1e18, 0, user, block.timestamp, a, signature);
    }

    // ------------------------------------------------------------------
    // The signers and the Facilitators
    // ------------------------------------------------------------------

    function test_onlyTheOwnerManagesRetailSigners() public {
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, stranger));
        amm.addRetailSigner(stranger);
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, stranger));
        amm.removeRetailSigner(signer);
        assertTrue(amm.retailSigners(signer));
        assertFalse(amm.retailSigners(stranger));
    }

    function test_addingAndRemovingASignerLogsOnlyRealChanges() public {
        vm.startPrank(owner);
        vm.expectRevert(InvalidRetailSigner.selector);
        amm.addRetailSigner(address(0));
        vm.expectRevert(abi.encodeWithSelector(RetailSignerAlreadyAdded.selector, signer));
        amm.addRetailSigner(signer);
        vm.expectRevert(abi.encodeWithSelector(NotRetailSigner.selector, stranger));
        amm.removeRetailSigner(stranger);

        vm.expectEmit(address(amm));
        emit PropAMM.RetailSignerAdded(stranger);
        amm.addRetailSigner(stranger);
        assertTrue(amm.retailSigners(stranger));
        vm.expectEmit(address(amm));
        emit PropAMM.RetailSignerRemoved(stranger);
        amm.removeRetailSigner(stranger);
        assertFalse(amm.retailSigners(stranger));
        vm.stopPrank();
    }

    /// Removing a signer stops every attestation it signed, and adding it back does not bring
    /// back one that was already used.
    function test_aRemovedSignersAttestationsStopWorking() public {
        IFacilitator.RetailAttestation memory used = _attestation(user, 0);
        bytes memory usedSignature = _sign(used);
        _retail(user, recipient, 1e18, used, usedSignature);

        IFacilitator.RetailAttestation memory a = _attestation(user, 1);
        bytes memory signature = _sign(a);
        vm.prank(owner);
        amm.removeRetailSigner(signer);
        _plain(user, recipient, 1e18, a, signature);

        vm.prank(owner);
        amm.addRetailSigner(signer);
        _plain(user, recipient, 1e18, used, usedSignature);
        _retail(user, recipient, 1e18, a, signature);
    }

    function test_onlyTheOwnerSetsTheFacilitator() public {
        Facilitator other = new Facilitator(facOwner);
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, stranger));
        amm.setFacilitator(address(other));
        assertEq(amm.retailFacilitator(), address(fac));
    }

    function test_settingTheFacilitatorLogsOnlyRealChanges() public {
        Facilitator other = new Facilitator(facOwner);
        vm.startPrank(owner);
        // An address with no code.
        vm.expectRevert(abi.encodeWithSelector(InvalidFacilitator.selector, stranger));
        amm.setFacilitator(stranger);
        vm.expectRevert(abi.encodeWithSelector(FacilitatorUnchanged.selector, address(fac)));
        amm.setFacilitator(address(fac));

        vm.expectEmit(address(amm));
        emit PropAMM.FacilitatorChanged(address(other));
        amm.setFacilitator(address(other));
        assertEq(amm.retailFacilitator(), address(other));
        vm.expectEmit(address(amm));
        emit PropAMM.FacilitatorChanged(address(0));
        amm.setFacilitator(address(0));
        assertEq(amm.retailFacilitator(), address(0));
        vm.expectRevert(abi.encodeWithSelector(FacilitatorUnchanged.selector, address(0)));
        amm.setFacilitator(address(0));
        vm.stopPrank();
    }

    /// With no Facilitator set, its swaps fill like anyone else's.
    function test_anUnsetFacilitatorIsNoLongerAsked() public {
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        vm.prank(owner);
        amm.setFacilitator(address(0));
        _plain(user, recipient, 1e18, a, signature);

        vm.prank(owner);
        amm.setFacilitator(address(fac));
        _retail(user, recipient, 1e18, a, signature);
    }

    function test_theSignerCountFollowsAddsAndRemoves() public {
        assertEq(amm.retailSignerCount(), 1);
        vm.startPrank(owner);
        amm.addRetailSigner(stranger);
        assertEq(amm.retailSignerCount(), 2);
        amm.removeRetailSigner(signer);
        amm.removeRetailSigner(stranger);
        assertEq(amm.retailSignerCount(), 0);
        vm.stopPrank();
    }

    /// An instance with no signers of its own goes by the Facilitator's list, and stops going
    /// by it as soon as it has one.
    function test_withNoSignersOfItsOwnTheFacilitatorsListCounts() public {
        vm.prank(owner);
        amm.removeRetailSigner(signer);
        IFacilitator.RetailAttestation memory a = _attestation(user, 0);
        bytes memory signature = _sign(a);
        _plain(user, recipient, 1e18, a, signature);

        vm.prank(facOwner);
        fac.addTrustedSigner(signer);
        _retail(user, recipient, 1e18, a, signature);

        vm.prank(owner);
        amm.addRetailSigner(stranger);
        a = _attestation(user, 1);
        _plain(user, recipient, 1e18, a, _sign(a));
    }

    function test_onlyTheFacilitatorsOwnerManagesItsSigners() public {
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, stranger));
        fac.addTrustedSigner(signer);
        vm.prank(facOwner);
        fac.addTrustedSigner(signer);
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(Ownable.OwnableUnauthorizedAccount.selector, stranger));
        fac.removeTrustedSigner(signer);
        assertTrue(fac.trustedSigners(signer));
    }

    function test_addingAndRemovingATrustedSignerLogsOnlyRealChanges() public {
        vm.startPrank(facOwner);
        vm.expectRevert(InvalidTrustedSigner.selector);
        fac.addTrustedSigner(address(0));
        vm.expectRevert(abi.encodeWithSelector(NotTrustedSigner.selector, signer));
        fac.removeTrustedSigner(signer);

        vm.expectEmit(address(fac));
        emit Facilitator.TrustedSignerAdded(signer);
        fac.addTrustedSigner(signer);
        assertTrue(fac.trustedSigners(signer));
        vm.expectRevert(abi.encodeWithSelector(TrustedSignerAlreadyAdded.selector, signer));
        fac.addTrustedSigner(signer);
        vm.expectEmit(address(fac));
        emit Facilitator.TrustedSignerRemoved(signer);
        fac.removeTrustedSigner(signer);
        assertFalse(fac.trustedSigners(signer));
        vm.stopPrank();
    }
}
