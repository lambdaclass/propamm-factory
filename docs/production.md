# Deploying to production

Deploying to production consists, roughly, of three things:

- Deploying the PropAMM contract through the mainnet factory
- Creating, funding and setting up wallets for both the signers (the accounts that will sign quote updates) and the vault that will hold the liquidity/inventory.
- Deploying the quote updater, filling the config with all the addressed and keys obtained above.

## 1. Deploy the PropAMM contract

If there is no factory on your chain yet, deploy one:

```bash
make deploy-factory DEPLOY_RPC_URL=https://... PRIVATE_KEY=0x... FACTORY_OWNER=0x...
```

`FACTORY_OWNER` is the account that can call `disableCreation`, which stops the factory from
creating any more PropAMMs, for good, and emits `CreationDisabled`. It defaults to the deployer.

Note: the factory on Ethereum mainnet at `0xb5bD6AbeaDc61ea6E9E73ce15B66dE156BB80B8d` is the
registry-era one. It takes a registry and creates PropAMMs that read prices from it, which this
quote updater no longer writes to. Until the factory that creates PropAMMs storing their own
quotes is deployed and its address given here, deploy one as above.

Create your PropAMM contract by calling `createPropAMM` on the factory:

```bash
cast send $FACTORY "createPropAMM(address,address[],(address,address,address)[])" \
  $OWNER $UPDATERS $PAIRS \
  --rpc-url $RPC_URL --private-key $DEPLOYER_KEY
```

- `OWNER`: the wallet that will manage the PropAMM afterwards (add pairs, add updaters,
  pause). Can be the same as the deployer. If it is a multisig, add pausers too (see below).
- `UPDATERS`: the wallets allowed to publish prices. Leave it empty, `"[]"`, and add them in
  step 3 once you have created them.
- `PAIRS`: one entry per pair, `"[(TOKEN0,TOKEN1,VAULT)]"`, where `TOKEN0` and `TOKEN1` are
  the two token addresses and `VAULT` is the wallet holding the inventory for that pair.
  Two pairs look like `"[(TOKEN0,TOKEN1,VAULT),(TOKEN0,TOKEN1,VAULT)]"`. Both token addresses
  must be deployed contracts on this chain with at most 36 decimals: creation reverts with
  `NotAToken` for an address without code, and with `UnsupportedDecimals` above 36.
  List only tokens you trust. The PropAMM reads each token's `decimals()` on every quote,
  so it follows a token that changes them properly, and it believes one that reports them
  wrongly: its pairs would then be priced off by the matching power of ten. The same goes
  for a pair added later with `addPair`.

The vault must hold the tokens and have approved the PropAMM to spend both of them. The
PropAMM address does not exist until the call, so either approve it right after creating,
or compute it beforehand with the factory's `computeAddress` (same arguments).

So for a WETH/USDC pair on mainnet:

```bash
cast send $FACTORY "createPropAMM(address,address[],(address,address,address)[])" \
  $OWNER "[]" \
  "[(0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2,0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48,$VAULT)]" \
  --rpc-url $RPC_URL --private-key $DEPLOYER_KEY
```

You do not need to add all the pairs upfront on contract creation. You can both and or remove pairs by having the owner calling the appropriate contract functions.

### Add pausers if the owner is a multisig

Pausing stops every quote and swap until the owner unpauses. A multisig owner needs its
signers to agree before it can pause, which is too slow for an emergency, so add pausers:
accounts that can call `pause` and nothing else, any one of them on its own. Unpausing, and
every other change, stays with the owner.

From the owner, once per pauser:

```bash
cast send $PROPAMM "addPauser(address)" $PAUSER_ADDRESS --rpc-url $RPC_URL --private-key $OWNER_KEY
```

Then, from any pauser, whenever something looks wrong:

```bash
cast send $PROPAMM "pause()" --rpc-url $RPC_URL --private-key $PAUSER_KEY
```

`removePauser(address)` takes the right away from one pauser and leaves the others theirs.
Adding a pauser that is already one reverts with `PauserAlreadyAuthorized`, and removing an
account that is not one with `PauserNotAuthorized`; `isPauser(address)` tells which an account
is. If a pauser's key leaks, have the owner remove it before unpausing, or that key can pause
again right away.

There is no on-chain list of pausers: the PropAMM's `PauserAdded` and `PauserRemoved` logs are
the record.

```bash
cast logs --address $PROPAMM --from-block $CREATION_BLOCK "PauserAdded(address indexed pauser)" --rpc-url $RPC_URL
cast logs --address $PROPAMM --from-block $CREATION_BLOCK "PauserRemoved(address indexed pauser)" --rpc-url $RPC_URL
```

Pausers stay when ownership changes hands, so a new owner should read that record and remove
every pauser that is not theirs. An owner about to renounce ownership should remove them all
first: once no one owns the PropAMM, a pause from a pauser can never be lifted.

A PropAMM created from a factory deployed before `addPauser` existed (the mainnet factory above
included) runs an implementation without it. Its owner can upgrade and add a pauser in one
transaction, with `upgradeToAndCall(newImplementation, addPauserCalldata)`, where
`newImplementation` is a deployed `PropAMM` that has `addPauser` and `addPauserCalldata` is
`cast calldata "addPauser(address)" $PAUSER_ADDRESS`. That call adds one pauser; add the rest
with `addPauser`, or batch the calls with the upgrade if the owner's multisig can (a Safe's
MultiSend can).

### Tokens and transfers

Swaps are push payment: the router transfers the input to the PropAMM and calls `swap` in the
same transaction. Never send tokens to a PropAMM any other way; whatever sits on it can be
swapped by anyone. USDT carries a transfer fee Tether can switch on (currently 0). If it does,
USDT-out swaps revert when the fee takes them below the caller's minimum, and USDT-in swaps
revert unless the PropAMM already holds the fee's worth of USDT (a stray balance, or a caller
that sends more than it swaps): then they fill, and the vault receives the swapped amount less
Tether's fee, selling below its price. The router routes around a PropAMM whose swap reverts,
so this shows up as the pair filling less, not as failed transactions. Watch Tether's fee
itself instead, `cast call 0xdAC17F958D2ee523a2206206994597C13D831ec7 "basisPointsRate()(uint256)"`
(Tether announces a change with its `Params` event), and pause the pair if it is ever non-zero.

Tokens that keep balances as shares, such as stETH, round each transfer down, so a swap
delivers a wei or two less than `quote`. A swap whose minimum is exactly the quote reverts:
leave a few wei of slippage. As input, the PropAMM receives a wei or two less than the
amount swapped, the fee case above.

## 2. Create one wallet per pair and fund it with ETH

Each pair publishes its price from its own wallet. Make a fresh one per pair and send it ETH: every price update is a transaction and pays gas.

## 3. Authorize those wallets on the PropAMM

From the owner account, once per wallet:

```bash
cast send $PROPAMM "addUpdater(address)" $UPDATER_ADDRESS --rpc-url $RPC_URL --private-key $OWNER_KEY
```

`addUpdater` reverts with `UpdaterAlreadyAuthorized` for a wallet the PropAMM already
authorizes, and `removeUpdater` with `UpdaterNotAuthorized` for one it does not, so that every
`UpdaterAuthorized`/`UpdaterRevoked` the PropAMM logs is a real change. Re-running this step for
a wallet that is already there fails instead of doing nothing, and in a batch (a Safe multisend)
one such call fails the whole batch. Check first with
`cast call $PROPAMM "isUpdater(address)(bool)" $UPDATER_ADDRESS --rpc-url $RPC_URL`.

## 4. Get API keys from the builders

The api to send builders quote updates is permissioned, behind an API key. You will have to Ask each builder for one:

- Titan: `wss://eu.rpc.titanbuilder.xyz/ws/sendquoteupdate`
- Quasar: `wss://rpc.quasar.win/ws/sendquoteupdate`
- BuilderNet: `wss://direct-eu.buildernet.org/ws/sendquoteupdate`

Quote only the builders you trust to do what the protocol asks of them. Every quote the
updater sends is a signed transaction that stays valid for its whole slot, and withdrawing
one only asks the builder to drop it, so each builder you add (and each region it forwards
to) can include any price it was sent during the slot. More in
[manual.md](manual.md), "Builder mode".

## 5. Fill in the config on the server

Clone the repo, then in `deploy/`:

```bash
cp .env.example .env
cp config.example.toml config/config.toml
cp alertmanager/slack-webhook.example alertmanager/slack-webhook
```

Edit the three files:

- `.env`, one line per variable:
  - `RPC_URL`: the Ethereum RPC the updater reads the chain through.
  - `RPC_WS_URL`: the same node's WebSocket endpoint (`wss://…`), so it pushes each new
    block to the updater instead of being polled for it four times a second. Optional but
    worth setting: the run confirms it with `[head] subscribed to new heads at <host>`, and
    falls back to polling whenever the socket is down.
  - `UPDATER_KEY_<PAIR>`: the private key of each wallet from step 2, one variable per pair.
    The name is yours to pick; the pair's config refers to it by that name (`key_env`).
    For example `UPDATER_KEY_WETH_USDC=0x...` and `UPDATER_KEY_USDC_USDT=0x...`.
  - `POSTGRES_PASSWORD`: password for the Postgres the updater records into. Any string.
  - `RECORD_RETENTION_DAYS`: how many days of recorded history to keep in that Postgres.
    Blank keeps everything, and the database then grows for as long as the updater runs.
  - `GRAFANA_ADMIN_PASSWORD`: password for Grafana's `admin` user.
  - `BACKOFFICE_BIND` and `GRAFANA_BIND`: the IP of this server the backoffice API (port 8088)
    and Grafana (port 3000) listen on. The backoffice API has no login, and Grafana only the
    `admin` password above, so use a private IP such as the server's tailnet address.
    `127.0.0.1` keeps them reachable only from the server itself.
  - `BACKOFFICE_TLS_CERT` and `BACKOFFICE_TLS_KEY`: optional, to serve the backoffice over
    HTTPS with a certificate from `tailscale cert`; see step 7.
- `config/config.toml`: the PropAMM address, the builders with their API keys, and the
  pairs. Pairs can also be added later through the backoffice API.
- `alertmanager/slack-webhook`: the Slack webhook URL alerts go to.

## 6. Start it

```bash
docker compose build
docker compose run --rm updater --check
docker compose up -d
```

`--check` connects to the chain and reports anything wrong (a wallet not authorized or
without ETH, a pair the contract doesn't have, a typo in the config).

## 7. Inspect Grafana, and manage pairs through the backoffice API

The backoffice is a JSON API at `http://<IP from .env>:8088/api/` (it serves no pages).
Through it you add, change, halt and remove pairs and add or remove builders; each change is
written to `config/config.toml` and applied without a restart. [manual.md](manual.md), "The
backoffice", lists its routes. For example, to list the pairs and what each is doing:

```bash
curl http://<IP from .env>:8088/api/pairs
```

For pages instead of `curl`, build [`backoffice-ui/`](../backoffice-ui/README.md) with pnpm
and serve its `dist/`, static files that call this API; its README says how, and what the
backoffice must list to answer it.

**HTTPS.** The backoffice is plain HTTP unless it is given a certificate. To serve it over
HTTPS (which a front end served over HTTPS needs in order to call it), turn on HTTPS
Certificates for the tailnet, write this host's certificate into `deploy/tls` with `tailscale
cert`, and set `BACKOFFICE_TLS_CERT=/tls/backoffice.crt`,
`BACKOFFICE_TLS_KEY=/tls/backoffice.key` and `BACKOFFICE_HOSTS=pusher.your-tailnet.ts.net`
(the name the backoffice answers to besides its IP) in `.env`; then `docker compose up -d
updater`, and reach it by that name, `https://pusher.your-tailnet.ts.net:8088/api/`. Renewing
the certificate needs no restart. The steps, the renewal cron line and what can go wrong are
in [`deploy/README.md`](../deploy/README.md), "HTTPS for the backoffice".

`target` and `[settings]` are read once at start and only shown by the API: to change one,
edit `config/config.toml` by hand and `docker compose restart updater` (changes made through
the API in the meantime keep the edit). Pairs and builders are the other way round: change
them through the API, since a hand edit of them waits for a restart and the next change made
through the API overwrites it.

If you add a new pair (and thus a new updater), the new updater key goes in `.env` first, then `docker compose up -d` so the updater picks it up.

Grafana is at `http://<IP from .env>:3000`. Day-to-day commands (reload, logs, updates) are in
[`deploy/README.md`](../deploy/README.md).

## Migrating a PropAMM off the registry

A PropAMM created by the earlier factory reads prices from an external registry, which this
quote updater no longer writes to, and its updater wallets are authorized on that registry. The
upgrade moves both into the PropAMM: one owner batch revokes each wallet on the registry,
upgrades the proxy, and authorizes the wallets again on the PropAMM, and the updated quote
updater starts once that batch has landed. The pair quotes nothing from the upgrade until its
first update lands: a few blocks if the owner batch and the updater switch are coordinated.

Check the proxy's storage layout first: proxies from before commit 86c6b64 have another one (`__DEPRECATED_vault` at slot 0, `pairVaults` at slot 3) and must never be upgraded onto this implementation.

1. **If the instance ever moved registries** (`setOracle`), revoke its keys on each earlier one with `removeUpdaterFrom(registry, key)` first: the new implementation has no registry functions. Those keys cannot price the instance after the upgrade; revoking them keeps them from writing lanes anything else might read.
2. **One owner batch** (a Safe multisend), in this order:
   - `removeUpdater(key)` for each key on the current registry, while the registry-era implementation can still revoke it. The keys are the registry's `UpdaterAdded(proxy, key)` logs not followed by an `UpdaterRemoved`; check each with `isUpdater(proxy, key)` there.
   - `upgradeToAndCall(newImpl, "")`. Slot 2 is left holding the old registry's address (`__DEPRECATED_oracle`) and is never read; slot 3 keeps any pausers.
   - `addUpdater(key)` for each updater, on the new implementation. The same key can stay: it is revoked on the registry and authorized on the instance.

   `removeUpdater` and `addUpdater` keep their names and selectors across the upgrade but act on different state: before it on the registry, after it on the instance. Their place in the batch decides which.
3. **Start the quote updater** once the batch has landed. Its preflight asks the target `isUpdater(signer)`, which the registry-era implementation does not answer (the registry's own is `isUpdater(address,address)`), so it refuses to start before the upgrade.
4. **Confirm landings** with the updater's per-block read-back (`latestQuote`, see `quote_updater_landings_total` in [manual.md](manual.md)). To settle a block, look for a successful receipt, in that block, of a transaction the updater signed for it.

## Next steps

The pairs quote with the pricing models the library ships. To tune their settings, change
them through the backoffice API. To change the pricing itself, write your own model or adjust the
example one: [pricing.md](pricing.md) covers what the shipped models do, how to write one,
and what the library gives you to do it.
