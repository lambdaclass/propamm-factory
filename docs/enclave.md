# Running inside an enclave

A quote updater normally keeps its keys, its config and its backoffice on the host it runs
on, so whoever gets root on that host has all three. `--enclave` runs the whole updater
inside an enclave instead: a compartment of the host's CPUs and memory that nothing on the
host, root included, can read or change. The host keeps running beside it and does three
things for it: carries its connections, stores what it asks to have stored, and starts it.

What that buys, against someone with root on the host:

- **The keys never leave the enclave.** Every secret is stored on the host encrypted by a
  key service that releases it only to an enclave running your image, as the platform
  proves it, and only under the name it was encrypted for. At boot the secrets are
  decrypted into the enclave, wrapped so they cross the host unreadable.
- **The config cannot be changed, and its secrets cannot be read.** The host stores it
  sealed (AES-256-GCM under a key only the enclave has). A changed byte fails the seal, and
  the run refuses to start. Every URL in a line that leaves for the host is cut to its scheme
  and host, so an RPC key in a URL's path does not ride out on an error message.
- **The backoffice cannot be used.** Inside an enclave it is served only with a
  `[backoffice]` in the enclave file: its own HTTPS, ending inside, and a Google sign-in
  checked inside on every API request. Its page is served from inside too, so the host
  cannot hand an operator a page that acts for them. A `backoffice_addr` without one is
  refused at startup.
- **The price streams cannot be forged or changed.** Every connection to a venue, a
  builder, the RPC node or the key service is TLS opened from inside and verified against
  the certificates in the image; the host only copies encrypted bytes. A plain `http://` or
  `ws://` endpoint is refused inside an enclave: at startup, and when the backoffice or a
  reload would add one. The host can still delay them (below).
- **The recorder's rows and its password stay between the run and the database.** Its
  connection to Postgres is TLS opened from inside too, checked the same way against the
  database's host name: `RECORD_DB_URL` must end in `sslmode=require`, and one that does
  not is refused at startup. The database needs a certificate the image trusts for that
  name (a public one, such as `tailscale cert` issues for a `ts.net` name).

What the host can still do:

- Stop the enclave or cut its connections (quoting stops).
- Restart it with an older sealed config it copied earlier. Only configs that ran reach it:
  a change is handed to the host once the run has taken it, never one it refused. But any
  of them will do, so a restart can undo every change made since that config: a pair halted
  through the backoffice or an `UpdaterHandle` quotes again, a removed pair comes back, a
  tightened setting loosens. The sealed config carries no version the enclave could check
  it against, and nothing in an AWS Nitro enclave outlives a restart to hold one. A stop
  that has to hold against the host is made on chain, where the host has no key: `pause`
  from a pauser (see [production.md](production.md), "Add pausers"), or the owner's
  `removeUpdater` or `removePair`. After any restart of the enclave, check the halts on the
  backoffice.
- Delay any connection it carries, while it watches the market itself. A venue's price is
  fresh while its frames keep arriving, and the run stamps each one on arrival: the host can
  hold a stream back for up to 30 seconds while the run goes on quoting the last price, or
  keep it running steadily behind, and trade against a quote it knows is stale. Only
  `max_source_lag_ms` sees a stream running behind, and only on a venue that stamps its
  frames with the exchange's time, which Binance's and MEXC's do not (see the
  [manual](manual.md), "Late venues"); nothing sees a stream held for less than 30 seconds.
  Inside an enclave, give every pair venues that stamp their frames, with
  `max_source_lag_ms` set, and `min_sources` of 2 or more, so a pair whose venues the host
  delays falls silent rather than quoting on Binance alone; and keep the spread wide enough
  for what the market moves in that time. The host can also hold back the newer quotes and
  withdrawals the run sends a builder, which leaves the slot's earlier quote standing for
  the rest of that slot.
- Read the log lines and the metrics. They say which pairs run and what they publish, and
  who changed what through the backoffice.
- Withhold the recorder's rows, by cutting its connection: the dashboards it feeds go
  stale, quoting does not notice. Whoever else can write to that database can still change
  what it holds, so the recorder's role there is still best kept to its own tables.

These hold only on a platform where root on the host really cannot reach into the enclave.
An AWS Nitro enclave is one. A confidential VM is not, for this purpose: it is protected from
the cloud provider, but root inside that VM sees everything in it.

## What differs between platforms

Two things, each chosen by `kind` in the enclave file and each a trait in the library
(`quote-updater/src/enclave/`), so another platform is one more implementation:

| | What it does | Shipped |
|---|---|---|
| `[link]` (`HostLink`) | How the run reaches its host, and whatever the platform needs for the run's other connections | `vsock`: the only channel an AWS Nitro enclave has, with the tunnels that stand in for a network (Linux only) |
| `[release]` (`SecretRelease`) | How the secrets the host hands in are decrypted, by a key service that releases them only to this program | `aws-nitro-kms`: AWS KMS against the Nitro attestation document (the library's `aws-nitro` feature) |

Everything else is the same on any platform: the boot message, the sealed config, the
secret lookup, the backoffice's sign-in, the TLS-only rule.

## How a run boots

```
quote-updater --config /run/quote-updater/config.toml --enclave /app/enclave.toml
```

1. The link sets up what it needs and waits for the host's boot helper, which sends one boot
   message: credentials for the key service, every secret as ciphertext, the sealed config,
   and the backoffice certificate.
2. The release decrypts the secrets. They become what every secret lookup reads: a pair's
   `key_env`, a pricer's secret, `ONDO_API_KEY`, `COINGECKO_API_KEY`, `RECORD_DB_URL` (with
   `sslmode=require`, see above), and the names the enclave file gives.
3. The config is opened onto `--config`, and the run proceeds as it does anywhere else.
4. From then on the same link carries every log line to the host, the sealed config to the
   host after every change the run takes (a halt, or a change the service accepted, in
   whole or in part; never one it rejected), and the host's reload and shutdown requests to
   the run. The link is accepted once. If the boot helper restarts, closes its end, or
   takes no frame for 5 seconds, the link is down for the rest of the run: the run goes on
   quoting, and a change made from then on (a halt included) is still applied, but NOT
   persisted to the host: the operator is told so in the backoffice's answer to that change
   (not on the log, which reaches the host over the same link), and the change is lost at
   the next restart. The enclave needs a restart to be
   reached again.

   The host does not acknowledge a config, so "persisted" means handed to the link while
   it was up. A change made in the moment before the helper fails, or in the 5 seconds
   before a helper that stopped reading is given up on, is answered as persisted and still
   lost with the link. After the helper fails, check the halts and recent changes on the
   backoffice once the enclave has restarted. A helper that stops reading stops receiving
   log lines too, which is the sign to watch for.

## The enclave file

Part of the image, so the host cannot change it. Holds no secret.
[`deploy/aws-nitro/enclave.example.toml`](../deploy/aws-nitro/enclave.example.toml) is a
complete one for AWS Nitro, with a forward for KMS, Binance, an RPC node, a builder and the
Google host the backoffice's sign-in needs; add one for every other host your config names,
the recorder's database (`RECORD_DB_URL`) included.

```toml
[link]
kind = "vsock"
port = 5000

[[link.forward]]               # outbound: a loopback address inside, to a vsock port on the host
listen = "127.0.0.2:443"
cid    = 3
port   = 8001

[[link.accept]]                # inbound: a vsock port, to an address inside
port = 8088
to   = "127.0.0.1:8088"

[release]
kind     = "aws-nitro-kms"
region   = "eu-west-1"
key_id   = "arn:aws:kms:eu-west-1:111122223333:key/…"   # the key's full ARN
endpoint = "https://kms.eu-west-1.amazonaws.com"

[backoffice]
key_secret = "BACKOFFICE_TLS_KEY"     # the secret holding the certificate's private key
hosts      = ["backoffice.example.com"]
google = { client_id = "….apps.googleusercontent.com", allowed_domains = ["example.com"] }
```

## The boot helper's protocol

The host side is yours to write; this is all it needs, on any platform. Frames in both
directions are a 4-byte big-endian length followed by JSON, at most 8 MiB: the run cuts a
log line to 64 KiB, and a change whose sealed config would not fit is applied but answered
as not persisted.

The host sends, once, on connecting:

```json
{
  "kind": "boot",
  "credentials": { "access_key_id": "…", "secret_access_key": "…", "session_token": "…" },
  "secrets": { "CONFIG_SEAL_KEY": "<base64 ciphertext>", "UPDATER_KEY_WETH_USDC": "<…>" },
  "config": "<base64 sealed config>",
  "backoffice_certificate": "-----BEGIN CERTIFICATE-----\n…"
}
```

- `credentials`: what the release's key service is called with, by name. For
  `aws-nitro-kms`, the instance role's temporary credentials from the instance metadata
  service. Used once, at boot.
- `secrets`: each value as the key service encrypted it, with the secret's name as its
  encryption context (below). `CONFIG_SEAL_KEY` is required. A ciphertext sent under a name
  other than the one it was encrypted for, or under another key, is refused by KMS and the
  boot fails.
- `config`: the last sealed config the enclave sent back. For the very first boot, seal the
  config yourself (below).
- `backoffice_certificate`: the PEM chain, when the enclave file has a `[backoffice]`.

The enclave answers `{"kind":"ready","secrets":[…names…]}`, or
`{"kind":"failed","message":"…"}` and exits. Afterwards it sends
`{"kind":"log","stream":"stdout","line":"…"}` for every operator line and
`{"kind":"config","sealed":"…"}` after every change the run takes, which the helper writes
over the stored config; nothing is answered to it. The helper must keep reading: a frame it
has not taken in 5 seconds takes the link down for the rest of the run. The helper may send
`{"kind":"shutdown"}` (withdraw every quote and exit), and `{"kind":"reload"}`, which, like
`systemctl reload` elsewhere, is only logged as ignored: the config is read once, at start.
A boot message the run cannot parse is answered `failed`, saying why. A message the run does not know is
logged and skipped. Every URL in a `log` or `failed` line is cut to its scheme and host.

## The first sealed config

The enclave seals every config it saves, but the first one has to be sealed by whoever
creates the sealing key, once, before that key is encrypted for the key service. Do this,
and every other `aws kms encrypt`, off the host, with credentials the host never sees (see
the key policy below):

```bash
export CONFIG_SEAL_KEY=$(openssl rand -hex 32)
cargo run -p quote-updater --example seal_config -- config.toml > config.sealed
printf '%s' "$CONFIG_SEAL_KEY" | aws kms encrypt --key-id <key ARN> \
  --encryption-context secret=CONFIG_SEAL_KEY --plaintext fileb:///dev/stdin \
  --query CiphertextBlob --output text > CONFIG_SEAL_KEY.b64
unset CONFIG_SEAL_KEY
```

`seal_config` refuses a config that does not parse, and says why there, where it is safe
to: inside the enclave a parse error goes to the host's log, which is told only where it
is, never the line, since that line can hold a builder's API key. A secret that ever
showed in a log the host keeps is to be taken as read: rotate it.

Every other secret the same way, its own name as the context
(`--encryption-context secret=UPDATER_KEY_WETH_USDC` for `UPDATER_KEY_WETH_USDC`).

Put the secrets the config would otherwise read from the environment (the RPC URL, builder
API keys) in the config itself: inside an enclave it is sealed.

## The backoffice

Inside an enclave the backoffice is the same API as anywhere else (see the
[manual](manual.md), "The backoffice"), with its HTTPS, its sign-in and the names it answers
to set by `[backoffice]` in the enclave file, which is part of the image, rather than by
flags. The flags that set them outside an enclave (`--backoffice-tls-cert` and `-key`,
`--backoffice-google-client-id`, `--backoffice-allow-domain` and `-email`,
`--backoffice-host`, and `[settings] backoffice_hosts`) are refused inside one.

- **HTTPS** with the certificate the host hands in and the private key the release
  decrypts, the secret `key_secret` names. Both are written beside the config, in the
  enclave's own memory, and served from there; the two must match, or the run does not
  start.
- **Google sign-in** for the OAuth client `client_id`. It lets in an account Google says one
  of `allowed_domains` administers, or an address in `allowed_accounts`; at least one of the
  two must be set. Every API request carries the account's ID token, checked inside against
  Google's published keys (fetched through a tunnel to `www.googleapis.com`) for its
  audience, issuer and expiry. There is no client secret and no redirect URL: register the
  backoffice's `https://` origin under the OAuth client's "Authorized JavaScript origins".
- **The names it answers to**: `hosts`, at least the one its certificate is for. A request
  addressed to any other name is refused, the page's included.
- **The page** comes from the image: run with `--backoffice-ui` pointing at the front end
  built into it, as `deploy/aws-nitro/` does. The page holds the operator's token and acts
  with it, so whoever serves the page can act as the operator. Served by anything on the
  host, a reverse proxy say, that would be the host. Served from inside, the page and the API
  are also one origin, with nothing to list for CORS.
- Every change is logged with the account that made it.

The certificate is handed in at boot rather than built into the image so a renewal needs
no new image. That costs nothing in security: only the private key proves the page is
yours, and only the enclave has it.

What does matter is who else can get a certificate for the backoffice's name. Whoever
controls the host controls what answers at that name, and with a valid certificate of their
own they could serve a page of their own at that name, have Google hand it an operator's
ID token, and use it against the backoffice until it expires (an hour). A name whose
certificates the host can obtain by itself (a tailnet name, or a domain validated over HTTP
at that host) allows that. Use a domain whose certificates can only be issued through DNS
validation (a CAA record with `validationmethods=dns-01`), with the DNS credentials kept off
the host, and the DNS record not proxied by a CDN, which would end the TLS before the
enclave.

## AWS Nitro

What `kind = "vsock"` and `kind = "aws-nitro-kms"` need around them.

### The key policy

The whole policy: `kms:Decrypt` for the instance role, only with an attestation document
from an image signed with your certificate (PCR8); encryption for a principal the host never sees; key
administration for another; and nothing else.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "Administer the key but never use it",
      "Effect": "Allow",
      "Principal": { "AWS": "arn:aws:iam::<account>:role/<key admin role>" },
      "Action": [
        "kms:Create*", "kms:Describe*", "kms:Enable*", "kms:List*", "kms:Put*",
        "kms:Update*", "kms:Revoke*", "kms:Disable*", "kms:Get*", "kms:Delete*",
        "kms:TagResource", "kms:UntagResource",
        "kms:ScheduleKeyDeletion", "kms:CancelKeyDeletion"
      ],
      "Resource": "*"
    },
    {
      "Sid": "Encrypt the secrets off the host",
      "Effect": "Allow",
      "Principal": { "AWS": "arn:aws:iam::<account>:role/<secrets encryptor role>" },
      "Action": "kms:Encrypt",
      "Resource": "*"
    },
    {
      "Sid": "Release the secrets to the enclave only",
      "Effect": "Allow",
      "Principal": { "AWS": "arn:aws:iam::<account>:role/<instance role>" },
      "Action": "kms:Decrypt",
      "Resource": "*",
      "Condition": { "StringEqualsIgnoreCase": { "kms:RecipientAttestation:PCR8": "<hash>" } }
    },
    {
      "Sid": "The instance role never makes a ciphertext",
      "Effect": "Deny",
      "Principal": { "AWS": "arn:aws:iam::<account>:role/<instance role>" },
      "Action": ["kms:Encrypt", "kms:ReEncrypt*", "kms:GenerateDataKey*"],
      "Resource": "*"
    }
  ]
}
```

There is deliberately no `"Principal": { "AWS": "arn:aws:iam::<account>:root" }` statement
(the "Enable IAM User Permissions" one the console adds by default). It hands the key to
IAM: any identity policy in the account could then grant `kms:Decrypt` without the
attestation condition, to the instance role or to anyone else. Without it, only this policy
decides, which also means the key admin role is the only way back in: keep it, and the
encryptor role, out of the host's reach. KMS refuses a policy that would lock out the
principal setting it, so set it as the key admin role.

The host has the instance role's credentials, and hands them in at boot. Anything they can
do, the host can do without the enclave:

- Encrypt under this key, and the host could encrypt a sealing key of its own, seal a
  config of its choosing under it, and boot your image on it with your real updater keys.
  So no principal the host can reach may encrypt under the key: encrypt the secrets
  elsewhere, with credentials that never touch the host.
- Decrypt without the attestation condition, and the host decrypts the secrets itself. No
  other statement may grant `kms:Decrypt` to the role, and with no account statement no IAM
  policy can.
- Decrypt with any key (`kms:Decrypt` on `*` in the role's IAM policy). The enclave
  names `key_id` on every decrypt, so a ciphertext under the host's own key is refused,
  but keep the role's permissions to this key anyway.

PCR8 is the hash of the certificate the image is signed with (`nitro-cli build-enclave
--signing-certificate`), so every image signed with it gets the keys and a release needs no
policy change; whoever holds that certificate's key decides what runs. PCR0 pins one exact
image instead, so every release needs the policy updated to its new hash.

### The tunnels

Each `[[link.forward]]` stands in for one host the updater connects to. The image's hosts
file points that host's name at the loopback address the forward listens on, so the updater
dials the name as usual and TLS is checked against the name, end to end through the tunnel.
On the host, one `vsock-proxy` per destination, each allowed in
`/etc/nitro_enclaves/vsock-proxy.yaml`:

```
vsock-proxy 8001 kms.eu-west-1.amazonaws.com 443
vsock-proxy 8002 stream.binance.com 9443
vsock-proxy 8003 eth-mainnet.g.alchemy.com 443
vsock-proxy 8004 eu.rpc.titanbuilder.xyz 443
vsock-proxy 8005 www.googleapis.com 443
```

The recorder's database takes one as well when `RECORD_DB_URL` is set: a forward, a hosts
line pointing the database's name at it (the name its certificate is for, since
`sslmode=require` checks it), and `vsock-proxy 8006 <database host> 5432`.

So does each exchange the backoffice's lookup (`GET /api/lookup`) asks for its markets:
the REST APIs of Binance, Coinbase, Kraken, OKX, Bybit, KuCoin, Bitget, Gate and MEXC
(`api.binance.com`, `api.exchange.coinbase.com`, `api.kraken.com`, `www.okx.com`,
`api.bybit.com`, `api.kucoin.com`, `api.bitget.com`, `api.gateio.ws`, `api.mexc.com`, all
on 443), whatever the pairs read. Without a forward and a hosts line, an exchange answers
the lookup as unreachable and its symbols are typed by hand; the example enclave file and
hosts file carry them commented out. A venue's live price in the backoffice's preview comes
from its stream endpoint, which needs a forward too.

Every tunnelled connection holds file descriptors inside the enclave; the image's
entrypoint raises the limit to the hard one, and the enclave holds at most 144 connections
at once on each inbound tunnel, the backoffice's included; past that they wait on the host.
A backoffice connection gets 10 seconds for its TLS handshake, and nothing after it: a
connection that completes the handshake and then sends nothing, before any sign-in, keeps
its slot for as long as its client keeps it open, so 144 of them, from anywhere that reaches
the port, lock the backoffice out until they close. So whatever accepts the backoffice's
connections on the host (the proxy in front of its vsock port, and the metrics port's
likewise) should both limit connections and their rate per source address, so one address
cannot take every slot, and close a connection that sends nothing for a while (a minute or
two: an open preview sends twice a second; HAProxy's `timeout client`, nginx's stream
`proxy_timeout`), so many addresses cannot either. A limit per address alone does not stop
the second.

### The image

[`deploy/aws-nitro/Dockerfile`](../deploy/aws-nitro/Dockerfile) builds `example/` with its
`aws-nitro` feature, every crate pinned by `example/Cargo.lock`, and the backoffice's front end
(`backoffice-ui/`, every package pinned by its `pnpm-lock.yaml`), which the entrypoint serves
with `--backoffice-ui`. It packages them with your enclave file and hosts file, from
`deploy/aws-nitro/local/` (gitignored) unless `--build-arg ENCLAVE_DIR=<dir>` names another:

```bash
mkdir -p deploy/aws-nitro/local
cp deploy/aws-nitro/enclave.example.toml deploy/aws-nitro/local/enclave.toml
cp deploy/aws-nitro/hosts.example deploy/aws-nitro/local/hosts
# edit both for your key, hosts and backoffice, then:
docker build -f deploy/aws-nitro/Dockerfile -t quote-updater-enclave .
nitro-cli build-enclave --docker-uri quote-updater-enclave:latest --output-file quote-updater.eif \
  --signing-certificate cert.pem --private-key key.pem
nitro-cli run-enclave --eif-path quote-updater.eif --cpu-count 2 --memory 2048 --enclave-cid 16
```

`build-enclave` prints the measurements; PCR8 is what the key policy pins. Then the host's
boot helper connects to `16:<port>`. The base images and the Debian packages are not
pinned, so two builds of one commit can measure differently: pin them by digest before
relying on PCR0.

## Another platform

Implement `SecretRelease` (the platform's attested key release) and, if its connection to the
host is not a vsock, `HostLink`; add a `kind` for each in `enclave/mod.rs`. The boot message,
the sealing, the secrets, the backoffice and the TLS rule need no change.
