//! A pair's size charges: the steps where its price curve changes, as the pair's
//! `size_charges` states them, and the words they ride in on every update.
//!
//! Each row says "up to this share of the vault, charge this much more": the part of a fill
//! inside a row pays that row's charge on top of `delta`, and a block's fills paying out one
//! token from the vault, on any of its pairs, continue the table from where the last one stopped
//! (`contracts/src/SizeTable.sol`). A share is what the fills are worth at mid over the
//! vault's balance of the token it pays out, so one table means the same on every pair.
//!
//! ```toml
//! # First 10% of the vault at no charge, 10% to 30% at 2 bp, everything past that at 5 bp.
//! size_charges = "10:0, 30:2, rest:5"
//! ```
//!
//! The table goes in the update's `ext` under `FLAG_SIZE_TABLE`, after the wide `mid` when
//! there is one: the row count in bits 240..247 of the first word, then six 40-bit rows to a
//! word, `end (20) | charge (20)`, both in millionths. The last row's end is zero.
//!
//! A pair may charge each side its own table (`size_charges_selling_base`,
//! `size_charges_buying_base`): the update then also sets `FLAG_ASYM_TABLE`, and the second
//! side's table follows the first's. One table covers takers selling token0, the other takers
//! selling token1 ([`SizeCharges`]).
//!
//! A pricer may put a table of its own in place of the pair's on any tick
//! ([`crate::pricing::PricerOutput::with_size_charges`]), built from numbers with
//! [`SizeTable::from_rows`].

use ethrex_common::U256;
use eyre::{Result, WrapErr, ensure};

use crate::{
    feed::parse_decimal_scaled,
    pricing::Refusal,
    update::UnusableKind,
    volatile::{F64_DIGITS, fraction_scaled},
};

/// A row's end is published in millionths of the vault, so a percentage has four decimals.
const PERCENT_DECIMALS: u32 = 4;
/// A row's charge is published in millionths of the fill, hundredths of a basis point.
const BPS_DECIMALS: u32 = 2;
/// A row's end takes 20 bits: just under 104.86%.
const MAX_END: u64 = (1 << 20) - 1;
/// A charge of the whole fill, which no row may reach: a fill inside that row would pay out
/// nothing, and `PropAMM` refuses a table whose top charge, on top of `delta`, comes to it.
const WHOLE: u64 = 1_000_000;
const FIELD_MASK: u64 = (1 << 20) - 1;
const ROW_BITS: usize = 40;
const ROWS_PER_WORD: usize = 6;
const COUNT_SHIFT: usize = 240;
/// The most rows a pair may state: three words, which fit the quote's storage beside a wide
/// `mid` without spilling. The contract takes up to 255; this is the updater's cap, and
/// raising it needs no contract change.
pub(crate) const MAX_ROWS: usize = 18;
/// The most words a pair's tables may take together, for the same reason: a table per side
/// is up to six rows a word each, and both fit in these three.
pub(crate) const MAX_WORDS: usize = MAX_ROWS / ROWS_PER_WORD;
/// The bits `PropAMM` counts a block's fills in, and the most a vault it prices a size table
/// against may hold of the token it pays out: `FILL_MASK`.
pub(crate) const FILL_BITS: usize = 104;

/// One row: where it ends, in millionths of the vault (zero for the last row, which runs on
/// without end), and what it charges, in millionths of the fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    end: u32,
    charge: u32,
}

/// One side's size table: rows of "up to this share of the vault, charge this much more",
/// in order, the last running on without end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeTable {
    rows: Vec<Row>,
}

/// A pair's size charges as its updates carry them: one table both sides pay, or a table per
/// side, which the update carries under `FLAG_ASYM_TABLE`.
///
/// A pricer builds one with [`crate::pricing::TickCtx::size_charges`], which knows which side
/// sells the base.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SizeCharges {
    /// The words an update's `ext` carries: the table takers selling token0 pay, then, when
    /// the sides differ, the one takers selling token1 pay. Zero past `len`.
    words: [U256; MAX_WORDS],
    /// How many of `words` are the first table's; all of them when both sides pay one table.
    first: u8,
    len: u8,
}

impl std::fmt::Debug for SizeCharges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SizeCharges({})", self.describe())
    }
}

impl SizeCharges {
    /// One table for both sides, as `size_charges` writes it: `10:0, 30:2, rest:5`.
    pub fn parse(text: &str) -> Result<SizeCharges> {
        SizeTable::parse(text).map(|table| SizeCharges::both(&table))
    }

    pub(crate) fn both(table: &SizeTable) -> SizeCharges {
        let words = table.words();
        SizeCharges::pack(&words, words.len())
    }

    /// `words`, at most [`MAX_WORDS`] of them, the first `first` the first table's.
    fn pack(words: &[U256], first: usize) -> SizeCharges {
        let mut packed = [U256::zero(); MAX_WORDS];
        packed[..words.len()].copy_from_slice(words);
        SizeCharges {
            words: packed,
            first: first as u8,
            len: words.len() as u8,
        }
    }

    /// A table for takers selling token0 and one for takers selling token1; two equal tables
    /// are one table both sides pay. Refuses two that take more than [`MAX_WORDS`] together.
    pub(crate) fn by_side(side0: &SizeTable, side1: &SizeTable) -> Result<SizeCharges> {
        if side0 == side1 {
            return Ok(SizeCharges::both(side0));
        }
        let first = side0.words();
        let words = [first.as_slice(), &side1.words()].concat();
        ensure!(
            words.len() <= MAX_WORDS,
            "the two sides' tables take {} words together, more than the {MAX_WORDS} a \
             pair may publish: {} rows over both sides, six to a word for each side",
            words.len(),
            side0.rows.len() + side1.rows.len()
        );
        Ok(SizeCharges::pack(&words, first.len()))
    }

    /// [`Self::by_side`] for the sides as a person names them: the table takers selling the
    /// base pay and the one takers buying it pay, on a pair whose base is token1 when
    /// `base_is_token1`.
    pub(crate) fn by_base(
        selling_base: &SizeTable,
        buying_base: &SizeTable,
        base_is_token1: bool,
    ) -> Result<SizeCharges> {
        if base_is_token1 {
            SizeCharges::by_side(buying_base, selling_base)
        } else {
            SizeCharges::by_side(selling_base, buying_base)
        }
    }

    /// The table takers selling token0 pay and the one takers selling token1 pay.
    pub(crate) fn sides(&self) -> [SizeTable; 2] {
        let words = self.words();
        let table = |words: &[U256]| {
            SizeTable::from_words(words)
                .expect("the words are a table's own")
                .0
        };
        let first = table(words);
        let second = if self.asymmetric() {
            table(&words[usize::from(self.first)..])
        } else {
            first.clone()
        };
        [first, second]
    }

    /// Whether the sides pay different tables, so the update carries both under
    /// `FLAG_ASYM_TABLE`.
    pub(crate) fn asymmetric(&self) -> bool {
        self.first < self.len
    }

    /// The words the update's `ext` carries: the first table's, then, when the sides differ,
    /// the second's.
    pub(crate) fn words(&self) -> &[U256] {
        &self.words[..usize::from(self.len)]
    }

    /// The charges at the start of `words` as `PropAMM` reads them, two tables under
    /// `asymmetric`, and the words they take; `None` for any this updater never publishes: a
    /// table [`SizeTable::from_words`] refuses, two equal tables under `FLAG_ASYM_TABLE`, which
    /// it publishes as one, or two past [`MAX_WORDS`].
    pub(crate) fn from_words(words: &[U256], asymmetric: bool) -> Option<(SizeCharges, usize)> {
        let (first, len) = SizeTable::from_words(words)?;
        if !asymmetric {
            return Some((SizeCharges::both(&first), len));
        }
        let (second, more) = SizeTable::from_words(&words[len..])?;
        if first == second {
            return None;
        }
        Some((SizeCharges::by_side(&first, &second).ok()?, len + more))
    }

    /// The most any part of a fill pays on top of `delta`, on either side.
    fn top_charge(&self, price_decimals: u32) -> U256 {
        let [side0, side1] = self.sides();
        side0
            .top_charge(price_decimals)
            .max(side1.top_charge(price_decimals))
    }

    /// The charges as they are published: `10:0, 30:2, rest:5`, or each side's.
    pub(crate) fn describe(&self) -> String {
        let [side0, side1] = self.sides();
        if self.asymmetric() {
            format!(
                "takers selling token0 {}; selling token1 {}",
                side0.describe(),
                side1.describe()
            )
        } else {
            side0.describe()
        }
    }
}

impl SizeTable {
    /// Parses `size_charges`: rows `percent:bps` separated by commas, each ending further
    /// into the vault than the last and charging no less, the last optionally `rest:bps` for
    /// everything past the row before it. Without a `rest` row the last row's charge carries
    /// on past its end, so `10:0, 30:2` is `10:0, rest:2`.
    pub fn parse(text: &str) -> Result<SizeTable> {
        let mut rows: Vec<Row> = Vec::new();
        let entries: Vec<&str> = text.split(',').map(str::trim).collect();
        ensure!(
            entries.len() <= MAX_ROWS,
            "{} rows is more than the {MAX_ROWS} a pair may state",
            entries.len()
        );
        for (i, entry) in entries.iter().enumerate() {
            let at = format!("row {} ({entry:?})", i + 1);
            let (end, charge) = entry.split_once(':').ok_or_else(|| {
                eyre::eyre!(
                    "{at} is not `percent:bps`; write rows like `10:0, 30:2, rest:5`: up to \
                     10% of the vault at no charge, up to 30% at 2 bp, the rest at 5 bp"
                )
            })?;
            let (end, charge) = (end.trim(), charge.trim());
            let end = if end.eq_ignore_ascii_case("rest") {
                ensure!(
                    i + 1 == entries.len(),
                    "{at}: `rest` is everything past the row before it, so it can only be the \
                     last row"
                );
                0
            } else {
                let end = scaled(end, PERCENT_DECIMALS)
                    .wrap_err_with(|| format!("{at}: invalid percentage {end:?}"))?;
                ensure!(end > 0, "{at}: a row that ends at 0% covers nothing");
                ensure!(
                    end <= MAX_END,
                    "{at}: {}% is past the {}% a row can end at",
                    end as f64 / 1e4,
                    MAX_END as f64 / 1e4
                );
                end
            };
            let charge = scaled(charge, BPS_DECIMALS)
                .wrap_err_with(|| format!("{at}: invalid charge {charge:?}"))?;
            ensure!(
                charge < WHOLE,
                "{at}: {} bp is not below the 10000 bp (the whole fill) a row can charge, \
                 which would leave a fill in the row nothing; the charge is in basis points, \
                 so write 5 for 0.05%",
                charge as f64 / 1e2,
            );
            if let Some(last) = rows.last() {
                ensure!(
                    end == 0 || u64::from(last.end) < end,
                    "{at} ends at or before the row before it; each row ends further into the \
                     vault than the last"
                );
                ensure!(
                    u64::from(last.charge) <= charge,
                    "{at} charges less than the row before it; a charge may only rise with \
                     size, or a larger fill would get a better price than a smaller one"
                );
            }
            rows.push(Row {
                end: end as u32,
                charge: charge as u32,
            });
        }
        if let Some(last) = rows.last_mut() {
            last.end = 0;
        }
        let table = SizeTable { rows };
        ensure!(table.well_formed(), "{text:?} is not a table PropAMM takes");
        Ok(table)
    }

    /// A table from numbers, for a pricer that computes one: `rows` of (where the row ends, as
    /// a share of the vault; what it charges, as a fraction of the fill), then what everything
    /// past the last of them charges. `from_rows([(0.1, 0.0), (0.3, 0.0002)], 0.0005)` is
    /// `10:0, 30:2, rest:5`.
    ///
    /// What a computed share can come to on some tick is taken, never against the vault:
    ///
    /// - a share is rounded down and a charge up, each to a millionth, from its first 15
    ///   decimals: 0.3 is 30% though its `f64` is a little less;
    /// - a row that covers nothing is left out: one that ends at or below zero, or where the
    ///   row before it does. So a room of zero or less leaves only the charge past it;
    /// - a share past the 104.8575% a row can hold ends there.
    ///
    /// Refuses what no share explains: a number that is not finite, a row that ends before the
    /// one before it or charges less, once both are rounded, a charge below zero or not below
    /// the whole fill, and more than 18 rows.
    pub fn from_rows(
        rows: impl IntoIterator<Item = (f64, f64)>,
        rest: f64,
    ) -> Result<SizeTable, Refusal> {
        SizeTable::built(rows, rest).map_err(uncomputable)
    }

    fn built(rows: impl IntoIterator<Item = (f64, f64)>, rest: f64) -> Result<SizeTable> {
        let mut table = SizeTable { rows: Vec::new() };
        let (mut last_end, mut last_charge) = (0, 0);
        for (i, (end, charge)) in rows.into_iter().enumerate() {
            let at = format!("row {} ({end}, {charge})", i + 1);
            let end = end_millionths(end).wrap_err_with(|| at.clone())?;
            let charge = charge_millionths(charge).wrap_err_with(|| at.clone())?;
            ensure!(end >= last_end, "{at} ends before the row before it");
            ensure!(
                charge >= last_charge,
                "{at} charges less than the row before it"
            );
            if end > last_end {
                ensure!(
                    table.rows.len() + 1 < MAX_ROWS,
                    "more than the {MAX_ROWS} rows a pair may publish"
                );
                table.rows.push(Row { end, charge });
            }
            (last_end, last_charge) = (end, charge);
        }
        let charge = charge_millionths(rest).wrap_err("the charge past the last row")?;
        ensure!(
            charge >= last_charge,
            "the charge past the last row, {rest}, is less than the last row's"
        );
        table.rows.push(Row { end: 0, charge });
        ensure!(table.well_formed(), "{table:?} is not one PropAMM takes");
        Ok(table)
    }

    /// This table up to `room`, a share of the vault, and no less than `over`, a fraction of
    /// the fill, past it: how a pricer keeps the pair's own steps and makes a fill that would
    /// go past some limit pay for it.
    ///
    /// ```
    /// use quote_updater::prelude::*;
    ///
    /// let own = SizeTable::parse("10:0, 30:2, rest:5").unwrap();
    /// // Room for 20% of the vault; 1% past it.
    /// let capped = SizeTable::parse("10:0, 20:2, rest:100").unwrap();
    /// assert_eq!(own.capped(0.2, 0.01).unwrap(), capped);
    /// // No room left.
    /// assert_eq!(own.capped(-0.3, 0.01).unwrap(), SizeTable::parse("rest:100").unwrap());
    /// ```
    ///
    /// `room` and `over` are rounded as [`Self::from_rows`] rounds a row's, a room of zero or
    /// less leaves none, and one past the 104.8575% a row can hold ends there. It makes no
    /// fill impossible: every row charges less than the whole fill, so a taker who pays `over`
    /// goes past `room`.
    ///
    /// Refuses a `room` that is not finite, which a share of an empty balance is, an `over`
    /// below zero or not below the whole fill, and a result of more than 18 rows, one more
    /// than this table's at most.
    pub fn capped(&self, room: f64, over: f64) -> Result<SizeTable, Refusal> {
        end_millionths(room)
            .wrap_err("the room")
            .and_then(|room| self.cap(room, charge_millionths(over)?))
            .map_err(uncomputable)
    }

    /// [`Self::capped`] at `over` with the room ending inside each of this table's rows in
    /// turn: the longest tables it makes, one a row. For a kind's `validate` to put each with
    /// the other side's ([`PairShape::size_charges`]), so that a file whose capped table fits
    /// an update only while the room is small is refused, and not the ticks where it is not.
    ///
    /// [`PairShape::size_charges`]: crate::pricing::PairShape::size_charges
    pub fn capped_in_each_row(&self, over: f64) -> Result<Vec<SizeTable>, Refusal> {
        let starts = std::iter::once(0).chain(self.rows.iter().map(|row| row.end));
        starts
            .take(self.rows.len())
            .map(|start| self.cap((start + 1).min(MAX_END as u32), charge_millionths(over)?))
            .collect::<Result<_>>()
            .map_err(uncomputable)
    }

    fn cap(&self, room: u32, over: u32) -> Result<SizeTable> {
        let mut rows: Vec<Row> = Vec::new();
        let mut from = 0;
        for row in &self.rows {
            let last = row.end == 0;
            if from < room {
                let end = if last { room } else { row.end.min(room) };
                rows.push(Row { end, ..*row });
            }
            if last || row.end > room {
                let charge = row.charge.max(over);
                match rows.last_mut().filter(|before| before.charge == charge) {
                    Some(before) => before.end = row.end,
                    None => rows.push(Row {
                        end: row.end,
                        charge,
                    }),
                }
            }
            from = row.end;
        }
        ensure!(
            rows.len() <= MAX_ROWS,
            "more than the {MAX_ROWS} rows a pair may publish"
        );
        let table = SizeTable { rows };
        ensure!(table.well_formed(), "{table:?} is not one PropAMM takes");
        Ok(table)
    }

    /// The table at the start of `words`, as `PropAMM` reads it from `ext`, and the words it
    /// takes; `None` for one this updater never publishes: no rows or more than `MAX_ROWS`,
    /// fewer words than its count calls for, a bit set outside its rows and count, or rows
    /// out of order.
    pub(crate) fn from_words(words: &[U256]) -> Option<(SizeTable, usize)> {
        let n = usize::try_from(*words.first()? >> COUNT_SHIFT).ok()?;
        if n == 0 || n > MAX_ROWS {
            return None;
        }
        let len = n.div_ceil(ROWS_PER_WORD);
        let mut rows = Vec::with_capacity(n);
        for (k, &word) in words.get(..len)?.iter().enumerate() {
            let here = (n - k * ROWS_PER_WORD).min(ROWS_PER_WORD);
            let word = if k == 0 {
                word ^ (U256::from(n) << COUNT_SHIFT)
            } else {
                word
            };
            if !(word >> (ROW_BITS * here)).is_zero() {
                return None;
            }
            for j in 0..here {
                let r = (word >> (ROW_BITS * j)).low_u64();
                rows.push(Row {
                    end: ((r >> 20) & FIELD_MASK) as u32,
                    charge: (r & FIELD_MASK) as u32,
                });
            }
        }
        let table = SizeTable { rows };
        table.well_formed().then_some((table, len))
    }

    /// Whether `PropAMM` takes the table, whatever the `delta` beside it, and it is within
    /// what this updater publishes: one to `MAX_ROWS` rows, ends rising from above zero to
    /// the last row's zero, charges never falling and each below the whole fill.
    fn well_formed(&self) -> bool {
        let n = self.rows.len();
        (1..=MAX_ROWS).contains(&n)
            && self.rows.iter().enumerate().all(|(i, row)| {
                let after = if i == 0 { 0 } else { self.rows[i - 1].end };
                let floor = if i == 0 { 0 } else { self.rows[i - 1].charge };
                let end_ok = if i + 1 == n {
                    row.end == 0
                } else {
                    row.end > after && u64::from(row.end) <= MAX_END
                };
                end_ok && row.charge >= floor && u64::from(row.charge) < WHOLE
            })
    }

    /// The table's words, as `PropAMM` reads them from `ext`.
    pub(crate) fn words(&self) -> Vec<U256> {
        let mut words = vec![U256::zero(); self.rows.len().div_ceil(ROWS_PER_WORD)];
        words[0] = U256::from(self.rows.len()) << COUNT_SHIFT;
        for (i, row) in self.rows.iter().enumerate() {
            let packed = U256::from(u64::from(row.charge) | (u64::from(row.end) << 20));
            words[i / ROWS_PER_WORD] |= packed << (ROW_BITS * (i % ROWS_PER_WORD));
        }
        words
    }

    /// The most any part of a fill pays on top of `delta`, the last row's charge, scaled by
    /// `10^price_decimals`, rounded up.
    fn top_charge(&self, price_decimals: u32) -> U256 {
        let charge = U256::from(self.rows[self.rows.len() - 1].charge);
        if price_decimals >= 6 {
            charge * U256::exp10((price_decimals - 6) as usize)
        } else {
            (charge + U256::exp10((6 - price_decimals) as usize) - 1)
                / U256::exp10((6 - price_decimals) as usize)
        }
    }

    /// The table as it is published: `10:0, 30:2, rest:5`.
    pub(crate) fn describe(&self) -> String {
        self.rows
            .iter()
            .map(|row| {
                let charge = trimmed(u64::from(row.charge), BPS_DECIMALS);
                match row.end {
                    0 => format!("rest:{charge}"),
                    end => format!("{}:{charge}", trimmed(u64::from(end), PERCENT_DECIMALS)),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Refuses a spread `PropAMM` would refuse: `delta` (scaled by `10^price_decimals`), with
/// the pair's top size charge on either side on top, must stay below one whole unit, or a fill
/// in that row would pay out nothing. The one rule the core's backstop, `encode_quote` and
/// `decode_quote` all apply.
pub(crate) fn check_spread(
    delta: U256,
    table: Option<&SizeCharges>,
    price_decimals: u32,
) -> Result<()> {
    let unit = crate::config::spread_scale(price_decimals);
    ensure!(
        delta < unit,
        "the half-spread {delta} is not below one whole unit ({unit}), which leaves a fill \
         nothing"
    );
    if let Some(table) = table {
        let top = table.top_charge(price_decimals);
        ensure!(
            delta + top < unit,
            "the half-spread {delta} and the top size_charges row's {top} come to one whole \
             unit ({unit}) or more, which leaves a fill in that row nothing"
        );
    }
    Ok(())
}

/// A non-negative fraction in millionths, rounded down or `up`, at the digits an `f64` of its
/// size carries: 0.0002 is 200, not the 201 its last bit would round up to.
fn millionths(fraction: f64, up: bool) -> Result<u64> {
    let fine = fraction_scaled(fraction, F64_DIGITS as u32)?;
    let step = U256::exp10(F64_DIGITS - 6);
    let fine = if up { fine + step - 1 } else { fine };
    u64::try_from(fine / step).map_err(|_| eyre::eyre!("{fraction} is out of range"))
}

fn uncomputable(err: eyre::Report) -> Refusal {
    Refusal::core(
        UnusableKind::DeltaOverflow,
        format!("the pricer's size table: {err:#}"),
    )
}

/// Where a row ends in millionths of the vault, rounded down: zero for a share below it, and
/// the most a row holds for one past that. An infinite one is a share of an empty balance:
/// taken as the most, it would drop the limit it was computed from.
fn end_millionths(share: f64) -> Result<u32> {
    ensure!(share.is_finite(), "the share {share} is not finite");
    let end = millionths(share.clamp(0.0, MAX_END as f64 / WHOLE as f64), false)?;
    Ok(end as u32)
}

/// A row's charge in millionths, rounded up, below the whole fill.
fn charge_millionths(charge: f64) -> Result<u32> {
    let scaled = millionths(charge, true)?;
    ensure!(
        scaled < WHOLE,
        "a charge of {charge} leaves a fill in the row nothing"
    );
    Ok(scaled as u32)
}

/// A non-negative decimal as an integer at `decimals`: digits with at most one `.`, refusing
/// digits it cannot hold. The shared parser truncates them, and a row that ends at 12.34567%
/// must not quietly end at 12.3456%.
fn scaled(text: &str, decimals: u32) -> Result<u64> {
    ensure!(
        text.bytes().any(|b| b.is_ascii_digit())
            && text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && text.bytes().filter(|&b| b == b'.').count() <= 1,
        "{text} is not a plain decimal like 12.5"
    );
    let fraction_digits = text
        .split_once('.')
        .map_or(0, |(_, digits)| digits.trim_end_matches('0').len());
    ensure!(
        fraction_digits <= decimals as usize,
        "{text} has more than {decimals} decimal places"
    );
    let value = parse_decimal_scaled(text, decimals)?;
    ensure!(value <= U256::from(u64::MAX), "{text} is out of range");
    Ok(value.as_u64())
}

/// `value` at `decimals` as text, without trailing zeros.
fn trimmed(value: u64, decimals: u32) -> String {
    crate::feed::format_scaled(U256::from(value), decimals)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> SizeTable {
        SizeTable::parse(text).unwrap()
    }

    fn refused(text: &str) -> String {
        format!("{:#}", SizeTable::parse(text).unwrap_err())
    }

    fn row(end: u64, charge: u64) -> U256 {
        U256::from(charge | (end << 20))
    }

    #[test]
    fn rows_parse_as_percent_and_basis_points() {
        let parsed = table("10:0, 30:2, rest:5");
        assert_eq!(
            parsed.rows,
            [
                Row {
                    end: 100_000,
                    charge: 0
                },
                Row {
                    end: 300_000,
                    charge: 200
                },
                Row {
                    end: 0,
                    charge: 500
                },
            ]
        );
        assert_eq!(parsed.describe(), "10:0, 30:2, rest:5");
        // Decimals as fine as the row holds, and no finer.
        assert_eq!(
            table("0.0001:0.01, rest:0.01").rows[0],
            Row { end: 1, charge: 1 },
            "one millionth of the vault, one hundredth of a basis point"
        );
        assert_eq!(
            table(" 2.5 : 1.25 , REST : 3 ").describe(),
            "2.5:1.25, rest:3"
        );
        // A last row with an end runs on past it.
        assert_eq!(table("10:0, 30:2"), table("10:0, rest:2"));
        // One row is one charge at every size, none at all included.
        assert_eq!(table("rest:0").describe(), "rest:0");
        assert_eq!(
            table("rest:3").words(),
            [(U256::one() << 240) | row(0, 300)]
        );
        // Up to a hundredth of a basis point short of the whole fill.
        assert_eq!(table("30:0, rest:9999.99").describe(), "30:0, rest:9999.99");
    }

    #[test]
    fn a_table_out_of_order_or_out_of_range_is_refused_naming_the_row() {
        for (text, why) in [
            ("10", "is not `percent:bps`"),
            ("", "is not `percent:bps`"),
            ("10:0, 10:2", "ends at or before the row before it"),
            ("30:0, 10:2", "ends at or before the row before it"),
            ("10:3, 30:2", "charges less than the row before it"),
            ("rest:1, 30:2", "can only be the last row"),
            ("0:1", "covers nothing"),
            ("10:0, rest:10000", "is not below the 10000 bp"),
            ("rest:10000.01", "is not below the 10000 bp"),
            // An exponent would truncate where the decimal-place check cannot see it.
            ("10:1e-3, rest:1", "is not a plain decimal"),
            ("1e1:0, rest:1", "is not a plain decimal"),
            ("10:1.2.3", "is not a plain decimal"),
            ("10:., rest:1", "is not a plain decimal"),
            ("104.8576:1", "is past the"),
            ("10.00001:1", "more than 4 decimal places"),
            ("10:1.001", "more than 2 decimal places"),
            ("ten:1", "invalid percentage"),
            ("10:-1", "invalid charge"),
        ] {
            let err = refused(text);
            assert!(err.contains(why), "{text:?}: {err}");
        }
        assert!(refused("10:0, 30:2, 20:5").contains("row 3"));
        let nineteen: Vec<String> = (1..=19).map(|i| format!("{i}:{i}")).collect();
        assert!(refused(&nineteen.join(", ")).contains("more than the 18"));
        assert_eq!(table(&nineteen[..18].join(", ")).words().len(), 3);
        // The widest end a row holds.
        assert_eq!(table("104.8575:1, rest:2").rows[0].end, (1 << 20) - 1);
    }

    /// The layout `contracts/src/SizeTable.sol` reads, and the vector
    /// `contracts/test/PropAMMSizeTable.t.sol` pins.
    #[test]
    fn rows_are_packed_where_the_contract_reads_them() {
        let three = table("10:0, 30:2, rest:5");
        assert_eq!(
            three.words(),
            [U256::from_str_radix(
                "000300000000000000000000000000000000000001f4493e0000c8186a000000",
                16
            )
            .unwrap()]
        );

        // A seventh row starts the second word, which carries no count.
        let eight = table("1:1, 2:2, 3:3, 4:4, 5:5, 6:6, 7:7, rest:8");
        let words = eight.words();
        assert_eq!(words.len(), 2);
        assert_eq!(
            words[0],
            (0..6).fold(U256::from(8u8) << 240, |word, i| {
                word | (row((i + 1) * 10_000, (i + 1) * 100) << (40 * i as usize))
            })
        );
        assert_eq!(words[1], row(70_000, 700) | (row(0, 800) << 40));
    }

    /// The top charge is scaled to the published `delta`, and rounded up where the scale
    /// is coarser than a millionth, so the check never passes a spread `PropAMM` refuses.
    #[test]
    fn the_spread_check_holds_delta_and_the_top_charge_below_a_unit() {
        let three = table("10:1, 30:2, rest:5");
        assert_eq!(three.top_charge(18), U256::from(500_000_000_000_000u64));
        assert_eq!(three.top_charge(6), U256::from(500u64));
        assert_eq!(three.top_charge(4), U256::from(5u64));
        assert_eq!(table("rest:0.01").top_charge(4), U256::one());

        let unit = U256::exp10(18);
        let top = U256::from(500_000_000_000_000u64);
        let three = SizeCharges::both(&three);
        check_spread(unit - top - 1, Some(&three), 18).unwrap();
        let err = format!(
            "{:#}",
            check_spread(unit - top, Some(&three), 18).unwrap_err()
        );
        assert!(err.contains("top size_charges row"), "{err}");
        check_spread(unit - 1, None, 18).unwrap();
        let err = format!("{:#}", check_spread(unit, None, 18).unwrap_err());
        assert!(err.contains("not below one whole unit"), "{err}");
        assert!(check_spread(U256::MAX, Some(&three), 18).is_err());
    }

    /// `from_words` reads back exactly the tables `parse` makes, and nothing else: the
    /// contract's rules, and this updater's 18-row cap.
    #[test]
    fn from_words_reads_back_exactly_the_tables_this_updater_publishes() {
        for text in [
            "rest:0",
            "10:0, 30:2, rest:5",
            "1:1, 2:2, 3:3, 4:4, 5:5, 6:6, 7:7, rest:8",
            "30:0, rest:9999.99",
        ] {
            let t = table(text);
            let words = t.words();
            assert_eq!(
                SizeTable::from_words(&words),
                Some((t.clone(), words.len()))
            );
            let mut longer = words.clone();
            longer.push(U256::MAX);
            assert_eq!(
                SizeTable::from_words(&longer),
                Some((t, words.len())),
                "{text}"
            );
            assert_eq!(SizeTable::from_words(&words[..words.len() - 1]), None);
        }
        // Eighteen rows in order, read back; nineteen in order, which the contract takes and
        // this updater never publishes, refused for their count alone.
        let ordered = |n: u64| SizeTable {
            rows: (0..n)
                .map(|i| Row {
                    end: if i + 1 == n {
                        0
                    } else {
                        (i as u32 + 1) * 10_000
                    },
                    charge: i as u32,
                })
                .collect(),
        };
        let eighteen = ordered(18);
        assert_eq!(eighteen.words().len(), 3);
        assert_eq!(
            SizeTable::from_words(&eighteen.words()),
            Some((eighteen, 3))
        );
        assert_eq!(ordered(19).words().len(), 4);
        assert_eq!(SizeTable::from_words(&ordered(19).words()), None);

        let three = table("10:0, 30:2, rest:5").words()[0];
        for bad in [
            U256::zero(),
            three | (U256::one() << 248),
            three | (U256::one() << 120),
            // The last row with an end.
            three | (row(1, 0) << 80),
            // The second row ending where the first does.
            three ^ (row(300_000 ^ 100_000, 0) << 40),
            // A charge below the row before it.
            three ^ (row(0, 200 ^ 600) << 40),
            // The whole fill.
            three ^ (row(0, 500 ^ 1_000_000) << 80),
        ] {
            assert_eq!(SizeTable::from_words(&[bad]), None, "{bad:#x}");
        }
    }

    fn by_side(side0: &str, side1: &str) -> SizeCharges {
        SizeCharges::by_side(&table(side0), &table(side1)).unwrap()
    }

    /// Two different tables ride one after the other, side 0's first, and read back only as
    /// this updater publishes them: under `FLAG_ASYM_TABLE` and different. Two equal tables
    /// are one table, published once.
    #[test]
    fn a_table_per_side_rides_side_zero_first_and_reads_back_only_as_published() {
        let charges = by_side("10:0, 30:2, rest:5", "rest:3");
        assert!(charges.asymmetric());
        let words = charges.words();
        assert_eq!(
            words,
            [table("10:0, 30:2, rest:5").words(), table("rest:3").words()].concat()
        );
        assert_eq!(SizeCharges::from_words(words, true), Some((charges, 2)));
        // Read as one table, the first is all there is, and the second word is left over.
        assert_eq!(
            SizeCharges::from_words(words, false),
            Some((SizeCharges::parse("10:0, 30:2, rest:5").unwrap(), 1))
        );
        assert_eq!(SizeCharges::from_words(&words[..1], true), None);
        // The other way round is another pair of tables.
        let swapped = by_side("rest:3", "10:0, 30:2, rest:5");
        assert_ne!(swapped, charges);
        assert_eq!(swapped.words()[0], table("rest:3").words()[0]);

        let same = by_side("rest:3", "rest:3");
        assert!(!same.asymmetric());
        assert_eq!(same, SizeCharges::parse("rest:3").unwrap());
        assert_eq!(same.words(), table("rest:3").words());
        let twice = [table("rest:3").words(), table("rest:3").words()].concat();
        assert_eq!(SizeCharges::from_words(&twice, true), None);
    }

    /// Both sides' tables fit three words together, like one table's eighteen rows.
    #[test]
    fn two_tables_take_at_most_three_words() {
        let rows = |n: usize| {
            (1..=n)
                .map(|i| format!("{i}:{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        assert_eq!(by_side(&rows(6), &rows(12)).words().len(), 3);
        assert_eq!(by_side(&rows(12), &rows(6)).words().len(), 3);
        let err = format!(
            "{:#}",
            SizeCharges::by_side(&table(&rows(7)), &table(&rows(12))).unwrap_err()
        );
        assert!(err.contains("take 4 words together"), "{err}");
        // Equal, they are one table: eighteen rows, three words.
        assert_eq!(by_side(&rows(18), &rows(18)).words().len(), 3);

        let four = [table(&rows(7)).words(), table(&rows(12)).words()].concat();
        assert_eq!(four.len(), 4);
        assert_eq!(SizeCharges::from_words(&four, true), None);
    }

    /// The spread check holds `delta` below a unit beside either side's top charge, and the
    /// log says which side pays what.
    #[test]
    fn either_sides_top_charge_bounds_the_spread() {
        let unit = U256::exp10(18);
        for charges in [
            by_side("10:1, rest:5", "rest:9"),
            by_side("rest:9", "10:1, rest:5"),
        ] {
            let top = U256::from(900_000_000_000_000u64);
            check_spread(unit - top - 1, Some(&charges), 18).unwrap();
            assert!(check_spread(unit - top, Some(&charges), 18).is_err());
        }
        assert_eq!(
            by_side("10:1, rest:5", "rest:9").describe(),
            "takers selling token0 10:1, rest:5; selling token1 rest:9"
        );
        assert_eq!(by_side("rest:9", "rest:9").describe(), "rest:9");
    }

    fn rows(rows: &[(f64, f64)], rest: f64) -> SizeTable {
        SizeTable::from_rows(rows.iter().copied(), rest).unwrap()
    }

    /// A table from numbers is the one the config would state for them: an `f64`'s last bit
    /// neither loses a row a millionth nor charges one more.
    #[test]
    fn a_table_from_numbers_is_the_one_the_config_states() {
        assert_eq!(
            rows(&[(0.1, 0.0), (0.3, 0.0002)], 0.0005),
            table("10:0, 30:2, rest:5")
        );
        assert_eq!(
            rows(&[(0.1 + 0.2, 0.0001 + 0.0002)], 0.07),
            table("30:3, rest:700")
        );
        for n in 1..10_000u64 {
            let (end, charge) = (n as f64 / 1e4, n as f64 / 1e6);
            assert_eq!(
                rows(&[(end, charge)], charge).rows,
                [
                    Row {
                        end: n as u32 * 100,
                        charge: n as u32
                    },
                    Row {
                        end: 0,
                        charge: n as u32
                    }
                ]
            );
        }
        // Past a millionth, the share down and the charge up.
        assert_eq!(
            rows(&[(0.123_456_9, 0.000_123_1)], 0.000_200_01).rows,
            [
                Row {
                    end: 123_456,
                    charge: 124
                },
                Row {
                    end: 0,
                    charge: 201
                }
            ]
        );
    }

    /// What a computed share comes to on some tick is a table, not a refusal: no room, less
    /// than none, less than a row can say, or more than the vault.
    #[test]
    fn a_share_out_of_a_rows_range_is_still_a_table() {
        for none in [0.0, -0.0, -0.25, 9e-7] {
            assert_eq!(rows(&[(none, 0.0)], 0.005), table("rest:50"), "{none}");
            // The rows a cap cut to nothing go with it.
            assert_eq!(
                rows(&[(none, 0.0), (none, 0.0002)], 0.005),
                table("rest:50"),
                "{none}"
            );
        }
        for all in [1.048_575, 1.05, 40.0] {
            assert_eq!(
                rows(&[(0.1, 0.0), (all, 0.0002), (all, 0.0003)], 0.005),
                table("10:0, 104.8575:2, rest:50"),
                "{all}"
            );
        }
        assert_eq!(rows(&[], 0.0), table("rest:0"));
    }

    #[test]
    fn a_table_no_share_explains_is_refused_as_the_spread() {
        type Mistake<'a> = (&'a [(f64, f64)], f64, &'a str);
        let mistakes: [Mistake; 12] = [
            (
                &[(f64::NAN, 0.0)],
                0.0,
                "row 1 (NaN, 0): the share NaN is not finite",
            ),
            (&[(f64::INFINITY, 0.0)], 0.0, "the share inf is not finite"),
            (&[(f64::NEG_INFINITY, 0.0)], 0.0, "is not finite"),
            (&[(0.3, 0.0), (0.1, 0.0)], 0.0, "row 2 (0.1, 0) ends before"),
            (
                &[(0.1, 0.0002), (0.3, 0.0)],
                0.1,
                "row 2 (0.3, 0) charges less",
            ),
            // Even in a row that covers nothing.
            (&[(0.1, 0.1), (0.1, 0.2)], 0.15, "past the last row"),
            (
                &[(0.1, 0.0002)],
                0.0001,
                "past the last row, 0.0001, is less",
            ),
            (&[(0.1, f64::NAN)], 0.0, "not a non-negative"),
            (&[(0.1, -0.0001)], 0.0, "not a non-negative"),
            (&[(0.1, 0.0)], f64::INFINITY, "not a non-negative"),
            (
                &[(0.1, 0.0)],
                0.999_999_1,
                "leaves a fill in the row nothing",
            ),
            (&[(0.1, 1.0)], 1.0, "leaves a fill in the row nothing"),
        ];
        for (rows, rest, why) in mistakes {
            let refusal = SizeTable::from_rows(rows.iter().copied(), rest).unwrap_err();
            assert_eq!(refusal.reason(), "delta_overflow");
            assert!(refusal.message().contains(why), "{refusal}");
        }
        let many = |n: u32| (1..=n).map(|i| (f64::from(i) / 100.0, 0.0));
        let most = SizeTable::from_rows(many(17), 0.0).unwrap();
        assert_eq!(most.rows.len(), MAX_ROWS);
        let refusal = SizeTable::from_rows(many(18), 0.0).unwrap_err();
        assert!(refusal.message().contains("more than the 18"), "{refusal}");
    }

    /// Whatever numbers a pricer gives, the table charges a fill no less than they do at any
    /// share of the vault, and no more than a millionth over, but where a row's end or its
    /// range was rounded away from under it.
    #[test]
    fn a_table_from_numbers_never_charges_less_than_they_do() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut unit = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let at = |rows: &[(f64, f64)], rest: f64, share: f64| {
            rows.iter()
                .find(|&&(end, _)| share < end)
                .map_or(rest, |&(_, charge)| charge)
        };
        for _ in 0..2_000 {
            let mut asked: Vec<(f64, f64)> = Vec::new();
            let (mut end, mut charge) = (unit() * 0.4 - 0.2, 0.0);
            for _ in 0..(unit() * 6.0) as usize {
                asked.push((end, charge));
                end += unit() * 0.4;
                charge += unit() * 0.001;
            }
            let table = rows(&asked, charge);
            for _ in 0..50 {
                let share = unit() * 1.2;
                let want = at(&asked, charge, share);
                let got = f64::from(charged(&table, (share * 1e6) as u32)) / 1e6;
                assert!(got >= want - 1e-15, "{asked:?} at {share}: {got} < {want}");
                let near_an_end = asked
                    .iter()
                    .any(|&(end, _)| (share < end) && (share > end - 1.1e-6 || share > 1.048_574));
                assert!(
                    got <= want + 1.1e-6 || near_an_end,
                    "{asked:?} at {share}: {got} > {want}"
                );
            }
        }
    }

    /// What `table` charges the unit of a fill that starts at `at`, in millionths of the vault.
    fn charged(table: &SizeTable, at: u32) -> u32 {
        let row = table.rows.iter().find(|row| row.end == 0 || at < row.end);
        row.unwrap().charge
    }

    /// A capped table charges what the table did up to the room, and past it that or `over`,
    /// whichever is more, at every share where either could change.
    #[test]
    fn a_capped_table_charges_as_before_up_to_the_room_and_no_less_than_over_past_it() {
        for text in [
            "rest:0",
            "rest:5",
            "10:0, 30:2, rest:5",
            "1:1, 2:2, 3:2, 4:4, 90:5, rest:60",
        ] {
            let own = table(text);
            for room in [
                0u32, 1, 9_999, 10_000, 20_000, 25_000, 300_000, 900_000, 1_048_575,
            ] {
                for over in [0u32, 200, 300, 500, 6_000, 999_999] {
                    let capped = own
                        .capped(f64::from(room) / 1e6, f64::from(over) / 1e6)
                        .unwrap();
                    let edges = own
                        .rows
                        .iter()
                        .map(|row| row.end)
                        .chain([0, room, 1_200_000]);
                    for at in edges.flat_map(|edge| [edge.saturating_sub(1), edge, edge + 1]) {
                        let before = charged(&own, at);
                        let want = if at < room { before } else { before.max(over) };
                        assert_eq!(
                            charged(&capped, at),
                            want,
                            "{text} capped at {room}, {over} past it, at {at}: {capped:?}"
                        );
                    }
                }
            }
        }
    }

    /// The cap spends no row it does not need: the rows past it that all charge `over` are one.
    #[test]
    fn a_capped_table_is_the_shortest_and_out_of_range_rooms_are_taken() {
        let own = table("10:0, 30:2, rest:5");
        let capped = |room, over| own.capped(room, over).unwrap();
        assert_eq!(capped(0.05, 0.01), table("5:0, rest:100"));
        assert_eq!(capped(0.05, 0.0003), table("5:0, 30:3, rest:5"));
        assert_eq!(capped(0.05, 0.0001), table("5:0, 10:1, 30:2, rest:5"));
        assert_eq!(capped(0.2, 0.0), own);
        for none in [0.0, -0.0, -4.0, 9e-7] {
            assert_eq!(capped(none, 0.01), table("rest:100"), "{none}");
        }
        for all in [1.048_576, 7.0] {
            assert_eq!(
                capped(all, 0.01),
                table("10:0, 30:2, 104.8575:5, rest:100"),
                "{all}"
            );
        }
        for (room, over, why) in [
            (f64::NAN, 0.01, "the room: the share NaN is not finite"),
            (1.0 / 0.0, 0.01, "the room: the share inf is not finite"),
            (-1.0 / 0.0, 0.01, "the room: the share -inf is not finite"),
            (0.1, f64::NAN, "not a non-negative"),
            (0.1, -0.01, "not a non-negative"),
            (0.1, 1.0, "leaves a fill in the row nothing"),
        ] {
            let refusal = own.capped(room, over).unwrap_err();
            assert_eq!(refusal.reason(), "delta_overflow");
            assert!(refusal.message().contains(why), "{refusal}");
        }
        let full = (1..=17).map(|i| (f64::from(i) / 100.0, f64::from(i) / 1e4));
        let full = SizeTable::from_rows(full, 0.0018).unwrap();
        assert_eq!(full.rows.len(), MAX_ROWS);
        assert_eq!(full.capped(0.165, 0.01).unwrap().rows.len(), MAX_ROWS);
        // A cut inside the last row is a row more.
        let refusal = full.capped(0.175, 0.01).unwrap_err();
        assert!(refusal.message().contains("more than the 18"), "{refusal}");
        let refusal = full.capped_in_each_row(0.01).unwrap_err();
        assert!(refusal.message().contains("more than the 18"), "{refusal}");
    }

    /// What a `validate` checks covers every tick: if each of the tables `capped_in_each_row`
    /// makes fits an update beside the other side's, so does the table at any room.
    #[test]
    fn tables_that_fit_capped_in_each_row_fit_at_any_room() {
        let mut fitted = [0, 0];
        for (selling, buying) in [
            ("10:0, 30:2, rest:5", "10:0, 30:2, rest:5"),
            (
                "1:0, 2:1, 5:2, 10:3, 20:4, rest:5",
                "1:0, 2:1, 5:2, 10:3, 20:4, rest:5",
            ),
            (
                "1:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10",
                "1:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10",
            ),
            (
                "1:0, 2:1, 5:2, 10:3, rest:4",
                "1:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10",
            ),
            (
                "1:0, 2:1, 5:2, 10:3, 20:4, rest:5",
                "1:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10",
            ),
            ("0.0001:0, 104.8575:1, rest:2", "rest:2"),
        ] {
            let (selling, buying) = (table(selling), table(buying));
            for over in [0.0, 0.000_15, 0.0003, 0.0005, 0.001, 0.01] {
                let fits = |capped: &SizeTable| SizeCharges::by_side(capped, &buying).is_ok();
                let each = selling.capped_in_each_row(over).unwrap();
                assert_eq!(each.len(), selling.rows.len());
                let every = (0..=2_100)
                    .all(|room| fits(&selling.capped(f64::from(room) / 2_000.0, over).unwrap()));
                assert_eq!(each.iter().all(fits), every, "{selling:?} at {over}");
                fitted[usize::from(every)] += 1;
            }
        }
        assert!(fitted[0] > 0 && fitted[1] > 0, "{fitted:?}");
    }

    /// Two equal sets of charges are one value however they were made, in a set too: what
    /// was signed is found again by what is read back.
    #[test]
    fn size_charges_are_the_same_value_however_they_were_made() {
        let made = [
            by_side("10:0, 30:2, rest:5", "rest:3"),
            SizeCharges::by_base(
                &rows(&[(0.1, 0.0), (0.3, 0.0002)], 0.0005),
                &table("rest:3"),
                false,
            )
            .unwrap(),
            SizeCharges::by_base(&table("rest:3"), &table("10:0, 30:2, rest:5"), true).unwrap(),
            SizeCharges::from_words(by_side("10:0, 30:2, rest:5", "rest:3").words(), true)
                .unwrap()
                .0,
        ];
        let set: std::collections::HashSet<SizeCharges> = made.into();
        assert_eq!(set.len(), 1);
        assert_eq!(
            made[0].sides(),
            [table("10:0, 30:2, rest:5"), table("rest:3")]
        );
        assert_eq!(
            SizeCharges::both(&table("rest:3")).sides(),
            [table("rest:3"), table("rest:3")]
        );
    }
}
