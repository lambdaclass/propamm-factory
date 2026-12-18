#!/usr/bin/env python3
"""Mutation run: plant one bug at a time in the contracts and require the tests to notice.

    python3 contracts/test/mutation/run_mutants.py            every mutant
    python3 contracts/test/mutation/run_mutants.py swap       the mutants whose name contains "swap"
    python3 contracts/test/mutation/run_mutants.py --list     their names

Each mutant below is one edit to a source file: a guard removed, a modifier dropped, an order
swapped. Where one bug takes two edits (a check made in two places), the mutant lists both.

A mutant is killed when `forge test` reports a failed test with it applied, and survives when
every test still passes, which means nothing in the suite depends on the line it broke. A
`forge test` that ends any other way (killed for memory on a small runner, a crash) is an
error, not a kill: it says nothing about the tests. The run exits 0 only if every mutant is
killed.

The sources are never edited in place. The run works on copies of `src/`, `test/` and
`foundry.toml` in a temporary directory, with `lib/` linked in, so an interrupted run leaves
the tree as it was.

A mutant's `old` text (each of them, if it has several) has to occur exactly once in its file and the mutated file has to
compile; either failing is an error in this list, not a kill. When a change to the contracts
breaks a mutant that way, fix the mutant here in the same change.
"""

import concurrent.futures
import json
import os
import pathlib
import queue
import shutil
import subprocess
import sys
import tempfile

CONTRACTS = pathlib.Path(__file__).resolve().parents[2]
PROPAMM = "src/PropAMM.sol"
FACTORY = "src/PropAMMFactory.sol"
FACILITATOR = "src/Facilitator.sol"


def drop(text):
    """A mutant that deletes `text`."""
    return (text, "")


def swap_lines(first, second):
    """A mutant that runs `second` before `first`: two adjacent statements, reordered."""
    return (f"{first}\n{second}", f"{second}\n{first}")


def open_to_anyone(signature):
    """A mutant that drops `onlyOwner` from the function with this signature."""
    return (f"{signature} external onlyOwner {{", f"{signature} external {{")


I8 = " " * 8
I12 = " " * 12

NOT_ATTESTED = "return (false, signer, account, nonce, label);"
UNSPENT = "$.nonces[signer][nonce >> 8] & (1 << (nonce & 0xff)) == 0"

# (name, file, (old, new)), or a list of (old, new) where one bug takes more than one edit.
MUTANTS = [
    # Owner-only functions, open to anyone.
    (
        "access: pause",
        PROPAMM,
        drop(f"{I8}require(msg.sender == owner() || isPauser[msg.sender], UnauthorizedPauser(msg.sender));\n"),
    ),
    (
        "access: pause refuses pausers",
        PROPAMM,
        ("msg.sender == owner() || isPauser[msg.sender]", "msg.sender == owner()"),
    ),
    ("access: unpause", PROPAMM, open_to_anyone("function unpause()")),
    ("access: addPauser", PROPAMM, open_to_anyone("function addPauser(address pauser)")),
    ("access: removePauser", PROPAMM, open_to_anyone("function removePauser(address pauser)")),
    ("access: addPair", PROPAMM, open_to_anyone("function addPair(address tokenX, address tokenY, address vault)")),
    (
        "access: setPairVault",
        PROPAMM,
        open_to_anyone("function setPairVault(address tokenX, address tokenY, address vault)"),
    ),
    ("access: removePair", PROPAMM, open_to_anyone("function removePair(address tokenX, address tokenY)")),
    ("access: setOracle", PROPAMM, open_to_anyone("function setOracle(address newOracle)")),
    ("access: addUpdater", PROPAMM, open_to_anyone("function addUpdater(address updater)")),
    ("access: removeUpdater", PROPAMM, open_to_anyone("function removeUpdater(address updater)")),
    (
        "access: removeUpdaterFrom",
        PROPAMM,
        open_to_anyone("function removeUpdaterFrom(address registry, address updater)"),
    ),
    (
        "access: withdrawERC20",
        PROPAMM,
        open_to_anyone("function withdrawERC20(address token, address to, uint256 amount)"),
    ),
    ("access: upgrade", PROPAMM, ("internal override onlyOwner {}", "internal override {}")),
    ("access: disableCreation", FACTORY, open_to_anyone("function disableCreation()")),
    # swap's guards.
    ("swap: ignores its deadline", PROPAMM, drop(f"{I8}require(deadline >= block.timestamp, Expired());\n")),
    (
        "swap: ignores minAmountOut",
        PROPAMM,
        # Checked against the quote before anything moves and against the delivery after it.
        # Either check alone still refuses a normal token's shortfall, so the bug is both gone.
        [
            drop(f"{I8}require(realAmountOut >= minAmountOut, InsufficientOutput(minAmountOut, realAmountOut));\n"),
            drop(f"{I8}require(delivered >= minAmountOut, InsufficientOutput(minAmountOut, delivered));\n"),
        ],
    ),
    ("swap: takes a zero amountIn", PROPAMM, drop(f"{I8}require(amountIn != 0, ZeroAmountIn());\n")),
    ("swap: settles for zero output", PROPAMM, drop(f"{I8}require(realAmountOut != 0, ZeroAmountOut());\n")),
    (
        "swap: pays the zero address",
        PROPAMM,
        drop(f"{I8}require(recipient != address(0), InvalidRecipient(recipient));\n"),
    ),
    (
        "swap: pays the pair's own vault",
        PROPAMM,
        drop(f"{I8}require(recipient != vault, InvalidRecipient(recipient));\n"),
    ),
    (
        "swap: refuses the instance as recipient",
        PROPAMM,
        (
            f"{I8}require(recipient != address(0), InvalidRecipient(recipient));\n",
            f"{I8}require(recipient != address(0) && recipient != address(this), InvalidRecipient(recipient));\n",
        ),
    ),
    (
        "swap: runs while paused",
        PROPAMM,
        (
            f"override nonReentrant whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}bool retail = _spendAttestation(tokenIn, tokenOut, amountIn, recipient);",
            f"override nonReentrant returns (uint256 amountOut) {{\n"
            f"{I8}bool retail = _spendAttestation(tokenIn, tokenOut, amountIn, recipient);",
        ),
    ),
    (
        "swap: can be re-entered",
        PROPAMM,
        (
            f"override nonReentrant whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}bool retail = _spendAttestation(tokenIn, tokenOut, amountIn, recipient);",
            f"override whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}bool retail = _spendAttestation(tokenIn, tokenOut, amountIn, recipient);",
        ),
    ),
    (
        "swapPull: runs while paused",
        PROPAMM,
        (
            f"override nonReentrant whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, msg.sender, false);",
            f"override nonReentrant returns (uint256 amountOut) {{\n"
            f"{I8}return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, msg.sender, false);",
        ),
    ),
    (
        "swapPull: can be re-entered",
        PROPAMM,
        (
            f"override nonReentrant whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, msg.sender, false);",
            f"override whenNotPaused returns (uint256 amountOut) {{\n"
            f"{I8}return _swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline, msg.sender, false);",
        ),
    ),
    (
        "swap: logs Swapped before delivering",
        PROPAMM,
        (
            f"{I8}uint256 before = IERC20(tokenOut).balanceOf(recipient);\n"
            f"{I8}IERC20(tokenOut).safeTransferFrom(vault, recipient, realAmountOut);\n"
            f"{I8}uint256 delivered = IERC20(tokenOut).balanceOf(recipient) - before;\n"
            f"{I8}require(delivered >= minAmountOut, InsufficientOutput(minAmountOut, delivered));\n\n"
            f"{I8}emit Swapped(msg.sender, tokenIn, tokenOut, amountIn, delivered, recipient);\n",
            f"{I8}uint256 before = IERC20(tokenOut).balanceOf(recipient);\n"
            f"{I8}emit Swapped(msg.sender, tokenIn, tokenOut, amountIn, realAmountOut, recipient);\n"
            f"{I8}IERC20(tokenOut).safeTransferFrom(vault, recipient, realAmountOut);\n"
            f"{I8}uint256 delivered = IERC20(tokenOut).balanceOf(recipient) - before;\n"
            f"{I8}require(delivered >= minAmountOut, InsufficientOutput(minAmountOut, delivered));\n",
        ),
    ),
    (
        "swap: a short delivery passes minAmountOut",
        PROPAMM,
        drop(f"{I8}require(delivered >= minAmountOut, InsufficientOutput(minAmountOut, delivered));\n"),
    ),
    (
        "swap: reports the quote, not what arrived",
        PROPAMM,
        (
            f"{I8}emit Swapped(msg.sender, tokenIn, tokenOut, amountIn, delivered, recipient);\n\n"
            f"{I8}return delivered;",
            f"{I8}emit Swapped(msg.sender, tokenIn, tokenOut, amountIn, realAmountOut, recipient);\n\n"
            f"{I8}return realAmountOut;",
        ),
    ),
    # The pause, on the paths that read.
    (
        "pause: quote answers",
        PROPAMM,
        (f"{I8}whenNotPaused\n{I8}returns (uint256 amountOut)", f"{I8}returns (uint256 amountOut)"),
    ),
    (
        "pause: quoteFillable answers",
        PROPAMM,
        (
            f"{I8}whenNotPaused\n{I8}returns (uint256 fillableAmountIn, uint256 amountOut)",
            f"{I8}returns (uint256 fillableAmountIn, uint256 amountOut)",
        ),
    ),
    ("pause: isActive stays true", PROPAMM, drop(f"{I8}if (paused()) return false;\n")),
    (
        "pause: addPauser for a pauser it already has",
        PROPAMM,
        drop(f"{I8}require(!isPauser[pauser], PauserAlreadyAuthorized(pauser));\n"),
    ),
    (
        "pause: removePauser for an account that is not a pauser",
        PROPAMM,
        drop(f"{I8}require(isPauser[pauser], PauserNotAuthorized(pauser));\n"),
    ),
    ("pause: addPauser grants nothing", PROPAMM, drop(f"{I8}isPauser[pauser] = true;\n")),
    ("pause: removePauser leaves the pauser in", PROPAMM, drop(f"{I8}isPauser[pauser] = false;\n")),
    # isActive, which makes quote's checks by hand so that it never reverts.
    ("isActive: answers for an unlisted pair", PROPAMM, drop(f"{I8}if (vault == address(0)) return false;\n")),
    (
        "isActive: does not read the registry's answer",
        PROPAMM,
        ("if (!ok || !_canPriceFrom(ret)) return false;", "if (!ok) return false;"),
    ),
    (
        "isActive: reads the answer of a registry that reverted",
        PROPAMM,
        ("if (!ok || !_canPriceFrom(ret)) return false;", "if (!_canPriceFrom(ret)) return false;"),
    ),
    (
        "isActive: an empty vault is active",
        PROPAMM,
        ("return ok && ret.length >= 32 && abi.decode(ret, (uint256)) != 0;", "return ok && ret.length >= 32;"),
    ),
    (
        "isActive: decodes a balance that is not there",
        PROPAMM,
        (
            "return ok && ret.length >= 32 && abi.decode(ret, (uint256)) != 0;",
            "return ok && abi.decode(ret, (uint256)) != 0;",
        ),
    ),
    (
        "isActive: decodes an answer too short for two slots",
        PROPAMM,
        drop(f"{I8}if (answer.length < 160) return false;\n"),
    ),
    (
        "isActive: takes the slots from any offset",
        PROPAMM,
        ("bool wellFormed = offset == 64 && count >= 2 &&", "bool wellFormed = count >= 2 &&"),
    ),
    (
        "isActive: takes fewer than two slots",
        PROPAMM,
        ("bool wellFormed = offset == 64 && count >= 2 &&", "bool wellFormed = offset == 64 &&"),
    ),
    (
        "isActive: takes slots the answer does not hold",
        PROPAMM,
        (" && count <= (answer.length - 96) / 32;", ";"),
    ),
    (
        "isActive: ignores the stamp",
        PROPAMM,
        ("return wellFormed && stamp == uint32(block.timestamp) &&", "return wellFormed &&"),
    ),
    (
        "isActive: compares the stamp's low 32 bits only",
        PROPAMM,
        (
            "return wellFormed && stamp == uint32(block.timestamp) &&",
            "return wellFormed && uint32(stamp) == uint32(block.timestamp) &&",
        ),
    ),
    (
        "isActive: takes a delta of one or more",
        PROPAMM,
        (" && delta < SPREAD_SCALE && mid != 0;", " && mid != 0;"),
    ),
    ("isActive: takes a zero mid", PROPAMM, (" && delta < SPREAD_SCALE && mid != 0;", " && delta < SPREAD_SCALE;")),
    # What a price has to be before it is quoted from.
    (
        "price: any past update is read",
        PROPAMM,
        (
            "oracle.getState(pairKey, uint32(block.timestamp), uint32(block.timestamp));",
            "oracle.getState(pairKey, 0, type(uint32).max);",
        ),
    ),
    (
        "price: the stamp is not checked",
        PROPAMM,
        drop(f"{I8}require(updatedAt == uint32(block.timestamp), StaleOracleData(pairKey, updatedAt));\n"),
    ),
    (
        "price: too few slots",
        PROPAMM,
        drop(f"{I8}require(slots.length >= 2, InsufficientOracleData(pairKey, slots.length));\n"),
    ),
    ("price: delta of one or more", PROPAMM, drop(f"{I8}require(p.delta < SPREAD_SCALE, SpreadTooWide(p.delta));\n")),
    ("price: delta is read with the retail delta above it", PROPAMM, ("p.delta = slots[0] & DELTA_MASK;", "p.delta = slots[0];")),
    ("isActive: reads the retail delta as delta", PROPAMM, drop(f"{I8}delta &= DELTA_MASK;\n")),
    # Retail flow: the price.
    (
        "retail: everyone is priced at the retail delta",
        PROPAMM,
        (f"{I8}if (retail) {{\n{I12}uint256 retailField", f"{I8}{{\n{I12}uint256 retailField"),
    ),
    (
        "retail: a retail delta that is not set is read",
        PROPAMM,
        ("if (retailField & RETAIL_SET != 0) {", "{"),
    ),
    (
        "retail: a retail delta above delta is priced from",
        PROPAMM,
        drop(f"{I8}{I8}require(retailDelta <= p.delta, RetailDeltaAboveDelta(retailDelta, p.delta));\n"),
    ),
    (
        "retail: a swap with an attestation behind it fills at delta",
        PROPAMM,
        ("recipient, deadline, address(this), retail);", "recipient, deadline, address(this), false);"),
    ),
    (
        "retail: every swap fills at the retail delta",
        PROPAMM,
        ("recipient, deadline, address(this), retail);", "recipient, deadline, address(this), true);"),
    ),
    (
        "retail: quote prices a retail swap at delta",
        PROPAMM,
        ("return _quote(tokenIn, tokenOut, amountIn, retail);", "return _quote(tokenIn, tokenOut, amountIn, false);"),
    ),
    (
        "retail: quoteFillable sizes a retail swap at delta",
        PROPAMM,
        ("return _quoteFillable(tokenIn, tokenOut, amountIn, retail);",
         "return _quoteFillable(tokenIn, tokenOut, amountIn, false);"),
    ),
    # Retail flow: what the PropAMM takes from its Facilitator.
    (
        "retail: a facilitator that reverts is read",
        PROPAMM,
        (f"if (!ok || answer.length < 256) {NOT_ATTESTED}", f"if (answer.length < 256) {NOT_ATTESTED}"),
    ),
    (
        "retail: a short answer is decoded",
        PROPAMM,
        (f"if (!ok || answer.length < 256) {NOT_ATTESTED}", f"if (!ok) {NOT_ATTESTED}"),
    ),
    (
        "retail: an attestation for another tokenIn counts",
        PROPAMM,
        ("retail = attestedIn == tokenIn && ", "retail = "),
    ),
    (
        "retail: an attestation for another tokenOut counts",
        PROPAMM,
        ("attestedOut == tokenOut && amountIn", "amountIn"),
    ),
    (
        "retail: an attestation covers any amount",
        PROPAMM,
        ("amountIn <= maxAmountIn && trusted", "trusted"),
    ),
    (
        "retail: an attestation does not cover its own maximum",
        PROPAMM,
        ("amountIn <= maxAmountIn", "amountIn < maxAmountIn"),
    ),
    (
        "retail: anyone's signature counts",
        PROPAMM,
        (f"&& trusted\n{I12}&& {UNSPENT};", f"\n{I12}&& {UNSPENT};"),
    ),
    (
        "retail: the Facilitator's list overrides the instance's own",
        PROPAMM,
        drop(f"{I8}if ($.signerCount > 0) trusted = $.signers[signer];\n"),
    ),
    (
        "retail: a spent nonce is taken again",
        PROPAMM,
        (f"&& trusted\n{I12}&& {UNSPENT};", "&& trusted;"),
    ),
    (
        "retail: a nonce is never spent",
        PROPAMM,
        drop(f"{I8}_retail().nonces[signer][nonce >> 8] |= 1 << (nonce & 0xff);\n"),
    ),
    (
        "retail: spending a nonce spends its whole word",
        PROPAMM,
        ("_retail().nonces[signer][nonce >> 8] |= 1 << (nonce & 0xff);",
         "_retail().nonces[signer][nonce >> 8] = type(uint256).max;"),
    ),
    (
        "retail: nonces are shared between signers",
        PROPAMM,
        [
            (UNSPENT, "$.nonces[address(0)][nonce >> 8] & (1 << (nonce & 0xff)) == 0"),
            ("_retail().nonces[signer][nonce >> 8] |=", "_retail().nonces[address(0)][nonce >> 8] |="),
        ],
    ),
    (
        "retail: a swap that is not retail spends a nonce and logs a fill",
        PROPAMM,
        ("if (!retail || (msg.sender", "if ((msg.sender"),
    ),
    (
        "retail: a caller other than the Facilitator may pay anyone",
        PROPAMM,
        (
            "if (!retail || (msg.sender != _retail().facilitator && recipient != account)) return false;",
            "if (!retail) return false;",
        ),
    ),
    (
        "retail: the Facilitator itself must pay the account",
        PROPAMM,
        (
            "if (!retail || (msg.sender != _retail().facilitator && recipient != account)) return false;",
            "if (!retail || recipient != account) return false;",
        ),
    ),
    (
        "retail: a fill does not log its signer",
        PROPAMM,
        drop(f"{I8}emit RetailFill(signer, account, nonce, label);\n"),
    ),
    # Retail flow: what it takes for an attestation to hold at the Facilitator.
    (
        "facilitator: an expired attestation holds",
        FACILITATOR,
        drop(f"{I8}if (a.expiry < block.timestamp) return;\n"),
    ),
    (
        "facilitator: an attestation expires a second early",
        FACILITATOR,
        ("if (a.expiry < block.timestamp) return;", "if (a.expiry <= block.timestamp) return;"),
    ),
    (
        "facilitator: an attestation for another tokenIn holds",
        FACILITATOR,
        ("if (a.tokenIn != tokenIn || a.tokenOut != tokenOut) return;", "if (a.tokenOut != tokenOut) return;"),
    ),
    (
        "facilitator: an attestation for another tokenOut holds",
        FACILITATOR,
        ("if (a.tokenIn != tokenIn || a.tokenOut != tokenOut) return;", "if (a.tokenIn != tokenIn) return;"),
    ),
    (
        "facilitator: an attestation covers any amount",
        FACILITATOR,
        drop(f"{I8}if (amountIn > a.maxAmountIn) return;\n"),
    ),
    (
        "facilitator: an attestation does not cover its own maximum",
        FACILITATOR,
        ("if (amountIn > a.maxAmountIn) return;", "if (amountIn >= a.maxAmountIn) return;"),
    ),
    (
        "facilitator: an attestation holds for anyone",
        FACILITATOR,
        drop(f"{I8}if (a.account != msg.sender && a.account != recipient) return;\n"),
    ),
    (
        "facilitator: the account may not call",
        FACILITATOR,
        ("if (a.account != msg.sender && a.account != recipient) return;", "if (a.account != recipient) return;"),
    ),
    (
        "facilitator: the account may not receive",
        FACILITATOR,
        ("if (a.account != msg.sender && a.account != recipient) return;", "if (a.account != msg.sender) return;"),
    ),
    (
        "facilitator: a malformed signature holds",
        FACILITATOR,
        drop(f"{I8}if (err != ECDSA.RecoverError.NoError) return;\n"),
    ),
    (
        "facilitator: an attestation is good through every facilitator",
        FACILITATOR,
        ('keccak256("1"), block.chainid, address(this))', 'keccak256("1"), block.chainid, address(0))'),
    ),
    (
        "facilitator: an attestation is good on every chain",
        FACILITATOR,
        ('keccak256("1"), block.chainid, address(this))', 'keccak256("1"), uint256(1), address(this))'),
    ),
    # Retail flow: what the Facilitator reports, and when.
    ("facilitator: reports its caller as the account", FACILITATOR, ("_account = a.account;", "_account = msg.sender;")),
    ("facilitator: reports no signer", FACILITATOR, drop(f"{I8}_signer = signer;\n")),
    ("facilitator: reports no nonce", FACILITATOR, drop(f"{I8}_nonce = a.nonce;\n")),
    ("facilitator: reports no label", FACILITATOR, drop(f"{I8}_label = a.label;\n")),
    ("facilitator: reports no tokenIn", FACILITATOR, drop(f"{I8}_tokenIn = a.tokenIn;\n")),
    ("facilitator: reports no tokenOut", FACILITATOR, drop(f"{I8}_tokenOut = a.tokenOut;\n")),
    ("facilitator: reports no maximum", FACILITATOR, drop(f"{I8}_maxAmountIn = a.maxAmountIn;\n")),
    ("facilitator: reports every signer as trusted", FACILITATOR, ("trustedSigners[_signer], _tokenIn", "true, _tokenIn")),
    # Retail flow: the Facilitator's trusted signers.
    ("access: addTrustedSigner", FACILITATOR, open_to_anyone("function addTrustedSigner(address signer)")),
    ("access: removeTrustedSigner", FACILITATOR, open_to_anyone("function removeTrustedSigner(address signer)")),
    (
        "facilitator: the zero address is trusted",
        FACILITATOR,
        drop(f"{I8}require(signer != address(0), InvalidTrustedSigner());\n"),
    ),
    (
        "facilitator: a trusted signer is added twice",
        FACILITATOR,
        drop(f"{I8}require(!trustedSigners[signer], TrustedSignerAlreadyAdded(signer));\n"),
    ),
    ("facilitator: a removed trusted signer stays", FACILITATOR, drop(f"{I8}trustedSigners[signer] = false;\n")),
    (
        "facilitator: removing a signer that is not trusted is logged",
        FACILITATOR,
        drop(f"{I8}require(trustedSigners[signer], NotTrustedSigner(signer));\n"),
    ),
    (
        "facilitator: answers when no attestation holds",
        FACILITATOR,
        drop(f"{I8}require(_attested, NoAttestation());\n"),
    ),
    (
        "facilitator: the attestation stands while the input moves",
        FACILITATOR,
        swap_lines(
            f"{I8}IERC20(tokenIn).safeTransferFrom(msg.sender, propAMM, amountIn);",
            f"{I8}_present(attestation_, signature, tokenIn, tokenOut, amountIn, recipient);",
        ),
    ),
    (
        "facilitator: keeps the input",
        FACILITATOR,
        ("safeTransferFrom(msg.sender, propAMM, amountIn);", "safeTransferFrom(msg.sender, address(this), amountIn);"),
    ),
    (
        "facilitator: an attestation outlives its swap",
        FACILITATOR,
        (
            f"IPropAMM(propAMM).swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline);\n{I8}_attested = false;\n",
            "IPropAMM(propAMM).swap(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline);\n",
        ),
    ),
    (
        "facilitator: an attestation outlives its swapV1",
        FACILITATOR,
        (
            f".swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
            ".swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n",
        ),
    ),
    (
        "facilitator: an attestation outlives its swapViaVenueV1",
        FACILITATOR,
        (
            f".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
            ".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n",
        ),
    ),
    (
        "facilitator: an attestation outlives its quoteV1",
        FACILITATOR,
        (
            f".quoteV1(tokenIn, tokenOut, amount);\n{I8}_attested = false;\n",
            ".quoteV1(tokenIn, tokenOut, amount);\n",
        ),
    ),
    (
        "facilitator: an attestation outlives its quoteVenueV1",
        FACILITATOR,
        (
            f".quoteVenueV1(venue, tokenIn, tokenOut, amount);\n{I8}_attested = false;\n",
            ".quoteVenueV1(venue, tokenIn, tokenOut, amount);\n",
        ),
    ),
    (
        "facilitator: swapV1 leaves the router approved",
        FACILITATOR,
        (
            f".swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n"
            f"{I8}IERC20(tokenIn).forceApprove(router, 0);\n",
            f".swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
        ),
    ),
    (
        "facilitator: swapViaVenueV1 leaves the router approved",
        FACILITATOR,
        (
            f".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n"
            f"{I8}IERC20(tokenIn).forceApprove(router, 0);\n",
            f".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
        ),
    ),
    (
        "facilitator: quoteV1 can be entered during a swap",
        FACILITATOR,
        (
            "external override nonReentrant returns (uint256 bestQuote, address venue) {",
            "external override returns (uint256 bestQuote, address venue) {",
        ),
    ),
    (
        "facilitator: quoteVenueV1 can be entered during a swap",
        FACILITATOR,
        (
            "external override nonReentrant returns (uint256 amountOut, address quotedVenue) {",
            "external override returns (uint256 amountOut, address quotedVenue) {",
        ),
    ),
    (
        "facilitator: an attestation outlives its quote",
        FACILITATOR,
        (
            f"IPropAMM(propAMM).quote(tokenIn, tokenOut, amountIn);\n{I8}_attested = false;\n",
            "IPropAMM(propAMM).quote(tokenIn, tokenOut, amountIn);\n",
        ),
    ),
    (
        "facilitator: an attestation outlives its quoteFillable",
        FACILITATOR,
        (
            f"quoteFillable(tokenIn, tokenOut, amountIn);\n{I8}_attested = false;\n",
            "quoteFillable(tokenIn, tokenOut, amountIn);\n",
        ),
    ),
    (
        "facilitator: swap can be re-entered",
        FACILITATOR,
        (
            f"external override nonReentrant returns (uint256 amountOut) {{\n{I8}IERC20(tokenIn)",
            f"external override returns (uint256 amountOut) {{\n{I8}IERC20(tokenIn)",
        ),
    ),
    (
        "facilitator: quote can be entered during a swap",
        FACILITATOR,
        (
            f"external override nonReentrant returns (uint256 amountOut) {{\n{I8}_present(",
            f"external override returns (uint256 amountOut) {{\n{I8}_present(",
        ),
    ),
    (
        "facilitator: quoteFillable can be entered during a swap",
        FACILITATOR,
        (
            "external override nonReentrant returns (uint256 fillableAmountIn, uint256 amountOut) {",
            "external override returns (uint256 fillableAmountIn, uint256 amountOut) {",
        ),
    ),
    (
        "retail: state moves off its namespace",
        PROPAMM,
        ("0xad4b548462be47602120b25424457b0f2bd449a5ba68a7b955fe60f3c8607b00", "0xad4b548462be47602120b25424457b0f2bd449a5ba68a7b955fe60f3c8607c00"),
    ),
    # Retail flow: the signers and the Facilitators.
    ("access: addRetailSigner", PROPAMM, open_to_anyone("function addRetailSigner(address signer)")),
    ("access: removeRetailSigner", PROPAMM, open_to_anyone("function removeRetailSigner(address signer)")),
    (
        "retail: the zero address is added as a signer",
        PROPAMM,
        drop(f"{I8}require(signer != address(0), InvalidRetailSigner());\n"),
    ),
    (
        "retail: a signer is added twice",
        PROPAMM,
        drop(f"{I8}require(!$.signers[signer], RetailSignerAlreadyAdded(signer));\n"),
    ),
    (
        "retail: a removed signer stays",
        PROPAMM,
        drop(f"{I8}$.signers[signer] = false;\n"),
    ),
    (
        "retail: removing a signer that is not one is logged",
        PROPAMM,
        (
            f"{I8}require($.signers[signer], NotRetailSigner(signer));\n{I8}$.signers[signer] = false;\n",
            f"{I8}$.signers[signer] = false;\n",
        ),
    ),
    ("retail: adding a signer leaves the count", PROPAMM, drop(f"{I8}$.signerCount++;\n")),
    ("retail: removing a signer leaves the count", PROPAMM, drop(f"{I8}$.signerCount--;\n")),
    ("access: setFacilitator", PROPAMM, open_to_anyone("function setFacilitator(address facilitator)")),
    (
        "retail: a contract that is not a facilitator is set",
        PROPAMM,
        ("|| ERC165Checker.supportsInterface(facilitator, type(IFacilitator).interfaceId),", "|| true,"),
    ),
    (
        "retail: the facilitator cannot be unset",
        PROPAMM,
        ("facilitator == address(0) || ERC165Checker", "ERC165Checker"),
    ),
    (
        "facilitator: does not report IFacilitator",
        FACILITATOR,
        ("interfaceId == type(IFacilitator).interfaceId || ", ""),
    ),
    (
        "retail: the same facilitator is set again",
        PROPAMM,
        drop(f"{I8}require(facilitator != $.facilitator, FacilitatorUnchanged(facilitator));\n"),
    ),
    ("retail: setting a facilitator keeps the old one", PROPAMM, drop(f"{I8}$.facilitator = facilitator;\n")),
    ("price: zero mid", PROPAMM, drop(f"{I8}require(mid != 0, InvalidMid(pairKey));\n")),
    ("price: empty vault", PROPAMM, drop(f"{I8}require(p.vaultBalance != 0, EmptyVault(tokenOut));\n")),
    ("price: spread reaches one", PROPAMM, drop(f"{I8}require(spread < SPREAD_SCALE, SpreadTooWide(spread));\n")),
    (
        "price: more than the vault holds",
        PROPAMM,
        drop(
            f"{I8}require(amountOut <= p.vaultBalance, "
            "InsufficientVaultBalance(tokenOut, amountOut, p.vaultBalance));\n"
        ),
    ),
    (
        "price: no impact charged",
        PROPAMM,
        ("return Math.mulDiv(IMPACT_FACTOR, midAmountOut, vaultBalance);", "return 0;"),
    ),
    (
        "price: an unlisted pair",
        PROPAMM,
        drop(f"{I8}require(vault != address(0), UnsupportedPair(tokenX, tokenY));\n"),
    ),
    # quoteFillable's sizing.
    (
        "fillable: ignores the allowance",
        PROPAMM,
        (
            "Math.min(p.vaultBalance, IERC20(tokenOut).allowance(p.vault, address(this)));",
            "p.vaultBalance;",
        ),
    ),
    ("fillable: offers a fill that pays nothing", PROPAMM, drop(f"{I8}if (amountOut == 0) fillableAmountIn = 0;\n")),
    # Pair management.
    (
        "pairs: addPair takes a zero vault",
        PROPAMM,
        (
            f"{I8}require(vault != address(0), NoVault(token0, token1));\n{I8}require(token0.code.length > 0",
            f"{I8}require(token0.code.length > 0",
        ),
    ),
    (
        "pairs: addPair pairs a token with itself",
        PROPAMM,
        drop(f"{I8}require(token0 != token1, IdenticalTokens(token0));\n"),
    ),
    (
        "pairs: addPair lists a token0 without code",
        PROPAMM,
        drop(f"{I8}require(token0.code.length > 0, NotAToken(token0));\n"),
    ),
    (
        "pairs: addPair lists a token1 without code",
        PROPAMM,
        drop(f"{I8}require(token1.code.length > 0, NotAToken(token1));\n"),
    ),
    (
        "pairs: addPair lists a token0 with too many decimals",
        PROPAMM,
        drop(f"{I8}require(decimals0 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token0, decimals0));\n"),
    ),
    (
        "pairs: addPair lists a token1 with too many decimals",
        PROPAMM,
        drop(f"{I8}require(decimals1 <= MAX_TOKEN_DECIMALS, UnsupportedDecimals(token1, decimals1));\n"),
    ),
    (
        "pairs: setPairVault takes a zero vault",
        PROPAMM,
        (
            f"{I8}require(vault != address(0), NoVault(token0, token1));\n"
            f"{I8}require(vault != pairVaults[pairKey]",
            f"{I8}require(vault != pairVaults[pairKey]",
        ),
    ),
    (
        "pairs: addPair lists a pair twice",
        PROPAMM,
        drop(f"{I8}require(pairVaults[pairKey] == address(0), PairAlreadyExists(token0, token1));\n"),
    ),
    (
        "pairs: setPairVault to the same vault",
        PROPAMM,
        drop(f"{I8}require(vault != pairVaults[pairKey], VaultUnchanged(token0, token1, vault));\n"),
    ),
    (
        "pairs: owner calls on an unlisted pair",
        PROPAMM,
        drop(f"{I8}require(pairVaults[pairKey] != address(0), UnsupportedPair(tokenX, tokenY));\n"),
    ),
    # The registry: which one, and which updater changes are real.
    (
        "oracle: initialize takes an address without code",
        PROPAMM,
        drop(f"{I8}require(oracle_.code.length > 0, InvalidOracle(oracle_));\n"),
    ),
    (
        "oracle: setOracle takes an address without code",
        PROPAMM,
        drop(f"{I8}require(newOracle.code.length > 0, InvalidOracle(newOracle));\n"),
    ),
    (
        "oracle: setOracle to the registry it already has",
        PROPAMM,
        drop(f"{I8}require(newOracle != address(oracle), OracleUnchanged(newOracle));\n"),
    ),
    (
        "updaters: a key the registry has is added again",
        PROPAMM,
        drop(
            f"{I8}require(!registry.isUpdater(address(this), updater), "
            "UpdaterAlreadyAuthorized(address(registry), updater));\n"
        ),
    ),
    (
        "updaters: a key the registry does not have is revoked",
        PROPAMM,
        drop(f"{I12}require(authorized, UpdaterNotAuthorized(address(registry), updater));\n"),
    ),
    (
        "updaters: revokes on an address without code",
        PROPAMM,
        drop(f"{I8}require(address(registry).code.length > 0, InvalidOracle(address(registry)));\n"),
    ),
    # Events: what is logged, and that it is logged before the call it announces.
    ("events: initialize omits the oracle", PROPAMM, drop(f"{I8}emit OracleChanged(oracle_);\n")),
    (
        "events: an added updater is not logged",
        PROPAMM,
        drop(f"{I8}emit UpdaterAuthorized(updater, address(registry));\n"),
    ),
    (
        "events: a revoked updater is not logged",
        PROPAMM,
        drop(f"{I8}emit UpdaterRevoked(updater, address(registry));\n"),
    ),
    (
        "events: an added updater is logged after the registry call",
        PROPAMM,
        swap_lines(f"{I8}emit UpdaterAuthorized(updater, address(registry));", f"{I8}registry.addUpdater(updater);"),
    ),
    (
        "events: a revoked updater is logged after the registry call",
        PROPAMM,
        swap_lines(f"{I8}emit UpdaterRevoked(updater, address(registry));", f"{I8}registry.removeUpdater(updater);"),
    ),
    (
        "events: withdrawERC20 logs after the transfer",
        PROPAMM,
        swap_lines(f"{I8}emit ERC20Withdrawn(token, to, amount);", f"{I8}IERC20(token).safeTransfer(to, amount);"),
    ),
    (
        "events: PropAMMCreated names the creator as owner",
        FACTORY,
        ("emit PropAMMCreated(propAmm, msg.sender, owner,", "emit PropAMMCreated(propAmm, msg.sender, msg.sender,"),
    ),
    # The factory.
    (
        "factory: creates after creation is disabled",
        FACTORY,
        (
            f"{I8}if (creationDisabled) revert CreationIsDisabled();\n{I8}propAmm = address(",
            f"{I8}propAmm = address(",
        ),
    ),
    (
        "factory: the salt leaves out the creator",
        FACTORY,
        ("abi.encode(creator, owner, oracle, updaters, pairs)", "abi.encode(owner, oracle, updaters, pairs)"),
    ),
]


def forge(args, cwd):
    return subprocess.run(["forge", *args], cwd=cwd, capture_output=True, text=True)


def how_it_ended(run):
    """`exited 1`, or the signal that stopped it, which is how a runner out of memory ends forge."""
    return f"was killed by signal {-run.returncode}" if run.returncode < 0 else f"exited {run.returncode}"


def said(run, limit):
    """The end of what a forge run printed, stderr included: compiler and toolchain errors go there."""
    return "\n".join(part.strip()[-limit:] for part in (run.stdout, run.stderr) if part.strip())


def failed_tests(report):
    """The tests a `forge test --json` report marks failed, or None if `report` is not one."""
    try:
        return [
            f"{suite} {test}"
            for suite, body in json.loads(report).items()
            for test, result in body["test_results"].items()
            if result["status"] == "Failure"
        ]
    except (ValueError, LookupError, TypeError, AttributeError):
        return None


def copy_of_the_contracts(into):
    """`src/`, `test/` and the config, with `lib/` linked: enough for forge to build and test."""
    for name in ("src", "test"):
        shutil.copytree(CONTRACTS / name, into / name)
    shutil.copy(CONTRACTS / "foundry.toml", into / "foundry.toml")
    os.symlink(CONTRACTS / "lib", into / "lib", target_is_directory=True)


def run_mutant(mutant, workdir, pristine):
    """Applies one mutant to the copy in `workdir`, judges it, and puts the file back."""
    name, file, edit = mutant
    source = mutated = pristine[file]
    for old, new in [edit] if isinstance(edit, tuple) else edit:
        if source.count(old) != 1:
            return name, "error", f"its text occurs {source.count(old)} times in {file}, not once"
        mutated = mutated.replace(old, new)
    target = workdir / file
    target.write_text(mutated)
    try:
        build = forge(["build"], workdir)
        if build.returncode != 0:
            return name, "error", f"it does not compile (`forge build` {how_it_ended(build)}):\n" + said(build, 1500)
        # A fixed seed, so a mutant only a fuzz test catches is caught every run or never. One
        # failed test settles the verdict, so the run stops at the first.
        tests = forge(["test", "--fuzz-seed", "1", "--fail-fast", "--json"], workdir)
        failed = failed_tests(tests.stdout)
        if tests.returncode == 0 and failed == []:
            return name, "survived", ""
        if tests.returncode != 0 and failed:
            return name, "killed", ""
        # Forge failed, not a test. Counted as a kill, this would hide a mutant that survives.
        report = "printed no test report" if failed is None else f"reported {len(failed)} failed tests"
        output = (tests.stderr.strip() or tests.stdout.strip())[-1500:]
        return name, "error", f"`forge test` {how_it_ended(tests)} and {report}" + (f":\n{output}" if output else "")
    finally:
        target.write_text(source)


def main(argv):
    wanted = [arg for arg in argv if not arg.startswith("--")]
    mutants = [m for m in MUTANTS if all(word in m[0] for word in wanted)]
    if "--list" in argv:
        print("\n".join(m[0] for m in mutants))
        return 0
    if not mutants:
        print(f"no mutant matches {' '.join(wanted)!r}", file=sys.stderr)
        return 2

    pristine = {file: (CONTRACTS / file).read_text() for file in (PROPAMM, FACTORY, FACILITATOR)}
    jobs = max(1, min(len(mutants), os.cpu_count() or 1, 4))

    with tempfile.TemporaryDirectory(prefix="propamm-mutants-") as tmp:
        first = pathlib.Path(tmp) / "0"
        first.mkdir()
        copy_of_the_contracts(first)
        # Unmutated, the suite has to pass: otherwise every mutant would look killed.
        baseline = forge(["test", "--fuzz-seed", "1"], first)
        if baseline.returncode != 0:
            print(
                f"the tests fail before any mutant is applied (`forge test` {how_it_ended(baseline)}):\n"
                + said(baseline, 3000),
                file=sys.stderr,
            )
            return 2

        # One copy per worker, each starting from the first one's build.
        workdirs = queue.SimpleQueue()
        workdirs.put(first)
        for i in range(1, jobs):
            workdir = pathlib.Path(tmp) / str(i)
            shutil.copytree(first, workdir, symlinks=True)
            workdirs.put(workdir)

        def judge(mutant):
            workdir = workdirs.get()
            try:
                return run_mutant(mutant, workdir, pristine)
            finally:
                workdirs.put(workdir)

        with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
            results = list(pool.map(judge, mutants))

    for name, verdict, detail in results:
        print(f"{verdict:>8}  {name}" + (f"\n          {detail}" if detail else ""))
    survived = [name for name, verdict, _ in results if verdict == "survived"]
    errors = [name for name, verdict, _ in results if verdict == "error"]
    print(f"\n{len(results) - len(survived) - len(errors)} of {len(results)} mutants killed")
    if errors:
        print(f"{len(errors)} could not be judged: fix them in {pathlib.Path(__file__).name}", file=sys.stderr)
    if survived:
        print(f"{len(survived)} survived: no test fails with these bugs planted", file=sys.stderr)
    return 1 if survived or errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
