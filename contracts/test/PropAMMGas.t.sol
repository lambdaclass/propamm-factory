// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {ERC1967Proxy} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import {ERC1967Utils} from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Utils.sol";
import {ERC165Checker} from "@openzeppelin/contracts/utils/introspection/ERC165Checker.sol";
import {PropAMM} from "../src/PropAMM.sol";
import {IPropAMMFillable} from "../src/interfaces/IPropAMMFillable.sol";
import {Facilitator} from "../src/Facilitator.sol";
import {IFacilitator} from "../src/interfaces/IFacilitator.sol";
import {MockToken} from "./mocks/MockToken.sol";
import {Quotes} from "./utils/Quotes.sol";

/// Gas of the calls `PropAMMRouter` makes on an instance, each measured from cold accounts and
/// storage as the router's own transaction would meet them, and recorded to
/// snapshots/PropAMMGasTest.json so a change shows up in the diff.
///
/// Cold means reverting to a state snapshot taken before the test touched anything: the snapshot
/// carries the access lists, so a revert to it makes everything cold again. Two shortcuts measure
/// warm instead. `vm.cool` re-cools storage slots but leaves accounts warm, which understates a
/// call by 2,500 gas per account it reaches, and a snapshot taken after a call keeps that call's
/// warmth. `vm.load` warms the slot it reads.
///
/// The assertions are limits that matter rather than exact figures: the snapshots move with the
/// compiler. The overhead of `quoteFillable` over `quote` is measured as a difference, since both
/// pay for the same quote read.
///
/// The updater's side is recorded too: `update` for one pair and `updateMany` for four, each in a
/// block after the one whose quotes setUp stored, so every slot written is already nonzero, as
/// it is for a pair quoted every block. The figures leave out the transaction's base cost and
/// calldata, which `updateMany` pays once for the batch.
///
/// USDC/USDT carries a three-row size table, and the vault's count of USDT was written a block
/// before setUp's: a pair whose table and count are rewritten every block it trades. WBTC/USDC
/// carries a table per side (`FLAG_ASYM_TABLE`).
contract PropAMMGasTest is Quotes {
    address constant WBTC = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;

    /// The gas `ERC165Checker` gives each `supportsInterface` call. Past it the call fails, the
    /// router concludes the instance does not implement `IPropAMMFillable`, and falls back to its
    /// blind probe without any error to notice.
    uint256 constant ERC165_CHECKER_GAS = 30_000;
    /// What `quoteFillable` may cost over a cold `quote` of the same order. Measured at 5,299
    /// (5,504 when the vault binds): one cold `allowance` read plus the closed-form sizing. The
    /// headroom absorbs compiler drift; a second quote read or a search loop would not fit in it.
    uint256 constant FILLABLE_OVERHEAD_BUDGET = 7_000;
    /// What probing `isActive` and then quoting may cost over a cold `quote` alone. Measured at
    /// 3,248: the probe's own call into the instance, its warm second read of the quote
    /// and of the vault's balance. Pricing the pair in the probe (the tokens' decimals, the
    /// conversion) would not fit in it.
    uint256 constant PROBE_OVERHEAD_BUDGET = 7_500;
    /// What a cold `quote` may cost. Measured at 28,078: the pair's vault and its quote
    /// header, two cold storage reads on the instance, plus the tokens' decimals and the vault's
    /// balance. A call out to a registry, the way an instance used to price, would not fit.
    uint256 constant QUOTE_BUDGET = 33_000;
    /// What the updater's whole transaction for one pair may cost, with no size table or a
    /// three-row one at a narrow mid: the 21,000 base, its calldata and the call.
    /// PusherSignerNearlyDry prices every landed update at this much gas
    /// (deploy/alerts/quote-updater.rules.yml; landing.rs pins the two together), so an update
    /// of these shapes that grows past it is spending more than that page counts. A bigger
    /// table, or a table and a wide mid, already costs more; the rule says so.
    uint256 constant UPDATE_TX_GAS_BUDGET = 45_000;

    address owner = makeAddr("owner");
    address vault = makeAddr("vault");
    address trader = makeAddr("trader");
    address updater = makeAddr("updater");

    PropAMM propAmm;
    /// WETH/USDT, the pair every taker-side figure prices, then three more for `updateMany`.
    uint256[] keys;

    function setUp() public {
        _deployToken(WBTC, 8);
        _deployToken(USDC, 6);
        _deployToken(WETH, 18);
        _deployToken(USDT, 6);

        PropAMM.PairConfig[] memory pairs = new PropAMM.PairConfig[](4);
        pairs[0] = _pair(WETH, USDT, vault);
        pairs[1] = _pair(WETH, USDC, vault);
        pairs[2] = _pair(WBTC, USDC, vault);
        pairs[3] = _pair(USDC, USDT, vault);
        for (uint256 i = 0; i < pairs.length; i++) {
            keys.push(_keyOf(pairs[i].token0, pairs[i].token1));
        }
        propAmm = PropAMM(
            address(
                new ERC1967Proxy(
                    address(new PropAMM()), abi.encodeCall(PropAMM.initialize, (owner, _only(updater), pairs))
                )
            )
        );

        MockToken(USDT).mint(vault, 1_600_000e6); // 1000 WETH worth
        vm.prank(vault);
        MockToken(USDT).approve(address(propAmm), type(uint256).max);

        _pushTable(keys[3]);
        MockToken(USDC).mint(address(propAmm), 1_000e6);
        propAmm.swap(USDC, USDT, 1_000e6, 0, owner, vm.getBlockTimestamp());
        _nextBlock();

        _pushQuotes(propAmm, updater, keys, 5e14, 1600e18);
        // WETH/USDC with a `mid` too wide for the header, so `update_wideMid` writes over two
        // nonzero slots.
        _pushQuote(propAmm, updater, WETH, USDC, 5e14, 1e40);
        // WETH/USDT with a retail delta of 2 bp, so `update_retailDelta` writes over two nonzero
        // slots, and a retail swap reads it cold.
        _pushRetailQuote(propAmm, updater, WETH, USDT, 5e14, 2e14, 1600e18);
        _pushTable(keys[3]);

        MockToken(WBTC).mint(vault, 100e8);
        MockToken(USDC).mint(vault, 6_000_000e6);
        vm.startPrank(vault);
        MockToken(WBTC).approve(address(propAmm), type(uint256).max);
        MockToken(USDC).approve(address(propAmm), type(uint256).max);
        vm.stopPrank();
        (uint256 header, uint256[] memory ext) = _quoteWithTables(5e14, 60_000e18, _steps(), _steps());
        vm.prank(updater);
        propAmm.update(keys[2], header, uint64(vm.getBlockTimestamp()), ext, "");
    }

    /// ERC165Checker makes three such calls (IERC165, 0xffffffff, then the interface), the first
    /// against a cold proxy and implementation. All have to fit its budget.
    function test_gas_supportsInterfaceFitsTheERC165CheckerBudget() public {
        uint256 cold = vm.snapshotState();
        propAmm.supportsInterface(type(IPropAMMFillable).interfaceId);
        uint256 used = vm.snapshotGasLastCall("supportsInterface");
        assertLt(used, ERC165_CHECKER_GAS, "cold supportsInterface exceeds ERC165Checker's budget");

        vm.revertToState(cold);
        assertTrue(ERC165Checker.supportsInterface(address(propAmm), type(IPropAMMFillable).interfaceId));
    }

    /// The router's blind probe quotes the order and half of it in one transaction. It searches
    /// further down only when both quotes return the same output, the mark of a venue that keeps
    /// what it cannot fill. Past its vault this one reverts instead, which the router reads as a
    /// dead point, so the probe here is always those two quotes. The one call it takes instead
    /// must cost less than both.
    function test_gas_quoteFillableIsCheaperThanTheBlindProbe() public {
        uint256 cold = vm.snapshotState();
        propAmm.quoteFillable(WETH, USDT, 500e18);
        uint256 fillable = vm.snapshotGasLastCall("quoteFillable");

        vm.revertToState(cold);
        propAmm.quote(WETH, USDT, 500e18);
        uint256 probeFull = vm.snapshotGasLastCall("quote");
        propAmm.quote(WETH, USDT, 250e18);
        uint256 probeHalf = vm.snapshotGasLastCall("quote_warm");

        assertLt(fillable, probeFull + probeHalf);
    }

    function test_gas_quoteFillableCostsLittleMoreThanAQuote() public {
        uint256 cold = vm.snapshotState();
        propAmm.quote(WETH, USDT, 500e18);
        uint256 quoted = vm.lastCallGas().gasTotalUsed;

        vm.revertToState(cold);
        propAmm.quoteFillable(WETH, USDT, 500e18);
        uint256 uncapped = vm.lastCallGas().gasTotalUsed;

        // Capped by the vault: the same work, priced at the smaller fill.
        vm.revertToState(cold);
        propAmm.quoteFillable(WETH, USDT, 10_000e18);
        uint256 capped = vm.snapshotGasLastCall("quoteFillable_capped");

        assertLt(uncapped - quoted, FILLABLE_OVERHEAD_BUDGET, "uncapped overhead over quote");
        assertLt(capped - quoted, FILLABLE_OVERHEAD_BUDGET, "capped overhead over quote");
    }

    /// `IPropAMM` offers `isActive` as a fast path: a router can probe it before it pays for a
    /// quote. The probe answers what `quote` would, so on a live pair it costs about what a quote
    /// does, and the quote that follows in the same transaction finds the quote, the tokens and
    /// the vault warm. Probing first must cost little more than quoting alone, or the fast
    /// path would not be one.
    function test_gas_isActiveThenQuoteCostsLittleMoreThanAQuote() public {
        uint256 cold = vm.snapshotState();
        propAmm.quote(WETH, USDT, 500e18);
        uint256 quoted = vm.lastCallGas().gasTotalUsed;

        vm.revertToState(cold);
        bool active = propAmm.isActive(WETH, USDT);
        uint256 probe = vm.snapshotGasLastCall("isActive");
        propAmm.quote(WETH, USDT, 500e18);
        uint256 afterProbe = vm.snapshotGasLastCall("quote_afterIsActive");

        assertTrue(active);
        assertLt(probe + afterProbe - quoted, PROBE_OVERHEAD_BUDGET, "probing first costs too much over a quote");
    }

    /// A cold quote reads the instance's own storage and nothing else.
    function test_gas_quoteReadsNoRegistry() public view {
        propAmm.quote(WETH, USDT, 500e18);
        assertLt(vm.lastCallGas().gasTotalUsed, QUOTE_BUDGET, "cold quote exceeds its budget");
    }

    /// The updater's transaction for one pair, a block after the last.
    function test_gas_updateOnePair() public {
        _nextBlock();
        (uint256 header, uint256[] memory ext) = _quote(6e14, 1601e18);
        uint64 ts = uint64(vm.getBlockTimestamp());
        vm.prank(updater);
        propAmm.update(keys[0], header, ts, ext, "");
        uint256 used = vm.snapshotGasLastCall("update");
        uint256 txGas = 21_000 + _calldataGas(abi.encodeCall(PropAMM.update, (keys[0], header, ts, ext, ""))) + used;
        assertLt(txGas, UPDATE_TX_GAS_BUDGET, "an update transaction exceeds the gas the signer alert prices");
    }

    /// The same with a `mid` too wide for the header: one more slot written.
    function test_gas_updateOnePairWithAWideMid() public {
        _nextBlock();
        (uint256 header, uint256[] memory ext) = _quote(6e14, 1e40 + 1);

        uint64 ts = uint64(vm.getBlockTimestamp());
        vm.prank(updater);
        propAmm.update(keys[1], header, ts, ext, "");
        uint256 used = vm.snapshotGasLastCall("update_wideMid");
        uint256 txGas = 21_000 + _calldataGas(abi.encodeCall(PropAMM.update, (keys[1], header, ts, ext, ""))) + used;
        assertLt(txGas, UPDATE_TX_GAS_BUDGET, "a wide-mid update transaction exceeds the gas the signer alert prices");
    }

    /// EIP-2028: 4 gas a zero byte, 16 a nonzero one.
    function _calldataGas(bytes memory data) internal pure returns (uint256 gas) {
        for (uint256 i = 0; i < data.length; i++) {
            gas += data[i] == 0 ? 4 : 16;
        }
    }

    /// The same with a retail delta, as a pair that has one sends it every block: one more slot
    /// written, over the one the last block's quote left.
    function test_gas_updateOnePairWithARetailDelta() public {
        _nextBlock();
        (uint256 header, uint256[] memory ext) = _quoteWithRetail(6e14, 3e14, 1601e18);

        vm.prank(updater);
        propAmm.update(keys[0], header, uint64(vm.getBlockTimestamp()), ext, "");
        vm.snapshotGasLastCall("update_retailDelta");
    }

    /// Four pairs in one transaction, against four transactions of `update`: one proxy call and
    /// one base cost instead of four.
    function test_gas_updateManyFourPairs() public {
        _nextBlock();
        (uint256 header,) = _quote(6e14, 1601e18);
        uint256[] memory headers = new uint256[](keys.length);
        for (uint256 i = 0; i < keys.length; i++) {
            headers[i] = header;
        }
        uint256 cold = vm.snapshotState();

        vm.prank(updater);
        propAmm.updateMany(keys, headers, uint64(vm.getBlockTimestamp()), new uint256[](0), "");
        uint256 batch = vm.snapshotGasLastCall("updateMany_4");

        vm.revertToState(cold);
        vm.prank(updater);
        propAmm.update(keys[0], header, uint64(vm.getBlockTimestamp()), new uint256[](0), "");
        uint256 one = vm.lastCallGas().gasTotalUsed;
        // The batch's per-pair cost, past the first, is under a lone update's.
        assertLt(batch, 4 * one, "a batch of four costs as much as four updates");
    }

    /// The updater's transaction for a pair with a three-row size table: one more slot written.
    function test_gas_updateOnePairWithASizeTable() public {
        _nextBlock();
        (uint256 header, uint256[] memory ext) = _quoteWithTable(6e14, 1e18 + 1, _steps());
        uint64 ts = uint64(vm.getBlockTimestamp());
        vm.prank(updater);
        propAmm.update(keys[3], header, ts, ext, "");
        uint256 used = vm.snapshotGasLastCall("update_sizeTable");
        uint256 txGas = 21_000 + _calldataGas(abi.encodeCall(PropAMM.update, (keys[3], header, ts, ext, ""))) + used;
        assertLt(txGas, UPDATE_TX_GAS_BUDGET, "a size-table update transaction exceeds the gas the signer alert prices");
    }

    /// The most an update `quote-updater` sends can cost, for each gas limit it sets: a newly
    /// listed pair's first, with a wide `mid` and no table, the most rows a table of one, two or
    /// three words holds, or a table per side in two or three words, each with a retail delta and
    /// without, every slot it writes fresh, from cold, with the quote id it sends as `meta`.
    /// `quote-updater` checks each limit against these figures
    /// (`update::tests::the_gas_limit_covers_a_fresh_pairs_update`), and CI that the committed
    /// figures are the ones this test measures.
    function test_gas_updateAFreshPair() public {
        _freshUpdate(0, 0, false, "update_wideMid_fresh");
        _freshUpdate(6, 0, false, "update_sizeTable6_fresh");
        _freshUpdate(12, 0, false, "update_sizeTable12_fresh");
        _freshUpdate(18, 0, false, "update_sizeTable18_fresh");
        _freshUpdate(6, 6, false, "update_asymTable6_6_fresh");
        _freshUpdate(6, 12, false, "update_asymTable6_12_fresh");
        _freshUpdate(12, 6, false, "update_asymTable12_6_fresh");
        _freshUpdate(0, 0, true, "update_wideMid_retail_fresh");
        _freshUpdate(6, 0, true, "update_sizeTable6_retail_fresh");
        _freshUpdate(12, 0, true, "update_sizeTable12_retail_fresh");
        _freshUpdate(18, 0, true, "update_sizeTable18_retail_fresh");
        _freshUpdate(6, 6, true, "update_asymTable6_6_retail_fresh");
        _freshUpdate(6, 12, true, "update_asymTable6_12_retail_fresh");
        _freshUpdate(12, 6, true, "update_asymTable12_6_retail_fresh");
    }

    /// WBTC/WETH, listed here and not in `setUp`, its update with `n0` rows (none: no table),
    /// `n1` in a second table (none: one table for both sides) and, when `retail`, a retail delta,
    /// measured and then undone.
    function _freshUpdate(uint256 n0, uint256 n1, bool retail, string memory name) internal {
        uint256 before = vm.snapshotState();
        vm.prank(owner);
        propAmm.addPair(WBTC, WETH, vault);
        (uint256 header, uint256[] memory ext) =
            n0 == 0 ? _quote(6e14, 1e40) : _quoteWithTable(6e14, 1e40, _freshRows(n0, 0));
        if (retail) (header, ext) = _withRetail(header, ext, 2e14);
        if (n1 != 0) (header, ext) = _withSecondTable(header, ext, _freshRows(n1, 1));
        assertEq(ext.length, 1 + (n0 + 5) / 6 + (retail ? 1 : 0) + (n1 + 5) / 6);
        // `quote-updater`'s `meta`: version 1, then the quote id under tag 1, its largest.
        bytes memory meta = abi.encodePacked(uint8(1), uint8(1), type(uint64).max);
        // `addPair` warmed what the update reads; a transaction of its own starts cold. Read
        // before cooling: `vm.load` warms the slot it reads.
        address implementation = address(uint160(uint256(vm.load(address(propAmm), ERC1967Utils.IMPLEMENTATION_SLOT))));
        vm.cool(address(propAmm));
        vm.cool(implementation);
        vm.prank(updater);
        propAmm.update(_keyOf(WBTC, WETH), header, uint64(vm.getBlockTimestamp()), ext, meta);
        vm.snapshotGasLastCall(name);
        vm.revertToState(before);
    }

    /// `n` rows, row i ending at 5(i + 1)% and charging `from + i` bp: what `quote-updater`'s
    /// gas limit test publishes, a second side's table from 1 bp, so it differs from the first.
    function _freshRows(uint256 n, uint256 from) internal pure returns (uint256[] memory rows) {
        rows = new uint256[](n);
        for (uint256 i = 0; i < n; i++) {
            rows[i] = _row(i + 1 == n ? 0 : (i + 1) * 50_000, (from + i) * 100);
        }
    }

    /// Under `FLAG_ASYM_TABLE` a taker selling token0 reads its table as under one table; one
    /// selling token1 reads one cold slot more, the first table's first word, to find where its
    /// own starts.
    function test_gas_quoteUnderTablesBySide() public {
        uint256 cold = vm.snapshotState();
        propAmm.quote(WBTC, USDC, 1e8);
        uint256 side0 = vm.snapshotGasLastCall("quote_asymTable_side0");
        vm.revertToState(cold);
        propAmm.quote(USDC, WBTC, 60_000e6);
        uint256 side1 = vm.snapshotGasLastCall("quote_asymTable_side1");
        assertGe(side1, side0 + 2_100, "side 1 finds its table");
        assertLt(side1, side0 + 4_200, "side 1 reads more than the first table's first word");
    }

    /// A cold quote under a size table: the table's word and the vault's count of tokenOut are two more
    /// cold reads than a quote without one.
    function test_gas_quoteUnderASizeTable() public {
        propAmm.quote(USDC, USDT, 500e6);
        vm.snapshotGasLastCall("quote_sizeTable");
    }

    /// The same leg as `swap`, under the size table: it also rewrites the vault's count of tokenOut.
    function test_gas_swapUnderASizeTable() public {
        (uint256 fill, uint256 out) = propAmm.quoteFillable(USDC, USDT, 10_000_000e6);
        MockToken(USDC).mint(address(propAmm), fill);

        propAmm.swap(USDC, USDT, fill, out, trader, block.timestamp);
        vm.snapshotGasLastCall("swap_sizeTable");

        assertEq(MockToken(USDT).balanceOf(trader), out);
    }

    /// A leg the router places at the reported fill, for the record. Measured warm, as the router
    /// runs it: `quoteFillable` and the push come earlier in the same transaction.
    function test_gas_swapAtTheReportedFill() public {
        (uint256 fill, uint256 out) = propAmm.quoteFillable(WETH, USDT, 10_000e18);
        MockToken(WETH).mint(address(propAmm), fill); // the router's push

        propAmm.swap(WETH, USDT, fill, out, trader, block.timestamp);
        vm.snapshotGasLastCall("swap");

        assertEq(MockToken(USDT).balanceOf(trader), out);
    }

    /// The same leg as retail flow, through the Facilitator, for the record of what it costs
    /// over `swap`: taking the input from the caller, recovering the signer, the PropAMM's
    /// question to the Facilitator, the nonce's fresh storage word, and one more log.
    function test_gas_swapThroughTheFacilitator() public {
        (address signer, uint256 key) = makeAddrAndKey("venue");
        Facilitator facilitator = new Facilitator(owner);
        vm.startPrank(owner);
        propAmm.addRetailSigner(signer);
        propAmm.setFacilitator(address(facilitator));
        vm.stopPrank();

        // Half of what the vault fills at `delta`: at the retail delta the whole of it would pay
        // out more than the vault holds.
        (uint256 fill,) = propAmm.quoteFillable(WETH, USDT, 10_000e18);
        fill /= 2;
        IFacilitator.RetailAttestation memory attestation = IFacilitator.RetailAttestation({
            account: trader,
            tokenIn: WETH,
            tokenOut: USDT,
            maxAmountIn: fill,
            expiry: block.timestamp,
            nonce: 1,
            label: "app"
        });
        bytes32 structHash = keccak256(
            abi.encode(
                keccak256(
                    "RetailAttestation(address account,address tokenIn,address tokenOut,uint256 maxAmountIn,uint256 expiry,uint256 nonce,bytes32 label)"
                ),
                attestation
            )
        );
        (uint8 v, bytes32 r, bytes32 s) =
            vm.sign(key, keccak256(abi.encodePacked("\x19\x01", facilitator.domainSeparator(), structHash)));
        MockToken(WETH).mint(trader, fill);
        vm.prank(trader);
        MockToken(WETH).approve(address(facilitator), fill);
        uint256 plain = propAmm.quote(WETH, USDT, fill);

        vm.prank(trader);
        uint256 out = facilitator.swap(
            address(propAmm), WETH, USDT, fill, 0, trader, block.timestamp, attestation, abi.encodePacked(r, s, v)
        );
        vm.snapshotGasLastCall("swap_throughTheFacilitator");

        assertGt(out, plain);
        assertEq(MockToken(USDT).balanceOf(trader), out);
    }

    /// First 10% of the vault free, 10% to 30% at 2 bp, above that 5 bp.
    function _steps() internal pure returns (uint256[] memory r) {
        r = new uint256[](3);
        r[0] = _row(100_000, 0);
        r[1] = _row(300_000, 200);
        r[2] = _row(0, 500);
    }

    function _pushTable(uint256 key) internal {
        (uint256 header, uint256[] memory ext) = _quoteWithTable(5e14, 1e18, _steps());
        vm.prank(updater);
        propAmm.update(key, header, uint64(vm.getBlockTimestamp()), ext, "");
    }

    function _deployToken(address where, uint8 decimals) internal {
        vm.etch(where, address(new MockToken()).code);
        MockToken(where).setDecimals(decimals);
    }
}
