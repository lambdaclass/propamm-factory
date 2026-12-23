//! A pair's retail delta: the half-spread a swap pays in place of `delta` when a retail venue
//! has vouched for it (`Facilitator.swap`). It travels as one `ext` word of the quote, under
//! the header's `FLAG_RETAIL_DELTA`.
//!
//! ```toml
//! # 2 bp for retail flow, whatever `delta` everyone else is paying.
//! retail_delta = "0.0002"
//! ```

use ethrex_common::U256;
use eyre::{Result, ensure};

use crate::feed::{decimal_parts, format_scaled, parse_decimal_scaled};

/// A retail delta is configured in millionths, so the fraction it is written as has six
/// decimals.
const RETAIL_DECIMALS: u32 = 6;

/// A pair's `retail_delta`: the half-spread retail flow pays in place of `delta`, in
/// millionths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetailDelta(u32);

impl RetailDelta {
    /// Parses `retail_delta`: a fraction of the mid like `delta`, `"0.0002"` for 2 bp, as
    /// fine as a hundredth of a basis point and below one.
    pub fn parse(text: &str) -> Result<RetailDelta> {
        let text = text.trim();
        let (int, frac, exponent) = decimal_parts(text)?;
        let digits = format!("{int}{frac}");
        // Where the last nonzero digit falls after the point, once the exponent moves it.
        let decimals =
            digits.trim_end_matches('0').len() as i64 - int.len() as i64 - i64::from(exponent);
        ensure!(
            decimals <= i64::from(RETAIL_DECIMALS),
            "{text} has more than {RETAIL_DECIMALS} decimal places"
        );
        let millionths = parse_decimal_scaled(text, RETAIL_DECIMALS)?;
        ensure!(
            millionths < U256::from(1_000_000u64),
            "{text} is the whole price or more; retail_delta is a fraction of the mid, so \
             write 0.0002 for 2 bp"
        );
        Ok(RetailDelta(millionths.as_u32()))
    }

    /// The fraction as it is written: `0.0002`.
    pub(crate) fn describe(&self) -> String {
        format_scaled(U256::from(self.0), RETAIL_DECIMALS)
    }

    /// The retail delta a quote publishes, at the price scale like `delta`. Never below how far
    /// `mid` sits from `feed_mid`, so a skewed mid cannot put a retail price on the wrong side of
    /// the market. Never above the `delta` it is published with, which the contract refuses: a
    /// block whose `delta` has come in under the pair's `retail_delta` publishes that `delta`
    /// for retail too.
    pub(crate) fn effective(self, priced: crate::update::Priced) -> Result<U256> {
        let quote = priced.quote;
        let millionths = u64::from(self.0).max(skew_millionths(quote.mid, priced.feed_mid)?);
        let scale = U256::exp10((crate::PRICE_DECIMALS - RETAIL_DECIMALS) as usize);
        Ok((U256::from(millionths) * scale).min(quote.delta))
    }
}

/// How far `mid` sits from `feed_mid`, in millionths rounded up: the smallest retail delta
/// that keeps both retail prices on their side of `feed_mid`. Measured against the larger of
/// the two, which is exact for either direction of the shift and for either lane orientation.
fn skew_millionths(mid: U256, feed_mid: U256) -> Result<u64> {
    let (low, high) = if mid < feed_mid {
        (mid, feed_mid)
    } else {
        (feed_mid, mid)
    };
    ensure!(!high.is_zero(), "a zero mid has no skew");
    let scaled = (high - low)
        .checked_mul(U256::from(1_000_000u64))
        .ok_or_else(|| eyre::eyre!("mid {high} too large to measure its skew"))?;
    let (millionths, rest) = scaled.div_mod(high);
    Ok(millionths.low_u64() + u64::from(!rest.is_zero()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A price as the lane publishes it, scaled by `10^18`.
    fn price(text: &str) -> U256 {
        parse_decimal_scaled(text, crate::PRICE_DECIMALS).unwrap()
    }

    /// The retail delta `effective` publishes for this `delta`, `mid` and `feed_mid`.
    fn published(retail: RetailDelta, delta: &str, mid: &str, feed_mid: &str) -> U256 {
        retail
            .effective(crate::update::Priced {
                quote: crate::pricing::PricerOutput::new(price(delta), price(mid)),
                feed_mid: price(feed_mid),
            })
            .unwrap()
    }

    /// `retail_delta = "0.0002"` publishes 2 bp at the price scale, the word
    /// `contracts/test/PropAMMRetail.t.sol` pins too.
    #[test]
    fn a_retail_delta_is_published_at_the_price_scale() {
        let retail = RetailDelta::parse("0.0002").unwrap();
        assert_eq!(retail, RetailDelta(200));
        assert_eq!(
            published(retail, "0.0005", "1000", "1000"),
            U256::from(0xb5e6_20f4_8000u64)
        );
        assert_eq!(
            published(RetailDelta(0), "0.0005", "1000", "1000"),
            U256::zero()
        );
    }

    /// The contract refuses a retail delta above `delta`, so one is never published: a block
    /// whose `delta` is below it publishes `delta`, to the wei.
    #[test]
    fn a_retail_delta_is_never_published_above_delta() {
        let published = |delta: &str| published(RetailDelta(200), delta, "1000", "1000");
        assert_eq!(published("0.0005"), price("0.0002"));
        assert_eq!(published("0.0002"), price("0.0002"));
        assert_eq!(published("0.00015"), price("0.00015"));
        assert_eq!(
            published("0.000150999999999999"),
            price("0.000150999999999999")
        );
        assert_eq!(published("0"), U256::zero());
    }

    /// A mid skewed off the market by more than the retail delta would put one retail price
    /// past the market, so the retail delta rises to the skew, up to `delta`. Market 1000,
    /// `delta` 10 bp, retail 2 bp.
    #[test]
    fn a_retail_delta_is_never_below_the_skew() {
        let published = |mid: &str| published(RetailDelta(200), "0.001", mid, "1000");
        // Skewed down 5 bp: retail selling at 999.5 / (1 - 0.0005) = 1000, not below it.
        assert_eq!(published("999.5"), price("0.0005"));
        // Skewed up: 0.5 / 1000.5 is 499.75 millionths, rounded up.
        assert_eq!(published("1000.5"), price("0.0005"));
        // A skew under the retail delta leaves it as it is.
        assert_eq!(published("999.9"), price("0.0002"));
        assert_eq!(published("1000"), price("0.0002"));
        // Past `delta`, `delta` caps it.
        assert_eq!(published("998.5"), price("0.001"));
    }

    #[test]
    fn a_retail_delta_parses_as_a_fraction_no_finer_than_it_is_published() {
        assert_eq!(RetailDelta::parse("0").unwrap(), RetailDelta(0));
        assert_eq!(RetailDelta::parse(" 0.000001 ").unwrap(), RetailDelta(1));
        assert_eq!(RetailDelta::parse("0.0002").unwrap().describe(), "0.0002");
        assert_eq!(
            RetailDelta::parse("0.999999").unwrap(),
            RetailDelta(999_999)
        );
        for two_bp in ["2e-4", "2E-4", "0.2e-3", "20e-5", "0.00020000"] {
            assert_eq!(RetailDelta::parse(two_bp).unwrap(), RetailDelta(200));
        }
        let refused = |text: &str| format!("{:#}", RetailDelta::parse(text).unwrap_err());
        for too_fine in ["0.0000001", "5e-7", "1.25e-5"] {
            assert!(refused(too_fine).contains("more than 6 decimal places"));
        }
        assert!(refused("1").contains("the whole price or more"));
        assert!(refused("2").contains("write 0.0002 for 2 bp"));
        assert!(RetailDelta::parse("-0.0002").is_err());
        assert!(RetailDelta::parse("two").is_err());
    }
}
