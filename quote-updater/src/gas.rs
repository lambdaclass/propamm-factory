//! The base-fee cap: `--max-base-fee-gwei` (`[settings] max_base_fee_gwei`). While the
//! chain's base fee is above it, every pair stops quoting. In builder mode the pair
//! withdraws its quote at every builder; in node mode it skips the push. It starts again on
//! the first block whose base fee is back at or under the cap.
//!
//! The base fee is the price an update pays: builder-mode updates carry no priority fee, so
//! what one costs when it lands is its gas times the base fee of the block that includes it.
//! The number compared is the latest block's own base fee, the parent of the block being
//! quoted. That is what the runway check prices from, and it is in the header the head
//! watcher already delivers, so the check costs no RPC call. The including block's base fee
//! can be at most 12.5% above it.
//!
//! The base fee changes once per block, so the check runs once per block. There is no
//! hysteresis: a base fee that moves back and forth across the cap pauses and resumes block
//! by block, and both transitions are logged.

use std::fmt;

use ethrex_common::U256;
use eyre::{Result, WrapErr, ensure};

use crate::{
    feed::{format_scaled, parse_decimal_scaled},
    metrics::PairMetrics,
};

/// Wei per gwei, as a decimal exponent.
const GWEI_DECIMALS: u32 = 9;

/// The base fee above which no pair quotes. Held in wei, written and shown in gwei.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseFeeCap {
    wei: u64,
}

impl BaseFeeCap {
    /// Reads a cap written in gwei as a decimal: `"40"`, `"2.5"`, `"0.8"`. Mainnet base fees
    /// are often under one gwei, so whole gwei would be too coarse. Digits past the ninth
    /// decimal (below one wei) are dropped. Zero is refused, because no block has a base
    /// fee of zero, so such a cap would stop quoting for good. Leave the setting out to quote
    /// at any base fee.
    pub fn parse_gwei(text: &str) -> Result<Self> {
        let wei = parse_decimal_scaled(text.trim(), GWEI_DECIMALS)
            .wrap_err_with(|| format!("{text:?} is not a number of gwei"))?;
        ensure!(
            !wei.is_zero(),
            "{text:?} gwei is a cap of zero, and no block has a base fee that low, so no pair \
             would ever quote; leave the setting out to quote at any base fee"
        );
        ensure!(
            wei <= U256::from(u64::MAX),
            "{text:?} gwei is more than a base fee can be ({} gwei)",
            format_gwei(u64::MAX)
        );
        Ok(Self { wei: wei.as_u64() })
    }

    /// The cap in wei.
    pub fn wei(self) -> u64 {
        self.wei
    }

    /// Whether a block with this base fee is over the cap. Strictly over: a base fee equal
    /// to the cap still quotes.
    pub fn exceeded_by(self, base_fee: u64) -> bool {
        base_fee > self.wei
    }
}

impl fmt::Display for BaseFeeCap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} gwei", format_gwei(self.wei))
    }
}

/// A wei amount as gwei, trailing zeros trimmed: `40`, `2.5`, `0.000000007`.
pub fn format_gwei(wei: u64) -> String {
    format_scaled(U256::from(wei), GWEI_DECIMALS)
}

/// One lane's pause state: the cap and whether the last block it saw was over it, so the
/// start and the end of a pause are each logged once and not on every block.
#[derive(Clone, Debug)]
pub(crate) struct GasPause {
    cap: Option<BaseFeeCap>,
    paused: bool,
}

/// What [`GasPause::step`] decided for one block.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Step {
    /// Why this block is not quoted, while the base fee is over the cap. The block's summary
    /// line shows it.
    pub(crate) pause: Option<String>,
    /// The line for a transition into or out of a pause; `None` on every other block.
    pub(crate) transition: Option<Transition>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Paused(String),
    Resumed(String),
}

impl GasPause {
    pub(crate) fn new(cap: Option<BaseFeeCap>) -> Self {
        Self { cap, paused: false }
    }

    /// Judges one block from its parent's base fee, logs a transition, and sets the lane's
    /// `gas_paused` gauge. Returns why the block is not quoted, while it is not.
    pub(crate) fn judge(
        &mut self,
        base_fee: u64,
        label: &str,
        metrics: &PairMetrics,
    ) -> Option<String> {
        let Step { pause, transition } = self.step(base_fee);
        match transition {
            Some(Transition::Paused(line)) => tracing::warn!("[{label}] {line}"),
            Some(Transition::Resumed(line)) => tracing::info!("[{label}] {line}"),
            None => {}
        }
        metrics
            .gas_paused
            .set(if pause.is_some() { 1.0 } else { 0.0 });
        pause
    }

    /// [`Self::judge`] without the logging and the gauge.
    pub(crate) fn step(&mut self, base_fee: u64) -> Step {
        let Some(cap) = self.cap else {
            return Step {
                pause: None,
                transition: None,
            };
        };
        let fee = format_gwei(base_fee);
        let over = cap.exceeded_by(base_fee);
        let transition = match (self.paused, over) {
            (false, true) => Some(Transition::Paused(format!(
                "base fee {fee} gwei is over max_base_fee_gwei ({cap}): not quoting until it \
                 is back at or under it"
            ))),
            (true, false) => Some(Transition::Resumed(format!(
                "base fee {fee} gwei is back at or under max_base_fee_gwei ({cap}): quoting again"
            ))),
            _ => None,
        };
        self.paused = over;
        Step {
            pause: over.then(|| format!("base fee {fee} gwei over max_base_fee_gwei ({cap})")),
            transition,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GWEI: u64 = 1_000_000_000;

    #[test]
    fn a_cap_is_read_in_gwei_with_decimals() {
        assert_eq!(BaseFeeCap::parse_gwei("40").unwrap().wei(), 40 * GWEI);
        assert_eq!(
            BaseFeeCap::parse_gwei(" 2.5 ").unwrap().wei(),
            2_500_000_000
        );
        assert_eq!(BaseFeeCap::parse_gwei("0.3").unwrap().wei(), 300_000_000);
        assert_eq!(BaseFeeCap::parse_gwei("1e-9").unwrap().wei(), 1);
        assert_eq!(
            BaseFeeCap::parse_gwei("2.5").unwrap().to_string(),
            "2.5 gwei"
        );
        assert_eq!(
            BaseFeeCap::parse_gwei("40.000").unwrap().to_string(),
            "40 gwei"
        );
    }

    #[test]
    fn a_cap_that_cannot_be_a_base_fee_is_refused() {
        for (text, says) in [
            ("0", "cap of zero"),
            ("0.0000000001", "cap of zero"),
            ("-1", "not a number of gwei"),
            ("forty", "not a number of gwei"),
            ("", "not a number of gwei"),
            ("100000000000", "more than a base fee can be"),
        ] {
            let err = format!("{:#}", BaseFeeCap::parse_gwei(text).unwrap_err());
            assert!(err.contains(says), "{text:?}: {err}");
        }
    }

    /// Over the cap pauses, at or under it quotes. Each transition is said once, and only
    /// the transition.
    #[test]
    fn a_pause_starts_over_the_cap_and_ends_at_or_under_it() {
        let mut gas = GasPause::new(Some(BaseFeeCap::parse_gwei("40").unwrap()));

        let under = gas.step(39 * GWEI);
        assert_eq!(under.pause, None);
        assert_eq!(under.transition, None, "never paused, so nothing to say");

        let over = gas.step(40 * GWEI + 1);
        assert_eq!(
            over.pause.as_deref(),
            Some("base fee 40.000000001 gwei over max_base_fee_gwei (40 gwei)")
        );
        assert!(matches!(over.transition, Some(Transition::Paused(_))));

        let still = gas.step(55 * GWEI);
        assert!(still.pause.is_some());
        assert_eq!(still.transition, None, "said once per pause");

        let at = gas.step(40 * GWEI);
        assert_eq!(at.pause, None, "a base fee equal to the cap quotes");
        let Some(Transition::Resumed(line)) = at.transition else {
            panic!("the end of a pause is said: {:?}", at.transition);
        };
        assert!(line.contains("quoting again"), "{line}");

        assert_eq!(gas.step(10 * GWEI).transition, None);
    }

    #[test]
    fn no_cap_never_pauses() {
        let mut gas = GasPause::new(None);
        let step = gas.step(u64::MAX);
        assert_eq!(step.pause, None);
        assert_eq!(step.transition, None);
    }
}
