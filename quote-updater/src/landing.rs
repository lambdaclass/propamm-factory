//! Did the update land? The per-block `latestQuote` read-back both send paths verify with,
//! the miss counter the `PusherLandingUnverified` alert reads, and the signer-runway check
//! priced off the same block. The constants the alert rules mirror live at the crate root
//! (`NOT_LANDING_BLOCKS`, `RUNWAY_CHECK_BLOCKS`) and in `update.rs` (`MAX_PRICE_AGE`,
//! `BLOCK_TIME_SECS`); the test at the bottom pins the rules file to them.

use std::collections::HashSet;

use ethrex_common::{Address, U256};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_rpc::{clients::eth::EthClient, types::block_identifier::BlockIdentifier};
use eyre::Result;

use crate::{
    NOT_LANDING_BLOCKS,
    metrics::{self, LandingResult, RpcCall},
    pair::SendOpts,
    preflight,
    rpc::{bounded, call_view, decode_return_data},
};

const LATEST_QUOTE_SIG: &str = "latestQuote(uint256)";

/// What PusherSignerNearlyDry prices one landed update at: a normal update's gas, and a
/// normal day's base fee. The rule repeats both; the alert-rule test pins them together.
#[cfg(test)]
pub(crate) const ALERT_UPDATE_GAS: u64 = 45_000;
#[cfg(test)]
pub(crate) const ALERT_BASE_FEE_WEI: u64 = 200_000_000;
/// The base fee PusherSignerDry prices a key's next bid at: below that bid, a key is down to
/// its last updates, and has none once the base fee reaches this.
#[cfg(test)]
const ALERT_DRY_BASE_FEE_WEI: u64 = 500_000_000;

/// `latestQuote(lane)` calldata: the pair's last stored header and `ext`, whatever block they
/// are for. It never reverts on a stale or unwritten quote (an unwritten one is a zero
/// header), so a failed call is the RPC's, not a miss.
pub(crate) fn latest_quote_calldata(lane: U256) -> Result<Vec<u8>> {
    Ok(encode_calldata(LATEST_QUOTE_SIG, &[Value::Uint(lane)])?)
}

/// A `latestQuote` return: the header and its `ext` words, or `None` if it is not one.
pub(crate) fn decode_latest_quote(ret: &[u8]) -> Option<(U256, Vec<U256>)> {
    let values = decode_return_data("r(uint256,uint256[])", ret).ok()?;
    let [Value::Uint(header), Value::Array(ext)] = values.as_slice() else {
        return None;
    };
    let ext = ext
        .iter()
        .map(|word| match word {
            Value::Uint(v) => Some(*v),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((*header, ext))
}

/// Whether a pair's update for one target block reached the chain.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Landing {
    /// Nothing was quoted for the block — the feed was stale, or the quote was withdrawn —
    /// so nothing was expected to land and the block says nothing about the pair's health.
    NotQuoted,
    Landed,
    /// A transaction was quoted for the block and the pair's quote is not for it.
    Missed,
    /// The pair holds a quote for the block that is not this process's: a price it did not
    /// sign while this pair's key landed nothing in the block, or a shape it never signs.
    /// Another key wrote it: the instance lets every updater quote every pair, so any other
    /// pair's key can.
    Foreign,
    /// The read-back itself failed, so inclusion is unknown. Never counted as landed: an
    /// unverifiable state must not render as a healthy one.
    Unknown,
}

/// Reads the pair's quote back at `block` (`latestQuote` on the target), and reports whether
/// this pair's update for that block is what it holds.
///
/// Without this the builder path has no landed-verification at all. `sign_update_tx`
/// overrides the gas limit, so nothing estimates gas and nothing touches the balance:
/// signing succeeds, the builders ack, and the per-block line prints normally while the
/// transaction can never be included. A key that has run dry, a builder dropping the
/// quote, wrong `asset_pairs` semantics and a missed slot that makes `maxTs` wrong all
/// render identically to success until something reads the quote.
///
/// `signed` is every quote this pair signed for the block, each with the size table and the
/// retail delta it carried, which the one read back must carry word for word to be it. The
/// block alone cannot say whose update the pair holds: the instance takes a quote only in the
/// block its header names, so every write to a pair in one block is stamped alike, and the
/// price is what tells this pair's write from another key's.
///
/// A price that is none of those is not yet another key's. This process is not the only
/// thing that signs with this pair's key: the loop that ran before a restart or a reload
/// did, moments ago and for this same block, and so does a second updater left running.
/// `signer` settles it: the key, and the nonce every update this loop signed for the block
/// carried. If the key's nonce at the block is past that one, a transaction of the key's
/// is in the chain by this block, and the pair's quote is counted as its own
/// ([`attribution`]). That is a reading, not a proof: another key writing a price this pair
/// signed, or a reverted transaction of this key's that spent the nonce, reads as a landing
/// too. Only a successful receipt for a transaction this pair signed settles a block.
///
/// One `eth_call` per pair per block, next to the process-wide head watcher's polls (~48
/// per block at the default cadence, or a slow liveness check under a subscription), and a
/// nonce read on the rare block whose price this process did not sign.
pub(crate) async fn verify_landed(
    client: &EthClient,
    metrics: &metrics::PairMetrics,
    opts: &SendOpts,
    params: &crate::update::UpdateParams,
    block: u64,
    signed: &HashSet<crate::update::QuoteValues>,
    signer: (Address, u64),
) -> Landing {
    let Ok(calldata) = latest_quote_calldata(params.lane) else {
        return Landing::Unknown;
    };
    // Pinned to the target block: at `latest` a later block's update would answer for this
    // one. Wrapped in `timed` under `RpcCall::EthCall`: this is the read whose failure
    // produces `Landing::Unknown`, the outcome `PusherLandingUnverified` pages on, so its
    // error rate is where an operator paged by it looks first.
    let call = metrics::timed(
        metrics,
        RpcCall::EthCall,
        call_view(
            client,
            opts.target,
            calldata,
            None,
            Some(BlockIdentifier::Number(block)),
        ),
    )
    .await;
    let Ok(ret) = call else {
        return Landing::Unknown;
    };
    let Some((header, ext)) = decode_latest_quote(&ret) else {
        return Landing::Unknown;
    };
    match held_at(block, header, &ext, signed) {
        Held::Missed => return Landing::Missed,
        Held::Signed => return Landing::Landed,
        Held::Unsignable => return Landing::Foreign,
        Held::Unsigned => {}
    }
    // At the block, like the lane: a nonce read at `latest` or `pending` could come from a
    // node that has not seen the block yet, and would say the key landed nothing.
    let (address, signed_with) = signer;
    let nonce = metrics::timed(
        metrics,
        RpcCall::GetNonce,
        bounded(client.get_nonce(address, BlockIdentifier::Number(block))),
    )
    .await;
    attribution(nonce.ok(), signed_with)
}

/// Whose a price this process did not sign is, from the signer's nonce at the block it is
/// stamped for (`None` when that could not be read) and the nonce this process signed the
/// block's updates with.
///
/// Past it, the key landed a transaction by this block, and the price is counted as the
/// key's own landing. That is a reading, not a proof: the transaction may have reverted, or
/// been another of the key's, and another key's update may have landed after this key's in
/// the same block; each reads as a landing. Not past it, the key landed nothing, and
/// something else wrote the lane.
fn attribution(nonce_at_block: Option<u64>, signed_with: u64) -> Landing {
    match nonce_at_block {
        Some(nonce) if nonce > signed_with => Landing::Landed,
        Some(_) => Landing::Foreign,
        // Never a foreign write on a guess: that is a page telling someone to revoke a key.
        None => Landing::Unknown,
    }
}

/// What a read-back means for a block no builder was holding this pair's quote for when it
/// was built: the feed was stale, the quote was withdrawn, nothing was ever acknowledged.
///
/// An update in the lane under the block's stamp is there all the same, whether it is one
/// this pair had signed before it withdrew (a builder is asked to drop a withdrawn quote,
/// and nothing makes it) or another key's. Nothing else says anything: no update was
/// expected, so one not being there is not a miss, and a read-back that failed is not a
/// landing nobody could verify.
pub(crate) fn unquoted(landing: Landing) -> Landing {
    match landing {
        Landing::Landed | Landing::Foreign => landing,
        Landing::Missed | Landing::Unknown | Landing::NotQuoted => Landing::NotQuoted,
    }
}

/// What the pair's quote read back at `block` holds, before the key's nonce is asked.
#[derive(Debug, PartialEq, Eq)]
enum Held {
    /// A header for another block (an unwritten one is block zero): the ordinary block with
    /// no swap.
    Missed,
    /// A price this pair signed for the block. A pair re-signs whenever its price moves, so
    /// the builder may have included any of the versions quoted during the block, and every
    /// one of them is a correct landing.
    Signed,
    /// A price for the block this pair did not sign, in a shape it signs: the key's nonce
    /// says whose it is ([`attribution`]).
    Unsigned,
    /// A quote for the block in a shape this updater never signs: another writer's, whatever
    /// the key's nonce says.
    Unsignable,
}

fn held_at(
    block: u64,
    header: U256,
    ext: &[U256],
    signed: &HashSet<crate::update::QuoteValues>,
) -> Held {
    if header >> crate::update::BLOCK_SHIFT != U256::from(block) {
        return Held::Missed;
    }
    // A price signed under another table than the one it carries is a shape the pair signs all
    // the same, under its previous settings before a reload or another process's: the key's
    // nonce says whose it is.
    match crate::update::decode_quote(header, ext) {
        Some(q) if signed.contains(&q.values) => Held::Signed,
        Some(_) => Held::Unsigned,
        None => Held::Unsignable,
    }
}

/// The metric label for a landing outcome. A free function with a test for the same reason
/// as `action_label`: a new `Landing` variant must fail to compile, not fall into a bucket.
/// `pub(crate)`, unlike `action_label`, because `drive` — the only caller — lives in
/// `quoting`, not here.
pub(crate) fn landing_label(landing: Landing) -> LandingResult {
    match landing {
        Landing::Landed => LandingResult::Landed,
        Landing::Missed => LandingResult::Missed,
        Landing::Foreign => LandingResult::Foreign,
        Landing::Unknown => LandingResult::Unknown,
        Landing::NotQuoted => LandingResult::NotQuoted,
    }
}

/// Turns a run of block-by-block [`Landing`]s into the few lines worth printing: nothing
/// while the lane can be read back (landed or not), one warning once the read-back has
/// failed for long enough that a blip does not explain it, and one line when it recovers.
#[derive(Default)]
pub(crate) struct LandingTracker {
    /// Consecutive quoted blocks whose read-back failed. A block where the update simply
    /// was not included (no swap) resets nothing and counts nothing: it is the normal case.
    misses: u32,
    /// Whether the current streak has already been reported, so recovery is worth a line.
    warned: bool,
}

impl LandingTracker {
    pub(crate) fn record(&mut self, landing: Landing) -> Option<String> {
        match landing {
            // A block nobody quoted for is not evidence either way, and the reason it was
            // not quoted is already logged where it happened.
            Landing::NotQuoted => None,
            // All three mean the read-back worked: the lane's state was read and had the
            // update, did not, or had someone else's. Not having it is what a block with no
            // swap looks like; someone else's is reported where it is found, every time,
            // not here.
            Landing::Landed | Landing::Missed | Landing::Foreign => {
                let misses = std::mem::take(&mut self.misses);
                std::mem::take(&mut self.warned).then(|| {
                    format!(
                        "lane readable again after {misses} block(s) that could not be verified"
                    )
                })
            }
            Landing::Unknown => {
                self.misses += 1;
                self.misses.is_multiple_of(NOT_LANDING_BLOCKS).then(|| {
                    self.warned = true;
                    format!(
                        "could not read this pair's quote back for {} consecutive blocks; the \
                         RPC is not answering latestQuote, so whether updates land is unknown",
                        self.misses
                    )
                })
            }
        }
    }

    /// The current miss streak, for the caller to record — this stays IO-free, like
    /// `runway_row`, so the recording site (and its test) can live where the metric handle
    /// does instead of threading one in here.
    pub(crate) fn misses(&self) -> u32 {
        self.misses
    }
}

/// One mid-run runway check: what to print, and what the two gauges should read.
///
/// One `runway_row` call, not two. `runway_alert` and `runway_gauges` used to be separate
/// functions that each priced the same key with the same arguments and threw away half of
/// what came back — one keeping the string, the other the number. The duplication was
/// harmless (the call is pure and cheap) but it meant two places could drift on what the
/// same balance means, so the recording site now takes both from one result.
///
/// `NaN` for both gauges when the balance could not be read, rather than leaving the
/// previous reading in place, which is what this used to do. A failed `eth_getBalance` left
/// both gauges holding a number priced off a balance and a base fee from the last successful
/// check — up to `RUNWAY_CHECK_BLOCKS` blocks ago, and unboundedly stale if the read kept
/// failing — so `PusherSignerNearlyDry` went on answering a question nobody had asked since.
/// A frozen gauge and a healthy one are indistinguishable to a threshold rule, which is the
/// same trap `Metrics::for_pair`'s eagerly-registered zeros sit in; `NaN` is the same answer,
/// for the same reason. `PusherSignerNearlyDry` divides `signer_balance_wei` by a burn
/// rebuilt from the lane's update count, and NaN divided by anything is NaN, never below a
/// week, so the page falls silent and `PusherSignerRunwayUnknown` fires instead — see
/// `deploy/alerts/quote-updater.rules.yml`. The silence lasts exactly as long as the reads
/// keep failing: the rule reads the current balance, so the first good one puts it back.
///
/// That trade is deliberate: losing the page while the balance is unreadable is the point.
/// `runway_row`'s own warning for this case says it out loud — "this is not a claim that
/// the key is empty" — and a page whose premise is an hour-old balance is worse than one
/// that admits it cannot see.
///
/// Pure, and separate from the recording site, so the branch that matters here is testable
/// without a chain: the happy path already has coverage through `drive`, the failed read
/// did not.
pub(crate) struct RunwayCheck {
    /// The line to print, if anything about this check is worth saying.
    pub alert: Option<String>,
    pub balance_wei: f64,
    pub runway: f64,
}

pub(crate) fn runway_check(
    address: Address,
    balance: Option<U256>,
    base_fee: Option<U256>,
    gas_limit: u64,
) -> RunwayCheck {
    // Through `runway_row`, not a second derivation, for the reason its own doc gives: one
    // key must not be priced two ways.
    let (runway, warning) = preflight::runway_row(address, balance, base_fee, gas_limit);
    let alert = warning.or_else(|| {
        // `runway_row` leaves an unreadable base fee to the report-level warning, which
        // only startup prints; mid-run there is no such line, so say it here.
        (runway.is_none())
            .then(|| format!("could not read the base fee, so {address:#x}'s runway is unknown"))
    });
    let (balance_wei, runway) = match (balance, runway) {
        (Some(balance), Some(runway)) => (
            crate::feed::scaled_to_f64(balance, 0),
            // Truncated by `runway_updates`, so this is exact for every runway a u64 can
            // hold; f64 loses precision past 2^53 updates, a balance no key has.
            runway as f64,
        ),
        // Either half missing means the round produced no reading at all. Both gauges go
        // NaN together: a balance with no runway beside it invites exactly the arithmetic
        // an operator should not be doing by hand.
        _ => (f64::NAN, f64::NAN),
    };
    RunwayCheck {
        alert,
        balance_wei,
        runway,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RUNWAY_CHECK_BLOCKS,
        pricing::PricerOutput,
        update::{self, BLOCK_TIME_SECS, UPDATE_GAS_LIMIT},
    };

    #[test]
    fn every_landing_maps_to_its_own_label() {
        assert_eq!(landing_label(Landing::Landed), LandingResult::Landed);
        assert_eq!(landing_label(Landing::Missed), LandingResult::Missed);
        assert_eq!(landing_label(Landing::Foreign), LandingResult::Foreign);
        assert_eq!(landing_label(Landing::Unknown), LandingResult::Unknown);
        assert_eq!(landing_label(Landing::NotQuoted), LandingResult::NotQuoted);
    }

    /// The timestamp alone used to decide a landing, and every write to a lane in a block
    /// carries the same one, so a price another key wrote read as this pair's update
    /// landing. The price decides now: any version signed for the block is a landing, and
    /// anything else under the block's stamp is someone else's write.
    #[test]
    fn a_price_this_pair_never_signed_is_a_foreign_write_not_a_landing() {
        const BLOCK: u64 = 1_000;
        let quote = |delta: u64, mid: u64| {
            let quote = PricerOutput::new(U256::from(delta), U256::from(mid));
            (quote, None)
        };
        let stored = |block: u64, delta: u64, mid: u64| {
            crate::update::encode_quote(block, U256::from(delta), U256::from(mid), None, None)
                .unwrap()
        };
        let held = |q: crate::update::EncodedQuote, signed: &HashSet<update::QuoteValues>| {
            held_at(BLOCK, q.header, &q.ext, signed)
        };
        // Two versions signed during the block: the price moved once.
        let signed: HashSet<update::QuoteValues> = [quote(5, 4_000), quote(5, 4_001)].into();

        assert_eq!(held(stored(BLOCK, 5, 4_000), &signed), Held::Signed);
        assert_eq!(held(stored(BLOCK, 5, 4_001), &signed), Held::Signed);
        // A wide mid is read from `ext`.
        let wide = U256::from(u128::MAX) + 1;
        let wide_signed: HashSet<update::QuoteValues> =
            [(PricerOutput::new(U256::from(5), wide), None)].into();
        let q = crate::update::encode_quote(BLOCK, U256::from(5), wide, None, None).unwrap();
        assert_eq!(held(q, &wide_signed), Held::Signed);
        // So is a retail delta, and it is part of the price: the same `delta` and `mid` with
        // another retail delta, or none, is not what this pair signed.
        let retail = |r: u64| {
            crate::update::encode_quote(
                BLOCK,
                U256::from(5),
                U256::from(4_000),
                None,
                Some(U256::from(r)),
            )
            .unwrap()
        };
        let retail_signed: HashSet<update::QuoteValues> =
            [(quote(5, 4_000).0, Some(U256::from(2)))].into();
        assert_eq!(held(retail(2), &retail_signed), Held::Signed);
        assert_eq!(held(retail(3), &retail_signed), Held::Unsigned);
        assert_eq!(
            held(stored(BLOCK, 5, 4_000), &retail_signed),
            Held::Unsigned
        );
        assert_eq!(held(retail(2), &signed), Held::Unsigned);

        // Another price for this block: the mid, the spread, or both.
        assert_eq!(held(stored(BLOCK, 5, 400_000), &signed), Held::Unsigned);
        assert_eq!(held(stored(BLOCK, 0, 4_000), &signed), Held::Unsigned);
        // A quote for the block in a shape this pair never signs: a stray `ext` word.
        let q = stored(BLOCK, 5, 4_000);
        assert_eq!(
            held_at(BLOCK, q.header, &[U256::one()], &signed),
            Held::Unsignable
        );

        // A quote for another block is the ordinary block with no swap, whatever it holds,
        // and so is a pair never quoted at all.
        assert_eq!(held(stored(BLOCK - 1, 5, 400_000), &signed), Held::Missed);
        assert_eq!(held(stored(BLOCK - 1, 5, 4_000), &signed), Held::Missed);
        assert_eq!(held_at(BLOCK, U256::zero(), &[], &signed), Held::Missed);
    }

    /// A pair with size charges signs every price with its table, so a stored quote is one
    /// it signed only with that table. Without the table, or with another, it is still a
    /// shape this updater signs (the pair's own before a reload changed its table, or the
    /// same key in another process), so the key's nonce says whose it is; a table this
    /// updater never publishes is another writer's.
    #[test]
    fn a_pair_with_size_charges_lands_only_its_own_table() {
        const BLOCK: u64 = 1_000;
        let parse = |text: &str| crate::size_table::SizeCharges::parse(text).unwrap();
        let (own, other) = (parse("10:0, rest:5"), parse("10:0, rest:6"));
        let (delta, mid) = (U256::from(5), U256::from(4_000));
        let signed_with = |table: crate::size_table::SizeCharges| -> HashSet<update::QuoteValues> {
            let quote = PricerOutput::new(delta, mid).with_size_charges(table);
            [(quote, None)].into()
        };
        let signed = signed_with(own);
        let stored = |table: Option<&crate::size_table::SizeCharges>| {
            crate::update::encode_quote(BLOCK, delta, mid, table, None).unwrap()
        };
        let held = |q: crate::update::EncodedQuote| held_at(BLOCK, q.header, &q.ext, &signed);

        assert_eq!(held(stored(Some(&own))), Held::Signed);
        assert_eq!(held(stored(None)), Held::Unsigned);
        assert_eq!(held(stored(Some(&other))), Held::Unsigned);
        let moved = crate::update::encode_quote(BLOCK, delta, mid + 1, Some(&own), None).unwrap();
        assert_eq!(held(moved), Held::Unsigned);
        // The top row charging the whole fill: PropAMM refuses it, so no updater signed it.
        let mut whole = stored(Some(&own));
        whole.ext[0] ^= (U256::from(500u64) ^ U256::from(1_000_000u64)) << 40;
        assert_eq!(held(whole), Held::Unsignable);

        // A table per side reads as this pair's own only as both, in order: the first alone,
        // or the two the other way round, is a shape it signs under other settings, which the
        // nonce then attributes as it does any other.
        let table = |text: &str| crate::size_table::SizeTable::parse(text).unwrap();
        let sides = |side0: &str, side1: &str| {
            crate::size_table::SizeCharges::by_side(&table(side0), &table(side1)).unwrap()
        };
        let own = sides("10:0, rest:5", "rest:3");
        let signed = signed_with(own);
        let held = |q: crate::update::EncodedQuote| held_at(BLOCK, q.header, &q.ext, &signed);
        assert_eq!(held(stored(Some(&own))), Held::Signed);
        assert_eq!(held(stored(Some(&parse("10:0, rest:5")))), Held::Unsigned);
        assert_eq!(
            held(stored(Some(&sides("rest:3", "10:0, rest:5")))),
            Held::Unsigned
        );
    }

    /// The read-back end to end, against an RPC that answers `latestQuote`: the pair's own
    /// quote for the block is a landing, an unwritten one a miss, another price for the
    /// block with the key's nonce unmoved a foreign write, and no answer an unknown.
    #[tokio::test]
    async fn the_target_s_latest_quote_settles_the_block() {
        let rpc = crate::rpc_mock::MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let metrics = crate::metrics::Metrics::new().unwrap().for_pair("TEST");
        let opts = SendOpts {
            target: Address::from_slice(&[0x77; 20]),
            chain_id: 1,
            no_pin: false,
            mine: false,
            once: true,
            requote_ms: 50,
            disable_cross_region: false,
            price_decimals: 18,
            recorder: None,
            quote_id: false,
        };
        let (delta, mid) = (U256::from(5), U256::exp10(18));
        let signed: HashSet<update::QuoteValues> = [(PricerOutput::new(delta, mid), None)].into();
        // The mock's nonce is zero: this key landed nothing, so another price is not its own.
        let signer = (Address::from_slice(&[0x55; 20]), 0);
        let params = update::UpdateParams {
            target: opts.target,
            lane: U256::from(7),
            chain_id: opts.chain_id,
            retail_delta: None,
        };
        let read = || verify_landed(&client, &metrics, &opts, &params, 101, &signed, signer);

        let own = update::encode_quote(101, delta, mid, None, None).unwrap();
        rpc.set_latest_quote(own.header, own.ext);
        assert_eq!(read().await, Landing::Landed);

        rpc.set_latest_quote(U256::zero(), Vec::new());
        assert_eq!(read().await, Landing::Missed);

        let older = update::encode_quote(100, delta, mid, None, None).unwrap();
        rpc.set_latest_quote(older.header, older.ext);
        assert_eq!(read().await, Landing::Missed);

        let other = update::encode_quote(101, delta, U256::exp10(19), None, None).unwrap();
        rpc.set_latest_quote(other.header, other.ext.clone());
        assert_eq!(read().await, Landing::Foreign);

        // Read at the block itself, never at `latest`, where a later block's update answers.
        assert!(
            rpc.latest_quote_blocks()
                .iter()
                .all(|block| *block == serde_json::json!("0x65")),
            "{:?}",
            rpc.latest_quote_blocks()
        );

        // The key landed a transaction by the block: a price in a shape it signs is credited
        // to it, but one in a shape this updater never signs is another writer's whatever
        // the nonce says.
        rpc.set_nonce(1);
        assert_eq!(read().await, Landing::Landed);
        let unsignable = U256::from(3) << 200 ^ other.header;
        assert_eq!(update::decode_quote(unsignable, &other.ext), None);
        rpc.set_latest_quote(unsignable, other.ext.clone());
        assert_eq!(read().await, Landing::Foreign);
        // The same for the one such shape PropAMM stores: the wide flag on a mid that fits
        // inline.
        let narrow_wide = (U256::from(101) << 208)
            | (U256::from(1) << 200)
            | (U256::from(1) << 192)
            | (delta << 128);
        rpc.set_latest_quote(narrow_wide, vec![U256::exp10(19)]);
        assert_eq!(read().await, Landing::Foreign);
        rpc.set_nonce(0);
        // The key's nonce is read at the block too, never at `latest` or `pending`.
        assert!(!rpc.nonce_blocks().is_empty());
        assert!(
            rpc.nonce_blocks()
                .iter()
                .all(|block| *block == serde_json::json!("0x65")),
            "{:?}",
            rpc.nonce_blocks()
        );

        rpc.set_failing("eth_call", true);
        assert_eq!(read().await, Landing::Unknown);
    }

    /// `latestQuote(uint256)`'s selector, as `cast sig 'latestQuote(uint256)'` prints it, and
    /// the lane as its one argument.
    #[test]
    fn the_read_back_calls_latest_quote_with_the_lane() {
        let calldata = latest_quote_calldata(U256::from(7)).unwrap();
        assert_eq!(hex::encode(&calldata[..4]), "0b7e0b05");
        assert_eq!(calldata[4..], U256::from(7).to_big_endian());
    }

    /// `latestQuote`'s return decodes to its header and `ext`, and anything else is no answer.
    #[test]
    fn a_latest_quote_return_decodes_to_its_header_and_ext() {
        let word = |v: u64| {
            let mut w = [0u8; 32];
            w[24..].copy_from_slice(&v.to_be_bytes());
            w
        };
        let ret: Vec<u8> = [word(7), word(0x40), word(1), word(9)].concat();
        assert_eq!(
            decode_latest_quote(&ret),
            Some((U256::from(7), vec![U256::from(9)]))
        );
        let empty: Vec<u8> = [word(7), word(0x40), word(0)].concat();
        assert_eq!(decode_latest_quote(&empty), Some((U256::from(7), vec![])));
        assert_eq!(decode_latest_quote(&[]), None);
        assert_eq!(decode_latest_quote(&word(7)), None);
    }

    /// What the send path signs for a pair with a retail delta is what `signed` keeps, so its
    /// quote reads back as this pair's own, retail delta included.
    #[test]
    fn an_update_with_a_retail_delta_reads_as_landed() {
        const BLOCK: u64 = 1_000;
        let retail = Some(crate::retail::RetailDelta::parse("0.0002").unwrap());
        let mid = U256::from(4_000u64) * U256::exp10(18);
        let delta = U256::from(500_000_000_000_000u64);
        let table = |text: &str| crate::size_table::SizeTable::parse(text).unwrap();
        let one = crate::size_table::SizeCharges::both(&table("10:0, rest:5"));
        let two = crate::size_table::SizeCharges::by_side(&table("10:0, rest:5"), &table("rest:3"))
            .unwrap();
        for size_charges in [None, Some(one), Some(two)] {
            let quote = PricerOutput {
                size_charges,
                ..PricerOutput::new(delta, mid)
            };
            let priced = update::Priced {
                quote,
                feed_mid: mid,
            };
            let values = update::quote_values(retail, priced).unwrap();
            let (_, retail_delta) = values;
            assert!(retail_delta.is_some());
            let q = update::encode_quote(BLOCK, delta, mid, size_charges.as_ref(), retail_delta)
                .unwrap();
            let held = |signed: update::QuoteValues| {
                held_at(BLOCK, q.header, &q.ext, &HashSet::from([signed]))
            };
            assert_eq!(held(values), Held::Signed);
            assert_eq!(held((quote, None)), Held::Unsigned);
        }
    }

    /// A price this process did not sign is another key's only if this pair's key landed
    /// nothing in the block. The loop that ran before a restart signs with the same key
    /// for the same block, and its update landing used to read as a foreign write: a page
    /// telling the operator to revoke a key, for a reload late in a slot.
    #[test]
    fn a_price_another_generation_of_this_pair_signed_is_a_landing_not_a_foreign_write() {
        // Every update this loop signed for the block carried nonce 7.
        assert_eq!(
            attribution(Some(8), 7),
            Landing::Landed,
            "the key landed one"
        );
        assert_eq!(
            attribution(Some(7), 7),
            Landing::Foreign,
            "the key landed nothing"
        );
        assert_eq!(attribution(Some(3), 7), Landing::Foreign);
        assert_eq!(
            attribution(None, 7),
            Landing::Unknown,
            "an unreadable nonce is not grounds to page for a foreign write"
        );
    }

    /// A block this pair was not quoting for is still read back: a price under its stamp
    /// is there whoever wrote it. What it cannot be is a miss or an unverified landing,
    /// since nothing was expected to land.
    #[test]
    fn an_unquoted_block_reports_what_is_in_the_lane_and_nothing_that_is_not() {
        assert_eq!(unquoted(Landing::Foreign), Landing::Foreign);
        assert_eq!(unquoted(Landing::Landed), Landing::Landed);
        assert_eq!(unquoted(Landing::Missed), Landing::NotQuoted);
        assert_eq!(unquoted(Landing::Unknown), Landing::NotQuoted);
        assert_eq!(unquoted(Landing::NotQuoted), Landing::NotQuoted);
    }

    /// The steady state of a lane nobody is swapping against: block after block with the
    /// update not included. That is how the mechanism works (a builder includes the update
    /// only when a swap hits the lane), so no amount of it may produce a line.
    #[test]
    fn blocks_without_a_swap_are_never_worth_a_warning() {
        let mut tracker = LandingTracker::default();
        for _ in 0..(NOT_LANDING_BLOCKS * 3) {
            assert_eq!(tracker.record(Landing::Missed), None);
        }
        assert_eq!(tracker.misses(), 0);
        assert_eq!(tracker.record(Landing::Landed), None);
    }

    /// The failure this exists for: the read-back itself failing, block after block. Every
    /// other input is the same as the quiet case above, so only the streak of unverifiable
    /// blocks can produce the warning.
    #[test]
    fn a_lane_that_cannot_be_read_back_says_so_and_says_when_it_recovers() {
        let mut tracker = LandingTracker::default();
        for _ in 0..(NOT_LANDING_BLOCKS - 1) {
            assert_eq!(tracker.record(Landing::Unknown), None);
        }
        let warning = tracker
            .record(Landing::Unknown)
            .expect("a lane unreadable for a whole streak must be reported");
        assert!(
            warning.contains(&NOT_LANDING_BLOCKS.to_string()),
            "the warning must say how long: {warning}"
        );

        // Still broken, and still saying so, once per further streak rather than per block.
        for _ in 0..(NOT_LANDING_BLOCKS - 1) {
            assert_eq!(tracker.record(Landing::Unknown), None);
        }
        assert!(tracker.record(Landing::Unknown).is_some());

        // Recovery is a line of its own: without it, a lane that flaps leaves the operator
        // reading a warning that is no longer true. A block read back without the update in
        // it is a recovery too: the RPC answered.
        let recovery = tracker
            .record(Landing::Missed)
            .expect("recovery after a reported outage must be reported too");
        assert!(recovery.contains(&format!("{}", NOT_LANDING_BLOCKS * 2)));
        // And the counter really reset: the next outage has to earn its own warning.
        assert_eq!(tracker.record(Landing::Unknown), None);
        assert_eq!(tracker.misses(), 1);
    }

    /// A block nobody quoted for says nothing about the pair: the feed being stale is
    /// already logged where it happens, and it must not accumulate into this warning, nor
    /// hide a real outage that follows.
    #[test]
    fn a_quiet_block_neither_counts_nor_resets() {
        let mut quiet = LandingTracker::default();
        for _ in 0..(NOT_LANDING_BLOCKS * 3) {
            assert_eq!(quiet.record(Landing::NotQuoted), None);
        }
        for _ in 0..(NOT_LANDING_BLOCKS - 1) {
            assert_eq!(quiet.record(Landing::Unknown), None);
        }
        assert_eq!(quiet.record(Landing::NotQuoted), None);
        assert!(quiet.record(Landing::Unknown).is_some());
    }

    #[test]
    fn a_shortening_runway_is_reported_and_a_healthy_one_is_not() {
        let address = Address::from_low_u64_be(0xaaa1);
        let base_fee = U256::from(1_000_000_000u64); // 1 gwei
        let per_update = U256::from(UPDATE_GAS_LIMIT) * base_fee;
        // Comfortably above LOW_RUNWAY: silence is correct.
        assert_eq!(
            runway_check(
                address,
                Some(per_update * (preflight::LOW_RUNWAY + 1)),
                Some(base_fee),
                UPDATE_GAS_LIMIT,
            )
            .alert,
            None
        );
        // One update short of the threshold: the same key, the same fee, one wei less.
        let low = runway_check(
            address,
            Some(per_update * (preflight::LOW_RUNWAY - 1)),
            Some(base_fee),
            UPDATE_GAS_LIMIT,
        )
        .alert
        .expect("a key below LOW_RUNWAY must be reported");
        assert!(low.contains(&format!("{address:#x}")), "which key: {low}");

        // A balance that could not be read must not pass as a comfortable one — the
        // failure mode this whole check exists for is a key going quiet.
        let unread = runway_check(address, None, Some(base_fee), UPDATE_GAS_LIMIT)
            .alert
            .expect("an unreadable balance is not a healthy balance");
        assert!(unread.contains("unknown"), "unexpected wording: {unread}");
        assert!(
            runway_check(address, Some(per_update * 5_000u64), None, UPDATE_GAS_LIMIT)
                .alert
                .is_some()
        );
    }

    #[test]
    fn an_unreadable_balance_makes_both_runway_gauges_nan() {
        let address = Address::from_low_u64_be(0xaaa2);
        let base_fee = U256::from(1_000_000_000u64); // 1 gwei
        let per_update = U256::from(UPDATE_GAS_LIMIT) * base_fee;

        let priced = runway_check(
            address,
            Some(per_update * 8_333u64),
            Some(base_fee),
            UPDATE_GAS_LIMIT,
        );
        assert_eq!(priced.runway, 8_333.0, "a readable balance prices exactly");
        assert_eq!(priced.balance_wei, (per_update * 8_333u64).as_u128() as f64);
        assert_eq!(priced.alert, None, "8333 updates is not worth a line");

        // The branch that had no coverage, and the whole point of the function: a failed
        // eth_getBalance must overwrite the last check's numbers, not leave them standing.
        // NaN because every comparison PusherSignerNearlyDry makes against it is false —
        // the same device `Metrics::for_pair`'s doc comment describes for a gauge that has
        // never been recorded, applied to one that has stopped being.
        let unread = runway_check(address, None, Some(base_fee), UPDATE_GAS_LIMIT);
        assert!(
            unread.runway.is_nan(),
            "an unreadable balance is not a runway"
        );
        assert!(
            unread.balance_wei.is_nan(),
            "a runway with no balance beside it invites hand arithmetic"
        );
        // The same call carries the line, so the recording site prices the key once. A
        // second `runway_row` call for the string is what this replaced.
        assert!(
            unread.alert.is_some_and(|line| line.contains("unknown")),
            "the unreadable-balance line must come from the same call as the gauges"
        );
        // Stated as the rule sees it, not just as IEEE — though what the rule does changed,
        // so this is no longer a comparison against `preflight::LOW_RUNWAY` and should not be
        // put back as one. PusherSignerNearlyDry divides `signer_balance_wei` by the lane's
        // burn and asks whether that is under a week. The property it depends on is that an
        // unread balance is not a number at all: NaN over any burn is NaN and never pages,
        // where a future `0.0` here would read as a key with no time left at all — paging,
        // twice over with PusherSignerDry, at the exact moment nothing has managed to look at
        // it.
        assert!(
            !unread.balance_wei.is_finite(),
            "a balance nothing could read must not be fittable as a real reading"
        );
    }

    /// The alert rules hard-code the thresholds these constants define. A rule that silently
    /// stops matching the behaviour it was written for is the failure mode this whole change
    /// exists to prevent, so the two are pinned together here.
    #[test]
    fn alert_rule_thresholds_still_match_the_constants() {
        assert_eq!(NOT_LANDING_BLOCKS, 50);
        assert_eq!(update::MAX_PRICE_AGE, std::time::Duration::from_secs(30));
        // `preflight::LOW_RUNWAY` is deliberately NOT asserted here any more, and should not
        // be put back: PusherSignerNearlyDry stopped comparing a count of updates when it
        // became a question about time, so the constant no longer mirrors anything in the
        // rules file. It still governs the startup report, which has one balance and one base
        // fee and no rate to extrapolate from. Pinning it in a test named for the alert rules
        // would assert a correspondence that does not exist — the exact confusion this test
        // was written to prevent, pointed the wrong way.

        let rules = include_str!("../../deploy/alerts/quote-updater.rules.yml");
        assert!(
            rules.contains("quote_updater_consecutive_landing_misses >= 50"),
            "landing threshold drifted"
        );
        assert!(
            rules.contains("quote_updater_feed_last_tick_timestamp_seconds > 30"),
            "feed age threshold drifted"
        );

        // PusherSignerRunwayUnknown's window is not a threshold but a cadence: the runway
        // is repriced every RUNWAY_CHECK_BLOCKS blocks, so three failed reads is
        // 3 * 50 * 12s = 30 minutes of not knowing, and the 45m window leaves room for the
        // third failure to be scraped before the first leaves it. Raise
        // RUNWAY_CHECK_BLOCKS to 500 and the rule needs three failures inside a window
        // barely wider than one check — unsatisfiable, and silently so, which is the whole
        // reason this test exists.
        assert_eq!(RUNWAY_CHECK_BLOCKS, 50);
        assert_eq!(BLOCK_TIME_SECS, 12);

        // PusherSignerNearlyDry prices the lane's updates rather than its wei drain, so a
        // base-fee spike cannot page it: updates/s × a normal update's gas × a normal day's
        // base fee, against the balance. Both factors are literals in the rule, so both are
        // pinned, and they live here, beside the rule they mirror, because nothing else reads
        // them. The gas is also PropAMMGas.t.sol's budget for a whole update transaction,
        // which that test holds the measured update under: an update that outgrows it is
        // spending more than the page counts. The fee is the number an operator may want to
        // move, if normal mainnet days settle elsewhere; written as one significant digit so
        // the rule can say it as `Ne8`.
        assert_eq!(ALERT_UPDATE_GAS, 45_000);
        assert_eq!(ALERT_BASE_FEE_WEI, 200_000_000);
        const {
            assert!(
                ALERT_UPDATE_GAS < UPDATE_GAS_LIMIT,
                "an update priced above the gas it is sent with"
            )
        };
        let gas_test = include_str!("../../contracts/test/PropAMMGas.t.sol");
        let budget = format!(
            "uint256 constant UPDATE_TX_GAS_BUDGET = {}_{:03};",
            ALERT_UPDATE_GAS / 1000,
            ALERT_UPDATE_GAS % 1000
        );
        assert!(
            gas_test.contains(&budget),
            "the gas test's update budget drifted from the alert's; expected `{budget}`"
        );
        assert_eq!(
            gas_test
                .matches("assertLt(txGas, UPDATE_TX_GAS_BUDGET,")
                .count(),
            3,
            "the gas test no longer holds all three update shapes to the budget"
        );
        let exp = ALERT_BASE_FEE_WEI.ilog10();
        let fee_digit = ALERT_BASE_FEE_WEI / 10u64.pow(exp);
        assert_eq!(
            fee_digit * 10u64.pow(exp),
            ALERT_BASE_FEE_WEI,
            "the reference fee must be one significant digit"
        );
        // The label values are built from the enums that write them, not typed: a fixture
        // in the promtool tests invents its own labels, so a renamed `result` would pass
        // every one of those and leave the page dead in production. Through `for:` so the
        // window, the horizon and the `for` are all in the one match.
        use crate::metrics::NodePush;
        let landed = LandingResult::Landed.as_str();
        let spent = [NodePush::Landed, NodePush::Reverted, NodePush::Mismatch]
            .map(NodePush::as_str)
            .join("|");
        let expr = format!(
            "        expr: >-
          quote_updater_signer_balance_wei
            / (
                (
                    sum without (result) (rate(quote_updater_landings_total{{result=\"{landed}\"}}[24h]))
                  + sum without (result) (rate(quote_updater_node_pushes_total{{result=~\"{spent}\"}}[24h]))
                )
                * {ALERT_UPDATE_GAS} * {fee_digit}e{exp}
              )
            < 7 * 24 * 3600
        for: 30m
"
        );
        assert!(
            rules.contains(&expr),
            "PusherSignerNearlyDry's counters, gas, reference fee, window, horizon or `for` \
             drifted; expected:\n{expr}"
        );
        // `failed` is the one push outcome left out: mostly a push that never got a receipt,
        // though it also takes a mined push whose read-back failed. If a variant is added,
        // decide which side it is on here.
        assert_eq!(
            NodePush::ALL.len(),
            4,
            "a new push outcome: does it spend gas?"
        );
        // PusherSignerDry pages below one bid at ALERT_DRY_BASE_FEE_WEI: UPDATE_GAS_LIMIT gas
        // at next_block_max_fee's multiple of the base fee, so either changing moves the level
        // a key stops landing at.
        let bid = crate::update::next_block_max_fee(1, 0);
        assert_eq!(
            crate::update::next_block_max_fee(ALERT_DRY_BASE_FEE_WEI, 0),
            bid * ALERT_DRY_BASE_FEE_WEI,
            "the bid is no longer a multiple of the base fee"
        );
        let dry_exp = ALERT_DRY_BASE_FEE_WEI.ilog10();
        let dry_digit = ALERT_DRY_BASE_FEE_WEI / 10u64.pow(dry_exp);
        assert_eq!(
            dry_digit * 10u64.pow(dry_exp),
            ALERT_DRY_BASE_FEE_WEI,
            "the level check's fee must be one significant digit"
        );
        let dry = format!(
            "expr: quote_updater_signer_balance_wei < {UPDATE_GAS_LIMIT} * {bid} * {dry_digit}e{dry_exp}\n        for: 5m\n"
        );
        assert!(
            rules.contains(&dry),
            "PusherSignerDry drifted from the bid; expected:\n{dry}"
        );
        // Only `landed` is counted; the rule's comment says why each other outcome is not,
        // and a new one needs a line there.
        assert_eq!(
            LandingResult::ALL.len(),
            5,
            "a new landing outcome: does it spend gas?"
        );
        // Matched through the end of the line, so `>= 30` cannot satisfy a check for
        // `>= 3` the way the three prefix matches above would.
        assert!(
            rules.contains(
                "expr: increase(quote_updater_rpc_errors_total{call=\"get_balance\"}[45m]) >= 3\n"
            ),
            "runway-unknown window drifted from RUNWAY_CHECK_BLOCKS"
        );

        // PusherHeadStalled's window is a cadence too, against the only constant that
        // matters to it: a block time. Five minutes with the head unchanged is ~25 missed
        // slots at BLOCK_TIME_SECS, which no ordinary chain produces — but the same window
        // on a chain with a 60s block time would be five slots, tight enough to page on an
        // unlucky quiet stretch. If BLOCK_TIME_SECS ever moves, this window has to be
        // reconsidered rather than silently inherited, which is what pinning it here forces.
        assert!(
            rules.contains("expr: changes(quote_updater_head_number[5m]) == 0\n"),
            "head-stall window drifted from BLOCK_TIME_SECS"
        );
        // The `for` is load-bearing rather than a debounce: `changes` over a window holding
        // one sample is also 0, so without it the rule pages at every process start. The
        // behaviour itself is no longer pinned by a fixture; this pins the line that
        // produces it, since deleting the `for` looks like a simplification.
        assert!(
            rules.contains("expr: changes(quote_updater_head_number[5m]) == 0\n        for: 2m\n"),
            "PusherHeadStalled lost its `for`, which is what stops it paging on startup"
        );
    }
}
