# propamm-factory

Deploy your own PropAMM in a single command.

## Overview

A PropAMM is an on-chain market maker that does not rely on a passive inventory curve; instead the maker streams signed quote updates to the builder, ensuring prices are updated in real-time. For a more thorough introduction, see [here](https://docs.titanbuilder.xyz/propamms#overview).

At a high level, a PropAMM is two things:

- A smart contract, which knows your pairs and fills trades at the published price.
- An off-chain service that continuosly streams quotes for those pairs to every builder. This service we call the `quote-updater`.

This repo provides the tools to build these two things, and a set of examples and the necessary infra surrounding it to deploy on ethereum mainnet.

## Deploying to production

See [docs/production.md](docs/production.md): deploying the PropAMM contract through the mainnet factory, setting up the signer and vault wallets, and running the quote updater on a server.

## Running it locally

```bash
make install-nix   # once, if you don't have nix
make quickstart
make local-down    # tear it all down when you're done
```

This starts a local chain with anvil, deploys the factory and a PropAMM with a `USDC/USDT` pair, builds `example/`, and starts quoting that pair using Binance's live price as the mid.

The backoffice, a JSON API for managing pairs and builders, is at http://localhost:8088/api/
([docs/manual.md](docs/manual.md), "The backoffice", lists its routes). For pages to drive it
from, run `make backoffice-ui` in another terminal (it needs [pnpm](https://pnpm.io)) and open
http://127.0.0.1:8090 ([backoffice-ui/](backoffice-ui/README.md)). You can also run

```
make swap
```

to do trades agains the PropAMM.

There's also a Grafana dashboard at http://localhost:3000 with the updater's dashboard (quoting, landings, feeds,
builders, signer balance).

## Documentation

- [Deep dive into the internals](docs/components.md)
- [Running inside an enclave (AWS Nitro shipped), so root on the host cannot take the keys or change the config](docs/enclave.md)
- [Pricing models: the shipped ones, and writing your own](docs/pricing.md)
- [Tokenized stocks: Ondo's pairs, and adding an issuer](docs/stocks.md)

## Audits

[FuzzingLabs](https://fuzzinglabs.com) audited the contracts in October 2026 and then reviewed the fixes.

1. [Security audit report](docs/audits/2026-11-fuzzinglabs/2026-11-03-audit.pdf) (3 November 2026, commit `9732374`)
2. [Our response to the audit](docs/audits/2026-11-fuzzinglabs/2026-11-17-response.pdf) (17 November 2026)
3. [Fix review report](docs/audits/2026-11-fuzzinglabs/2026-11-24-fix-review.pdf) (24 November 2026, commit `ddaecc1`)
