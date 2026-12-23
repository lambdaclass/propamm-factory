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

import collections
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
SIZE_TABLE = "src/SizeTable.sol"


def drop(text):
    """A mutant that deletes `text`."""
    return (text, "")


def swap_lines(first, second):
    """A mutant that runs `second` before `first`: two adjacent statements, reordered."""
    return (f"{first}\n{second}", f"{second}\n{first}")


def open_to_anyone(signature):
    """A mutant that drops `onlyOwner` from the function with this signature."""
    return (f"{signature} external onlyOwner {{", f"{signature} external {{")


I4 = " " * 4
I8 = " " * 8
I12 = " " * 12
I16 = " " * 16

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
    ("access: addUpdater", PROPAMM, open_to_anyone("function addUpdater(address updater)")),
    ("access: removeUpdater", PROPAMM, open_to_anyone("function removeUpdater(address updater)")),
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
        "isActive: prices from a quote of another block",
        PROPAMM,
        (
            "if (pairQuotes[pairKey].header >> 200 != _thisBlock()) return false;",
            "if (pairQuotes[pairKey].header == 0) return false;",
        ),
    ),
    # What a price has to be before it is quoted from.
    (
        "price: a quote of another block is priced from",
        PROPAMM,
        (
            "require(header >> 200 == _thisBlock(), StaleQuote(pairKey, header >> 208));",
            "require(header != 0, StaleQuote(pairKey, header >> 208));",
        ),
    ),
    (
        "isActive: an unwritten quote is fresh at block zero",
        PROPAMM,
        (
            "if (pairQuotes[pairKey].header >> 200 != _thisBlock()) return false;",
            "if (pairQuotes[pairKey].header >> 208 != block.number) return false;",
        ),
    ),
    (
        "price: an unwritten quote is fresh at block zero",
        PROPAMM,
        (
            "require(header >> 200 == _thisBlock(), StaleQuote(pairKey, header >> 208));",
            "require(header >> 208 == block.number, StaleQuote(pairKey, header >> 208));",
        ),
    ),
    (
        "price: a wide mid is read from the header",
        PROPAMM,
        (
            "mid = uint8(header >> 192) & FLAG_WIDE_MID != 0 ? q.inlineExt[0] : uint256(uint128(header));",
            "mid = uint256(uint128(header));",
        ),
    ),
    # Retail flow: the price.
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
        "retail: swapPull fills at the retail delta",
        PROPAMM,
        ("recipient, deadline, msg.sender, false);", "recipient, deadline, msg.sender, true);"),
    ),
    (
        "retail: swapPull spends an attestation",
        PROPAMM,
        (
            "recipient, deadline, msg.sender, false);",
            "recipient, deadline, msg.sender, _spendAttestation(tokenIn, tokenOut, amountIn, recipient));",
        ),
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
        "retail: a swap with no retail delta published spends the nonce",
        PROPAMM,
        drop(
            f"{I8}if (uint8(pairQuotes[_pairKey(tokenIn, tokenOut)].header >> 192) & FLAG_RETAIL_DELTA == 0) return false;\n"
        ),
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
        "facilitator: through the router, the account may be only the caller",
        FACILITATOR,
        drop(f"{I8}if (a.account != recipient) return;\n"),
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
            f"{I8}_refundUnused(tokenIn, router);\n",
            f".swapV1(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
        ),
    ),
    (
        "facilitator: swapViaVenueV1 leaves the router approved",
        FACILITATOR,
        (
            f".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n"
            f"{I8}_refundUnused(tokenIn, router);\n",
            f".swapViaVenueV1(venue, tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline);\n{I8}_attested = false;\n",
        ),
    ),
    (
        "facilitator: the router's approval is not cleared",
        FACILITATOR,
        drop(f"{I8}IERC20(tokenIn).forceApprove(router, 0);\n"),
    ),
    (
        "facilitator: keeps the input the router did not use",
        FACILITATOR,
        drop(f"{I8}if (left != 0) IERC20(tokenIn).safeTransfer(msg.sender, left);\n"),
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
        "retail: an address with no code is set as the facilitator",
        PROPAMM,
        ("|| facilitator.code.length != 0,", "|| true,"),
    ),
    (
        "retail: the facilitator cannot be unset",
        PROPAMM,
        ("facilitator == address(0) || facilitator.code", "facilitator.code"),
    ),
    (
        "retail: the same facilitator is set again",
        PROPAMM,
        drop(f"{I8}require(facilitator != $.facilitator, FacilitatorUnchanged(facilitator));\n"),
    ),
    ("retail: setting a facilitator keeps the old one", PROPAMM, drop(f"{I8}$.facilitator = facilitator;\n")),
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
    # Listing a pair clears a quote stored for it while it was not listed.
    ("pairs: listing keeps an earlier quote", PROPAMM, drop(f"{I8}delete pairQuotes[pairKey].header;\n")),
    # The in-contract oracle's write path.
    (
        "update: anyone writes",
        PROPAMM,
        (
            f"{I8}require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender));\n"
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 used = _store(",
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 used = _store(",
        ),
    ),
    (
        "updateMany: anyone writes",
        PROPAMM,
        (
            f"{I8}require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender));\n"
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 count = pairKeys.length;\n",
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 count = pairKeys.length;\n",
        ),
    ),
    (
        "update: a quote for another block lands",
        PROPAMM,
        drop(f"{I8}require(quotedBlock == block.number, WrongBlock(quotedBlock, block.number));\n"),
    ),
    (
        "update: lands past maxTs",
        PROPAMM,
        (
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 used = _store(",
            f"{I8}uint256 used = _store(",
        ),
    ),
    (
        "update: refuses a landing at maxTs",
        PROPAMM,
        (
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 used = _store(",
            f"{I8}require(block.timestamp < maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 used = _store(",
        ),
    ),
    (
        "update: any version",
        PROPAMM,
        drop(f"{I8}require(version == UPDATE_VERSION, UnsupportedUpdateVersion(version));\n"),
    ),
    (
        "update: any flags",
        PROPAMM,
        ("flags & ~SUPPORTED_FLAGS == 0 && (", "("),
    ),
    (
        "update: stores a delta of one or more",
        PROPAMM,
        (
            f"{I8}uint256 delta = uint64(header >> 128);\n{I8}require(delta < SPREAD_SCALE, SpreadTooWide(delta));\n",
            f"{I8}uint256 delta = uint64(header >> 128);\n",
        ),
    ),
    ("update: stores a zero inline mid", PROPAMM, drop(f"{I12}require(uint128(header) != 0, InvalidMid(pairKey));\n")),
    ("update: stores a zero wide mid", PROPAMM, drop(f"{I12}require(wideMid != 0, InvalidMid(pairKey));\n")),
    (
        "update: every wide mid in a batch is the first",
        PROPAMM,
        ("uint256 wideMid = ext[cursor];", "uint256 wideMid = ext[0];"),
    ),
    (
        "update: stores an inline mid under the wide flag",
        PROPAMM,
        drop(f"{I12}require(uint128(header) == 0, InvalidHeader(header));\n"),
    ),
    (
        "update: reads past the end of ext",
        PROPAMM,
        (
            f"{I12}require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));\n{I12}uint256 wideMid",
            f"{I12}uint256 wideMid",
        ),
    ),
    ("update: a wide mid is not stored", PROPAMM, drop(f"{I12}q.inlineExt[0] = wideMid;\n")),
    # Retail flow: the retail delta a quote carries.
    (
        "update: the retail flag is refused",
        PROPAMM,
        (
            "SUPPORTED_FLAGS = FLAG_WIDE_MID | FLAG_SIZE_TABLE | FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE;",
            "SUPPORTED_FLAGS = FLAG_WIDE_MID | FLAG_SIZE_TABLE | FLAG_ASYM_TABLE;",
        ),
    ),
    (
        "update: reads a retail delta past the end of ext",
        PROPAMM,
        (
            f"{I12}require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));\n"
            f"{I12}uint256 retailDelta = ext[cursor];\n",
            f"{I12}uint256 retailDelta = ext[cursor];\n",
        ),
    ),
    (
        "update: stores a retail delta above delta",
        PROPAMM,
        drop(f"{I12}require(retailDelta <= delta, RetailDeltaAboveDelta(retailDelta, delta));\n"),
    ),
    (
        "update: a retail delta overwrites the quote's first word",
        PROPAMM,
        ("_setExt(q, cursor - first, retailDelta);", "_setExt(q, 0, retailDelta);"),
    ),
    (
        "update: a retail delta overwrites the size table",
        PROPAMM,
        ("_setExt(q, cursor - first, retailDelta);", "_setExt(q, flags & FLAG_WIDE_MID, retailDelta);"),
    ),
    (
        "update: a retail delta is stored at its place in the batch's ext",
        PROPAMM,
        ("_setExt(q, cursor - first, retailDelta);", "_setExt(q, cursor, retailDelta);"),
    ),
    (
        "update: the retail word is not counted as read",
        PROPAMM,
        (
            f"{I12}_setExt(q, cursor - first, retailDelta);\n{I12}cursor++;\n",
            f"{I12}_setExt(q, cursor - first, retailDelta);\n",
        ),
    ),
    (
        "latestQuote: leaves the retail delta out",
        PROPAMM,
        ("ext = new uint256[](offset + words + (retailLast ? 1 : 0));", "ext = new uint256[](offset + words);"),
    ),
    (
        "latestQuote: counts the retail delta twice beside a second table",
        PROPAMM,
        (
            "& (FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE) == FLAG_RETAIL_DELTA;",
            "& FLAG_RETAIL_DELTA != 0;",
        ),
    ),
    (
        "retail: everyone is priced at the retail delta",
        PROPAMM,
        (
            "if (retail && uint8(header >> 192) & FLAG_RETAIL_DELTA != 0)",
            "if (uint8(header >> 192) & FLAG_RETAIL_DELTA != 0)",
        ),
    ),
    (
        "retail: a retail delta is read without its flag",
        PROPAMM,
        ("if (retail && uint8(header >> 192) & FLAG_RETAIL_DELTA != 0)", "if (retail)"),
    ),
    (
        "retail: the retail delta is read as if there were no wide mid",
        PROPAMM,
        ("delta = _ext(q, offset + words);", "delta = _ext(q, words);"),
    ),
    (
        "retail: the retail delta is read from the size table",
        PROPAMM,
        ("delta = _ext(q, offset + words);", "delta = _ext(q, offset);"),
    ),
    (
        "retail: the retail delta is looked for after the table of the side priced",
        PROPAMM,
        (
            "(uint256 offset, uint256 words,) = _tableSpan(q, header, 0);",
            "(uint256 offset, uint256 words,) = _tableSpan(q, header, side);",
        ),
    ),
    (
        "update: takes ext the flags do not call for",
        PROPAMM,
        (
            f"{I8}uint256 used = _store(pairKey, header, ext, 0);\n"
            f"{I8}require(used == ext.length, InvalidExtLength(used, ext.length));\n",
            f"{I8}_store(pairKey, header, ext, 0);\n",
        ),
    ),
    (
        "updateMany: lands past maxTs",
        PROPAMM,
        (
            f"{I8}require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));\n"
            f"{I8}uint256 count = pairKeys.length;\n",
            f"{I8}uint256 count = pairKeys.length;\n",
        ),
    ),
    (
        "updateMany: takes a malformed batch",
        PROPAMM,
        drop(f"{I8}require(count != 0 && headers.length == count, InvalidBatch(count, headers.length));\n"),
    ),
    (
        "updateMany: stores only the first quote",
        PROPAMM,
        ("for (uint256 i = 0; i < count; i++) {", "for (uint256 i = 0; i < 1; i++) {"),
    ),
    (
        "updateMany: every quote reads the first ext word",
        PROPAMM,
        ("used = _store(pairKeys[i], headers[i], ext, used);", "_store(pairKeys[i], headers[i], ext, used);"),
    ),
    (
        "updateMany: takes ext the headers do not spend",
        PROPAMM,
        (
            f"{I12}used = _store(pairKeys[i], headers[i], ext, used);\n{I8}}}\n"
            f"{I8}require(used == ext.length, InvalidExtLength(used, ext.length));\n",
            f"{I12}used = _store(pairKeys[i], headers[i], ext, used);\n{I8}}}\n",
        ),
    ),
    (
        "latestQuote: omits a wide mid",
        PROPAMM,
        ("for (uint256 i = 0; i < ext.length; i++) {\n            ext[i] = _ext(q, i);", "for (uint256 i = 1; i < ext.length; i++) {\n            ext[i] = _ext(q, i);"),
    ),
    (
        "latestQuote: omits the size table",
        PROPAMM,
        (
            "ext = new uint256[](offset + words + (retailLast ? 1 : 0));",
            "ext = new uint256[](offset + (retailLast ? 1 : 0));",
        ),
    ),
    (
        "latestQuote: omits the second table",
        PROPAMM,
        ("(uint256 offset, uint256 words,) = _tableSpan(q, header, 1);", "(uint256 offset, uint256 words,) = _tableSpan(q, header, 0);"),
    ),
    (
        "latestQuote: omits all but the second table's first word",
        PROPAMM,
        (
            "ext = new uint256[](offset + words + (retailLast ? 1 : 0));",
            "ext = new uint256[](offset + (uint8(header >> 192) & FLAG_ASYM_TABLE != 0 ? 1 : words) + (retailLast ? 1 : 0));",
        ),
    ),
    # Size tables: what `update` stores, and how a stored table prices.
    (
        "size table: reads a first word past the end of ext",
        PROPAMM,
        (
            f"{I8}require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));\n{I8}(uint256 n,",
            f"{I8}(uint256 n,",
        ),
    ),
    (
        "size table: reads its words past the end of ext",
        PROPAMM,
        drop(f"{I8}require(cursor + words <= ext.length, InvalidExtLength(cursor + words, ext.length));\n"),
    ),
    (
        "size table: the last row may take the whole spread",
        PROPAMM,
        drop(f"{I8}require(delta + topCharge < SPREAD_SCALE, SpreadTooWide(delta + topCharge));\n"),
    ),
    ("size table: the first row's charge is checked, not the last's", SIZE_TABLE, ("return prevCharge * UNIT;", "return (w[0] & FIELD_MASK) * UNIT;")),
    (
        "size table: stored over a wide mid",
        PROPAMM,
        (
            "if (flags & FLAG_SIZE_TABLE != 0) cursor = _storeTable(q, ext, cursor, cursor - first, delta);",
            "if (flags & FLAG_SIZE_TABLE != 0) cursor = _storeTable(q, ext, cursor, 0, delta);",
        ),
    ),
    (
        "size table: read from under a wide mid",
        PROPAMM,
        ("offset = flags & FLAG_WIDE_MID;", "offset = 0;"),
    ),
    (
        "size table: words past the fourth read as zero",
        PROPAMM,
        ("return i < 4 ? q.inlineExt[i] : q.overflowExt[i];", "return i < 4 ? q.inlineExt[i] : 0;"),
    ),
    ("size table: words past the fourth are not stored", PROPAMM, drop(f"{I8}else q.overflowExt[i] = word;\n")),
    ("size table: priced with the fixed impact", PROPAMM, ("        if (p.table.length != 0) {\n            uint256 counted", "        if (false) {\n            uint256 counted")),
    (
        "size table: quoteFillable sized by the closed form",
        PROPAMM,
        ("if (p.table.length == 0) {\n            fillableAmountIn = _mostWorth(", "if (true) {\n            fillableAmountIn = _mostWorth("),
    ),
    (
        "size table: quoteFillable offers a fill the count cannot hold",
        PROPAMM,
        (
            "Math.min(_mostPaying(p, amountIn, cap, per), _mostWorth(p, amountIn, FILL_MASK - p.filled))",
            "_mostPaying(p, amountIn, cap, per)",
        ),
    ),
    (
        "size table: quoteFillable forgets the block's earlier fills in the count",
        PROPAMM,
        ("_mostWorth(p, amountIn, FILL_MASK - p.filled)", "_mostWorth(p, amountIn, FILL_MASK)"),
    ),
    (
        "quoteFillable: an order's fraction of a unit is not compared",
        PROPAMM,
        ("whole * per + Math.mulDiv(mulmod(amountIn, p.midNum, p.midDen), per, p.midDen) <= cap", "whole * per <= cap"),
    ),
    (
        "quoteFillable: an order's fraction of a unit rounds up against it",
        PROPAMM,
        ("mulmod(amountIn, p.midNum, p.midDen), per, p.midDen) <= cap", "mulmod(amountIn, p.midNum, p.midDen), per, p.midDen, Math.Rounding.Ceil) <= cap"),
    ),
    ("quoteFillable: an order worth past the cap multiplies by the rate unchecked", PROPAMM, ("if (whole <= cap && whole * per", "if (whole * per")),
    ("quoteFillable: an order worth more than a word is compared", PROPAMM, ("        if (high < p.midDen) {\n            uint256 whole", "        if (true) {\n            uint256 whole")),
    (
        "quoteFillable: the cap converts back a unit of tokenIn short",
        PROPAMM,
        ("return Math.mulDiv(cap + 1, p.midDen, den, Math.Rounding.Ceil) - 1;", "return Math.mulDiv(cap, p.midDen, den);"),
    ),
    (
        "quoteFillable: a cap past a word rounds down over midNum",
        PROPAMM,
        (
            "return Math.ceilDiv(Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil), per) - 1;",
            "return Math.ceilDiv(Math.mulDiv(cap + 1, p.midDen, p.midNum), per) - 1;",
        ),
    ),
    (
        "quoteFillable: a cap past a word rounds down over the rate",
        PROPAMM,
        (
            "return Math.ceilDiv(Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil), per) - 1;",
            "return Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil) / per;",
        ),
    ),
    (
        "quoteFillable: a cap past a word converts without its rate",
        PROPAMM,
        (
            "return Math.ceilDiv(Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil), per) - 1;",
            "return Math.mulDiv(cap + 1, p.midDen, p.midNum, Math.Rounding.Ceil) - 1;",
        ),
    ),
    ("size table: quoteFillable drops the fraction of a unit the budget leaves", SIZE_TABLE, ("return (worth * rate + budget, rate);", "return (worth + budget / rate, 1);")),
    ("size table: the earlier rows' lower charges are not given back", PROPAMM, ("c, SPREAD_SCALE) + refund +", "c, SPREAD_SCALE) +")),
    (
        "size table: a fill counts for its worth floored",
        PROPAMM,
        (
            "return Math.mulDiv(amountIn, p.midNum, p.midDen, Math.Rounding.Ceil);\n    }\n\n    /// @notice Adds",
            "return Math.mulDiv(amountIn, p.midNum, p.midDen);\n    }\n\n    /// @notice Adds",
        ),
    ),
    ("size table: a fill is not counted", PROPAMM, drop(f"{I8}if (p.table.length != 0) _recordFill(p, amountIn);\n")),
    (
        "size table: every token a vault pays out shares a count",
        PROPAMM,
        [
            ("uint256 f = fills[p.vault][tokenOut];", "uint256 f = fills[p.vault][address(0)];"),
            ("fills[p.vault][p.tokenOut] = (block.number", "fills[p.vault][address(0)] = (block.number"),
        ],
    ),
    (
        "size table: a count outlives its block",
        PROPAMM,
        ("if (f >> 208 == block.number && f != 0) {", "if (f != 0) {"),
    ),
    (
        "size table: an unwritten count passes for block zero's",
        PROPAMM,
        ("if (f >> 208 == block.number && f != 0) {", "if (f >> 208 == block.number) {"),
    ),
    (
        "size table: a vault too large to count is priced",
        PROPAMM,
        drop(f"{I12}require(p.vaultBalance <= FILL_MASK, FilledOverflow(p.vaultBalance));\n"),
    ),
    (
        "size table: a count past its bits is stored",
        PROPAMM,
        drop(f"{I12}require(p.filled + counted <= FILL_MASK, FilledOverflow(p.filled + counted));\n"),
    ),
    (
        "size table: one vault's fills count for another's",
        PROPAMM,
        [
            ("uint256 f = fills[p.vault][tokenOut];", "uint256 f = fills[address(0)][tokenOut];"),
            ("fills[p.vault][p.tokenOut] = (block.number", "fills[address(0)][p.tokenOut] = (block.number"),
        ],
    ),
    (
        "size table: a later fill selling the higher-sorting token goes uncounted",
        PROPAMM,
        (
            "uint256 f = fills[p.vault][tokenOut];",
            "uint256 f = fills[p.vault][tokenOut];\n            if (tokenIn > tokenOut && f != 0) p.tokenOut = address(1);",
        ),
    ),
    (
        "size table: a fill without a table after the first shrinks the count's balance",
        PROPAMM,
        (
            "p.ref = (f >> 104) & FILL_MASK;",
            "p.ref = Math.min((f >> 104) & FILL_MASK, p.vaultBalance + p.filled);",
        ),
    ),
    (
        "size table: a fill without a table after the first resets the count",
        PROPAMM,
        (
            "p.ref = (f >> 104) & FILL_MASK;",
            "p.ref = (f >> 104) & FILL_MASK;\n                if (p.vaultBalance + p.filled < p.ref) p.filled = 0;",
        ),
    ),
    (
        "size table: quoteFillable ignores the count on a pair sorted the other way",
        PROPAMM,
        (
            "_mostWorth(p, amountIn, FILL_MASK - p.filled)",
            "_mostWorth(p, amountIn, tokenIn > tokenOut ? FILL_MASK : FILL_MASK - p.filled)",
        ),
    ),
    (
        "size table: each pair counts apart",
        PROPAMM,
        [
            ("uint256 f = fills[p.vault][tokenOut];", "uint256 f = fills[address(uint160(p.pairKey))][tokenOut];"),
            (
                "fills[p.vault][p.tokenOut] = (block.number",
                "fills[address(uint160(p.pairKey))][p.tokenOut] = (block.number",
            ),
        ],
    ),
    (
        "size table: a fill is recorded at its worth floored",
        PROPAMM,
        ("(p.filled + _counted(p, amountIn));", "(p.filled + Math.mulDiv(amountIn, p.midNum, p.midDen));"),
    ),
    (
        "size table: a count of no rows is taken",
        SIZE_TABLE,
        ("require(n != 0 && n <= MAX_ROWS, MalformedSizeTable(0));", "require(n <= MAX_ROWS, MalformedSizeTable(0));"),
    ),
    ("size table: the largest count is refused", SIZE_TABLE, ("uint256 private constant MAX_ROWS = 255;", "uint256 private constant MAX_ROWS = 254;")),
    (
        "size table: bits outside the rows are taken",
        SIZE_TABLE,
        drop(f"{I12}require(word >> (ROW_BITS * here) == 0, MalformedSizeTable(k));\n"),
    ),
    (
        "size table: the count is read as a row",
        SIZE_TABLE,
        ("uint256 word = k == 0 ? w[0] ^ (n << COUNT_SHIFT) : w[k];", "uint256 word = w[k];"),
    ),
    ("size table: charges may fall", SIZE_TABLE, ("require(c >= prevCharge && (", "require(true && (")),
    ("size table: ends need not rise", SIZE_TABLE, ("end == 0 : end > prevEnd)", "end == 0 : true)")),
    ("size table: the last row may end", SIZE_TABLE, ("i + 1 == n ? end == 0 : end > prevEnd", "end > prevEnd || i + 1 == n")),
    ("size table: a fill pays the row its first unit falls in", SIZE_TABLE, ("uint256 edge = filled + (counted == 0 ? 1 : counted);", "uint256 edge = filled + 1;")),
    ("size table: a fill ending on a row's end pays the next row", SIZE_TABLE, ("if (endAt >= edge) return", "if (endAt > edge) return")),
    ("size table: a row before the count is refunded", SIZE_TABLE, ("            if (endAt > filled) {\n                uint256 part", "            if (true) {\n                uint256 part")),
    ("size table: a row ends at its share rounded up", SIZE_TABLE, ("return end * ref / MILLION;", "return (end * ref + MILLION - 1) / MILLION;")),
    ("size table: quoteFillable spends nothing on a row", SIZE_TABLE, drop(f"{I16}budget -= (endAt - pos) * rate;\n")),
    ("size table: quoteFillable starts from no fills", SIZE_TABLE, ("uint256 pos = filled;", "uint256 pos = 0;")),
    ("size table: quoteFillable stops at a row it fills exactly", SIZE_TABLE, ("if (budget / rate < endAt - pos) return", "if (budget / rate <= endAt - pos) return")),
    ("size table: quoteFillable offers a unit past the budget", SIZE_TABLE, ("if (budget / rate < endAt - pos) return (worth * rate + budget, rate);", "if (budget / rate < endAt - pos) return (worth * rate + budget + rate, rate);")),
    # A table per side (FLAG_ASYM_TABLE): stored after the first, read by side 1 only.
    (
        "asym table: taken without a first table",
        PROPAMM,
        ("flags & ~SUPPORTED_FLAGS == 0 && (flags & FLAG_ASYM_TABLE == 0 || flags & FLAG_SIZE_TABLE != 0)", "flags & ~SUPPORTED_FLAGS == 0"),
    ),
    (
        "asym table: side 1 reads every word of the first table",
        PROPAMM,
        (
            f"{I12}offset += words;\n",
            f"{I12}for (uint256 k = 1; k < words; k++) require(_ext(q, offset + k) != type(uint256).max);\n{I12}offset += words;\n",
        ),
    ),
    (
        "asym table: the next flag, not yet a feature, is taken",
        PROPAMM,
        ("| FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE;", "| FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE | 0x10;"),
    ),
    (
        "asym table: read from the retail delta's word",
        PROPAMM,
        drop(f"{I12}if (flags & FLAG_RETAIL_DELTA != 0) offset++;\n"),
    ),
    (
        "asym table: the second table is neither checked nor stored",
        PROPAMM,
        drop(f"{I8}if (flags & FLAG_ASYM_TABLE != 0) cursor = _storeTable(q, ext, cursor, cursor - first, delta);\n"),
    ),
    (
        "asym table: stored over the first table",
        PROPAMM,
        (
            "if (flags & FLAG_ASYM_TABLE != 0) cursor = _storeTable(q, ext, cursor, cursor - first, delta);",
            "if (flags & FLAG_ASYM_TABLE != 0) cursor = _storeTable(q, ext, cursor, flags & FLAG_WIDE_MID, delta);",
        ),
    ),
    ("asym table: side 1 reads the first table", PROPAMM, ("if (side == 1 && flags & FLAG_ASYM_TABLE != 0) {", "if (false) {")),
    ("asym table: the sides read each other's table", PROPAMM, ("if (side == 1 && flags & FLAG_ASYM_TABLE != 0) {", "if (side == 0 && flags & FLAG_ASYM_TABLE != 0) {")),
    ("asym table: the second table starts where the first does", PROPAMM, drop(f"{I12}offset += words;\n")),
    ("asym table: the second table's first word is the first's", PROPAMM, drop(f"{I12}first = _ext(q, offset);\n")),
    (
        "asym table: a pair with a table per side counts its fills apart",
        PROPAMM,
        [
            (
                "uint256 f = fills[p.vault][tokenOut];",
                "uint256 f = fills[uint8(pairQuotes[p.pairKey].header >> 192) & FLAG_ASYM_TABLE != 0 ? address(uint160(p.pairKey)) : p.vault][tokenOut];",
            ),
            (
                "fills[p.vault][p.tokenOut] =",
                "fills[uint8(pairQuotes[p.pairKey].header >> 192) & FLAG_ASYM_TABLE != 0 ? address(uint160(p.pairKey)) : p.vault][p.tokenOut] =",
            ),
        ],
    ),
    ("asym table: every direction prices as side 0", PROPAMM, ("_quoteOf(p.pairKey, tokenIn < tokenOut ? 0 : 1, retail);", "_quoteOf(p.pairKey, 0, retail);")),
    # Layout: an upgraded instance's slots keep what they held.
    ("layout: the retired registry slot is reused", PROPAMM, drop(f"{I4}address private __DEPRECATED_oracle;\n")),
    (
        "layout: the pair list and the vaults trade slots",
        PROPAMM,
        [
            drop(f"{I4}TokenPair[] public tokenPairs;\n"),
            (
                f"{I4}address private __DEPRECATED_oracle;\n",
                f"{I4}TokenPair[] public tokenPairs;\n{I4}address private __DEPRECATED_oracle;\n",
            ),
        ],
    ),
    (
        "layout: the fills take the quotes' slot",
        PROPAMM,
        [
            drop(f"{I4}mapping(uint256 pairKey => PairQuote) internal pairQuotes;\n"),
            (
                f"{I4}mapping(address vault => mapping(address token => uint256)) public fills;\n",
                f"{I4}mapping(address vault => mapping(address token => uint256)) public fills;\n"
                f"{I4}mapping(uint256 pairKey => PairQuote) internal pairQuotes;\n",
            ),
        ],
    ),
    (
        "layout: the updaters take the pausers' slot",
        PROPAMM,
        [
            drop(f"{I4}mapping(address account => bool) public isPauser;\n"),
            (
                f"{I4}mapping(uint256 pairKey => PairQuote) internal pairQuotes;\n",
                f"{I4}mapping(uint256 pairKey => PairQuote) internal pairQuotes;\n"
                f"{I4}mapping(address account => bool) public isPauser;\n",
            ),
        ],
    ),
    # Updaters: which changes are real.
    ("updaters: initialize skips the updaters", PROPAMM, drop(f"{I12}_addUpdater(updaters[i]);\n")),
    ("updaters: zero is added as one", PROPAMM, drop(f"{I8}require(updater != address(0), NoUpdater());\n")),
    (
        "updaters: an updater is added again",
        PROPAMM,
        drop(f"{I8}require(!isUpdater[updater], UpdaterAlreadyAuthorized(updater));\n"),
    ),
    (
        "updaters: an account that is not one is revoked",
        PROPAMM,
        drop(f"{I8}require(isUpdater[updater], UpdaterNotAuthorized(updater));\n"),
    ),
    ("updaters: removeUpdater revokes nothing", PROPAMM, drop(f"{I8}isUpdater[updater] = false;\n")),
    # Events: what is logged, and that it is logged before the call it announces.
    ("events: an added updater is not logged", PROPAMM, drop(f"{I8}emit UpdaterAuthorized(updater);\n")),
    ("events: a revoked updater is not logged", PROPAMM, drop(f"{I8}emit UpdaterRevoked(updater);\n")),
    (
        "events: withdrawERC20 logs after the transfer",
        PROPAMM,
        swap_lines(f"{I8}emit ERC20Withdrawn(token, to, amount);", f"{I8}IERC20(token).safeTransfer(to, amount);"),
    ),
    (
        "events: PropAMMCreated names the creator as owner",
        FACTORY,
        ("emit PropAMMCreated(propAmm, msg.sender, owner);", "emit PropAMMCreated(propAmm, msg.sender, msg.sender);"),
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
        ("abi.encode(creator, owner, updaters, pairs)", "abi.encode(owner, updaters, pairs)"),
    ),
]


def forge(args, cwd):
    return subprocess.run(["forge", *args], cwd=cwd, capture_output=True, text=True)


# Fork tests need an RPC and skip themselves in `setUp` without one. A skipped `setUp` stops a
# `--fail-fast` run on the spot, exiting 0 with no test run, which would read as every mutant
# surviving; and they test deployed bytecode, not the mutated source, anyway.
NOT_FORK = ["--no-match-path", "test/fork/*"]


def how_it_ended(run):
    """`exited 1`, or the signal that stopped it, which is how a runner out of memory ends forge."""
    return f"was killed by signal {-run.returncode}" if run.returncode < 0 else f"exited {run.returncode}"


def said(run, limit):
    """The end of what a forge run printed, stderr included: compiler and toolchain errors go there."""
    return "\n".join(part.strip()[-limit:] for part in (run.stdout, run.stderr) if part.strip())


def campaign(kind):
    """How many runs a fuzz or invariant test made, which a time limit can cut short; None for a unit test."""
    if not isinstance(kind, dict):
        return None
    for name in ("Fuzz", "Invariant"):
        if name in kind:
            return kind[name]["runs"]
    return None


def status_of(result):
    """A test's status, with forge's skip of a test `--fail-fast` cut short (reported as
    `Skipped` for the reason `interrupted`) told apart from a skip."""
    if result["status"] == "Skipped" and result.get("reason") == "interrupted":
        return "Interrupted"
    return result["status"]


def test_statuses(report):
    """Each test a `forge test --json` report names, with its status and its campaign's runs,
    or None if `report` is not one."""
    try:
        return {
            f"{suite} {test}": (status_of(result), campaign(result.get("kind")))
            for suite, body in json.loads(report).items()
            for test, result in body["test_results"].items()
        }
    except (ValueError, LookupError, TypeError, AttributeError):
        return None


def tally(statuses):
    return "no test report" if statuses is None else ", ".join(
        f"{n} {status}" for status, n in sorted(collections.Counter(s for s, _ in statuses.values()).items())
    ) or "no tests"


def baseline_error(returncode, statuses):
    """Why an unmutated run cannot be the baseline, or None: it has to pass, and run something."""
    if returncode != 0 or not statuses or {status for status, _ in statuses.values()} != {"Success"}:
        return f"the tests do not all pass before any mutant is applied (`forge test` exited {returncode} with {tally(statuses)})"
    return None


def verdict(returncode, statuses, baseline):
    """`survived`, `killed`, or None when the run settles neither."""
    # A survivor is every baseline test run as far as the baseline ran it, and passed; anything
    # short of that (a skip, a shortened campaign, a test missing) did not show that the tests
    # miss the mutant.
    if returncode == 0 and statuses == baseline:
        return "survived"
    # A kill is forge's own exit for a failed test, failed by a test the baseline passed. Forge
    # names a suite's `setUp` only when it fails, so a failed `setUp` of a suite the baseline
    # passed counts as one of its tests, and the tests the failure interrupted are neither
    # passes nor skips. A crash, a signal, or a suite the baseline never ran is not a kill.
    suites = {name.rsplit(" ", 1)[0] for name in baseline}
    ran = lambda name, status: name in baseline or (
        name.endswith(" setUp()") and name.rsplit(" ", 1)[0] in suites and status == "Failure"
    )
    if (
        returncode == 1
        and statuses
        and all(ran(name, status) for name, (status, _) in statuses.items())
        and any(status == "Failure" for status, _ in statuses.values())
        and all(status in ("Failure", "Success", "Interrupted") for status, _ in statuses.values())
    ):
        return "killed"
    return None


def copy_of_the_contracts(into):
    """`src/`, `test/` and the config, with `lib/` linked: enough for forge to build and test."""
    for name in ("src", "test"):
        shutil.copytree(CONTRACTS / name, into / name)
    shutil.copy(CONTRACTS / "foundry.toml", into / "foundry.toml")
    os.symlink(CONTRACTS / "lib", into / "lib", target_is_directory=True)


def mutate(edit, file, source):
    """`source` with a mutant's edits applied in turn, each to text found once in what the edits
    before it left, and `None`; or `None` and why it cannot be."""
    pair = lambda e: isinstance(e, tuple) and len(e) == 2 and all(isinstance(t, str) for t in e)
    edits = [edit] if pair(edit) else edit
    if not isinstance(edits, (list, tuple)) or not edits:
        return None, "it makes no edit"
    mutated = source
    for e in edits:
        if not pair(e):
            return None, f"its edit {e!r} is not an (old, new) pair of texts"
        old, new = e
        if old == new:
            return None, f"its edit of {old!r} changes nothing"
        if mutated.count(old) != 1:
            return None, f"its text occurs {mutated.count(old)} times in {file}, not once"
        mutated = mutated.replace(old, new)
    if mutated == source:
        return None, "its edits change nothing"
    return mutated, None


def run_mutant(mutant, workdir, pristine, baseline):
    """Applies one mutant to the copy in `workdir`, judges it, and puts the file back."""
    name, file, edit = mutant
    source = pristine[file]
    mutated, refused = mutate(edit, file, source)
    if refused:
        return name, "error", refused
    target = workdir / file
    target.write_text(mutated)
    try:
        build = forge(["build"], workdir)
        if build.returncode != 0:
            return name, "error", f"it does not compile (`forge build` {how_it_ended(build)}):\n" + said(build, 1500)
        # A fixed seed, so a mutant only a fuzz test catches is caught every run or never. One
        # failed test settles the verdict, so the run stops at the first.
        tests = forge(["test", "--fuzz-seed", "1", "--fail-fast", "--json", *NOT_FORK], workdir)
        statuses = test_statuses(tests.stdout)
        settled = verdict(tests.returncode, statuses, baseline)
        if settled:
            return name, settled, ""
        output = (tests.stderr.strip() or tests.stdout.strip())[-1500:]
        return (
            name,
            "error",
            f"`forge test` {how_it_ended(tests)} with {tally(statuses)}" + (f":\n{output}" if output else ""),
        )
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

    pristine = {file: (CONTRACTS / file).read_text() for _, file, _ in mutants}
    jobs = max(1, min(len(mutants), os.cpu_count() or 1, 4))

    with tempfile.TemporaryDirectory(prefix="propamm-mutants-") as tmp:
        first = pathlib.Path(tmp) / "0"
        first.mkdir()
        copy_of_the_contracts(first)
        # Unmutated, the suite has to pass, and run something: otherwise every mutant would look
        # killed, or none could be told apart from a run that tested nothing.
        unmutated = forge(["test", "--fuzz-seed", "1", "--json", *NOT_FORK], first)
        baseline = test_statuses(unmutated.stdout)
        refused = baseline_error(unmutated.returncode, baseline)
        if refused:
            print(refused + ":\n" + said(unmutated, 3000), file=sys.stderr)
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
                return run_mutant(mutant, workdir, pristine, baseline)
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
