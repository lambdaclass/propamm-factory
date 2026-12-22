//! A quote updater whose size charges follow the vault: `capped`, a fixed half-spread that
//! buys the base at the pair's own size charges until the vault holds what the operator
//! allows of it, and charges takers `over` for whatever would take it past. The table is
//! computed on every tick, so a cheap row always ends where the room left does. A pair opts
//! in with:
//!
//! ```toml
//! size_charges = "10:0, 30:2, rest:5"   # what a fill pays while it stays under the cap
//!
//! [pairs.pricing]
//! kind        = "capped"
//! half_spread = 0.0005    # published as the delta, a fraction of the mid
//! max_base    = 50000.0   # the most of the base the vault should hold, in the quote token
//! over        = 0.01      # what takers selling the base past that pay, a fraction (1%)
//! ```
//!
//! It is a price, not a limit: a table cannot refuse a fill, so a taker who pays `over` goes
//! past the cap. And it is as fresh as the vault reading it is computed from: a block's update
//! signed before the last block's fill was read offers the same room again.

use std::time::Duration;

use quote_updater::{eyre, prelude::*};

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cfg {
    half_spread: f64,
    max_base: f64,
    over: f64,
}

pub struct Capped {
    cfg: Cfg,
    inventory: InventoryFeed,
    room: DiagHandle,
    stale: RefusalHandle,
}

impl Pricer for Capped {
    fn price(&mut self, tick: &TickCtx, out: &mut Diagnostics) -> Result<PricerOutput, Refusal> {
        let market = tick.market()?;
        let vault = self.inventory.latest();
        // Refused rather than priced without a table of its own: that quote would carry the
        // file's charges, which know no cap.
        if vault.age(tick.now()) > Duration::from_secs(60) {
            return Err(Refusal::new(
                &self.stale,
                "the vault reading is over a minute old",
            ));
        }
        // A row ends at a share of the vault's balance of what the fill pays out. A taker
        // selling the base is paid in the quote token, and the base they sell is worth that
        // share of it at mid. None of an empty balance: what arrives before the next reading
        // would all be room.
        let room = if vault.quote > 0.0 {
            (self.cfg.max_base - vault.base * market.mid_f64()) / vault.quote
        } else {
            0.0
        };
        out.set(&self.room, room);
        let quote = PricerOutput::new(market.scaled_fraction(self.cfg.half_spread)?, market.mid);
        let (selling, buying) = tick.pair().size_tables()?;
        let selling = selling.capped(room, self.cfg.over)?;
        Ok(quote.with_size_charges(tick.pair().size_charges(&selling, &buying)?))
    }
}

pub struct CappedFactory;

impl Factory for CappedFactory {
    type Config = Cfg;
    type Pricer = Capped;

    fn validate(&self, cfg: &Cfg, pair: &PairShape) -> eyre::Result<()> {
        eyre::ensure!(
            (0.0..1.0).contains(&cfg.half_spread) && (0.0..1.0).contains(&cfg.over),
            "half_spread {} and over {} are each a fraction in 0..1",
            cfg.half_spread,
            cfg.over
        );
        eyre::ensure!(
            cfg.max_base.is_finite() && cfg.max_base >= 0.0,
            "max_base {} is not an amount of the quote token",
            cfg.max_base
        );
        eyre::ensure!(
            pair.sources > 0,
            "the cap is priced at the market, so the pair needs a symbol or sources"
        );
        eyre::ensure!(
            cfg.half_spread + cfg.over < 1.0,
            "half_spread {} and over {} leave a taker past the cap nothing",
            cfg.half_spread,
            cfg.over
        );
        // Wherever the room ends, the capped table and the other side's fit one update.
        let (selling, buying) = pair.size_tables()?;
        for capped in selling.capped_in_each_row(cfg.over)? {
            pair.size_charges(&capped, &buying)?;
        }
        Ok(())
    }

    fn build<'a>(
        &'a self,
        cfg: &'a Cfg,
        ctx: &'a mut BuildCtx,
    ) -> BoxFuture<'a, eyre::Result<Capped>> {
        Box::pin(async move {
            Ok(Capped {
                cfg: cfg.clone(),
                room: ctx.diagnostic("room")?,
                stale: ctx.refusal("stale_inventory")?,
                inventory: ctx.inventory().await?,
            })
        })
    }
}

fn main() -> std::process::ExitCode {
    Updater::builder()
        .pricer("fixed", quote_updater::pricers::Fixed)
        .pricer("capped", CappedFactory)
        .run_from_env()
}
