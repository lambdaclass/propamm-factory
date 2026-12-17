//! A pair's size charges: the steps where its price curve changes, as the pair's
//! `size_charges` states them, and the words they ride in on every update.
//!
//! Each row says "up to this share of the vault, charge this much more": a fill pays the
//! average of the rows it spans, on top of `delta`, and a block's fills in one direction
//! continue the table from where the last one stopped (`contracts/src/SizeTable.sol`). A
//! share is what the fills are worth at mid over the vault's balance of the token it pays
//! out, so one table means the same on every pair.
//!
//! ```toml
//! # First 10% of the vault at no charge, 10% to 30% at 2 bp, everything past that at 5 bp.
//! size_charges = "10:0, 30:2, rest:5"
//! ```
//!
//! The table goes in the update's `ext` under `FLAG_SIZE_TABLE`, after the wide `mid` when
//! there is one: the row count in bits 240..247 of the first word, then six 40-bit rows to a
//! word, `end (20) | charge (20)`, both in millionths. The last row's end is zero.

use ethrex_common::U256;
use eyre::{Result, WrapErr, ensure};

use crate::feed::parse_decimal_scaled;

/// A row's end is published in millionths of the vault, so a percentage has four decimals.
const PERCENT_DECIMALS: u32 = 4;
/// A row's charge is published in millionths of the fill, hundredths of a basis point.
const BPS_DECIMALS: u32 = 2;
/// A row's end takes 20 bits: just under 104.86%.
const MAX_END: u64 = (1 << 20) - 1;
/// A charge of the whole fill. The field holds more, which would only make a larger fill
/// pay out less than a smaller one.
const MAX_CHARGE: u64 = 1_000_000;
/// Millionths at 1e18, the scale `delta` is published at.
const UNIT_AT_18: u64 = 1_000_000_000_000;
const ROW_BITS: usize = 40;
const ROWS_PER_WORD: usize = 6;
const COUNT_SHIFT: usize = 240;
/// The most rows a pair may state: three words, which fit the quote's storage beside a wide
/// `mid` without spilling. The contract takes up to 255; this is the updater's cap, and
/// raising it needs no contract change.
pub(crate) const MAX_ROWS: usize = 18;

/// One row: where it ends, in millionths of the vault (zero for the last row, which runs on
/// without end), and what it charges, in millionths of the fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    end: u32,
    charge: u32,
}

/// A pair's size charges, parsed and in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeTable {
    rows: Vec<Row>,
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
                charge <= MAX_CHARGE,
                "{at}: {} bp is above the 10000 bp (the whole fill) a row can charge; the \
                 charge is in basis points, so write 5 for 0.05%",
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
            } else {
                ensure!(
                    charge < MAX_CHARGE,
                    "{at}: the first row's charge is what the smallest fill pays, and a charge \
                     of the whole fill leaves it nothing"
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
        Ok(SizeTable { rows })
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

    /// What the smallest fill pays on top of `delta`, the first row's charge, scaled by
    /// `10^price_decimals`. `PropAMM` refuses a table whose first row brings the spread to a
    /// whole unit.
    pub(crate) fn first_charge(&self, price_decimals: u32) -> U256 {
        let charge = U256::from(self.rows[0].charge);
        if price_decimals >= 6 {
            charge * U256::exp10((price_decimals - 6) as usize)
        } else {
            charge / U256::exp10((6 - price_decimals) as usize)
        }
    }

    /// The first row's charge at 1e18, the scale the contract compares it at.
    pub(crate) fn first_charge_at_18(&self) -> U256 {
        U256::from(self.rows[0].charge) * U256::from(UNIT_AT_18)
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

/// A non-negative decimal as an integer at `decimals`, refusing digits it cannot hold: the
/// shared parser truncates them, and a row that ends at 12.34567% must not quietly end at
/// 12.3456%.
fn scaled(text: &str, decimals: u32) -> Result<u64> {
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
        // A row may charge the whole fill: a cap on the block's fills at its start.
        assert_eq!(table("30:0, rest:10000").describe(), "30:0, rest:10000");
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
            ("10:0, rest:10000.01", "is above the 10000 bp"),
            ("rest:10000", "leaves it nothing"),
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
    /// `docs/in-contract-oracle.md` and `contracts/test/PropAMMSizeTable.t.sol` pin.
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

    #[test]
    fn the_first_charge_is_scaled_to_the_published_delta() {
        let three = table("10:1, 30:2, rest:5");
        assert_eq!(three.first_charge(18), U256::from(100_000_000_000_000u64));
        assert_eq!(three.first_charge_at_18(), three.first_charge(18));
        assert_eq!(three.first_charge(6), U256::from(100u64));
        assert_eq!(three.first_charge(4), U256::one());
    }
}
