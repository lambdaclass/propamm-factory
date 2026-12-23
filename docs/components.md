# The pieces

## The contracts

`PropAMMFactory` creates PropAMM instances. One call does it:

```solidity
createPropAMM(owner, updaters, pairs)
```

`owner` manages the instance afterwards, `updaters` are the addresses allowed to publish quotes,
for every pair, and `pairs` is a list of `(token0, token1, vault)`: the two tokens and the wallet
that holds the inventory for that pair. Each pair can have its own vault. `computeAddress(creator, owner, updaters, pairs)` predicts the instance's address; the CREATE2 salt commits to the creator, the updaters and every pair's vault, so two creations that differ only in a vault land at different addresses.

The factory has an owner of its own, set when it is deployed, whose one power is
`disableCreation`: it stops `createPropAMM` for good and emits `CreationDisabled`. Nothing turns
creation back on. Instances already created keep working, and the factory's owner has no say
over them.

`PropAMM` is the instance. The owner can add and remove pairs (`addPair`, `setPairVault`,
`removePair`), add and remove updaters (`addUpdater`, `removeUpdater`) and pause it. Traders call `swap`; anyone can call `quote` and `isActive` to see what a trade
would get.

The owner can also add pausers (`addPauser`, `removePauser`): accounts that can `pause`, and
do nothing else. They are meant for an owner that is slow to act, such as a multisig, so any one
of several keys can stop quotes and swaps at once. Only the owner can `unpause`. `isPauser`
answers for one account; there is no on-chain list, so the instance's `PauserAdded` and
`PauserRemoved` logs are the record of who holds the role.

### Quotes

Every instance stores its own quotes (`IPropAMMOracle`). This is how a PropAMM takes prices, not
an optional extension, so nothing advertises or detects it. An updater sends
`update(pairKey, header, maxTs, ext, meta)`, or `updateMany(pairKeys, headers, maxTs, ext, meta)`
for several pairs in one transaction; any updater may quote any pair. The header
packs the whole quote into one word:

```
bit 255        208 207   200 199   192 191     128 127          0
    | blockNumber | version | flags |   delta   |      mid      |
```

`delta` and `mid` are at 1e18, so an inline `mid` covers prices up to ~3.4e20 whole `token1` per
`token0`. `version` is 1. Flag `0x01` is a `mid` too wide for 128 bits, which then travels as
the quote's first `ext` word; flag `0x02` is a size table, whose words follow it; flag `0x04` is
a retail delta at 1e18, no greater than `delta`, whose word comes next; flag `0x08` is a second
size table, for takers selling token1, whose words are the last (see below).
Each feature takes the next flag bit and appends its words to `ext` in bit order, and an
implementation rejects any bit it does not know: `0x10` to `0x80` are refused today, and so is
`0x08` without `0x02`. `meta` is the updater's own data (a quote id)
and is not stored. A quote lands only from an updater, only in the block its
header names, and only while `block.timestamp <= maxTs`: the block number keeps it from pricing in
a later block that shares its timestamp, and `maxTs` from landing twelve seconds late after a
missed slot. Everything a quote is priced on is checked before it is stored (the version, no
unknown flag, a `delta` below one, a nonzero `mid`, well-formed size tables whose last row
leaves `delta` plus its charge below one, a retail delta no greater than `delta`, exactly the
`ext` its flags call for), so a
stored quote for this block is one `quote` prices from: a trade it then refuses (more than the
vault holds, or an impact past the spread scale) it would refuse at that price from any quote.
Three things are not caught on write and revert every trade while `isActive` answers true: a wide
`mid` so large that scaling it by `token1`'s decimals overflows (`update` makes no external call,
so it cannot read them), a token whose `decimals()` stopped answering after it was listed, and,
under a size table, a vault's output-token balance, or what a block's fills paying that token
out of the vault are worth, past the `2^104 - 1` that `fills` holds (`FilledOverflow`, for every
trade paying it out).
`updateMany` checks every quote the same way, and the caller once; one bad quote reverts the whole
batch. It takes parallel `pairKeys` and `headers` arrays and one flat `ext`, two calldata words per pair rather than five for an array of structs, since each header's flags, and a size table's row count, say which `ext` words are its own. A batch lands or drops as one transaction: re-pricing one pair means resending the batch, and a stale batch takes every pair in it down for that block. A quote for a pair the instance does not list is stored but never priced from;
`latestQuote` still returns it until `addPair` lists the pair, which clears it.

A quote is good for the block it names. Each update carries a pair's full state for that block,
never a change from the last one: in builder mode an update lands only if someone trades in its
block, so the one before may never have landed. `latestQuote(pairKey)` answers the last quote
stored, fresh or not, for the updater to check what landed.

Rotating an updater's key needs no gap: `addUpdater` the new key, switch the updater to it,
`removeUpdater` the old one. Revoking a key stops its next update, not the quotes it already landed in the block; `pause` stops those from pricing within the block. `isUpdater` answers for one address; the `UpdaterAuthorized` and
`UpdaterRevoked` events are the full list. Listing a pair clears any quote stored for it, so a
pair listed in a block, for the first time or again, prices only from a quote that lands after.

An instance created by an earlier implementation, which read prices from an external registry,
stops reading it once upgraded to this one: its pairs quote only once their own quotes land. Revoke
its keys on the registry (`removeUpdater`, on the earlier implementation) in the same owner batch as
the upgrade, then `addUpdater` on the new one: the two functions keep their names and selectors
across the upgrade, so which one a call reaches depends on its place in the batch. The steps are
in [production.md](production.md#migrating-a-propamm-off-the-registry).

The storage layout, with the quote state appended after the slots earlier proxies already use:

```solidity
TokenPair[] public tokenPairs;                              // slot 0
mapping(uint256 pairKey => address) public pairVaults;      // slot 1
address private __DEPRECATED_oracle;                        // slot 2, never read
mapping(address account => bool) public isPauser;           // slot 3
mapping(address account => bool) public isUpdater;          // slot 4
mapping(uint256 pairKey => PairQuote) internal pairQuotes;  // slot 5
mapping(address vault => mapping(address token => uint256)) public fills; // slot 6, size tables' counts

struct PairQuote {
    uint256 header;                          // base + 0
    uint256[4] inlineExt;                    // base + 1..4, the first four ext words
    mapping(uint256 => uint256) overflowExt; // base + 5, ext words past the fourth
}

// ERC-7201 namespace propamm.storage.Retail, at
// R = 0xad4b548462be47602120b25424457b0f2bd449a5ba68a7b955fe60f3c8607b00
struct RetailStorage {
    mapping(address signer => bool) signers;                          // R + 0
    mapping(address signer => mapping(uint256 word => uint256)) nonces; // R + 1
    address facilitator;                                              // R + 2
    uint256 signerCount;                                              // R + 3
}
```

`base` is `keccak256(abi.encode(pairKey, 5))`. Word `i` of a quote's `ext` is stored at index `i`: slot `base + 1 + i` for the first four, slot `keccak256(abi.encode(i, base + 5))` from the fifth on. In a batch, `i` counts from the start of that pair's own words. Each feature's words come right after those of the lower flag bits the quote carries, so the index depends on the flags (`t = ceil(n / 6)` is how many words a table of `n` rows takes, and `u` the same for the second table):

| Flags | Wide `mid` | Size table | Retail delta | Second table |
|---|---|---|---|---|
| `0x00` | - | - | - | - |
| `0x01` | 0 | - | - | - |
| `0x02` | - | 0 to t - 1 | - | - |
| `0x03` | 0 | 1 to t | - | - |
| `0x04` | - | - | 0 | - |
| `0x05` | 0 | - | 1 | - |
| `0x06` | - | 0 to t - 1 | t | - |
| `0x07` | 0 | 1 to t | t + 1 | - |
| `0x0a` | - | 0 to t - 1 | - | t to t + u - 1 |
| `0x0b` | 0 | 1 to t | - | t + 1 to t + u |
| `0x0e` | - | 0 to t - 1 | t | t + 1 to t + u |
| `0x0f` | 0 | 1 to t | t + 1 | t + 2 to t + u + 1 |

An index can hold one feature's word in one quote and another's in the next. That is safe because an update writes every word its flags call for, and a quote is only read by its own flags and its own tables' row counts.

Slots 0 to 3 keep their positions so earlier proxies upgrade in place; slot 2 still holds an upgraded proxy's registry address. `isUpdater` must never take slot 3: both are `mapping(address => bool)`, so every pauser would read as an updater. `test_storage_writesWhereTheLayoutSays` pins slots 0 to 5 and `test_storage_fillsSitAfterTheQuotes` slot 6, `test_storage_retailSitsInItsNamespace` the retail namespace and `test_aRetailDeltaIsStoredAfterTheSizeTableAndNothingOverlaps` the `ext` indexes. State added later goes after slot 6, or in a namespace of its own. `inlineExt` is a fixed array with no length slot, since the flags say how many `ext` words a quote has; a quote with no flags never touches it. Words a feature stops sending are left in place: they are never read without the flag that wrote them, and keeping them nonzero makes turning the feature back on cheaper (5,000 gas instead of 22,100).

`maxTs` is a `uint64` compared with the full `block.timestamp`, so nothing in the write path wraps in 2106. With no quote for this block, `quote` and `swap` revert `StaleQuote`, naming the block the last quote was for. Since any updater may quote any pair, a leaked updater key can misprice every pair of the instance until `removeUpdater`, or `pause` within the block.

`swap` reverts rather than settle a trade that moves nothing or loses its output: an `amountIn`
of zero, an input worth less than one wei of the output token, and a `recipient` that is the zero
address or the pair's own vault. The instance itself is a valid recipient: a router taking two
hops on one instance names it for the first hop, and the output is then in place as the second
hop's input. `swap` cannot be re-entered from a token's transfer; one swap after another in the
same transaction is fine.

`isActive` answers true when `quote` has what it needs to price the pair: the instance is not
paused, the pair is listed, it has a quote for this block, and the vault holds some of the output
token. Freshness compares the header's block number and version together, so an unwritten header
(all zero) is never fresh, not even at block 0. It never reverts and is not told a size, so a quote for a real amount can still fail on
the vault's balance, and a swap on its allowance.

An instance logs the configuration it starts with: `initialize` emits an `UpdaterAuthorized` per
updater and a `PairAdded` per pair, the events later changes emit. `update` logs nothing. The
factory's `PropAMMCreated` names the instance, its creator and its owner. `setPairVault` to the
vault a pair already has reverts, like `removePair` of a pair that is not listed, `addUpdater`
of an address that already is one, `addPauser` of a pauser the instance already has and
`removePauser` of an account that is not one: no event reports a change that did not happen.

Instances also implement `IPropAMMFillable`, advertised through ERC-165, which
`PropAMMRouter`'s split routing (`swapSplitV1`) prices a venue with in one call:
`quoteFillable(tokenIn, tokenOut, amountIn)` answers with how much of the order the pair's vault
can fill (the lesser of its output-token balance and its allowance to the instance) and what that
part pays, so an order larger than the vault still routes its fillable part here. The router
reads every capacity before any leg fills, so two instances it lists must not fill the same
output token from the same vault: when one instance replaces another, take the old one off the
router's venue list first.

A quote can also carry a retail delta (flag `0x04`): a smaller spread, paid in place of the published one
by a swap a venue has vouched for. The venue signs an attestation for the order, and the user sends the swap through a `Facilitator` (`contracts/src/Facilitator.sol`), which checks that the attestation is for that user and that order and then calls the instance's ordinary `swap`, or the router's `swapV1` or `swapViaVenueV1`. From inside `swap`, `quote` and `quoteFillable`, the instance asks the Facilitator it has set (`setFacilitator`) who signed, whoever the caller is, and prices at the retail delta when the attestation covers the leg, the signer is trusted (its own retail signers, `addRetailSigner` and `removeRetailSigner`, or the Facilitator's list when it has none) and the attestation's nonce is unspent. Every other call pays the published spread, through the same `IPropAMM` functions. See [Retail flow](retail-flow.md)
for the design and "Retail flow" in [the manual](manual.md) for the settings.

A fill pays the spread the update publishes, or the retail delta when it is retail, plus a charge for its size. By default that is a
fixed impact, 1 bp for a fill worth the whole vault and in proportion below it. An update can
carry a size table in its place (`SizeTable.sol`): rows of "up to this share of the vault,
this much more", the part of a fill inside each row paying that row's charge. A block's fills
priced under a table and paying the same token out of the same vault are counted together, in
`fills`, on whichever pair they come through, so each continues the table from where the last one stopped and a split
order pays no less than the whole would, split across pairs too. A table of `n` rows
(1 to 255) takes `ceil(n / 6)` words, with `n` in bits 240 to 247 of the first; `SizeTable.sol`
has the rest of the layout, and "Size charges" in [the manual](manual.md) how to set one.

One table prices both directions. Under flag `0x08` the update carries a table per side: the
`0x02` table prices takers selling token0, and a second, checked the same way, takers selling
token1. The shares a table reads follow the token the vault pays out, so one table
already charges the side that drains a scarce token sooner; what it cannot do is charge only
the side that adds to a position the vault holds, which a table per side can. Each `ext` word is
stored at its place in the quote's own `ext`, so the second table starts right after the first,
or after the retail delta when the quote carries one. A taker selling token0 reads its table as
under one; a taker selling token1 reads one slot more, the first table's first word, to
find where its own starts. `latestQuote` returns both tables as sent.

Instances also implement `IPropAMMPullPayment`, advertised through ERC-165, for callers that pay by allowance instead of transferring first: `swapPull` takes `tokenIn` from `msg.sender` straight to the pair's vault and prices what the vault received, so it takes fee-on-transfer `tokenIn`.

Sources and tests are in [`contracts/`](../contracts/). `make test` runs the tests, and
`make mutants` checks the tests themselves: it plants one bug at a time in the contracts and
fails if any of them goes unnoticed.

## The quote updater

A Rust program built on the `quote-updater` library. The library does the heavy lifting:
connecting to exchange price feeds, signing the update every block, sending it to the
builders, checking it landed, exposing metrics, applying config changes while running, and
serving the backoffice API. What you write is the part that decides the price.

The library ships three pricing models you can use as they are:

- `fixed`: the same mid and spread, while the pair's market sits inside that spread; it stops
  quoting when the market leaves it (see [pricing.md](pricing.md)). For a pair whose price
  should not move. On a stablecoin pair, `feed` with a band is the better default.
- `feed`: the exchange mid as it is, with the exchange's spread or one you set.
- `volatile`: a spread that widens when the price is moving and a mid that tilts to rebalance
  your vault. This is what you want for something like WETH/USDC.

You can also write your own. A pricing model is one Rust struct with one method that gets
the market price in and returns a mid and a spread. The smallest complete program is about
30 lines, in [`quote-updater/examples/custom_pricer.rs`](../quote-updater/examples/custom_pricer.rs);
[`example/`](../example/) is a fuller one that reads the vault and adds guards and logging.
[`building-your-own.md`](building-your-own.md) explains how.

Everything else is configuration: a TOML file with your PropAMM's address, your RPC, your
builders, and one block per pair saying which tokens, which exchanges to follow, which
pricing model with which settings, and the name of the environment variable holding that
pair's signing key. `--check` validates all of it against the chain and prints what it would
publish, without sending anything. [`manual.md`](manual.md) is the operating manual.

**The backoffice** is a JSON API the updater serves under `/api`. Through it you add and
remove pairs, pick the exchanges a pair follows and their weights, change a pair's pricing
settings and its guards, add builders, and halt or resume a pair. It serves no pages: a
front end, such as the one in [`backoffice-ui/`](../backoffice-ui/README.md), or `curl`,
talks to it. Every change is written to the config file and applied without a restart. You
put it on a private address (your tailnet), and can also require a Google sign-in from an
allowed Workspace domain or address.

## Monitoring

The updater exposes Prometheus metrics for everything it does: whether each pair is quoting,
whether updates are landing, the price feeds, the builders, the signer's ETH balance.
[`deploy/alerts/`](../deploy/alerts/) has the alert rules for them. [`deploy/`](../deploy/)
runs Prometheus with those rules, Alertmanager posting them to Slack, Grafana with a
dashboard of the updater, and a Postgres database where the updater records every quote it
published and why, so you can look at it later.
