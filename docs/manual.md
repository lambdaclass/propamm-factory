## Builder mode (default)

Instead of submitting `update` transactions to an RPC node, the updater can act as a
maker to one or more block builders: it signs each block's update locally and streams it
to every configured builder as a Protocol Buffers quote update over its own authenticated
WebSocket. [Titan defined this quote-update protocol](https://docs.titanbuilder.xyz/propamms/makers)
and other builders implement it, so nothing here is specific to any one of them. Each
builder keeps only the latest quote per maker and places it ahead of taker trades in the
block it builds; an update no taker trades against never lands on-chain, and quote updates
through this endpoint pay no priority fees. Access is gated per builder: each one's
`Authorization` API key comes from its own onboarding — a business step, not a code one.
The RPC node is still used for reads (the latest block, for the base fee and timestamp the
update is stamped with, and the updater's nonce). An update names the block after the latest
one, and PropAMM accepts it only in that block and only while its timestamp is at most the
update's `maxTs`, one block time after the latest block's; when that slot passes with no block
in it (a missed slot), the updater re-stamps and re-signs the same update for the following
slot, so the builders are not left holding a quote no block can carry.

How the updater learns of a new block is up to you. By default it polls the head over
`--rpc-url` every `--requote-ms` (at least 250ms) and fetches each new block once, which works
with any node. Pass `--rpc-ws-url wss://…` (`RPC_WS_URL`) and it subscribes to the node's
`newHeads` instead: every new block's header is pushed the moment the node has it, so the
pairs roll to the next block sooner and fetch nothing per block, and the head is only polled
as a slow liveness check. Polling covers any spell the subscription is down, so a WebSocket
endpoint that drops costs nothing but the push.

Either way, a head is not taken at its word. One that does not follow the head the updater
holds (an older block, or one more than 32 blocks past it) is kept out, so a single absurd
answer from a node, or from one replica behind a load balancer, changes nothing. If the
node keeps saying so for 36 seconds, with nothing in that time agreeing with the head the
updater holds, the updater takes the node's head instead and logs that it did. Two details
keep that from being fooled. A head far ahead has to grow as well as be repeated, so a node
stuck on one absurd number is never believed, while a chain that really moved on is; and
answers that agree with the head the updater holds do not cancel it, so one replica stuck
far behind cannot keep the updater there. And the node has to be saying so the whole time:
two stray answers with an outage between them start the count over. A pair that was quoting
past the old head logs `the chain head moved back`, withdraws that quote and goes on from
the new head.

Every configured builder is quoted with the *same* signed transaction — signed once per
block and sent byte-identical to each connection. That is safe by construction: the
transaction's nonce and hash are the same everywhere it is held, so however many builders
hold the quote, at most one of them can ever get it included. Fan-out only multiplies the
chance of inclusion, never the chance of a double-send.

**The builders you list are a trust boundary.** What a builder holds is a transaction it
can include, not an instruction it has to follow. Every requote inside a slot is a complete
signed `update` for the same block, with the same nonce and the same `maxTs`, so each of them
stays valid for that whole slot. The protocol asks a builder to keep only the latest and to drop
a quote the updater withdraws, and nothing enforces either: a withdraw is a request. A
builder, or any region of one the stream reaches, can include any version it was sent during
the slot, including an earlier price or one the updater has withdrawn since (a tripped
breaker, a stale feed). What PropAMM does bound is the slot: it takes an update only in the
block its header names and not past its `maxTs`, so a quote never lands later than the slot it
was signed for. List the builders you would trust with that choice and no others.
`disable_cross_region` keeps a quote in the region it was sent to; left off, a builder's
other regions hold it too. Every entry, and every region it reaches, is one more party that
can pick which of a slot's prices lands.

```bash
UPDATER_KEY_USDC_USDT=0x... my-quote-updater \
  --config config.toml \
  --rpc-url https://<your-mainnet-rpc>
# builders come from config.toml's [[builder]] entries; --mode builder is the default
```

### `[[builder]]`

The builders to quote are `[[builder]]` tables in the config file, each with a `name`
(unique, used in logs), an `endpoint` (`ws://` or `wss://`), and an `api_key` sent verbatim
as the `Authorization` header. They are why a filled-in config file holds secrets: keep it
0600 and out of git. Regional endpoints are just separate entries: add `titan-ap` and
`titan-us` tables alongside a `titan-eu` one to fan out across regions, each with its own
optional `disable_cross_region` override of the `[settings]` value. Unknown fields are an
error rather than a silently-ignored default, so a misspelled key fails at startup instead
of leaving an API key empty or a region unpinned.

`--builders <path>` still reads the same `[[builder]]` entries from a separate file, and
when given it replaces the config file's list rather than adding to it, so exactly one
list is ever in force.

At least one configured builder must connect for a pair to start quoting: a config where
nothing connects is almost always a typo or a revoked key, and refusing loudly beats
silently quoting to no one. Each pair's startup table shows which builders connected and
prints `quoting with N/M builders live`; if none did, the pair exits with `no builder
connected (N configured); check the endpoints and API keys in the config file, or pass
--mode node to send update transactions to --rpc-url instead` (and its supervisor
retries on a backoff). Once running, nothing is fatal: a builder that drops is redialed
every 2 seconds while the others keep quoting, and the per-block summary line shows each
builder's ack (or `down: <reason>`) in its own column.

### The config file

One TOML file, passed with `--config` (required), holds the whole configuration: the
target, the `[settings]`, the `[[pairs]]` and the `[[builder]]` entries. The only thing
outside it is the updater keys, which stay in the environment and are named, never valued,
by each pair's `key_env`. Copy `quote-updater/config.example.toml`, which documents every
key:

```toml
target = "0xYourPropAMM"      # one PropAMM; every lane below belongs to it

[settings]                    # every key optional; a flag or env var beats the file
mode = "builder"
rpc_url = "https://<your-mainnet-rpc>"
requote_ms = 50
metrics_addr = "127.0.0.1:9464"

[[pairs]]
tokens  = ["0xC02aaA39...", "0xA0b86991..."]   # [base, quote], market orientation
symbol  = "ETHUSDC"                            # one Binance market; or `sources`
key_env = "UPDATER_KEY_WETH_USDC"              # names this pair's key variable
pricing = { kind = "feed", delta = "0.0005" }  # the pricing kind and its keys; delta optional
```

### Where the mid comes from: one venue or several

`symbol = "ETHUSDC"` is the short form of one Binance market. A pair can instead read
several markets, at one venue or many, and publish their weighted average:

```toml
[[pairs]]
tokens  = ["0xC02aaA39...", "0xA0b86991..."]
key_env = "UPDATER_KEY_WETH_USDC"
pricing = { kind = "feed", delta = "0.0005" }
min_sources = "2"
sources = [
  { venue = "binance", symbol = "ETHUSDC", weight = "2" },
  { venue = "okx",     symbol = "ETH-USDC", weight = "1" },
  { venue = "kraken",  symbol = "ETH/USDC" },                 # weight blank is 1
]
```

Every source is its own feed: its own socket (or poll), its own reconnects, its own
`quote_updater_venue_feed_*` series labelled `(pair, venue)`. A task per pair, the
composite, recomputes `Σ weight·mid / Σ weight` whenever any source delivers, and writes
the result where the quote loop reads its price. Nothing after that point knows there
was more than one venue: the band, the breaker, the volatile pricing and the builder path
see one mid. Weights are relative (2 and 1 mean the same as 0.667 and 0.333) and are
applied over the sources whose latest price is fresh, under 30 seconds old. A source
that goes quiet drops out and its weight is spread over the rest, so one venue's outage
costs a little accuracy rather than the quote. `min_sources` (default 1) is the floor:
below it the pair publishes nothing, the last composite ages out like a stalled feed
always did, and the lane is withdrawn.

The breaker and the σ history judge the composite, because that is the number the lane
publishes. A pair with more than one source needs a `delta` or the volatile knobs: there
is no single book whose spread it could copy.

Three consequences of averaging worth choosing deliberately:

- **Every source must price in the same quote currency.** The average does not convert:
  mixing Coinbase's `ETH-USD` with Binance's `ETHUSDC` averages dollars with USDC, which
  is right only while the two trade at par, and through a depeg of either publishes the
  wrong price. So the startup cross-check fails a USDC or USDT pair read from the base's
  market in another of USDC, USDT or USD, and fails any other difference (a different
  asset, or another quote), unless the pair sets `allow_symbol_mismatch`. With it, a market
  in another dollar runs, still with a warning that it is averaged at par. A token whose
  `symbol()` cannot be read fails the check too: it has nothing to compare the stream
  with, and the pair fails until `allow_symbol_mismatch` says you compared them yourself.
- **A venue dropping out steps the mid by the disagreement between venues.** The fresh set
  changes, so the average moves by however far the departing venue sat from the rest. The
  breaker judges that step like any other, so `max_deviation` has to be larger than the
  dispersion you expect between your venues, or one venue going quiet halts the pair.
  Halting is the right outcome for a dispersion nobody expected; the number just has to be
  chosen with it in mind.

The venues, and how each spells a market (wrapped tokens are spelled as the underlying,
`WETH` as `ETH`, so the startup cross-check knows what to expect at each):

| venue | spelling | how it is read |
|---|---|---|
| `binance` | `ETHUSDC` | bookTicker stream |
| `coinbase` | `ETH-USD` | Advanced Trade ticker stream |
| `kraken` | `ETH/USD` | ticker stream (v2) |
| `okx` | `ETH-USDC` | tickers stream |
| `bybit` | `ETHUSDC` | level-1 order book stream |
| `kucoin` | `ETH-USDC` | level-1 order book stream, socket URL fetched over HTTP first; the book as it stands is read once over REST on each connection, since the stream sends only changes |
| `bitget` | `ETHUSDC` | ticker stream |
| `gate` | `ETH_USDC` | book_ticker stream; the book as it stands is read once over REST on each connection, since the stream sends only changes |
| `mexc` | `ETHUSDC` | REST, polled every second (its stream is protobuf-only) |
| `ondo` | `AAPLon` | Ondo's own price for one of its stock tokens, polled every second with the key in `ONDO_API_KEY` (docs/stocks.md) |

CoinGecko is not a price source. The updater uses it for one thing: the USD price of every
vault token, once a minute, for the dashboard's vault totals (`quote_updater_token_price_usd`
and `quote_updater_vault_value_usd`). A paid-plan API key in `COINGECKO_API_KEY` sends those
requests to its paid API (`pro-api.coingecko.com`); once a minute is about 43,000 calls a
month. `[settings.endpoints] coingecko` points them somewhere else, for a mock.

You do not have to know how each venue spells a market. The backoffice's lookup
(`GET /api/lookup?token0=<address>&token1=<address>`) finds it from the two token
addresses: the updater reads each token's `symbol()` on chain (a wrapped token is read as
its underlying, `WETH` as `ETH`), asks every exchange for its own list of markets, and takes
the tradable market whose base and quote are exactly those two names, with the name the
exchange gives it. The one fallback: a pair quoted in USDC or USDT that an exchange does not
list exactly takes whichever of that exchange's USDC, USDT and USD markets trades the most,
with a note, but answers it as not to be chosen for the operator (`"stand_in": true`,
`"selected": false`): averaged as if at par, it fails the startup cross-check unless the pair
sets `allow_symbol_mismatch`. Any other quote matches exactly or that venue has no
suggestion. A market in the pair's own quote is answered `"selected": true`, and those are
the ones a front end starts from. Weights are suggested from each market's 24h volume
(largest 10). The preview (`GET /api/preview`, a websocket) then dials the venues you choose
live, with the same feed code the updater runs, and streams each one's mid plus the weighted
composite, so what would be published can be seen before the pair is added. Neither saves
anything. A venue the lookup could not fill is filled by hand, and its live price in the
preview shows whether the symbol typed works. [The backoffice](#the-backoffice) has the
preview's details.

`--check` dials every source and prints one line per venue under a multi-source row, so a
venue with a wrong symbol, or one disagreeing with the others, shows up before anything is
published. Each venue can be repointed (a mock, a regional endpoint) from
`[settings.endpoints]`; `binance_ws` is the older spelling of its Binance entry.

### Late venues: prices that arrive behind the exchange

One optional key, `max_source_lag_ms`, leaves a venue out of a pair's average while its
prices arrive later behind the exchange's own timestamps than the pair allows, and brings
it back on the first prompt frame. Off unless set; a pair that leaves it unset quotes
exactly as before.

```toml
[[pairs]]
# ...
sources = [
  { venue = "kucoin", symbol = "ETH-USDT", weight = "2" },
  { venue = "okx",    symbol = "ETH-USDT" },
]
min_sources = "1"
max_source_lag_ms = "1500"
```

Why the freshness rule is not enough. A venue is fresh while frames keep arriving: its
sample is re-stamped by every frame, and it is dropped only after 30 seconds with no frame
at all. A stream that is alive but running behind its exchange never trips that: frames
keep arriving on time, each one carrying a price from seconds or minutes ago. It happens on
a lossy route to an exchange: the socket's queue falls tens of seconds behind for minutes
at a time, then drains in seconds the way a queue does, while the exchange's other venues
stay current. Frames keep arriving, so nothing drops out, and the pair quotes prices tens
of seconds old.

What the key measures is the stream, not the market. Most venues write the exchange's own
clock reading into every price frame: Kraken (`timestamp`), Coinbase (`timestamp`), OKX (`ts`),
Bybit (`ts`), KuCoin (`timestamp`), Bitget (`ts`), Gate (`t`) and Ondo (`timestamp`). The feed subtracts that from
the frame's arrival, which gives how long the frame took to reach us. A backlog makes every
frame late by seconds; a quiet book whose last frame arrived promptly reads as prompt
however long ago that was, so a thin market is not read as a late one. That difference is
the reason this is lateness and not the age of the price. "Usual" lag is subtracted first:
the least lag the venue's frames have had over the last hour, taken only from minutes in
which at least two frames arrived (so one odd frame cannot set it, and a venue sending
under two frames a minute gets no baseline and has its whole offset counted). That absorbs
the network's ordinary latency and this host's clock offset from the exchange's, within
bounds that differ by direction: a host clock up to 1 second ahead of the exchange's is
absorbed, since the baseline is capped there, and beyond it every frame reads late by the
excess, which fails closed (the venue drops out); a host clock up to 2 seconds behind is
absorbed, since a stamp more than 2 seconds ahead of its arrival is left out of the
baseline and counted in `quote_updater_venue_future_stamps_total`, and beyond it every
frame's lateness reads as zero, which fails open (a backlog goes unseen). Both are far
outside what a host kept on NTP drifts, which is why the host must be. Because of the 1
second cap a backlog always shows, even one that started before the feed was dialled or
lasts longer than the hour. A step of the host clock (an NTP correction, a resume from
sleep) restarts the baseline.

A venue whose latest frame was late is out of the average, its weight spread over the
rest, until a prompt frame arrives. The pair's `min_sources` then decides, as it already
does, whether the pair keeps publishing on the venues left. When it cannot, the composite
withdraws its price at once, so the next tick is refused and the quote is cancelled at
every builder (an empty-tx update, kept in force until enough venues are fresh again); it
does not leave the last price standing to age out, since with a late venue that price was
already behind. With a single venue, a late frame is therefore an immediate withdrawal.
Nothing latches. `quote_updater_venue_late{pair, venue}` reads 1
while a venue is out for this, the updater logs a line when it drops out and when it comes
back, and `PusherVenueLate` raises a ticket after five minutes of it.

Binance's spot `bookTicker` carries no event time (its frame is `u s b B a A`) and MEXC is
polled over REST, whose body carries none, so those two are never left out for lateness; a
pair whose venues are only those is refused the key, since it would do nothing. Binance
itself falling behind is therefore still not seen by anything in the updater.

1500 ms is a sensible value on any pair: it is a statement about the network and the
exchange's queue, not about the token. Through the backoffice it is a key of the pair's
JSON like any other, and a `PUT` of the pair without it clears it.
Rolling back to a version without this key: the config parser refuses keys it does not
know, so remove `max_source_lag_ms` from every pair before downgrading.

### Venues that disagree

A pair with two or more venues stops quoting while they disagree by more than a limit, and
starts again on the first tick they agree. This is on for every such pair, with nothing to
set.

Why. The average of a pair's venues looks like a price whether or not the venues agree,
and three things make them disagree without anything else noticing:

- A venue's price stops while its connection stays up. A venue is fresh while frames keep
  arriving, and a ping answered counts as a frame, so the last price is re-stamped as
  current for as long as the socket is alive. If the venue's price stream stalls behind a
  live socket, that price is averaged at full weight indefinitely.
- A venue delivers a backlog: frames arrive on time, each carrying a price from seconds
  ago. `max_source_lag_ms` sees that on a venue that stamps its frames; Binance's does not.
- A venue with a thin book is pushed. A few trades move its mid, and the average moves by
  that venue's share of the weight.

In each case the venues stop agreeing, and that is the only sign there is. So the composite
measures it on every sample: the gap between the **primary** venue (the fresh one with the
most weight, the first of them on a tie) and each other fresh venue, as a fraction of the
other's mid, taking the largest. A venue listed with a tiny weight, as a backup, moves the
average by nothing and still counts in full here: it is a second reading of where the
market is.

The limit, when the pair sets none, follows the spread the pair is publishing on that tick:
**20 times the half-spread, and no less than 0.05% (5 bp)**. A pair publishing a 0.5 bp
half-spread withdraws when its venues are more than 0.1% apart; one publishing 5 bp, at 1%.
The spread is the right yardstick because it is what a disagreement costs: a quote is safe
while the market is inside it. It is 20 spreads and not one because two books on one market
are routinely a few spreads apart for a moment on every move, and a limit that withdrew on
each of those would stop a healthy pair many times an hour. The default is meant to catch a
venue that froze, fell behind or was pushed far off, and to leave ordinary noise alone.

To set a pair's own limit, tighter or looser:

```toml
[[pairs]]
# ...
sources = [
  { venue = "binance", symbol = "ETHUSDC" },
  { venue = "okx",     symbol = "ETH-USDC", weight = "0.001" },
]
max_source_divergence = "0.0005"   # a fraction of the mid: 0.05%
```

Choose it from what the pair's venues actually do:
`quote_updater_feed_divergence{pair}` is the gap at every sample, whether or not anything
was withdrawn. A limit just above its ordinary peaks is the tightest that will not withdraw
a healthy pair. There is no "off"; a pair that must quote through any disagreement sets a
limit it cannot reach, such as `"0.5"`.

What it does not do:

- It needs two fresh venues. A pair with one venue, or one whose other venues have all
  gone stale, has nothing to compare and quotes as before. A single-venue pair whose venue
  freezes behind a live socket is not caught by this.
- It cannot say which venue is wrong, so it withdraws the pair rather than dropping a
  venue. The primary and a backup disagreeing may be the backup's fault; quoting on a
  number the venues do not agree on is the risk either way.
- A frozen venue is only seen once the market has moved the limit away from it.

A withdrawn tick is counted under
`quote_updater_price_unusable_total{reason="source_divergence"}`, and
`PusherSourcesDisagree` raises a ticket when that goes on for five minutes. Nothing
latches, so there is nothing to re-arm. `--check` applies the same limit to the row it
prints, once every venue has delivered a price (it waits up to five seconds for them). The backoffice's pair form has the field; blank is the default limit. Rolling back
to a version without this key: remove `max_source_divergence` from every pair first, as
for `max_source_lag_ms`.

### What the updater charges a taker

Every pair names how it is priced in its `pricing` table: a kind, and the keys that kind
takes. The binary registers the kinds that exist; the library ships `feed`, `fixed` and
`volatile`, and docs/building-your-own.md is how a binary adds its own. The rest of this
section is about `feed` and `fixed`.

A `feed` pair with no `delta` publishes the book's own half-spread,
`(ask - bid) / (ask + bid)`, and never less than its `min_delta`. On a liquid market the
book's is around 0.02bp, which is what a venue charges a taker it can quote away from in
milliseconds. A published quote cannot be pulled that way: it stands for the whole block,
and the maker wears every move that happens inside it. Quoting a book's spread on-chain
therefore fills at close to mid and loses to adverse selection on average, which is what
the floor is for. `min_delta` is `"0.0001"` (1bp) when the stanza leaves it out; that is
not sized for any market, so state the one the pair should have. Zero is refused, and so is
a `min_delta` beside a `delta`, which is published as it is.

Set `delta` in the pair's `pricing` table and that number is published instead, with only
the mid coming from the stream. It is the same key, in the same units, as on a `fixed` pair:
a fraction of the mid, so `"0.0005"` is 5bp and means the same thing whatever the pair
trades at. It is not
reoriented on an inverted lane, because `(ask - bid) / (ask + bid)` is unchanged by
inversion and a fraction standing in for it is too.

So `feed` alone tracks the book's spread down to its floor, `feed` with a `delta` takes the
mid live and charges your own spread, and `fixed` with `mid` and `delta` fixes both. A `delta` at or above one whole
unit is refused at parse time, and a *book* that gapes that wide is refused per sample:
PropAMM subtracts the spread from the mid fill, so a whole unit leaves the taker nothing and
beyond it `_quote` reverts `SpreadTooWide`. Refusing withdraws the quote rather than
reverting every fill. `--check`'s delta column prints whichever number applies, because it
runs through the same function the service publishes with.

### Retail flow: a better price for swaps a venue vouches for

`delta` is what every taker pays. A pair that sets `retail_delta` also publishes a second,
smaller half-spread, for swaps a retail venue has vouched for:

```toml
# 2 bp for retail flow, whatever `delta` everyone else is paying.
retail_delta = "0.0002"
```

It is a fraction of the mid like `delta`, as fine as 0.000001 (a hundredth of a basis point).
It is never published above `delta`: in a block where `delta` comes in lower, as the `feed`
and `volatile` kinds can make it, retail pays that `delta`. The contract's fixed impact
applies to retail fills as to any other.

`retail_delta` is a floor, not a fixed value: when `mid` sits further than that from the market, retail pays that distance instead, up to `delta`. It does not widen with volatility: when `volatile` raises `delta`, retail stays where it was. The default limit on how far venues may disagree follows `delta`, so it loosens when `volatile` raises `delta` while retail still pays its own small spread. A venue that froze can then move the price by more than retail pays without the quote being withdrawn. On a pair with two or more venues, set `max_source_divergence` along with `retail_delta` (see "Venues that disagree").

A swap is retail when it comes through the Facilitator the PropAMM has set, directly or through the router, with an attestation behind it signed by a trusted key: one of the PropAMM's retail signers, or, if it has none, one on the Facilitator's list. The Facilitator is the contract the user calls. It checks that the attestation is for that user and that order, and the PropAMM asks it who signed. The owner adds its own signers, if it wants any, and then sets the Facilitator (zero turns retail flow off):

```bash
cast send $PROPAMM "addRetailSigner(address)" $VENUE_SIGNER --rpc-url $RPC_URL --private-key $OWNER_KEY
cast send $PROPAMM "setFacilitator(address)" $FACILITATOR --rpc-url $RPC_URL --private-key $OWNER_KEY
cast send $PROPAMM "removeRetailSigner(address)" $VENUE_SIGNER --rpc-url $RPC_URL --private-key $OWNER_KEY
```

With signers of its own, the PropAMM goes by that list alone; `retailSignerCount()` says how many it has. The Facilitator's owner keeps the other list with `addTrustedSigner` and `removeTrustedSigner`.

Removing a signer stops every attestation it has signed at once, unless it was the PropAMM's last: the PropAMM then goes by the Facilitator's whole list. To stop retail flow altogether, call `setFacilitator(address(0))`. Whether a swap really is retail is the venue's word; the contract cannot check it. Each retail fill logs `RetailFill(signer, account, nonce, label)` before its `Swapped`, so a venue's flow can be measured and the venue removed. The Facilitator is trusted to report truthfully who signed and for which account, so set only one you would trust as you trust a signer.

The venue signs one attestation per order, as EIP-712 typed data under the domain
`(name "Facilitator", version "1", chainId, verifyingContract)` of the Facilitator:

```
RetailAttestation(address account,address tokenIn,address tokenOut,uint256 maxAmountIn,uint256 expiry,uint256 nonce,bytes32 label)
```

- `account`: who the attestation is for, as the caller of the Facilitator or the recipient of
  the output. Through the router, only the recipient counts, so sign for the recipient. It is
  what keeps an attestation copied out of the mempool from getting anyone else the retail
  price, though a copy can still spend it (see
  [Known limitations](retail-flow.md#known-limitations)). It must never be a contract anyone
  can call: every swap made through that contract would pass as the account.
- `tokenIn`, `tokenOut`: the pair and direction of the order.
- `maxAmountIn`: the most the order may sell.
- `expiry`: a timestamp a few seconds ahead. Short, since the price it buys is good for one
  block at a time.
- `nonce`: any number the signer has not used. An attestation is good for one swap on each
  PropAMM: the swap that uses it spends the nonce there, whatever part of `maxAmountIn` it
  filled. `retailNonceUsed(signer, nonce)` says whether one is spent.
- `label`: anything the venue wants recorded with the fill, such as which of its products the
  order came from. The contract logs it and does nothing else with it.

The user approves the Facilitator for the token they sell and calls `Facilitator.swap`, which takes the PropAMM's address, `swap`'s arguments, the attestation and its 65-byte signature, or `Facilitator.swapV1` and `Facilitator.swapViaVenueV1`, which take the router's address and that router function's arguments instead. `Facilitator.quote`, `Facilitator.quoteFillable`, `Facilitator.quoteV1` and `Facilitator.quoteVenueV1` answer what that swap would get, and are meant to be simulated from the account that will send it.

An attestation that does not hold is not an error: the swap fills at `delta`, and its `minAmountOut` is what stands between the taker and a price it did not expect. That goes for one that has expired, is for another pair or a smaller amount, names someone else, was signed by a key the PropAMM does not trust, or has already been used. Through the router, it also goes for a swap whose output does not go to the attested account, such as one paying ETH out.

`swap`, `quote` and `quoteFillable` are the only entry points, and they keep their `IPropAMM` signatures. With a Facilitator set, each asks it whoever the caller is; with none, they answer at `delta` for one storage read. `swapPull` is never retail flow, whoever calls it.

The retail delta rides in the update the pair already sends, as one more `ext` word under the
header's `0x04` flag, after a wide `mid` and a size table when there are any. It costs one more
storage write per update, and raises the update's gas limit by 25,000. The PropAMM has to be one
that prices retail flow: `--check` and startup ask the target, and fail the pair when it does
not answer. An update without a retail delta prices retail at `delta`.

[Retail flow](retail-flow.md) explains the design: who checks what, and why.

### Size charges: a larger fill pays more

`delta` is one number for every size. A pair that sets `size_charges` also publishes a table
of what a fill pays on top of it for its size. Retail flow pays the same table, on top of its
retail delta:

```toml
# Up to 10% of the vault at no charge, from 10% to 30% at 2 bp, everything past that at 5 bp.
size_charges = "10:0, 30:2, rest:5"
```

Each row is `percent:bps`: where the row ends, as a percentage of the vault, and what the part
of a fill inside it pays, in basis points. Each part of a fill pays the row it falls in, so one
taking 20% of the vault above pays 0 bp on its first half and 2 bp on its second, 1 bp in all.
Rows must end further into the vault each time and never charge less than the one before: a
larger fill never gets a better price than a smaller one. `rest` is everything past the last
row; without it the last row's charge carries on past its end. Percentages take up to four
decimals, to 104.8575%, and charges up to two, below 10000 bp, the whole fill. A pair states
at most 18 rows.

`delta` plus the last row's charge, the most any part of a fill pays, has to stay below a whole
unit, or the contract refuses the update: a fill in that row would be paid at no rate at all. The updater
withdraws the quote first, under `delta_overflow`, as it does for a `delta` alone, and
`--check` shows the pair's price refused.

The contract counts in whole units of the token a fill pays out. A fill counts for its worth at
the mid rounded up, a row ends at its share of the vault rounded down, and the part of a fill
in each row pays that row's charge exactly, with the output rounded down once. So a split order
is paid no more than the whole would be: each leg's count rounds up and its output down, both
against the taker. A leg can lose up to a unit of output to rounding down, and the units its
count rounds up move the legs after it into dearer rows, so many small legs can come out far
short of the whole (a hundred legs of one unit's worth and a fraction each count for two
hundred units, and push a later leg past rows it would have filled), and a fill worth less than
a unit can come out at nothing. `quoteFillable` answers the largest fill, to a unit of the token
paid in, that pays out no more than the vault can send and fits the block's count.

The percentage is of what the fill is worth at the mid, over the vault's balance of the token
it pays out. That makes one table mean the same on every pair, and it makes the charge follow
the vault with no help from the updater: a vault half as full makes the same fill twice the
share.

A block's fills are counted together. The contract keeps, for each vault and each token it pays
out, what the block has filled so far and the balance the vault had when the first of those
fills arrived, and each fill continues the table from where the last one stopped. Two fills of
10% in one block pay what one fill of 20% pays, up to rounding against the taker, so splitting
an order gains nothing. The count starts
over with each block, against what the vault holds at its first fill; a second update in the
same block keeps it. The two directions of a pair pay out different tokens, so they are counted
apart, and the one table prices both, unless the pair sets a table per side (below).

Pairs that fill from the same vault share the count of a token they both pay out: half the
vault's WETH bought on WETH/USDC leaves the next WETH bought on WETH/USDT, in the same block,
past that half too, so an order split across pairs gains nothing either. Each fill is priced
by its own pair's table, from where the vault's count stands. Only fills priced under a table
add to the count. A fill on a pair without one still moves the vault's balance: before the
block's first fill under a table paying out that token, it shrinks the balance that fill takes
as the one the rows are shares of; after it, it leaves the count and that balance alone.

The table rides in the update's `ext`, after a wide `mid` if there is one: six rows to a word,
each word a storage slot the update writes. The update's gas limit grows by 25,000 for each.
An update without a table is what it always was, and the contract prices it with its fixed
impact of 1 bp for a fill of the whole vault. A table replaces that impact.

The count takes 104 bits, so a vault holding more than `2^104 - 1` units of the token a fill
pays out cannot price a table: every such swap reverts `FilledOverflow`, and `--check` fails
the pair.

The PropAMM has to be one that reads size tables: one that does not refuses the flag, and
every update would revert. `--check` and startup ask the target for `fills` (failing when it
does not answer one word, which catches an older PropAMM) and, whenever the pair sets a table
per side or uses a pricing kind that can compute one (every custom kind by default; `fixed`,
`feed` and `volatile` publish only the file's table), simulate a probe `update` carrying
`FLAG_ASYM_TABLE` at the latest block as an authorized updater (failing on revert, e.g.
`UnsupportedUpdateFlags` on a single-table PropAMM, or when the probe cannot run). A static
symmetric pair on a single-table PropAMM is not refused. A table is a setting like any other:
changing it rebuilds the lane on reload, and the backoffice's pair form has a field for each
key.

#### A table per side

The share a table reads follows the token the vault pays out, not what the vault ends up
holding. A vault long the base keeps buying it at the cheap rows as long as it has the quote
token to pay with. To charge only the side that adds to what it holds, give each side its own
table:

```toml
# Takers selling the base: free up to 5% of the vault, 50 bp past it. Takers buying it: the
# usual table.
size_charges_selling_base = "5:0, rest:50"
size_charges_buying_base  = "10:0, 30:2, rest:5"
```

Either key takes `size_charges`' place on its side, so `size_charges` with one of them sets the
other side. One of them alone is refused: the other side would have no table. The two tables
together take at most three words, six rows a word on each side, so up to 6 rows on one side
and 12 on the other, or 6 and 6; two equal tables are one table and take its words once. The
update carries the second side's table after the first, and after the retail delta if there is
one, under `FLAG_ASYM_TABLE`, and a taker selling token1 reads one storage slot more to find
where its table starts: a cold `quote` on that side costs about 2,550 gas more than on the
other.

#### A table computed every tick

The table travels in every update, so a pricing kind can compute it from what it prices with,
the vault's balances included, in place of publishing the one in the file. `fixed`, `feed` and
`volatile` publish the file's; a kind that computes one is code of yours
(`PricerOutput::with_size_charges`, see [building-your-own.md](building-your-own.md)).
`quote-updater/examples/capped.rs` is one: takers selling the base pay the file's charges up to
where the vault would hold `max_base` of it, and `over` past that.

```toml
size_charges = "10:0, 30:2, rest:5"

[pairs.pricing]
kind        = "capped"
half_spread = 0.0005
max_base    = 45000.0   # in the quote token
over        = 0.01      # 1%
```

A vault holding 40,000 of base and 100,000 of quote has room for 5,000, 5% of what it pays a
taker selling the base with. That side's table is `5:0, rest:100`, and once a fill has taken
the room it is `rest:100`.

- **It leaves a row to spare.** The cap can add a row to its side, and the two sides take whole
  words of six rows, three in all. `capped` refuses a file with no space for that row: seven
  rows for both sides, for example, where six are fine.
- **The pair states a table too.** A computed one is refused, under `delta_overflow`, on a pair
  with no `size_charges`. That key is what `--check` asks the PropAMM about, and a table sent to
  one that does not read them reverts every update.
- **It is a price, not a limit.** No table refuses a fill. A taker who pays `over` takes the
  vault past the cap.
- **It is as old as the reading behind it, and expressed as a share of the vault.** The vault
  is read every 12 seconds, and a new reading does not publish by itself: the next market move
  or block does. Inside one block the contract carries the table on from fill to fill, so a
  second fill does not get the cheap row again. Each later block quoted from the same reading
  can still offer that room (`capped` accepts readings up to 60 seconds old if reads fail), so
  the vault can pass the cap by up to that row per block. Because the contract applies the
  row's share to the vault's live quote balance at the block's first fill, a quote-token top-up
  (especially onto a low or dust balance) or another pair on the same vault taking in that
  quote token before the next reading scales the cheap room proportionally — halt the pair
  before a large top-up. Likewise, two `capped` pairs sharing a vault and base across different
  quote tokens are counted separately on chain, so each offers its full room.
- **A new table is a new update.** A table that changes is signed and sent even when the mid
  and spread did not move, and each of its words that changed costs about 2,800 gas more than one
  that did not.

What was published is in the log beside the mid and spread (`size charges takers selling token0
5:0, rest:100; selling token1 10:0, 30:2, rest:5`), under the pair's price in `--check`, and in
`feed.quotes` (`size_charges0`, `size_charges1`) when the feed is recorded. The runway
`--check` and startup print is for the gas limit of the file's table; once running, it is for
the last table signed.

### Volatile pairs: a computed spread

A fixed `delta` is right for USDC/USDT and wrong for WETH/USDC: the pool is stuck holding
whatever it bought until the next block, 12 seconds later, and WETH moves in 12 seconds. For
such a pair, use the `volatile` kind: a `[pairs.pricing]` table with `kind = "volatile"`
and `gamma`, `k` and `kappa` (all three). Every block the
updater then computes two numbers and sends them to the chain, the spread and the mid, and
the pool sells at `mid + spread/2` and buys at `mid − spread/2`:

```
spread = γ·σ²·τ  +  (2/γ)·ln(1 + γ/k)  +  κ·σ·√Δ
         term 1      term 2                term 3

mid    = market mid · (1 − skew),   skew = q·γ·σ·√τ
```

The skew scales with σ·√τ, the standard deviation of the move over the hold, not with
the variance σ²·τ that term 1 uses: at the σ this feed measures (fractions of a bp per
√second) the variance form is ~1e-8 and the tilt is numerically dead, so the tilt uses
the √ form and a sane γ (order 1) moves the mid a few bps. The adverse-selection charge
(term 3) is separate and stays in the spread.

The market mid is the pair's feed: one venue's book, or the weighted average of several
(see above). σ is the only input we measure: take the last `volatility_window_secs` of
that mid (one per second, 600 by default), compute each second's percentage change, take
the standard deviation. For USDC/USDT that is basically 0, so term 1 and term 3 are 0 and
the spread is term 2, a constant. That is the same thing as a fixed spread, so this is one
formula for both kinds of pair. It needs 60 seconds of prices before it publishes anything,
and the prices are kept per market (the set of venues, weights aside) for the life of the
process, so changing a knob (which restarts the pair) does not restart that wait.

Term 1: someone sells us WETH at 2999 while the real price is 3000. Fine so far, we are up
1. But we cannot sell it until the next block, 12 seconds later, and by then the price might
be 2980. This term charges extra to cover that. σ²·τ is how big that move typically is over
τ = `hold_secs` seconds (12, one block). γ = `gamma` is a number we pick for how much to
charge against it. Nothing measures γ; we set it and change it until the pool makes money.

Term 2: terms 1 and 3 only cover what we expect to lose. This one is what we earn. Charge
more per trade and fewer people trade with us, because routers send the order to whoever is
cheapest; charge less and more do. k = `k` is a guess for how fast people leave when we
charge more, and the formula is the amount that makes the most money in total if that guess
is right. Nothing measures k, so pick it backwards from the spread you want: with gamma 0.1,
k = 2000 makes term 2 a 0.05% spread per side, k = 700 makes it 0.14%.

Term 3: we post "buy at 2999" based on Binance at 3000. Four seconds later Binance drops to
2990. Our price still says 2999, so a bot sells us WETH at 2999 that is worth 2990. We lost 9
the instant the trade happened. σ√Δ is how much the price typically moves in the Δ =
`fill_delay_secs` seconds (6, half a block) between us posting and someone trading. κ =
`kappa` is how much of that to charge for; set it by checking, after the fact, how much the
price moved right after each of our fills.

Skew: this is not about running out of inventory. It is about not holding a lot of a token
that can crash. It looks at two things: how much of the vault's value is in WETH compared to
`target_share` (q: if we want half and it is 75% WETH, q = 0.5), and how jumpy the price is
right now (σ). When both are high, we lower both our prices: people buy WETH from us because
it is cheap, and stop selling us more because we pay little, so the WETH share shrinks. When
we hold less than the target, we raise both prices. When the price is calm we barely move
them, and on a stablecoin pair (price never moves) we do not move them at all, even if the
vault is lopsided. We never move them by more than spread/2, so we never sell WETH below the
Binance price. To know the WETH share, the updater reads both tokens' `decimals()` once when
the pair starts, then every 12 seconds asks the contract which vault the pair fills from
(`vaultFor(token0, token1)`, re-read each time because the owner can move a pair to another
vault) and reads both balances there, valuing the WETH at the Binance mid. `target_share` is a share of value, not an amount, so adding
liquidity to the vault does not change it.

#### The inventory charge: one side gets worse far off target

The skew tilts the mid to lean the pool back toward `target_share`, but it is capped at
half the spread, so against a strong one-directional flow it gets pinned at that cap and
still loses ground. `inventory_aversion` (λ) adds a second, separate control. While the
base share stays inside the band [`inventory_band_lower`, `inventory_band_upper`] it does
nothing. Past an edge it makes the one trade that would push the vault further off target
more expensive, by this fraction of its price:

```
inventory_penalty = min( λ · σ·√τ · q_excess , 5% )
```

`q_excess` is how far past the edge the vault is, in the same units as q. The trade that
would bring the vault back is priced exactly as it would be with the charge off. Holding too
much WETH, the harmful trade is someone selling us more, so only our buy price drops; holding
too little, it is someone buying WETH from us, so only our sell price rises. Say the market
is at 2600, we would quote buy 2598 / sell 2600 without the charge, and the charge is 0.1%:
we quote buy 2595.40 / sell 2600.

The contract still takes one mid and one delta, and it buys at `mid'·(1 − delta)` and sells
at `mid'/(1 − delta)`. So the updater works out the two prices it wants and solves for the
pair that gives them: `mid' = market mid · √(buy·sell)` and `1 − delta = √(buy/sell)`, both
as fractions of the market mid. To raise only the sell price by 0.10%, that moves the mid up
about 0.05% and widens delta by about 0.05%. Neither price crosses the market mid: the
untouched one is where the skew left it, and the charge only moves the other one further
away.

It is off by default (`inventory_aversion = 0`), so a pair that does not set it prices
exactly as before. It has its own coefficient because one `gamma` cannot drive both the
tilt and this charge: the tilt is right near γ ~ 0.1–1, while a charge that bites needs a
much larger λ. The band edges are base shares (defaults `½·target_share` and
`2·target_share`); with `target_share ≥ 0.5` the default upper edge is `≥ 1` and never
fires, so set it to a reachable value (e.g. 0.55). The charge is capped at 5%, below the
refuse-to-publish guard, so an extreme inventory quotes very wide rather than stranding by
refusing.

A second, stronger tier can sit outside the first. Past a wider band
[`inventory_band_hard_lower`, `inventory_band_hard_upper`] the charge grows at
`inventory_aversion_hard` (λ_hard, which must be at least λ) instead of λ:

```
inventory_penalty = min( λ · σ·√τ · q_excess + (λ_hard − λ) · σ·√τ · q_excess_hard , 5% )
```

`q_excess_hard` is the distance past the hard edge, in the same units. The charge is
continuous at both edges and the inner band's behaviour is unchanged. A blank hard edge turns
the hard tier off on that side, and a blank `inventory_aversion_hard` equals λ, which also
turns it off: both must be set for the tier to do anything. Leave all three blank for the
single-band charge above.

#### Why the contract does not change

With two deltas we would send `[δ_ask, δ_bid, mid]`, three numbers, and the contract would
need new code to pick δ_ask or δ_bid depending on trade direction. With the shift we send
`[delta, mid']` where `delta = spread/2` and `mid' = mid − skew`: the same two numbers, in the
same header fields every update carries, so the contract code that reads the header's
`delta` as the spread and its `mid` as the mid and charges `mid ± delta` works unchanged. Stable pairs send
`[delta, mid]` exactly as now (σ = 0 means skew = 0, so `mid' = mid`), volatile pairs send
`[spread/2, mid − skew]`, and the contract cannot tell the difference and does not need to.

The algebra, for the record:

```
δ_ask = spread/2 − skew          δ_bid = spread/2 + skew
sell  = mid + δ_ask = mid + spread/2 − skew = (mid − skew) + spread/2
buy   = mid − δ_bid = mid − spread/2 − skew = (mid − skew) − spread/2
```

Both prices are `(mid − skew) ± spread/2`. The one side effect is that the mid stored on
chain is the Binance mid minus the skew, a few bps at most, which is what `min_mid`/`max_mid`
and the dashboards see.

What can stop a volatile pair from quoting, beyond what stops a plain feed: under 60 seconds
of price history (`warming_up`), or a vault balance older than 60 seconds (`no_inventory`).
Both withdraw the quote the same way a stale feed does. `--check` does not wait a minute for
history, so it prints the spread at σ = 0 with a note saying so. Every term is exported as
a diagnostic of the kind, `quote_updater_diagnostic{kind="volatile",name=...}`: `sigma`,
`hold`, `edge`, `stale`, `inventory_penalty`, `q`, `skew`, `target_share`, `inventory_base`,
`inventory_quote` and `inventory_base_share`, so a spread that moved can be traced to the
term that moved it.

Three things are derived rather than configured, so they cannot be set wrong:

- **The lane** is `keccak256(token0 ++ token1)` over the address-sorted tokens, matching
  `PropAMM._pairKey`. There is no `--lane`.
- **Whether the feed is inverted** follows from whether sorting flipped the declared order.
  Above, USDC sorts below WETH, so the lane carries USDC priced in WETH and the ETHUSDC
  stream is inverted automatically. There is deliberately no `invert` key. A fixed `mid` is
  read in the same market orientation and inverted the same way, so `symbol` and `mid` never
  mean different things behind one `tokens` array.
- **The label in every log line** comes from on-chain ERC-20 `symbol()` calls, so a log line
  cannot disagree with what is being quoted.

Each pair needs **its own** updater key, named by `key_env`. That is the point of the
multi-pair design: two pairs sharing an address share a nonce, so only one of their lanes
could land per block and the other would be starved. The updater refuses to start on a config
whose keys resolve to the same address.

### Checking a config before it sends anything

`--check` validates the config, resolves each key, proves the chain agrees, prints what
every pair would publish right now, and exits without sending:

```bash
cd quote-updater && set -a && . ./.env && set +a
my-quote-updater --config config.toml --check
```

It reports, per pair: the lane, the orientation, the stream, the circuit-breaker threshold
(`breaker`, or `-` for a pair with none), the updater address derived from that pair's key,
whether the target has authorized it (`addUpdater`), and how many more updates its balance
covers at the current base fee. Then a second table gives each pair's
live mid and delta — with an `≈ 4001.98 USDC per WETH` line under an inverted lane, because
`0.000249876` is not checkable by eye. It exits non-zero if anything failed, and the same
report prints on every normal run too, before the first update is sent.

### Reloading the config

The config file is the updater's startup input; the desired state of a running one is held
in memory. At start the updater reads `config.toml` once into a shared config, and from then
on the config changes only through the [backoffice](#the-backoffice) API or a binary's
`UpdaterHandle` (`halt` and `resume`). Each change is applied to a copy, the copy is written
to `config.toml` (0600, rewritten in full, so comments in it are not kept), the updater
converges the pairs it is running onto it, and it is kept only if that is accepted. A
rejected change changes nothing, and the file is put back byte for byte; one that applies in
part is kept (see [The backoffice](#the-backoffice)). So the pairs and builders in memory and
in the file both describe what is running.

A hand edit of `config.toml` takes effect only at the next start. What happens to it before
then depends on what it changed. A write keeps the `target` and `[settings]` the file holds,
so a hand edit of those, waiting for its restart, survives any change made through the API
meanwhile. A hand edit of `[[pairs]]` or `[[builder]]` does not: the next change made through
the API overwrites it, so change those through the API. A file that no longer parses has no
`target` or `[settings]` to keep, so a change rewrites it whole from the running config and
its answer says so. Check a hand edit before restarting onto it:

```bash
$EDITOR config.toml
my-quote-updater --config config.toml --check   # validate first; sends nothing
```

SIGHUP does not reload anything. The updater ignores it, in every mode, and logs where
changes go instead:

```
SIGHUP ignored: config.toml is read once, at start; change the pairs and builders through the backoffice API, and reload with POST /api/reload
```

So `kill -HUP`, `systemctl reload` or a unit that still declares `ExecReload=` does nothing,
rather than terminating the process without withdrawing its quotes; drop `ExecReload=` from a
unit that has it.

A reload is the convergence on its own, with no change behind it: `POST /api/reload` on the
backoffice, or `UpdaterHandle::reload()` in a binary that `start`ed the updater. It converges
the running pairs onto the config as it is, which retries a lane whose feed never came up. A
lane its circuit breaker halted stays halted: that pair comes back only through its own
re-arm (below). Neither one re-reads the file. A run with neither a backoffice nor a handle
can neither reload nor re-arm: a tripped pair there needs a restart, which clears every
lane's breaker.

`target` and the `[settings]` table are read once at startup and cannot change while the
updater runs: the API only shows them (`GET /api/settings`, as read at start, not a hand
edit waiting for its restart), so changing one is an edit of the file and a restart.

A changed `[[builder]]` list *is* applied, but it restarts every lane rather than only the
ones whose stanza moved (a lane halted on its circuit breaker aside, which stays halted):
each builder connection is opened inside a pair's own quoting loop, so a lane cannot pick up
a new list without being rebuilt. The updater dials the new list first and refuses the whole
change, touching nothing, unless at least one of them connects. A lane opens its builders
after it starts, unlike its feed, so without that check a typo would take every lane down at
once.

A lane whose rebuild onto the new list fails (its feed would not come up) is normally left
quoting on its old config, as below. When the change took a builder out of the list, or
changed any field of its entry, that would leave the lane quoting to the builder that was
removed, so it is stopped instead: its quote is withdrawn at every builder it
had, the removed one included, the change is answered `partial` with the pair named as
stopped, and the next reload starts it on the new list. A change that only adds builders
leaves such a lane quoting where it was.

Every change and every reload diffs the config against what is running, per lane, and
touches only what differs:

| In the config | Running | What happens |
|---|---|---|
| unchanged | quoting | **nothing** — no withdraw, no reconnect, no gap |
| changed | quoting | restarted from the new stanza |
| changed or not | halted on its breaker | **left halted**, until its own re-arm restarts it from the stanza as it is then |
| absent | quoting | quote withdrawn at every builder, then stopped |
| new | — | started |

Two properties make it safe to run casually. A change that fails to validate applies
**nothing** — a stanza that does not validate, a duplicate signer, a failed preflight all
leave every pair exactly as it was. And a lane that is being started or restarted has its new
feed dialled *before* the old one is stopped, so a stanza that turns out to be wrong costs
that lane nothing: it keeps quoting on the config it already had, and only it is reported as
failed (unless the change took a builder out of its list, which stops it: see above).
Everything else is all-or-nothing; the feed dial is the one thing that cannot be
known without doing it.

A pair halted by its circuit breaker is the exception: no reload brings it back.
`POST /api/reload`, `UpdaterHandle::reload()`, any change made through the backoffice (each
one converges too), an edit of that pair's own stanza and a new builder list all leave it
halted, with its quote withdrawn, and `POST /api/reload` names in its answer the pairs it
left that way. Restarting it would re-arm a breaker nobody had looked at, and the new lane
would take the very price that tripped it as its reference. A tripped pair that
the config drops or halts is still removed or stopped, as any other pair would be, but its
trip outlives it: resuming the pair, or adding it back, leaves it halted on its breaker (the
backoffice shows it as `breaker_tripped`, and the answer says it was left) until its re-arm.
While the config asks for such a pair, `breaker_tripped` stays at 1 for it, so
`PusherBreakerTripped` keeps paging; it stops while the pair is halted or removed.
Only a restart of the process forgets it, as a restart clears every breaker. A lane
that trips while a reload happens to be rebuilding it is left halted too, rather than swapped
for the rebuilt one, until its own re-arm.

It comes back through its re-arm, one pair at a time: `POST /api/pairs/{key_env}/rearm` on
the backoffice, or `UpdaterHandle::rearm(tokens)` in a binary that `start`ed the updater. A
re-arm restarts the lane from its stanza as the config has it then, and the new lane trusts
the price it finds. The answer names that price beside the trip it clears, as the journal
does; the reload summary it carries reads:

```
reload: 1 restarted; [WETH/USDC] re-armed, trusting mid 0.000261, clearing the halt it took 14m ago on a 4.10% move from previous 0.000251 to 0.000261 (limit 2.00%)
```

So trusting the current price is a decision someone makes about one pair with the number in
front of them, not a side effect of an unrelated change. The `trusting mid` part appears
only for a pair with a reference market; a fixed-price pair's line names just the trip it
clears. A re-arm is checked like any change that starts a pair, preflight included, so it can
be refused, and it changes nothing in `config.toml`. The backoffice answers 409 for a pair
that is not tripped (there is nothing to re-arm) and for one halted with `halted = true`
rather than tripped, which is resume's job. `UpdaterHandle::rearm` refuses a halted pair too,
and for a pair that is not tripped answers that nothing was restarted.

Some things need a restart, because nothing changes them while the updater runs:

- **`target`** — every lane's identity is derived from it.
- **Command-line and environment settings** — `--mode`, `--rpc-url`, `--requote-ms`.
- **A newly added `UPDATER_KEY_*`** — systemd reads `EnvironmentFile` once, at exec, so a key
  written into `.env` after the process started is not in its environment, and a pair naming
  it is refused. Adding a pair whose key was already there works.
- **The `[settings]` table.** Every key in it is consumed once, at startup: the RPC client
  is built from `rpc_url`, the exporter bound to `metrics_addr`, the requote timer owned by
  each pair's loop.

### The backoffice

Set `[settings] backoffice_addr`, or `--backoffice-ip` and `--backoffice-port`, and the
updater serves the backoffice: a JSON API, under
`/api`, for the changes an operator actually makes: add or remove a pair, choose which venues
its mid is averaged over and with what weights, edit its band and every knob its pricing kind
declares, add or remove its guards and edit theirs, add or remove a builder, halt a pair (or
all of them), resume a halted pair, re-arm a pair its circuit breaker halted, and reload. A
pair is sent and read back as its `[[pairs]]` stanza, so a guard or pricing kind the binary
does not register is kept as written. `GET /api/kinds` and `GET /api/guards` list each
registered kind's fields and their types, for a front end that draws a form for them. A
field that holds a key, Ondo's API key say, holds the name of the environment variable
holding it (`{ env = "NAME" }`), never the value, so the key never crosses the API. It has
no pages of its own (`GET /` answers 404 with an `{"error": ...}`), so whatever front end an
operator uses, or `curl`, talks to it. Every change goes through the shared config described
in [Reloading the config](#reloading-the-config): written to `config.toml`, then converged
onto. [`backoffice-ui/`](../backoffice-ui/README.md) is a front end for it: a pnpm project
that builds to static files, served beside the API by a reverse proxy, from an origin listed
with `--backoffice-cors-origin` (below), or by the backoffice itself.

**Serving the front end from the backoffice.** `--backoffice-ui <dir>` (`BACKOFFICE_UI`)
serves the directory `pnpm build` writes (`backoffice-ui/dist/`) at `/`, beside the API:
page and API on one address, with the API's own HTTPS, and nothing to list for CORS. Every
file is read once, at start, and served from memory, `/` as `index.html`, each with
`Content-Security-Policy: frame-ancestors 'none'`; a new build needs a restart. Its files
need no sign-in, since the page loads before it can sign in; everything under `/api` still
does, and the page, like the API, answers only to the names the backoffice answers to. The
page then comes from the updater itself and not from a proxy in front of it, which matters
where that proxy's host is not trusted with an operator's sign-in: inside an enclave
([docs/enclave.md](enclave.md)), it is the only way to serve one.

```toml
[settings]
backoffice_addr = "100.64.1.2:8088"   # this host's tailnet address
```

or, on the command line (or as `BACKOFFICE_IP` and `BACKOFFICE_PORT`):

```bash
quote-updater --config config.toml --backoffice-ip 100.64.1.2 --backoffice-port 8088
```

Each flag overrides its half of `backoffice_addr`, as every flag overrides its `[settings]`
key: `--backoffice-port 9000` against the file above serves `100.64.1.2:9000`. Either flag
on its own turns the backoffice on; the half nothing gives is `127.0.0.1` for the address
and `8088` for the port.

**HTTPS.** Give it a certificate and its key and the backoffice is served over HTTPS only
(and the preview over `wss://`); without them it is plain HTTP:

```bash
tailscale cert pusher.your-tailnet.ts.net    # writes pusher.your-tailnet.ts.net.crt and .key
quote-updater --config config.toml --backoffice-ip 100.64.1.2 \
  --backoffice-host pusher.your-tailnet.ts.net \
  --backoffice-tls-cert pusher.your-tailnet.ts.net.crt \
  --backoffice-tls-key pusher.your-tailnet.ts.net.key
```

Over HTTPS it is reached by the name its certificate names, so that name is listed with
`--backoffice-host` (below); reached by its IP the certificate does not match, and a browser
or `curl` refuses it.

`--backoffice-tls-cert` (`BACKOFFICE_TLS_CERT`) is a PEM file holding the certificate and any
intermediates, the server's own first; `--backoffice-tls-key` (`BACKOFFICE_TLS_KEY`) is its
private key, one unencrypted PEM key in PKCS#8 (`BEGIN PRIVATE KEY`), SEC1 (`BEGIN EC PRIVATE
KEY`, what `tailscale cert` writes) or PKCS#1 (`BEGIN RSA PRIVATE KEY`). The two go together:
one without the other refuses the run, as do a file that does not read, a chain with no
certificate, an encrypted key, or a key that is not the certificate's, each at startup
(`--check` included) and naming its file. TLS 1.2 and 1.3, no client certificates. They are
flags (and variables) only, not `[settings]` keys.

A renewal needs no restart: the two files are looked at on every new connection, and when
either has changed (its modification time or its size) they are read again. A pair that does
not load, such as the moment between `tailscale cert` writing the certificate and writing its
key, is warned about once and the certificate loaded before goes on being served until the
files change again. A connection already open keeps the certificate it was made with. The
`https://` address is the one to reach it by, and the one the halt notice names (by the first
`--backoffice-host`); a client speaking plain HTTP to it gets its connection dropped, and the
journal says why.

| Route | What it does |
|---|---|
| `GET /api/pairs` | every pair, with what the updater is doing with it |
| `POST /api/pairs` | adds a pair (its `[[pairs]]` stanza, as JSON) |
| `GET /api/pairs/{key_env}` | one pair |
| `PUT /api/pairs/{key_env}` | replaces a pair's stanza |
| `DELETE /api/pairs/{key_env}` | removes a pair |
| `POST /api/pairs/{key_env}/halt` | stops a pair quoting, keeping it |
| `POST /api/pairs/{key_env}/resume` | clears a pair's halt |
| `POST /api/pairs/{key_env}/rearm` | brings back a pair its circuit breaker halted, trusting the current price |
| `POST /api/halt` | halts every pair |
| `POST /api/reload` | resumes the pairs halted through the API, then converges; a tripped pair stays halted |
| `GET /api/builders` | every builder, never with its `api_key` |
| `POST /api/builders` | adds a builder |
| `DELETE /api/builders/{name}` | removes a builder |
| `GET /api/settings` | `config_path`, `target` and `[settings]`, read-only |
| `GET /api/kinds` | the registered pricing kinds and their fields |
| `GET /api/guards` | the registered guard kinds and their fields |
| `GET /api/venues` | the venues a pair can read |
| `GET /api/lookup?token0=&token1=` | which exchanges list a token pair; saves nothing |
| `GET /api/preview?token0=&token1=` | a websocket of live venue mids; saves nothing |
| `GET /api/auth` | the Google client ID a page signs in with, or `null`; needs no sign-in |

**Pairs.** `GET /api/pairs` answers each pair as `{"pair": ..., "status": ..., "pricing":
...}`: `pair` is its `[[pairs]]` stanza as JSON, `status` is `live`, `halted`,
`breaker_tripped` or `not_running`, and `pricing` is its kind's one-line summary. The body of
a `POST /api/pairs` is the stanza as JSON, with the same keys as `config.toml`: `tokens`,
`key_env`, `symbol` or `sources`, `min_sources`, `min_mid`, `max_mid`, `max_deviation`,
`max_deviation_window`, `max_deviation_window_blocks`, `max_source_lag_ms`,
`allow_symbol_mismatch`, `pricing` (`{"kind": ..., ...}`) and `guards`. A key it does not
know is refused by name. A pair is added quoting, so a body with `halted` or `halt_reason` is
refused, and so is a `key_env` another pair already has (409). A `PUT` takes the `pair` a
`GET` answered, with the changes made; it replaces the whole stanza, so a key left out is
cleared. A pair's `key_env` and `tokens` cannot change (a pair on other ones is a `DELETE`
and a `POST`), and `halted` and `halt_reason` must stay as the `GET` showed them: only halt
and resume change those.

```bash
curl -X POST -H 'Content-Type: application/json' http://100.64.1.2:8088/api/pairs -d '{
  "tokens": ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"],
  "symbol": "ETHUSDC",
  "key_env": "UPDATER_KEY_WETH_USDC",
  "min_mid": "0.0001",
  "max_mid": "0.001",
  "max_deviation": "0.02",
  "pricing": {"kind": "feed", "delta": "0.0005"}
}'
curl -X POST -H 'Content-Type: application/json' http://100.64.1.2:8088/api/pairs/UPDATER_KEY_WETH_USDC/halt
curl -X DELETE http://100.64.1.2:8088/api/pairs/UPDATER_KEY_WETH_USDC
```

**Builders.** `POST /api/builders` takes `{"name", "endpoint", "api_key",
"disable_cross_region"}` (the last optional), and `GET /api/builders` never answers an
`api_key`. Adding or removing one restarts every pair onto the new list (except one halted
on its circuit breaker, which stays halted), and an addition is refused if none of the
builders would connect. A pair that cannot be rebuilt onto a list that lost a builder is
stopped rather than left quoting to it, and the answer is `partial`.

**Kinds and venues.** `GET /api/kinds` lists each registered pricing kind as `{"kind",
"help_html", "fields": [{"name", "placeholder", "hint", "type", "number"}]}`, which is what a
form for a pair's `pricing` table needs, and `GET /api/guards` lists each registered guard
kind the same way, for the pair's `guards`. A field's `type` says how its input is written
into the stanza: `text` as a string (the kinds the library ships read their pricing values as
strings), `number` as a JSON number, `list` as an array of strings, `choices` as an array of
some of the field's `options`, and `env` as `{"env": "NAME"}`, naming the environment
variable that holds a key. A stanza holding anything else where an `env` field is declared is
refused (422) before anything is written, and the answer does not repeat it. `number` is
`type == "number"`, kept for a client written before `type`. `GET /api/venues` lists each
venue as `{"venue", "example", "default_endpoint", "polled", "note"}`.

**Answers.** A change that was made answers 2xx (201 for a `POST` that adds a pair or a
builder) with `{"status": "applied" | "partial", "message": ...}`. `partial` means the change
is kept and live on the pairs the reload reached, but some pair kept its previous config
because its feed did not come up, or was stopped because the change took out a builder it
quoted to (the message names a stopped pair). Anything refused answers 4xx with `{"error": ...}` and
changed nothing: 404 for an unknown pair or builder, 409 for a conflict (a key already taken,
a pair already halted, a re-arm of a pair that is not tripped), 422 for a change that is
invalid (a misspelt key included) or that the reload rejected, 400 for a body that does not
parse as JSON, 415 for a `POST` or `PUT` not sent as `Content-Type: application/json`, 403 for
a foreign `Origin`. A fault on the
pusher's side answers 5xx with `{"error": ...}`: 500 when the config file could not be
written or put back, or the pusher is stopping (the message says whether the file is as it
was), and 502 when the lookup could not read the token names on chain or ask the exchanges.

A change that has started is finished whether or not its client is still there: hanging up
mid-change (a `curl` timeout, a closed tab) does not stop it, and the config the API shows
afterwards is the one that is running.

**Only the names it is served under.** Being on the tailnet is enough to reach the API, and a
browser on the tailnet sends whatever another site's page tells it to. One way
in is DNS rebinding: a site points its own domain at this host's address after its page has
loaded, and to the browser that page and the API are then one origin, so the page can send
anything and read every answer. What gives it away is the name the request is addressed to.
So every request, reads included, must carry a `Host` that is an IP address, `localhost`, or
a name listed with `--backoffice-host` (`BACKOFFICE_HOSTS`, comma-separated) or `[settings]
backoffice_hosts`; anything else is refused with 403. Reached by IP, as in the example at the
top, there is nothing to list. Reached by name (the tailnet name its certificate names, or a
reverse proxy's), list the name alone, without scheme or port:

```toml
[settings]
backoffice_addr  = "100.64.1.2:8088"
backoffice_hosts = ["pusher.your-tailnet.ts.net"]
```

These are the backoffice's own names, the address requests are sent to. A front end's
address, where its pages are served from, is an origin, for `--backoffice-cors-origin` below.
A reverse proxy in front has to pass `Host` and `Origin` through unchanged, as Caddy does.

**Only JSON, and only from origins it knows.** With or without Google sign-in (below), what
the API must not do is act on a request an operator's browser sent without the operator meaning it. So every `POST`
and `PUT` must carry `Content-Type: application/json`, even one with no body (halt, resume,
re-arm, reload), and any request but a `GET` whose `Origin` header is neither the API's own
address nor an origin listed with `--backoffice-cors-origin` is refused with 403. `curl` and
scripts send no `Origin` and are unaffected:

```bash
curl -X POST -H 'Content-Type: application/json' http://100.64.1.2:8088/api/reload
```

**CORS, for a front end on another origin.** A browser lets a page send JSON to another
origin only after asking that origin, and the API says yes only to the origins listed with
`--backoffice-cors-origin` (repeat it for more than one, or comma-separate them in
`BACKOFFICE_CORS_ORIGINS`):

```bash
quote-updater --config config.toml --backoffice-ip 100.64.1.2 \
  --backoffice-cors-origin http://100.64.1.2:3000
```

A page from a listed origin gets its preflight approved for `GET`, `POST`, `PUT` and `DELETE`
with a `Content-Type` header (and `Authorization`, for sign-in), can read every answer, a
refusal included, and can open the preview. No cookies are involved: a sign-in travels in a
header the page sets. Every other origin gets no CORS headers, and its
changes are still refused. An origin is written as the browser sends it, scheme, host and
port alone (`http://100.64.1.2:3000`, no path), and `*` is refused: it would let a page on any
site an operator's browser visits drive the API. With none listed there is no CORS at all,
and a browser front end has to be served under the API's own address, for instance by a
reverse proxy that serves the UI and proxies `/api`. A front end served over HTTPS can only
call the API over HTTPS too, whatever CORS says (a browser blocks mixed content): serve the
backoffice with a certificate (above), and list the front end's `https://` origin.

**Google sign-in (optional).** Off unless `--backoffice-google-client-id` is given
(`BACKOFFICE_GOOGLE_CLIENT_ID`). With it, every API request (everything under `/api` but
`GET /api/auth`) needs the Google ID token of an allowed account as
`Authorization: Bearer <token>`, reads included; the page `--backoffice-ui` serves needs
none. Without one the API
answers 401; with a token that does not check out, 401 saying why (expired, issued to
another application, not signed by Google); with a good sign-in by an account that is not let
in, 403. Who is let in:

- `--backoffice-allow-domain example.com` (`BACKOFFICE_ALLOW_DOMAINS`, comma-separated):
  every account of that Google Workspace. Matched on the domain Google says manages the
  account (the token's `hd` claim), never on the address, so a personal Google account
  opened under a work address is not let in. `gmail.com` is refused: a personal account
  belongs to no Workspace, so it would let no one in.
- `--backoffice-allow-email ops@example.com` (`BACKOFFICE_ALLOW_EMAILS`, comma-separated):
  one account, by its verified address.

A client ID with neither is refused at startup, since every Google account would get in, and
so is a list without a client ID.

```bash
quote-updater --config config.toml --backoffice-ip 100.64.1.2 \
  --backoffice-host pusher.your-tailnet.ts.net \
  --backoffice-tls-cert pusher.your-tailnet.ts.net.crt \
  --backoffice-tls-key pusher.your-tailnet.ts.net.key \
  --backoffice-cors-origin https://ui.your-tailnet.ts.net \
  --backoffice-google-client-id 1234-abc.apps.googleusercontent.com \
  --backoffice-allow-domain example.com
```

The client is created in the Google Cloud console, under APIs & Services, Credentials: an
OAuth client ID of type "Web application", used for this backoffice alone (any token Google
issues for that client ID is one the backoffice takes), with the front end's origin under "Authorized
JavaScript origins". Google takes only an HTTPS origin under a name there, not an IP address
(`http://localhost` is the exception, for development); a tailnet name with a `tailscale
cert` certificate is one. No redirect URI and no client secret: the backoffice checks tokens
and never exchanges a code for one. A consent screen of user type "Internal" also keeps
sign-in to your Workspace's accounts at Google's end.

With sign-in on there is no way around it, from this host either: if nobody can sign in
(Google unreachable since before the keys were first fetched, say), the only halt left is
stopping the process, whose ctrl-c withdraws every quote. The preview checks its token when
it opens, and stays open past the token's expiry until it is closed.

A token is let in when it is signed by one of Google's published keys (RS256 only), issued
by Google, for this client ID, not expired, and for a verified address. The keys are fetched
from `https://www.googleapis.com/oauth2/v3/certs` at start and again as Google's
`Cache-Control` says, so the host needs outbound HTTPS to Google; a failed fetch keeps the
keys already held and is tried again. A request never waits for that fetch while the key
its token was signed with is known, so a halt does not depend on reaching Google.
Until the first fetch succeeds every request answers 503.

For a page: `GET /api/auth` answers `{"google_client_id": "..."}`, or `null` when sign-in is
off, without a token, so a front end knows what to sign in with. An ID token is good until
it expires (about an hour); after that the API answers 401 and the page signs in again. A browser cannot give a websocket a
header, so the preview takes its token as a subprotocol: open it with `["backoffice",
"bearer.<token>"]`, and the API answers `backoffice`. There is no second kind of credential
for scripts: with sign-in on, `curl` needs a token as a page does. Tokens are never logged;
every change is logged with the signed-in address beside the peer.

**The lookup and the preview.** `GET /api/lookup` is the venue lookup described under the
price sources above; one that cannot be made answers 502 and `{"error": ...}`. The live prices run over one websocket per open preview. The client
sends `{"type": "set", "venue", "symbol", "weight"}` to connect a venue, or give it a new
symbol or weight, and `{"type": "remove", "venue"}` to disconnect it; the server sends each
venue's mid and the composite twice a second. A new weight reconnects nothing, so a change
never touches the other venues. The preview connects to the venues from this host, the same
address the live feeds use, and a venue can block an address that opens too many
connections, so it is kept small: at most 4 previews open at once, and each venue connected
at most once every 2 seconds per preview however fast the client changes it. The socket also
refuses an `Origin` that is neither its own address nor a listed one, so another site cannot
open it from an operator's browser.

**A halt is immediate.** A halt (`POST /api/pairs/{key_env}/halt`, `POST /api/halt`, or a
binary's `UpdaterHandle::halt`) is the kill switch, and is not a reload. It sets the pair's
halt flag, which the pair's lane reads on every tick and is woken by: the lane withdraws its
quote at every builder at once and sends nothing more. Nothing stands in the way. There is
no re-check of the config on the chain, so another pair failing its checks cannot refuse
it, and no RPC call, so a hung RPC cannot hold it up. Neither can a change already in
flight, which the halt does not wait for. The halt is then recorded once that
change is done, `halted = true` in the shared config and `config.toml`, and the lane is shut
down in the background. It is recorded even if the client hangs up before the answer. A halt
made while a resume of the same pair is in flight wins: the pair stays silent and is halted
again once the resume is done (and answers `already halted` only if that resume was refused).
A resume is a change like any other, checked and converged, since it starts the pair quoting
again.

**Halting keeps the pair.** The updater treats a halted pair as absent: its quote is
withdrawn at every builder, as a removal would, but the stanza and every setting stay in the
file. It stays halted across changes and
restarts until someone resumes it (inside an enclave, only the restarts the host does not
choose the config for: see [enclave.md](enclave.md), "What the host can still do"), with its own `POST /api/pairs/{key_env}/resume` or with
`POST /api/reload`, which clears the `halted` flag of every pair halted through the API. It
re-arms nothing: a pair stopped on its circuit breaker is left halted, and the answer names
it, for its own `POST /api/pairs/{key_env}/rearm`. A halt with a `halt_reason` beside it
is left alone by that reload: a binary's `UpdaterHandle::halt` always writes one (it is that
binary's kill switch), and the API's own halt writes none. The reload's answer names each
pair it left halted and its reason; only that pair's own resume (or the handle's `resume`)
clears it. A halted pair's vault balances are still exported.

**Every change is write, converge, and revert if refused** (a halt aside, above). The file is
rewritten
atomically, the service converges onto it, and if that is rejected the previous file is put
back before the API answers. So after every change the pairs and builders on disk describe
what is running, and a bad change costs a rejected reload and nothing else. Without the
revert a rejected change would sit in the file until the next start applied it. A change
that applies only in part (some pair's feed would not come up, so that pair keeps its
previous config, is not started, or, when the change took a builder out of its list, is
stopped) is not reverted: it already stopped, started and restarted every other lane it reached, a halt
among them, and putting the config back would have the next reload undo that. The API
answers it with `"status": "partial"`, saying the change was kept, and the next reload
retries the pair that failed.

**Builder mode only.** The reload it drives belongs to the per-lane service that builder
mode runs; node mode pushes `update` on a timer and has no convergence to trigger. A
backoffice (`backoffice_addr`, `--backoffice-ip` or `--backoffice-port`) under `--mode node`
is refused at startup rather than bound and left inert, so trying it locally means the mock-builder recipe below, not the anvil `make`
targets.

**Access control is the tailnet**, and Google sign-in when it is on (above). Binding an
unspecified address
(`0.0.0.0` or `::`, from the file or `--backoffice-ip`) is refused at startup rather than
warned about: unlike `/metrics`, which only
leaks, this API writes, and anything that can reach it can repoint a pair's price source
at a market of its choosing. Every change is logged with the peer that made it, and with
sign-in on, the address that signed in.

A server with a backoffice may start with no pairs and no builders at all: `pairs = []`
plus a `backoffice_addr` is a complete config, and everything else is added through the
API. That is what lets a deploy seed a new server from two values (a target and an RPC
endpoint) instead of carrying its whole configuration as a secret.
That is refused without one, because a updater quoting nothing is normally a config that
failed to say what it meant, but on a server that is about to be configured through the
API it is just the first state, and refusing it would leave nowhere to do the
configuring.

One thing it deliberately cannot do: a **new** `UPDATER_KEY_*` has to be in the process
environment already, since systemd reads `EnvironmentFile` once at exec, so adding a pair
with a brand new key is a redeploy and a restart. Builder changes do apply immediately,
at the cost of restarting every lane onto the new list.

A change or reload that does not fully take is worth noticing, because nothing else in the
process's health says so — the pairs stay healthy and every other series reads exactly as
before. Both ways it can happen are counted by `quote_updater_config_reloads_total` and
alerted on:

- `result="rejected"` — the change did not validate, so nothing was touched and the file
  was put back. Every lane is on the previous config, together. `PusherConfigReloadFailed`.
- `result="partial"` — the change was applied, but a lane's feed would not come up, so that
  lane is still on its old stanza (or was never started, or was stopped because the change
  took out a builder it quoted to) while the rest moved. A mixture,
  which is the harder of the two to reason about. `PusherConfigReloadPartial`.

`quote_updater_config_generation` advances only when a reload put **every** configured pair
on the new file, so reading it answers "is the file I am looking at live?" without having to
also check that nothing failed.

Removing a pair takes its metrics with it: every per-pair gauge goes to `NaN` on the way out,
so a lane deleted while halted does not leave `PusherBreakerTripped` firing for a pair that no
longer exists. Its counters stop where they are, which `rate()` already reads as zero.

Ctrl-c reaches every lane directly, including while a reload is in flight, so a shutdown
during one still withdraws at every builder rather than being cut off at `TimeoutStopSec`.

### Configuring it with a `.env`

`quote-updater/.env` holds the updater keys and nothing else; see
`quote-updater/.env.example`. Everything that used to live there (the RPC endpoint, the
requote cadence, the metrics address) is now the config file's `[settings]` table, so a
sourced `.env` plus a config supplies the whole configuration and the run command carries
no flags at all. Keeping the keys in the environment rather than the argument list also
keeps them away from `ps`, which would show them to any local user.

**Every** option still reads from an environment variable too (`--help` prints each one's
name next to it), and one that is actually set beats the file. That is the precedence:
flag, then environment variable, then `[settings]`, then the built-in default.

The binary does not read the file itself (there is no dotenv dependency), so source it
first. `set -a` matters twice over: it exports the options clap reads, and each pair's key
is looked up **by name at runtime**, so it has to be exported rather than merely assigned.

```bash
cd quote-updater && set -a && . ./.env && set +a
my-quote-updater --check      # inspect, send nothing
my-quote-updater
```

A flag on the command line always wins over its variable, so a sourced `.env` is still
overridable per run: `my-quote-updater --requote-ms 25`.

Two conventions make a file that documents every knob safe to keep around:

- A blank value (`MINE=`) reads as *not set*, and the option falls back to its default.
- The on/off flags (`ONCE`, `NO_PIN`, `MINE`, `DISABLE_CROSS_REGION`, `QUOTE_ID`) take
  `false`, `f`, `no`, `n`, `off`, `0` and blank as off, anything else as on — so a variable
  left at `false` is genuinely off rather than merely present. This matters because the updater
  checks the *values* of mutually exclusive options rather than leaning on clap's
  `conflicts_with`, which counts anything that came from the environment as set.

What goes in it:

- `CONFIG` — the pair config (`--config`). Required.
- `UPDATER_KEY_*` — one private key per pair, under whatever name that pair's `key_env`
  gives. Each key's address must be authorized by the target via `addUpdater`, and must hold
  ETH for base fee; `--check` reports both and prints the exact `addUpdater` calls that are
  missing. The target's code is read once at startup: a target with no code, or one that does not answer `isUpdater(address)` (a PropAMM still on the registry-era implementation), fails the check and stops the run before it quotes. Keys pay no priority fee in builder mode, but still need base-fee ETH for the
  updates that land.
Everything below is a `[settings]` key first and an environment variable second: the
variable exists so a flag-driven run stays possible, and setting one overrides the file.

- `MODE` — where updates go: `builder` (the default) signs each pair's per-block update
  and streams it to every `[[builder]]` in the config file; `node` submits `update`
  transactions to `RPC_URL` instead — an anvil for local testing, a fork, or a real
  network. Builder mode rules out `MINE` and `NO_PIN`, which are anvil-only.
- `RPC_URL` — reads only, but on the hot loop (latest block, pending nonce): each requote
  has a ~50ms budget, so endpoint latency shows up directly.
- `RPC_WS_URL` — a WebSocket endpoint of the same node, for the `newHeads` subscription
  described under builder mode above; builder mode only. Unset, the head is polled over
  `RPC_URL`; set, each new block is pushed and the poll drops to a slow liveness check.
- `BUILDERS` — a separate TOML file to read the `[[builder]]` entries from instead of the
  config file. An override, not an addition: given it, the config file's own list is
  ignored entirely.
- `REQUOTE_MS` — the requote cadence; keep it well under the builder's ~400ms eviction
  (Titan's protocol, and its own guidance is a ~50ms cadence).
- `QUOTE_ID` — publish each update with its signing instant in UNIX nanoseconds in the
  update's `meta`, so an update found on chain says by itself when its price was computed.
  Public: anyone reading the calldata sees it. Shown as `quote_id 0x…` in the block summary.
  PropAMM neither reads nor stores `meta`, so it costs only its calldata, about 200 gas per
  landed update. Off by default. On, `meta` is `version (1 byte) || flags (1 byte) || payload`, with flag `0x01` for an 8-byte big-endian quote id (`0x0101000000000000abcd` is id `0xabcd`); off, it is empty.

`BINANCE_WS` already defaults to the mainnet value. Updates go to the config's `target`, the
PropAMM itself: a `REGISTRY` left in the environment from an earlier release is refused at
startup. `PRICE_DECIMALS` is 18
and takes no other value: PropAMM reads the mid and the spread at 1e18, so at any other scale
every price is off by a power of ten, and the updater refuses to start.
`INTERVAL` paces node mode only and has no effect in builder mode, and `MINE`/`NO_PIN` are
anvil-only (node mode).

What each pair *publishes* is not here — it is in the config, including `min_mid`/`max_mid`,
the band a published mid, and on a pair with a market the market's mid too, must fall inside.
That band is the only thing standing between a corrupt book and an arbitrary price on chain
that the next fill is priced against: a mid outside it is refused, so the RPC service skips
the push and builder mode withdraws the live quote at every builder. Startup warns for any
feed-priced pair that sets neither. A `fixed` pair needs a market at all, unless its stanza
says `unguarded = true`, and is warned about then. It is per
pair rather than per process because the magnitudes are not comparable — one band covering
both ETHUSDC (~4000) and USDCUSDT (~1) would have to be so wide it bounds nothing.

`max_deviation` lives there too, and per pair for exactly the same reason: a 2% move is a
depeg on USDCUSDT and an ordinary hour on ETHUSDC, so a single process-wide threshold would
have to be loose enough for the loosest pair — which is the pair the guard exists for. See
"Circuit breaker" below.

One caveat, now flipped from what it used to be: because the `make` targets below run the
updater from `quote-updater/`, a `.env` sourced into the same shell is inherited by them
too, and the explicit flags they pass still win. That used to matter: a sourced mainnet
`.env` could leak `TITAN_WS` into a target that never passed it, silently switching a local
test onto a real builder. It can't happen anymore — the targets below now pass
`--mode node` explicitly, so builder-only variables they don't reference are simply unused.
The equivalent slip today is forgetting `--mode node` on a hand-run command while a mainnet
`.env` is sourced: that fails at startup (no `[[builder]]` entries) instead of silently
doing the wrong thing.

`.env` is gitignored, and should stay that way: it holds live private keys.

To keep the keys, the config and the backoffice out of reach of whoever gets root on the
host, run the updater inside an enclave with `--enclave` (AWS Nitro is the platform
shipped): the secrets arrive encrypted and only the enclave can have them decrypted, the
host stores the config sealed, and the backoffice, with a `[backoffice]` in the enclave
file, serves its own HTTPS and its page from inside, behind a Google sign-in (without one, a
`backoffice_addr` is refused there). See [`enclave.md`](enclave.md).

A `.env` (or shell) still exporting `TITAN_WS` or `TITAN_API_KEY` — the variables that used
to configure the single-builder mode — is refused rather than silently ignored: startup
names whichever one is set and points at the config file's `[[builder]]` entries as where
it now belongs, so nothing runs on an authentication that is not actually being used.

What builder mode does on the wire:

- Per target block (head + 1) each pair signs one update stamped `parent.timestamp + 12`
  and requotes it every `--requote-ms` (default 50ms, Titan's suggested cadence — builders
  evict quotes idle for longer than ~400ms) under one stable 16-byte `replacement_uuid`
  per builder connection with a strictly increasing sequence number, re-signing whenever
  the feed price moves.
- Each pair signs with its own key, so their nonces are independent and no pair's update can
  be blocked behind another's. A per-block read-back through `latestQuote` reports whether the
  update actually landed, and a lane that has landed nothing for 50 consecutive blocks says
  so loudly — a builder ack is not inclusion.
- A stale or unusable price cancels the live quote (an empty-tx update) at every builder
  instead of leaving it standing, and ctrl-c cancels at every builder before exiting — a
  dead feed halts quoting there too, not just on-chain.
- Success is each builder's own ack (matching uuid and sequence, empty error), not a
  receipt: without a taker the update never lands, by design.

### Circuit breaker

Set a pair's `max_deviation` in the config to guard it against a bad print or a flash move
on its feed: if the mid deviates from the mid *observed before it* by more than this
fraction, the updater stops trusting the feed rather than publishing whatever it says next.

Three settings guard the price, and each bounds something different:

| Setting | Bounds | Asks |
|---|---|---|
| `max_deviation` | a single step | did the price *jump*? |
| `max_deviation_window` | the speed | is the price *travelling* too fast? |
| `min_mid` / `max_mid` | the destination | is the price *absurd*? |

`max_deviation_window` trips when the mid is further than the given fraction from where it
was `max_deviation_window_blocks` ago. The anchor slides, so `0.20` over `1000` blocks means
"20% within any 1000-block span", not "20% from wherever we started" — a move slow enough
that no single span sees 20% never trips it. That is what a speed limit is; `min_mid`/
`max_mid` is the setting that bounds where the price may end up.

Two things it deliberately does not catch. A crash that fully recovers inside the window
leaves the net move small, so it does not trip — the tick-to-tick check is what catches that,
whenever the crash arrives as a jump rather than a walk. And for one window's length after a
start or a config reload, the buffer is still filling, so the guard measures over less than
its full span — and for the first second it measures nothing at all, because the only bucket
it holds is the price being judged. `min_mid`/`max_mid` is what covers a cold start.

A reload re-anchors the window for a pair whose stanza changed or that was resumed, and a
re-arm for the pair it re-arms. That is intended: resuming a halted pair, or re-arming a
tripped one, means an operator has looked at the feed and accepted the price it comes back
at. A builder change re-anchors every quoting pair's window at once, though, since a changed
builder list restarts every lane regardless of its own stanza (all but a lane halted on its
breaker, which stays halted).

The comparison is **tick to tick** — each print against the one before it — because what
this catches is a *discontinuity*, which is what a bad print or a flash move looks like. It
is judged in the pair's composite task, on every averaged sample and before the quote loop
sees it, so the reference is always the previous sample: not the last mid delivered to a builder
(that reference would freeze whenever nothing was reaching the wire, and ordinary drift on a
healthy feed would then read as a jump), and not the last mid the quote loop happened to
look at (that loop stops ticking during an RPC outage or a restart backoff, with the same
effect). An outage on the delivery side cannot manufacture a halt on the price side.

The trade is explicit: a move that arrives in sub-threshold steps never trips, however far it
eventually travels. That is a real market move, and `min_mid`/`max_mid` is what bounds where
it may end up. On trip, an empty-tx cancel goes out to every builder holding that pair's quote and
the lane stops quoting.

The band judges two numbers on a pair with a market: the mid the pair publishes, and the
market's own mid, so a pair whose market leaves the band stops even when its own mid does
not. That makes the band the depeg guard for a `feed` pair between two dollars: a depeg is
usually a slide in small steps, which neither breaker check sees. Give such a pair a tight
band with both bounds, for example `[0.995, 1.005]` for USDC/USDT.

A `fixed` pair does not wait for the band. Its price does not follow the market, so it is
only safe while the market sits inside its own bid and ask, `mid · (1 − delta)` to
`mid · (1 + delta)`: outside them a taker trades the vault at a stale price, and a depeg
drains the sound side at par long before the market reaches a band's edge. So a `fixed`
pair needs a market (`symbol` or `sources`), and it stops quoting on every tick its market
is outside its quote, counted as `market_outside_quote`. A smoke test with no market says
`unguarded = true` in its stanza.

One consequence worth knowing before it happens: the reference is the last print the feed
*delivered*, however long ago. While the feed itself is away — a Binance reconnect, a
stream that went silent — the pair is withdrawn in the ordinary way, and the first print
after the gap is judged against the last one before it. So a **feed gap** that spans a real
move larger than the threshold does halt the lane, even though no single print jumped. That
is deliberate: a feed returning at a strange price is exactly the glitch this guards
against, and taking it on faith would re-open the hole the breaker closes at startup.
Expect it after a long feed gap on a volatile pair, and re-arm the pair once the price is
confirmed.

Because every print is judged, the band and the breaker see the same prices: a print far
outside `min_mid`/`max_mid` is withdrawn by the band *and* trips the breaker, rather than
slipping past a guard that only ever saw in-band prices and quietly resuming on the next
good one.

**It does not come back on its own.** A tripped pair stays down until an operator has
looked at the feed and re-armed it (`POST /api/pairs/{key_env}/rearm` on the backoffice, or
`UpdaterHandle::rearm(tokens)` in a binary that `start`ed the updater; see
[Reloading the config](#reloading-the-config)). A reload does not bring it back, and neither
does any change to the config, that pair's own stanza included. The re-arm names the price
the lane will now trust beside the trip it clears. That is deliberate: a breaker that re-arms
itself decides, with no more information than it had when it tripped, that whatever caused a
violent move has passed — and the cost of being wrong is quoting a bad price to every
builder. Latching moves that judgement to a human, which is the only place it can actually be
made. Set the threshold to the move you would want to be woken up for, because that is
exactly what it means.

What the re-arm changed is only *how* the human acts, not whether they have to. Recovery
used to mean restarting the process, which brought the lane back by throwing away every other
lane's breaker reference and stopping their quoting for the restart. A re-arm restarts the
one lane instead. A run with neither a backoffice nor a handle cannot re-arm, so there a
tripped pair still needs that restart, which clears every lane's breaker.

The breaker is per pair in both settings and state: each lane carries its own threshold, and
a trip halts only that lane while every other pair keeps quoting at cadence.  A pair that
sets no `max_deviation` has no breaker at all.

What the operator sees (every line is prefixed with the pair it belongs to; a real run
prints one ack column per configured builder):

```
[USDC/USDT] circuit breaker tripped: mid moved 4.12% > 2.00% (previous 0.9998, new 1.041)
[USDC/USDT] quoting block 19999999: withdrawn (price deviation 4.12% exceeds the 2.00% limit)
[USDC/USDT]   mock-a withdrawn
[USDC/USDT] halted; this pair will not quote again until it is re-armed, once the feed is trusted (the halt notice says how)
```

The trip line and the halt line go to **stderr**, like every other alarm here; the block
summary between them is an ordinary stdout line. The halt waits briefly for each builder to
report its cancel before printing that summary, so the withdraw is on the record rather than
a stale ack from earlier in the block. No landing check runs: the loop left the block early,
so it was never mined and there is nothing to verify.

The threshold is measured on the mid the lane publishes, so on an **inverted** lane it is
slightly asymmetric in market terms — with `0.02`, a market move of −2.00% trips while
+2.00% needs +2.04%. Second-order, but see `config.example.toml` for why.

Other pairs are unaffected and keep quoting, and the halt is repeated on stderr once a
minute for as long as the process is up — one line at the trip and then silence is how a
halted lane goes unnoticed for a day:

```
1/3 pair(s) halted on their circuit breaker, 2 still quoting. Check that feed and re-arm the pair once you trust it (POST http://100.64.1.2:8088/api/pairs/<key_env>/rearm)
```

The part in brackets is how this run re-arms a pair: the backoffice's
`POST .../api/pairs/<key_env>/rearm`, with the pair's `key_env` in place of `<key_env>`, or
`UpdaterHandle::rearm` for a binary that `start`ed the updater without one. A run with
neither says it has no backoffice to re-arm through, and that setting
`[settings] backoffice_addr` takes a restart.

If nothing is left quoting, the line says so instead, and the updater **stays running**:

```
nothing is quoting: 1/3 pair(s) halted on their circuit breaker, 2 waiting to restart. NOT
exiting, because a restart would clear the breakers; check those feeds and re-arm each pair
once you trust it (POST http://100.64.1.2:8088/api/pairs/<key_env>/rearm)
```

Staying up is the point, and doubly so now: exiting would be read by systemd, k8s or a shell
loop as "restart me", which clears the breaker and puts the updater straight back to quoting
the price that tripped it — automatic recovery through the back door — and a process that
exited would not be there to re-arm the pair, which is how the lane is meant to come back. That holds even when most of the
pairs that are down are merely failing rather than halted: they lose nothing by it, because
`supervise` retries them forever on their own and does not need the process to die to bring
them back.

The same now goes for an outage with no halt in it, which used to exit non-zero so a
supervisor would restart the process. It does not any more. The cause is usually the
config, a restart reads that same config and fails the same way, and on a server run from
the backoffice the exit takes down the API that could have fixed it. `PusherNothingQuoting`
already pages on exactly this condition, so the alerting keeps doing the useful half and the
process stays up and says so.

`--once` is the exception: it is a batch invocation with a script waiting on it, so a trip
fails the run with a non-zero status instead of parking.

A handful of settings are refused rather than quietly ignored, because for a safety feature
the worst failure mode is an operator who believes a pair is guarded when it is not:

- `max_deviation` on a pair with a fixed `mid` — a static price cannot deviate. Give the
  pair a `symbol`, or drop the setting.
- any armed pair under `--mode node` — node mode sends `update` straight to the RPC and
  has no live quote to withdraw, so an update that landed cannot be recalled. The startup
  error names the pairs that arm one.
- a threshold of `1` or more — it is a fraction, not a percentage, so `"2"` means 200% and
  leaves the pair effectively unguarded. The error reports how the value was read
  (`this is 200.00%`) rather than only that it was rejected.
- a threshold that rounds to zero at the 18 decimals a published price is scaled by —
  every price would read as a deviation, so the pair would halt on its second sample.
- a threshold with more decimal digits than those 18 — it would be silently truncated to a
  tighter guard than the one configured. The error says how it would have been read.

`--check` prints a `breaker` column showing each pair's threshold, or `-` for a pair with
none, so a `max_deviation` that was mistyped or left off one row of a multi-pair config is
visible before anything is published rather than after.

### Metrics

Set `--metrics-addr` (or `METRICS_ADDR` in `.env`) to an address like `127.0.0.1:9464` and
the updater serves the Prometheus registry as plaintext at `/metrics` on that address.
Unset, which is the default, no listener is created at all. The metrics are recorded into
an in-process registry regardless of whether anything is bound to scrape it, so turning the
exporter on later costs nothing but the flag.

`--check` and `--once` never bind, whatever the address says, even though both still source
`.env` the same as a normal run. That is deliberate: `.env` is sourced for `--check` too, so
an unconditional bind would make `--check` fail with "address in use" whenever the service
was already running — breaking the one command an operator reaches for to diagnose it.
`--once` is a batch invocation nothing lives long enough to scrape, so binding there would
only cost the run a port conflict for nothing.

A sample of what a scrape returns, for one pair (illustrative values, not a live capture,
but every metric name, help string and label matches the registry as built in
`quote-updater/src/metrics.rs`):

```
# HELP quote_updater_feed_mid Latest mid observed on the feed, lane orientation.
# TYPE quote_updater_feed_mid gauge
quote_updater_feed_mid{pair="WETH/USDC"} 3542.11
# HELP quote_updater_published_mid Mid most recently signed and published.
# TYPE quote_updater_published_mid gauge
quote_updater_published_mid{pair="WETH/USDC"} 3541.98
# HELP quote_updater_breaker_deviation_ratio Last tick-to-tick move as a fraction of the configured limit.
# TYPE quote_updater_breaker_deviation_ratio gauge
quote_updater_breaker_deviation_ratio{pair="WETH/USDC"} 0.0421
# HELP quote_updater_breaker_tripped 1 once the circuit breaker has latched.
# TYPE quote_updater_breaker_tripped gauge
quote_updater_breaker_tripped{pair="WETH/USDC"} 0
# HELP quote_updater_consecutive_landing_misses Consecutive quoted blocks whose update could not be read back (RPC failure). A block with no swap, and so no update, does not count.
# TYPE quote_updater_consecutive_landing_misses gauge
quote_updater_consecutive_landing_misses{pair="WETH/USDC"} 2
# HELP quote_updater_head_number Latest block the head watcher has published.
# TYPE quote_updater_head_number gauge
quote_updater_head_number 21504312
```

Note the last one carries no `pair` label. One watcher polls the chain head for every pair,
so there is no pair a sample of it could belong to; the same is true of its poll duration
and error count. In `--mode node` those three are absent rather than zero — nothing there
starts a watcher.

These series are worth watching ahead of everything else the registry exposes:

- `quote_updater_breaker_tripped` — the circuit breaker latches (see "Circuit breaker"
  above): once this reads 1 for a pair it stays there until a human has looked at the feed
  and re-armed the pair (`quote_updater_breaker_rearms_total` counts those). It is the one
  series that says a lane needs a person, not just time.
- `quote_updater_consecutive_landing_misses` — after every block the updater reads the lane
  back from the PropAMM (`latestQuote`) to see whether its update got in. Most blocks it did not, and that
  is normal: a builder includes the update only when a swap hits the lane in that block.
  What this counts is blocks where the read-back itself failed, so the updater cannot tell;
  the `PusherLandingUnverified` alert in `deploy/alerts/` pages on it.
- `quote_updater_landings_total{result="foreign"}` — the same read-back found a quote
  for the block that this updater did not sign, in a block where the pair's own key landed
  nothing, or in a shape this updater never signs. PropAMM authorizes an updater key for every one of its pairs, not for one,
  so another pair's key can write this pair's quote, and a stored quote carries nothing but
  its block number to say whose it is. The read-back therefore compares
  the price itself against every version the updater signed for the block, and for a price
  that is none of them asks whether the pair's key landed a transaction in that block: if it
  did, the update is counted as the pair's own (signed before a restart or a reload, or by a
  second updater running with the same key) and as `landed`. That is a reading, not a proof:
  a reverted transaction of the key's, or another of its transactions, moves the nonce too;
  another key writing a price this updater signed reads as this pair's; and this pair's
  update landing before another key's in the same block reads as a landing. A successful
  receipt for a transaction the updater signed for the block settles it. The lane is read
  back on blocks the pair was not quoting for as well. Any count above zero means another key
  priced this lane: `PusherForeignLaneWrite` pages on the first one, and the log names the
  block.
- the gap between `quote_updater_feed_mid` and `quote_updater_published_mid` — that gap *is*
  withdrawn time. A stale price, an out-of-band print or a tripped breaker withdraws the
  published quote while the feed keeps moving underneath it, and watching the two series
  pull apart answers "why is this lane not trading" faster than any log line does.
- `quote_updater_breaker_deviation_ratio` — the last tick-to-tick move as a fraction of the
  pair's configured `max_deviation`, where `1.0` is that limit itself (the breaker trips
  just past it, not on it — `beyond_threshold` is a strict `>`). It is the only *leading*
  indicator anywhere in this layer; everything else above reports on something that has
  already happened.
- `quote_updater_head_number` — the one series that is not per pair, and the only one whose
  failure is everyone's. No pair can quote for a new block until the head watcher publishes
  it, so a value that stops moving stops every lane at once; the four series above would all
  report it, one per lane, without any of them saying why. Read it as a rate — five blocks a
  minute on mainnet — since the number itself climbs too slowly to look like anything but a
  flat line.
- `quote_updater_venue_source_lag_ms{pair, venue}` — how late the venue's latest price
  arrived behind the exchange's own timestamp, over the venue's usual lag (see "Late
  venues" above); NaN for a venue whose frames carry no timestamp.
- `quote_updater_venue_late{pair, venue}` — 1 while the venue is left out of the pair's
  average for arriving later than `max_source_lag_ms` (`PusherVenueLate` raises a ticket
  after five minutes).
- `quote_updater_feed_divergence{pair}` — how far the pair's venues disagree at the last
  composite sample: the largest gap between the primary venue and any other fresh one, as
  a fraction (0.001 = 0.1%); 0 with one fresh venue. Past the pair's limit its quote is
  withdrawn under `reason="source_divergence"` (see "Venues that disagree" above).
- `quote_updater_venue_future_stamps_total{pair, venue}` — frames whose exchange timestamp
  was more than 2 seconds ahead of their arrival, left out of the venue's usual lag; a
  steady count means this host's clock is behind.

**Alerts on the vault losing money.** Most of the shipped rules in `deploy/alerts/` say
whether a pair is quoting. These say whether a pair that is quoting is losing:

- `PusherVaultLosingValue` (ticket) and `PusherVaultDraining` (page) compare what a vault
  holds now with what it held an hour ago, both priced at today's prices, as a share of the
  vault's value. A market move does not show (no balance changed); a vault paying out more
  than it takes in does. They fire at 0.5% and 2% in an hour. Two things read the same as a
  loss: a withdrawal by the operator, and an ordinary market-making loss, so tune the
  thresholds to what a pair does on a normal day. A deposit hides a loss of its size for
  the hour.
- `PusherVaultUnpriced` (ticket) names a vault holding a token with no USD price, for
  which the two rules above and the next one are silent: they need every token valued.
- `PusherVaultOneSided` (ticket): over 90% of a vault's value in one token, read from the
  balances, so it works for a pair priced by any kind. The `PusherPoolImbalanced` rules
  read the `volatile` kind's own diagnostics and say nothing for the others.
- `PusherQuoteThroughMarket` (ticket): the market's mid is outside what a quoting pair last
  published by more than its half-spread, so one of its two prices is on the wrong side of
  the market. Builder mode only.

All of them read `quote_updater_vault_balance`, `quote_updater_token_price_usd`,
`quote_updater_vault_value_usd` and the feed and published gauges; the USD prices come from
CoinGecko, so they are as good as its price for the token.

`--mode node` records a smaller registry than builder mode — no builders, no head watcher, no
landing tracker — but it now records the two series that matter for safety rather than for
performance: `price_unusable_total`, which is what `PusherMidOutOfBand` fires on, and the
signer's balance and runway, on the same cadence builder mode prices them (every
`RUNWAY_CHECK_BLOCKS` pushes, off the parent block each push already fetches). Both were
silent there before, which meant the mode that spends gas on every push was the one whose
key could drain unwatched. What node mode records and builder mode does not is
`node_pushes_total`, classifying each receipt — a page-severity rule reads it, since
`PusherLandingUnverified` cannot see a mode with no quote loop.

Note what `up` does and does not tell you. The updater stays running when every pair has
halted on its circuit breaker, and the systemd unit is `Restart=on-failure`, so a fully
halted updater is a live process that nothing will restart and no liveness probe will
flag. `quote_updater_pairs_halted` and `quote_updater_breaker_tripped` are what say so.

`quote_updater_config_reloads_total{result="rejected"}` is the same shape of problem one
level up: a change or reload that failed to validate changed nothing (and the file was put
back), so every pair is quoting happily on the previous config while whoever made the change
may believe it took. No other series moves, because nothing is unhealthy — the gap is only
between what was asked for and what is running.
`quote_updater_config_generation` counts the reloads that did apply.

The alert rules for all of this live in `deploy/alerts/` (their thresholds are pinned to the same
Rust constants the updater itself enforces at startup, and `make`'s promtool test checks they
fire), and `deploy/` has the Prometheus scrape config, the Alertmanager routing and a Grafana
dashboard, provisioned by its compose file.

To look at any of it with invented numbers and no chain, keys or venue, `metrics_fixture_server`
is an `#[ignore]`d test in `quote-updater/src/exporter.rs` that drives the real registry
through the real exporter on port 9464:

```bash
cd quote-updater && cargo test metrics_fixture_server -- --ignored --nocapture
```

It covers what a local chain cannot: `--mode node` has no builders, so `make price-service`
leaves every builder series empty, and neither path easily produces the never-recorded gauge
case four of the alert rules depend on. Point a Prometheus at it, or run the stack in
`deploy/` against it with `updater:9464` swapped for the host in its scrape config.

### Recording the feed

With `RECORD_DB_URL` set (a Postgres URL; `.env` on the server, see `.env.example`), the
updater writes into a database what nothing on chain has: the working behind every update
it publishes (`feed.quotes`: the feed mid, the published mid, spread and size charges
(`size_charges0` for takers selling token0, `size_charges1` for those selling token1, written
as the config writes them, null without a table), the pricing kind's
declared diagnostics as one `terms` jsonb map by name, which for a volatile pair is its σ,
terms, skew and inventory, and the vault holdings and Binance mid at that moment), every
configuration it has run (`feed.config_changes`, secrets redacted: builder keys, a pricing
stanza's credentials and any URL in it cut to its host; a row when it changes, even only
inside a redacted value, and `feed.pairs`, one row per pair those configs ran), and the two
series a P&L dashboard needs: the mid of every market it prices from, and each pair's vault
balances. A Binance market is keyed by its bare symbol (`ETHUSDC`); any other venue is
`VENUE:SYMBOL` (`KRAKEN:ETH/USD`), and each pair's composite is recorded under the pair's
label. All of it goes into a `feed` schema the updater creates on first connect
(`feed.mids`, `feed.vault_balances`, `feed.quotes`, `feed.config_changes`, `feed.pairs`).
The schema's P&L functions join these against the tables of the PropAMM indexer, when the
same database holds one.

How: the feed task hands every tick to a recorder handle (a mutex around the latest book
per symbol) and the vault exporter every reading; one writer task looks once a second and
keeps a row when the value changed or a heartbeat is due (a minute for mids, five for
balances), then writes the batch in one statement per table. Mids are stamped with the
second they were seen; balances are read at one block, pinned, and stamped with that block
and its timestamp, which is what the P&L join uses ("the inventory during a fill" is the
newest row for that pair's vault at or before the fill's block). The tables, and the two SQL
functions the panels are built on, are defined once in `quote-updater/sql/feed.sql`, which
the updater compiles in and runs on every connect; nothing else writes that schema, so
redeploying the updater is how a change to it reaches the database. Expect about a million
mid rows a month per pair; a few hundred balance rows.

The connection is plain TCP, for a database on the same host. For one on another host, end
the URL in `sslmode=require`: the connection is then TLS, checked against the system's
certificates and the URL's host name, and never falls back to plain if the server declines
it. Inside an enclave that is the only kind accepted (see `docs/enclave.md`): every
database is on another host there, reached through one the run does not trust.

Nothing deletes those rows unless you say how long to keep them. `RECORD_RETENTION_DAYS`
(or `--record-retention-days`) is a number of days: at startup and every hour after, the
updater deletes the rows older than that from the three tables that grow with time
(`feed.mids`, `feed.quotes`, `feed.vault_balances`). The config history (`feed.config_changes`,
`feed.pairs`) and `feed.tokens` are never deleted from. Unset, every row is kept and the
database grows for as long as the updater runs, which the startup log says in one line.

The deletes run on a connection of their own, oldest rows first and 10,000 at a time, each
batch its own transaction. Recording carries on while they work, and the first run on a
database that grew for a long time before the setting is many small deletes rather than one.
They seek on an index over `ts` (`mids_ts`, `quotes_ts`, `vault_balances_ts`); the first two
are new, and the first connection after upgrading builds them, once, which on a large table
holds recording up for as long as the build takes.

What it can never do is slow quoting: the database is not on the quoting path, a refused
connection or a failed write is a log line and a retry with backoff, and rows are kept in
a bounded backlog meanwhile (an hour's worth; older ones are dropped and counted). Off
under `--check` and `--once`, and without the variable, in which case the run says so once.

### End-to-end test against mocks

`make e2e` runs the `tilted` example (`quote-updater/examples/tilted.rs`, a pricer of its
own registered on the library) against Python mocks of everything it talks to: a JSON-RPC chain,
two builders speaking the maker protocol, and a Binance feed. A fixed script quotes two pairs
(one at a fixed price, one from the Binance mock) through seven blocks, moves the price,
kills one builder and ends with Ctrl-C. It then decodes every update the builders received
and checks it field by field (signer, target, lane, block, `maxTs`, delta and mid), checks
that each block included both pairs at the right nonce and that the updater logged each one
as landed, that the surviving builder kept quoting, that shutdown sent the cancels, and that
`/metrics` answered. About 30 seconds, and nothing leaves 127.0.0.1: the binary gets none
of your shell's environment but `PATH`, `HOME` and `TMPDIR`, so an `RPC_WS_URL` or
`RECORD_DB_URL` exported there (env vars beat `[settings]`) does not reach it.

It needs Python 3.9+, `pip install -r e2e/requirements.txt` (aiohttp, websockets) and
foundry's `cast`. Output lands in `target/e2e/`.

```bash
make e2e                                             # the `tilted` example, built from this checkout
```

The script behind it, `e2e/run.py`, also runs the kinds the library ships, with the second
pair priced by `feed`, and can set two binaries side by side. `examples/minimal.rs` is the
binary for that: it registers the shipped kinds and nothing else. Run these from
`make shell`, which has Python's packages and `cast`:

```bash
cargo build -p quote-updater --example minimal
python3 e2e/run.py --binary target/debug/examples/minimal                                # the shipped kinds
python3 e2e/run.py --binary target/debug/examples/minimal --baseline /path/to/the/other  # both, compared
```

With `--baseline`, the second binary runs the same script on the same ports and the two
are compared: the `--check` report, every signed byte (signatures are deterministic, and so
is the mock chain) and every log line must match. That is how a refactor proves it changed
nothing. Build the baseline from a `git worktree` of the other commit.

### Running a binary of your own against the mocks

`make mocks` starts the same mocks on fixed ports and keeps them up, mining a block every
3s: the chain at `127.0.0.1:8545` (which also answers CoinGecko's token prices), Binance at
`:8546`, two builders at `:8547` and `:8548`. Point a config at them:

```toml
target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

[settings]
rpc_url      = "http://127.0.0.1:8545"
metrics_addr = "127.0.0.1:9464"
binance_ws   = "ws://127.0.0.1:8546/ws"

[settings.endpoints]
coingecko = "http://127.0.0.1:8545"

[[builder]]
name     = "mock-a"
endpoint = "ws://127.0.0.1:8547/ws/sendquoteupdate"
api_key  = "key-a"

[[builder]]
name     = "mock-b"
endpoint = "ws://127.0.0.1:8548/ws/sendquoteupdate"
api_key  = "key-b"

[[pairs]]
tokens  = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"]
symbol  = "ETHUSDC"
key_env = "UPDATER_KEY_WETH_USDC"
pricing = { kind = "feed" }
```

The mock PropAMM accepts any updater, so any key works; the e2e uses anvil's public dev
keys (`e2e/common.py`, `KEYS`), for example
`UPDATER_KEY_WETH_USDC=0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a`.
Unlike `make e2e`, this binary runs with your shell's environment, and its env vars beat
the config's `[settings]`: run it from a shell that has not sourced a real `.env`, or an
`RPC_WS_URL` or `RECORD_DB_URL` there points it at a real node or a real Postgres.
The chain's control endpoint drives a scenario by hand:
`/control/price?symbol=ETHUSDC&bid=4100.00&ask=4100.20` moves the market, `/control/mine`
mines a block now, `/control/kill-builder?name=mock-a` drops a builder, and `/control/dump`
returns everything the mocks saw (every update decoded, every RPC call, any `eth_call` they
could not answer).

### Smoke-testing without an API key

The bundled mock endpoint (`builder_mock_server`, an `#[ignore]`d test) acks every update
and prints what it receives, so the wiring can be exercised without a builder account and
— run against a plain anvil with a stubbed PropAMM — without any network access either:

```bash
anvil --order fifo &
# Stub the target: 10 bytes of EVM that return 32 bytes of 0x..01 for any call, so it has
# code and preflight's isUpdater passes without deploying a PropAMM.
cast rpc anvil_setCode 0x70997970C51812dc3A010C7d01b50e0d17dc79C8 \
  0x600160005260206000F3 --rpc-url http://localhost:8545

(cd quote-updater && BUILDER_MOCK_PORT=8560 cargo test builder_mock_server -- --ignored --nocapture) &
(cd quote-updater && BUILDER_MOCK_PORT=8561 cargo test builder_mock_server -- --ignored --nocapture) &

cd quote-updater && cat > mock-config.toml <<'TOML'
target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

[[pairs]]
tokens  = ["0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", "0xdAC17F958D2ee523a2206206994597C13D831ec7"]
key_env = "UPDATER_KEY_USDC_USDT"
pricing = { kind = "fixed", mid = "5", delta = "0", unguarded = true }

[[builder]]
name = "mock-a"
endpoint = "ws://127.0.0.1:8560/ws/sendquoteupdate"
api_key = "test"

[[builder]]
name = "mock-b"
endpoint = "ws://127.0.0.1:8561/ws/sendquoteupdate"
api_key = "test"
TOML
UPDATER_KEY_USDC_USDT=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80 \
  my-quote-updater --config mock-config.toml --rpc-url http://localhost:8545
```

The startup table lists `mock-a` and `mock-b` as connected and `quoting with 2/2 builders
live`; both mock terminals print the identical update they were sent (same block, same
byte length); and the per-block line shows one ack column per builder. This anvil is never
sent a transaction (builder mode only reads from it), so the quoted block only rolls
forward when a block is mined by hand: `cast rpc anvil_mine --rpc-url http://localhost:8545`.
Ctrl-C ends the run and cancels the live quote at both mocks, each printing a `CANCEL`
line. Killing one mock leaves the other quoting at cadence with its column still filling
in, and the dead one's column reads `down: <reason>` — reported once per redial, not once
per requote.

The same mock setup exercises the circuit breaker end to end, live prices included. Point a
pair at a real Binance `symbol` and give it an absurdly tight `max_deviation` — `0.00001`,
one thousandth of a percent — so it trips within seconds on any liquid pair instead of
waiting for a real dislocation. Because the trip is permanent, this run ends with the updater
sitting there quoting nothing, which is the behaviour being demonstrated:

```bash
(cd quote-updater && BUILDER_MOCK_PORT=8560 cargo test builder_mock_server -- --ignored --nocapture) &

cd quote-updater && cat > mock-breaker.toml <<'TOML'
target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

[[pairs]]
tokens  = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"]
symbol  = "ETHUSDC"
key_env = "UPDATER_KEY_WETH_USDC"
pricing = { kind = "feed" }
max_deviation = "0.00001"

[[builder]]
name = "mock-a"
endpoint = "ws://127.0.0.1:8560/ws/sendquoteupdate"
api_key = "test"
TOML
UPDATER_KEY_WETH_USDC=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80 \
  my-quote-updater --config mock-breaker.toml --rpc-url http://localhost:8545
```

The pair quotes for a few seconds, then the log reports the trip, the mock prints a
`CANCEL` line, and the run keeps going with nothing to quote until ctrl-c. Bringing it back
is its re-arm (`POST /api/pairs/UPDATER_KEY_WETH_USDC/rearm`) once the feed is trusted again;
this config sets no `backoffice_addr`, so here that is a restart instead.

