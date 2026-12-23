# Retail flow

A PropAMM publishes one spread, `delta`, and every taker pays it. That spread has to cover the
worst flow the pool sees: arbitrageurs and other informed traders, who only trade when the
quote is wrong in their favour. An ordinary user swapping in a wallet or on an exchange's app
costs the pool far less, and still pays the same.

Retail flow lets a pair publish a second, smaller spread, the retail delta, and gives it to
swaps that a venue the maker trusts has vouched for. Everything else keeps paying `delta`.

This document explains how a swap proves it is retail, why the pieces are split the way they
are, and what each party has to do. The settings and commands are in
[the manual](manual.md#retail-flow-a-better-price-for-swaps-a-venue-vouches-for).

## The parts

- **The venue** is whoever knows the user: an exchange, a wallet, a frontend. It decides which of its orders are retail and signs an attestation for each one, off-chain, with a key the maker or the Facilitator's owner has listed.
- **The Facilitator** is the contract the user calls. It checks that the attestation belongs to this user and this order, and tells the PropAMM who signed it and whether that signer is on its own list. It calls one PropAMM, or the router, with the attestation up. Its owner keeps the list of trusted signers.
- **The PropAMM** asks the Facilitator it has set, decides whether the signer is one it trusts, checks that the attestation covers its leg, makes sure it has not been used before, and prices the swap.

## A swap, step by step

```mermaid
sequenceDiagram
    autonumber
    actor User
    participant Venue as Venue (off-chain signer)
    participant Facilitator
    participant PropAMM

    User->>Venue: asks for a swap
    Note over Venue: judges the order retail,<br/>signs a RetailAttestation
    Venue-->>User: attestation + signature

    User->>Facilitator: swap(propAMM, order, attestation, signature)
    Facilitator->>PropAMM: pays tokenIn, taken from the user
    Note over Facilitator: the attestation names the caller or the recipient,<br/>has not expired, and covers the pair and the amount
    Facilitator->>PropAMM: swap(order), the ordinary IPropAMM.swap

    PropAMM->>Facilitator: attestation()
    Facilitator-->>PropAMM: account, signer, nonce, label, trusted, pair, maxAmountIn
    Note over PropAMM: the leg is covered, the signer is trusted,<br/>the nonce is unspent:<br/>spends the nonce and prices at the retail delta

    PropAMM-->>User: tokenOut, to the recipient
```

1. The user asks the venue for a swap. The venue signs an attestation for it: who it is for,
   the pair and direction, the most it may sell, an expiry, a nonce and a label.
2. The user approves the Facilitator for the token they sell, once, and calls
   `Facilitator.swap` with the order, the attestation and the signature.
3. The Facilitator moves the input from the user to the PropAMM.
4. The Facilitator checks the attestation against the call: it names the caller or the
   recipient, has not expired, is for this pair and direction, and covers the amount. If it
   holds, the Facilitator keeps the account, the signer, the nonce, the label, the pair and
   the most it may sell until the call returns.
5. The Facilitator calls the PropAMM's ordinary `swap`.
6. Inside `swap`, the PropAMM asks the Facilitator it has set `attestation()`.
7. If the attestation covers the leg (same pair and direction, amount within `maxAmountIn`), the signer is trusted and the nonce is unspent, the swap is retail: the PropAMM spends the nonce, logs `RetailFill(signer, account, nonce, label)` and prices at the retail delta. If the pair's quote carries no retail delta, the swap fills at `delta` like any other: no nonce is spent and no `RetailFill` is logged.
8. The output goes from the PropAMM to the recipient, as in any swap.

A quote works the same way, through `Facilitator.quote` or `Facilitator.quoteFillable`, and
answers what the swap would get. It moves nothing and spends nothing.

## Through the router

The Facilitator can also call the router. The router does not change and does not know an attestation is up: it quotes and calls venues as it always does. The PropAMM asks the Facilitator whoever calls it, so the attestation is still visible while the router routes.

```mermaid
sequenceDiagram
    autonumber
    actor User
    participant Facilitator
    participant Router
    participant PropAMM

    User->>Facilitator: swapV1(router, order, attestation, signature)
    Note over Facilitator: takes tokenIn from the user,<br/>approves the router, checks the attestation
    Facilitator->>Router: swapV1(order)
    Router->>PropAMM: quote, then tokenIn + swap(order)
    PropAMM->>Facilitator: attestation()
    Facilitator-->>PropAMM: account, signer, nonce, label, trusted, pair, maxAmountIn
    Note over PropAMM: the leg is covered, the output goes to the account,<br/>the signer is trusted, the nonce is unspent
    PropAMM-->>User: tokenOut, to the recipient
```

1. The user calls `Facilitator.swapV1(router, …)` with the router's own arguments, the attestation and the signature.
2. The Facilitator takes the input, approves the router for it and checks the attestation as for `swap`, except that it has to name the recipient: naming the caller is not enough.
3. It calls the router's `swapV1`. The router quotes the PropAMMs and calls the best one, or falls back to Uniswap.
4. Each PropAMM the router reaches asks the Facilitator, checks its leg and, since its caller is not the Facilitator, that the output goes to the attested account.
5. When the router returns, the Facilitator clears the attestation and the router's approval, and returns to the user any input the router did not use.

`Facilitator.quoteV1(router, …)` does the same for the router's `quoteV1`, so venue selection sees the retail price.

`Facilitator.swapViaVenueV1` and `Facilitator.quoteVenueV1` wrap the router's functions of the same names in the same way, for a venue the caller picks instead of the best one.

The router is an argument, as the PropAMM is for `swap`: any router with the same functions works.

## Who checks what, and why there

Two questions have to be answered before a swap gets the retail price, and each is answered
by the contract that knows the answer first-hand.

**Is this attestation for the account making this swap?** Only the contract the user calls can
tell who the user is. A PropAMM is usually called by something else on the user's behalf, so
from where it stands the user is hidden. The Facilitator is called by the user, so it makes
this check.

**Does this signer's word count, and has this attestation been used?** That is the maker's decision and the maker's bookkeeping. A PropAMM with retail signers of its own goes by that list alone; one with none goes by the Facilitator's list, which the Facilitator reports as `trusted`. Each PropAMM keeps its own record of spent nonces.

**Does the attestation cover this leg?** Through the router, the Facilitator checked the order it was given, but the PropAMM is called by the router, which may ask it for something else while the attestation is up. So the PropAMM checks the pair, the direction and the amount itself, and, when its caller is not the Facilitator, that the output goes to the attested account. Without that last check, whatever sits between the Facilitator and the PropAMM could fill its own swap at the retail price.

| | Facilitator | PropAMM |
|---|---|---|
| The attestation names the caller or the recipient (through the router, the recipient) | checks | |
| It has not expired | checks | |
| It is for this pair and direction, and covers the amount | checks the order | checks the leg |
| The signature is well formed | checks, and reports the signer | |
| The signer is on the Facilitator's list | reports it as `trusted` | |
| The signer is trusted | | own list, or `trusted` when it has none |
| The output goes to the account | | checks, when the caller is not the Facilitator |
| The nonce is unspent | | checks, and spends it |

## Nothing changes for anyone who does not use it

`IPropAMM` is untouched. A retail swap reaches the PropAMM through the same `swap` as every
other, and the quotes through the same `quote` and `quoteFillable`.

- Whoever calls `swap` without knowing about retail flow keeps getting `delta`.
- A propAMM that does not price retail flow can be used through the Facilitator like any
  other. It never asks for the attestation and fills at its usual price.
- A propAMM that wants retail flow changes its own implementation and nothing else. Nobody
  has to coordinate with it.

## The attestation

EIP-712 typed data, under the domain `(name "Facilitator", version "1", chainId,
verifyingContract)` of the Facilitator the order goes through:

```
RetailAttestation(address account,address tokenIn,address tokenOut,uint256 maxAmountIn,uint256 expiry,uint256 nonce,bytes32 label)
```

| Field | What it is |
|---|---|
| `account` | Who the attestation is for: the caller of the Facilitator, or the recipient of the output. Through the router, only the recipient counts, so sign for the recipient. |
| `tokenIn`, `tokenOut` | The pair and direction of the order. |
| `maxAmountIn` | The most the order may sell. |
| `expiry` | A timestamp a few seconds ahead, after which it no longer holds. |
| `nonce` | Any number the signer has not used. A PropAMM fills one swap per signer and nonce. |
| `label` | Anything the signer wants recorded with the fill. See below. |

**Why it names an account.** A signature travels in the transaction, so anyone watching
pending transactions can copy it. Tied to an account, the copy gets nobody else the retail
price: sent by another caller it does not hold, and the swap fills at `delta`. The only other
thing a copier can do is name the account as recipient, which pays the account the output of a
swap the copier paid for, and spends the attestation (see
[Known limitations](#known-limitations)).

**Why it is good once.** The nonce is spent by the swap that uses it, whatever part of
`maxAmountIn` it filled. A venue that vouches for one order has vouched for one fill on each
PropAMM, not for everything that account does until the expiry. A swap that reverts takes the
spending back with it, so an attestation is used up only by a swap that happened.

**Why it has a label.** One signing key may serve several of a venue's products. When a
signer's fills turn out to cost more than expected, the label says which product they came
from, so the venue can deal with that one and the maker does not have to remove the signer
altogether. Nothing on-chain acts on it. The PropAMM logs it with the fill.

**What it is signed for.** The Facilitator, not one PropAMM. The same attestation holds on
any PropAMM the order is sent to, and each of them spends the nonce for itself.

## When the attestation does not hold

Nothing reverts. The swap goes through and fills at `delta`, and the caller's `minAmountOut`
is what protects them from a price they did not expect.

That covers every way an attestation can fail: expired, for another pair or amount, naming someone else, signed by a key the PropAMM does not trust, already used, carried through a Facilitator the PropAMM has not set, or reaching the PropAMM through a router that pays someone other than the account. A caller who wants the retail price or nothing sets `minAmountOut` from the retail quote.

## What a maker trusts

- **Each retail signer**, to vouch only for flow that really is retail. The contract cannot
  check that. Every retail fill logs its signer and label, so a signer's flow can be measured
  and the signer removed. Removing a signer stops every attestation it has signed at once,
  unless it was the PropAMM's last: the PropAMM then goes by the Facilitator's whole list. To
  stop retail flow altogether, call `setFacilitator(address(0))`.
- **The Facilitator it sets**, to report truthfully who signed and for which account. A contract that lied about that could name any retail signer, so setting a Facilitator is as much a matter of trust as listing a signer. The PropAMM asks nobody else.
- **The Facilitator's owner**, if the PropAMM has no retail signers of its own: the owner's list then decides whose word counts.

The worst either comes to is a swap that is not retail filling at the retail delta the maker
published.

## What it costs

Gas, measured with mock tokens:

- On a PropAMM with no Facilitator set, a quote pays one more storage read. A swap pays a check for a retail delta, about 570 gas, and that same read if the pair's quote carries one.
- With a Facilitator set, every quote asks it, and so does every swap on a pair whose quote carries a retail delta, whoever the caller is: a static call to the Facilitator, which reverts when no attestation is up. Not measured yet.
- A retail swap through `Facilitator.swap` costs about 134,400 gas, against about 67,600 for a plain `swap`. The difference is taking the input from the user, recovering the signer, the PropAMM's question to the Facilitator, reading the retail delta, the nonce's storage word and one more log.
- The retail delta rides in the price update the pair already sends, as one more `ext` word:
  an update with one costs about 19,400 gas, against about 13,900 without.

## Setting it up

A PropAMM created before retail flow has to be upgraded first (see [production.md](production.md)), and only then given a Facilitator. Set `retail_delta` last: an earlier implementation refuses updates that carry it. Factories already deployed keep creating PropAMMs without retail flow.

The Facilitator, once per chain. `FACILITATOR_OWNER` manages its trusted signers and defaults to the deployer:

```bash
make deploy-facilitator DEPLOY_RPC_URL=https://... PRIVATE_KEY=0x... FACILITATOR_OWNER=0x...
```

The maker, once per PropAMM. Its own signers are optional (with none, the Facilitator's list counts) and go first, so that list never applies in between. If the owner is a multisig, batch these calls into one transaction:

```bash
cast send $PROPAMM "addRetailSigner(address)" $VENUE_SIGNER --rpc-url $RPC_URL --private-key $OWNER_KEY
cast send $PROPAMM "setFacilitator(address)" $FACILITATOR --rpc-url $RPC_URL --private-key $OWNER_KEY
```

The Facilitator's owner, for venues every PropAMM without its own list should trust:

```bash
cast send $FACILITATOR "addTrustedSigner(address)" $VENUE_SIGNER --rpc-url $RPC_URL --private-key $FACILITATOR_OWNER_KEY
```

and one line in the pair's config for the quote updater:

```toml
retail_delta = "0.0002"
```

The venue, per order: sign a `RetailAttestation` for the user, then have the user call one of the Facilitator's quotes (simulated) and the matching swap with it.

## Known limitations

- **A copied attestation can be spent by someone else.** No funds are lost, but the user's swap then fills at `delta`, or reverts if that does not meet its `minAmountOut`. An attestation is good for one swap per PropAMM, whatever the amount, so anyone who sees it in a pending transaction can spend it first on a tiny swap that pays the attested account.
- **The user has to be the Facilitator's caller, or the recipient.** A contract that sits in
  front of the Facilitator and also keeps the output, to take a fee from it, is neither. Two
  ways to serve that case are planned: a list of front contracts trusted to say who the user
  is, and orders the user signs so that anyone can submit them.
- **Through the router, the output has to go to the account.** A swap that pays ETH out gets no retail price, and neither does its quote: the router asks the PropAMM for WETH, which does not match the order the Facilitator was given.
- **Only the router's `swapV1`, `quoteV1`, `swapViaVenueV1` and `quoteVenueV1`.** The fee variants and splits are not wrapped yet, and the input is ERC-20 only.
- **Signers are plain keys.** A contract signer is not supported.
- **The input is taken under a token approval** to the Facilitator. The Facilitator moves it from its caller to the PropAMM or the router and never from anyone else.
