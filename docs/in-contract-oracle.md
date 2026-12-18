# In-Contract Oracle Proposal

Move price storage and updater permissions out of the external `PrioUpdateRegistry` (`oracle`)
and into `PropAMM` itself.

v1.0 covers what `main` has today (`delta`, `mid`, and `quote_id`), plus multi-pair updates:
one transaction can quote several pairs (`updateMany`), and size tables (`FLAG_SIZE_TABLE`, which
supersedes PR #49). `feat/retail-flow` (`retail_delta`) plugs in later as a separate upgrade.

The in-contract oracle is **the standard**, not an extension: every PropAMM stores its own quotes,
nothing advertises or detects it (no ERC-165 id, no `updateFormat()`), and no implementation reads
a registry, not even as a fallback for upgraded proxies.

**Status:** implemented: the contracts (`contracts/src/PropAMM.sol`,
`contracts/src/PropAMMFactory.sol`, `contracts/src/interfaces/IPropAMMOracle.sol`),
`quote-updater`, which sends single-pair `update` and reads quotes back with `latestQuote`, and
the tooling around them (the e2e and stocks mocks, the `Makefile` local stack, the alert rules
and the operator docs), and size tables in the contracts (`contracts/src/SizeTable.sol`),
`quote-updater` and the backoffice (a pair's `size_charges`). Not yet done: the builder confirmations below, the elzorro2 fork test
run, the diff audit, and any deployment.

---

## Why

1. **Less gas for takers.** On every swap or quote, `PropAMM` currently reads `oracle`, makes a
   cold `staticcall`, and pays a cold `SLOAD` for every slot the registry holds—including
   `quote_id`, which `PropAMM` does not even use. Reading storage directly saves ~7.5k–9.6k gas
   on the first call in a transaction (~17–25% off `isActive`, `quote`, and `quoteFillable`).
2. **Simpler format, free `quote_id`.** `PrioUpdateRegistry` takes the top 5 bytes of slot 0
   (leaving 216 bits) and forces every update into a `uint256[]` where all slots are stored and
   returned. Inside `PropAMM`, a normal quote fits in **1 storage slot**, and `quote_id` stays in
   calldata only (0 `SSTORE`, 0 taker `SLOAD`).
3. **Updaters live on the instance.** Any updater may quote any pair, as on the registry, but the
   set is `PropAMM`'s own (`addUpdater`, `removeUpdater`, `isUpdater`), checked once per
   transaction, `updateMany` included.
4. **No external registry risk.** Removes `setOracle`, `removeUpdaterFrom`, the raw ABI decoder in
   `isActive`, and migration headaches like the vulnerable first mainnet registry
   (`0xDa7AfeeD01fe…8C5F`).
5. **Block-number freshness.** Checking `block.number` (plus a timestamp cap) works on chains where
   two blocks share a timestamp and avoids the 2106 `uint32` timestamp wrap.

---

## Check with builders first

Before writing code, confirm with **Titan**, **Quasar**, and **BuilderNet**:

- Will `sendquoteupdate` treat a transaction sent to a `PropAMM` proxy the same as one sent to
  `PrioUpdateRegistry` (priority ordering, freshness protection, eviction, fees)?
- Do they allowlist `tx.to` per maker? If yes, every new proxy deployed through `PropAMMFactory`
  would need onboarding instead of sharing one registry address.
- Do they enforce strict simulation/opcode limits on custom update transactions? (Our `update`
  makes zero external calls and is non-payable.)
- Are any of them planning permissionless lanes that require ERC-8324 (`PrioUpdateRegistry`)?
- Will they take a multi-pair `updateMany` transaction, and how do priority ordering, replacement
  and eviction work when one transaction carries several pairs' quotes? Re-pricing one pair means
  resending and replacing the whole batch.

There is no registry path left: a builder that requires `PrioUpdateRegistry` would mean adding one
back to the contract. Get the answers before the audit and deploy.

---

## How it works

1. The updater sends a signed `PropAMM.update(pairKey, header, maxTs, ext, meta)` transaction, or
   `PropAMM.updateMany(pairKeys, headers, maxTs, ext, meta)` for several pairs at once, through the
   builders (or directly to an RPC in `--mode node`), using the same `quote_address` and
   `pool_addresses` fields as today.
2. `PropAMM` checks, once per transaction, that `msg.sender` is an updater and
   `block.timestamp <= maxTs`; then, for each quote:
   - `header`'s block number equals `block.number`.
   - `version`, `flags`, `delta`, `mid`, and the `ext` words its flags call for are valid.
3. `PropAMM` writes `header` (and `ext` if non-empty) to its own storage. `meta` is ignored—it
   lives only in calldata.
4. `isActive`, `quote`, `quoteFillable`, and `swap` read directly from `PropAMM`'s storage.

**Important:** In builder mode, an update only lands if someone trades in that block. Earlier
blocks' updates may never have landed, so every `update` call must carry the full quote state for
that block—never a diff from a previous block.

---

## Storage

Slots 0–3 stay where they are so existing UUPS proxies (like `elzorro2`) can upgrade safely, and
the new state is appended after them:

```solidity
TokenPair[] public tokenPairs;                                        // slot 0
mapping(uint256 pairKey => address) public pairVaults;                // slot 1
address private __DEPRECATED_oracle;                                  // slot 2 (never read; upgraded proxies still hold their registry here)
mapping(address account => bool) public isPauser;                     // slot 3 (pausers, PR #42)
mapping(address account => bool) public isUpdater;                    // slot 4
mapping(uint256 pairKey => PairQuote) internal pairQuotes;            // slot 5
mapping(uint256 pairKey => uint256[2]) public fills;                  // slot 6 (size tables)
```

`isUpdater` must never take slot 3: both are `mapping(address => bool)`, so on an instance that
had added pausers every pauser would read as an updater. `test_storage_writesWhereTheLayoutSays`
pins every slot, and two mutants (`layout:` in `run_mutants.py`) check the tests notice a reorder.

Plain slots rather than an ERC-7201 namespace: other branches that add state
(`feat/retail-flow`) must append after slot 6 and land in a fixed order. The mutant
`layout: the fills take the quotes' slot` checks the tests notice `fills` moving.

**Older proxies:** proxies from before commit 86c6b64 have another layout (`__DEPRECATED_vault` at
slot 0, `pairVaults` at slot 3) and must never be upgraded onto this one; check each proxy's layout
before upgrading.

```solidity
struct PairQuote {
    uint256 header;                          // slot base + 0
    uint256[4] inlineExt;                    // slots base + 1..4 (no length slot, no keccak)
    mapping(uint256 => uint256) overflowExt; // rare case: > 4 ext words
}
```

Why `uint256[4] inlineExt` instead of `uint256[]`? A dynamic array spends an extra slot on its
length. Here `flags` tells us how many `ext` words exist, so we skip that slot. When `flags == 0`,
`inlineExt` is never touched (0 gas). When a feature turns off, old `inlineExt` values are left in
place—they are never read, and keeping them nonzero makes turning the feature back on cheaper later
(5,000 vs 22,100 gas).

---

## Update format (v1.0)

### Header word (256 bits)

Calldata and storage use the exact same layout, so `update` writes `header` as-is:

```
bit 255        208 207     200 199     192 191        128 127                       0
    ┌─────────────┬───────────┬───────────┬──────────────┬──────────────────────────┐
    │ blockNumber │  version  │   flags   │    delta     │           mid            │
    │   48 bits   │  8 bits   │  8 bits   │   64 bits    │         128 bits         │
    └─────────────┴───────────┴───────────┴──────────────┴──────────────────────────┘
```

- `mid` (128 bits, at `1e18`): covers prices up to `~3.4e20` whole `token1` per `token0`. Must be
  nonzero unless `FLAG_WIDE_MID` is set (then it must be `0`).
- `delta` (64 bits, at `1e18`): must be `< 1e18`.
- `flags` (8 bits): bitmask of optional features. Bits 0 (`FLAG_WIDE_MID = 0x01`) and 1
  (`FLAG_SIZE_TABLE = 0x02`) are valid. Any other bit reverts. Each set flag appends its words to
  `ext` in bit order, and `ext` must hold exactly those.
  - When `FLAG_WIDE_MID` is set, `ext` has 1 word holding the full `uint256 mid` (`!= 0`).
  - When `FLAG_SIZE_TABLE` is set, the size table's words follow (see below).
  - When neither is set, `ext` must be empty.
- `version` (8 bits): must be `1` in v1.0. Never moves.
- `blockNumber` (48 bits): must equal `block.number`.

### Size table (`FLAG_SIZE_TABLE`)

A size table replaces the fixed impact (1 bp for a fill of the whole vault) with rows of "up to
this share of the vault, this much more on top of `delta`". It takes `ceil(n / 6)` words for `n`
rows. The first word holds `n` (`1..255`) in bits `240..247`; row `i` sits at bit `40 * (i % 6)`
of word `i / 6`, as `end (20) | charge (20)`:

- `charge`: millionths of the fill (0.01 bp, `1e12` at `1e18`). Rows never charge less than the
  one before.
- `end`: millionths of the vault where the row ends. Ends rise strictly; the last row's end is
  `0`, and it runs on without end.
- Every bit no row uses is `0`, and `delta + charge_last · 1e12 < 1e18` (else `SpreadTooWide`),
  so every row pays a fill at a positive rate (its output still rounds down, to nothing for the
  smallest fills).

`update` checks all of that before storing (`SizeTable.check`), so pricing never meets a
malformed table. Pricing works in whole units of `tokenOut` worth at the mid, with `ref` the
vault's `tokenOut` balance at the block's first fill in that direction:

- A fill counts for `W = ceil(amountIn · mid)`, from `filled`, the block's count so far.
- Row `i` ends at `floor(end_i · ref / 1e6)`.
- The part of the span `[filled, filled + W)` inside each row pays that row's charge. With `w`
  the fill's exact worth at the mid, `c` the charge of the row the span's last unit falls in,
  and `D` what the rows before it charge less than `c` on their whole units,
  `amountOut = floor(w · (1 - delta - c) + D)`, rounded down once.

A fill split in two counts for at least the whole's units and pays out at most what the whole
does; how far short it comes grows with the legs, since each leg's rounded-up count moves the
ones after it toward dearer rows. `quoteFillable` walks the rows from `filled` with the payout
it may still make, at `1e18` so no row rounds it: a fill fits while its exact payout stays below
`capacity + 1` units, which the output's rounding down takes to `capacity`. That comes to
`floor(w · rate) <= cap` for the rate of the row the fill ends in, and the count to
`w <= 2^104 - 1 - filled`. It answers the largest `amountIn` meeting both, compared exactly
however large the order: one unit of `tokenIn` more would pay out past what the vault can send,
or past the count. A fill that would pay nothing is answered as none.

`fills[pairKey][side]` (`side` 0 when `tokenIn < tokenOut`) packs
`block (48) | ref (104) | filled (104)`: the block, the vault's `tokenOut` balance at its first
fill, and what the block's fills are worth at the mid. A word from another block reads as
nothing filled, so the count starts over each block and a second update in the same block keeps
it. A vault or a count past `2^104 - 1` reverts `FilledOverflow`, in `quote` as in `swap`, and
`quoteFillable` offers no more than the count can still hold.

### `meta` (calldata only)

`meta` is `bytes calldata` and is ignored by the contract. For `quote-updater`:
- Empty (`0x`) when off.
- `version (1B) || flags (1B) || payload` when on. Bit `0x01` is the 8-byte big-endian `quote_id`
  (e.g. `0x0101000000000000abcd`).

---

## Contract changes

### Interface

Every `PropAMM` implements `IPropAMMOracle`. It is not advertised through ERC-165 and there is no
`updateFormat()`: there is nothing to detect. The header's `version` and `flags` are how the format
evolves, and `update` reverts `UnsupportedUpdateVersion` / `UnsupportedUpdateFlags` on anything this
implementation cannot price.

```solidity
interface IPropAMMOracle {
    function update(uint256 pairKey, uint256 header, uint64 maxTs, uint256[] calldata ext, bytes calldata meta)
        external;

    /// Several pairs, all or none. `ext` holds every quote's words, concatenated in `pairKeys`
    /// order; each header's `flags` say how many are its own.
    function updateMany(
        uint256[] calldata pairKeys,
        uint256[] calldata headers,
        uint64 maxTs,
        uint256[] calldata ext,
        bytes calldata meta
    ) external;

    /// Never reverts when stale or empty; used by quote-updater to check landings.
    function latestQuote(uint256 pairKey)
        external
        view
        returns (uint256 header, uint256[] memory ext);

    /// Whether `account` may push quotes, for any pair.
    function isUpdater(address account) external view returns (bool);
}
```

`maxTs` is a `uint64` compared with the full `block.timestamp`, so nothing in the write path wraps in
2106. `update` and `updateMany` emit no event (same as `PrioUpdateRegistry.updateState`), saving
~1.5k–2k gas per quote.

### Write path (`update`, `updateMany`)

Both run every quote through one internal `_store`, so the two can't drift apart:

```solidity
function update(uint256 pairKey, uint256 header, uint64 maxTs, uint256[] calldata ext, bytes calldata)
    external
{
    require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender)); // 1 cold SLOAD
    require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));
    uint256 used = _store(pairKey, header, ext, 0);
    require(used == ext.length, InvalidExtLength(used, ext.length));
}

function updateMany(uint256[] calldata pairKeys, uint256[] calldata headers, uint64 maxTs, uint256[] calldata ext, bytes calldata)
    external
{
    require(isUpdater[msg.sender], UnauthorizedUpdater(msg.sender)); // once for the batch
    require(block.timestamp <= maxTs, QuoteExpired(maxTs, block.timestamp));
    uint256 count = pairKeys.length;
    require(count != 0 && headers.length == count, InvalidBatch(count, headers.length));
    uint256 used = 0;
    for (uint256 i = 0; i < count; i++) {
        used = _store(pairKeys[i], headers[i], ext, used);
    }
    require(used == ext.length, InvalidExtLength(used, ext.length));
}

/// Checks one quote and stores it, reading its ext words from ext[cursor] on.
function _store(uint256 pairKey, uint256 header, uint256[] calldata ext, uint256 cursor)
    internal
    returns (uint256)
{
    uint256 quotedBlock = header >> 208;
    require(quotedBlock == block.number, WrongBlock(quotedBlock, block.number));
    uint256 version = uint8(header >> 200);
    require(version == UPDATE_VERSION, UnsupportedUpdateVersion(version));
    uint256 flags = uint8(header >> 192);
    require(flags & ~SUPPORTED_FLAGS == 0, UnsupportedUpdateFlags(flags));
    uint256 delta = uint64(header >> 128);
    require(delta < SPREAD_SCALE, SpreadTooWide(delta));

    PairQuote storage q = pairQuotes[pairKey];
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
    if (flags & FLAG_SIZE_TABLE != 0) {
        require(cursor < ext.length, InvalidExtLength(cursor + 1, ext.length));
        (uint256 n, uint256 words) = SizeTable.size(ext[cursor]);
        require(cursor + words <= ext.length, InvalidExtLength(cursor + words, ext.length));
        uint256 firstCharge = SizeTable.check(ext[cursor:cursor + words], n);
        require(delta + firstCharge < SPREAD_SCALE, SpreadTooWide(delta + firstCharge));
        uint256 from = flags & FLAG_WIDE_MID;
        for (uint256 k = 0; k < words; k++) {
            _setExt(q, from + k, ext[cursor + k]); // inlineExt[0..3], then overflowExt
        }
        cursor += words;
    }
    q.header = header;
    return cursor;
}
```

### Multi-pair updates (`updateMany`)

- **Shape:** parallel `pairKeys` / `headers` arrays and one flat `ext`, rather than an array of
  `{pairKey, header, ext}` structs: two calldata words per pair instead of five, and `flags`
  already says which `ext` words belong to which quote.
- **One `maxTs` and one `meta` per batch:** every quote in it targets the same block.
- **Auth once:** any updater may quote any pair, so the caller is checked once for the whole
  batch (one cold `SLOAD`).
- **Unlisted pairs:** a quote for a pair the instance does not list is stored and never priced
  (`quote` and `isActive` turn the pair away first, and `addPair` clears it, so listing the pair
  later in the same block does not make it live). Checking the listing on write would cost a cold
  `SLOAD` per quote to guard against the updater, which is trusted with every price anyway.
- **Atomic:** any quote `update` would refuse reverts the whole batch, so storage never holds part
  of a batch, and "storage never holds malformed quotes" still holds. A pair listed twice keeps
  its last quote.
- **Trade-off:** a batch lands or drops as one transaction. Re-pricing one pair means resending
  the batch, and a stale batch takes every pair in it down for that block. Whether to batch, and
  which pairs together, is the updater's choice per transaction; single-pair `update` stays.

**Why check both `block.number` and `maxTs`?**
- Checking only `block.number` breaks on a mainnet missed slot: the next slot 12 seconds later
  still builds `parent.number + 1`, so a builder could land a 12-second-old quote.
- Checking only `timestamp` breaks on chains where multiple blocks share a timestamp.
- Setting `targetBlock = parent.number + 1` and `maxTs = slot_ts` handles both.

### Read path (`isActive` and `_pricing`)

Because `update` rejects invalid quotes before writing, any stored quote whose `blockNumber`
matches `block.number` is already valid:

- **`isActive`** checks `paused()`, `pairVaults[pairKey] != 0`, that the header's top 56 bits are
  `block.number << 8 | UPDATE_VERSION` (1 `SLOAD`), and `tokenOut.balanceOf(vault) != 0`. No
  external oracle call, no `_canPriceFrom`. Comparing the version too means an unwritten header
  (all zero) is never fresh, not even at block 0.
- **`_pricing`** reads `header` (1 `SLOAD`), makes the same freshness check, reads `delta`, and
  reads `mid` from `header` (or `inlineExt[0]` if `FLAG_WIDE_MID` is set). With no fresh quote it
  reverts `StaleQuote(pairKey, quotedBlock)`. Under `FLAG_SIZE_TABLE` it also reads the table's
  words and the direction's `fills` word, and `swap` rewrites that word.
- **Not caught on write:** `_pricing` multiplies `mid` by `10^d`, `d` being `token1`'s
  decimals, in either direction. A wide `mid` past `2^256 / 10^d` (~1.16e41 at the 36-decimal
  maximum, ~1.16e71 for a 6-decimal `token1`) is stored, `isActive` answers true, and every
  `quote` reverts. `update` cannot catch it without calling the tokens' `decimals()`, and
  `isActive` does not call them either, so a token whose `decimals()` stops answering after it
  is listed also leaves `isActive` true while `quote` reverts. A router reads either revert as no
  candidate; `test_update_storesAWideMidTooLargeForTheDecimals` pins the first.

### Managing updaters

One set per instance; any updater may quote any pair.

- `addUpdater(updater)` (`onlyOwner`): reverts `NoUpdater` on the zero address and
  `UpdaterAlreadyAuthorized` on a duplicate. Emits `UpdaterAuthorized(updater)`.
- `removeUpdater(updater)` (`onlyOwner`): reverts `UpdaterNotAuthorized` for an account that is
  not one. Emits `UpdaterRevoked(updater)`. The quotes it landed this block stay; `pause` stops
  them pricing within the block.
- `isUpdater(account)` answers for one address; the events are the full list.
- `addPair(tokenX, tokenY, vault)` (`onlyOwner`, and `initialize`): also clears
  `pairQuotes[pairKey].header`, so a pair listed (or listed again) in a block is not priced from a
  quote stored before the listing.

**Rotating a key:** `addUpdater(newKey)` → switch `quote-updater` to `newKey` →
`removeUpdater(oldKey)`.

---

## Gas

Measured with `forge test` (`contracts/snapshots/PropAMMGasTest.json`): gas inside the call, from
cold storage, without the transaction's 21,000 base cost or calldata. The "before" column is the
snapshot on `main` at `cbf2036`, which reads prices through `MockPUR`, so the real registry's
figures differ somewhat (the doc's earlier estimate was ~7.5k–9.6k saved per cold call). The
in-contract figures include size tables' support (`FLAG_SIZE_TABLE`), which costs a quote
without a table ~450 gas and a `swap` ~480.

### Taker / router

| Call | Before (registry) | In-contract v1.0 | Saved |
|---|---|---|---|
| `isActive` (cold) | 29,383 | **18,370** | 11,013 |
| `quote` (cold) | 39,174 | **28,615** | 10,559 |
| `quoteFillable` (cold) | 44,435 | **33,855** | 10,580 |
| `quote` after `isActive` | 15,674 | **13,615** | 2,059 |
| `quote` (warm) | 9,174 | **7,115** | 2,059 |
| `swap` (warm, after `quoteFillable`) | 68,599 | **66,575** | 2,024 |

Under a size table (USDC/USDT, a 3-row table, so not the same pair as the rows above): `quote`
(cold) **35,253**, two more cold reads (the table's word and the direction's `fills`); `swap`
(warm, after `quoteFillable`, the `fills` word already written in an earlier block) **57,493**.
A pair's first fill under a table writes a fresh `fills` slot, ~17k more.

### Updater

| Call | Gas in the call | Note |
|---|---|---|
| `update`, one pair | **13,709** | 1 `SSTORE` (nonzero → nonzero) + 1 auth `SLOAD` + proxy |
| `update`, wide `mid` | **18,784** | 2 `SSTORE`s |
| `update`, 3-row size table | **18,936** | header `SSTORE`, the table's word rewritten unchanged, and its checks |
| `update`, a new pair's first, wide `mid` and 18-row table | **129,535** | every slot fresh, from cold, with the quote id as `meta`: the most an update `quote-updater` sends costs (52,990 with no table, 79,269 with 6 rows, 104,402 with 12) |
| `updateMany`, four pairs | **30,701** | vs 4 × 13,709 = 54,836, plus 3 × 21,000 base saved |

Each extra pair in a batch costs ~5.6k gas of execution (its `SSTORE`; auth is paid once) plus its
calldata (two more words, ~1k gas), against ~34.7k plus calldata for its own transaction (21,000
base + 13,709). A size table's word is a fresh slot (22,100) the first time an update writes it;
`quote-updater` raises the update's gas limit by 25,000 per word, and a test of its own
(`the_gas_limit_covers_a_fresh_pairs_update`) holds each limit above the fresh-pair figure for
the most rows it covers plus 21,000 and the calldata; CI fails when `forge test` measures one
above the committed snapshot. The other figures are recorded, not guarded: CI regenerates the snapshot rather than
failing on a change, so re-measure before quoting them.

### Updater transactions

Whole transactions on anvil (Foundry 1.9.0, Osaka), receipt `gasUsed`: 21,000 base, calldata and
execution, measured before size tables (at `aaf9d4a`; the table support adds ~70 gas to an
update without one). The registry is `flashbots/priority-update-registry` at `8701e8e`, called with the
slots `quote-updater` sends it today: `[delta, mid]`, plus `quote_id` as a third when it has one.
"Steady" is a pair already written in an earlier block, the usual case.

| Transaction | First write | Steady, `mid` moved | Steady, `mid` unchanged |
|---|---|---|---|
| registry `updateState`, `[delta, mid]` | 70,902 | 36,702 | 33,878 |
| registry `updateState`, `[delta, mid, quote_id]` | 93,250 | 41,950 | |
| `PropAMM.update` | 53,349 | 36,249 | 36,225 |
| `PropAMM.update`, `quote_id` in `meta` | 53,543 | 36,455 | 36,419 |

Per update, the updater saves little: ~450 gas with a moved `mid`, ~5.5k with a quote id (it is
calldata now, not a stored slot), ~17.5k on a pair's first write (~39.7k with a quote id). With
the `mid` unchanged it pays ~2.3k more, because the registry rewrites the `mid` slot to the same
value while the header always changes (it carries the block). The saving that matters is the
taker's, above.

### One batch or one update per pair

In builder mode a pair's update lands only in a block that swaps that pair, and is dropped
otherwise. The estimate below assumes a batch lands whole whenever any pair in it is swapped; how
builders treat a multi-pair transaction is not confirmed. Steady `updateMany` with a quote id, as
above:

| Pairs in the batch | 1 | 2 | 3 | 4 | 6 | 8 | 12 | 16 |
|---|---|---|---|---|---|---|---|---|
| Gas | 37,170 | 43,606 | 50,042 | 56,466 | 69,351 | 82,187 | 107,932 | 133,677 |

That is ~30.7k plus ~6.4k per pair, against 36,455 per single-pair `update`. The batch costs less
only when the blocks that swap any of its pairs swap more of them, on average, than:

| Pairs N | Break-even pairs swapped per block that swaps one | Break-even per-pair swap rate, pairs independent |
|---|---|---|
| 2 | 1.20 | 33% |
| 4 | 1.55 | 29% |
| 8 | 2.25 | 26% |
| 16 | 3.67 | 23% |

The last column also assumes the pairs are swapped independently and equally often. With eight
pairs each swapped in 10% of blocks, the batch costs 60% more gas per block (46.8k against 29.2k);
at 50% each, 44% less (81.9k against 145.8k). Swaps that come together favor the batch: if the
eight are always swapped in the same 10% of blocks, it averages 8.2k against 29.2k. Beyond gas, a batch re-signs every
pair whenever one is re-priced, drops every pair when one goes stale or is withdrawn, needs one key
across the pairs (which breaks the updater's landing attribution), and lands as one transaction
whose builder treatment is not yet confirmed. `quote-updater` sends single-pair `update`.

## Factory v2

`PropAMMFactory` is immutable and takes `oracle` today, so we deploy a new factory (and call
`disableCreation()` on the old one once v2 is live):

```solidity
struct PairConfig {
    address token0;
    address token1;
    address vault;
}

function createPropAMM(address owner, address[] calldata updaters, PropAMM.PairConfig[] calldata pairs)
    external
    returns (address propAmm);
```

`PropAMM.initialize(owner, updaters, pairs)` emits an `UpdaterAuthorized` per updater and a
`PairAdded` per pair. `computeAddress(creator, owner, updaters, pairs)` predicts the address; the
salt commits to the updaters and every pair's vault. The factory's event is
`PropAMMCreated(propAmm, creator, owner)`.

---

## `quote-updater` changes

The updater speaks only the in-contract oracle: the registry path, `--registry` and per-target
detection go away. A target still on the registry-era implementation must be upgraded first.

- **Preflight (`preflight.rs`):** Check auth with `target.isUpdater(signer)`. A target that does
  not answer it is not on this implementation: fail, naming the upgrade. (The registry-era
  implementation has no `isUpdater(address)`; the registry's is `isUpdater(address,address)`.)
- **Signing (`update.rs`, `quoting.rs`, `node.rs`):** Send tx to `target` instead of `registry`.
  Set `targetBlock = head.number + 1`, `maxTs = stamp.ts` (advances +12s on missed slots), and put
  `quote_id` in `meta`. Each pair keeps its own key (the config refuses a key shared by pairs) and
  sends single-pair `update`: see [Gas](#one-batch-or-one-update-per-pair) for when a batch would
  pay, and the landing check below for why a shared key would break attribution.
- **Landing check (`landing.rs`):** Call `target.latestQuote(pairKey)` at the target block (no
  `from: target` spoofing needed) and compare `(header, ext)` against signed quotes. As on the
  registry, the updater counts a quote for the block as its own landing when its `(delta, mid)` is one it
  signed, or when its key's nonce moved past the one it signed with. That is a reading, not a
  proof: another key writing a price it signed, a reverted transaction of its own that spent the
  nonce, or another updater landing after it in the same block all read as its landing.

---

## Migrating existing proxies

New proxies from Factory v2 never touch a registry. There is no registry fallback, so an existing
proxy (like `elzorro2`) stops quoting from its upgrade until its first own quote lands: a few
blocks if the owner batch and the updater switch are coordinated.

1. **Update builder allowlists** for `tx.to = proxy` (if needed), ahead of time.
2. **If the instance ever moved registries** (`setOracle`), revoke its keys on each earlier one
   with `removeUpdaterFrom(registry, key)` first: the new implementation has no registry functions
   at all. (Such keys can no longer price the instance after the upgrade, which never reads a
   registry; revoking them keeps them from writing lanes anything else might read.)
3. **One owner batch** (a Safe multisend), in this order:
   - `removeUpdater(key)` for each key on the current registry, while the registry-era
     implementation can still revoke it. The keys are the registry's `UpdaterAdded(proxy, key)`
     logs not followed by an `UpdaterRemoved`; check each with `isUpdater(proxy, key)` there.
   - `upgradeToAndCall(newImpl, "")`. Slot 2 is left holding the old registry's address
     (`__DEPRECATED_oracle`) and is never read; slot 3 keeps any pausers.
   - `addUpdater(key)` for each updater, on the new implementation. The same key can stay: it is
     revoked on the registry and authorized on the instance.

   `removeUpdater` and `addUpdater` keep their names and selectors across the upgrade but change
   meaning: before it they act on the registry, after it on the instance. Their place in the batch
   decides which.
4. **Start the updated `quote-updater`** once the batch has landed. Its preflight asks the target
   `isUpdater(signer)`, which the registry-era implementation does not answer, so it refuses to
   start before the upgrade. The pair is dark from the upgrade until its first own quote lands.
5. **Confirm landings** with the updater's per-block read-back (`latestQuote`). It shows the
   pair's last stored quote, not which transaction stored it. As on the registry, the updater counts a quote for the block as its own landing when its `(delta, mid)` is one it
   signed, or when its key's nonce moved past the one it signed with. That is a reading, not a
   proof: another key writing a price it signed, a reverted transaction of its own that spent the
   nonce, or another updater landing after it in the same block all read as its landing.
   To settle a block, look for a successful receipt, in that block, of a transaction the updater
   signed for it.

---

## Future upgrades (retail flow, etc.)

`PairQuote` already has `inlineExt[4]` + `overflowExt`, and `header` reserves `flags` bits `2..7`
and `version`. Future upgrades need **no storage migration** and **no `version` bump**.

Each new feature takes the next `flags` bit and appends its own words to `ext[]` in bit order. When
a feature is off, it adds 0 words. Old contracts reject unknown flag bits on write.

- **Size tables (`FLAG_SIZE_TABLE = 0x02`): implemented**, superseding PR #49 (which was built on
  the registry). See [Size table](#size-table-flag_size_table). 1–6 rows = **2 total slots**
  (`header` + `inlineExt[0]`), even with `quote_id` on; `fills` is keyed per block, not per
  timestamp. `SUPPORTED_FLAGS` is `0x03`.
- **Retail flow (`FLAG_RETAIL_DELTA = 0x04`):**
  - Appends 1 word: `uint64 retailDelta` at `1e18` (`<= delta`) in bits `0..63`.
  - `_pricing` only reads this word when `msg.sender` is an attested Facilitator, so regular swaps
    pay **0 extra `SLOAD`s** even when retail flow is enabled.
  - Independent of size tables: its word follows the table's.
- **Asymmetric tables / spreads (`FLAG_ASYM_TABLE = 0x08`):**
  - Appends a sell-side table; takers only read the side they trade.
- **Breaking header change (if ever needed):**
  - Bump `version` (`1 → 2`). During rollout the contract accepts both versions, so old and new
    updaters both work with zero downtime; a later upgrade drops version 1.

---

## Security & audit notes

- `update(...)` and `updateMany(...)` make **zero external calls** and are non-payable.
- `updateMany` is atomic: one bad quote reverts the batch.
- Any updater can price every pair, as on the registry: a leaked updater key can misprice the whole
  instance until `removeUpdater` (or `pause` within the block).
- All validation happens on write, so storage never holds malformed quotes: when `isActive` says
  yes, `quote` prices from this block's quote. A trade can still be refused for its size or impact,
  as from any quote at that price. Two things revert every trade while `isActive` says yes: a wide
  `mid` too large to scale by `token1`'s decimals, and a token whose `decimals()` stopped
  answering after it was listed (see the read path).
- `addPair` wipes the quote header; an unlisted pair's quote is never priced from. `latestQuote`
  does not check the listing, so it returns a removed pair's last quote until the pair is listed
  again.
- No registry code is left: an upgraded proxy's slot 2 is never read.
- Because `PropAMM` holds vault token approvals and was audited before this change (FuzzingLabs,
  Nov 2026), run a focused diff audit on `update`, `updateMany`, `isUpdater`/`pairQuotes` (slots
  4–5), the updater functions, the removed registry paths, and Factory v2 before mainnet deploy.

---

## Test vectors

Values: `blockNumber = 24,000,000 (0x0000016e3600)`, `version = 1 (0x01)`,
`delta = 5 bp = 5e14 (0x0001c6bf52634000)`, `mid = 1600e18 (0x56bc75e2d631000000)`.
Header bytes: `blockNumber (6B) | version (1B) | flags (1B) | delta (8B) | mid (16B)`.

**v1.0 — Base quote + `quote_id = 0xabcd` (1 slot):**
```
header: 0x0000016e360001000001c6bf526340000000000000000056bc75e2d631000000
ext:    []
meta:   0x0101000000000000abcd
```

**v1.0 — Wide mid `10⁴⁰` (`flags = 0x01`, 2 slots):**
```
header: 0x0000016e360001010001c6bf5263400000000000000000000000000000000000
ext[0]: 0x0000000000000000000000000000001d6329f1c35ca4bfabb9f5610000000000
```

**Size table (`flags = 0x02`) — 3-row table `10:0, 30:2, rest:5` (2 slots):**
```
header: 0x0000016e360001020001c6bf526340000000000000000056bc75e2d631000000
ext[0]: 0x000300000000000000000000000000000000000001f4493e0000c8186a000000
```

**Future: size table + retail flow (`flags = 0x06`, rejected until retail flow lands) — table + `retailDelta = 1 bp` (3 slots):**
```
header: 0x0000016e360001060001c6bf526340000000000000000056bc75e2d631000000
ext[0]: 0x000300000000000000000000000000000000000001f4493e0000c8186a000000
ext[1]: 0x00000000000000000000000000000000000000000000000000005af3107a4000
```

---

## Rollout steps

1. Confirm direct-update support with Titan, Quasar, and BuilderNet.
2. ~~Implement v1.0 in `PropAMM` + `PropAMMFactory` v2, unit/fuzz/mutation tests, and gas
   snapshots.~~ Done. The elzorro2 fork test (`test/fork/InContractOracleUpgrade.t.sol`) still has
   to be run with `FORK_RPC`.
3. ~~Update `quote-updater`, `e2e/mocks.py`, `e2e/stocks/run.sh`, `Makefile`, `deploy/alerts`,
   and `docs/production.md`.~~ Done.
4. Diff audit on the new contract code.
5. Per live proxy: the owner batch (revoke registry keys, upgrade, add updaters), then start the
   updated `quote-updater`, then verify landings.
6. Deploy Factory v2 and call `disableCreation()` on Factory v1.
7. ~~Size tables (`FLAG_SIZE_TABLE`) on top, superseding PR #49.~~ Done: contracts,
   `quote-updater` (`size_charges`), the backoffice field and `--check`'s probe of `fills`.
   Rebase `feat/retail-flow` (`FLAG_RETAIL_DELTA`) on top.
