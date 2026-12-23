//! `examples/capped.rs` priced as the run prices it: the pair's own charges up to the room
//! the vault has left under the cap, `over` past it, whichever way up the lane is.

use std::time::{Duration, Instant};

use quote_updater::{prelude::*, pricing::Inventory, testing};

#[allow(dead_code)]
#[path = "../examples/capped.rs"]
mod capped;

const STANZA: &str = "half_spread = 0.0005\nmax_base = 45000.0\nover = 0.01";

fn sized(inverted: bool) -> PairShape {
    let mut pair = testing::pair_with(inverted, 18);
    pair.size_table = Some(SizeCharges::parse("10:0, 30:2, rest:5").unwrap());
    pair
}

/// What the run would publish at 4,000 of the quote token a base, or the reason it would not.
fn published(pair: &PairShape, vault: Inventory) -> Result<PricerOutput, String> {
    let inputs = testing::Inputs {
        inventory: Some(vault),
        ..Default::default()
    };
    let (mut pricer, ctx) =
        testing::build_with(&capped::CappedFactory, STANZA, pair, inputs).unwrap();
    let market = testing::market(pair, 4_000.0, 0.0001);
    let tick = testing::tick(pair, Some(&market));
    let out = pricer
        .price(&tick, &mut testing::diagnostics(&ctx))
        .map_err(|refusal| refusal.reason().to_owned())?;
    Ok(testing::backstop(out, &tick).unwrap())
}

#[test]
fn the_cheap_rows_end_where_the_room_under_the_cap_does() {
    for inverted in [false, true] {
        let pair = sized(inverted);
        let market = testing::market(&pair, 4_000.0, 0.0001);
        for (base, quote, selling) in [
            // 40,000 of the base held against 45,000: room for 5,000, 5% of 100,000.
            (10.0, 100_000.0, "5:0, rest:100"),
            // A fill took it, so the next table starts past the cap.
            (11.25, 95_000.0, "rest:100"),
            (20.0, 60_000.0, "rest:100"),
            // Another gave some back: 25,000 of 100,000, inside the second row.
            (5.0, 100_000.0, "10:0, 25:2, rest:100"),
            // More room than the vault has to pay with.
            (0.0, 40_000.0, "10:0, 30:2, 104.8575:5, rest:100"),
            // Nothing to pay with, so no share of it is room, under the cap, at it or past it.
            (10.0, 0.0, "rest:100"),
            (11.25, 0.0, "rest:100"),
            (20.0, 0.0, "rest:100"),
        ] {
            let quote = published(&pair, testing::inventory(base, quote)).unwrap();
            // Side 0 is takers selling token0, the base unless the lane is inverted.
            let own = "10:0, 30:2, rest:5";
            let (side0, side1) = if inverted {
                (own, selling)
            } else {
                (selling, own)
            };
            assert_eq!(
                format!("{:?}", quote.size_charges.unwrap()),
                format!("SizeCharges(takers selling token0 {side0}; selling token1 {side1})"),
                "{base} base, inverted {inverted}"
            );
            assert_eq!(quote.mid, market.mid);
        }
    }
}

#[test]
fn a_stale_vault_reading_quotes_nothing_rather_than_the_files_charges() {
    let old = Instant::now() - Duration::from_secs(61);
    assert_eq!(
        published(&sized(false), testing::inventory_at(10.0, 100_000.0, old)),
        Err("stale_inventory".to_owned())
    );
}

/// What the kind cannot work with is refused with the file: a table too long once the cap adds
/// its row would otherwise quote at some rooms and be withdrawn at the rest.
#[test]
fn a_file_whose_capped_table_would_not_always_fit_is_refused() {
    type Change<'a> = &'a dyn Fn(&mut PairShape);
    let refused = |change: Change| {
        let mut pair = sized(false);
        change(&mut pair);
        let inputs = testing::Inputs {
            inventory: Some(testing::inventory(10.0, 100_000.0)),
            ..Default::default()
        };
        testing::build_with(&capped::CappedFactory, STANZA, &pair, inputs)
            .map(drop)
            .map_err(|err| format!("{err:#}"))
    };
    let six = "1:0, 2:1, 5:2, 10:3, 20:4, rest:5";
    let seven = "1:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10";
    let charges = |text: &str| Some(SizeCharges::parse(text).unwrap());
    assert_eq!(refused(&|pair| pair.size_table = charges(six)), Ok(()));
    // At some room each of these comes to the other side's table, where the two are one.
    let sides = |selling: &str, buying: &str| {
        let table = |text: &str| SizeTable::parse(text).unwrap();
        let pair = sized(false);
        Some(pair.size_charges(&table(selling), &table(buying)).unwrap())
    };
    let narrow = "0.0001:0, 2:1, 5:2, 10:3, 20:4, 30:5, rest:10";
    let cut = "1:0, 2:1, 5:2, 10:3, 20:4, 20.0001:5, rest:100";
    let changes: [(Change, &str); 5] = [
        (&|pair| pair.size_table = None, "needs size_charges"),
        (&|pair| pair.sources = 0, "needs a symbol or sources"),
        (&|pair| pair.size_table = charges(seven), "4 words"),
        (&|pair| pair.size_table = charges(narrow), "4 words"),
        (&|pair| pair.size_table = sides(six, cut), "4 words"),
    ];
    for (change, why) in changes {
        let err = refused(change).unwrap_err();
        assert!(err.contains(why), "{err}");
    }
}
