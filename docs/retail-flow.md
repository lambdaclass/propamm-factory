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

- **The venue** is whoever knows the user: an exchange, a wallet, a frontend. It decides which
  of its orders are retail and signs an attestation for each one, off-chain, with a key the
  maker has listed.
- **The Facilitator** is the contract the user calls. It checks that the attestation belongs
  to this user and this order, and tells the PropAMM who signed it. It has no owner and no
  settings, and it never holds a token.
- **The PropAMM** asks the Facilitator, decides whether the signer is one it trusts, makes
  sure the attestation has not been used before, and prices the swap.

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
    Facilitator-->>PropAMM: account, signer, nonce, label
    Note over PropAMM: the caller is a Facilitator it believes,<br/>the signer is on its list, the nonce is unspent:<br/>spends the nonce and prices at the retail delta

    PropAMM-->>User: tokenOut, to the recipient
```

1. The user asks the venue for a swap. The venue signs an attestation for it: who it is for,
   the pair and direction, the most it may sell, an expiry, a nonce and a label.
2. The user approves the Facilitator for the token they sell, once, and calls
   `Facilitator.swap` with the order, the attestation and the signature.
3. The Facilitator moves the input from the user to the PropAMM.
4. The Facilitator checks the attestation against the call: it names the caller or the
   recipient, has not expired, is for this pair and direction, and covers the amount. If it
   holds, the Facilitator keeps the account, the signer, the nonce and the label until the
   call returns.
5. The Facilitator calls the PropAMM's ordinary `swap`.
6. Inside `swap`, the PropAMM sees that its caller is a Facilitator it believes and asks it
   `attestation()`.
7. If the signer is one of the PropAMM's retail signers and the nonce is unspent, the swap is
   retail: the PropAMM spends the nonce, logs `RetailFill(signer, account, nonce, label)` and
   prices at the retail delta.
8. The output goes from the PropAMM to the recipient, as in any swap.

A quote works the same way, through `Facilitator.quote` or `Facilitator.quoteFillable`, and
answers what the swap would get. It moves nothing and spends nothing.

## Who checks what, and why there

Two questions have to be answered before a swap gets the retail price, and each is answered
by the contract that knows the answer first-hand.

**Is this attestation for the account making this swap?** Only the contract the user calls can
tell who the user is. A PropAMM is usually called by something else on the user's behalf, so
from where it stands the user is hidden. The Facilitator is called by the user, so it makes
this check.

**Does this signer's word count, and has this attestation been used?** That is the maker's
decision and the maker's bookkeeping. Each PropAMM keeps its own list of retail signers and
its own record of spent nonces. The Facilitator reports whoever signed and leaves the
judgement to the PropAMM, which is why one Facilitator can serve every PropAMM and every
venue without any of them being registered with it.

| | Facilitator | PropAMM |
|---|---|---|
| The attestation names the caller or the recipient | checks | |
| It has not expired | checks | |
| It is for this pair and direction, and covers the amount | checks | |
| The signature is well formed | checks, and reports the signer | |
| The caller is a Facilitator the instance believes | | checks |
| The signer is one of the instance's retail signers | | checks |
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
| `account` | Who the attestation is for: the caller of the Facilitator, or the recipient of the output. |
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

That covers every way an attestation can fail: expired, for another pair or amount, naming
someone else, signed by a key the PropAMM does not trust, already used, or carried through a
Facilitator the PropAMM does not believe. A caller who wants the retail price or nothing sets
`minAmountOut` from the retail quote.

## What a maker trusts

- **Each retail signer**, to vouch only for flow that really is retail. The contract cannot
  check that. Every retail fill logs its signer and label, so a signer's flow can be measured
  and the signer removed. Removing a signer stops every attestation it has signed at once.
- **Each Facilitator it lists**, to report truthfully who signed and for which account. A
  contract that lied about that could name any retail signer, so listing a Facilitator is as
  much a matter of trust as listing a signer. The PropAMM asks nobody else.

The worst either comes to is a swap that is not retail filling at the retail delta the maker
published.

## What it costs

Gas, measured with mock tokens:

- A swap or a quote from any other caller pays one more storage read, to see that its caller
  is not a Facilitator: about 2,500 gas cold, about 500 warm.
- A retail swap through the Facilitator costs about 128,200 gas, against about 66,500 for a
  plain `swap`. The difference is taking the input from the user, recovering the signer, the
  PropAMM's question to the Facilitator, reading the retail delta, the nonce's storage word
  and one more log.
- The retail delta rides in the price update the pair already sends, as one more `ext` word:
  an update with one costs about 19,300 gas, against about 13,800 without.

## Setting it up

A PropAMM created before retail flow has to be upgraded first (see [production.md](production.md)), and only then given a Facilitator. Set `retail_delta` last: an earlier implementation refuses updates that carry it. Factories already deployed keep creating PropAMMs without retail flow.

The maker, once per PropAMM. If the owner is a multisig, batch these calls into one transaction:

```bash
cast send $PROPAMM "addFacilitator(address)" $FACILITATOR --rpc-url $RPC_URL --private-key $OWNER_KEY
cast send $PROPAMM "addRetailSigner(address)" $VENUE_SIGNER --rpc-url $RPC_URL --private-key $OWNER_KEY
```

and one line in the pair's config for the quote updater:

```toml
retail_delta = "0.0002"
```

The venue, per order: sign a `RetailAttestation` for the user, then have the user call
`Facilitator.quote` (simulated) and `Facilitator.swap` with it.

## Known limitations

- **A copied attestation can be spent by someone else.** No funds are lost, but the user's swap then fills at `delta`, or reverts if that does not meet its `minAmountOut`. An attestation is good for one swap per PropAMM, whatever the amount, so anyone who sees it in a pending transaction can spend it first on a tiny swap that pays the attested account.
- **The user has to be the Facilitator's caller, or the recipient.** A contract that sits in
  front of the Facilitator and also keeps the output, to take a fee from it, is neither. Two
  ways to serve that case are planned: a list of front contracts trusted to say who the user
  is, and orders the user signs so that anyone can submit them.
- **One PropAMM per call.** Splitting an order across several PropAMMs under one attestation
  fits the design, since each PropAMM spends the nonce for itself, and is not built yet.
- **Signers are plain keys.** A contract signer is not supported.
- **The input is taken under a token approval** to the Facilitator. The Facilitator moves it
  from its caller to the PropAMM and never from anyone else.
