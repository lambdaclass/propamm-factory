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

use ethrex_common::U256;
use eyre::{Result, WrapErr, ensure};

use crate::feed::parse_decimal_scaled;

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

/// One size table, parsed and in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeTable {
    rows: Vec<Row>,
}

/// A pair's size charges as its updates carry them: one table both sides pay, or a table per
/// side, which the update carries under `FLAG_ASYM_TABLE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeCharges {
    /// The table takers selling token0 pay, then the one takers selling token1 pay: the same
    /// table twice when both sides pay one, which an update carries once.
    sides: [SizeTable; 2],
}

impl SizeCharges {
    /// One table, `size_charges`, for both sides.
    pub fn parse(text: &str) -> Result<SizeCharges> {
        SizeTable::parse(text).map(SizeCharges::both)
    }

    pub(crate) fn both(table: SizeTable) -> SizeCharges {
        SizeCharges {
            sides: [table.clone(), table],
        }
    }

    /// A table for takers selling token0 and one for takers selling token1; two equal tables
    /// are one table both sides pay. Refuses two that take more than [`MAX_WORDS`] together.
    pub fn by_side(side0: SizeTable, side1: SizeTable) -> Result<SizeCharges> {
        let charges = SizeCharges {
            sides: [side0, side1],
        };
        let words = charges.words().len();
        ensure!(
            words <= MAX_WORDS,
            "the two sides' tables take {words} words together, more than the {MAX_WORDS} a \
             pair may publish: {} rows over both sides, six to a word for each side",
            charges.sides[0].rows.len() + charges.sides[1].rows.len()
        );
        Ok(charges)
    }

    /// Whether the sides pay different tables, so the update carries both under
    /// `FLAG_ASYM_TABLE`.
    pub(crate) fn asymmetric(&self) -> bool {
        self.sides[0] != self.sides[1]
    }

    /// The words the update's `ext` carries: the first table's, then, when the sides differ,
    /// the second's.
    pub(crate) fn words(&self) -> Vec<U256> {
        let mut words = self.sides[0].words();
        if self.asymmetric() {
            words.extend(self.sides[1].words());
        }
        words
    }

    /// The charges at the start of `words` as `PropAMM` reads them, two tables under
    /// `asymmetric`, and the words they take; `None` for any this updater never publishes: a
    /// table [`SizeTable::from_words`] refuses, two equal tables under `FLAG_ASYM_TABLE`, which
    /// it publishes as one, or two past [`MAX_WORDS`].
    pub(crate) fn from_words(words: &[U256], asymmetric: bool) -> Option<(SizeCharges, usize)> {
        let (first, len) = SizeTable::from_words(words)?;
        if !asymmetric {
            return Some((SizeCharges::both(first), len));
        }
        let (second, more) = SizeTable::from_words(&words[len..])?;
        (first != second && len + more <= MAX_WORDS).then_some((
            SizeCharges {
                sides: [first, second],
            },
            len + more,
        ))
    }

    /// The most any part of a fill pays on top of `delta`, on either side.
    fn top_charge(&self, price_decimals: u32) -> U256 {
        self.sides[0]
            .top_charge(price_decimals)
            .max(self.sides[1].top_charge(price_decimals))
    }

    /// The charges as they are published: `10:0, 30:2, rest:5`, or each side's.
    pub(crate) fn describe(&self) -> String {
        if self.asymmetric() {
            format!(
                "takers selling token0 {}; selling token1 {}",
                self.sides[0].describe(),
                self.sides[1].describe()
            )
        } else {
            self.sides[0].describe()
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
        let three = SizeCharges::both(three);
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
        SizeCharges::by_side(table(side0), table(side1)).unwrap()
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
        assert_eq!(
            SizeCharges::from_words(&words, true),
            Some((charges.clone(), 2))
        );
        // Read as one table, the first is all there is, and the second word is left over.
        assert_eq!(
            SizeCharges::from_words(&words, false),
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
            SizeCharges::by_side(table(&rows(7)), table(&rows(12))).unwrap_err()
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
}
