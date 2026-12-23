//! Pusher configuration, from two TOML files: the pair config (`pairs.toml`), parsed
//! into the lanes, price sources and updater keys the pusher quotes, and — in builder
//! mode — the builder config (`builders.toml`), the maker endpoints every update is
//! streamed to. The pair config holds no secrets (a pair names the environment variable
//! carrying its key, and resolution happens separately; see `resolve_keys`); the builder
//! config holds live API keys and is gitignored.

use std::{collections::HashSet, fs, path::Path, time::Duration};

use ethrex_common::{Address, U256, utils::keccak};
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use eyre::{Result, WrapErr, bail, ensure, eyre};
use secp256k1::SecretKey;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    breaker::{BreakerConfig, WindowConfig, percent},
    feed::{format_scaled, parse_decimal_scaled},
    retail::RetailDelta,
    size_table::{SizeCharges, SizeTable},
    venue::VenueId,
};

/// Squaring the price scale during inversion must fit a uint256: 10^(2d) < 2^256.
const MAX_INVERTED_PRICE_DECIMALS: u32 = 38;

/// The largest window a pair may configure, in blocks — a day at `BLOCK_TIME_SECS`.
///
/// Not a memory limit so much as a typo limit: the buffer is one bucket a second, so even
/// this ceiling is single-digit megabytes. What it catches is an extra digit, which would
/// otherwise arm a guard measuring over days and looking like it measured over hours.
pub const MAX_BREAKER_WINDOW_BLOCKS: u64 = 7200;

/// The config file as written on disk, and the pusher's configuration while it runs (see
/// `state.rs`). `Serialize` too, because every change is written back to the file from
/// this: one type for both directions, so a field the writer forgot fails to compile
/// rather than vanishing from someone's config.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    pub target: String,
    /// Read by `parse_file_settings`, not here: `price_decimals` is one of these and the
    /// pairs cannot be parsed until it is known. Declared so `deny_unknown_fields` accepts
    /// the table.
    #[serde(default, skip_serializing_if = "FileSettings::is_empty")]
    pub settings: FileSettings,
    pub pairs: Vec<RawPair>,
    /// The builders to quote, previously their own `builders.toml`. Empty is allowed here
    /// and rejected later, but only in builder mode: node mode quotes to nobody.
    #[serde(default, rename = "builder", skip_serializing_if = "Vec::is_empty")]
    pub builders: Vec<BuilderConfig>,
}

/// Everything that used to be an environment variable and is not a key. Each mirrors a CLI
/// flag, and a flag or variable that was actually given wins over the file.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileSettings {
    /// `builder` or `node`; see `--mode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc_ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_decimals: Option<u32>,
    /// The Binance endpoint; the older spelling of `endpoints.binance`, kept because
    /// existing files and the `--binance-ws` flag use it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binance_ws: Option<String>,
    /// Per-venue endpoint overrides, `[settings.endpoints]`, keyed by venue name: for a
    /// mock, or a regional endpoint such as binance.us. Unlisted venues use their default.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub endpoints: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requote_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_cross_region: Option<bool>,
    /// Publish each update with its signing instant (UNIX ns) in its `meta`; see
    /// `--quote-id`. Off unless set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_id: Option<bool>,
    /// Where the backoffice listens, e.g. `100.x.y.z:8088`. Unset disables it, which is the
    /// default: a service that listens on nothing is the one that cannot be reached wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backoffice_addr: Option<String>,
    /// The names the backoffice answers to besides an IP address and `localhost`, which it
    /// always does: its tailnet name, or a reverse proxy's (`--backoffice-host`). A request
    /// addressed to any other name is refused; see `backoffice::guard`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backoffice_hosts: Vec<String>,
}

impl FileSettings {
    /// So the writer can leave the table out rather than emit an empty `[settings]` header.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A serde round-trip cannot keep comments, so a rewritten file says where they went.
const WRITTEN_HEADER: &str = "\
# The pusher's configuration. Read once, when the pusher starts; after that its pairs and
# builders are changed through the backoffice API, which rewrites this file in full on every
# change. That is why it carries no comments: see quote-updater/config.example.toml for what
# every key means. A hand edit here takes effect at the next start. Until then, a change made
# through the API keeps `target` and the settings table as you left them, but rewrites the
# pairs and builders from what is running.
#
# It holds the builder API keys, so it stays mode 0600.
";

/// Reads the file exactly as written, for a caller that is about to change one entry.
pub fn load_raw(path: &Path) -> Result<RawConfig> {
    let text = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("failed to read config {}", path.display()))?;
    parse_raw(&text).wrap_err_with(|| format!("invalid config {}", path.display()))
}

/// Renders a config back to TOML, header and all.
pub fn render_raw(config: &RawConfig) -> Result<String> {
    let body = toml::to_string_pretty(config).wrap_err("failed to render the config as TOML")?;
    Ok(format!("{WRITTEN_HEADER}\n{body}"))
}

/// Whether a committed config was handed to wherever it is kept between runs ([`persist`]).
/// Outside an enclave the file is all there is, so it always was. Inside one the host keeps
/// the sealed copy the next boot starts from, and a config it could not be handed (the link
/// is down) is applied but lasts only until the restart.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Persisted {
    /// The file is the only copy (outside an enclave), or, inside one, the sealed config
    /// was handed to the link to the host while the link was up. The host does not
    /// acknowledge it: a save made just before the link fails, or while the host has stopped
    /// reading, can still be lost (docs/enclave.md, "How a run boots").
    Yes,
    /// Written and applied here, but not handed to the host.
    NotToTheHost,
}

/// What an operator is told after a change [`Persisted::NotToTheHost`]: it stands, and will
/// not survive a restart.
pub const NOT_PERSISTED: &str = "Applied, but NOT persisted to the host: the link to the host \
                                 is down, so this change will be lost at the next restart of \
                                 the enclave.";

/// Hands the config at `path`, as it now is, to wherever it is kept between runs: nothing to
/// do outside an enclave, where the file is that place; inside one, sealed to the host
/// ([`crate::enclave::Host::config_written`]). Called once a change is committed (a halt, or
/// a change the service accepted, in whole or in part), never for a candidate the service
/// may still refuse or for a file put back, so the host only ever holds configs that ran.
/// Never a refusal: a change has to take effect even with the host gone.
pub(crate) fn persist(path: &Path) -> Persisted {
    #[cfg(test)]
    if let Some(persisted) = test_host::persist(path) {
        return persisted;
    }
    match crate::enclave::host() {
        Some(host) if !host.config_written(path) => Persisted::NotToTheHost,
        _ => Persisted::Yes,
    }
}

/// A stand-in for the host, for the tests of what a change answers inside an enclave: no test
/// process can raise [`crate::enclave::active`]. Keyed by the config's path, so tests running
/// side by side each have their own.
#[cfg(test)]
pub(crate) mod test_host {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use super::Persisted;

    struct Host {
        up: bool,
        handed: Vec<Vec<u8>>,
    }

    static HOSTS: Mutex<BTreeMap<PathBuf, Host>> = Mutex::new(BTreeMap::new());

    /// Puts a host behind `path`, its link up or down.
    pub(crate) fn attach(path: &Path, up: bool) {
        HOSTS.lock().unwrap().insert(
            path.to_owned(),
            Host {
                up,
                handed: Vec::new(),
            },
        );
    }

    /// Every config the host behind `path` was handed, in order.
    pub(crate) fn handed(path: &Path) -> Vec<Vec<u8>> {
        HOSTS.lock().unwrap()[path].handed.clone()
    }

    pub(super) fn persist(path: &Path) -> Option<Persisted> {
        let mut hosts = HOSTS.lock().unwrap();
        let host = hosts.get_mut(path)?;
        if !host.up {
            return Some(Persisted::NotToTheHost);
        }
        host.handed.push(std::fs::read(path).unwrap());
        Some(Persisted::Yes)
    }
}

impl Persisted {
    /// [`NOT_PERSISTED`], when there is something to warn of.
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Persisted::Yes => None,
            Persisted::NotToTheHost => Some(NOT_PERSISTED),
        }
    }
}

/// Write-then-rename into the same directory, so a reload racing this sees the whole old
/// file or the whole new one. 0600 throughout: it holds the builder API keys.
pub fn write_raw_atomically(path: &Path, config: &RawConfig) -> Result<()> {
    let rendered = render_raw(config)?;

    // A round-trip failure here would leave a file the loader cannot read. Cheap to catch
    // now, expensive at the next reload.
    parse_file_settings(&rendered).wrap_err("the rendered config does not parse back")?;
    write_bytes_atomically(path, rendered.as_bytes())
}

/// [`write_raw_atomically`] for bytes already rendered: how a rejected change puts back the
/// file it replaced, exactly as it was. Every config write goes through here: a temporary
/// file and a rename, readable by this process only. The file only: handing it to the host,
/// inside an enclave, is [`persist`]'s, once what was written is committed.
pub(crate) fn write_bytes_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.toml".to_owned())
    ));

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut file = options
            .open(&tmp)
            .wrap_err_with(|| format!("failed to open {}", tmp.display()))?;
        file.write_all(bytes)
            .wrap_err_with(|| format!("failed to write {}", tmp.display()))?;
        // Before the rename: otherwise a crash could leave an empty file at the real path.
        file.sync_all()
            .wrap_err_with(|| format!("failed to flush {}", tmp.display()))?;
    }
    // On the temporary file, before the rename, which keeps it: a leftover one from an
    // earlier run is reopened with its own mode, and a chmod after the rename could fail
    // with the file already replaced, breaking the promise above.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
            .wrap_err_with(|| format!("failed to chmod 600 {}", tmp.display()))?;
    }
    fs::rename(&tmp, path).wrap_err_with(|| {
        format!(
            "failed to replace {} with {}",
            path.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

/// Reads just the `[settings]` table. Separate from `parse_config` because
/// `price_decimals` is one of these and every pair is parsed at that scale.
pub fn parse_file_settings(toml_text: &str) -> Result<FileSettings> {
    #[derive(Deserialize, Default)]
    struct Probe {
        #[serde(default)]
        settings: FileSettings,
    }
    let probe: Probe = toml::from_str(toml_text)
        .map_err(|err| eyre!("could not parse TOML: {}", toml_error_text(&err, toml_text)))?;
    Ok(probe.settings)
}

/// A TOML parse error as text. toml's own quotes the line of the source the error is on,
/// which is what an operator wants on their own terminal; inside an enclave the text goes to
/// the host, and that line can be a builder's `api_key`, so there it is cut to where the
/// error is and what it says.
pub fn toml_error_text(err: &toml::de::Error, toml_text: &str) -> String {
    describe_toml_error(err, toml_text, !crate::enclave::active())
}

/// [`toml_error_text`], with whether to quote the source given: what the tests drive.
fn describe_toml_error(err: &toml::de::Error, toml_text: &str, quote_source: bool) -> String {
    if quote_source {
        return err.to_string();
    }
    let message = err.message().trim_end();
    match err.span() {
        Some(span) => {
            let before = toml_text.get(..span.start).unwrap_or(toml_text);
            let line = before.matches('\n').count() + 1;
            let column = before
                .rsplit_once('\n')
                .map_or(before, |(_, last)| last)
                .chars()
                .count()
                + 1;
            format!("at line {line}, column {column}: {message}")
        }
        None => message.to_owned(),
    }
}

/// One `[[pairs]]` stanza, as written. See `RawConfig` for why this is serializable.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RawPair {
    pub tokens: Vec<String>,
    pub key_env: String,
    /// One Binance market, weight 1. The short form of a single-entry `sources`; the two
    /// keys are exclusive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// The venues this pair's mid is averaged over. See [`Feeds`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<RawSource>,
    /// How many of `sources` must have a fresh price for the pair to publish. Default 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_sources: Option<String>,
    /// How late, in milliseconds, a venue's prices may arrive behind the exchange's own
    /// timestamp before the venue is left out of the average. See [`SourceChecks`]. Blank:
    /// no such check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_source_lag_ms: Option<String>,
    /// How far the pair's venues may disagree before its quote is withdrawn, as a fraction
    /// of the mid (0.001 = 0.1%). See [`SourceChecks`]. Blank: the default limit, which
    /// follows the spread the pair publishes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_source_divergence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_mid: Option<String>,
    /// The half-spread retail flow pays in place of `delta`, as a fraction of the mid:
    /// `"0.0002"`. See [`RetailDelta`]. Blank: retail pays `delta` like everyone else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retail_delta: Option<String>,
    /// What a fill pays on top of `delta` for its size, as rows `percent:bps` of the vault:
    /// `"10:0, 30:2, rest:5"`. See [`SizeCharges`]. Blank: the contract's own fixed impact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_charges: Option<String>,
    /// The same, for takers selling the pair's base only, in place of `size_charges` on that
    /// side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_charges_selling_base: Option<String>,
    /// The same, for takers buying the pair's base only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_charges_buying_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_deviation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_deviation_window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_deviation_window_blocks: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_symbol_mismatch: bool,
    /// Kept in the file with all its settings but not quoting: the pusher treats a halted
    /// pair as if it were absent, so halting it withdraws its quote at every builder the way
    /// removing it would. It stays halted across reloads and restarts until the flag is
    /// cleared. Parsed and validated like any other pair, so resuming one cannot surprise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub halted: bool,
    /// Why, when a binary's `UpdaterHandle::halt` set the flag: the backoffice API shows it
    /// and the reload logs it when it stops the lane. Cleared with the flag by a resume. The
    /// quoting never acts on it; the backoffice does, once: its `POST /api/reload` leaves a
    /// halt with a reason for that pair's own resume, so a kill switch outlives the bulk
    /// restart. One written by hand beside `halted = true` makes that halt as sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_reason: Option<String>,
    /// The pair's pricing stanza: `kind` names a pricing kind the binary registered
    /// (`fixed`, `feed`, `volatile`, or its own), and the rest is that kind's own config.
    /// Kept as the table it was written as, so the backoffice's round-trip preserves a stanza
    /// it has no form for, and reload compares it as written. A table, so the serializer
    /// writes it after the pair's plain keys.
    pub pricing: toml::Table,
    /// The pair's registered guards, `[[pairs.guards]]` stanzas in file order: each names a
    /// `kind` the binary registered and carries that kind's own config. Kept as written for
    /// the same reasons `pricing` is. An array of tables, so last of all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<toml::Table>,
}

/// One entry of a pair's `sources`, as written.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawSource {
    pub venue: String,
    pub symbol: String,
    /// A positive decimal; blank is 1. Relative to the other entries' weights, so `2` and
    /// `1` mean the same as `0.667` and `0.333`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<String>,
}

/// Weights are relative, so their scale cancels out of the average; six decimals is more
/// resolution than anyone tunes a weight to, and keeps `weight × mid` far inside a uint256
/// at 18 price decimals.
pub const WEIGHT_DECIMALS: u32 = 6;

/// The largest weight a source may carry. Relative weights never need more than this
/// range, and without a ceiling a weight like 1e70 parses, overflows `weight × mid` on
/// every tick, and the pair silently never publishes.
pub const MAX_WEIGHT: u64 = 1_000_000;

/// One venue's market that a pair's mid is read from, with its share of the average.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub venue: VenueId,
    pub symbol: String,
    /// Scaled by 10^[`WEIGHT_DECIMALS`].
    pub weight: U256,
}

/// Where a streamed pair's mid comes from: one or more venues, averaged by weight over the
/// ones with a fresh price, published only while at least `min_sources` of them have one.
///
/// A single Binance source with weight 1 is exactly what a `symbol` pair was before
/// `sources` existed, and is what the `symbol` key still means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feeds {
    pub sources: Vec<Source>,
    pub min_sources: usize,
    /// The late-venue check, off unless the stanza sets it, and the limit on how far the
    /// venues may disagree, the default one unless the stanza sets it.
    pub checks: SourceChecks,
}

/// The largest `max_source_lag_ms`. A guard against the unit, not a bound the feed needs:
/// a backlogged venue keeps delivering frames, so the silence rule never drops it and any
/// limit would act, but a lane willing to average prices half a minute old has not set a
/// lateness limit, it has written seconds (or microseconds) where milliseconds go.
pub const MAX_SOURCE_LAG_MS: u64 = 30_000;

/// How late a venue's price may arrive behind the exchange's own stamp before the
/// composite leaves that venue out of the average: `max_source_lag_ms`, as a duration.
///
/// Off by default, and a pair that leaves it unset quotes exactly as before. Set, a venue
/// whose latest price frame arrived more than this behind its stamp (over the venue's
/// usual lag, see `feed::LagFloor`) is not fresh, like one that has gone silent, until a
/// prompt frame arrives; the pair's `min_sources` then says whether it still publishes.
/// A venue whose frames carry no stamp cannot be judged and is never left out for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceChecks {
    /// `max_source_lag_ms`.
    pub max_lag: Option<std::time::Duration>,
    /// `max_source_divergence`, scaled by `10^price_decimals`: the most the pair's primary
    /// venue may sit from any other fresh one before the quote is withdrawn. On for every
    /// pair with two or more venues, whether or not this is set: `None` is the default
    /// limit, a multiple of the half-spread the pair publishes (`pricing::agreement`).
    pub max_divergence: Option<U256>,
}

impl Feeds {
    /// What a `symbol = "..."` stanza means: one Binance market, weight 1.
    pub fn single_binance(symbol: &str) -> Self {
        Self {
            sources: vec![Source {
                venue: VenueId::Binance,
                symbol: symbol.to_owned(),
                weight: U256::exp10(WEIGHT_DECIMALS as usize),
            }],
            min_sources: 1,
            checks: SourceChecks::default(),
        }
    }

    /// How many sources quote one price with no book behind it ([`VenueId::quotes_a_book`]):
    /// what [`crate::pricing::PairShape::mid_only_sources`] tells a pricer.
    pub fn mid_only_sources(&self) -> usize {
        self.sources
            .iter()
            .filter(|source| !source.venue.quotes_a_book())
            .count()
    }

    /// The one-line description the report and the backoffice print: `binance:ETHUSDC`, or
    /// `binance:ETHUSDC ×2 + coinbase:ETH-USD ×1` when there is more than one.
    pub fn describe(&self) -> String {
        if let [only] = self.sources.as_slice() {
            return format!("{}:{}", only.venue, only.symbol);
        }
        let parts: Vec<String> = self
            .sources
            .iter()
            .map(|s| {
                format!(
                    "{}:{} ×{}",
                    s.venue,
                    s.symbol,
                    format_scaled(s.weight, WEIGHT_DECIMALS)
                )
            })
            .collect();
        let mut text = parts.join(" + ");
        if self.min_sources > 1 {
            text.push_str(&format!(" (min {})", self.min_sources));
        }
        text
    }

    /// What identifies the market these sources describe, weights aside: the key a
    /// volatile pair's σ history is shared under, so two pairs (or two generations of one)
    /// reading the same venues pool their samples. Order-independent and case-insensitive
    /// in the symbol, the way venues themselves are.
    pub fn history_key(&self) -> String {
        let mut keys: Vec<String> = self
            .sources
            .iter()
            .map(|s| format!("{}:{}", s.venue, s.symbol.to_uppercase()))
            .collect();
        keys.sort();
        keys.join("+")
    }
}

/// Bounds a pair's published mid must fall inside: the guard against a feed that has gone
/// wrong, or an orientation that came out backwards. A mid outside the band is refused
/// rather than published, which withdraws the quote instead of letting fills be priced
/// from a number nobody vouched for.
///
/// Per pair rather than per process, because the magnitudes are not comparable: one band
/// covering both ETHUSDC (~4000) and USDCUSDT (~1) would have to be so wide it bounds
/// nothing. Declared in **lane** orientation — the number the lane publishes, which is what
/// `--check`'s mid column prints — so the band can be read straight off that report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MidBand {
    pub min: Option<U256>,
    pub max: Option<U256>,
}

impl MidBand {
    /// Whether this band constrains anything at all, for the warning a pair with no bounds
    /// earns: nothing being set is the default, and silence would make it invisible.
    pub fn is_unset(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    pub fn check(&self, mid: U256) -> Result<(), crate::update::Unusable> {
        use crate::update::{Unusable, UnusableKind};
        if let Some(min) = self.min
            && mid < min
        {
            return Err(Unusable::new(
                UnusableKind::OutOfBand,
                format!("mid {mid} is below this pair's min_mid {min}; refusing to publish it"),
            ));
        }
        if let Some(max) = self.max
            && mid > max
        {
            return Err(Unusable::new(
                UnusableKind::OutOfBand,
                format!("mid {mid} is above this pair's max_mid {max}; refusing to publish it"),
            ));
        }
        Ok(())
    }

    /// The same bounds on the pair's market: the composite mid, in lane orientation and at
    /// the published mid's scale. Judged after [`Self::check`] for a pair that streams, so a
    /// kind whose mid does not follow the market (a `fixed` price) still stops when the
    /// market leaves the band. Without it a fixed stable pair's band judged only the fixed
    /// number, and the pair sold at par through a depeg.
    pub fn check_market(&self, market_mid: U256) -> Result<(), crate::update::Unusable> {
        use crate::update::{Unusable, UnusableKind};
        if let Some(min) = self.min
            && market_mid < min
        {
            return Err(Unusable::new(
                UnusableKind::OutOfBand,
                format!(
                    "the market's mid {market_mid} is below this pair's min_mid {min}: the \
                     market has left the band; refusing to publish"
                ),
            ));
        }
        if let Some(max) = self.max
            && market_mid > max
        {
            return Err(Unusable::new(
                UnusableKind::OutOfBand,
                format!(
                    "the market's mid {market_mid} is above this pair's max_mid {max}: the \
                     market has left the band; refusing to publish"
                ),
            ));
        }
        Ok(())
    }
}

/// One `[pairs.pricing]` stanza: the registered kind it names, and the stanza as written
/// (`kind` included), which `kinds::Kinds` deserializes into the kind's own config and a
/// reload compares as text. Every pair has one; the kinds this crate ships are configured
/// the same way as a binary's own.
#[derive(Clone, Debug, PartialEq)]
pub struct PricingSpec {
    pub kind: String,
    pub config: toml::Table,
}

#[cfg(test)]
impl PricingSpec {
    /// A stanza naming `kind` with the given string-valued keys, as a test writes one.
    pub(crate) fn for_tests(kind: &str, keys: &[(&str, &str)]) -> Self {
        let mut config = toml::Table::new();
        config.insert("kind".to_owned(), toml::Value::String(kind.to_owned()));
        for (key, value) in keys {
            config.insert((*key).to_owned(), toml::Value::String((*value).to_owned()));
        }
        PricingSpec {
            kind: kind.to_owned(),
            config,
        }
    }

    /// A `fixed` stanza for a test pair that streams nothing, so `unguarded` (a
    /// fixed price otherwise needs a market to compare its price with).
    pub(crate) fn fixed_for_tests(mid: &str, delta: &str) -> Self {
        Self::for_tests(
            "fixed",
            &[("mid", mid), ("delta", delta), ("unguarded", "true")],
        )
    }

    pub(crate) fn feed_for_tests(delta: Option<&str>) -> Self {
        match delta {
            Some(delta) => Self::for_tests("feed", &[("delta", delta)]),
            None => Self::for_tests("feed", &[]),
        }
    }
}

/// `delta` means the same thing wherever a kind takes one: the half-spread to publish, as a
/// fraction of the mid. Parsed in one place so every kind bounds it identically: PropAMM
/// subtracts the spread as a fraction of the mid, so at one whole unit the fill is zero and
/// beyond it `_quote` reverts `SpreadTooWide`. Rejected here rather than on-chain, where it
/// would surface as an unrelated revert on every fill the lane takes.
pub(crate) fn parse_delta(text: &str, price_decimals: u32) -> Result<U256> {
    let delta = parse_decimal_scaled(text, price_decimals).wrap_err("invalid delta")?;
    ensure!(
        delta < spread_scale(price_decimals),
        "delta {text} is not below 1; the spread is a fraction of the mid, so a whole unit \
         leaves the taker nothing and more than that reverts on-chain"
    );
    crate::ensure_fits_header(delta)?;
    Ok(delta)
}

/// One `[[pairs.guards]]` stanza: the registered kind it names, and the stanza as written
/// (`kind` included), which `kinds::Kinds` deserializes into the kind's own config and a
/// reload compares as text.
#[derive(Clone, Debug, PartialEq)]
pub struct GuardStanza {
    pub kind: String,
    pub config: toml::Table,
}

/// The pair's `[[pairs.guards]]` stanzas, checked for shape: each has a string `kind`
/// that is not the deviation guard's (that one is configured with `max_deviation`, so a
/// reserved name never reads as an unknown kind) and no kind appears twice on one pair.
/// Whether a kind is registered is the binary's to say, once `Kinds` sees the file.
fn parse_guards(raw: &RawPair, at: &str) -> Result<Vec<GuardStanza>> {
    let mut guards: Vec<GuardStanza> = Vec::with_capacity(raw.guards.len());
    for table in &raw.guards {
        let kind = match table.get("kind") {
            Some(toml::Value::String(kind)) => kind.clone(),
            Some(other) => eyre::bail!(
                "{at}: [[pairs.guards]] kind must be a string, not {}",
                other.type_str()
            ),
            None => eyre::bail!(
                "{at}: a [[pairs.guards]] stanza needs kind = \"...\", the name the binary \
                 registered its guard under"
            ),
        };
        ensure!(
            kind != "deviation",
            "{at}: the deviation guard is configured with max_deviation (and \
             max_deviation_window), not a [[pairs.guards]] stanza"
        );
        ensure!(
            !guards.iter().any(|g| g.kind == kind),
            "{at}: guard kind `{kind}` is listed twice; one stanza per kind per pair"
        );
        guards.push(GuardStanza {
            kind,
            config: table.clone(),
        });
    }
    Ok(guards)
}

/// One whole unit at `price_decimals`, the 100% mark a published spread must stay below.
pub fn spread_scale(price_decimals: u32) -> U256 {
    U256::exp10(price_decimals as usize)
}

/// Builds one pair's venue list, or `None` when it streams from nothing (a static pair).
///
/// `symbol` is the short form of one Binance source and the two keys are exclusive, so a
/// stanza cannot say two different things about where its price comes from.
fn parse_feeds(raw: &RawPair, price_decimals: u32, at: &str) -> Result<Option<Feeds>> {
    let mut sources = Vec::with_capacity(raw.sources.len() + 1);
    match (&raw.symbol, raw.sources.is_empty()) {
        (Some(_), false) => bail!(
            "{at}: set symbol or sources, not both; symbol is the short form of one binance \
             source"
        ),
        (Some(symbol), true) => {
            ensure!(
                raw.min_sources.is_none(),
                "{at}: min_sources needs sources to count"
            );
            let mut feeds = Feeds::single_binance(symbol);
            feeds.checks = parse_source_checks(raw, &feeds.sources, price_decimals, at)?;
            return Ok(Some(feeds));
        }
        (None, true) => {
            ensure!(
                raw.min_sources.is_none(),
                "{at}: min_sources needs sources to count"
            );
            ensure!(
                raw.max_source_lag_ms.is_none(),
                "{at}: max_source_lag_ms judges a pair's venues, and this pair has none"
            );
            ensure!(
                raw.max_source_divergence.is_none(),
                "{at}: max_source_divergence compares a pair's venues, and this pair has none"
            );
            return Ok(None);
        }
        (None, false) => {}
    }
    for (i, source) in raw.sources.iter().enumerate() {
        let venue: VenueId = source
            .venue
            .parse()
            .wrap_err_with(|| format!("{at}: sources[{i}]"))?;
        ensure!(
            !source.symbol.trim().is_empty(),
            "{at}: sources[{i}] ({venue}) has no symbol"
        );
        let weight = match &source.weight {
            None => U256::exp10(WEIGHT_DECIMALS as usize),
            Some(text) => {
                let weight = parse_decimal_scaled(text, WEIGHT_DECIMALS)
                    .wrap_err_with(|| format!("{at}: sources[{i}] ({venue}) invalid weight"))?;
                ensure!(
                    !weight.is_zero(),
                    "{at}: sources[{i}] ({venue}) weight {text} is zero (or below \
                     10^-{WEIGHT_DECIMALS}); drop the source instead"
                );
                ensure!(
                    weight <= U256::from(MAX_WEIGHT) * U256::exp10(WEIGHT_DECIMALS as usize),
                    "{at}: sources[{i}] ({venue}) weight {text} is above {MAX_WEIGHT}; weights \
                     are relative, so scale them down"
                );
                weight
            }
        };
        ensure!(
            !sources.iter().any(|s: &Source| {
                s.venue == venue && s.symbol.eq_ignore_ascii_case(&source.symbol)
            }),
            "{at}: sources[{i}] repeats {venue}:{}; one entry per market",
            source.symbol
        );
        sources.push(Source {
            venue,
            symbol: source.symbol.clone(),
            weight,
        });
    }
    let min_sources = match &raw.min_sources {
        None => 1,
        Some(text) => {
            let n: usize = text
                .parse()
                .wrap_err_with(|| format!("{at}: min_sources {text:?} is not a whole number"))?;
            ensure!(
                (1..=sources.len()).contains(&n),
                "{at}: min_sources is {n} but there are {} sources; it must be between 1 and \
                 that",
                sources.len()
            );
            n
        }
    };
    let checks = parse_source_checks(raw, &sources, price_decimals, at)?;
    Ok(Some(Feeds {
        sources,
        min_sources,
        checks,
    }))
}

/// Refuses a pair whose `retail_delta`, size charges, `max_source_lag_ms` or
/// `max_source_divergence` the file parser would refuse, with the same message: for the
/// backoffice, which checks an edit before writing it. A pair setting none of them is not
/// looked at.
pub(crate) fn check_source_keys(raw: &RawPair) -> Result<()> {
    if let Some(text) = &raw.retail_delta {
        RetailDelta::parse(text).wrap_err("this pair: invalid retail_delta")?;
    }
    // Which side sells the base moves no table between sides' checks, so either will do.
    parse_size_charges(raw, false, "this pair")?;
    if raw.max_source_lag_ms.is_none() && raw.max_source_divergence.is_none() {
        return Ok(());
    }
    // At the one scale a run prices at, so a fraction is refused here for the same reasons
    // the reload that follows the edit would refuse it.
    parse_feeds(raw, crate::PRICE_DECIMALS, "this pair").map(|_| ())
}

/// A pair's size charges: `size_charges` on both sides, and `size_charges_selling_base` or
/// `size_charges_buying_base` in its place on the side it names. `base_is_token1` says which
/// lane side that is: takers selling token0 are side 0.
fn parse_size_charges(
    raw: &RawPair,
    base_is_token1: bool,
    at: &str,
) -> Result<Option<SizeCharges>> {
    let parse = |key: &str, text: &Option<String>| {
        text.as_deref()
            .map(|text| SizeTable::parse(text).wrap_err_with(|| format!("{at}: invalid {key}")))
            .transpose()
    };
    let both = parse("size_charges", &raw.size_charges)?;
    let selling = parse("size_charges_selling_base", &raw.size_charges_selling_base)?
        .or_else(|| both.clone());
    let buying =
        parse("size_charges_buying_base", &raw.size_charges_buying_base)?.or_else(|| both.clone());
    match (selling, buying) {
        (None, None) => Ok(None),
        (Some(selling), Some(buying)) => {
            let (side0, side1) = if base_is_token1 {
                (buying, selling)
            } else {
                (selling, buying)
            };
            SizeCharges::by_side(side0, side1)
                .map(Some)
                .wrap_err_with(|| format!("{at}: invalid size charges"))
        }
        _ => bail!(
            "{at}: size_charges_selling_base and size_charges_buying_base set one side's table; \
             the other side needs its own, or size_charges for it"
        ),
    }
}

/// `max_source_lag_ms`: a whole number of milliseconds, above zero and at most
/// [`MAX_SOURCE_LAG_MS`], on a pair at least one of whose `sources` stamps its frames.
/// On one where none does there would be nothing to judge, so the key is refused rather
/// than quietly doing nothing.
fn parse_source_checks(
    raw: &RawPair,
    sources: &[Source],
    price_decimals: u32,
    at: &str,
) -> Result<SourceChecks> {
    let max_lag = match &raw.max_source_lag_ms {
        None => None,
        Some(text) => {
            ensure!(
                sources.iter().any(|source| source.venue.stamps_frames()),
                "{at}: max_source_lag_ms judges how late a venue's prices arrive behind the \
                 exchange's own timestamp, and none of this pair's venues ({}) stamps its \
                 frames; add one that does, or leave the key unset",
                sources
                    .iter()
                    .map(|source| source.venue.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let ms: u64 = text.trim().parse().wrap_err_with(|| {
                format!("{at}: max_source_lag_ms {text:?} is not a whole number of milliseconds")
            })?;
            ensure!(
                ms > 0,
                "{at}: max_source_lag_ms is zero, so every stamped price would read late"
            );
            ensure!(
                ms <= MAX_SOURCE_LAG_MS,
                "{at}: max_source_lag_ms {ms} is above {MAX_SOURCE_LAG_MS}: that would keep \
                 averaging a venue's prices until they are over half a minute old; it is \
                 milliseconds, so write 1500 for 1.5 seconds"
            );
            Some(std::time::Duration::from_millis(ms))
        }
    };
    // `max_source_divergence`: a fraction of the mid, held to what every threshold is (not
    // zero at this scale, not finer than it, below 1), on a pair with something to compare.
    let max_divergence = match &raw.max_source_divergence {
        None => None,
        Some(text) => {
            ensure!(
                sources.len() >= 2,
                "{at}: max_source_divergence compares a pair's venues with each other, and \
                 this pair has one; add a second venue, or leave the key unset"
            );
            Some(parse_threshold(
                text.trim(),
                price_decimals,
                "max_source_divergence",
                at,
            )?)
        }
    };
    Ok(SourceChecks {
        max_lag,
        max_divergence,
    })
}

/// Parses one threshold fraction, applying every check that makes a threshold trustworthy.
/// Shared by both thresholds so they cannot drift apart: a guard whose windowed limit was
/// validated less carefully than its tick limit is a guard with a soft edge.
fn parse_threshold(fraction: &str, price_decimals: u32, key: &str, at: &str) -> Result<U256> {
    let threshold_scaled = parse_decimal_scaled(fraction, price_decimals)
        .wrap_err_with(|| format!("{at}: invalid {key}"))?;
    // Catches a threshold too fine to express at this scale as well as a literal zero:
    // either way the pair would trip on its second sample and halt, so the run would end
    // up quoting nothing while looking configured.
    ensure!(
        !threshold_scaled.is_zero(),
        "{at}: {key} {fraction} is zero at {price_decimals} decimals, so the second \
         price would trip it and halt the pair"
    );
    // Digits beyond the price's decimals are dropped by `parse_decimal_scaled`, which
    // quietly tightens the guard: 0.0000015 at 6 decimals reads as 0.000001. A threshold
    // that is not what the config says is the misconfiguration the zero and upper-bound
    // checks exist to prevent, so it is refused the same way. Trailing zeros are not
    // precision and are not counted.
    let fraction_digits = fraction
        .split_once('.')
        .map_or(0, |(_, digits)| digits.trim_end_matches('0').len());
    ensure!(
        fraction_digits <= price_decimals as usize,
        "{at}: {key} {fraction} has more decimal digits than the {price_decimals} a \
         published price is scaled by, so it would be read as {read}; use at most \
         {price_decimals} decimals",
        read = format_scaled(threshold_scaled, price_decimals)
    );
    // Bounded above as well as below, and for the same reason. Every line of prose about
    // this setting talks in percentages ("a 2% move is a depeg"), so `max_deviation = "2"`
    // meaning 2% is the natural slip — and it parses as 200%, a threshold the mid would
    // have to triple to cross. The pair would run effectively unguarded while its config
    // says otherwise, which is the failure mode the zero check above already exists to
    // prevent; refusing only one end of the range would be arbitrary.
    let scale = U256::exp10(price_decimals as usize);
    ensure!(
        threshold_scaled < scale,
        "{at}: {key} {fraction} is a fraction of the mid, not a percentage, so this is \
         {percent} — a threshold the price could scarcely reach. Write 0.02 for 2%.",
        percent = percent(threshold_scaled, scale)
    );
    Ok(threshold_scaled)
}

/// Builds one pair's circuit-breaker settings, or `None` when it declares no threshold.
///
/// Per pair for the same reason as [`MidBand`]: a deviation is a fraction, but what counts
/// as an implausible one is not shared. 2% is a quiet hour on BTCUSDC and a depeg on
/// USDCUSDT, so a single process-wide threshold would have to be loose enough for the
/// most volatile pair configured — which is exactly the pair the guard exists for.
///
/// It lives here rather than as a flag because this is a decision about *what* a pair
/// publishes, which `pairs.toml` owns; flags and the environment carry only *where* the
/// pusher runs, so no setting has two homes.
fn parse_breaker(
    max_deviation: Option<&str>,
    max_deviation_window: Option<&str>,
    max_deviation_window_blocks: Option<&str>,
    streams: bool,
    price_decimals: u32,
    at: &str,
) -> Result<Option<BreakerConfig>> {
    if max_deviation.is_none()
        && max_deviation_window.is_none()
        && max_deviation_window_blocks.is_none()
    {
        return Ok(None);
    }
    // A fixed mid is the same number every tick, so no check could ever trip on it.
    // Silently accepting that would leave a pair the operator believes is guarded.
    ensure!(
        streams,
        "{at}: the circuit breaker watches a streamed price for a move, and this pair \
         streams none, so nothing could trip it; drop its breaker keys, or give the pair a \
         symbol or sources"
    );

    let threshold_scaled = max_deviation
        .map(|fraction| parse_threshold(fraction, price_decimals, "max_deviation", at))
        .transpose()?;

    let window = match (max_deviation_window, max_deviation_window_blocks) {
        (None, None) => None,
        (Some(fraction), Some(blocks)) => {
            let threshold_scaled =
                parse_threshold(fraction, price_decimals, "max_deviation_window", at)?;
            let blocks: u64 = blocks.parse().wrap_err_with(|| {
                format!("{at}: max_deviation_window_blocks {blocks} is not a whole number")
            })?;
            ensure!(
                blocks > 0,
                "{at}: max_deviation_window_blocks is zero, so the window has no span"
            );
            ensure!(
                blocks <= MAX_BREAKER_WINDOW_BLOCKS,
                "{at}: max_deviation_window_blocks {blocks} is above the \
                 {MAX_BREAKER_WINDOW_BLOCKS} block ceiling (a day); check for an extra digit"
            );
            Some(WindowConfig {
                threshold_scaled,
                blocks,
                span: Duration::from_secs(blocks * crate::update::BLOCK_TIME_SECS),
            })
        }
        (Some(_), None) => bail!(
            "{at}: max_deviation_window needs max_deviation_window_blocks to say over how \
             long it applies"
        ),
        (None, Some(_)) => bail!(
            "{at}: max_deviation_window_blocks needs max_deviation_window to say how far \
             the mid may move over it"
        ),
    };

    Ok(Some(BreakerConfig {
        threshold_scaled,
        window,
        decimals: price_decimals,
    }))
}

/// One configured pair, parsed and validated but with its key not yet resolved.
///
/// `PartialEq` is what a config reload diffs on: two specs comparing equal means that
/// lane's stanza did not change and its pair can be left running untouched. Sound because
/// this type is the *whole* parsed stanza and holds nothing else — no key (that is
/// `key_env`, a name, resolved later), no live handle, no runtime state — so equality here
/// is equality of what the operator wrote, and the diff never touches a secret.
#[derive(Clone, Debug, PartialEq)]
pub struct PairSpec {
    /// Address-sorted, matching `PropAMM._pairKey` ordering.
    pub tokens: (Address, Address),
    pub lane: U256,
    /// True when the declared `[base, quote]` order is the reverse of the sorted order,
    /// so the feed must publish the reciprocal price.
    pub invert: bool,
    /// The kind that prices the pair and its stanza, as written.
    pub pricing: PricingSpec,
    /// The pair's reference market: the venues it streams from, or `None` for a pair with
    /// no `symbol`/`sources`, which only a kind that reads no market can price.
    pub feeds: Option<Feeds>,
    pub band: MidBand,
    /// The pair's `retail_delta`, published with every update; `None` leaves retail flow
    /// paying `delta`, which is the default.
    pub retail_delta: Option<RetailDelta>,
    /// The pair's size charges (`size_charges` and the per-side keys), published with every
    /// update; `None` leaves fills to the contract's fixed impact, which is the default.
    pub size_table: Option<SizeCharges>,
    /// Trip/recovery settings for this pair's price circuit breaker; `None` leaves the
    /// pair unguarded, which is the default.
    pub breaker: Option<BreakerConfig>,
    /// The registered guards this pair runs, after the deviation guard, in file order.
    pub guards: Vec<GuardStanza>,
    pub key_env: String,
    pub allow_symbol_mismatch: bool,
    /// Why the file halts this pair, when it says: only a spec in [`Config::halted`] has one,
    /// whatever the stanza carries, so a running pair's diff never turns on it.
    pub halt_reason: Option<String>,
}

impl Config {
    /// Every pair in the file, halted or not, in file order and numbered from one as errors
    /// count its `[[pairs]]` tables, with whether it is halted.
    pub fn in_file_order(&self) -> impl Iterator<Item = (usize, &PairSpec, bool)> + '_ {
        self.file_order
            .iter()
            .enumerate()
            .filter_map(|(i, &(halted, at))| {
                let list = if halted { &self.halted } else { &self.pairs };
                list.get(at).map(|spec| (i + 1, spec, halted))
            })
    }

    /// The scale the file was parsed at, which every price in it is read in.
    pub fn price_decimals(&self) -> u32 {
        self.price_decimals
    }

    /// The token pairs whose vaults are watched: every pair in the file, halted or not.
    pub fn vault_pairs(&self) -> Vec<(Address, Address)> {
        self.pairs
            .iter()
            .chain(&self.halted)
            .map(|spec| spec.tokens)
            .collect()
    }
}

impl PairSpec {
    /// The pair as it was declared, `(base, quote)` — recovered from `invert` so the
    /// Binance symbol cross-check can compare against the market's own orientation.
    pub fn declared_base_quote(&self) -> (Address, Address) {
        if self.invert {
            (self.tokens.1, self.tokens.0)
        } else {
            (self.tokens.0, self.tokens.1)
        }
    }
}

pub struct Config {
    pub target: Address,
    /// The pairs to run: every pair in the file that is not halted.
    pub pairs: Vec<PairSpec>,
    /// The pairs the file marks `halted`. Not run, but their vaults are still watched, since
    /// a halted pair's inventory is exactly what an operator wants to look at.
    pub halted: Vec<PairSpec>,
    /// The `[[builder]]` entries from the same file. Validated here for shape (names,
    /// endpoints, keys) but not for being non-empty: whether zero builders is an error
    /// depends on the mode, which the config file does not decide on its own.
    pub builders: Vec<BuilderConfig>,
    /// Where each `[[pairs]]` table of the file went: `(halted, index)` into `halted` or
    /// `pairs`, in file order, which splitting the two lists loses.
    file_order: Vec<(bool, usize)>,
    /// The scale the file was parsed at.
    price_decimals: u32,
}

/// The stand-in label for a pair whose ERC-20 `symbol()` calls could not be read, used
/// until preflight replaces it with something like `USDC/USDT`.
///
/// Deliberately short. A full 32-byte lane is 66 characters, which as a log prefix buries
/// the message after it and in the `--check` table overflows the pair column and knocks
/// every later column out of alignment — and the table prints the lane in its own column
/// anyway. Eight hex digits identify a lane uniquely enough to cross-check by eye, which is
/// all a label is for. This is reached more often than it looks: `make local` writes the
/// mock token's code without its constructor storage, so `symbol()` reads empty there.
pub fn lane_label(lane: U256) -> String {
    // Sliced from the rendered string rather than shifted-and-padded: U256's LowerHex does
    // not zero-pad, so a lane with leading zero bytes would render short either way, and
    // `min` handles that without pretending the padding worked.
    let full = format!("{lane:#x}");
    format!("lane {}", &full[..full.len().min(10)])
}

/// A pair's lane, the key PropAMM stores its quote under: keccak256(token0 ++ token1),
/// tokens address-sorted. Byte-identical to `PropAMM._pairKey`.
pub fn lane_of(token0: Address, token1: Address) -> U256 {
    let mut buf = [0u8; 40];
    buf[..20].copy_from_slice(token0.as_bytes());
    buf[20..].copy_from_slice(token1.as_bytes());
    U256::from_big_endian(keccak(buf).as_bytes())
}

/// The one place a hex address string becomes an `Address`.
pub fn parse_address(s: &str) -> Result<Address> {
    s.parse().map_err(|e| eyre!("invalid address {s:?}: {e:?}"))
}

/// The strict parse: a config with no pairs is a mistake. Used by the tests, which are
/// where every parse rule is pinned down; the binary reads the file once with `load_raw`
/// and goes through `config_from_raw`.
#[cfg(test)]
pub fn parse_config(toml_text: &str, price_decimals: u32) -> Result<Config> {
    parse_config_with(toml_text, price_decimals, false)
}

/// The pair's `[pairs.pricing]` stanza, checked for shape: a string `kind`. Whether the kind
/// is registered, and whether the rest of the stanza is what it expects, is the binary's to
/// say once `Kinds` sees the file.
fn parse_pricing(stanza: &toml::Table, at: &str) -> Result<PricingSpec> {
    let kind = match stanza.get("kind") {
        Some(toml::Value::String(kind)) if !kind.trim().is_empty() => kind.clone(),
        Some(toml::Value::String(_)) => eyre::bail!("{at}: [pairs.pricing] kind is empty"),
        Some(other) => eyre::bail!(
            "{at}: [pairs.pricing] kind must be a string, not {}",
            other.type_str()
        ),
        None => eyre::bail!(
            "{at}: [pairs.pricing] needs kind = \"...\": a pricing kind the binary registered \
             (fixed, feed, volatile, or its own)"
        ),
    };
    Ok(PricingSpec {
        kind,
        config: stanza.clone(),
    })
}

/// The TOML text as a [`RawConfig`], every key checked for spelling but no value for
/// sense. Says where a pricing key that moved into `[pairs.pricing]` went, since serde's
/// "unknown field" names the key and nothing else.
pub fn parse_raw(toml_text: &str) -> Result<RawConfig> {
    toml::from_str(toml_text).map_err(|err| {
        // The pricing keys that used to sit on the pair itself now live in its
        // `[pairs.pricing]` stanza; say so, since serde's "unknown field" names the key
        // and nothing else.
        let text = toml_error_text(&err, toml_text);
        let moved = [
            "mid",
            "delta",
            "gamma",
            "k",
            "kappa",
            "target_share",
            "hold_secs",
            "fill_delay_secs",
            "volatility_window_secs",
            "inventory_aversion",
            "inventory_band_lower",
            "inventory_band_upper",
            "inventory_aversion_hard",
            "inventory_band_hard_lower",
            "inventory_band_hard_upper",
        ];
        let hint = if moved
            .iter()
            .any(|key| text.contains(&format!("unknown field `{key}`")))
        {
            "; a pair's pricing goes in its [pairs.pricing] stanza: kind = \"fixed\" with \
             mid and delta, kind = \"feed\" with an optional delta, or kind = \"volatile\" \
             with gamma, k, kappa and the rest"
        } else if text.contains("unknown field `registry`") {
            "; there is no registry any more: updates go to `target`, which stores its own \
             quotes (see docs/components.md)"
        } else {
            ""
        };
        eyre!("could not parse TOML: {text}{hint}")
    })
}

/// [`parse_raw`] and then [`config_from_raw`], for the tests.
#[cfg(test)]
pub fn parse_config_with(
    toml_text: &str,
    price_decimals: u32,
    allow_no_pairs: bool,
) -> Result<Config> {
    config_from_raw(parse_raw(toml_text)?, price_decimals, allow_no_pairs)
}

/// Every rule a config is held to, applied to one already read: the file at boot, and each
/// change the backoffice API or an `UpdaterHandle` makes to the shared config after that.
///
/// `allow_no_pairs` is for a server whose pairs are going to arrive through the
/// backoffice. Otherwise an empty `[[pairs]]` is a config that failed to say what it
/// meant, and is refused.
pub fn config_from_raw(
    raw: RawConfig,
    price_decimals: u32,
    allow_no_pairs: bool,
) -> Result<Config> {
    ensure!(
        allow_no_pairs || !raw.pairs.is_empty(),
        "no pairs configured; at least one is required"
    );
    let target = parse_address(&raw.target).wrap_err("invalid target")?;
    // The zero address is what config.example.toml ships, so it is the value an unedited
    // template carries. It parses fine, and every later check then fails for a reason that
    // does not name the cause: `isUpdater(0x0, …)` answers false, so every row reports "not
    // an authorized updater" and points the operator at `addUpdater` on the zero address
    // rather than at the one field they did not fill in.
    ensure!(
        !target.is_zero(),
        "target is the zero address; set `target` to the PropAMM these lanes belong to"
    );

    let mut pairs = Vec::with_capacity(raw.pairs.len());
    let mut halted = Vec::new();
    let mut file_order = Vec::with_capacity(raw.pairs.len());
    let mut seen_lanes = HashSet::new();
    let mut seen_key_envs = HashSet::new();

    for (i, raw_pair) in raw.pairs.iter().enumerate() {
        // Errors are indexed rather than named: the label comes from an on-chain
        // symbol() call, which has not happened yet at parse time. From one, as a person
        // counts the file's `[[pairs]]` tables.
        let at = format!("pair {}", i + 1);

        ensure!(
            raw_pair.tokens.len() == 2,
            "{at}: tokens must have exactly two entries (base, quote), got {}",
            raw_pair.tokens.len()
        );
        let declared0 = parse_address(&raw_pair.tokens[0]).wrap_err_with(|| at.clone())?;
        let declared1 = parse_address(&raw_pair.tokens[1]).wrap_err_with(|| at.clone())?;
        ensure!(declared0 != declared1, "{at}: tokens must differ");

        // PropAMM sorts by uint160, which for H160 is byte-wise order.
        let invert = declared0 > declared1;
        let tokens = if invert {
            (declared1, declared0)
        } else {
            (declared0, declared1)
        };
        // Checked here rather than after the loop, because everything below that inverts a
        // price depends on it: with the bound enforced first, squaring the scale cannot
        // overflow, so an inversion failure downstream is impossible rather than handled.
        // Attributing it to the pair that inverts also beats a whole-config error.
        if invert {
            ensure!(
                price_decimals <= MAX_INVERTED_PRICE_DECIMALS,
                "{at}: price-decimals {price_decimals} is too large for an inverted pair: \
                 inverting squares the scale, so at most {MAX_INVERTED_PRICE_DECIMALS} fits \
                 a uint256"
            );
        }
        let lane = lane_of(tokens.0, tokens.1);
        ensure!(
            seen_lanes.insert(lane),
            "{at}: lane {lane:#x} is already configured; two pairs on one lane means one \
             silently overwrites the other every block"
        );

        ensure!(
            !raw_pair.key_env.is_empty()
                && raw_pair
                    .key_env
                    .starts_with(|c: char| c.is_ascii_uppercase())
                && raw_pair
                    .key_env
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
            "{at}: key_env {:?} must match ^[A-Z][A-Z0-9_]*$",
            raw_pair.key_env
        );
        ensure!(
            seen_key_envs.insert(raw_pair.key_env.clone()),
            "{at}: key_env {:?} is already used by another pair; each pair needs its own key",
            raw_pair.key_env
        );

        let pricing = parse_pricing(&raw_pair.pricing, &at)?;
        let feeds = parse_feeds(raw_pair, price_decimals, &at)?;

        // Bounds are read in lane orientation, so they need no inversion: they describe the
        // number this lane publishes, which is the one the check below has in hand.
        let bound = |text: &Option<String>, what: &str| -> Result<Option<U256>> {
            text.as_deref()
                .map(|value| {
                    parse_decimal_scaled(value, price_decimals)
                        .wrap_err_with(|| format!("{at}: invalid {what}"))
                })
                .transpose()
        };
        let band = MidBand {
            min: bound(&raw_pair.min_mid, "min_mid")?,
            max: bound(&raw_pair.max_mid, "max_mid")?,
        };
        if let (Some(min), Some(max)) = (band.min, band.max) {
            ensure!(
                min <= max,
                "{at}: min_mid {min} is above max_mid {max}, so no mid could ever be published"
            );
        }

        let breaker = parse_breaker(
            raw_pair.max_deviation.as_deref(),
            raw_pair.max_deviation_window.as_deref(),
            raw_pair.max_deviation_window_blocks.as_deref(),
            feeds.is_some(),
            price_decimals,
            &at,
        )?;

        let guards = parse_guards(raw_pair, &at)?;

        let retail_delta = raw_pair
            .retail_delta
            .as_deref()
            .map(|text| {
                // Published at the 1e18 PropAMM reads `delta` at, and capped at `delta`.
                ensure!(
                    price_decimals == crate::PRICE_DECIMALS,
                    "{at}: retail_delta needs price-decimals of {}, the scale PropAMM reads \
                     delta at and the one a retail delta is held under",
                    crate::PRICE_DECIMALS
                );
                RetailDelta::parse(text).wrap_err_with(|| format!("{at}: invalid retail_delta"))
            })
            .transpose()?;

        let size_table = parse_size_charges(raw_pair, invert, &at)?;

        let spec = PairSpec {
            tokens,
            lane,
            invert,
            pricing,
            feeds,
            band,
            retail_delta,
            size_table,
            breaker,
            guards,
            key_env: raw_pair.key_env.clone(),
            allow_symbol_mismatch: raw_pair.allow_symbol_mismatch,
            // Only a halted pair's: the reason explains a halt, and a running pair's spec is
            // what a reload diffs, so a stale one left beside a cleared flag would otherwise
            // restart a quoting lane (a withdraw and a redial) for a line nothing acts on.
            halt_reason: raw_pair.halt_reason.clone().filter(|_| raw_pair.halted),
        };
        if raw_pair.halted {
            file_order.push((true, halted.len()));
            halted.push(spec);
        } else {
            file_order.push((false, pairs.len()));
            pairs.push(spec);
        }
    }

    // Shape only. Whether an empty list is fatal is the mode's call, not the file's, and
    // is decided where the mode is known.
    validate_builders(&raw.builders)?;

    Ok(Config {
        target,
        pairs,
        halted,
        builders: raw.builders,
        file_order,
        price_decimals,
    })
}

/// A configured pair with its updater key resolved: everything the send path needs and
/// nothing more. `label` starts as the lane and is replaced with the on-chain ERC-20
/// symbol pair by preflight. `key_env` and `allow_symbol_mismatch` end their usefulness
/// at resolution (duplicate-key detection and the pre-run symbol check, both against
/// `PairSpec`, run before this type exists), so neither is carried into this struct — and
/// neither is the price source, which [`ResolvedPair`] holds only until a live feed
/// replaces it.
///
/// Derives `Debug` for test ergonomics (`unwrap_err` on a `Result<Vec<_>, _>`); this is
/// safe because `Signer`'s `Debug` never prints the raw key, only a fingerprint hash or a
/// redaction placeholder (see `secp256k1::SecretKey`'s `impl_display_secret!`).
#[derive(Clone, Debug)]
pub struct Pair {
    pub tokens: (Address, Address),
    pub lane: U256,
    pub signer: Signer,
    pub label: String,
    /// Checked against every mid before it is published; see [`MidBand`].
    pub band: MidBand,
}

/// A [`Pair`] plus what it needs to *start* pricing, which the caller converts into a live
/// lane and then discards. Kept separate so the running pair carries no field nothing
/// reads: `invert` is consumed by the feed it spawns, and `pricing` by the pricer built
/// from it.
#[derive(Clone, Debug)]
pub struct ResolvedPair {
    pub pair: Pair,
    pub pricing: PricingSpec,
    pub feeds: Option<Feeds>,
    /// The lane's orientation, which the feed it spawns and every kind's `PairShape` carry.
    pub invert: bool,
    /// The pair's retail delta, which its `ValueSource` carries to both send paths.
    pub retail_delta: Option<RetailDelta>,
    /// The pair's size charges, which its `ValueSource` carries to both send paths.
    pub size_table: Option<SizeCharges>,
    /// The settings a live breaker is built from, which the caller does exactly once.
    ///
    /// Deliberately here and not on [`Pair`]: `Pair` is cloned on every supervised restart,
    /// and a copy of the settings riding along with it is an invitation to rebuild the
    /// breaker inside the restarted loop — which would hand it a guard that has forgotten
    /// both its reference and its trip, the precise hole `SharedBreaker` exists to close.
    /// Ending its life at resolution means there is nothing to rebuild from.
    pub breaker: Option<BreakerConfig>,
    /// The registered guards' stanzas, built once with the lane for the same reason.
    pub guards: Vec<GuardStanza>,
}

impl ResolvedPair {
    /// The pair as it was declared, `(base, quote)`; see [`PairSpec::declared_base_quote`].
    pub fn declared_base_quote(&self) -> (Address, Address) {
        if self.invert {
            (self.pair.tokens.1, self.pair.tokens.0)
        } else {
            (self.pair.tokens.0, self.pair.tokens.1)
        }
    }
}

/// Reads a secret by name: the secrets an enclave was handed, else the process
/// environment (`secrets.rs`). Passed as `lookup` in production; tests inject their own
/// closure instead, since `std::env::set_var` is unsafe in edition 2024 and process env is
/// shared across test threads.
pub fn env_lookup(name: &str) -> Option<String> {
    crate::secrets::lookup(name)
}

/// Where a run reads updater keys from: [`env_lookup`] in production, a closure in tests,
/// shared by `run` and the `Service` it builds so both read keys the same way.
pub(crate) type KeyLookup = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Resolves each pair's key independently, so a caller reporting a half-configured
/// deployment (`--check`) can show every row. Errors never contain the key value.
pub fn resolve_keys<F: Fn(&str) -> Option<String>>(
    config: &Config,
    lookup: F,
) -> Vec<Result<Signer>> {
    config
        .pairs
        .iter()
        .map(|pair| {
            let name = &pair.key_env;
            let raw = lookup(name).ok_or_else(|| eyre!("{name} is not set"))?;
            let secret: SecretKey = raw
                .strip_prefix("0x")
                .unwrap_or(&raw)
                .parse()
                // Deliberately not wrapping the parse error: it can quote the input.
                .map_err(|_| eyre!("{name} does not hold a valid secp256k1 private key"))?;
            Ok(Signer::from(LocalSigner::new(secret)))
        })
        .collect()
}

/// Resolves every key and rejects duplicate signer addresses. Used to start a run: a
/// missing or invalid key is fatal, because a pair that cannot sign cannot quote.
pub fn resolve_pairs<F: Fn(&str) -> Option<String>>(
    config: Config,
    lookup: F,
) -> Result<Vec<ResolvedPair>> {
    let signers = resolve_keys(&config, lookup);
    let mut seen: Vec<(Address, String)> = Vec::with_capacity(signers.len());
    let mut pairs = Vec::with_capacity(signers.len());

    for (spec, signer) in config.pairs.into_iter().zip(signers) {
        let signer = signer?;
        let address = signer.address();
        if let Some((_, other)) = seen.iter().find(|(seen, _)| *seen == address) {
            // Sharing an address means sharing a nonce, so only one of the two lanes
            // could ever land per block and the other would be starved.
            eyre::bail!(
                "{} and {other} resolve to the same address {address:#x}; each pair needs \
                 its own key so their nonces stay independent",
                spec.key_env
            );
        }
        seen.push((address, spec.key_env.clone()));

        pairs.push(ResolvedPair {
            pair: Pair {
                tokens: spec.tokens,
                lane: spec.lane,
                signer,
                label: lane_label(spec.lane),
                band: spec.band,
            },
            pricing: spec.pricing,
            feeds: spec.feeds,
            invert: spec.invert,
            retail_delta: spec.retail_delta,
            size_table: spec.size_table,
            guards: spec.guards,
            breaker: spec.breaker,
        });
    }
    Ok(pairs)
}

// ---------------------------------------------------------------------------
// Builder configuration (`builders.toml`)
// ---------------------------------------------------------------------------
// The builders the pusher quotes to in builder mode: a name, an endpoint and an API key
// each. They live in the main config file as `[[builder]]` entries (see
// `config.example.toml`), which is why that file holds secrets and is kept 0600. The
// separate-file form below is what `--builders` reads, and it is the same shape.
//
// Everything here is validated at load time rather than at first connect, so a typo, a
// pasted `https://` URL or a key with a stray newline fails at startup naming the builder
// that carries it.

/// One builder's maker endpoint.
///
/// `PartialEq` so a reload can tell whether the builder list in the file is still the one
/// the process connected with; see `refuse_builders_change`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuilderConfig {
    /// How this builder is named in logs. Unique across the file.
    pub name: String,
    /// The maker WebSocket endpoint, `ws://` or `wss://`.
    pub endpoint: String,
    /// Sent verbatim as the `Authorization` header.
    pub api_key: String,
    /// Overrides the global `--disable-cross-region` for this builder. Builders differ in
    /// whether they run regions at all, and one that does not simply ignores the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_cross_region: Option<bool>,
}

impl BuilderConfig {
    /// The per-builder override, falling back to the global `--disable-cross-region`.
    /// Named `_or` rather than after the field it reads, so a call site cannot be misread
    /// as a field access.
    pub fn disable_cross_region_or(&self, global: bool) -> bool {
        self.disable_cross_region.unwrap_or(global)
    }
}

/// Every configured builder. `deny_unknown_fields` is load-bearing rather than tidiness:
/// in a file whose fields are secrets and destinations, a misspelling that resolved to a
/// default would leave a key empty or a region unpinned with no diagnostic at all.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildersConfig {
    /// One `[[builder]]` table per builder.
    #[serde(default, rename = "builder")]
    pub builders: Vec<BuilderConfig>,
}

impl BuildersConfig {
    /// Reads and validates the file at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to read builders config {}", path.display()))?;

        // The file holds live API keys. Not fatal (a container may mount it 0644), but
        // worth saying out loud, the way startup already warns about an unset mid band.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path)?.permissions().mode() & 0o077;
            if mode != 0 {
                tracing::warn!(
                    "note: {} is readable beyond its owner (mode {:03o}) and holds live API \
                     keys; consider chmod 600",
                    path.display(),
                    fs::metadata(path)?.permissions().mode() & 0o777,
                );
            }
        }

        Self::parse(&text).wrap_err_with(|| format!("invalid builders config {}", path.display()))
    }

    /// Parses and validates TOML text. Split from `load` so every validation rule is
    /// testable without touching the filesystem.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)
            .map_err(|err| eyre!("failed to parse TOML: {}", toml_error_text(&err, text)))?;
        ensure!(
            !config.builders.is_empty(),
            "expected at least one [[builder]] entry; builder mode has nothing to quote to \
             without one (pass --mode node to send update transactions to --rpc-url \
             instead)"
        );
        validate_builders(&config.builders)?;
        Ok(config)
    }
}

/// Shape only, and deliberately not "there is at least one": whether an empty list is
/// fatal depends on the mode, which the file does not know. Inside an enclave a builder
/// must be `wss://` as well: startup, a reload and the backoffice's add all come through
/// here, so a plaintext builder is refused before it is connected, not at the next start.
pub fn validate_builders(builders: &[BuilderConfig]) -> Result<()> {
    validate_builders_in(builders, crate::enclave::active())
}

fn validate_builders_in(builders: &[BuilderConfig], enclave: bool) -> Result<()> {
    let mut seen = HashSet::new();
    for builder in builders {
        ensure!(
            !builder.name.trim().is_empty(),
            "a [[builder]] has an empty name; the name is how it is identified in logs"
        );
        ensure!(
            seen.insert(builder.name.as_str()),
            "two [[builder]] entries are both named {:?}; names identify a builder in \
             the logs, so they must be unique (try {:?}-eu and {:?}-us)",
            builder.name,
            builder.name,
            builder.name,
        );
        let url = Url::parse(&builder.endpoint)
            .wrap_err_with(|| format!("builder {:?} has an unparseable endpoint", builder.name))?;
        ensure!(
            matches!(url.scheme(), "ws" | "wss"),
            "builder {:?} has a {:?} endpoint; a maker endpoint is a WebSocket URL, so \
             the scheme must be ws or wss",
            builder.name,
            url.scheme(),
        );
        ensure!(
            !enclave || url.scheme() == "wss",
            "builder {:?} has a ws:// endpoint; inside an enclave the host carries every \
             connection, and would read its api_key and its updates: use wss://",
            builder.name,
        );
        ensure!(
            !builder.api_key.is_empty(),
            "builder {:?} has an empty api_key; it is sent as the Authorization header \
             and an empty one is rejected at connect",
            builder.name,
        );
        // Checked here rather than at first connect so the builder carrying a malformed
        // key is named, at startup. The predicate lives in builder.rs, next to the code
        // whose requirement it mirrors.
        ensure!(
            crate::builder::is_valid_api_key(&builder.api_key),
            "builder {:?} has an api_key that is not a valid HTTP header value; check \
             for a stray newline or a non-ASCII character",
            builder.name,
        );
    }
    Ok(())
}

/// Config fixtures other modules' tests share.
#[cfg(test)]
pub(crate) mod tests_support {
    /// One WETH/USDC pair priced by the custom kind `skewed`, with ETHUSDC as its market.
    pub(crate) const CUSTOM: &str = r#"
target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
[[pairs]]
tokens  = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"]
symbol  = "ETHUSDC"
key_env = "UPDATER_KEY_WETH_USDC"
[pairs.pricing]
kind = "skewed"
half_spread = 0.0005
[[builder]]
name = "b"
endpoint = "wss://b.example/ws"
api_key = "k"
"#;

    /// One WETH/USDC feed pair with one `[[pairs.guards]]` stanza naming `kind`.
    pub(crate) fn guarded(kind: &str) -> String {
        CUSTOM.replace(
            "[pairs.pricing]\nkind = \"skewed\"\nhalf_spread = 0.0005\n",
            &format!("pricing = {{ kind = \"feed\" }}\n[[pairs.guards]]\nkind = \"{kind}\"\n"),
        )
    }

    /// [`CUSTOM`] naming `kind` instead.
    pub(crate) fn custom(kind: &str) -> String {
        CUSTOM.replace("kind = \"skewed\"", &format!("kind = \"{kind}\""))
    }

    /// [`CUSTOM`] with `line` added to its stanza.
    pub(crate) fn custom_with(kind: &str, line: &str) -> String {
        custom(kind).replace(
            "half_spread = 0.0005",
            &format!("half_spread = 0.0005\n{line}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    const USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
    const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
    const WBTC: &str = "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599";
    const TARGET: &str = "0x1234567890123456789012345678901234567890";

    fn three_pair_toml() -> String {
        format!(
            r#"
target = "{TARGET}"

[[pairs]]
tokens  = ["{WETH}", "{USDC}"]
symbol  = "ETHUSDC"
key_env = "K_WETH_USDC"
pricing = {{ kind = "feed" }}

[[pairs]]
tokens  = ["{WBTC}", "{USDC}"]
symbol  = "BTCUSDC"
key_env = "K_WBTC_USDC"
pricing = {{ kind = "feed" }}

[[pairs]]
tokens  = ["{USDC}", "{USDT}"]
symbol  = "USDCUSDT"
key_env = "K_USDC_USDT"
pricing = {{ kind = "feed" }}
"#
        )
    }

    fn u256_hex(s: &str) -> U256 {
        U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap()
    }

    #[test]
    fn parses_three_pairs_with_golden_lanes() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        assert_eq!(config.pairs.len(), 3);
        // Golden values read from the live registry probe: keccak256 of the two
        // address-sorted tokens concatenated, i.e. PropAMM._pairKey.
        assert_eq!(
            config.pairs[0].lane,
            u256_hex("0x85053f65cd1ece2bb37b70c13d66eadebf2779df5ddd68cf12f3ccfdc6bfe760")
        );
        assert_eq!(
            config.pairs[1].lane,
            u256_hex("0x49ac7cf15ee63cfb424f6c6960feac21491b6a71bd520d5acc60b88454052cf3")
        );
        assert_eq!(
            config.pairs[2].lane,
            u256_hex("0x4aafb64a36177dc82e7ace74cf60cc655659bc049da9533b5f7a6881bea995c6")
        );
    }

    /// `retail_delta` is parsed with the pair, survives the backoffice's round-trip as
    /// written, and one the update cannot carry fails the file, naming the pair.
    #[test]
    fn a_pairs_retail_delta_is_parsed_and_a_bad_one_fails_the_file() {
        let with = |line: &str| {
            three_pair_toml().replacen(
                "key_env = \"K_WETH_USDC\"",
                &format!("key_env = \"K_WETH_USDC\"\n{line}"),
                1,
            )
        };
        let text = with("retail_delta = \"0.0002\"");
        let config = parse_config(&text, 18).unwrap();
        assert_eq!(
            config.pairs[0].retail_delta,
            Some(RetailDelta::parse("0.0002").unwrap())
        );
        assert_eq!(
            config.pairs[1].retail_delta, None,
            "off unless a pair sets it"
        );
        // A change to it is a change to the pair: a reload rebuilds the lane.
        let other = parse_config(&with("retail_delta = \"0.0003\""), 18).unwrap();
        assert_ne!(config.pairs[0], other.pairs[0]);

        let raw: RawConfig = toml::from_str(&text).unwrap();
        let written = render_raw(&raw).unwrap();
        assert!(written.contains("retail_delta = \"0.0002\""), "{written}");

        let refused = |line: &str, decimals: u32| {
            format!("{:#}", parse_config(&with(line), decimals).err().unwrap())
        };
        let err = refused("retail_delta = \"0.00000025\"", 18);
        assert!(
            err.contains("pair 1: invalid retail_delta") && err.contains("6 decimal places"),
            "{err}"
        );
        // It is held under `delta` at the scale PropAMM reads, and no other.
        let err = refused("retail_delta = \"0.0002\"", 8);
        assert!(
            err.contains("retail_delta needs price-decimals of 18"),
            "{err}"
        );
        // The backoffice checks an edit before it writes the file, with the same parser.
        let mut raw_pair = raw.pairs[0].clone();
        raw_pair.retail_delta = Some("1.5".to_owned());
        let err = format!("{:#}", check_source_keys(&raw_pair).unwrap_err());
        assert!(err.contains("invalid retail_delta"), "{err}");
    }

    #[test]
    fn derives_invert_from_the_sort_order() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        // WETH/USDC sorts to USDC/WETH, so the declared order was flipped.
        assert!(config.pairs[0].invert, "WETH/USDC must invert");
        assert!(!config.pairs[1].invert, "WBTC/USDC must not invert");
        assert!(!config.pairs[2].invert, "USDC/USDT must not invert");
        // tokens are stored address-sorted regardless of how they were declared.
        assert!(config.pairs[0].tokens.0 < config.pairs[0].tokens.1);
        // The declared orientation is still recoverable for the symbol cross-check.
        let (base, quote) = config.pairs[0].declared_base_quote();
        assert_eq!(base, config.pairs[0].tokens.1); // WETH
        assert_eq!(quote, config.pairs[0].tokens.0); // USDC
    }

    /// Carried over from the single-pair CLI's `--min-mid`/`--max-mid`, now per pair.
    #[test]
    fn a_mid_band_rejects_values_outside_it() {
        let band = MidBand {
            min: Some(U256::from(100u64)),
            max: Some(U256::from(200u64)),
        };
        assert!(band.check(U256::from(99u64)).is_err());
        assert!(band.check(U256::from(201u64)).is_err());
        // The bounds themselves are inside the band.
        for inside in [100u64, 150, 200] {
            assert!(band.check(U256::from(inside)).is_ok(), "{inside} is inside");
        }
        assert!(!band.is_unset());
    }

    #[test]
    fn a_mid_band_bounds_only_the_side_that_was_given() {
        let floor = MidBand {
            min: Some(U256::from(100u64)),
            max: None,
        };
        assert!(floor.check(U256::from(99u64)).is_err());
        assert!(floor.check(U256::MAX).is_ok());
        assert!(!floor.is_unset());

        let ceiling = MidBand {
            min: None,
            max: Some(U256::from(100u64)),
        };
        assert!(ceiling.check(U256::from(101u64)).is_err());
        assert!(ceiling.check(U256::zero()).is_ok());

        let unbounded = MidBand::default();
        assert!(unbounded.check(U256::zero()).is_ok());
        assert!(unbounded.check(U256::MAX).is_ok());
        // Drives the report warning: a pair nothing bounds must not be silent about it.
        assert!(unbounded.is_unset());
    }

    /// The knobs round-trip through the file the backoffice writes, and a change to one is
    /// a change a reload sees.
    #[test]
    fn volatile_knobs_round_trip_and_diff() {
        let text = format!(
            r#"
target = "{TARGET}"
[[pairs]]
tokens  = ["{WETH}", "{USDC}"]
symbol  = "ETHUSDC"
key_env = "K"
pricing = {{ kind = "volatile", gamma = "0.1", k = "700", kappa = "1" }}
"#
        );
        let raw: RawConfig = toml::from_str(&text).unwrap();
        let written = toml::to_string(&raw).unwrap();
        assert!(written.contains("gamma = \"0.1\""));
        assert!(
            !written.contains("hold_secs"),
            "an unset default is not written back"
        );
        assert_eq!(
            parse_config(&written, 18).unwrap().pairs,
            parse_config(&text, 18).unwrap().pairs
        );

        let retuned = text.replace("gamma = \"0.1\"", "gamma = \"0.2\"");
        assert_ne!(
            parse_config(&retuned, 18).unwrap().pairs,
            parse_config(&text, 18).unwrap().pairs
        );
    }

    /// A feed pair may state a `delta` and take only the mid from the stream. The number
    /// means what it means everywhere else: the half-spread to publish. Binance's ETHUSDC
    /// half-spread is ~0.02bp, far too tight for a quote that stands for a whole block and
    /// cannot be pulled inside it.
    /// One WETH/USDC pair with `body` as the rest of its stanza; priced by `feed` unless
    /// the body prices it itself.
    fn pair_with(body: &str) -> String {
        let pricing = if body.contains("pricing") {
            ""
        } else {
            "pricing = { kind = \"feed\" }\n"
        };
        format!(
            r#"
target = "{TARGET}"
[[pairs]]
tokens  = ["{WETH}", "{USDC}"]
key_env = "K"
{pricing}{body}
"#
        )
    }

    #[test]
    fn sources_parse_with_weights_and_a_minimum() {
        let text = pair_with(
            r#"
pricing = { kind = "feed", delta = "0.0005" }
min_sources = "2"
sources = [
  { venue = "binance", symbol = "ETHUSDC", weight = "2" },
  { venue = "BINANCE", symbol = "ETHUSDT" },
  { venue = "binance", symbol = "ETHFDUSD", weight = "0.5" },
]
"#,
        );
        let config = parse_config(&text, 18).unwrap();
        let feeds = config.pairs[0].feeds.as_ref().expect("a streamed pair");
        assert_eq!(feeds.min_sources, 2);
        let weights: Vec<String> = feeds
            .sources
            .iter()
            .map(|s| {
                format!(
                    "{}:{} {}",
                    s.venue,
                    s.symbol,
                    format_scaled(s.weight, WEIGHT_DECIMALS)
                )
            })
            .collect();
        assert_eq!(
            weights,
            [
                "binance:ETHUSDC 2",
                "binance:ETHUSDT 1",
                "binance:ETHFDUSD 0.5"
            ]
        );
        assert_eq!(
            feeds.describe(),
            "binance:ETHUSDC ×2 + binance:ETHUSDT ×1 + binance:ETHFDUSD ×0.5 (min 2)"
        );
        // Weights aside, the same markets in any order share a history.
        let text2 = pair_with(
            r#"
pricing = { kind = "feed", delta = "0.0005" }
sources = [
  { venue = "binance", symbol = "ethfdusd" },
  { venue = "binance", symbol = "ETHUSDT", weight = "9" },
  { venue = "binance", symbol = "ETHUSDC" },
]
"#,
        );
        let other = parse_config(&text2, 18).unwrap();
        assert_eq!(
            feeds.history_key(),
            other.pairs[0].feeds.as_ref().unwrap().history_key()
        );
    }

    #[test]
    fn symbol_is_one_binance_source_with_weight_one() {
        let text = pair_with(r#"symbol = "ETHUSDC""#);
        let config = parse_config(&text, 18).unwrap();
        let feeds = config.pairs[0].feeds.as_ref().unwrap();
        assert_eq!(feeds, &Feeds::single_binance("ETHUSDC"));
        assert_eq!(feeds.describe(), "binance:ETHUSDC");
        assert_eq!(feeds.history_key(), "binance:ETHUSDC");
        let text = pair_with(
            r#"
symbol = "ETHUSDC"
sources = [{ venue = "binance", symbol = "ETHUSDT" }]
"#,
        );
        let err = parse_config(&text, 18).map(|_| ()).unwrap_err().to_string();
        assert!(err.contains("not both"), "{err}");
    }

    /// The limit on how far a pair's venues may disagree is the default one
    /// unless the stanza sets it, and then it is a fraction held to what every threshold
    /// is, on a pair that has two venues to compare.
    #[test]
    fn the_divergence_limit_is_the_default_unless_set_and_needs_two_venues() {
        let two = r#"
pricing = { kind = "feed", delta = "0.0005" }
sources = [
  { venue = "binance", symbol = "ETHUSDC" },
  { venue = "okx", symbol = "ETH-USDC", weight = "0.001" },
]
"#;
        let plain = parse_config(&pair_with(two), 18).unwrap();
        let checks = &plain.pairs[0].feeds.as_ref().unwrap().checks;
        assert_eq!(checks.max_divergence, None, "the default limit");

        let set = parse_config(
            &pair_with(&format!("{two}max_source_divergence = \"0.001\"\n")),
            18,
        )
        .unwrap();
        assert_eq!(
            set.pairs[0].feeds.as_ref().unwrap().checks.max_divergence,
            Some(U256::exp10(15))
        );
        assert_ne!(set.pairs, plain.pairs, "a reload sees the change");
        let raw: RawConfig = toml::from_str(&pair_with(&format!(
            "{two}max_source_divergence = \"0.001\"\n"
        )))
        .unwrap();
        assert!(
            render_raw(&raw)
                .unwrap()
                .contains("max_source_divergence = \"0.001\""),
            "the backoffice's rewrite keeps the key"
        );

        let cases = [
            (format!("{two}max_source_divergence = \"0\""), "is zero"),
            // 2 is 200%, not 2%.
            (
                format!("{two}max_source_divergence = \"2\""),
                "not a percentage",
            ),
            (
                format!("{two}max_source_divergence = \"ten\""),
                "invalid max_source_divergence",
            ),
            // One venue has nothing to compare with, in either spelling.
            (
                "symbol = \"ETHUSDC\"\nmax_source_divergence = \"0.001\"".to_owned(),
                "this pair has one",
            ),
            (
                "sources = [{ venue = \"okx\", symbol = \"ETH-USDC\" }]\nmax_source_divergence = \"0.001\"".to_owned(),
                "this pair has one",
            ),
            (
                "pricing = { kind = \"fixed\", mid = \"4000\", delta = \"0.0005\" }\nmax_source_divergence = \"0.001\"".to_owned(),
                "this pair has none",
            ),
        ];
        for (body, expected) in cases {
            let err = parse_config(&pair_with(&body), 18).map(|_| ()).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{body}: {err:#}");
        }
    }

    /// The sources that quote one price with no book behind it, which a kind copying the
    /// book's half-spread would copy as zero: Ondo's, and no exchange's.
    #[test]
    fn a_source_with_no_book_is_counted_as_mid_only() {
        let text = pair_with(
            r#"sources = [
  { venue = "ondo", symbol = "AAPLon" },
  { venue = "okx", symbol = "ETH-USDC" },
]
pricing = { kind = "feed", delta = "0.003" }
"#,
        );
        let config = parse_config(&text, 18).unwrap();
        assert_eq!(
            config.pairs[0].feeds.as_ref().unwrap().mid_only_sources(),
            1
        );
        let text = pair_with(r#"symbol = "ETHUSDC""#);
        let config = parse_config(&text, 18).unwrap();
        assert_eq!(
            config.pairs[0].feeds.as_ref().unwrap().mid_only_sources(),
            0
        );
    }

    /// The late-venue key is off unless set, and read as written when it is.
    #[test]
    fn source_checks_default_off_and_parse_when_set() {
        let two = r#"
pricing = { kind = "feed", delta = "0.0005" }
sources = [
  { venue = "binance", symbol = "ETHUSDC" },
  { venue = "okx", symbol = "ETH-USDC", weight = "2" },
]
"#;
        let plain = parse_config(&pair_with(two), 18).unwrap();
        let feeds = plain.pairs[0].feeds.as_ref().unwrap();
        assert_eq!(feeds.checks, SourceChecks::default());
        assert!(feeds.checks.max_lag.is_none());

        let set = parse_config(
            &pair_with(&format!("{two}max_source_lag_ms = \"1500\"\n")),
            18,
        )
        .unwrap();
        let checks = &set.pairs[0].feeds.as_ref().unwrap().checks;
        assert_eq!(checks.max_lag, Some(std::time::Duration::from_millis(1500)));
        assert_ne!(set.pairs, plain.pairs, "a reload sees the change");

        // A single stamped source takes the key.
        let single = parse_config(
            &pair_with(
                "sources = [{ venue = \"okx\", symbol = \"ETH-USDC\" }]\nmax_source_lag_ms = \"10000\"\n",
            ),
            18,
        )
        .unwrap();
        let feeds = single.pairs[0].feeds.as_ref().unwrap();
        assert_eq!(
            feeds.checks.max_lag,
            Some(std::time::Duration::from_secs(10))
        );

        // Written back only when set, and read back the same.
        let raw: RawConfig =
            toml::from_str(&pair_with(&format!("{two}max_source_lag_ms = \"1500\"\n"))).unwrap();
        let written = render_raw(&raw).unwrap();
        assert!(
            written.contains("max_source_lag_ms = \"1500\""),
            "{written}"
        );
        parse_config(&written, 18).expect("a rendered config must load");
    }

    /// `size_charges` is off unless set; set, it is the pair's table, which a reload sees
    /// change, which is written back as written, and which the backoffice refuses before
    /// writing with the parser's own message.
    #[test]
    fn size_charges_parse_into_the_pairs_table_and_refuse_a_bad_one() {
        let plain = parse_config(&pair_with(""), 18).unwrap();
        assert_eq!(plain.pairs[0].size_table, None);

        let body = "size_charges = \"10:0, 30:2, rest:5\"\n";
        let set = parse_config(&pair_with(body), 18).unwrap();
        assert_eq!(
            set.pairs[0].size_table,
            Some(SizeCharges::parse("10:0, 30:2, rest:5").unwrap())
        );
        assert_ne!(set.pairs, plain.pairs, "a reload sees the change");

        let raw: RawConfig = toml::from_str(&pair_with(body)).unwrap();
        let written = render_raw(&raw).unwrap();
        assert!(written.contains(body.trim_end()), "{written}");
        assert_eq!(parse_config(&written, 18).unwrap().pairs, set.pairs);
        let raw_plain: RawConfig = toml::from_str(&pair_with("")).unwrap();
        assert!(!render_raw(&raw_plain).unwrap().contains("size_charges"));

        let bad = "size_charges = \"10:3, 30:2\"\n";
        let err = format!(
            "{:#}",
            parse_config(&pair_with(bad), 18).map(|_| ()).unwrap_err()
        );
        assert!(err.contains("pair 1: invalid size_charges"), "{err}");
        assert!(err.contains("charges less than the row before it"), "{err}");
        let raw: RawConfig = toml::from_str(&pair_with(bad)).unwrap();
        let err = format!("{:#}", check_source_keys(&raw.pairs[0]).unwrap_err());
        assert!(err.contains("charges less than the row before it"), "{err}");
        let raw: RawConfig = toml::from_str(&pair_with(body)).unwrap();
        check_source_keys(&raw.pairs[0]).unwrap();
    }

    /// Each per-side key replaces `size_charges` on its side, which side that is following the
    /// pair's orientation: WETH/USDC's base sorts second, so takers selling it are side 1.
    #[test]
    fn per_side_size_charges_land_on_the_side_that_trades_the_base() {
        let parse = |text: &str| SizeTable::parse(text).unwrap();
        let both = "size_charges = \"10:0, rest:5\"\n";
        let selling = "size_charges_selling_base = \"2:0, rest:50\"\n";
        let buying = "size_charges_buying_base = \"rest:1\"\n";
        let tables = |body: String| {
            parse_config(&pair_with(&body), 18).unwrap().pairs[0]
                .size_table
                .clone()
        };

        assert_eq!(
            tables(format!("{both}{selling}")),
            Some(SizeCharges::by_side(parse("10:0, rest:5"), parse("2:0, rest:50")).unwrap())
        );
        assert_eq!(
            tables(format!("{selling}{buying}")),
            Some(SizeCharges::by_side(parse("rest:1"), parse("2:0, rest:50")).unwrap())
        );
        assert_eq!(
            tables(format!("{both}{buying}")),
            Some(SizeCharges::by_side(parse("rest:1"), parse("10:0, rest:5")).unwrap())
        );
        // A side set to what `size_charges` says is one table.
        assert_eq!(
            tables(format!(
                "{both}size_charges_buying_base = \"10:0, rest:5\"\n"
            )),
            Some(SizeCharges::parse("10:0, rest:5").unwrap())
        );

        // The base sorting first: takers selling it are side 0.
        let usdc_base = pair_with(&format!("{selling}{buying}")).replace(
            &format!("[\"{WETH}\", \"{USDC}\"]"),
            &format!("[\"{USDC}\", \"{WETH}\"]"),
        );
        assert_eq!(
            parse_config(&usdc_base, 18).unwrap().pairs[0].size_table,
            Some(SizeCharges::by_side(parse("2:0, rest:50"), parse("rest:1")).unwrap())
        );

        // Written back as written.
        let raw: RawConfig = toml::from_str(&pair_with(&format!("{selling}{buying}"))).unwrap();
        let written = render_raw(&raw).unwrap();
        assert!(written.contains(selling.trim_end()), "{written}");
        assert!(written.contains(buying.trim_end()), "{written}");

        for (body, why) in [
            (selling.to_owned(), "the other side needs its own"),
            (buying.to_owned(), "the other side needs its own"),
            (
                format!("{both}size_charges_selling_base = \"10:3, 30:2\"\n"),
                "invalid size_charges_selling_base",
            ),
            (
                format!(
                    "size_charges_selling_base = \"{}\"\nsize_charges_buying_base = \"{}\"\n",
                    (1..=7)
                        .map(|i| format!("{i}:{i}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    (1..=12)
                        .map(|i| format!("{i}:{i}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                "take 4 words together",
            ),
        ] {
            let err = format!(
                "{:#}",
                parse_config(&pair_with(&body), 18).map(|_| ()).unwrap_err()
            );
            assert!(err.contains(why), "{body}: {err}");
            let raw: RawConfig = toml::from_str(&pair_with(&body)).unwrap();
            let err = format!("{:#}", check_source_keys(&raw.pairs[0]).unwrap_err());
            assert!(err.contains(why), "{body}: {err}");
        }
    }

    #[test]
    fn source_checks_refuse_what_cannot_be_trusted() {
        let two = r#"
pricing = { kind = "feed", delta = "0.0005" }
sources = [{ venue = "okx", symbol = "ETH-USDC" }, { venue = "binance", symbol = "ETHUSDC" }]
"#;
        let cases = [
            (format!("{two}max_source_lag_ms = \"0\""), "is zero"),
            (
                format!("{two}max_source_lag_ms = \"-5\""),
                "not a whole number of milliseconds",
            ),
            (
                format!("{two}max_source_lag_ms = \"1.5\""),
                "not a whole number of milliseconds",
            ),
            (format!("{two}max_source_lag_ms = \"30001\""), "is above 30000"),
            // No venue whose frames carry a time: the `symbol` form (Binance alone), and
            // Binance beside a polled venue.
            (
                "symbol = \"ETHUSDC\"\nmax_source_lag_ms = \"1500\"".to_owned(),
                "none of this pair's venues (binance) stamps its frames",
            ),
            (
                "sources = [{ venue = \"binance\", symbol = \"ETHUSDC\" }, { venue = \"mexc\", symbol = \"ETHUSDC\" }]\nmax_source_lag_ms = \"1500\"".to_owned(),
                "none of this pair's venues (binance, mexc) stamps its frames",
            ),
            (
                "pricing = { kind = \"fixed\", mid = \"4000\", delta = \"0.0005\" }\nmax_source_lag_ms = \"1500\"".to_owned(),
                "this pair has none",
            ),
        ];
        for (body, expected) in cases {
            let err = format!(
                "{:#}",
                parse_config(&pair_with(&body), 18).map(|_| ()).unwrap_err()
            );
            assert!(err.contains(expected), "{body}: {err}");
        }
    }

    #[test]
    fn sources_refuse_what_cannot_be_averaged() {
        let cases = [
            (
                r#"
pricing = { kind = "feed" }
sources = [{ venue = "nasdaq", symbol = "ETH" }]"#,
                "unknown venue",
            ),
            (
                r#"
pricing = { kind = "feed" }
sources = [{ venue = "binance", symbol = "" }]"#,
                "has no symbol",
            ),
            (
                r#"
pricing = { kind = "feed" }
sources = [{ venue = "binance", symbol = "ETHUSDC", weight = "0" }]"#,
                "weight 0 is zero",
            ),
            (
                r#"
pricing = { kind = "feed" }
sources = [{ venue = "binance", symbol = "ETHUSDC", weight = "-1" }]"#,
                "invalid weight",
            ),
            (
                r#"
pricing = { kind = "feed" }
sources = [{ venue = "binance", symbol = "ETHUSDC", weight = "1000001" }]"#,
                "is above 1000000",
            ),
            (
                r#"
sources = [{ venue = "binance", symbol = "ETHUSDC" }, { venue = "binance", symbol = "ethusdc" }]
pricing = { kind = "feed", delta = "0.0005" }
"#,
                "repeats binance:ethusdc",
            ),
            (
                r#"
sources = [{ venue = "binance", symbol = "ETHUSDC" }, { venue = "binance", symbol = "ETHUSDT" }]
pricing = { kind = "feed", delta = "0.0005" }
min_sources = "3"
"#,
                "min_sources is 3 but there are 2",
            ),
            (
                r#"
sources = [{ venue = "binance", symbol = "ETHUSDC" }]
pricing = { kind = "feed", delta = "0.0005" }
min_sources = "0"
"#,
                "min_sources is 0",
            ),
            (
                r#"
pricing = { kind = "fixed", mid = "4000", delta = "0.0005" }
min_sources = "1"
"#,
                "min_sources needs sources",
            ),
        ];
        for (body, expected) in cases {
            let err = format!(
                "{:#}",
                parse_config(&pair_with(body), 18).map(|_| ()).unwrap_err()
            );
            assert!(
                err.contains(expected),
                "{body}\n  expected {expected:?} in: {err}"
            );
        }
        // One venue streams as one source; whether its spread may be copied is the feed
        // kind's rule (pricing/feed.rs), not the file's.
        let one = pair_with(
            r#"
pricing = { kind = "feed" }
sources = [{ venue = "binance", symbol = "ETHUSDC" }]"#,
        );
        let config = parse_config(&one, 18).unwrap();
        assert_eq!(config.pairs[0].pricing.kind, "feed");
        assert_eq!(
            config.pairs[0].feeds.as_ref().map(|f| f.sources.len()),
            Some(1)
        );
    }

    #[test]
    fn a_leftover_registry_setting_is_refused_and_says_where_updates_go() {
        let err =
            parse_raw("[settings]\nregistry = \"0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81\"\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("unknown field `registry`"), "{err}");
        assert!(err.contains("updates go to `target`"), "{err}");
    }

    #[test]
    fn the_endpoints_table_round_trips_as_a_sub_table() {
        let a = FileSettings {
            endpoints: [("binance".to_owned(), "wss://a".to_owned())].into(),
            ..FileSettings::default()
        };
        // Round trip through TOML as a sub-table.
        let text = toml::to_string(&a).unwrap();
        assert!(text.contains("[endpoints]"), "{text}");
        let back: FileSettings = toml::from_str(&text).unwrap();
        assert_eq!(back, a);
    }

    /// The shipped template must parse. `RawPair` is `deny_unknown_fields`, so a key
    /// documented in the example but never added to the struct — or renamed in one place
    /// and not the other — makes the file every operator starts from fail to load.
    #[test]
    fn the_example_config_parses() {
        let example = include_str!("../config.example.toml");
        // The template ships the zero address on purpose, which `parse_config` refuses;
        // substitute a real one so the rest of the file is what is under test.
        let text = example.replace(
            "0x0000000000000000000000000000000000000000",
            "0x1111111111111111111111111111111111111111",
        );
        let config = parse_config(&text, 18).expect("config.example.toml must parse");
        assert_eq!(config.pairs.len(), 3);
        // The builders moved into this file, so the template's own [[builder]] has to
        // survive the same strict parse the pairs do.
        assert_eq!(config.builders.len(), 1);
        assert_eq!(config.builders[0].name, "titan-eu");
        // And its [settings] table, which is read by a different pass and would otherwise
        // never be exercised by this test at all.
        let settings = parse_file_settings(&text).expect("[settings] must parse");
        assert_eq!(settings.mode.as_deref(), Some("builder"));
        assert_eq!(settings.requote_ms, Some(50));
        assert_eq!(settings.metrics_addr.as_deref(), Some("127.0.0.1:9464"));

        // The commented-out volatile pair is the documentation of those keys, so it has to
        // parse too.
        let with_volatile = with_example_pair(&text, "# The same pair priced as a volatile one");
        let config = parse_config(&with_volatile, 18).expect("the volatile example must parse");
        let volatile = config
            .pairs
            .iter()
            .find(|pair| pair.pricing.kind == "volatile")
            .expect("one pair is volatile");
        assert_eq!(
            volatile.feeds.as_ref(),
            Some(&Feeds::single_binance("ETHUSDC"))
        );
        assert!(volatile.breaker.is_some());
    }

    /// The template with the commented-out `[[pairs]]` example that follows `marker`
    /// uncommented (one level; its own commented defaults stay comments), in place of the
    /// live WETH/USDC pair it duplicates.
    fn with_example_pair(text: &str, marker: &str) -> String {
        let start = text
            .find(marker)
            .unwrap_or_else(|| panic!("the template has no {marker:?} example"));
        let block_start = start + text[start..].find("# [[pairs]]").unwrap();
        let block_end = block_start + text[block_start..].find("\n\n").unwrap();
        let uncommented: String = text[block_start..block_end]
            .lines()
            .map(|line| format!("{}\n", line.strip_prefix("# ").unwrap_or(line)))
            .collect();
        let live_start = text.find("\n[[pairs]]\n# WETH, USDC.").unwrap() + 1;
        let live_end = live_start + text[live_start..].find("\n\n").unwrap();
        format!(
            "{}{}{}",
            &text[..live_start],
            uncommented,
            &text[live_end..]
        )
    }

    /// The commented-out custom pair documents `[pairs.pricing]`, so it parses: into a
    /// custom source naming its kind, holding its stanza, and keeping its reference market.
    #[test]
    fn the_example_custom_pair_parses() {
        let text = include_str!("../config.example.toml").replace(
            "0x0000000000000000000000000000000000000000",
            "0x1111111111111111111111111111111111111111",
        );
        let with_custom = with_example_pair(
            &text,
            "# A pair priced by a pricing kind a binary registered",
        );
        let config = parse_config(&with_custom, 18).expect("the custom example must parse");
        let custom = config
            .pairs
            .iter()
            .find(|pair| pair.pricing.kind == "skewed")
            .expect("one pair is custom");
        assert_eq!(
            custom.pricing.config.get("half_spread"),
            Some(&toml::Value::Float(0.0005))
        );
        assert_eq!(
            custom.feeds.as_ref(),
            Some(&Feeds::single_binance("ETHUSDC"))
        );
    }

    /// The writer's whole promise: what it renders, the loader reads back identically. A
    /// field added to a raw type and forgotten by the writer would silently drop an
    /// operator's setting on the next backoffice edit; this is what catches that.
    #[test]
    fn a_rendered_config_round_trips() {
        let text = format!(
            r#"
target = "{TARGET}"

[settings]
mode = "builder"
rpc_url = "https://rpc.example"
requote_ms = 25
metrics_addr = "127.0.0.1:9464"
backoffice_addr = "100.1.2.3:8088"
disable_cross_region = true

[[pairs]]
tokens  = ["{WETH}", "{USDC}"]
symbol  = "ETHUSDC"
min_mid = "0.0001"
max_mid = "0.001"
max_deviation = "0.02"
key_env = "K_WETH_USDC"
pricing = {{ kind = "feed", delta = "0.0005" }}

[[pairs]]
tokens  = ["{USDC}", "{USDT}"]
key_env = "K_USDC_USDT"
allow_symbol_mismatch = true
pricing = {{ kind = "fixed", mid = "1", delta = "0" }}

[[builder]]
name = "titan-eu"
endpoint = "wss://eu.example/ws"
api_key = "k"
disable_cross_region = false
"#
        );
        let original: RawConfig = toml::from_str(&text).unwrap();
        let rendered = render_raw(&original).unwrap();
        let again: RawConfig = toml::from_str(&rendered).unwrap();

        assert_eq!(original.target, again.target);
        assert_eq!(original.settings, again.settings);
        assert_eq!(original.pairs, again.pairs);
        assert_eq!(original.builders, again.builders);
        // And what it renders is still a config the real loader accepts, not merely one
        // that deserializes into the raw types.
        parse_config(&rendered, 18).expect("a rendered config must load");
    }

    /// An unset optional key must be absent from the output, not present and empty. TOML
    /// has no null, so the difference is between a file that loads and one that does not.
    #[test]
    fn the_writer_omits_what_was_never_set() {
        let text = format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
        );
        let rendered = render_raw(&toml::from_str::<RawConfig>(&text).unwrap()).unwrap();
        for absent in [
            "[settings]",
            "[[builder]]",
            "min_mid",
            "max_mid",
            "max_deviation",
            "mid =",
            "allow_symbol_mismatch",
        ] {
            assert!(!rendered.contains(absent), "{absent} in:\n{rendered}");
        }
        parse_config(&rendered, 18).expect("a minimal rendered config must load");
    }

    /// A halted pair is kept and validated but not run, and its vault is still watched.
    #[test]
    fn a_halted_pair_is_parsed_but_not_run() {
        let text = format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"A\"\nhalted = true\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nkey_env = \"B\"\npricing = {{ kind = \"fixed\", mid = \"1\", delta = \"0\" }}\n"
        );
        let config = parse_config(&text, 18).unwrap();
        assert_eq!(config.pairs.len(), 1);
        assert_eq!(config.pairs[0].key_env, "B");
        assert_eq!(config.halted.len(), 1);
        assert_eq!(config.halted[0].key_env, "A");
        assert_eq!(config.vault_pairs().len(), 2);

        // The flag round-trips, and an unhalted pair writes no `halted` key at all.
        let rendered = render_raw(&toml::from_str::<RawConfig>(&text).unwrap()).unwrap();
        assert_eq!(rendered.matches("halted = true").count(), 1, "{rendered}");
        assert!(!rendered.contains("halted = false"), "{rendered}");
    }

    /// A `halt_reason` left on a pair that is not halted (a hand edit, or a resume that kept
    /// it) says nothing the pair acts on, so it is not part of what a reload diffs: adding
    /// or removing one must not restart a quoting lane, withdrawing it and redialling.
    #[test]
    fn a_running_pairs_stale_halt_reason_restarts_nothing() {
        let stanza = |tail: &str| {
            format!(
                "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nkey_env = \"B\"\n{tail}\npricing = {{ kind = \"fixed\", mid = \"1\", delta = \"0\" }}\n"
            )
        };
        let running = parse_config(&stanza("halt_reason = \"desk\"\n"), 18).unwrap();
        let desired = parse_config(&stanza(""), 18).unwrap();
        let running: std::collections::BTreeMap<U256, PairSpec> = running
            .pairs
            .into_iter()
            .map(|spec| (spec.lane, spec))
            .collect();
        let actions = crate::reload::plan(
            &running,
            &desired.pairs,
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
            false,
        );
        assert!(actions.is_empty(), "{actions:?}");
        assert!(running.values().all(|spec| spec.halt_reason.is_none()));

        // A halted pair keeps its reason, for the reload line that stops it.
        let halted = parse_config(&stanza("halted = true\nhalt_reason = \"desk\"\n"), 18).unwrap();
        assert_eq!(halted.halted[0].halt_reason.as_deref(), Some("desk"));
    }

    /// A halted pair still counts against its lane and key: resuming it must not produce a
    /// config the loader would then refuse.
    #[test]
    fn a_halted_pair_still_claims_its_lane() {
        let text = format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"A\"\nhalted = true\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"B\"\npricing = {{ kind = \"feed\" }}\n"
        );
        assert!(parse_config(&text, 18).is_err());
    }

    /// A fresh host whose configuration is going to arrive through the backoffice starts
    /// from a file with no pairs in it. Refusing that would leave the operator with no page
    /// to add the pairs on, which is the one thing the exception exists to prevent.
    #[test]
    fn an_empty_pair_list_loads_only_when_it_is_allowed() {
        let text = format!("target = \"{TARGET}\"\npairs = []\n");

        let err = parse_err(&text, 18);
        assert!(err.contains("no pairs configured"), "{err}");

        let config = parse_config_with(&text, 18, true).expect("allowed, for a fresh host");
        assert!(config.pairs.is_empty());
        assert!(config.builders.is_empty());
        // And the target is still checked: an empty config is a starting point, not an
        // unvalidated one.
        assert!(!config.target.is_zero());
    }

    /// The exception is about the pair list and nothing else. A zero target in an otherwise
    /// empty file is still the unedited template, and still refused.
    #[test]
    fn allowing_an_empty_pair_list_does_not_relax_anything_else() {
        let zero = "target = \"0x0000000000000000000000000000000000000000\"\npairs = []\n";
        let err = match parse_config_with(zero, 18, true) {
            Ok(_) => panic!("the zero target must still be refused"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("zero address"), "{err}");
    }

    /// A file with no `[settings]` table must still load, because that is exactly what the
    /// local `make` targets pass: they drive every setting from the command line.
    #[test]
    fn a_config_without_settings_reads_as_all_defaults() {
        let settings = parse_file_settings(&three_pair_toml()).unwrap();
        assert_eq!(settings, FileSettings::default());
    }

    /// The settings table is read by its own pass, so a typo there would be invisible to
    /// `parse_config`'s strict parse unless this one is strict too.
    #[test]
    fn a_misspelled_setting_is_rejected() {
        let text = format!("{}\n[settings]\nrequote_millis = 50\n", three_pair_toml());
        let err = format!("{:#}", parse_file_settings(&text).unwrap_err());
        assert!(err.contains("requote_millis"), "{err}");
    }

    /// Inside an enclave a parse error goes to the host, which must not read the config's
    /// secrets: the line it is on is not quoted, only where it is. A builder's `api_key` with
    /// its closing quote missing, misspelled, or given twice each put the key on that line.
    #[test]
    fn a_parse_error_unquoted_names_the_place_and_not_the_line() {
        const KEY: &str = "tb_live_9f8e7d6c5b4a3210";
        let builder = |line: &str| {
            format!(
                "{}\n[[builder]]\nname = \"titan\"\nendpoint = \"wss://eu.rpc.titanbuilder.xyz\"\n{line}\n",
                three_pair_toml()
            )
        };
        for (line, says) in [
            (format!("api_key = \"{KEY}"), "invalid basic string"),
            (format!("apikey = \"{KEY}\""), "unknown field `apikey`"),
            (
                format!("api_key = \"{KEY}\"\napi_key = \"{KEY}\""),
                "duplicate key",
            ),
        ] {
            let text = builder(&line);
            let err = toml::from_str::<RawConfig>(&text).unwrap_err();
            let quoted = describe_toml_error(&err, &text, true);
            assert!(quoted.contains(KEY), "toml quotes the line: {quoted}");
            let cut = describe_toml_error(&err, &text, false);
            assert!(!cut.contains(KEY), "{cut}");
            assert!(cut.contains(says), "{cut}");
            let at = text.lines().position(|l| l.contains(KEY)).unwrap()
                + 1
                + usize::from(says == "duplicate key");
            assert!(cut.starts_with(&format!("at line {at}, column ")), "{cut}");
        }
    }

    /// The hint for a pricing key that moved still reads the message once the line is cut.
    #[test]
    fn the_moved_pricing_key_hint_survives_the_cut() {
        let text = "[[pairs]]\nmid = \"1\"\n";
        let err = toml::from_str::<RawConfig>(text).unwrap_err();
        let cut = describe_toml_error(&err, text, false);
        assert!(cut.contains("unknown field `mid`"), "{cut}");
    }

    /// Builders live in the same file as the pairs now. The shape rules that used to run
    /// over `builders.toml` have to run over this list too, or a typo in the merged file
    /// reaches a connect attempt instead of failing at load.
    #[test]
    fn builders_in_the_config_file_are_validated() {
        let good = format!(
            "{}\n[[builder]]\nname = \"titan-eu\"\nendpoint = \"wss://eu.example/ws\"\napi_key = \"k\"\n",
            three_pair_toml()
        );
        let config = parse_config(&good, 18).unwrap();
        assert_eq!(config.builders.len(), 1);
        assert_eq!(config.builders[0].endpoint, "wss://eu.example/ws");

        let cases = [
            (
                "https endpoint",
                "https://eu.example/ws",
                "k",
                "must be ws or wss",
            ),
            ("empty api_key", "wss://eu.example/ws", "", "empty api_key"),
        ];
        for (case, endpoint, api_key, expected) in cases {
            let text = format!(
                "{}\n[[builder]]\nname = \"b\"\nendpoint = \"{endpoint}\"\napi_key = \"{api_key}\"\n",
                three_pair_toml()
            );
            let err = parse_err(&text, 18);
            assert!(err.contains(expected), "{case}: {err}");
        }
    }

    /// Inside an enclave the host carries the connection, so a plaintext builder would hand
    /// it the api_key: refused wherever a list is checked, not just at startup.
    #[test]
    fn inside_an_enclave_a_builder_must_be_wss() {
        let builder = |endpoint: &str| BuilderConfig {
            name: "b".into(),
            endpoint: endpoint.into(),
            api_key: "k".into(),
            disable_cross_region: None,
        };
        validate_builders_in(&[builder("ws://127.0.0.1:9000/ws")], false)
            .expect("outside an enclave a local ws:// builder is fine");
        validate_builders_in(&[builder("wss://eu.example/ws")], true).unwrap();
        let err = validate_builders_in(&[builder("ws://eu.example:443/ws")], true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("use wss://"), "{err}");
    }

    /// Node mode has no builders and must not be forced to declare any: whether an empty
    /// list is fatal is the mode's call, made where the mode is known.
    #[test]
    fn a_config_with_no_builders_parses() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        assert!(config.builders.is_empty());
    }

    /// Each rejection is a config mistake that would otherwise publish wrong prices or
    /// silently quote fewer pairs than the operator believes.
    #[test]
    fn rejects_malformed_configs() {
        let cases: Vec<(&str, String)> = vec![
            (
                "empty pairs list",
                format!("target = \"{TARGET}\"\npairs = []\n"),
            ),
            (
                // Every pair prices through a kind; a pair that names none has no price.
                "no pricing stanza",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\n"
                ),
            ),
            (
                "pricing stanza without a kind",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ delta = \"0.0005\" }}\n"
                ),
            ),
            (
                "one token",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "three tokens",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\", \"{WETH}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "identical tokens",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDC}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "duplicate lane across pairs (declared in opposite orders)",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"A\"\nkey_env = \"K1\"\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{USDT}\", \"{USDC}\"]\nsymbol = \"B\"\nkey_env = \"K2\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Otherwise a completely valid pair, plus one unknown key — isolating
                // deny_unknown_fields from any other rejection reason.
                "unknown key",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\nextra = 1\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Same isolation, but the stray key sits beside `target`, not inside
                // the pair — exercising RawConfig's deny_unknown_fields specifically
                // rather than RawPair's (covered by "unknown key" above).
                "unknown key at top level",
                format!(
                    "target = \"{TARGET}\"\nextra = 1\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "missing key_env",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Present but empty, unlike "missing key_env" above: serde is happy
                // with an empty String, so this must fail our own ensure!, not
                // deserialization.
                "empty key_env",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "lowercase key_env name",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"k_usdc\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "duplicate key_env across pairs",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"A\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{WBTC}\", \"{USDC}\"]\nsymbol = \"B\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                "bad target address",
                format!(
                    "target = \"0x123\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Nothing could ever be published, so this can only be a transposition.
                "min_mid above max_mid",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nmin_mid = \"2\"\nmax_mid = \"1\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Parses as an address, so only an explicit rule rejects it — and it is
                // what config.example.toml ships, so it is the value an unedited template
                // carries into a run.
                "zero-address target",
                format!(
                    "target = \"0x0000000000000000000000000000000000000000\"\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
            (
                // Only the target address was covered above; this exercises
                // parse_address on the token path instead.
                "malformed token address",
                format!(
                    "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"0x123\", \"{USDT}\"]\nsymbol = \"X\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
                ),
            ),
        ];
        for (name, text) in cases {
            assert!(
                parse_config(&text, 18).is_err(),
                "expected rejection for: {name}"
            );
        }
    }

    #[test]
    fn bounds_price_decimals_only_when_a_pair_inverts() {
        // WETH/USDC inverts, so squaring the scale must fit a uint256: d <= 38.
        let inverting = three_pair_toml();
        assert!(parse_config(&inverting, 38).is_ok());
        assert!(parse_config(&inverting, 39).is_err());

        // With no inverted pair the looser existing cap applies.
        let direct = format!(
            "target = \"{TARGET}\"\n[[pairs]]\ntokens = [\"{WBTC}\", \"{USDC}\"]\nsymbol = \"BTCUSDC\"\nkey_env = \"K\"\npricing = {{ kind = \"feed\" }}\n"
        );
        assert!(parse_config(&direct, 39).is_ok());
    }

    // Well-known anvil test keys (public, not secrets): mnemonic indices 0, 2 and 3.
    const KEY0: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const KEY2: &str = "0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";
    const KEY3: &str = "0x7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6";
    const ADDR0: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

    #[test]
    fn resolves_one_distinct_key_per_pair() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        let pairs = resolve_pairs(config, |name| match name {
            "K_WETH_USDC" => Some(KEY0.to_owned()),
            "K_WBTC_USDC" => Some(KEY2.to_owned()),
            "K_USDC_USDT" => Some(KEY3.to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(pairs.len(), 3);
        assert_eq!(
            format!("{:#x}", pairs[0].pair.signer.address()),
            ADDR0.to_lowercase()
        );
        // Every pair has its own address, which is what keeps their nonces independent.
        let mut addresses: Vec<_> = pairs.iter().map(|p| p.pair.signer.address()).collect();
        addresses.sort();
        addresses.dedup();
        assert_eq!(addresses.len(), 3);
        // The feed's orientation rides alongside the pair, for the feed it spawns.
        assert!(pairs[0].invert, "WETH/USDC inverts");
        assert_eq!(
            pairs[0].feeds.as_ref(),
            Some(&Feeds::single_binance("ETHUSDC"))
        );
    }

    #[test]
    fn rejects_two_pairs_resolving_to_the_same_address() {
        // Distinct variable names, same key: still a nonce collision, so still rejected.
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        let err = resolve_pairs(config, |_| Some(KEY0.to_owned())).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("same address"), "unexpected error: {msg}");
        // The key value itself must never appear in an error.
        assert!(
            !msg.contains(KEY0.trim_start_matches("0x")),
            "error leaked a key"
        );
    }

    #[test]
    fn reports_unset_and_invalid_keys_per_pair_without_aborting() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        let results = resolve_keys(&config, |name| match name {
            "K_WETH_USDC" => Some(KEY0.to_owned()),
            "K_WBTC_USDC" => Some("not-a-key".to_owned()),
            _ => None,
        });
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok());
        let invalid = format!("{:#}", results[1].as_ref().unwrap_err());
        assert!(
            invalid.contains("K_WBTC_USDC"),
            "unexpected error: {invalid}"
        );
        let unset = format!("{:#}", results[2].as_ref().unwrap_err());
        assert!(unset.contains("not set"), "unexpected error: {unset}");
    }

    #[test]
    fn a_run_refuses_to_start_when_any_key_is_unset() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        let err = resolve_pairs(config, |_| None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not set"), "unexpected error: {msg}");
        // Pins the failure to the specific pair, not just to the "unset" rule in the
        // abstract — catches a future change that resolved pairs out of order or
        // reported a different one first.
        assert!(
            msg.contains("K_WETH_USDC"),
            "should name the first unresolved pair: {msg}"
        );
    }

    #[test]
    fn key_errors_never_leak_the_value() {
        let config = parse_config(&three_pair_toml(), 18).unwrap();
        let secret = "0xdeadbeef";
        let results = resolve_keys(&config, |_| Some(secret.to_owned()));
        for result in &results {
            let msg = format!("{:#}", result.as_ref().unwrap_err());
            assert!(!msg.contains("deadbeef"), "error leaked a key: {msg}");
        }
    }

    // ---------------------------------------------------------------------
    // Per-pair circuit breaker (`max_deviation`)
    // ---------------------------------------------------------------------

    /// `parse_config`'s error, rendered with its context chain. A helper because `Config`
    /// does not derive `Debug`, so `unwrap_err` is unavailable on its `Result`.
    fn parse_err(toml_text: &str, price_decimals: u32) -> String {
        match parse_config(toml_text, price_decimals) {
            Ok(_) => panic!("expected a parse error, got a config"),
            Err(err) => format!("{err:#}"),
        }
    }

    /// One pair, with whatever breaker keys the test is about.
    fn breaker_toml(keys: &str) -> String {
        format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"USDCUSDT\"\nkey_env = \"K\"\n{keys}\npricing = {{ kind = \"feed\" }}\n"
        )
    }

    /// The reason the threshold is per pair and not per process: a run quoting both a
    /// stablecoin and a volatile pair needs two different numbers, and one global setting
    /// would have to be loose enough for the looser pair — which is the pair the guard is
    /// for. Each row's own value must survive parsing independently.
    #[test]
    fn each_pair_carries_its_own_deviation_threshold() {
        let toml = format!(
            "target = \"{TARGET}\"\n\n\
             [[pairs]]\ntokens = [\"{WBTC}\", \"{USDC}\"]\nsymbol = \"BTCUSDC\"\nkey_env = \"K_WBTC\"\nmax_deviation = \"0.02\"\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"USDCUSDT\"\nkey_env = \"K_USDC\"\nmax_deviation = \"0.002\"\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"K_WETH\"\npricing = {{ kind = \"feed\" }}\n"
        );
        let config = parse_config(&toml, 6).unwrap();

        let volatile = config.pairs[0].breaker.unwrap();
        assert_eq!(volatile.threshold_scaled, Some(U256::from(20_000))); // 0.02 at 1e6
        let stable = config.pairs[1].breaker.unwrap();
        assert_eq!(stable.threshold_scaled, Some(U256::from(2_000))); // 0.002 at 1e6
        assert_eq!(stable.scale(), U256::exp10(6));
        // Unset is the default: a pair that declares nothing is simply unguarded.
        assert!(config.pairs[2].breaker.is_none());
    }

    /// A zero threshold trips on the second price and halts the pair, so a run that
    /// looks configured would quote nothing. Includes the case that matters more in
    /// practice: a nonzero fraction too fine to express at the configured decimals.
    #[test]
    fn a_zero_max_deviation_is_refused() {
        let err = parse_err(&breaker_toml("max_deviation = \"0\"\n"), 18);
        assert!(err.contains("zero"), "{err}");
        let err = parse_err(&breaker_toml("max_deviation = \"0.0000001\"\n"), 6);
        assert!(err.contains("zero"), "{err}");
    }

    /// Regression test for the missing upper bound found in review. Every doc about this
    /// setting speaks in percentages, so `"2"` for 2% is the natural slip — and it means
    /// 200%, leaving the pair unguarded while its config claims otherwise. The error has
    /// to say what the number was read as, or the operator just retypes it.
    #[test]
    fn a_max_deviation_of_one_or_more_is_refused() {
        let err = parse_err(&breaker_toml("max_deviation = \"2\"\n"), 6);
        assert!(err.contains("200.00%"), "must show how it was read: {err}");
        assert!(err.contains("0.02"), "must show the intended form: {err}");
        // 100% exactly is refused too: a mid cannot move more than that downwards, so the
        // guard would only ever fire on a price more than doubling.
        assert!(parse_err(&breaker_toml("max_deviation = \"1\"\n"), 6).contains("100.00%"));
        // Just below the boundary is a legitimate, if very loose, threshold.
        assert!(parse_config(&breaker_toml("max_deviation = \"0.99\"\n"), 6).is_ok());
    }

    /// A threshold with more digits than `--price-decimals` can hold would be silently
    /// truncated — `0.0000015` at 6 decimals becomes 0.000001, a third tighter than
    /// configured — and a guard whose real threshold differs from its configured one is
    /// the misconfiguration this setting's other refusals exist to prevent.
    #[test]
    fn a_max_deviation_finer_than_the_price_decimals_is_refused() {
        let err = parse_err(&breaker_toml("max_deviation = \"0.0000015\"\n"), 6);
        assert!(
            err.contains("6 decimals"),
            "must name the scale it cannot fit: {err}"
        );
        // Trailing zeros are not precision: this is exactly representable.
        assert!(parse_config(&breaker_toml("max_deviation = \"0.0200000000\"\n"), 6).is_ok());
    }

    /// A fixed mid is the same number every tick, so a breaker on it is a contradiction —
    /// and one that would otherwise leave the operator believing the pair is guarded.
    #[test]
    fn max_deviation_requires_a_streamed_price() {
        let toml = format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nkey_env = \"K\"\nmax_deviation = \"0.02\"\npricing = {{ kind = \"fixed\", mid = \"0.9998\", delta = \"0.0005\" }}\n"
        );
        let err = parse_err(&toml, 6);
        assert!(err.contains("symbol"), "must say what to do instead: {err}");
    }

    /// The breaker no longer re-arms on a timer, so the window that used to configure
    /// that is gone. A config still carrying it must fail rather than start with a key
    /// that silently does nothing — `deny_unknown_fields` is what makes that automatic.
    #[test]
    fn a_leftover_stability_window_is_refused() {
        let err = parse_err(
            &breaker_toml("max_deviation = \"0.02\"\nbreaker_stability_secs = 30\n"),
            6,
        );
        assert!(err.contains("breaker_stability_secs"), "{err}");
    }

    /// The errors are indexed like every other pair error, from one as a person counts
    /// `[[pairs]]` tables, so a file with several rows says which one to edit.
    #[test]
    fn a_breaker_error_names_the_pair_it_came_from() {
        let toml = format!(
            "target = \"{TARGET}\"\n\n\
             [[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"K_WETH\"\npricing = {{ kind = \"feed\" }}\n[[pairs]]\ntokens = [\"{USDC}\", \"{USDT}\"]\nsymbol = \"USDCUSDT\"\nkey_env = \"K_USDC\"\nmax_deviation = \"nope\"\npricing = {{ kind = \"feed\" }}\n"
        );
        let err = parse_err(&toml, 6);
        assert!(err.contains("pair 2"), "{err}");
        assert!(err.contains("max_deviation"), "{err}");
    }

    /// The window is written in blocks and resolved to seconds at parse time, because the
    /// feed task that judges samples has no block awareness.
    #[test]
    fn a_window_is_resolved_from_blocks_to_seconds() {
        let text = breaker_toml(
            "max_deviation = \"0.02\"\nmax_deviation_window = \"0.20\"\n\
             max_deviation_window_blocks = \"1000\"\n",
        );
        let window = parse_config(&text, 18).unwrap().pairs[0]
            .breaker
            .unwrap()
            .window
            .expect("both window keys set");
        assert_eq!(window.blocks, 1000);
        assert_eq!(
            window.span,
            std::time::Duration::from_secs(1000 * crate::update::BLOCK_TIME_SECS)
        );
    }

    /// A threshold with no length, or a length with no threshold, is a guard that cannot
    /// fire — the same failure the zero check refuses.
    #[test]
    fn the_two_window_keys_are_required_together() {
        let err = parse_err(&breaker_toml("max_deviation_window = \"0.20\"\n"), 18);
        assert!(err.contains("max_deviation_window_blocks"), "{err}");
        let err = parse_err(
            &breaker_toml("max_deviation_window_blocks = \"1000\"\n"),
            18,
        );
        assert!(err.contains("max_deviation_window"), "{err}");
    }

    /// A pair with only the window keys still gets a breaker. Without the gate change the
    /// old early return leaves it unguarded while its config says otherwise.
    #[test]
    fn a_window_alone_still_builds_a_breaker() {
        let text = breaker_toml(
            "max_deviation_window = \"0.20\"\nmax_deviation_window_blocks = \"1000\"\n",
        );
        let breaker = parse_config(&text, 18).unwrap().pairs[0]
            .breaker
            .expect("a window alone arms the breaker");
        assert_eq!(breaker.threshold_scaled, None);
        assert!(breaker.window.is_some());
    }

    /// The cap catches an extra digit before it allocates an hours-long buffer.
    #[test]
    fn an_implausible_block_count_is_refused() {
        let err = parse_err(
            &breaker_toml(
                "max_deviation_window = \"0.20\"\nmax_deviation_window_blocks = \"100000\"\n",
            ),
            18,
        );
        assert!(err.contains("7200"), "{err}");
    }

    /// The windowed threshold inherits every check the tick threshold already has.
    #[test]
    fn the_window_threshold_is_validated_like_the_tick_threshold() {
        for (keys, expected) in [
            ("max_deviation_window = \"0\"\n", "zero"),
            ("max_deviation_window = \"20\"\n", "fraction"),
        ] {
            let text = breaker_toml(&format!("{keys}max_deviation_window_blocks = \"1000\"\n"));
            let err = parse_err(&text, 18);
            assert!(err.contains(expected), "{keys} gave {err}");
        }
    }

    /// A feed pair with `guards` written after its keys, the way an operator would.
    fn with_guards(guards: &str) -> String {
        format!(
            "target = \"{TARGET}\"\n\n[[pairs]]\ntokens = [\"{WETH}\", \"{USDC}\"]\nsymbol = \"ETHUSDC\"\nkey_env = \"K_WETH_USDC\"\npricing = {{ kind = \"feed\" }}\n{guards}[[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
        )
    }

    /// Guard stanzas are kept as written, `kind` included, in file order: the order they
    /// run in after the deviation guard, and what a reload compares.
    #[test]
    fn a_guards_stanza_parses_in_order() {
        let config = parse_config(
            &with_guards(
                "[[pairs.guards]]\nkind = \"dispersion\"\nmax_spread = \"0.003\"\n\
                 [[pairs.guards]]\nkind = \"cap\"\nlimit = 2\n",
            ),
            18,
        )
        .expect("parses");
        let guards = &config.pairs[0].guards;
        assert_eq!(
            guards.iter().map(|g| g.kind.as_str()).collect::<Vec<_>>(),
            ["dispersion", "cap"]
        );
        assert_eq!(
            guards[0].config.get("max_spread").and_then(|v| v.as_str()),
            Some("0.003")
        );
        assert_eq!(
            guards[0].config.get("kind").and_then(|v| v.as_str()),
            Some("dispersion"),
            "kept as written, kind included"
        );
        assert_eq!(
            guards[1].config.get("limit").and_then(|v| v.as_integer()),
            Some(2)
        );
        let none = parse_config(&with_guards(""), 18).expect("parses");
        assert!(none.pairs[0].guards.is_empty());
    }

    #[test]
    fn a_guard_stanza_without_kind_is_refused() {
        let err = format!(
            "{:#}",
            parse_config(
                &with_guards("[[pairs.guards]]\nmax_spread = \"0.003\"\n"),
                18
            )
            .err()
            .expect("refused")
        );
        assert!(
            err.contains("[[pairs.guards]]") && err.contains("kind"),
            "{err}"
        );
        let err = format!(
            "{:#}",
            parse_config(&with_guards("[[pairs.guards]]\nkind = 7\n"), 18)
                .err()
                .expect("refused")
        );
        assert!(err.contains("must be a string"), "{err}");
    }

    /// The deviation guard is configured with its own keys; naming it in a stanza is refused
    /// pointing at them, so a reserved name never reads as an unknown kind.
    #[test]
    fn the_deviation_guard_cannot_be_a_stanza() {
        let err = format!(
            "{:#}",
            parse_config(&with_guards("[[pairs.guards]]\nkind = \"deviation\"\n"), 18)
                .err()
                .expect("refused")
        );
        assert!(err.contains("max_deviation"), "{err}");
    }

    #[test]
    fn a_guard_kind_repeated_on_one_pair_is_refused() {
        let err = format!(
            "{:#}",
            parse_config(
                &with_guards(
                    "[[pairs.guards]]\nkind = \"cap\"\n[[pairs.guards]]\nkind = \"cap\"\n"
                ),
                18
            )
            .err()
            .expect("refused")
        );
        assert!(err.contains("`cap`") && err.contains("twice"), "{err}");
    }

    /// The backoffice's serde round-trip keeps a stanza it cannot interpret, so an operator
    /// editing an unrelated field through the API does not lose a guard.
    #[test]
    fn the_backoffice_round_trip_keeps_a_guards_stanza() {
        let text = with_guards("[[pairs.guards]]\nkind = \"dispersion\"\nmax_spread = \"0.003\"\n");
        let original: RawConfig = toml::from_str(&text).unwrap();
        let rendered = render_raw(&original).unwrap();
        let again: RawConfig = toml::from_str(&rendered).unwrap();
        assert_eq!(original.pairs[0].guards, again.pairs[0].guards);
        assert_eq!(
            parse_config(&rendered, 18)
                .expect("a rendered config must load")
                .pairs[0]
                .guards
                .len(),
            1
        );
    }

    /// Every pair names its pricing kind in a `[pairs.pricing]` stanza, kept as written for
    /// the kind table to read and a reload to diff; the kinds this crate ships are
    /// configured like any other. The pair's market stays the pair's.
    #[test]
    fn a_pair_names_its_pricing_kind_and_keeps_the_stanza_as_written() {
        let text = format!(
            r#"
target = "{TARGET}"
[[pairs]]
tokens  = ["{USDC}", "{USDT}"]
key_env = "K"
pricing = {{ kind = "fixed", mid = "0.9998", delta = "0.0005" }}
"#
        );
        let config = parse_config(&text, 18).unwrap();
        let pair = &config.pairs[0];
        assert_eq!(pair.pricing.kind, "fixed");
        assert_eq!(
            pair.pricing.config.get("mid"),
            Some(&toml::Value::String("0.9998".to_owned()))
        );
        assert!(pair.feeds.is_none(), "no symbol or sources: no market");

        let streamed = parse_config(tests_support::CUSTOM, 18).unwrap();
        assert_eq!(streamed.pairs[0].pricing.kind, "skewed");
        assert_eq!(
            streamed.pairs[0]
                .pricing
                .config
                .get("half_spread")
                .and_then(|v| v.as_float()),
            Some(0.0005)
        );
        assert!(
            streamed.pairs[0].feeds.is_some(),
            "symbol stays the reference market"
        );
    }

    /// A volatile stanza streams like any pair with a symbol, so it may carry a breaker;
    /// what its knobs mean is the kind's business (pricing/volatile.rs).
    #[test]
    fn a_volatile_stanza_streams_and_may_carry_a_breaker() {
        let text = format!(
            r#"
target = "{TARGET}"
[[pairs]]
tokens  = ["{WETH}", "{USDC}"]
symbol  = "ETHUSDC"
key_env = "K"
max_deviation = "0.02"
pricing = {{ kind = "volatile", gamma = "0.1", k = "700", kappa = "1" }}
"#
        );
        let config = parse_config(&text, 18).unwrap();
        assert_eq!(config.pairs[0].pricing.kind, "volatile");
        assert_eq!(
            config.pairs[0].feeds.as_ref(),
            Some(&Feeds::single_binance("ETHUSDC"))
        );
        assert!(config.pairs[0].breaker.is_some());
    }

    /// The pricing keys that used to sit on the pair are refused there with a pointer to
    /// the stanza, and a stanza without a kind names what is missing.
    #[test]
    fn a_pairs_pricing_keys_live_in_its_stanza() {
        let mixed = tests_support::CUSTOM.replace(
            "key_env = \"UPDATER_KEY_WETH_USDC\"",
            "key_env = \"UPDATER_KEY_WETH_USDC\"\ndelta = \"0.001\"",
        );
        let err = format!("{:#}", parse_config(&mixed, 18).err().expect("refused"));
        assert!(
            err.contains("[pairs.pricing]") && err.contains("delta"),
            "{err}"
        );
        let err = format!(
            "{:#}",
            parse_config(
                &tests_support::CUSTOM.replace("kind = \"skewed\"\n", ""),
                18
            )
            .err()
            .expect("refused")
        );
        assert!(err.contains("kind"), "{err}");
    }
}

#[cfg(test)]
mod builders_tests {
    use super::*;

    const TWO: &str = r#"
        [[builder]]
        name = "titan"
        endpoint = "wss://eu.rpc.titanbuilder.xyz/ws/sendquoteupdate"
        api_key = "tb_live_key"

        [[builder]]
        name = "buildernet"
        endpoint = "wss://relay.buildernet.org/ws/sendquoteupdate"
        api_key = "bn_key"
        disable_cross_region = true
    "#;

    #[test]
    fn parses_several_builders() {
        let config = BuildersConfig::parse(TWO).unwrap();
        assert_eq!(config.builders.len(), 2);
        assert_eq!(config.builders[0].name, "titan");
        assert_eq!(
            config.builders[0].endpoint,
            "wss://eu.rpc.titanbuilder.xyz/ws/sendquoteupdate"
        );
        assert_eq!(config.builders[0].api_key, "tb_live_key");
        assert_eq!(config.builders[0].disable_cross_region, None);
        assert_eq!(config.builders[1].disable_cross_region, Some(true));
    }

    /// The per-builder field wins where it is set; elsewhere the global flag governs.
    #[test]
    fn per_builder_cross_region_overrides_the_global_default() {
        let config = BuildersConfig::parse(TWO).unwrap();
        assert!(!config.builders[0].disable_cross_region_or(false));
        assert!(config.builders[0].disable_cross_region_or(true));
        // Set explicitly, so the global cannot turn it off.
        assert!(config.builders[1].disable_cross_region_or(false));
        assert!(config.builders[1].disable_cross_region_or(true));
    }

    /// The whole point of deny_unknown_fields: in a file of secrets and destinations, a
    /// typo must be an error, never a silent default. `api-key` would leave the key empty
    /// and `disable_cross_regoin` would quote cross-region at a builder meant to be pinned.
    #[test]
    fn rejects_misspelled_fields() {
        for bad in [
            r#"[[builder]]
               name = "a"
               endpoint = "wss://e/x"
               api-key = "k""#,
            r#"[[builder]]
               name = "a"
               endpoint = "wss://e/x"
               apikey = "k""#,
            r#"[[builder]]
               name = "a"
               endpoint = "wss://e/x"
               api_key = "k"
               disable_cross_regoin = true"#,
            // A misspelled table name yields no builders at all rather than one.
            r#"[[bulider]]
               name = "a"
               endpoint = "wss://e/x"
               api_key = "k""#,
        ] {
            assert!(BuildersConfig::parse(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn rejects_an_empty_builder_list() {
        let err = BuildersConfig::parse("").unwrap_err().to_string();
        assert!(err.contains("at least one"), "unhelpful error: {err}");
    }

    #[test]
    fn rejects_duplicate_names_and_names_the_duplicate() {
        let dup = r#"
            [[builder]]
            name = "titan"
            endpoint = "wss://eu.example/x"
            api_key = "k1"

            [[builder]]
            name = "titan"
            endpoint = "wss://us.example/x"
            api_key = "k2"
        "#;
        let err = BuildersConfig::parse(dup).unwrap_err().to_string();
        assert!(
            err.contains("titan"),
            "error must name the duplicate: {err}"
        );
    }

    #[test]
    fn rejects_an_empty_name() {
        assert!(
            BuildersConfig::parse(
                r#"[[builder]]
                   name = ""
                   endpoint = "wss://e/x"
                   api_key = "k""#
            )
            .is_err()
        );
    }

    /// An https:// endpoint is the mistake a docs page invites; it must not reach connect.
    #[test]
    fn rejects_an_endpoint_that_is_not_a_websocket_url() {
        for bad in ["https://eu.example/x", "eu.example/x", "not a url", ""] {
            let toml = format!(
                r#"[[builder]]
                   name = "quasar"
                   endpoint = "{bad}"
                   api_key = "k""#
            );
            let err = BuildersConfig::parse(&toml).unwrap_err().to_string();
            assert!(err.contains("quasar"), "error must name the builder: {err}");
        }
        // Both WebSocket schemes are accepted; ws:// is what the local mock serves.
        for good in [
            "ws://127.0.0.1:8560/ws/sendquoteupdate",
            "wss://eu.example/x",
        ] {
            let toml = format!(
                r#"[[builder]]
                   name = "a"
                   endpoint = "{good}"
                   api_key = "k""#
            );
            assert!(BuildersConfig::parse(&toml).is_ok(), "rejected: {good}");
        }
    }

    #[test]
    fn rejects_an_empty_api_key() {
        let err = BuildersConfig::parse(
            r#"[[builder]]
               name = "quasar"
               endpoint = "wss://e/x"
               api_key = """#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("quasar"), "error must name the builder: {err}");
    }

    /// BuilderClient::connect parses the key into a header value. Checking it here means a
    /// key with a stray newline names the builder that carries it, at startup, instead of
    /// failing anonymously on the first connect.
    #[test]
    fn rejects_an_api_key_that_is_not_a_valid_header_value() {
        let err = BuildersConfig::parse(
            "[[builder]]\nname = \"quasar\"\nendpoint = \"wss://e/x\"\napi_key = \"line\\nbreak\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("quasar"), "error must name the builder: {err}");
    }

    #[test]
    fn load_reports_a_missing_file_with_its_path() {
        let err = BuildersConfig::load(Path::new("/nonexistent/builders.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("/nonexistent/builders.toml"), "{err}");
    }
}
