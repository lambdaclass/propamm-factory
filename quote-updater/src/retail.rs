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
const RETAIL_SHIFT: usize = 184;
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
    /// reads it. Never above the `delta` it is published with, which the contract refuses to
    /// price retail from: a block whose `delta` has come in under the pair's `retail_delta`
    /// publishes that `delta` for retail too, rounded down to the millionth.
    pub(crate) fn pack(self, delta: U256) -> Result<U256> {
        if delta >> DELTA_BITS != U256::zero() {
            bail!(
                "delta {delta} does not fit in {DELTA_BITS} bits, which is what slot 0 leaves \
                 it beside a retail delta"
            );
        }
        let delta_millionths = delta.as_u64() / 10u64.pow(crate::PRICE_DECIMALS - RETAIL_DECIMALS);
        let retail = u64::from(self.0).min(delta_millionths);
        Ok(delta | (U256::from(RETAIL_SET | retail) << RETAIL_SHIFT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slot 0 for `delta = 5 bp` and `retail_delta = 2 bp`: the value
    /// `contracts/test/PropAMMRetail.t.sol` pins too, so the two encoders cannot drift apart.
    #[test]
    fn the_retail_delta_is_packed_where_the_contract_reads_it() {
        let delta = U256::from(500_000_000_000_000u64);
        let retail = RetailDelta::parse("0.0002").unwrap();
        assert_eq!(retail, RetailDelta(200));
        let slot0 = retail.pack(delta).unwrap();
        assert_eq!(
            slot0,
            U256::from_dec_str("52656150738264324119803360588545703040436935280240246614682451968")
                .unwrap()
        );
        assert_eq!(slot0 & U256::from(u64::MAX), delta);
        assert_eq!(slot0 >> RETAIL_SHIFT, U256::from(RETAIL_SET | 200));

        // A retail delta of zero is still one: the bit that says so is set.
        let zero = RetailDelta(0).pack(delta).unwrap();
        assert_eq!(zero >> RETAIL_SHIFT, U256::from(RETAIL_SET));
    }

    /// The contract refuses to price retail from a retail delta above `delta`, so one is
    /// never published: a block whose `delta` is below it publishes `delta`, rounded down.
    #[test]
    fn a_retail_delta_is_never_published_above_delta() {
        let published = |delta: u64| {
            let slot0 = RetailDelta(200).pack(U256::from(delta)).unwrap();
            (slot0 >> RETAIL_SHIFT).as_u64() ^ RETAIL_SET
        };
        assert_eq!(published(500_000_000_000_000), 200);
        assert_eq!(published(200_000_000_000_000), 200);
        assert_eq!(published(150_000_000_000_000), 150);
        assert_eq!(
            published(150_999_999_999_999),
            150,
            "rounded down, not up past delta"
        );
        assert_eq!(published(0), 0);

        let wide = U256::one() << DELTA_BITS;
        let err = RetailDelta(200).pack(wide).unwrap_err();
        assert!(
            format!("{err:#}").contains("does not fit in 64 bits"),
            "{err:#}"
        );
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
