# propamm-factory

A PropAMM is an on-chain market maker that fills swaps at prices its maker publishes every block,
rather than from an inventory curve. `contracts/` (Solidity, Foundry): `PropAMMFactory` creates
upgradeable `PropAMM` instances; each holds pairs, each pair has a vault that supplies its
inventory, and `swap` / `quote` / `quoteFillable` price a trade from the pair's oracle slots.
`quote-updater/` (Rust) publishes those prices: exchange feeds, pricing models, guards, signing and
sending an update to the builders every block, checking it landed, metrics, config reload and a
backoffice. `deploy/` runs the updater.

Attacker-controlled: every `swap` and `quote` argument and the traders' tokens (fee-on-transfer, no
return value, reentrant callbacks); the exchange feeds the updater reads, which can be stale,
missing, out of range or manipulated; anything reaching the backoffice.

What the system must guarantee:
- Only the right role can call each entrypoint (owner, pausers with pause only, updaters, anyone).
  No initializer or upgrade is reachable by a stranger, and upgrades keep the storage layout.
- A swap never fills on a stale price, or on another pair's slots; it honours its deadline, spread,
  price-impact and vault-balance checks, and never fills beyond what the vault holds or has approved.
- Rounding in pricing and fill math favours the vault, never the trader.
- `pause` stops everything it should.
- The updater withdraws a price instead of publishing it when its inputs are stale, missing or out of
  range. A guard fails closed: an error never leaves it quoting on bad state.
- Price math has no lossy casts, overflow, or decimal and unit mistakes.
- Signing keys and API keys never reach logs, metrics, errors or the backoffice.
