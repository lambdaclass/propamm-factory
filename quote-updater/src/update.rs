//! Builds, stamps and signs the `PropAMM.update` call both send paths (a direct RPC push and
//! a builder maker quote) publish, so the two only differ in how they get the signed bytes
//! to the chain.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ethrex_common::{
    Address, U256,
    types::{BlockHeader, EIP1559Transaction, TxType},
};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_rpc::signer::{Signable, Signer};
use ethrex_l2_sdk::{build_generic_tx, calldata::encode_calldata};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::clients::eth::{EthClient, Overrides};
use eyre::{Result, WrapErr, ensure, eyre};

use crate::{
    config::MidBand,
    feed::PriceSample,
    head::Head,
    pricing::{
        Diagnostics, Market, PairShape, Pricer, PricerOutput, Refusal, SizeCharges, SizeTable,
        TickCtx,
    },
};
const UPDATE_SIG: &str = "update(uint256,uint256,uint64,uint256[],bytes)";

/// The quote header's layout and the bounds `PropAMM._store` checks before storing a quote:
/// `blockNumber (48) | version (8) | flags (8) | delta (64) | mid (128)`. Mirrors
/// `UPDATE_VERSION`, the flags, `SUPPORTED_FLAGS` and `SPREAD_SCALE` in
/// `contracts/src/PropAMM.sol`; the test vectors shared with `PropAMMOracle.t.sol`,
/// `PropAMMSizeTable.t.sol` and `PropAMMRetail.t.sol` pin both sides to the same bytes.
pub const UPDATE_VERSION: u8 = 1;
pub const FLAG_WIDE_MID: u8 = 0x01;
pub const FLAG_SIZE_TABLE: u8 = 0x02;
pub const FLAG_RETAIL_DELTA: u8 = 0x04;
pub const FLAG_ASYM_TABLE: u8 = 0x08;
pub const SUPPORTED_FLAGS: u8 =
    FLAG_WIDE_MID | FLAG_SIZE_TABLE | FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE;
pub(crate) const BLOCK_SHIFT: usize = 208;
const VERSION_SHIFT: usize = 200;
const FLAGS_SHIFT: usize = 192;
const DELTA_SHIFT: usize = 128;
const BLOCK_BITS: u32 = 48;
const DELTA_BITS: usize = 64;

/// `meta`, which the contract ignores: `version || flags || payload`, flag `0x01` an 8-byte
/// big-endian quote id.
const META_VERSION: u8 = 1;
const META_QUOTE_ID: u8 = 0x01;

/// Updates are stamped one mainnet block time ahead of the latest block.
pub const BLOCK_TIME_SECS: u64 = 12;

/// Explicit gas limit: estimation simulates against the parent block, whose number is behind
/// the one the update's header names, so `update` would revert `WrongBlock` under estimation.
pub const UPDATE_GAS_LIMIT: u64 = 120_000;

/// What each word of an update's size tables, and the retail delta's, raises the limit by. The
/// first update to write a word pays for a fresh storage slot, 22,100 gas, plus the checks on
/// what it holds, and the limit is not estimated.
pub const EXT_WORD_GAS: u64 = 25_000;

/// The gas limit of one update: [`UPDATE_GAS_LIMIT`], raised for each word of the size tables
/// it carries and for its retail delta.
pub fn update_gas_limit(table: Option<&SizeCharges>, has_retail_delta: bool) -> u64 {
    let words = table.map_or(0, |table| table.word_count() as u64) + u64::from(has_retail_delta);
    UPDATE_GAS_LIMIT + EXT_WORD_GAS * words
}

/// What every update transaction is built with, on both send paths: its gas limit for the
/// size tables it carries and the pair's retail delta, its nonce and fees, and the chain.
/// Nothing is left for the SDK to fill in, so building one makes no RPC call.
pub(crate) fn update_overrides(
    params: &UpdateParams,
    table: Option<&SizeCharges>,
    nonce: u64,
    max_fee_per_gas: u64,
    priority_fee: u64,
) -> Overrides {
    Overrides {
        gas_limit: Some(update_gas_limit(table, params.retail_delta.is_some())),
        nonce: Some(nonce),
        max_fee_per_gas: Some(max_fee_per_gas),
        max_priority_fee_per_gas: Some(priority_fee),
        chain_id: Some(params.chain_id),
        ..Default::default()
    }
}

/// How long past an update's timestamp its slot may stay empty before it is given up on.
///
/// The block for a slot is proposed at the slot's own timestamp and reaches an RPC
/// within a second or two; one that has not shown up by the attestation deadline (four
/// seconds in) is one the network is already voting against. Past this, the next block
/// will carry the *following* slot's timestamp, past the quote's `maxTs` — so a quote left
/// standing for the missed slot can never land, and must be re-signed with the slot still
/// ahead as its `maxTs`. Read off the
/// wall clock, like node mode's own next-block check; a clock stepped far ahead would
/// re-stamp too early, which is why the slack is not smaller.
pub const MISSED_SLOT_SLACK: Duration = Duration::from_secs(4);

/// A Binance price older than this (on either the monotonic or the wall clock) is not
/// pushed: a dead feed must halt updates, not freeze the published value. The feed keeps
/// a quiet-but-alive connection fresh (it pings through quiet spells), so only a feed
/// that is actually gone ages past this.
pub const MAX_PRICE_AGE: Duration = Duration::from_secs(30);

/// Where each update is published: the PropAMM it is sent to, which stores it, and the lane
/// and chain it is published for. Replaces threading `&Args` into the signing path, which
/// only ever read these fields off it.
pub struct UpdateParams {
    pub target: Address,
    pub lane: U256,
    pub chain_id: u64,
    /// The pair's retail delta, published with every update; `None` for a pair without one.
    pub retail_delta: Option<crate::retail::RetailDelta>,
}

/// What each update derives from the latest (parent) block: the block its header names (the
/// parent's successor), the `maxTs` it carries (one block time ahead of the parent), and the
/// parent's base fee its max fee is priced from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateStamp {
    pub block: u64,
    pub ts: u64,
    pub parent_base_fee: u64,
}

impl UpdateStamp {
    pub fn from_parent(parent: &BlockHeader) -> Result<Self> {
        Self::derive(parent.number, parent.timestamp, parent.base_fee_per_gas)
    }

    /// The same, from the head watcher's view of the latest block.
    pub fn from_head(head: &Head) -> Result<Self> {
        Self::derive(head.number, head.timestamp, head.base_fee_per_gas)
    }

    fn derive(number: u64, timestamp: u64, base_fee_per_gas: Option<u64>) -> Result<Self> {
        let block = number
            .checked_add(1)
            .filter(|block| block >> BLOCK_BITS == 0)
            .ok_or_else(|| eyre!("block {number}'s successor does not fit the header's 48 bits"))?;
        Ok(UpdateStamp {
            block,
            ts: timestamp
                .checked_add(BLOCK_TIME_SECS)
                .ok_or_else(|| eyre!("block timestamp {timestamp} overflows u64"))?,
            parent_base_fee: base_fee_per_gas
                .ok_or_else(|| eyre!("latest block has no base fee; pre-London chain?"))?,
        })
    }

    /// The wall-clock second from which the slot this stamp is for counts as missed:
    /// its timestamp plus [`MISSED_SLOT_SLACK`].
    pub fn missed_at(&self) -> u64 {
        self.ts.saturating_add(MISSED_SLOT_SLACK.as_secs())
    }

    /// The stamp for the same target block once the wall clock says its slot was missed:
    /// the first slot still ahead of `now_secs`, priced off the same parent (the parent
    /// has not changed; only the slot the next block will land in has). A stamp whose
    /// slot is not yet missed is returned as it is.
    ///
    /// Steps over every slot `now_secs` has already passed, so a long outage advances
    /// straight to the slot that can still carry the update rather than through each
    /// missed one a block time at a time.
    pub fn after_missed_slots(&self, now_secs: u64) -> Result<Self> {
        let mut next = *self;
        while now_secs >= next.missed_at() {
            next.ts = next
                .ts
                .checked_add(BLOCK_TIME_SECS)
                .ok_or_else(|| eyre!("block timestamp {} overflows u64", next.ts))?;
        }
        Ok(next)
    }
}

/// Seconds since the epoch on the wall clock.
pub fn wall_clock_secs() -> u64 {
    (crate::poll::wall_clock_ms() / 1_000) as u64
}

/// max_fee_per_gas for a transaction that must land in the very next block: twice the
/// parent's base fee, plus the priority fee. The next block's base fee rises at most
/// 12.5% over the parent's, so 2x always covers it, and EIP-1559 refunds the unused
/// headroom (only base fee + tip is paid), so the margin costs nothing. The SDK default
/// (eth_gasPrice = parent base fee + a tip estimate) leaves only the tip as headroom: a
/// rising base fee strands the update in the pool, and late inclusion fails the header's
/// block number or its `maxTs`.
pub fn next_block_max_fee(parent_base_fee: u64, priority_fee: u64) -> u64 {
    parent_base_fee
        .saturating_mul(2)
        .saturating_add(priority_fee)
}

pub fn ensure_fits_header(delta: U256) -> Result<()> {
    ensure!(
        delta >> DELTA_BITS == U256::zero(),
        "delta {delta} does not fit the quote header's 64 bits"
    );
    Ok(())
}

/// One quote as `PropAMM.update` takes it: the header word, and the `ext` words its flags call
/// for, in flag-bit order: the full `mid` under `FLAG_WIDE_MID`, the size table's words under
/// `FLAG_SIZE_TABLE`, the retail delta under `FLAG_RETAIL_DELTA`, then the second side's table
/// under `FLAG_ASYM_TABLE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedQuote {
    pub header: U256,
    pub ext: Vec<U256>,
}

/// The values a quote carries: the output it publishes, size charges included, and the retail
/// delta, at the price scale. What is signed for a block, what counts as a repeat, and what the
/// read-back compares.
pub type QuoteValues = (PricerOutput, Option<U256>);

/// The quote for `block` at `delta` and `mid`, with a retail delta and size tables when it has
/// them: one table, or one per side under `FLAG_ASYM_TABLE` when the sides differ.
/// Refuses what `PropAMM._store` would revert on (a block past 48 bits, a `delta` that with
/// either side's top charge on top is not below one whole unit, a zero `mid`, a retail delta
/// above `delta`), so a quote that cannot land is never signed.
pub fn encode_quote(
    block: u64,
    delta: U256,
    mid: U256,
    table: Option<&SizeCharges>,
    retail_delta: Option<U256>,
) -> Result<EncodedQuote> {
    ensure!(
        block >> BLOCK_BITS == 0,
        "block {block} does not fit the header's 48 bits"
    );
    crate::size_table::check_spread(delta, table, crate::PRICE_DECIMALS)
        .wrap_err("PropAMM refuses the quote")?;
    ensure!(!mid.is_zero(), "mid is zero, which PropAMM refuses");
    if let Some(retail_delta) = retail_delta {
        ensure!(
            retail_delta <= delta,
            "retail delta {retail_delta} is above delta {delta}, which PropAMM refuses"
        );
    }
    let wide = mid > U256::from(u128::MAX);
    let mut flags = if wide { FLAG_WIDE_MID } else { 0 };
    let mut ext = if wide { vec![mid] } else { Vec::new() };
    let [first, second] = table.map(SizeCharges::words).unwrap_or_default();
    if !first.is_empty() {
        flags |= FLAG_SIZE_TABLE;
        ext.extend(first);
    }
    if let Some(retail_delta) = retail_delta {
        flags |= FLAG_RETAIL_DELTA;
        ext.push(retail_delta);
    }
    if !second.is_empty() {
        flags |= FLAG_ASYM_TABLE;
        ext.extend(second);
    }
    let header = (U256::from(block) << BLOCK_SHIFT)
        | (U256::from(UPDATE_VERSION) << VERSION_SHIFT)
        | (U256::from(flags) << FLAGS_SHIFT)
        | (delta << DELTA_SHIFT)
        | if wide { U256::zero() } else { mid };
    Ok(EncodedQuote { header, ext })
}

/// A stored quote read back (`latestQuote`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredQuote {
    pub block: u64,
    pub values: QuoteValues,
}

/// A stored quote read back (`latestQuote`); `None` for anything `encode_quote` never
/// produces: another version, a flag it does not set, an inline `mid` beside
/// `FLAG_WIDE_MID`, `FLAG_WIDE_MID` on a mid that fits inline, `FLAG_ASYM_TABLE` without
/// `FLAG_SIZE_TABLE`, size tables this updater never publishes (`SizeTable::from_words`,
/// `SizeCharges::by_side`, or two equal ones, which it publishes as one), a spread PropAMM
/// refuses (`size_table::check_spread`), a retail delta above `delta`, or `ext` other than its
/// flags call for.
pub fn decode_quote(header: U256, ext: &[U256]) -> Option<StoredQuote> {
    let block = (header >> BLOCK_SHIFT).low_u64();
    let version = (header >> VERSION_SHIFT).low_u64() & 0xff;
    let flags = ((header >> FLAGS_SHIFT).low_u64() & 0xff) as u8;
    let delta = (header >> DELTA_SHIFT) & U256::from(u64::MAX);
    let inline = header & U256::from(u128::MAX);
    if version != u64::from(UPDATE_VERSION) || flags & !SUPPORTED_FLAGS != 0 {
        return None;
    }
    let (mid, rest) = if flags & FLAG_WIDE_MID != 0 {
        let (&mid, rest) = ext.split_first()?;
        if !inline.is_zero() || mid <= U256::from(u128::MAX) {
            return None;
        }
        (mid, rest)
    } else {
        if inline.is_zero() {
            return None;
        }
        (inline, ext)
    };
    let (first, rest) = if flags & FLAG_SIZE_TABLE != 0 {
        let (table, len) = SizeTable::from_words(rest)?;
        (Some(table), rest.get(len..)?)
    } else {
        (None, rest)
    };
    let (retail_delta, rest) = if flags & FLAG_RETAIL_DELTA != 0 {
        let (&retail_delta, rest) = rest.split_first()?;
        if retail_delta > delta {
            return None;
        }
        (Some(retail_delta), rest)
    } else {
        (None, rest)
    };
    let (second, rest) = if flags & FLAG_ASYM_TABLE != 0 {
        let (table, len) = SizeTable::from_words(rest)?;
        (Some(table), rest.get(len..)?)
    } else {
        (None, rest)
    };
    if !rest.is_empty() {
        return None;
    }
    let table = match (first, second) {
        (first, None) => first.as_ref().map(SizeCharges::both),
        (Some(first), Some(second)) if first != second => {
            Some(SizeCharges::by_side(&first, &second).ok()?)
        }
        _ => return None,
    };
    crate::size_table::check_spread(delta, table.as_ref(), crate::PRICE_DECIMALS).ok()?;
    let quote = PricerOutput {
        delta,
        mid,
        size_charges: table,
    };
    Some(StoredQuote {
        block,
        values: (quote, retail_delta),
    })
}

/// `meta` for an update: empty, or the quote id under `META_QUOTE_ID`.
pub fn quote_meta(quote_id: Option<u64>) -> Vec<u8> {
    quote_id.map_or_else(Vec::new, |id| {
        let mut meta = vec![META_VERSION, META_QUOTE_ID];
        meta.extend_from_slice(&id.to_be_bytes());
        meta
    })
}

/// Why no price can be published this tick. A closed set, because it is a metric label:
/// `out_of_band` is a safety event and `stale` is a feed event, and an operator paging on
/// one must not be woken by the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnusableKind {
    NoSample,
    Stale,
    OutOfBand,
    DeltaOverflow,
    /// The pricer panicked on this tick. The tick is withdrawn under this and the lane is
    /// tripped, so it is counted at most once per lane. Appended last: `ALL`'s order is
    /// the metric array's.
    Panic,
    /// The pair's venues disagree by more than the pair allows (`pricing::agreement`).
    /// Appended after `Panic` for the same reason `Panic` was appended.
    SourceDivergence,
}

impl UnusableKind {
    /// Declaration order is load-bearing: `metrics::PairMetrics` indexes its pre-bound
    /// children by `kind as usize`.
    pub const ALL: [UnusableKind; 6] = [
        UnusableKind::NoSample,
        UnusableKind::Stale,
        UnusableKind::OutOfBand,
        UnusableKind::DeltaOverflow,
        UnusableKind::Panic,
        UnusableKind::SourceDivergence,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UnusableKind::NoSample => "no_sample",
            UnusableKind::Stale => "stale",
            UnusableKind::OutOfBand => "out_of_band",
            UnusableKind::DeltaOverflow => "delta_overflow",
            UnusableKind::Panic => "panic",
            UnusableKind::SourceDivergence => "source_divergence",
        }
    }
}

/// An unpublishable price: a machine-readable kind for the metric, and the exact operator
/// message that was previously an `eyre` error.
///
/// The message is carried rather than rebuilt from the kind because it is a documented
/// interface: `drive` renders it into the withdrawn reason on the block summary line, and
/// the README prints examples of that line. A test asserts each variant's text.
#[derive(Debug, Clone)]
pub struct Unusable {
    reason: Reason,
    message: String,
}

/// A core reason, pre-bound per pair in `PairMetrics`, or one a pricer declared in
/// `build()`, whose counter was bound then, so the hot path counts without a lookup.
#[derive(Debug, Clone)]
enum Reason {
    Core(UnusableKind),
    Declared(prometheus::IntCounter),
}

impl Unusable {
    pub fn new(kind: UnusableKind, message: String) -> Self {
        Self {
            reason: Reason::Core(kind),
            message,
        }
    }

    /// A refusal under a reason a pricer declared, counted on the counter bound for it.
    pub(crate) fn declared(counter: prometheus::IntCounter, message: String) -> Self {
        Self {
            reason: Reason::Declared(counter),
            message,
        }
    }

    /// The core reason, or `None` for one a pricer declared. Tests read it; production
    /// code counts through [`Self::count`] instead.
    #[cfg(test)]
    pub(crate) fn kind(&self) -> Option<UnusableKind> {
        match self.reason {
            Reason::Core(kind) => Some(kind),
            Reason::Declared(_) => None,
        }
    }

    /// The core's refusal as a quote guard sees it: the same kind and the same text, so a
    /// guard judging a tick the freshness gate, the backstop or the band refused reads the
    /// reason the header will carry. Only core reasons reach here; a declared one is the
    /// pricer's own `Refusal` and never comes back through this.
    pub(crate) fn as_refusal(&self) -> Refusal {
        match &self.reason {
            Reason::Core(kind) => Refusal::core(*kind, self.message.clone()),
            Reason::Declared(_) => {
                debug_assert!(
                    false,
                    "a declared refusal is the pricer's own and never comes back"
                );
                Refusal::core(UnusableKind::OutOfBand, self.message.clone())
            }
        }
    }

    /// Counts this refusal in `price_unusable_total{reason}`: read off the typed error
    /// before anything folds it into an `eyre::Report`, where the reason is lost.
    pub(crate) fn count(&self, metrics: &crate::metrics::PairMetrics) {
        match &self.reason {
            Reason::Core(kind) => metrics.price_unusable(*kind).inc(),
            Reason::Declared(counter) => counter.inc(),
        }
    }
}

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Unusable {}

/// A lane's live pricing: the pricer every supervised attempt of the lane shares, the
/// market it reads, and what its build declared.
///
/// Cloned for every attempt (`Service::spawn`) and shares the pricer rather than rebuilding
/// it, so a pricer's state (the volatile model's inventory reader, a custom model's
/// background inputs) survives a quote-loop restart. One loop runs per lane, so the lock
/// is never contended.
#[derive(Clone)]
pub struct ValueSource {
    pricer: Arc<Mutex<Box<dyn Pricer>>>,
    /// The registered name of the kind that prices the lane: what a trip, a panic and the
    /// diagnostics label the pricer by.
    kind: &'static str,
    /// The pair's reference market: `None` for a pair with no `symbol`/`sources`.
    market: Option<tokio::sync::watch::Receiver<Option<PriceSample>>>,
    pair: Arc<PairShape>,
    bound: Arc<Bound>,
    /// The lane's latch, for a quote guard's `Halt`.
    latch: crate::guard::Latch,
    /// The pair's quote guards, shared across attempts like the pricer, for the same
    /// reason: their state outlives a quote-loop restart.
    guards: Arc<Mutex<Vec<crate::guard::BoundQuoteGuard>>>,
    /// Where the quote loop reports each block's read-back, for the pricer's
    /// `BuildCtx::landings` feed. A pricer that never asked for it has no reader, and the
    /// report goes nowhere.
    landings: tokio::sync::watch::Sender<Option<crate::pricing::LandingReport>>,
    /// Whether this pricing kind's `Factory::computes_size_charges` allows per-tick tables.
    computes_size_charges: bool,
    /// The pair's retail delta, which every update it publishes carries; `None` for a pair
    /// that states none.
    retail_delta: Option<crate::retail::RetailDelta>,
}

/// What a pricer's build declared, bound to its metric series, and the tasks it started.
/// Shared by every clone of the lane's `ValueSource`, and dropped with the last one, which
/// stops those tasks.
#[derive(Default)]
pub(crate) struct Bound {
    pub(crate) diagnostics: Vec<prometheus::Gauge>,
    /// The declared names behind `diagnostics`, in order: what a quote guard's build reads
    /// the pricer's by.
    pub(crate) names: Vec<String>,
    pub(crate) refusals: Vec<prometheus::IntCounter>,
    /// Where this kind's calls are timed; `None` where nothing was bound.
    pub(crate) duration: Option<prometheus::Histogram>,
    pub(crate) _tasks: crate::tasks::Tasks,
}

impl Bound {
    /// Nothing bound: no diagnostics, no refusals, no tasks.
    pub(crate) fn none() -> Arc<Bound> {
        Arc::new(Bound::default())
    }

    /// A custom pricer's: one gauge per diagnostic and one counter per refusal its build
    /// declared, bound now so the hot path never looks a label up, and the tasks it started.
    pub(crate) fn for_build(
        ctx: &crate::pricing::BuildCtx,
        metrics: &crate::metrics::Metrics,
        kind: &str,
        tasks: crate::tasks::Tasks,
    ) -> Arc<Bound> {
        let label = &ctx.pair().label;
        Arc::new(Bound {
            diagnostics: ctx
                .diagnostic_names()
                .iter()
                .map(|name| metrics.diagnostic(label, kind, name))
                .collect(),
            names: ctx.diagnostic_names().to_vec(),
            duration: Some(metrics.extension_duration(label, kind)),
            refusals: ctx
                .refusal_names()
                .iter()
                .map(|name| metrics.price_unusable_reason(label, name))
                .collect(),
            _tasks: tasks,
        })
    }

    /// Runs one call into this kind's code, timed into its histogram when it has one.
    pub(crate) fn timed<T>(&self, call: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let result = call();
        if let Some(duration) = &self.duration {
            duration.observe(started.elapsed().as_secs_f64());
        }
        result
    }

    /// Writes this tick's declared diagnostics to their gauges; an unset one keeps its last
    /// value.
    pub(crate) fn publish(&self, out: &Diagnostics) {
        for (gauge, value) in self.diagnostics.iter().zip(out.values()) {
            if let Some(value) = value {
                gauge.set(*value);
            }
        }
    }

    /// The refusal as the quote loop handles it: a core kind, or a declared reason with
    /// the counter its build bound.
    fn unusable(&self, refusal: Refusal) -> Unusable {
        let message = refusal.message().to_owned();
        match (refusal.core_kind(), refusal.declared_index()) {
            (Some(kind), _) => Unusable::new(kind, message),
            (None, Some(index)) => match self.refusals.get(index) {
                Some(counter) => Unusable::declared(counter.clone(), message),
                // Only a handle from another lane's build gets here. The quote is still
                // withdrawn, which is what matters; it is counted as out of band.
                None => Unusable::new(UnusableKind::OutOfBand, message),
            },
            (None, None) => Unusable::new(UnusableKind::OutOfBand, message),
        }
    }
}

/// A panic inside `price()` poisons the lock; the next tick must still price, the way
/// `breaker::lock` recovers its own.
fn lock_pricer(pricer: &Mutex<Box<dyn Pricer>>) -> std::sync::MutexGuard<'_, Box<dyn Pricer>> {
    pricer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The feed's latest sample, or why it cannot be published from.
fn fresh_sample(
    rx: &tokio::sync::watch::Receiver<Option<PriceSample>>,
) -> Result<PriceSample, Unusable> {
    let sample = (*rx.borrow()).ok_or_else(|| {
        Unusable::new(
            UnusableKind::NoSample,
            "no usable price from the feed".to_owned(),
        )
    })?;
    let age = sample.age();
    if age > MAX_PRICE_AGE {
        return Err(Unusable::new(
            UnusableKind::Stale,
            format!("latest feed price is {age:.0?} old; refusing to push a stale value"),
        ));
    }
    Ok(sample)
}

/// What `current` decided: the quote to publish, its size charges the pricer's or else the
/// pair's, and the feed mid it started from (equal to the quote's unless a skew moved it).
/// All in lane orientation, the scale the chain gets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Priced {
    pub quote: PricerOutput,
    pub feed_mid: U256,
}

impl ValueSource {
    pub(crate) fn new(
        pricer: Box<dyn Pricer>,
        kind: &'static str,
        market: Option<tokio::sync::watch::Receiver<Option<PriceSample>>>,
        pair: Arc<PairShape>,
        bound: Arc<Bound>,
    ) -> Self {
        ValueSource {
            pricer: Arc::new(Mutex::new(pricer)),
            kind,
            market,
            pair,
            bound,
            latch: crate::guard::Latch::new(),
            guards: Arc::new(Mutex::new(Vec::new())),
            landings: tokio::sync::watch::channel(None).0,
            computes_size_charges: true,
            retail_delta: None,
        }
    }

    /// Records whether this pricer's factory permits per-tick size charges
    /// (`Factory::computes_size_charges`), so the core refuses any table from one that opted
    /// out of preflight's `FLAG_ASYM_TABLE` probe.
    pub(crate) fn with_computes_size_charges(mut self, computes_size_charges: bool) -> Self {
        self.computes_size_charges = computes_size_charges;
        self
    }

    /// The pair's retail delta, for both send paths to publish with its price.
    pub(crate) fn with_retail_delta(
        mut self,
        retail_delta: Option<crate::retail::RetailDelta>,
    ) -> Self {
        self.retail_delta = retail_delta;
        self
    }

    /// The pair's retail delta, if it states one.
    pub(crate) fn retail_delta(&self) -> Option<crate::retail::RetailDelta> {
        self.retail_delta
    }

    /// The size charges the pair's file states, if any: what an update carries when its
    /// pricer gave none.
    pub(crate) fn size_table(&self) -> Option<SizeCharges> {
        self.pair.size_table
    }

    /// The sender of the build context the pricer took its landing feed from, so the
    /// loop's reports reach that feed.
    pub(crate) fn with_landings(
        mut self,
        landings: tokio::sync::watch::Sender<Option<crate::pricing::LandingReport>>,
    ) -> Self {
        self.landings = landings;
        self
    }

    /// One block's read-back, for the pricer's feed. Every clone of the source shares the
    /// channel, so whichever attempt of the quote loop reports, the feed sees it.
    pub(crate) fn report_landing(&self, report: crate::pricing::LandingReport) {
        self.landings.send_replace(Some(report));
    }

    /// The declared diagnostics as last published, for the quote's recorded terms and the
    /// block's event: what the gauges show, so an unset one carries its last value, as on
    /// the dashboard.
    pub(crate) fn diagnostics_now(&self) -> Vec<(String, f64)> {
        self.bound
            .names
            .iter()
            .zip(self.bound.diagnostics.iter())
            .map(|(name, gauge)| (name.clone(), gauge.get()))
            .collect()
    }

    /// The lane's quote guards and its latch: the one its composite and quote loop share,
    /// so a `Halt` here halts the loop, and the one that records the transition.
    pub(crate) fn with_guards(
        mut self,
        latch: crate::guard::Latch,
        guards: Vec<crate::guard::BoundQuoteGuard>,
    ) -> Self {
        self.latch = latch;
        self.guards = Arc::new(Mutex::new(guards));
        self
    }

    /// The lane's latch alone, for a source built before its guards are: a pricer's panic
    /// trips the lane whether or not a guard was ever added.
    pub(crate) fn with_latch(mut self, latch: crate::guard::Latch) -> Self {
        self.latch = latch;
        self
    }

    /// The diagnostics the pricer declared, by name, for a quote guard's build to read.
    pub(crate) fn diagnostic_names(&self) -> &[String] {
        &self.bound.names
    }

    /// The registered name of the kind that prices the lane, for a trip or a panic to name
    /// it by.
    fn kind_name(&self) -> &'static str {
        self.kind
    }

    /// Trips the lane, if nothing has yet, and records the transition once, as the
    /// composite does for its guards (`composite::Composite::trip`); the quote loop only
    /// runs once the lane owns its series, so nothing is gated here.
    fn trip(
        &self,
        source: &'static str,
        cause: crate::guard::Cause,
        reason: crate::guard::TripReason,
    ) {
        // The latch records the transition itself; a second trip changes nothing.
        self.latch.trip(source, cause, reason);
    }

    /// The quote guards' judgement of this tick, on the pricer's output or a refusal, the
    /// pricer's or the core's.
    /// Every guard runs and the most severe answer wins: a `Halt` trips the latch (the gate
    /// reads it next, so the tick is handed back as it was); a `Withdraw` on an `Ok` is the
    /// withdraw, counted under the guard's reason; on a refusal, `Allow` changes nothing and
    /// a `Withdraw` does not replace the reason already there, so a guard escalates and
    /// never reverses.
    fn judge(
        &self,
        tick: &TickCtx,
        judged: Result<PricerOutput, Refusal>,
        out: &Diagnostics,
    ) -> Result<PricerOutput, Unusable> {
        let mut guards = self
            .guards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut withdraw: Option<Unusable> = None;
        let mut halted = false;
        if !guards.is_empty() {
            let candidate = crate::guard::Candidate::new(tick, judged.as_ref(), out);
            for g in guards.iter_mut() {
                let mut gout = Diagnostics::new(g.bound.diagnostics.len());
                // A guard is the binary's code: its panic is this lane's trip, not this
                // loop's death.
                let gate = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    g.bound.timed(|| g.guard.check(&candidate, &mut gout))
                })) {
                    Ok(gate) => gate,
                    Err(payload) => {
                        let reason = crate::guard::panic_reason(g.kind, "check", &*payload);
                        self.trip(g.kind, crate::guard::Cause::Panic, reason);
                        halted = true;
                        continue;
                    }
                };
                g.bound.publish(&gout);
                match gate {
                    crate::guard::Gate::Allow => {}
                    crate::guard::Gate::Withdraw(refusal) => {
                        if withdraw.is_none() {
                            withdraw = Some(g.bound.unusable(refusal));
                        }
                    }
                    crate::guard::Gate::Halt(reason) => {
                        self.trip(g.kind, crate::guard::Cause::Guard, reason);
                        halted = true;
                    }
                }
            }
        }
        drop(guards);
        match judged {
            Err(refusal) => Err(self.bound.unusable(refusal)),
            Ok(priced) if halted => Ok(priced),
            Ok(priced) => match withdraw {
                Some(unusable) => Err(unusable),
                None => Ok(priced),
            },
        }
    }

    /// The reference market's channel, for seeding the feed gauges on adoption.
    pub(crate) fn market_rx(&self) -> Option<&tokio::sync::watch::Receiver<Option<PriceSample>>> {
        self.market.as_ref()
    }

    /// [`Self::current_detailed`] reduced to the `(delta, mid)` pair, for tests that only
    /// care what would go out.
    #[cfg(test)]
    pub fn current(&self, band: &MidBand) -> Result<(U256, U256), Unusable> {
        self.current_detailed(band)
            .map(|p| (p.quote.delta, p.quote.mid))
    }

    /// The quote to publish now, with the working behind it, or why there is none.
    ///
    /// The core wraps every pricer: the freshness gate before it (the same `no_sample` and
    /// `stale` refusals, with the same text, for every model), and the band after it,
    /// checked here rather than at each call site so every send path is covered by
    /// construction: an out-of-band mid becomes the same unusable-price error a stale feed
    /// produces, which the RPC path skips the push on and the builder path withdraws its
    /// quote for. The quote guards judge every tick, the ones the freshness gate refused
    /// included.
    pub fn current_detailed(&self, band: &MidBand) -> Result<Priced, Unusable> {
        let now = Instant::now();
        // How far the venues behind the market disagree; zero for a pair with no market.
        let mut divergence = U256::zero();
        let market = match &self.market {
            Some(rx) => match fresh_sample(rx) {
                Ok(sample) => {
                    divergence = sample.divergence;
                    Some(Market::from_sample(&sample, &self.pair))
                }
                // Refused before the pricer runs, and still judged by the quote guards: a
                // feed gone quiet is the commonest way a lane is withdrawn, so a guard that
                // halts after so long withdrawn has to count these ticks. No market and no
                // diagnostic, since the pricer did not run. What the guards say can only
                // add a halt (a refusal is never reversed, and a withdraw does not replace
                // it), so the answer is this refusal as it was.
                Err(unusable) => {
                    let tick = TickCtx::new(now, None, &self.pair);
                    let out = Diagnostics::new(self.bound.diagnostics.len());
                    let judged = self.judge(&tick, Err(unusable.as_refusal()), &out);
                    debug_assert!(judged.is_err(), "a guard never reverses a refusal");
                    return Err(unusable);
                }
            },
            None => None,
        };
        let mut out = Diagnostics::new(self.bound.diagnostics.len());
        let tick = TickCtx::new(now, market.as_ref(), &self.pair);
        // A pricer is the binary's code, so it can panic. Caught here, as the spec's "a
        // panic counts as a trip": the tick is withdrawn under `panic`, the lane trips
        // naming the kind, and the loop halts with a reason a human can read, instead of
        // the supervisor restarting it into the same bug. The pricer's mutex is recovered
        // from the poison by `lock_pricer`, so the lane is not wedged for whatever asks next.
        let priced = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.bound
                .timed(|| lock_pricer(&self.pricer).price(&tick, &mut out))
        })) {
            Ok(priced) => priced,
            Err(payload) => {
                let reason = crate::guard::panic_reason(self.kind_name(), "price", &*payload);
                let header = reason.header.clone();
                self.trip(self.kind_name(), crate::guard::Cause::Panic, reason);
                return Err(Unusable::new(UnusableKind::Panic, header));
            }
        };
        // Before the refusal is handled: what a pricer measured on a tick it then refused
        // is still worth seeing, as the volatile model's gauges always were.
        self.bound.publish(&out);
        // The core's own judgement of what the pricer published (the backstop, then the
        // band, on the published mid and then on the market's, then whether the venues
        // behind the market agree), folded in with the pricer's refusal into the one answer
        // the quote guards see: an `Ok` here is a quote the core would publish. The market's
        // turn at the band is what stops a kind whose mid does not follow the market, a
        // `fixed` price, once the market leaves the band.
        let judged = priced.and_then(|priced| {
            crate::pricing::check_computed_size_charges(priced, self.computes_size_charges)
                .and_then(|()| crate::pricing::backstop(priced, market.as_ref(), &self.pair))
                .and_then(|quote| {
                    band.check(quote.mid)?;
                    if let Some(market) = &market {
                        band.check_market(market.mid)?;
                    }
                    crate::pricing::agreement(quote, divergence, &self.pair)?;
                    Ok(quote)
                })
                .map_err(|unusable| unusable.as_refusal())
        });
        let quote = self.judge(&tick, judged, &out)?;
        Ok(Priced {
            quote,
            feed_mid: market.map_or(quote.mid, |market| market.mid),
        })
    }

    /// Waits until the market publishes a sample newer than the last one this source read.
    ///
    /// A pair with no market can never change, so this never completes: callers `select!`
    /// on it alongside their other arms, where a never-ready branch simply never wins.
    pub async fn changed(&mut self) {
        match &mut self.market {
            None => std::future::pending().await,
            // Err means the feed task is gone. Returning would spin the caller's loop at
            // full speed, so treat a dead feed as "nothing will ever change again" and let
            // MAX_PRICE_AGE in `current` be what reports it.
            Some(rx) => {
                if rx.changed().await.is_err() {
                    std::future::pending().await
                }
            }
        }
    }

    /// `price_decimals` is the scale `delta` and `mid` are at: the core's backstop judges the
    /// delta against one whole unit at it, so a 6-dp pair priced on an 18-dp shape would be
    /// held to the wrong unit.
    #[cfg(test)]
    pub(crate) fn fixed_for_tests(delta: U256, mid: U256, price_decimals: u32) -> Self {
        Self::new(
            Box::new(crate::pricing::FixedPricer::for_tests(delta, mid)),
            "fixed",
            None,
            Arc::new(test_shape(false, price_decimals)),
            Bound::none(),
        )
    }

    /// [`Self::fixed_for_tests`] over a market: a `fixed` pair that also streams, as one with a
    /// `symbol` does. The pricer still publishes its constant; the core judges the market.
    #[cfg(test)]
    pub(crate) fn fixed_over_market_for_tests(
        rx: tokio::sync::watch::Receiver<Option<PriceSample>>,
        delta: U256,
        mid: U256,
        price_decimals: u32,
    ) -> Self {
        Self::fixed_over_market_for_tests_on(rx, delta, mid, price_decimals, false)
    }

    /// [`Self::fixed_over_market_for_tests`] on a lane of the given orientation; `mid` and
    /// the market's samples are in lane orientation, as the feed delivers them.
    #[cfg(test)]
    pub(crate) fn fixed_over_market_for_tests_on(
        rx: tokio::sync::watch::Receiver<Option<PriceSample>>,
        delta: U256,
        mid: U256,
        price_decimals: u32,
        inverted: bool,
    ) -> Self {
        Self::new(
            Box::new(crate::pricing::FixedPricer::for_tests(delta, mid)),
            "fixed",
            Some(rx),
            Arc::new(test_shape(inverted, price_decimals)),
            Bound::none(),
        )
    }

    /// The same source on a pair whose file states `size_charges`.
    #[cfg(test)]
    pub(crate) fn with_size_table(mut self, size_charges: SizeCharges) -> Self {
        self.pair = Arc::new(PairShape {
            size_table: Some(size_charges),
            ..(*self.pair).clone()
        });
        self
    }

    #[cfg(test)]
    pub(crate) fn pair_for_tests(&self) -> &Arc<PairShape> {
        &self.pair
    }

    /// A `feed` lane: the market's mid at `delta`, or the book's own when `None`.
    #[cfg(test)]
    pub(crate) fn feed_for_tests(
        rx: tokio::sync::watch::Receiver<Option<PriceSample>>,
        delta: Option<U256>,
        invert: bool,
        price_decimals: u32,
    ) -> Self {
        Self::new(
            Box::new(crate::pricing::FeedPricer {
                // No floor: these tests are about the loop around the pricer, and read the
                // book's own half-spread back out of it. The floor is `Feed::resolve`'s.
                spread: delta.map_or(
                    crate::pricing::FeedSpread::Book {
                        floor: U256::zero(),
                    },
                    crate::pricing::FeedSpread::Stated,
                ),
                spread_scale: crate::config::spread_scale(price_decimals),
            }),
            "feed",
            Some(rx),
            Arc::new(test_shape(invert, price_decimals)),
            Bound::none(),
        )
    }
}

/// A pair for tests that build a `ValueSource` without one: only orientation and scale
/// matter to pricing.
#[cfg(test)]
fn test_shape(inverted: bool, price_decimals: u32) -> PairShape {
    PairShape {
        label: "TEST/PAIR".into(),
        tokens: (Address::zero(), Address::zero()),
        lane: U256::zero(),
        inverted,
        price_decimals,
        target: Address::zero(),
        sources: 1,
        mid_only_sources: 0,
        min_mid: None,
        max_mid: None,
        max_source_divergence: None,
        size_table: None,
    }
}

/// The values of a pair's quote for `priced`: with the retail delta its `retail_delta` gives (see
/// [`crate::retail::RetailDelta::effective`]) when it has one.
pub(crate) fn quote_values(
    retail_delta: Option<crate::retail::RetailDelta>,
    priced: Priced,
) -> Result<QuoteValues> {
    let retail = retail_delta.map(|r| r.effective(priced)).transpose()?;
    Ok((priced.quote, retail))
}

/// `update(lane, header, maxTs, ext, meta)` calldata, shared by both send paths: the quote
/// for the stamp's block with the size charges on it, good up to its timestamp, with the quote
/// id (when one is given) in `meta`, which the contract does not store.
pub fn update_calldata(
    params: &UpdateParams,
    stamp: &UpdateStamp,
    (quote, retail_delta): QuoteValues,
    quote_id: Option<u64>,
) -> Result<Vec<u8>> {
    let table = quote.size_charges.as_ref();
    let quote = encode_quote(stamp.block, quote.delta, quote.mid, table, retail_delta)?;
    Ok(encode_calldata(
        UPDATE_SIG,
        &[
            Value::Uint(params.lane),
            Value::Uint(quote.header),
            Value::Uint(stamp.ts.into()),
            Value::Array(quote.ext.into_iter().map(Value::Uint).collect()),
            Value::Bytes(quote_meta(quote_id).into()),
        ],
    )?)
}

/// Builds and signs one update transaction without sending it, returning the raw
/// type-prefixed RLP bytes a builder (or eth_sendRawTransaction) expects. The priority fee
/// is zero: quote updates submitted through a builder's maker endpoint do not pay priority
/// fees. The max fee is priced off the target block's parent (see next_block_max_fee),
/// which the builder needs covered for the quote to be includable.
///
/// The nonce is passed in rather than fetched: it cannot change while we are quoting for
/// one block (nothing of ours has landed yet), so the caller fetches it once per target
/// block instead of once per re-sign, keeping the ~50ms requote budget free of an RPC
/// roundtrip. Every Overrides field is therefore supplied and building performs no RPC
/// call at all.
pub async fn sign_update_tx(
    client: &EthClient,
    signer: &Signer,
    params: &UpdateParams,
    stamp: UpdateStamp,
    nonce: u64,
    values: QuoteValues,
    quote_id: Option<u64>,
) -> Result<Vec<u8>> {
    let tx = build_generic_tx(
        client,
        TxType::EIP1559,
        params.target,
        signer.address(),
        update_calldata(params, &stamp, values, quote_id)?.into(),
        update_overrides(
            params,
            values.0.size_charges.as_ref(),
            nonce,
            next_block_max_fee(stamp.parent_base_fee, 0),
            0,
        ),
    )
    .await?;
    let mut raw: Vec<u8> = vec![TxType::EIP1559.into()];
    let signed = EIP1559Transaction::try_from(tx)
        .map_err(|err| eyre!("not an EIP-1559 transaction: {err:?}"))?
        .sign(signer)
        .await?;
    signed.encode(&mut raw);
    Ok(raw)
}

/// What a signed update carries, read back out of its raw bytes: what a builder would see.
/// Test-only, for asserting on what was actually quoted.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stamped {
    pub to: Address,
    pub lane: U256,
    pub block: u64,
    pub max_ts: u64,
    pub delta: U256,
    pub mid: U256,
    pub table: Option<SizeCharges>,
    pub retail_delta: Option<U256>,
    pub meta: Vec<u8>,
    pub gas_limit: u64,
}

#[cfg(test)]
pub(crate) fn stamped(raw_tx: &[u8]) -> Stamped {
    use ethrex_common::types::TxKind;
    use ethrex_l2_sdk::calldata::decode_calldata;
    use ethrex_rlp::decode::RLPDecode;
    let tx = EIP1559Transaction::decode(&raw_tx[1..]).expect("a type-prefixed EIP-1559 tx");
    let TxKind::Call(to) = tx.to else {
        panic!("an update is a call");
    };
    let values = decode_calldata(UPDATE_SIG, tx.data).expect("update calldata");
    let [
        Value::Uint(lane),
        Value::Uint(header),
        Value::Uint(max_ts),
        Value::Array(ext),
        Value::Bytes(meta),
    ] = values.as_slice()
    else {
        panic!("not update(uint256,uint256,uint64,uint256[],bytes): {values:?}");
    };
    let ext: Vec<U256> = ext
        .iter()
        .map(|word| match word {
            Value::Uint(v) => *v,
            other => panic!("an ext word is a uint, not {other:?}"),
        })
        .collect();
    let StoredQuote {
        block,
        values: (quote, retail_delta),
    } = decode_quote(*header, &ext).expect("a quote this updater signs");
    Stamped {
        to,
        lane: *lane,
        block,
        max_ts: max_ts.as_u64(),
        delta: quote.delta,
        mid: quote.mid,
        table: quote.size_charges,
        retail_delta,
        meta: meta.to_vec(),
        gas_limit: tx.gas_limit,
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    mod quote_guards {
        use super::*;
        use crate::{
            guard::{BoundQuoteGuard, Candidate, Cause, Gate, Latch, QuoteGuard, TripReason},
            pricing::{BuildCtx, PricerOutput, Refusal, RefusalHandle, TickCtx},
        };

        struct Allower;
        impl QuoteGuard for Allower {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                Gate::Allow
            }
        }

        struct Withdrawer(RefusalHandle);
        impl QuoteGuard for Withdrawer {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                Gate::Withdraw(Refusal::new(&self.0, "too far from the oracle"))
            }
        }

        struct Halter;
        impl QuoteGuard for Halter {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                Gate::Halt(TripReason::new("inventory cap breached"))
            }
        }

        struct Refusing;
        impl Pricer for Refusing {
            fn price(&mut self, _: &TickCtx, _: &mut Diagnostics) -> Result<PricerOutput, Refusal> {
                Err(Refusal::core(UnusableKind::NoSample, "no market"))
            }
        }

        fn withdrawer(metrics: &crate::metrics::Metrics) -> BoundQuoteGuard {
            let mut ctx = BuildCtx::new(test_shape(false, 18));
            let handle = ctx.refusal("too_far").unwrap();
            BoundQuoteGuard {
                kind: "oracle",
                guard: Box::new(Withdrawer(handle)),
                bound: Bound::for_build(&ctx, metrics, "oracle", crate::tasks::Tasks::default()),
            }
        }

        fn bare(kind: &'static str, guard: Box<dyn QuoteGuard>) -> BoundQuoteGuard {
            BoundQuoteGuard {
                kind,
                guard,
                bound: Bound::none(),
            }
        }

        fn ok_source() -> ValueSource {
            ValueSource::fixed_for_tests(U256::one(), U256::from(2u64) * U256::exp10(18), 18)
        }

        fn refusing_source() -> ValueSource {
            ValueSource::new(
                Box::new(Refusing),
                "fixed",
                None,
                Arc::new(test_shape(false, 18)),
                Bound::none(),
            )
        }

        /// A guard withdraws under the reason its build declared, counted on that reason;
        /// on a tick the pricer refused, `Allow` changes nothing and a `Withdraw` does not
        /// replace the pricer's own reason: a guard escalates, never reverses.
        #[test]
        fn a_quote_guard_can_withdraw_under_its_own_reason_and_escalate_a_refusal_but_never_allow_one()
         {
            let metrics = crate::metrics::Metrics::new().unwrap();
            let pair = metrics.for_pair("BASE/QUOTE");
            let band = MidBand::default();

            let withdrawn = ok_source().with_guards(Latch::new(), vec![withdrawer(&metrics)]);
            let err = withdrawn.current_detailed(&band).unwrap_err();
            assert_eq!(err.to_string(), "too far from the oracle");
            err.count(&pair);
            let rendered = metrics.render().unwrap();
            let counted = rendered
                .lines()
                .find(|l| {
                    l.starts_with("quote_updater_price_unusable_total")
                        && l.contains(r#"reason="too_far""#)
                })
                .unwrap_or_default();
            assert!(
                counted.ends_with(" 1"),
                "counted under the guard's declared reason: {counted:?}"
            );
            let timed = rendered
                .lines()
                .find(|l| {
                    l.starts_with("quote_updater_extension_duration_seconds_count")
                        && l.contains(r#"kind="oracle""#)
                })
                .unwrap_or_default();
            assert!(
                timed.ends_with(" 1"),
                "the guard's check is timed: {timed:?}"
            );

            let allowed =
                refusing_source().with_guards(Latch::new(), vec![bare("a", Box::new(Allower))]);
            assert_eq!(
                allowed.current_detailed(&band).unwrap_err().to_string(),
                "no market",
                "Allow on a refusal changes nothing"
            );

            let escalated = refusing_source().with_guards(Latch::new(), vec![withdrawer(&metrics)]);
            assert_eq!(
                escalated.current_detailed(&band).unwrap_err().to_string(),
                "no market",
                "the pricer's own reason stands: a withdraw over a withdraw is not more severe"
            );
        }

        /// `Halt` trips the lane's latch with the guard's kind (the latch records the
        /// transition, as the lane attached its series to it) and hands the tick back as
        /// it was: the gate reads the latch next and halts.
        #[test]
        fn a_quote_guard_halt_trips_the_latch_with_its_kind() {
            let metrics = crate::metrics::Metrics::new().unwrap();
            let pair = metrics.for_pair("BASE/QUOTE");
            let latch = Latch::new();
            let adopted = crate::feed::Adoption::new();
            adopted.adopt();
            latch.attach_metrics(crate::feed::Gated::new(pair.clone(), adopted));
            let source =
                ok_source().with_guards(latch.clone(), vec![bare("cap", Box::new(Halter))]);
            assert!(source.current_detailed(&MidBand::default()).is_ok());
            let trip = latch.tripped().expect("halted");
            assert_eq!((trip.source, trip.cause), ("cap", Cause::Guard));
            assert_eq!(
                trip.reason.alarm,
                "guard `cap` tripped: inventory cap breached"
            );
            assert_eq!(pair.breaker_tripped.get(), 1.0);
            assert_eq!(pair.breaker_trips.get(), 1);
            assert_eq!(metrics.trip_source("BASE/QUOTE", "cap", "guard").get(), 1.0);
        }

        /// What each tick showed a guard: the refusal's reason, if refused, and whether
        /// there was a market.
        type Seen = Arc<Mutex<Vec<(Option<String>, bool)>>>;

        /// Halts once the lane has been withdrawn for `limit` ticks in a row, recording
        /// what each tick showed it.
        struct WithdrawnTooLong {
            limit: usize,
            run: usize,
            seen: Seen,
        }
        impl QuoteGuard for WithdrawnTooLong {
            fn check(&mut self, candidate: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                let reason = candidate.price().err().map(|r| r.reason().to_owned());
                let market = candidate.tick().market_if_any().is_some();
                self.run = if reason.is_some() { self.run + 1 } else { 0 };
                self.seen.lock().unwrap().push((reason, market));
                if self.run >= self.limit {
                    Gate::Halt(TripReason::new(format!("withdrawn {} ticks", self.run)))
                } else {
                    Gate::Allow
                }
            }
        }

        /// "Halt after ten minutes withdrawn" has to see the commonest way a lane is
        /// withdrawn: its feed with no sample yet, or a stale one, which the core refuses
        /// before the pricer runs. The guard judges those ticks too, with no market and the
        /// core's reason, and the lane's answer is the core's refusal as it was.
        #[test]
        fn a_quote_guard_judges_a_tick_the_core_refused_for_its_feeds_freshness() {
            let (tx, rx) = tokio::sync::watch::channel(None);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let latch = Latch::new();
            let source = ValueSource::feed_for_tests(rx, None, false, 18).with_guards(
                latch.clone(),
                vec![bare(
                    "withdrawn",
                    Box::new(WithdrawnTooLong {
                        limit: 2,
                        run: 0,
                        seen: Arc::clone(&seen),
                    }),
                )],
            );
            let band = MidBand::default();

            let err = source.current_detailed(&band).unwrap_err();
            assert_eq!(err.kind(), Some(UnusableKind::NoSample));
            assert_eq!(err.to_string(), "no usable price from the feed");
            assert!(latch.tripped().is_none());

            // A sample a minute old by the wall clock: stale.
            tx.send_replace(Some(PriceSample {
                delta: U256::zero(),
                mid: U256::exp10(18),
                at: Instant::now(),
                wall: std::time::SystemTime::now() - std::time::Duration::from_secs(60),
                divergence: U256::zero(),
            }));
            let err = source.current_detailed(&band).unwrap_err();
            assert_eq!(
                err.kind(),
                Some(UnusableKind::Stale),
                "the core's refusal, as it was"
            );
            assert!(
                err.to_string().contains("refusing to push a stale value"),
                "{err}"
            );
            let trip = latch
                .tripped()
                .expect("withdrawn two ticks in a row: halted");
            assert_eq!((trip.source, trip.cause), ("withdrawn", Cause::Guard));
            assert_eq!(
                *seen.lock().unwrap(),
                vec![
                    (Some("no_sample".to_owned()), false),
                    (Some("stale".to_owned()), false)
                ],
                "each tick judged, with the core's reason and no market"
            );
        }

        struct Panicker;
        impl QuoteGuard for Panicker {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                panic!("index out of range")
            }
        }

        /// A quote guard's panic is that lane's trip, named by the guard's kind, and never
        /// the quote loop's death: the tick is handed back as judged and the gate halts on
        /// the latch.
        #[test]
        fn a_quote_guard_that_panics_trips_the_lane() {
            let latch = Latch::new();
            let source =
                ok_source().with_guards(latch.clone(), vec![bare("tally", Box::new(Panicker))]);
            assert!(source.current_detailed(&MidBand::default()).is_ok());
            let trip = latch.tripped().expect("the panic trips the lane");
            assert_eq!((trip.source, trip.cause), ("tally", Cause::Panic));
            assert_eq!(
                trip.reason.alarm,
                "check of `tally` panicked: index out of range"
            );
        }

        /// Every guard runs and the most severe answer wins: a halt beside a withdraw is a
        /// halt (the withdraw is not counted), a withdraw beside an allow is a withdraw.
        #[test]
        fn the_most_severe_gate_wins_across_guards() {
            let metrics = crate::metrics::Metrics::new().unwrap();
            let latch = Latch::new();
            let source = ok_source().with_guards(
                latch.clone(),
                vec![
                    bare("a", Box::new(Allower)),
                    withdrawer(&metrics),
                    bare("cap", Box::new(Halter)),
                ],
            );
            assert!(source.current_detailed(&MidBand::default()).is_ok());
            assert_eq!(latch.tripped().map(|t| t.source), Some("cap"));

            let source = ok_source().with_guards(
                Latch::new(),
                vec![bare("a", Box::new(Allower)), withdrawer(&metrics)],
            );
            assert_eq!(
                source
                    .current_detailed(&MidBand::default())
                    .unwrap_err()
                    .to_string(),
                "too far from the oracle"
            );
        }
    }

    /// What a tick decides carries the size charges it is published with, the pricer's or else
    /// the pair's, and the quote guards judge that output.
    #[test]
    fn a_tick_carries_the_size_charges_it_publishes_and_the_guards_see_them() {
        use crate::guard::{BoundQuoteGuard, Candidate, Gate, Latch, QuoteGuard};

        struct Gives(Option<SizeCharges>);
        impl Pricer for Gives {
            fn price(&mut self, _: &TickCtx, _: &mut Diagnostics) -> Result<PricerOutput, Refusal> {
                let out = PricerOutput::new(U256::one(), U256::exp10(18));
                Ok(self.0.map_or(out, |table| out.with_size_charges(table)))
            }
        }
        struct Saw(Arc<Mutex<Option<SizeCharges>>>);
        impl QuoteGuard for Saw {
            fn check(&mut self, candidate: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                *self.0.lock().unwrap() = candidate.price().unwrap().size_charges;
                Gate::Allow
            }
        }

        let (own, computed) = (steps("10:0, rest:5"), steps("4:0, rest:100"));
        for (gives, published) in [(None, own), (Some(computed), computed)] {
            let saw = Arc::new(Mutex::new(None));
            let source = ValueSource::new(
                Box::new(Gives(gives)),
                "gives",
                None,
                Arc::new(test_shape(false, 18)),
                Bound::none(),
            )
            .with_size_table(own)
            .with_guards(
                Latch::new(),
                vec![BoundQuoteGuard {
                    kind: "saw",
                    guard: Box::new(Saw(Arc::clone(&saw))),
                    bound: Bound::none(),
                }],
            );
            let priced = source.current_detailed(&MidBand::default()).unwrap();
            assert_eq!(priced.quote.size_charges, Some(published));
            assert_eq!(*saw.lock().unwrap(), Some(published));
        }

        // A kind that opted out of preflight's `FLAG_ASYM_TABLE` probe is refused if it
        // still tries to publish a computed table, while publishing `None` (the file's own)
        // still works.
        let opted_out = |gives| {
            ValueSource::new(
                Box::new(Gives(gives)),
                "gives",
                None,
                Arc::new(test_shape(false, 18)),
                Bound::none(),
            )
            .with_size_table(own)
            .with_computes_size_charges(false)
        };
        assert_eq!(
            opted_out(None)
                .current_detailed(&MidBand::default())
                .unwrap()
                .quote
                .size_charges,
            Some(own)
        );
        let err = opted_out(Some(computed))
            .current_detailed(&MidBand::default())
            .unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::DeltaOverflow));
        assert!(
            format!("{err}").contains("computes_size_charges() == false"),
            "{err}"
        );
    }

    fn params() -> UpdateParams {
        UpdateParams {
            target: Address::from_slice(&[0x22; 20]),
            lane: U256::from(7u64),
            chain_id: 1,
            retail_delta: None,
        }
    }

    fn stamp() -> UpdateStamp {
        UpdateStamp {
            block: 24_000_000,
            ts: 1_755_000_012,
            parent_base_fee: 7,
        }
    }

    fn hex(text: &str) -> U256 {
        U256::from_str_radix(text.trim_start_matches("0x"), 16).unwrap()
    }

    /// The base vector `PropAMMOracle.t.sol` stores and prices from byte for byte: block
    /// 24,000,000, 5 bps, 1600, quote id 0xabcd.
    #[test]
    fn the_base_quote_matches_the_design_vector() {
        let quote = encode_quote(
            24_000_000,
            U256::from(5u64) * U256::exp10(14),
            U256::from(1600u64) * U256::exp10(18),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e360001000001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert!(quote.ext.is_empty());
        assert_eq!(
            quote_meta(Some(0xabcd)),
            vec![0x01, 0x01, 0, 0, 0, 0, 0, 0, 0xab, 0xcd]
        );
        assert!(quote_meta(None).is_empty());
    }

    /// A `mid` past 128 bits goes in `ext[0]` under `FLAG_WIDE_MID`, with zero in the header's
    /// own field: the design's wide vector, 1e40.
    #[test]
    fn a_wide_mid_matches_the_design_vector() {
        let quote = encode_quote(
            24_000_000,
            U256::from(5u64) * U256::exp10(14),
            U256::exp10(40),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e360001010001c6bf5263400000000000000000000000000000000000")
        );
        assert_eq!(
            quote.ext,
            vec![hex(
                "0x0000000000000000000000000000001d6329f1c35ca4bfabb9f5610000000000"
            )]
        );
        // The widest inline mid stays inline.
        let max_inline = U256::from(u128::MAX);
        let inline = encode_quote(1, U256::zero(), max_inline, None, None).unwrap();
        assert!(inline.ext.is_empty());
        assert_eq!(inline.header & max_inline, max_inline);
        let wide = encode_quote(1, U256::zero(), max_inline + 1, None, None).unwrap();
        assert_eq!(wide.ext, vec![max_inline + 1]);
    }

    /// A retail delta goes in `ext` under `FLAG_RETAIL_DELTA`, after a wide `mid` when there is
    /// one: block 24,000,000, 5 bps, 1600 and 2 bps for retail, the vector
    /// `PropAMMRetail.t.sol` lands and prices from.
    #[test]
    fn a_retail_delta_matches_the_contract_vector() {
        let delta = U256::from(5u64) * U256::exp10(14);
        let retail = U256::from(2u64) * U256::exp10(14);
        let quote = encode_quote(
            24_000_000,
            delta,
            U256::from(1600u64) * U256::exp10(18),
            None,
            Some(retail),
        )
        .unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e360001040001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert_eq!(quote.ext, vec![hex("0xb5e620f48000")]);

        let wide = encode_quote(24_000_000, delta, U256::exp10(40), None, Some(retail)).unwrap();
        assert_eq!(
            wide.header,
            hex("0x0000016e360001050001c6bf5263400000000000000000000000000000000000")
        );
        assert_eq!(wide.ext, vec![U256::exp10(40), retail]);
    }

    /// What PropAMM would revert on is never encoded: a block past 48 bits, a `delta` of one
    /// whole unit or more, a zero `mid`, a retail delta above `delta`.
    #[test]
    fn encode_quote_refuses_what_propamm_refuses() {
        let one = U256::exp10(18);
        assert!(encode_quote(1 << 48, U256::zero(), one, None, None).is_err());
        assert!(encode_quote((1 << 48) - 1, U256::zero(), one, None, None).is_ok());
        assert!(encode_quote(1, one, one, None, None).is_err());
        assert!(encode_quote(1, one - 1, one, None, None).is_ok());
        assert!(encode_quote(1, U256::zero(), U256::zero(), None, None).is_err());
        let delta = U256::from(5u64);
        assert!(encode_quote(1, delta, one, None, Some(delta + 1)).is_err());
        assert!(encode_quote(1, delta, one, None, Some(delta)).is_ok());
    }

    /// `decode_quote` reads back exactly what `encode_quote` wrote, and nothing this updater
    /// would not have signed.
    #[test]
    fn decode_quote_inverts_encode_quote_and_refuses_the_rest() {
        let stored = |block, delta, mid, retail| {
            Some(StoredQuote {
                block,
                values: (PricerOutput::new(delta, mid), retail),
            })
        };
        let delta = U256::from(5u64) * U256::exp10(14);
        for mid in [
            U256::one(),
            U256::from(u128::MAX),
            U256::exp10(40),
            U256::MAX,
        ] {
            for retail in [None, Some(U256::zero()), Some(delta)] {
                let quote = encode_quote(24_000_000, delta, mid, None, retail).unwrap();
                assert_eq!(
                    decode_quote(quote.header, &quote.ext),
                    stored(24_000_000, delta, mid, retail)
                );
            }
        }
        let base = encode_quote(9, delta, U256::exp10(18), None, None).unwrap();
        // Another version, an unknown flag, a stray ext word.
        assert_eq!(
            decode_quote(base.header ^ (U256::from(3u8) << 200), &[]),
            None
        );
        assert_eq!(
            decode_quote(base.header | (U256::from(0x10u8) << 192), &[]),
            None
        );
        assert_eq!(decode_quote(base.header, &[U256::one()]), None);
        // A never-written lane: all zero.
        assert_eq!(decode_quote(U256::zero(), &[]), None);
        // The wide flag without its word, with an inline mid, or with a zero word.
        let wide = encode_quote(9, delta, U256::exp10(40), None, None).unwrap();
        assert_eq!(decode_quote(wide.header, &[]), None);
        assert_eq!(decode_quote(wide.header | U256::one(), &wide.ext), None);
        assert_eq!(decode_quote(wide.header, &[U256::zero()]), None);
        // The wide flag on a mid that fits inline: PropAMM stores it, and this updater never
        // signs it.
        assert_eq!(decode_quote(wide.header, &[U256::from(u128::MAX)]), None);
        assert_eq!(decode_quote(wide.header, &[U256::exp10(19)]), None);
        // A spread of exactly a whole unit, which PropAMM refuses and this updater never
        // signs, and the largest one below it, which it does.
        let unit = crate::config::spread_scale(crate::PRICE_DECIMALS);
        let with_delta = |delta: U256| {
            (base.header & !(U256::from(u64::MAX) << DELTA_SHIFT)) | (delta << DELTA_SHIFT)
        };
        assert_eq!(decode_quote(with_delta(unit), &[]), None);
        assert_eq!(
            decode_quote(with_delta(unit - 1), &[]),
            stored(9, unit - 1, U256::exp10(18), None)
        );
        // The retail flag without its word, with one word too many, or with a retail delta
        // above `delta`.
        let retail = encode_quote(9, delta, U256::exp10(18), None, Some(delta)).unwrap();
        assert_eq!(decode_quote(retail.header, &[]), None);
        assert_eq!(decode_quote(retail.header, &[delta, delta]), None);
        assert_eq!(decode_quote(retail.header, &[delta + 1]), None);
    }

    fn steps(text: &str) -> SizeCharges {
        SizeCharges::parse(text).unwrap()
    }

    /// The design's size-table vector, which `PropAMMSizeTable.t.sol` stores byte for byte:
    /// the base quote under `FLAG_SIZE_TABLE`, with the table `10:0, 30:2, rest:5` in `ext`.
    /// Beside a wide `mid` the table follows it, under both flags.
    #[test]
    fn a_size_table_matches_the_design_vector() {
        let table = steps("10:0, 30:2, rest:5");
        let delta = U256::from(5u64) * U256::exp10(14);
        let quote = encode_quote(
            24_000_000,
            delta,
            U256::from(1600u64) * U256::exp10(18),
            Some(&table),
            None,
        )
        .unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e360001020001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert_eq!(
            quote.ext,
            vec![hex(
                "0x000300000000000000000000000000000000000001f4493e0000c8186a000000"
            )]
        );

        let wide = encode_quote(24_000_000, delta, U256::exp10(40), Some(&table), None).unwrap();
        assert_eq!(
            wide.header,
            hex("0x0000016e360001030001c6bf5263400000000000000000000000000000000000")
        );
        assert_eq!(
            wide.ext,
            [vec![U256::exp10(40)], table.words().concat()].concat()
        );
    }

    /// The vector with both a size table and a retail delta, which `PropAMMOracle.t.sol` stores
    /// byte for byte: the retail delta follows the table's words.
    #[test]
    fn a_retail_delta_goes_after_the_size_table() {
        let table = steps("10:0, 30:2, rest:5");
        let delta = U256::from(5u64) * U256::exp10(14);
        let mid = U256::from(1600u64) * U256::exp10(18);
        let retail = U256::exp10(14);
        let quote = encode_quote(24_000_000, delta, mid, Some(&table), Some(retail)).unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e360001060001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert_eq!(
            quote.ext,
            vec![
                hex("0x000300000000000000000000000000000000000001f4493e0000c8186a000000"),
                hex("0x5af3107a4000"),
            ]
        );
    }

    /// The per-side vector `PropAMMSizeTable.t.sol` stores byte for byte: the size-table quote
    /// with `rest:3` for takers selling token1, under `FLAG_ASYM_TABLE` too, its word after the
    /// first table's.
    #[test]
    fn a_table_per_side_matches_the_design_vector() {
        let charges = SizeCharges::by_side(
            &SizeTable::parse("10:0, 30:2, rest:5").unwrap(),
            &SizeTable::parse("rest:3").unwrap(),
        )
        .unwrap();
        let quote = encode_quote(
            24_000_000,
            U256::from(5u64) * U256::exp10(14),
            U256::from(1600u64) * U256::exp10(18),
            Some(&charges),
            None,
        )
        .unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e3600010a0001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert_eq!(
            quote.ext,
            vec![
                hex("0x000300000000000000000000000000000000000001f4493e0000c8186a000000"),
                hex("0x000100000000000000000000000000000000000000000000000000000000012c"),
            ]
        );
        let wide = encode_quote(
            24_000_000,
            U256::from(5u64) * U256::exp10(14),
            U256::exp10(40),
            Some(&charges),
            None,
        )
        .unwrap();
        assert_eq!(
            wide.header,
            hex("0x0000016e3600010b0001c6bf5263400000000000000000000000000000000000")
        );
        assert_eq!(wide.ext, [vec![U256::exp10(40)], quote.ext].concat());
    }

    /// The vector with every flag but the wide `mid`, which `PropAMMSizeTable.t.sol` stores byte
    /// for byte: the retail delta sits between the two tables, in flag-bit order.
    #[test]
    fn a_retail_delta_goes_between_the_tables_per_side() {
        let charges = SizeCharges::by_side(
            &SizeTable::parse("10:0, 30:2, rest:5").unwrap(),
            &SizeTable::parse("rest:3").unwrap(),
        )
        .unwrap();
        let delta = U256::from(5u64) * U256::exp10(14);
        let mid = U256::from(1600u64) * U256::exp10(18);
        let retail = Some(U256::exp10(14));
        let quote = encode_quote(24_000_000, delta, mid, Some(&charges), retail).unwrap();
        assert_eq!(
            quote.header,
            hex("0x0000016e3600010e0001c6bf526340000000000000000056bc75e2d631000000")
        );
        assert_eq!(
            quote.ext,
            vec![
                hex("0x000300000000000000000000000000000000000001f4493e0000c8186a000000"),
                hex("0x5af3107a4000"),
                hex("0x000100000000000000000000000000000000000000000000000000000000012c"),
            ]
        );
    }

    /// A quote with a table per side reads back with both, and not at all as one table, with
    /// `FLAG_ASYM_TABLE` and no first table, with the same table twice, which this updater
    /// publishes as one, or with more words than a pair may publish.
    #[test]
    fn decode_quote_reads_back_a_table_per_side() {
        let delta = U256::from(5u64) * U256::exp10(14);
        let flags = |header: U256, flags: u8| {
            (header & !(U256::from(0xffu8) << FLAGS_SHIFT)) | (U256::from(flags) << FLAGS_SHIFT)
        };
        let charges = SizeCharges::by_side(
            &SizeTable::parse("10:0, 30:2, rest:5").unwrap(),
            &SizeTable::parse("1:1, 2:2, 3:3, 4:4, 5:5, 6:6, 7:7, rest:8").unwrap(),
        )
        .unwrap();
        for mid in [U256::exp10(18), U256::exp10(40)] {
            for retail in [None, Some(U256::zero()), Some(delta)] {
                let quote = encode_quote(9, delta, mid, Some(&charges), retail).unwrap();
                assert_eq!(
                    decode_quote(quote.header, &quote.ext),
                    Some(StoredQuote {
                        block: 9,
                        values: (
                            PricerOutput::new(delta, mid).with_size_charges(charges),
                            retail
                        ),
                    })
                );
                assert_eq!(
                    decode_quote(quote.header, &quote.ext[..quote.ext.len() - 1]),
                    None
                );
            }
            let quote = encode_quote(9, delta, mid, Some(&charges), None).unwrap();
            let wide = u8::from(mid > U256::from(u128::MAX));
            assert_eq!(
                decode_quote(flags(quote.header, wide | FLAG_SIZE_TABLE), &quote.ext),
                None
            );
            assert_eq!(
                decode_quote(flags(quote.header, wide | FLAG_ASYM_TABLE), &quote.ext),
                None
            );
            let one = SizeTable::parse("10:0, 30:2, rest:5").unwrap().words();
            let mut twice = quote.ext[..usize::from(wide)].to_vec();
            twice.extend([one.clone(), one].concat());
            assert_eq!(decode_quote(quote.header, &twice), None);
            let two_words = SizeTable::parse("1:0, 2:1, 3:2, 4:3, 5:4, 6:5, rest:6").unwrap();
            let mut four = quote.ext[..usize::from(wide)].to_vec();
            four.extend(two_words.words());
            four.extend(&quote.ext[quote.ext.len() - 2..]);
            assert_eq!(decode_quote(quote.header, &four), None);
        }
        // With no table at all.
        let plain = encode_quote(9, delta, U256::exp10(18), None, None).unwrap();
        assert_eq!(
            decode_quote(flags(plain.header, FLAG_ASYM_TABLE), &[]),
            None
        );
    }

    /// Both send paths build their transaction from `update_overrides`, which takes the gas
    /// limit from the table the update carries and leaves nothing for the SDK to fill in.
    #[test]
    fn update_overrides_carry_the_updates_gas_limit_and_leave_nothing_to_fill() {
        let table = steps("10:0, 30:2, rest:5");
        let o = update_overrides(&params(), Some(&table), 3, 40, 2);
        assert_eq!(o.gas_limit, Some(update_gas_limit(Some(&table), false)));
        assert!(o.gas_limit > Some(UPDATE_GAS_LIMIT));
        let with_retail = UpdateParams {
            retail_delta: Some(crate::retail::RetailDelta::parse("0.0002").unwrap()),
            ..params()
        };
        assert_eq!(
            update_overrides(&with_retail, Some(&table), 3, 40, 2).gas_limit,
            o.gas_limit.map(|limit| limit + EXT_WORD_GAS)
        );
        assert_eq!(
            (
                o.nonce,
                o.max_fee_per_gas,
                o.max_priority_fee_per_gas,
                o.chain_id
            ),
            (Some(3), Some(40), Some(2), Some(params().chain_id))
        );
        assert_eq!(
            update_overrides(&params(), None, 3, 40, 2).gas_limit,
            Some(UPDATE_GAS_LIMIT)
        );
    }

    /// PropAMM refuses a table whose top row, with `delta`, brings the spread to a whole
    /// unit, so that is never encoded either; without the table the same `delta` is.
    #[test]
    fn encode_quote_refuses_a_top_charge_that_takes_the_whole_spread() {
        let unit = crate::config::spread_scale(crate::PRICE_DECIMALS);
        let table = steps("10:1, rest:5");
        let top = U256::from(5u64) * U256::exp10(14);
        let err = encode_quote(1, unit - top, U256::one(), Some(&table), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("top size_charges row"),
            "{err:#}"
        );
        assert!(encode_quote(1, unit - top - 1, U256::one(), Some(&table), None).is_ok());
        assert!(encode_quote(1, unit - top, U256::one(), None, None).is_ok());
    }

    /// A quote reads back with the table it carries, word for word, and not at all with
    /// words added or missing, the table's words without its flag, a table this updater
    /// never publishes, or a spread its top row leaves nothing of.
    #[test]
    fn decode_quote_reads_back_the_table_the_quote_carries() {
        let delta = U256::from(5u64) * U256::exp10(14);
        let table = steps("10:0, 30:2, rest:5");
        let long = steps("1:1, 2:2, 3:3, 4:4, 5:5, 6:6, 7:7, rest:8");
        for mid in [U256::exp10(18), U256::exp10(40)] {
            for (t, retail) in [
                (&table, None),
                (&long, None),
                (&table, Some(delta)),
                (&long, Some(U256::zero())),
            ] {
                let quote = encode_quote(9, delta, mid, Some(t), retail).unwrap();
                assert_eq!(
                    decode_quote(quote.header, &quote.ext),
                    Some(StoredQuote {
                        block: 9,
                        values: (PricerOutput::new(delta, mid).with_size_charges(*t), retail),
                    })
                );
                let mut extra = quote.ext.clone();
                extra.push(U256::zero());
                assert_eq!(decode_quote(quote.header, &extra), None);
                assert_eq!(
                    decode_quote(quote.header, &quote.ext[..quote.ext.len() - 1]),
                    None
                );
            }
            let bare = encode_quote(9, delta, mid, None, None).unwrap();
            let (read, _) = decode_quote(bare.header, &bare.ext).unwrap().values;
            assert_eq!(read.size_charges, None);
            let flagged = encode_quote(9, delta, mid, Some(&table), None).unwrap();
            let unflagged = flagged.header & !(U256::from(FLAG_SIZE_TABLE) << FLAGS_SHIFT);
            assert_eq!(decode_quote(unflagged, &flagged.ext), None);
            // The top row charging the whole fill, which `PropAMM` refuses.
            let mut whole = flagged.ext.clone();
            let last = whole.len() - 1;
            whole[last] ^= (U256::from(500u64) ^ U256::from(1_000_000u64)) << 80;
            assert_eq!(decode_quote(flagged.header, &whole), None);
        }
        let unit = crate::config::spread_scale(crate::PRICE_DECIMALS);
        let top = U256::from(5u64) * U256::exp10(14);
        let edge = encode_quote(9, unit - top - 1, U256::one(), Some(&table), None).unwrap();
        assert!(decode_quote(edge.header, &edge.ext).is_some());
        let past = edge.header + (U256::one() << DELTA_SHIFT);
        assert_eq!(decode_quote(past, &edge.ext), None);
    }

    /// The gas limit covers a newly listed pair's first update, every slot it writes fresh,
    /// as `contracts/test/PropAMMGas.t.sol` measures it with the most rows each limit is set
    /// for; plus the transaction's intrinsic gas and its calldata, at the standard price or
    /// the EIP-7623 floor, whichever is higher. CI holds the committed figures to the measured
    /// ones (`.github/workflows/ci.yml`, the contracts job).
    #[test]
    fn the_gas_limit_covers_a_fresh_pairs_update() {
        let snapshot: serde_json::Value = serde_json::from_str(include_str!(
            "../../contracts/snapshots/PropAMMGasTest.json"
        ))
        .unwrap();
        // No table, the most rows each limit is set for (one, two and three words), and a
        // table per side in two and three words; each with a retail delta and without.
        let max_rows = crate::size_table::MAX_ROWS;
        for (rows, second, retail, name) in [
            (0, 0, false, "update_wideMid_fresh"),
            (6, 0, false, "update_sizeTable6_fresh"),
            (12, 0, false, "update_sizeTable12_fresh"),
            (max_rows, 0, false, "update_sizeTable18_fresh"),
            (6, 6, false, "update_asymTable6_6_fresh"),
            (6, 12, false, "update_asymTable6_12_fresh"),
            (12, 6, false, "update_asymTable12_6_fresh"),
            (0, 0, true, "update_wideMid_retail_fresh"),
            (6, 0, true, "update_sizeTable6_retail_fresh"),
            (12, 0, true, "update_sizeTable12_retail_fresh"),
            (max_rows, 0, true, "update_sizeTable18_retail_fresh"),
            (6, 6, true, "update_asymTable6_6_retail_fresh"),
            (6, 12, true, "update_asymTable6_12_retail_fresh"),
            (12, 6, true, "update_asymTable12_6_retail_fresh"),
        ] {
            let measured: u64 = snapshot[name]
                .as_str()
                .and_then(|gas| gas.parse().ok())
                .unwrap_or_else(|| panic!("{name} is not in the gas snapshot"));
            // The tables the contract test publishes: row i ends at 5(i + 1)% and charges i bp,
            // a second side's from 1 bp.
            let text = |rows: usize, from: usize| {
                (0..rows)
                    .map(|i| match i + 1 == rows {
                        true => format!("rest:{}", from + i),
                        false => format!("{}:{}", 5 * (i + 1), from + i),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let table = (rows > 0).then(|| {
                let first = SizeTable::parse(&text(rows, 0)).unwrap();
                match second {
                    0 => SizeCharges::both(&first),
                    _ => SizeCharges::by_side(&first, &SizeTable::parse(&text(second, 1)).unwrap())
                        .unwrap(),
                }
            });
            assert_eq!(
                table.as_ref().map_or(0, |t| t.word_count()),
                rows.div_ceil(6) + second.div_ceil(6)
            );
            let quote = PricerOutput {
                size_charges: table,
                ..PricerOutput::new(U256::from(6u64) * U256::exp10(14), U256::exp10(40))
            };
            let retail_delta = retail.then(|| U256::from(2u64) * U256::exp10(14));
            let values = (quote, retail_delta);
            let calldata = update_calldata(&params(), &stamp(), values, Some(u64::MAX)).unwrap();
            // Priced as if no byte were zero: a pair's lane is a hash, and its prices and table
            // can fill their words.
            let tokens = 4 * calldata.len() as u64;
            let needed = 21_000 + (4 * tokens + measured).max(10 * tokens);
            let limit = update_gas_limit(table.as_ref(), retail);
            let words = (rows.div_ceil(6) + second.div_ceil(6)) as u64 + u64::from(retail);
            assert_eq!(limit, UPDATE_GAS_LIMIT + EXT_WORD_GAS * words, "{name}");
            assert!(
                needed <= limit,
                "{name}: {needed} gas needed, {limit} the limit"
            );
        }
    }

    /// Each side's table takes words of its own, so two one-row tables raise the limit by two
    /// words, not one.
    #[test]
    fn the_gas_limit_counts_each_sides_words() {
        let table = |text: &str| SizeTable::parse(text).unwrap();
        let sides = SizeCharges::by_side(&table("rest:1"), &table("rest:2")).unwrap();
        assert_eq!(
            update_gas_limit(Some(&sides), false),
            UPDATE_GAS_LIMIT + 2 * 25_000
        );
        assert_eq!(
            update_gas_limit(Some(&sides), true),
            UPDATE_GAS_LIMIT + 3 * 25_000
        );
        let both = SizeCharges::both(&table("10:0, 20:1, 30:2, 40:3, 50:4, rest:5"));
        assert_eq!(
            update_gas_limit(Some(&both), false),
            UPDATE_GAS_LIMIT + 25_000
        );
        assert_eq!(update_gas_limit(None, false), UPDATE_GAS_LIMIT);
    }

    /// Unpriceable input fails the calldata rather than encoding a quote PropAMM reverts on.
    #[test]
    fn update_calldata_fails_closed() {
        for (delta, mid, retail) in [
            (U256::exp10(18), U256::one(), None),
            (U256::zero(), U256::zero(), None),
            (U256::one(), U256::one(), Some(U256::from(2u64))),
        ] {
            let values = (PricerOutput::new(delta, mid), retail);
            assert!(update_calldata(&params(), &stamp(), values, None).is_err());
        }
    }

    #[test]
    fn update_stamp_derives_from_parent_header() {
        let parent = BlockHeader {
            number: 23_999_999,
            timestamp: 1_755_000_000,
            base_fee_per_gas: Some(7),
            ..Default::default()
        };
        let stamp = UpdateStamp::from_parent(&parent).unwrap();
        assert_eq!(stamp.block, 24_000_000);
        assert_eq!(stamp.ts, 1_755_000_012);
        assert_eq!(stamp.parent_base_fee, 7);
        // Past the 2106 wrap a u32 timestamp would hit: `maxTs` is a uint64.
        let past_2106 = BlockHeader {
            timestamp: u64::from(u32::MAX),
            ..parent.clone()
        };
        assert_eq!(
            UpdateStamp::from_parent(&past_2106).unwrap().ts,
            u64::from(u32::MAX) + BLOCK_TIME_SECS
        );
        // A chain without a base fee cannot price the max fee.
        let no_base_fee = BlockHeader {
            base_fee_per_gas: None,
            ..parent.clone()
        };
        assert!(UpdateStamp::from_parent(&no_base_fee).is_err());
        // The header keeps 48 bits of block number.
        let last = BlockHeader {
            number: (1 << 48) - 2,
            ..parent.clone()
        };
        assert_eq!(
            UpdateStamp::from_parent(&last).unwrap().block,
            (1 << 48) - 1
        );
        let past = BlockHeader {
            number: (1 << 48) - 1,
            ..parent.clone()
        };
        assert!(UpdateStamp::from_parent(&past).is_err());
        let overflow = BlockHeader {
            timestamp: u64::MAX,
            ..parent
        };
        assert!(UpdateStamp::from_parent(&overflow).is_err());
    }

    /// A missed slot leaves the target block's number where it was but moves `maxTs` one
    /// block time on: the next block keeps the number and carries the next slot's time.
    #[test]
    fn a_missed_slot_moves_the_stamp_one_block_time_on_and_keeps_the_block() {
        let stamp = stamp();
        let missed_at = stamp.missed_at();
        // Up to the moment the slot counts as missed, the stamp stands.
        assert_eq!(stamp.after_missed_slots(missed_at - 1).unwrap(), stamp);
        // From then on, the next slot's.
        let next = stamp.after_missed_slots(missed_at).unwrap();
        assert_eq!(next.ts, stamp.ts + BLOCK_TIME_SECS);
        // Same target block, priced off the same parent.
        assert_eq!(next.block, stamp.block);
        assert_eq!(next.parent_base_fee, stamp.parent_base_fee);
        // And the new stamp's own slot is not yet missed at that moment.
        assert!(next.missed_at() > missed_at);
    }

    /// After an outage several slots may have passed: step straight to the first slot
    /// still ahead rather than through each missed one a block time at a time.
    #[test]
    fn several_missed_slots_are_skipped_in_one_step() {
        let stamp = stamp();
        let now = stamp.missed_at() + 2 * BLOCK_TIME_SECS + 1;
        let next = stamp.after_missed_slots(now).unwrap();
        assert_eq!(next.ts, stamp.ts + 3 * BLOCK_TIME_SECS);
        assert_eq!(next.block, stamp.block);
        assert!(next.missed_at() > now, "the new slot must still be ahead");
        let far_future = UpdateStamp {
            ts: u64::MAX - 1,
            ..stamp
        };
        assert!(far_future.after_missed_slots(u64::MAX).is_err());
    }

    #[test]
    fn next_block_max_fee_covers_worst_case_base_fee_rise() {
        // Twice the parent base fee plus the tip: the next block's base fee can rise at
        // most 12.5%, so 2x always covers it.
        assert_eq!(
            next_block_max_fee(10_000_000_000, 2_000_000_000),
            22_000_000_000
        );
        // The property the doc comment claims: strictly covers a +12.5% rise.
        let base = 10_000_000_000;
        assert!(next_block_max_fee(base, 0) > base + base / 8);
        // Saturates instead of overflowing on absurd inputs.
        assert_eq!(next_block_max_fee(u64::MAX, 5), u64::MAX);
        assert_eq!(next_block_max_fee(u64::MAX / 2 + 1, u64::MAX), u64::MAX);
    }

    fn feed_of(mid: U256) -> (tokio::sync::watch::Sender<Option<PriceSample>>, ValueSource) {
        let sample = PriceSample {
            delta: U256::from(50_000_000_000_000u64), // 0.5bp at 1e18
            mid,
            at: std::time::Instant::now(),
            wall: SystemTime::now(),
            divergence: U256::zero(),
        };
        // The sender is returned so the channel outlives the source.
        let (tx, rx) = tokio::sync::watch::channel(Some(sample));
        (tx, ValueSource::feed_for_tests(rx, None, false, 18))
    }

    /// The average of a pair's venues looks like a price whether or not the
    /// venues agree, so the composite says how far they disagree and the core withdraws
    /// the quote past the pair's limit: here the default, 20 half-spreads of the 0.5 bp
    /// this lane publishes, 10 bp. Nothing latches: the venues agreeing again is the tick
    /// that quotes.
    #[test]
    fn a_market_whose_venues_disagree_is_withdrawn_until_they_agree() {
        let mid = U256::from(4_000u64) * U256::exp10(18);
        let (tx, source) = feed_of(mid);
        let with = |divergence: u64| {
            let mut sample = (*tx.borrow()).unwrap();
            sample.divergence = U256::from(divergence);
            tx.send_replace(Some(sample));
            source.current_detailed(&MidBand::default())
        };
        let ten_bp = 1_000_000_000_000_000u64;

        assert!(with(0).is_ok(), "one venue, or venues that agree");
        assert!(with(ten_bp).is_ok(), "at the limit is inside it");

        let err = with(ten_bp + 1).unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::SourceDivergence));
        assert!(
            err.to_string().contains("venues disagree by 0.1000%"),
            "{err}"
        );

        assert!(with(ten_bp / 2).is_ok(), "they agree again, and it quotes");
    }

    fn feed_of_empty() -> (tokio::sync::watch::Sender<Option<PriceSample>>, ValueSource) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (tx, ValueSource::feed_for_tests(rx, None, false, 18))
    }

    /// The vault-drain case: an ETHUSDC feed wired (uninverted) onto a USDC/WETH lane
    /// publishes ~4000 where ~0.00025 belongs. The pair's band is what stops it reaching a
    /// signature, and it is enforced inside `current` so no send path can forget it.
    #[test]
    fn a_feed_mid_outside_the_pairs_band_is_refused() {
        let weth_per_usdc_band = MidBand {
            min: Some(U256::from(200_000_000_000_000u64)),
            max: Some(U256::from(300_000_000_000_000u64)),
        };
        let eth_in_usdc = U256::from(4_000u64) * U256::exp10(18);
        let (_tx, wrong_orientation) = feed_of(eth_in_usdc);
        assert!(wrong_orientation.current(&weth_per_usdc_band).is_err());

        // The correctly-oriented mid (what feed::spawn_feed delivers for an inverted
        // pair) passes the same band, delta untouched.
        let (_tx, inverted) = feed_of(U256::from(250_000_000_000_000u64));
        let (delta, mid) = inverted.current(&weth_per_usdc_band).unwrap();
        assert_eq!(mid, U256::from(250_000_000_000_000u64));
        assert_eq!(delta, U256::from(50_000_000_000_000u64));
    }

    /// A USDC/USDT pair priced `fixed` at 1.0001 with a half-spread of `delta` (2 bp,
    /// 2e14, is the old deploy template's), streaming USDCUSDT, banded at [0.995, 1.005].
    fn fixed_stable_over(
        market_mid: U256,
        at: std::time::Instant,
        delta: U256,
    ) -> (
        tokio::sync::watch::Sender<Option<PriceSample>>,
        ValueSource,
        MidBand,
    ) {
        let sample = PriceSample {
            delta: U256::zero(),
            mid: market_mid,
            divergence: U256::zero(),
            at,
            wall: SystemTime::now(),
        };
        let (tx, rx) = tokio::sync::watch::channel(Some(sample));
        let source = ValueSource::fixed_over_market_for_tests(
            rx,
            delta,
            U256::from(1_000_100_000_000_000_000u64),
            18,
        );
        let band = MidBand {
            min: Some(U256::from(995_000_000_000_000_000u64)),
            max: Some(U256::from(1_005_000_000_000_000_000u64)),
        };
        (tx, source, band)
    }

    const TWO_BP: u64 = 200_000_000_000_000;
    const FIVE_PERCENT: u64 = 50_000_000_000_000_000;

    /// A depeg's slide: USDC at 1.0000, 0.9997, 0.975, 0.915 and 0.88
    /// USDT. A fixed 1.0001 with a 2 bp half-spread bids about 0.99990, so the first step
    /// already puts the market under its bid and an arbitrageur sells it USDC at par; the
    /// pair must not quote from there on. It stops on its own quote, with no band at all,
    /// and the same the other way, on a USDT depeg past its ask.
    #[test]
    fn a_fixed_pair_never_quotes_a_market_outside_its_own_quote() {
        let now = std::time::Instant::now();
        let no_band = MidBand::default();
        let at = |mid: u64| U256::from(mid) * U256::exp10(14);
        let (_tx, at_par, _) = fixed_stable_over(at(10_000), now, U256::from(TWO_BP));
        assert_eq!(
            at_par.current(&no_band).unwrap(),
            (U256::from(TWO_BP), at(10_001))
        );
        for market in [9_997, 9_750, 9_150, 8_800, 10_005] {
            let (_tx, off, _) = fixed_stable_over(at(market), now, U256::from(TWO_BP));
            let refused = off
                .current(&no_band)
                .expect_err("the market is outside the fixed price's quote");
            assert!(
                refused.to_string().contains("own quote"),
                "{market}: {refused}"
            );
        }
    }

    /// The band judges the market's mid too, not only the published one: a fixed price
    /// whose quote is wide enough to accept a market at 0.97 still stops there, because
    /// the market has left [0.995, 1.005]. And the other way, at 1.03.
    #[test]
    fn the_band_judges_the_market_as_well_as_the_published_mid() {
        let now = std::time::Instant::now();
        let wide = U256::from(FIVE_PERCENT);
        let (_tx, at_par, band) = fixed_stable_over(U256::exp10(18), now, wide);
        assert_eq!(
            at_par.current(&band).unwrap(),
            (wide, U256::from(1_000_100_000_000_000_000u64))
        );

        let (_tx, depegged, band) =
            fixed_stable_over(U256::from(970_000_000_000_000_000u64), now, wide);
        let refused = depegged
            .current(&band)
            .expect_err("USDC at 0.97 USDT is outside the band");
        assert_eq!(refused.kind(), Some(UnusableKind::OutOfBand));
        assert!(refused.to_string().contains("market's mid"), "{refused}");

        // And the other way: a USDT depeg raises USDC's price in USDT past max_mid.
        let (_tx, above, band) =
            fixed_stable_over(U256::from(1_030_000_000_000_000_000u64), now, wide);
        let refused = above
            .current(&band)
            .expect_err("USDC at 1.03 USDT is outside the band");
        assert_eq!(refused.kind(), Some(UnusableKind::OutOfBand));
        assert!(refused.to_string().contains("above"), "{refused}");
    }

    /// The market's mid is judged in lane orientation, the band's: on an inverted lane (WETH
    /// per USDC, about 1/4000) a market that leaves the band is refused the same way. The
    /// fixed price's half-spread is 50%, so its own quote accepts the market and the band
    /// is what refuses it.
    #[test]
    fn the_market_is_judged_in_lane_orientation_on_an_inverted_lane() {
        let over = |market_mid: U256| {
            let sample = PriceSample {
                delta: U256::zero(),
                mid: market_mid,
                divergence: U256::zero(),
                at: std::time::Instant::now(),
                wall: SystemTime::now(),
            };
            let (tx, rx) = tokio::sync::watch::channel(Some(sample));
            let source = ValueSource::fixed_over_market_for_tests_on(
                rx,
                U256::from(500_000_000_000_000_000u64),
                U256::from(250_000_000_000_000u64),
                18,
                true,
            );
            (tx, source)
        };
        let band = MidBand {
            min: Some(U256::from(200_000_000_000_000u64)),
            max: Some(U256::from(300_000_000_000_000u64)),
        };
        let (_tx, inside) = over(U256::from(250_000_000_000_000u64));
        assert!(inside.current(&band).is_ok());
        // WETH at about 2857 USDC: 0.00035 WETH per USDC, past max_mid on the lane.
        let (_tx, outside) = over(U256::from(350_000_000_000_000u64));
        let refused = outside
            .current(&band)
            .expect_err("the market left the band");
        assert_eq!(refused.kind(), Some(UnusableKind::OutOfBand));
    }

    /// A fixed pair that streams depends on its stream: when the stream goes quiet it stops
    /// quoting, rather than going back to publishing its constant unwatched.
    #[test]
    fn a_fixed_pair_withdraws_when_its_market_goes_stale() {
        let long_ago = std::time::Instant::now() - MAX_PRICE_AGE - Duration::from_secs(1);
        let (_tx, stale, band) = fixed_stable_over(U256::exp10(18), long_ago, U256::from(TWO_BP));
        let refused = stale
            .current(&band)
            .expect_err("a stale market is no market");
        assert_eq!(refused.kind(), Some(UnusableKind::Stale));
    }

    #[tokio::test]
    async fn changed_resolves_on_a_new_sample_and_never_on_a_static_source() {
        let (tx, mut source) = feed_of(U256::exp10(18));
        // A fresh sample wakes it.
        tx.send(Some(PriceSample {
            delta: U256::from(1u64),
            mid: U256::exp10(18),
            at: std::time::Instant::now(),
            wall: SystemTime::now(),
            divergence: U256::zero(),
        }))
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), source.changed())
            .await
            .expect("a new sample must wake changed()");

        // A static source never does, so a select! arm on it never wins.
        let mut static_source = ValueSource::fixed_for_tests(U256::zero(), U256::one(), 18);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), static_source.changed())
                .await
                .is_err()
        );
    }

    #[test]
    fn no_sample_renders_exactly_as_before() {
        let (_tx, source) = feed_of_empty();
        let err = source.current(&MidBand::default()).unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::NoSample));
        assert_eq!(err.to_string(), "no usable price from the feed");
    }

    /// `Stale` is the one `Unusable` message this branch retyped by hand (`ensure!` ->
    /// `format!`), and it had no test at all before this — `NoSample` and both
    /// `OutOfBand` messages were already pinned. Driven with a sample stamped 60s in the
    /// past on both clocks rather than by sleeping past `MAX_PRICE_AGE`: `at`/`wall` are
    /// plain fields on `PriceSample`, so backdating them is deterministic and instant,
    /// where a real sleep would make the test slow and (on a loaded CI runner) flaky.
    #[test]
    fn stale_renders_the_measured_age_with_the_untouched_suffix() {
        let sample = PriceSample {
            delta: U256::from(50_000_000_000_000u64),
            mid: U256::exp10(18),
            at: std::time::Instant::now() - Duration::from_secs(60),
            wall: SystemTime::now() - Duration::from_secs(60),
            divergence: U256::zero(),
        };
        let (_tx, rx) = tokio::sync::watch::channel(Some(sample));
        let source = ValueSource::feed_for_tests(rx, None, false, 18);
        let err = source.current(&MidBand::default()).unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::Stale));
        // The `{age:.0?}` prefix is a measured Duration and can differ by a millisecond
        // between the two clocks read in `sample()`, so match the invariant suffix rather
        // than the exact age — the property worth pinning is the wording, not the number.
        assert!(
            err.to_string()
                .ends_with("old; refusing to push a stale value"),
            "{err}"
        );
    }

    #[test]
    fn out_of_band_low_renders_exactly_as_before() {
        let band = MidBand {
            min: Some(U256::exp10(18)),
            max: None,
        };
        let low = U256::exp10(17);
        let err = band.check(low).unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::OutOfBand));
        assert_eq!(
            err.to_string(),
            format!(
                "mid {low} is below this pair's min_mid {}; refusing to publish it",
                U256::exp10(18)
            )
        );
    }

    #[test]
    fn out_of_band_high_renders_exactly_as_before() {
        let band = MidBand {
            min: None,
            max: Some(U256::exp10(18)),
        };
        let high = U256::exp10(19);
        let err = band.check(high).unwrap_err();
        assert_eq!(err.kind(), Some(UnusableKind::OutOfBand));
        assert_eq!(
            err.to_string(),
            format!(
                "mid {high} is above this pair's max_mid {}; refusing to publish it",
                U256::exp10(18)
            )
        );
    }

    #[test]
    fn every_kind_has_a_distinct_label() {
        let labels: Vec<&str> = UnusableKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            labels,
            [
                "no_sample",
                "stale",
                "out_of_band",
                "delta_overflow",
                "panic",
                "source_divergence",
            ]
        );
        // A pricer may not declare a reason that is the core's: the list it is checked
        // against must be exactly these labels.
        assert_eq!(crate::pricing::RESERVED_REASONS, labels.as_slice());
        // Indexing pre-bound children by `kind as usize` requires ALL to be in declaration order.
        for (i, k) in UnusableKind::ALL.into_iter().enumerate() {
            assert_eq!(k as usize, i);
        }
    }
}
