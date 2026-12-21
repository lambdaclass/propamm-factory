//! A pair's retail delta: the half-spread a swap pays in place of `delta` when a retail venue
//! has vouched for it (`Facilitator.swap`). It rides in slot 0 above `delta`, so it adds no
//! slot to the update.
//!
//! ```toml
//! # 2 bp for retail flow, whatever `delta` everyone else is paying.
//! retail_delta = "0.0002"
//! ```

use ethrex_common::U256;
use eyre::{Result, bail, ensure};

use crate::feed::{format_scaled, parse_decimal_scaled};

/// `delta` keeps the low 64 bits of slot 0, which hold any fraction below one.
const DELTA_BITS: usize = 64;
/// Where slot 0 holds the retail delta, as `PropAMM.RETAIL_SHIFT` reads it.
const RETAIL_SHIFT: usize = 64;
/// The bit that says a retail delta is there, so one of zero can be told from none.
const RETAIL_SET: u64 = 1 << 31;
/// A retail delta is published in millionths, so the fraction it is written as has six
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
        let fraction_digits = text
            .split_once('.')
            .map_or(0, |(_, digits)| digits.trim_end_matches('0').len());
        ensure!(
            fraction_digits <= RETAIL_DECIMALS as usize,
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

    /// Slot 0 of an update: `delta` with the retail delta above it, where `PropAMM._pricing`
    /// reads it. Never below how far `mid` sits from `feed_mid`, so a skewed mid cannot put a
    /// retail price on the wrong side of the market. Never above the `delta` it is published
    /// with, which the contract refuses to price retail from: a block whose `delta` has come
    /// in under the pair's `retail_delta` publishes that `delta` for retail too, rounded down
    /// to the millionth.
    pub(crate) fn pack(self, delta: U256, mid: U256, feed_mid: U256) -> Result<U256> {
        if delta >> DELTA_BITS != U256::zero() {
            bail!(
                "delta {delta} does not fit in its {DELTA_BITS} bits of slot 0, below the retail \
                 delta"
            );
        }
        let delta_millionths = delta.as_u64() / 10u64.pow(crate::PRICE_DECIMALS - RETAIL_DECIMALS);
        let retail = u64::from(self.0)
            .max(skew_millionths(mid, feed_mid)?)
            .min(delta_millionths);
        Ok(delta | (U256::from(RETAIL_SET | retail) << RETAIL_SHIFT))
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

    /// The retail delta `pack` publishes for this `delta`, `mid` and `feed_mid`, in millionths.
    fn published(retail: RetailDelta, delta: &str, mid: &str, feed_mid: &str) -> u64 {
        let slot0 = retail
            .pack(price(delta), price(mid), price(feed_mid))
            .unwrap();
        (slot0 >> RETAIL_SHIFT).as_u64() ^ RETAIL_SET
    }

    /// The slot 0 for `delta = 5 bp` and `retail_delta = 2 bp`: the value
    /// `contracts/test/PropAMMRetail.t.sol` pins too, so the two encoders cannot drift apart.
    #[test]
    fn the_retail_delta_is_packed_where_the_contract_reads_it() {
        let delta = U256::from(500_000_000_000_000u64);
        let retail = RetailDelta::parse("0.0002").unwrap();
        assert_eq!(retail, RetailDelta(200));
        let slot0 = retail.pack(delta, price("1000"), price("1000")).unwrap();
        assert_eq!(
            slot0,
            U256::from_dec_str("39614084946481483538682298368").unwrap()
        );
        assert_eq!(slot0 & U256::from(u64::MAX), delta);
        assert_eq!(slot0 >> RETAIL_SHIFT, U256::from(RETAIL_SET | 200));

        // A retail delta of zero is still one: the bit that says so is set.
        let zero = RetailDelta(0)
            .pack(delta, price("1000"), price("1000"))
            .unwrap();
        assert_eq!(zero >> RETAIL_SHIFT, U256::from(RETAIL_SET));
    }

    /// The contract refuses to price retail from a retail delta above `delta`, so one is
    /// never published: a block whose `delta` is below it publishes `delta`, rounded down.
    #[test]
    fn a_retail_delta_is_never_published_above_delta() {
        let published = |delta: &str| published(RetailDelta(200), delta, "1000", "1000");
        assert_eq!(published("0.0005"), 200);
        assert_eq!(published("0.0002"), 200);
        assert_eq!(published("0.00015"), 150);
        assert_eq!(
            published("0.000150999999999999"),
            150,
            "rounded down, not up past delta"
        );
        assert_eq!(published("0"), 0);

        let wide = U256::one() << DELTA_BITS;
        let err = RetailDelta(200)
            .pack(wide, price("1000"), price("1000"))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not fit in its 64 bits of slot 0"),
            "{err:#}"
        );
    }

    /// A mid skewed off the market by more than the retail delta would put one retail price
    /// past the market, so the retail delta rises to the skew, up to `delta`. Market 1000,
    /// `delta` 10 bp, retail 2 bp.
    #[test]
    fn a_retail_delta_is_never_below_the_skew() {
        let published = |mid: &str| published(RetailDelta(200), "0.001", mid, "1000");
        // Skewed down 5 bp: retail selling at 999.5 / (1 - 0.0005) = 1000, not below it.
        assert_eq!(published("999.5"), 500);
        // Skewed up: 0.5 / 1000.5 is 499.75 millionths, rounded up.
        assert_eq!(published("1000.5"), 500);
        // A skew under the retail delta leaves it as it is.
        assert_eq!(published("999.9"), 200);
        assert_eq!(published("1000"), 200);
        // Past `delta`, `delta` caps it.
        assert_eq!(published("998.5"), 1000);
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
        let refused = |text: &str| format!("{:#}", RetailDelta::parse(text).unwrap_err());
        assert!(refused("0.0000001").contains("more than 6 decimal places"));
        assert!(refused("1").contains("the whole price or more"));
        assert!(refused("2").contains("write 0.0002 for 2 bp"));
        assert!(RetailDelta::parse("-0.0002").is_err());
        assert!(RetailDelta::parse("two").is_err());
    }
}
