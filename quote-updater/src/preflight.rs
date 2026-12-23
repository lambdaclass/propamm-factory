//! Startup validation and the `--check` report: resolves what each pair will actually
//! publish, proves the chain agrees, and prints it for a human to sanity-check before a
//! single update is sent.

use ethrex_common::{Address, U256};
use std::{collections::HashMap, fmt::Write as _};

/// Below this many updates of runway, a pair's key is flagged. A key that runs dry stops
/// quoting exactly one pair while the process still looks healthy.
pub const LOW_RUNWAY: u64 = 1_000;

/// The outcome of comparing a pair's declared Binance stream against its tokens' on-chain
/// symbols. Separated from `build_report` so every branch is testable without a chain.
#[derive(Debug, PartialEq)]
pub enum SymbolCheck {
    /// The stream matches the declared pair.
    Match,
    /// The stream is the pair's base quoted in another dollar (`dollar_stand_ins`): ETH-USD
    /// for a WETH/USDC pair. Accepted, with a warning; not a mismatch.
    StandIn { quoted_in: String },
    /// The stream does not match, and the pair did not opt out.
    Mismatch { expected: String },
    /// The stream does not match, but the pair set allow_symbol_mismatch.
    MismatchAllowed { expected: String },
    /// One or both symbols could not be read, so the check could not run at all.
    Unreadable,
}

/// Compares the configured `stream` at `venue` against the pair's on-chain `base`/`quote`
/// symbols, spelled the way that venue spells them.
///
/// `allow_mismatch` only ever downgrades a `Mismatch` to a `MismatchAllowed` — it must
/// never turn `Unreadable` into anything else. `allow_symbol_mismatch` means "I know this
/// stream differs from the tokens"; it is not a claim that the check itself may be
/// skipped, so a missing symbol always surfaces as `Unreadable` regardless of the flag.
/// What the flag does for a pair whose symbols cannot be read is [`unreadable_symbols`]'s
/// to say, and it is never nothing.
pub fn check_symbol(
    venue: crate::venue::VenueId,
    stream: &str,
    base: Option<&str>,
    quote: Option<&str>,
    allow_mismatch: bool,
) -> SymbolCheck {
    let (base, quote) = match (base, quote) {
        (Some(base), Some(quote)) => (base, quote),
        _ => return SymbolCheck::Unreadable,
    };
    let expected = venue.expected_symbol(base, quote);
    // Case-insensitive, because the venues are: Binance lowercases the symbol into the
    // stream URL, so "ethusdc" is the canonical stream name and streams prices perfectly.
    // Comparing exactly would hard-fail a config that works, and send the operator to set
    // `allow_symbol_mismatch = true` on a pair that does not mismatch.
    if stream.eq_ignore_ascii_case(&expected) {
        return SymbolCheck::Match;
    }
    // A USDC or USDT pair read from the base's market in another of those dollars or USD
    // is a choice the lookup makes on purpose, not a wrong asset, so it passes without the
    // opt-out. A different base, or any other quote, is still a mismatch.
    let quote_name = crate::venues::unwrap_alias(&quote.to_uppercase()).to_owned();
    if let Some(dollar) = crate::venues::dollar_stand_ins(&quote_name)
        .iter()
        .find(|d| stream.eq_ignore_ascii_case(&venue.expected_symbol(base, d)))
    {
        return SymbolCheck::StandIn {
            quoted_in: (*dollar).to_owned(),
        };
    }
    if allow_mismatch {
        SymbolCheck::MismatchAllowed { expected }
    } else {
        SymbolCheck::Mismatch { expected }
    }
}

/// What a pair gets on its row when its tokens' symbols could not be read, so the
/// stream/token cross-check did not run: `Err` is a failure, `Ok` a warning.
///
/// A failure unless the pair opted out. The cross-check is the one guard against
/// publishing one asset's price on another's lane, or a pair's price the wrong way up, and
/// it used to be skipped with a warning for exactly the tokens it cannot vouch for (a
/// `symbol()` that reverts or does not decode). `allow_symbol_mismatch = true` is the pair
/// saying its stream was checked against its tokens by hand, which is the only check left
/// for it; the row still says the cross-check did not run.
///
/// `rpc_failed` is whether a token was never asked: the call itself failed, as opposed to
/// the token answering with something that is not a symbol. The two must not share a
/// message, for the reason `authorization_failure`'s two do not: the remedy for a token
/// with no symbol is the opt-out, and giving that remedy for a read that timed out turns
/// the check off for a pair it would have passed, for good. Both are failures, since a
/// run must not start on a check nobody could make.
pub fn unreadable_symbols(rpc_failed: bool, allow_mismatch: bool) -> Result<String, String> {
    match (rpc_failed, allow_mismatch) {
        (false, true) => Ok(
            "could not read symbol() from both tokens, so the stream/token cross-check did \
             not run for this pair; allow_symbol_mismatch is what vouches for its stream"
                .to_owned(),
        ),
        (true, true) => Ok(
            "could not ask both tokens for their symbol() (the call failed), so the \
             stream/token cross-check did not run for this pair; allow_symbol_mismatch is \
             what vouches for its stream"
                .to_owned(),
        ),
        (false, false) => Err(
            "could not read symbol() from both tokens, so nothing checked that this pair's \
             stream prices these two tokens, and in this order; check it by hand, then set \
             allow_symbol_mismatch = true"
                .to_owned(),
        ),
        (true, false) => Err(
            "could not ask both tokens for their symbol(): the call failed, twice, so \
             nothing checked that this pair's stream prices these two tokens. This is the \
             RPC endpoint, not the pair: run the check again, and leave \
             allow_symbol_mismatch as it is"
                .to_owned(),
        ),
    }
}

/// What the code at the target address says about it: updates are sent to the target, so
/// only a contract can be one (see `target_failure`).
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum TargetKind {
    /// Ordinary contract code: run the target-side checks.
    Contract,
    /// No code: a mistyped or not-yet-deployed address, which fails the report.
    ///
    /// Note this is *not* what a run against a mainnet fork with an anvil account as its
    /// target hits: on a real mainnet fork that address (anvil index 1) carries a 7702
    /// delegation, so it classifies as `DelegatedEoa` below. Verified by running one.
    Eoa,
    /// EIP-7702: an EOA carrying the 23-byte `0xef0100 ‖ address` delegation designator.
    DelegatedEoa,
    /// The code read itself failed, so nothing is known. Never treated as a contract: a
    /// failed read must not default to a reassuring value.
    Unknown,
}

/// Classifies the target from its code, where `None` means the `eth_getCode` call failed.
///
/// Having code does not make a target a PropAMM. A delegated EOA has code but is not a
/// contract, and calling `pairVaults(uint256)` on it reaches whatever it delegates to:
/// today that reverts or returns undecodable data, and a delegate whose fallback returns
/// 32 zero bytes, or a nonzero word, would answer `pairVaults` and `isUpdater` as a PropAMM
/// never would. That is reachable, not theoretical — the e2e target (`TARGET` in
/// `e2e/common.py`) is anvil account 1, whose private key is public, so anyone can
/// re-delegate it at any time.
pub fn classify_target(code: Option<&[u8]>) -> TargetKind {
    match code {
        None => TargetKind::Unknown,
        Some([]) => TargetKind::Eoa,
        // EIP-7702 fixes both the length and the prefix, so this cannot collide with real
        // bytecode: no contract is exactly 23 bytes starting 0xef0100 (0xef is a reserved
        // opcode and EIP-3541 forbids deploying code that starts with it).
        Some(code) if code.len() == 23 && code.starts_with(&[0xef, 0x01, 0x00]) => {
            TargetKind::DelegatedEoa
        }
        Some(_) => TargetKind::Contract,
    }
}

/// Why a target's classification fails the report, or `None` when it is a contract.
///
/// Updates are sent to the target and it stores them, so it has to be the PropAMM's own
/// contract, and whatever answers `isUpdater` at an address that is not one confirms
/// nothing. The three reasons are not interchangeable: `Unknown` means the RPC failed
/// (twice) and the target may be a perfectly good PropAMM, `DelegatedEoa` means it has code
/// that is not its own, and `Eoa` means there is no code at all, which is what a mistyped
/// or not-yet-deployed address looks like. The last two skip the target-side checks and say
/// so.
pub fn target_failure(target: Address, kind: TargetKind) -> Option<String> {
    let skipped = "the target-side checks (registered pair, vault balance) were skipped";
    match kind {
        TargetKind::Contract => None,
        TargetKind::Unknown => Some(format!(
            "could not read code at target {target:#x}, asked twice: the RPC failed, so \
             nothing has said the target is a contract, and a run does not start on one \
             nobody could check (its pairs were checked there all the same)"
        )),
        TargetKind::DelegatedEoa => Some(format!(
            "target {target:#x} is an EIP-7702 delegated EOA — its code is the 23-byte \
             0xef0100 designator, not contract code — and {skipped}; whatever it delegates to \
             can change without notice and is not this PropAMM"
        )),
        TargetKind::Eoa => Some(format!(
            "target {target:#x} has no code and {skipped}; updates are sent to the target, so \
             this is a mistyped or not-yet-deployed PropAMM address"
        )),
    }
}

/// Reads the target's code and classifies it, asking again once before calling it
/// unreadable. Once per process, at boot: the target is fixed for the run, so a reload
/// reuses what this said rather than reading it again (see `Service::target_kind`).
pub async fn read_target_kind(client: &EthClient, target: Address) -> TargetKind {
    let read = || crate::bounded(client.get_code(target, BlockIdentifier::Tag(BlockTag::Latest)));
    let mut code = read().await;
    if code.is_err() {
        code = read().await;
    }
    classify_target(code.as_deref().ok())
}

/// What `isUpdater` answered, if it is a clean ABI bool: one word, zero or one. A decoder
/// that reads any nonzero word as true would take whatever another contract returns there.
fn clean_bool(ret: Option<&[u8]>) -> Option<bool> {
    let ret: &[u8; 32] = ret?.try_into().ok()?;
    match (ret[..31].iter().all(|byte| *byte == 0), ret[31]) {
        (true, 0) => Some(false),
        (true, 1) => Some(true),
        _ => None,
    }
}

/// What `pairVaults(lane)` answered about the target: the account it fills this lane from,
/// which is also whether it reads the lane at all, since a pair is registered exactly when
/// its vault is set.
#[derive(Debug, PartialEq)]
pub enum RegisteredPair {
    /// The target reads this lane and fills it from this account.
    Registered(Address),
    /// The target answered, and the answer was the zero address: no such pair.
    NotRegistered,
    /// The call failed, or its answer did not decode as an address, so the check did not run.
    /// Kept distinct from `NotRegistered` because one of them is a hard failure and the
    /// other is an un-run check — which must be reported, never silently dropped.
    Unreadable,
}

/// Classifies `pairVaults(lane)`'s answer, where `None` means the call itself failed.
/// Separated from `build_report` so every branch is testable without a chain, like
/// [`check_symbol`].
pub fn check_registered_pair(ret: Option<&[u8]>) -> RegisteredPair {
    let Some(ret) = ret else {
        return RegisteredPair::Unreadable;
    };
    // The decoder takes an address from the low 20 bytes of whatever it is given; an address
    // is one word, its first 12 bytes zero.
    if ret.len() != 32 || ret[..12].iter().any(|&b| b != 0) {
        return RegisteredPair::Unreadable;
    }
    match decode_return_data("r(address)", ret).as_deref() {
        Ok([Value::Address(vault)]) if vault.is_zero() => RegisteredPair::NotRegistered,
        Ok([Value::Address(vault)]) => RegisteredPair::Registered(*vault),
        _ => RegisteredPair::Unreadable,
    }
}

/// The single value an eth_call answered, or `None` when the call failed (`ret` is `None`)
/// or its answer did not decode as `pseudo_sig`. Both mean the same thing to a caller: the
/// check that needed this value did not run.
pub fn decode_one(pseudo_sig: &str, ret: Option<&[u8]>) -> Option<Value> {
    decode_return_data(pseudo_sig, ret?)
        .ok()?
        .into_iter()
        .next()
}

/// The failures to record for pairs whose keys resolve to the *same* signer address,
/// returned as `(row index, failure)` so the caller can attach each to its own row.
///
/// `resolve_keys` resolves every pair's key independently, so two pairs holding the same
/// key each look fine on their own row; only `resolve_pairs` — the run path — compares
/// addresses. Without this, an operator who copy-pastes three `UPDATER_KEY_*` lines and
/// forgets to change one gets three green rows and exit 0 from `--check`, funds and
/// authorizes two addresses, and discovers the problem when the service refuses to start.
/// Sharing an address means sharing a nonce, so only one of the two lanes could ever land
/// per block — the reason the run refuses. See `resolve_pairs`.
pub fn duplicate_updater_failures(rows: &[Row]) -> Vec<(usize, String)> {
    let mut failures = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        // Rows whose key did not resolve carry no address, and two *unresolved* rows are
        // not two rows sharing a key.
        let Some(address) = row.updater else { continue };
        let others: Vec<&str> = rows
            .iter()
            .enumerate()
            .filter(|(j, other)| *j != i && other.updater == Some(address))
            .map(|(_, other)| other.key_env.as_str())
            .collect();
        if !others.is_empty() {
            failures.push((
                i,
                format!(
                    "{address:#x} is also the updater of {}; each pair needs its own key so \
                     their nonces stay independent, and a run refuses to start on this config",
                    others.join(", ")
                ),
            ));
        }
    }
    failures
}

/// The failure to record about a pair's authorization, or `None` when it is authorized.
///
/// `authorized` is `Some(false)` only when the target actually answered "no"; `None`
/// means the `isUpdater` call failed or did not decode, so the check did not run. The two
/// must not share a message: `Some(false)`'s remedy is `addUpdater`, and giving that remedy
/// for an unreadable answer sends the operator to spend a mainnet transaction authorizing a
/// key that may already be authorized, watch the run fail again, and have no reason to
/// suspect the endpoint. Both are failures — a run must not start on an authorization
/// nobody could confirm — but they point at different things.
pub fn authorization_failure(
    target: Address,
    updater: Address,
    authorized: Option<bool>,
) -> Option<String> {
    match authorized {
        Some(true) => None,
        Some(false) => Some(format!(
            "{updater:#x} is not an authorized updater; from the PropAMM owner call \
             addUpdater({updater:#x}) on {target:#x}"
        )),
        None => Some(format!(
            "could not check whether {updater:#x} is an authorized updater: the \
             isUpdater({updater:#x}) call on {target:#x} failed or did not return a bool. \
             This is the RPC endpoint, or a target that does not store its own quotes (a \
             registry-era PropAMM has no isUpdater(address)), not the authorization — do not \
             call addUpdater until the check runs"
        )),
    }
}

/// Whether `fills(vault, token)` answered as a PropAMM with size tables does: one 32-byte word. A
/// PropAMM from before them has no such getter and reverts. Not proof of the capability
/// (another contract could answer one word), only that the target is not the older PropAMM;
/// `FLAG_ASYM_TABLE` support is probed separately with a simulated `update`
/// ([`asym_table_failure`]).
pub fn fills_answered(ret: Option<&[u8]>) -> bool {
    ret.is_some_and(|ret| ret.len() == 32)
}

/// The failure to record for a pair with `size_charges` on a target whose `fills(vault, token)`
/// did not answer one word (`fills_answered`): a PropAMM from before size tables has no such
/// getter and refuses `FLAG_SIZE_TABLE`, so every update the pair sends would revert. As with
/// `isUpdater`, a check that did not run fails the pair too, and says it could not tell which.
pub fn size_table_failure(target: Address, answered: bool) -> Option<String> {
    (!answered).then(|| {
        format!(
            "this pair sets size_charges, and {target:#x} did not answer fills(address,address): \
             a PropAMM from before size tables refuses FLAG_SIZE_TABLE, so every update would \
             revert. Upgrade the target, or remove size_charges; if the RPC endpoint failed \
             instead, run the check again"
        )
    })
}

/// The failure to record for a pair with `size_charges` whose `FLAG_ASYM_TABLE` probe
/// (`update` with two distinct one-row tables, simulated as an authorized updater at the latest
/// block) did not return empty data: a single-table PropAMM answers `fills(address,address)` yet
/// reverts `UnsupportedUpdateFlags` on `FLAG_ASYM_TABLE`, so any update carrying a table per
/// side — configured or computed by a pricer — would revert. An unreadable answer (`Err`) fails
/// closed too.
pub fn asym_table_failure(
    target: Address,
    outcome: std::result::Result<&CallOutcome, &str>,
) -> Option<String> {
    match outcome {
        Ok(CallOutcome::Returned(ret)) if ret.is_empty() => None,
        Ok(CallOutcome::Returned(ret)) => Some(format!(
            "this pair sets size_charges, and probing update(...) with FLAG_ASYM_TABLE on \
             {target:#x} returned {} unexpected byte(s) instead of empty data; check that the \
             target is a PropAMM that reads per-side size tables",
            ret.len()
        )),
        Ok(CallOutcome::Reverted(data))
            if data.starts_with(&unsupported_update_flags_selector()) =>
        {
            Some(format!(
                "this pair sets size_charges, and {target:#x} reverted a probe update with \
                 UnsupportedUpdateFlags: it does not read FLAG_ASYM_TABLE, so an update with a \
                 table per side or a computed table would revert. Upgrade the target, remove \
                 per-side size_charges, or — for a custom kind that never computes tables — \
                 return false from Factory::computes_size_charges"
            ))
        }
        Ok(CallOutcome::Reverted(data)) => {
            let detail = if data.is_empty() {
                "with no revert data".to_owned()
            } else {
                format!("with 0x{}", hex::encode(data))
            };
            Some(format!(
                "this pair sets size_charges, and probing update(...) with FLAG_ASYM_TABLE on \
                 {target:#x} reverted {detail}: an update with a table per side or a computed \
                 table would revert. Upgrade the target, remove per-side size_charges, or — \
                 for a custom kind that never computes tables — return false from \
                 Factory::computes_size_charges"
            ))
        }
        Err(err) => Some(format!(
            "this pair sets size_charges, and whether {target:#x} reads FLAG_ASYM_TABLE could \
             not be checked ({err}); run the check again"
        )),
    }
}

/// The failure to record for a pair with `size_charges` whose vault holds more of `token`
/// than `PropAMM` counts a block's fills in (`size_table::FILL_BITS`): it refuses to price a
/// size table against such a balance, so every swap paying out `token` reverts. As with
/// `fills`, a balance that could not be read (`None`) fails the pair too.
pub fn size_table_vault_failure(
    vault: Address,
    token: Address,
    balance: Option<U256>,
    sized: bool,
) -> Option<String> {
    let most = (U256::one() << crate::size_table::FILL_BITS) - 1;
    match balance {
        _ if !sized => None,
        None => Some(format!(
            "this pair sets size_charges, and balanceOf({vault:#x}) on {token:#x} could not be \
             read, so whether the vault holds more than the {most} PropAMM counts fills in is \
             unknown; run the check again"
        )),
        Some(balance) if balance > most => Some(format!(
            "vault {vault:#x} holds {balance} of {token:#x}, more than the {most} PropAMM \
             counts a block's fills in under size_charges, so every swap paying out that token \
             reverts; hold less of it in the vault, or remove size_charges"
        )),
        Some(_) => None,
    }
}

/// What a pair's row should say about funding, from a balance and a base fee that may each
/// have been unreadable: the runway to render, and one warning if there is anything to say.
///
/// The runway is `Some` exactly when both inputs were readable, so the column renders
/// `unknown` in precisely the cases where it is unknown. A failed balance read must never
/// render as "has no ETH": that is a definite, false statement whose remedy — top the key up
/// — changes nothing, because the key may be perfectly funded and only the RPC unreachable.
/// It is the mirror of the unreadable base fee that had to stop rendering as "unlimited".
pub fn runway_row(
    updater: Address,
    balance: Option<U256>,
    base_fee: Option<U256>,
    gas_limit: u64,
) -> (Option<u64>, Option<String>) {
    let Some(balance) = balance else {
        return (
            None,
            Some(format!(
                "could not read {updater:#x}'s balance, so its funding runway is unknown; \
                 this is not a claim that the key is empty"
            )),
        );
    };
    // `None` (rather than a computed value) when the base fee could not be read — the
    // report-level warning about that covers every pair at once, so no per-row line here.
    let runway = base_fee.map(|fee| runway_updates(balance, gas_limit, fee));
    let warning = match runway {
        Some(0) => Some(format!(
            "{updater:#x} has no ETH; its updates cannot pay base fee"
        )),
        Some(runway) if runway < LOW_RUNWAY => Some(format!(
            "{updater:#x} covers only ~{runway} updates at the current base fee"
        )),
        _ => None,
    };
    (runway, warning)
}

/// How many more updates this balance can pay for at this base fee. Truncates: a partial
/// update is not an update.
pub fn runway_updates(balance: U256, gas_limit: u64, base_fee: U256) -> u64 {
    // `checked_mul`, because U256's `*` panics on overflow and `base_fee` comes off the
    // wire. A base fee big enough to overflow this product is one no balance could cover,
    // so zero is the arithmetically correct answer rather than a fallback.
    let Some(per_update) = U256::from(gas_limit).checked_mul(base_fee) else {
        return 0;
    };
    if per_update.is_zero() {
        // A zero base fee (anvil with no fee market) buys unlimited updates.
        return u64::MAX;
    }
    let updates = balance / per_update;
    if updates > U256::from(u64::MAX) {
        u64::MAX
    } else {
        updates.as_u64()
    }
}

/// Width of the `breaker` column. Shared with the test in `breaker` that keeps `percent`'s
/// longest rendering inside it, so the two cannot drift apart: widening the column here
/// without the rendering, or the other way round, fails that test.
pub(crate) const BREAKER_COLUMN_WIDTH: usize = 11;

/// Width of the `window` column: `percent`'s own longest rendering (a sub-basis-point
/// threshold like `"0.00000010%"`) plus `@`, the widest legal block count
/// (`MAX_BREAKER_WINDOW_BLOCKS`, four digits) and its trailing `b` — `"0.00000010%@1000b"`
/// at 17. Pinned by the test below, mirroring how `BREAKER_COLUMN_WIDTH` pins `percent`
/// alone: widening the column here without the rendering, or the other way round, fails
/// that test.
pub(crate) const WINDOW_COLUMN_WIDTH: usize = 17;

pub struct Row {
    pub label: String,
    pub lane: U256,
    pub orientation: String,
    /// The pair's market as the file names it, `venue:symbol` (several, with weights, for an
    /// averaged mid), or `-` for a pair that streams none.
    pub stream: String,
    /// The pricing kind the pair's `[pairs.pricing]` names.
    pub pricing: String,
    /// The account this pair fills from, `target.vaultFor(token0, token1)`, or `None` when
    /// that could not be read. Vaults are per pair, which is the whole reason there is a
    /// column: a mis-set vault on one row of a multi-pair config is exactly the class of
    /// mistake `--check` exists to show before anything is published.
    pub vault: Option<Address>,
    /// This pair's `max_deviation` as a percentage, or `"-"` for a pair with no breaker.
    ///
    /// Reported because a typo'd or forgotten `max_deviation` on one row of a multi-pair
    /// config otherwise produces an unguarded pair that looks exactly like a guarded one.
    /// `--check` is the surface built to catch that class of mistake, and it was silent
    /// about the one setting whose whole justification is that an operator must never
    /// believe a pair is protected when it is not.
    pub breaker: String,
    /// This pair's windowed limit and its block count, or `"-"` for a pair without one.
    /// Reported for the same reason as `breaker`: an operator must never believe a pair is
    /// protected when it is not.
    pub window: String,
    /// The pair's registered guards, each as its kind and its factory's summary, or `"-"`.
    /// Shown as a column only when some pair has one, so a file with none renders as it
    /// always has.
    pub guards: String,
    pub key_env: String,
    pub updater: Option<Address>,
    pub authorized: Option<bool>,
    pub runway: Option<u64>,
    pub failures: Vec<String>,
    pub warnings: Vec<String>,
}

/// Width of the `guards` column, when it is shown.
const GUARDS_COLUMN_WIDTH: usize = 28;

/// `cap limit 2, dispersion 0.3%`, or `"-"` for a pair with no registered guard. The kind
/// table has already checked every stanza names a registered kind (`Kinds::check` runs
/// before the report), so a summary that cannot be made is a factory's own failure, shown
/// as such rather than hidden.
fn guards_cell(spec: &crate::config::PairSpec, kinds: &crate::kinds::Kinds, at: &str) -> String {
    if spec.guards.is_empty() {
        return "-".to_owned();
    }
    spec.guards
        .iter()
        .map(|stanza| {
            kinds
                .guard_summary(stanza, at)
                .unwrap_or_else(|_| format!("{} (summary failed)", stanza.kind))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `"20.00%@1000b"`, or `"-"` when this pair configures no window.
fn window_cell(breaker: Option<crate::breaker::BreakerConfig>) -> String {
    let Some(breaker) = breaker else {
        return "-".to_owned();
    };
    match (breaker.window_limit(), breaker.window) {
        (Some(limit), Some(window)) => format!("{limit}@{}b", window.blocks),
        _ => "-".to_owned(),
    }
}

pub struct Report {
    pub target: Address,
    /// `None` when the base fee could not be read, which makes every runway unknown
    /// rather than unlimited: a zero base fee and an unreadable one must not render the
    /// same way, since only one of them means every key is truly infinitely funded.
    pub base_fee: Option<U256>,
    /// Warnings about the report as a whole rather than one pair.
    pub warnings: Vec<String>,
    /// Failures of the report as a whole rather than one pair: they fail it with no pair.
    pub failures: Vec<String>,
    pub rows: Vec<Row>,
}

impl Report {
    /// Warnings do not fail the check; only failures do.
    pub fn ok(&self) -> bool {
        self.failures.is_empty() && self.rows.iter().all(|row| row.failures.is_empty())
    }

    /// Every failure, one line each, named by its pair (or `target`): what a refused reload
    /// tells the operator, so the reason is on the page rather than in a report only
    /// `--check` prints.
    pub fn failure_lines(&self) -> Vec<String> {
        self.failures
            .iter()
            .map(|failure| format!("target: {failure}"))
            .chain(self.rows.iter().flat_map(|row| {
                row.failures
                    .iter()
                    .map(move |failure| format!("{}: {failure}", row.label))
            }))
            .collect()
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "target    {:#x}", self.target);
        let _ = writeln!(
            out,
            "base fee  {}",
            self.base_fee
                .map_or_else(|| "unknown".to_owned(), |fee| format!("{fee} wei"))
        );
        for failure in &self.failures {
            let _ = writeln!(out, "FAIL: {failure}");
        }
        for warning in &self.warnings {
            let _ = writeln!(out, "warn: {warning}");
        }
        let _ = writeln!(out);
        // The `guards` column exists only when some pair has a registered guard, between
        // `window` and `updater`: a file with none renders byte for byte as it always has.
        let show_guards = self.rows.iter().any(|row| row.guards != "-");
        let guards_cell = |cell: &str| {
            if show_guards {
                format!(
                    "{:<g$} ",
                    truncate(cell, GUARDS_COLUMN_WIDTH),
                    g = GUARDS_COLUMN_WIDTH
                )
            } else {
                String::new()
            }
        };
        let _ = writeln!(
            out,
            "{:<16} {:<14} {:<11} {:<18} {:<15} {:<11} {:<w$} {:<v$} {}{:<11} {:<5} {:>9}  key_env",
            "pair",
            "lane",
            "orientation",
            "stream",
            "pricing",
            "vault",
            "breaker",
            "window",
            guards_cell("guards"),
            "updater",
            "auth",
            "runway",
            w = BREAKER_COLUMN_WIDTH,
            v = WINDOW_COLUMN_WIDTH
        );
        for row in &self.rows {
            let lane = format!("{:#x}", row.lane);
            // Short, like the vault, so the table fits a terminal. The one time the full
            // address is needed, a key the target has not authorized, the `addUpdater` hint
            // under the table prints it in full.
            let updater = row.updater.map_or_else(|| "-".to_owned(), short_address);
            let auth = match row.authorized {
                Some(true) => "yes".to_owned(),
                Some(false) => "NO".to_owned(),
                None => "-".to_owned(),
            };
            let runway = match row.runway {
                Some(u64::MAX) => "unlimited".to_owned(),
                Some(n) if n < LOW_RUNWAY => format!("{n} low"),
                Some(n) => n.to_string(),
                // Distinct from "unlimited": this pair's balance was read, but the base
                // fee to price it against was not, so runway could not be computed.
                None => "unknown".to_owned(),
            };
            let vault = row.vault.map_or_else(|| "-".to_owned(), short_address);
            let _ = writeln!(
                out,
                "{:<16} {:<14} {:<11} {:<18} {:<15} {:<11} {:<w$} {:<v$} {}{:<11} {:<5} {:>9}  {}",
                // Width is a minimum, not a maximum, so an over-long label would push every
                // later column out of line. Truncated rather than trusted: `lane_label`
                // keeps the fallback short, but an ERC-20 free to return any string is not
                // this table's to trust.
                truncate(&row.label, 16),
                // Lanes are 32 bytes; the leading digits identify one uniquely enough to
                // cross-check against a block explorer.
                &lane[..lane.len().min(14)],
                row.orientation,
                truncate(&row.stream, 18),
                truncate(&row.pricing, 15),
                vault,
                // Width is a minimum, so an over-long value would push every later column
                // out of line — the one thing a table read row-against-row must not do.
                // `percent` extends its precision for sub-basis-point thresholds and can
                // return up to `0.00000010%`, which is what the width above accommodates;
                // truncation is the backstop, as it is for `label`.
                truncate(&row.breaker, BREAKER_COLUMN_WIDTH),
                truncate(&row.window, WINDOW_COLUMN_WIDTH),
                guards_cell(&row.guards),
                updater,
                auth,
                runway,
                row.key_env,
                w = BREAKER_COLUMN_WIDTH,
                v = WINDOW_COLUMN_WIDTH,
            );
        }
        for row in &self.rows {
            for failure in &row.failures {
                let _ = writeln!(out, "\nFAIL {}: {failure}", row.label);
            }
            for warning in &row.warnings {
                let _ = writeln!(out, "warn {}: {warning}", row.label);
            }
        }
        out
    }
}

/// Clips a label to `width` so a table column stays a column. Rust's `{:<n}` is a minimum
/// width, so anything longer silently shifts every field after it.
fn truncate(label: &str, width: usize) -> String {
    // By chars, not bytes: an ERC-20 symbol is free to be non-ASCII, and slicing a byte
    // range mid-codepoint panics.
    if label.chars().count() <= width {
        return label.to_owned();
    }
    label
        .chars()
        .take(width.saturating_sub(1))
        .chain(['…'])
        .collect()
}

/// `0x1234…abcd`: the two ends of an address, enough to recognise it against a config and
/// not enough to paste. Eleven characters, the width of the `vault` column.
fn short_address(address: Address) -> String {
    let hex = format!("{address:#x}");
    format!("{}…{}", &hex[..6], &hex[hex.len() - 4..])
}

/// One row of `--check`'s second table: what a pair would publish right now.
pub struct PriceRow {
    pub label: String,
    /// True when the lane's sorted token order reverses the declared one, so the published
    /// mid is the reciprocal of the market's own quote and needs the extra line below it.
    pub invert: bool,
    /// What this pair would publish, or why it has none. A feed that never
    /// delivers is an `Err` and fails the check, because the run path aborts on the same
    /// condition — a `--check` that passes where the run refuses to start is the exact
    /// defect this table exists to catch.
    pub sample: Result<crate::pricing::PricerOutput, String>,
    /// A line printed under the row when the figures need qualifying: a volatile pair's
    /// delta is shown without its volatility terms, and this says so.
    pub note: Option<String>,
    /// What each venue delivered, for a pair averaging more than one: `binance:ETHUSDC`
    /// and its mid in lane orientation, or `None` for a venue that had not delivered when
    /// the row was taken. Empty for a single-source pair, whose venue is the row.
    pub venues: Vec<(String, Option<U256>)>,
    /// Why one of the pair's `[[pairs.guards]]` could not be built, when one could not.
    /// The run builds every guard before the lane quotes, so a guard that cannot be built
    /// is a run that refuses to start, and the check fails on it as it fails on a feed
    /// that never delivers.
    pub guard_error: Option<String>,
}

/// How to word an inverted pair's reciprocal, given a `base/quote` label.
fn reciprocal_direction(label: &str) -> String {
    match label.split_once('/') {
        Some((base, quote)) => format!("{quote} per {base}"),
        // The lane fallback, when preflight could not read the tokens' symbols.
        None => "in the market's own direction".to_owned(),
    }
}

/// Whether every pair produced a price. Feeds are part of the check, so this is part of
/// the exit code.
pub fn prices_ok(rows: &[PriceRow]) -> bool {
    rows.iter()
        .all(|row| row.sample.is_ok() && row.guard_error.is_none())
}

/// Renders `--check`'s second table.
///
/// The reciprocal line under an inverted pair earns its place: `0.000249876` is
/// unverifiable by eye and `≈ 4001.98 USDC per WETH` is instantly either right or
/// obviously wrong. Printing the human-familiar direction is what makes an inverted lane
/// auditable at all.
pub fn render_prices(rows: &[PriceRow], price_decimals: u32) -> String {
    use crate::feed::{format_scaled, reciprocal_scaled};

    let mut out = String::new();
    let _ = writeln!(out);
    let _ = writeln!(out, "{:<16} {:<28} delta", "pair", "mid");
    for row in rows {
        match &row.sample {
            Err(err) => {
                let _ = writeln!(out, "{:<16} no price: {err}", truncate(&row.label, 16));
            }
            Ok(quote) => {
                let _ = writeln!(
                    out,
                    "{:<16} {:<28} {}",
                    truncate(&row.label, 16),
                    format_scaled(quote.mid, price_decimals),
                    format_scaled(quote.delta, price_decimals),
                );
                if row.invert {
                    let reciprocal = reciprocal_scaled(quote.mid, price_decimals).map_or_else(
                        || "not computable from this mid".to_owned(),
                        |value| format_scaled(value, price_decimals),
                    );
                    let _ = writeln!(
                        out,
                        "{:<16} ≈ {reciprocal} {}",
                        "",
                        reciprocal_direction(&row.label)
                    );
                }
                if let Some(table) = &quote.size_charges {
                    let _ = writeln!(out, "{:<16} size charges {}", "", table.describe());
                }
                if let Some(note) = &row.note {
                    let _ = writeln!(out, "{:<16} {note}", "");
                }
            }
        }
        // A guard the run could not build, under the row whichever way the price went:
        // the check fails on it, and the operator reads why beside the pair.
        if let Some(err) = &row.guard_error {
            let _ = writeln!(out, "{:<16} guards: {err}", "");
        }
        // Under the row either way: a venue that never delivered is worth seeing beside a
        // row that has no price at all, since it is likely the reason.
        for (venue, mid) in &row.venues {
            let mid = mid.map_or_else(
                || "no price".to_owned(),
                |mid| format_scaled(mid, price_decimals),
            );
            let _ = writeln!(out, "{:<16}   {venue}: {mid}", "");
        }
    }
    out
}

use crate::{
    call_view,
    config::{Config, resolve_keys},
    decode_return_data,
    pricing::CallOutcome,
    rpc::call_view_outcome,
};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_rpc::{
    clients::eth::EthClient,
    types::block_identifier::{BlockIdentifier, BlockTag},
};
use eyre::Result;

const IS_UPDATER_SIG: &str = "isUpdater(address)";
const PAIR_VAULTS_SIG: &str = "pairVaults(uint256)";
const RETAIL_SIGNERS_SIG: &str = "retailSigners(address)";
const FILLS_SIG: &str = "fills(address,address)";
const UNSUPPORTED_UPDATE_FLAGS_SIG: &str = "UnsupportedUpdateFlags(uint256)";

fn unsupported_update_flags_selector() -> [u8; 4] {
    let hash = ethrex_common::utils::keccak(UNSUPPORTED_UPDATE_FLAGS_SIG.as_bytes());
    [hash.0[0], hash.0[1], hash.0[2], hash.0[3]]
}

/// Calldata for a simulated `update` probing `FLAG_ASYM_TABLE` at `block`: two distinct one-row
/// tables for `lane` with `maxTs = u64::MAX`, delta 0 and mid 1.
fn asym_table_probe_calldata(lane: U256, block: u64) -> Result<Vec<u8>> {
    let side0 = crate::size_table::SizeTable::parse("rest:0")?;
    let side1 = crate::size_table::SizeTable::parse("rest:1")?;
    let table = crate::size_table::SizeCharges::by_side(&side0, &side1)?;
    let quote =
        crate::pricing::PricerOutput::new(U256::zero(), U256::one()).with_size_charges(table);
    let params = crate::update::UpdateParams {
        target: Address::zero(),
        lane,
        chain_id: 0,
        retail_delta: None,
    };
    let stamp = crate::update::UpdateStamp {
        block,
        ts: u64::MAX,
        parent_base_fee: 0,
    };
    crate::update::update_calldata(&params, &stamp, (quote, None), None)
}
const ERC20_SYMBOL_SIG: &str = "symbol()";
const BALANCE_OF_SIG: &str = "balanceOf(address)";

/// What asking a token for its `symbol()` came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SymbolRead {
    Read(String),
    /// The token answered, and not with a symbol: the call reverted, or what came back
    /// does not decode as one, or is empty.
    Unreadable,
    /// Nothing answered: the call failed, both times it was made. Says nothing of the token.
    Failed,
}

impl SymbolRead {
    pub(crate) fn symbol(&self) -> Option<&str> {
        match self {
            SymbolRead::Read(symbol) => Some(symbol),
            SymbolRead::Unreadable | SymbolRead::Failed => None,
        }
    }
}

/// Asks a token for its `symbol()`, telling a token that has none we can read from a call
/// that never got an answer. Made a second time when the first fails: one read that timed
/// out should not fail a pair's check, or refuse a reload.
pub(crate) async fn read_symbol(client: &EthClient, token: Address) -> SymbolRead {
    let Ok(calldata) = encode_calldata(ERC20_SYMBOL_SIG, &[]) else {
        return SymbolRead::Unreadable;
    };
    let mut answer = call_view_outcome(client, token, calldata.clone()).await;
    if answer.is_err() {
        answer = call_view_outcome(client, token, calldata).await;
    }
    match answer {
        Ok(CallOutcome::Returned(ret)) => {
            symbol_from(&ret).map_or(SymbolRead::Unreadable, SymbolRead::Read)
        }
        Ok(CallOutcome::Reverted(_)) => SymbolRead::Unreadable,
        Err(_) => SymbolRead::Failed,
    }
}

/// Reads an ERC-20 `symbol()`, or `None` when there is none to show: for a caller that
/// only wants a name to print. See [`read_symbol`] for one that has to know why.
pub(crate) async fn token_symbol(client: &EthClient, token: Address) -> Option<String> {
    match read_symbol(client, token).await {
        SymbolRead::Read(symbol) => Some(symbol),
        SymbolRead::Unreadable | SymbolRead::Failed => None,
    }
}

/// The symbol in a `symbol()` answer, or `None` when the token does not implement it in a
/// form we can decode.
///
/// Decoded as `bytes`, not `string`: ethrex's `decode_calldata` has no `string` type —
/// `DataType::parse` accepts address/bool/bytes/bytesN/uint*/int*/arrays/tuples and errors
/// with "unknown type string" on anything else. A dynamic `string` and `bytes` share an
/// identical ABI encoding, so decoding as `bytes` and converting is exact, not a hack.
/// A few pre-ERC-20-standard tokens return a fixed `bytes32` symbol instead, hence the
/// second attempt.
fn symbol_from(ret: &[u8]) -> Option<String> {
    let bytes = match decode_return_data("r(bytes)", ret).ok().as_deref() {
        Some([Value::Bytes(bytes)]) => bytes.to_vec(),
        // Legacy tokens (e.g. MKR-era) return bytes32, zero-padded on the right.
        _ => match decode_return_data("r(bytes32)", ret).ok().as_deref() {
            Some([Value::FixedBytes(bytes)]) => bytes.to_vec(),
            _ => return None,
        },
    };
    let symbol = String::from_utf8(bytes).ok()?;
    let symbol = symbol.trim_end_matches('\0').to_owned();
    (!symbol.is_empty()).then_some(symbol)
}

/// Builds the report. Every check is recorded on its pair's row rather than aborting, so
/// a half-configured deployment still produces a full, actionable report. `target_kind` is
/// what [`read_target_kind`] said at boot.
pub async fn build_report(
    client: &EthClient,
    config: &Config,
    lookup: impl Fn(&str) -> Option<String>,
    kinds: &crate::kinds::Kinds,
    target_kind: TargetKind,
) -> Result<Report> {
    let signers = resolve_keys(config, lookup);
    let mut warnings = Vec::new();

    // The parent block's own base fee, not `eth_gasPrice`: the latter adds a priority-tip
    // suggestion, and these updates pay no priority fee (`sign_update_tx` sets it to zero),
    // so pricing the runway against it would understate every pair's by the tip and print a
    // "base fee" no block ever had.
    //
    // A failed read must not default to a reassuring value: a zero base fee reads as
    // unlimited runway, so an RPC failure here must surface as "unknown", never as
    // "every key is infinitely funded".
    // Every read here is bounded by `RPC_TIMEOUT`, as `call_view`'s are: a reload runs this,
    // and an RPC that accepts and never answers would otherwise hold it, and the config
    // lock it holds, for ever.
    let latest_block =
        crate::bounded(client.get_block_by_number(BlockIdentifier::Tag(BlockTag::Latest), false))
            .await
            .ok();
    let latest_block_number = latest_block.as_ref().map(|block| block.header.number);
    let base_fee = latest_block
        .as_ref()
        .and_then(|block| block.header.base_fee_per_gas)
        .map(U256::from);
    if base_fee.is_none() {
        warnings.push(
            "could not read the latest block's base fee, so funding runway is unknown for \
             every pair; a zero base fee would have rendered as unlimited, which is why this \
             is reported rather than assumed"
                .to_owned(),
        );
    }

    // Updates go to the target, so it must be a contract: anything else fails the report,
    // with no pair needed. Why is reported, so "not a contract" is never confused with "the
    // RPC failed" or with the EIP-7702 case, where the target has code and still is not a
    // contract; see `target_failure`.
    let failures: Vec<String> = target_failure(config.target, target_kind)
        .into_iter()
        .collect();
    // Only a target that is definitely not a contract skips them: one whose code could not
    // be read has its pairs checked there all the same, so the report names every problem.
    let check_target = matches!(target_kind, TargetKind::Contract | TargetKind::Unknown);

    // `symbol()` is read per pair, and pairs share tokens — all three in the example config
    // quote against USDC, so an uncached read fetches the same answer three times. Memoised
    // across the whole report, including a token that has no readable symbol or could not
    // be asked, so a missing one is not retried per pair either.
    let mut symbols: HashMap<Address, SymbolRead> = HashMap::new();

    let mut rows = Vec::with_capacity(config.pairs.len());
    for (spec, signer) in config.pairs.iter().zip(signers) {
        let (base, quote) = spec.declared_base_quote();
        for token in [base, quote] {
            // Entry API rather than contains_key-then-insert: one lookup, and it keeps the
            // await inside the vacant branch so a cached token costs no work at all.
            if let std::collections::hash_map::Entry::Vacant(slot) = symbols.entry(token) {
                slot.insert(read_symbol(client, token).await);
            }
        }
        let base_symbol = symbols[&base].symbol().map(str::to_owned);
        let quote_symbol = symbols[&quote].symbol().map(str::to_owned);
        let symbol_read_failed =
            symbols[&base] == SymbolRead::Failed || symbols[&quote] == SymbolRead::Failed;
        let label = match (&base_symbol, &quote_symbol) {
            (Some(b), Some(q)) => format!("{b}/{q}"),
            _ => crate::config::lane_label(spec.lane),
        };
        let orientation = if spec.invert { "inverted" } else { "direct" }.to_owned();
        let stream = spec
            .feeds
            .as_ref()
            .map_or_else(|| "-".to_owned(), |feeds| feeds.describe());

        let mut row = Row {
            label: label.clone(),
            lane: spec.lane,
            orientation,
            stream: stream.clone(),
            pricing: spec.pricing.kind.clone(),
            vault: None,
            breaker: spec
                .breaker
                .and_then(|breaker| breaker.tick_limit())
                .unwrap_or_else(|| "-".to_owned()),
            window: window_cell(spec.breaker),
            guards: guards_cell(spec, kinds, &label),
            key_env: spec.key_env.clone(),
            updater: None,
            authorized: None,
            runway: None,
            failures: Vec::new(),
            warnings: Vec::new(),
        };

        // Whether this pair can publish `FLAG_ASYM_TABLE`: either the file sets a table per
        // side, or its pricing kind can compute one. Only those pairs pin `isUpdater`, `fills`
        // and the `update` probe to `latest_block_number`, so pairs without the probe keep
        // reading `latest` untouched.
        let needs_asym = spec.size_table.as_ref().is_some_and(|table| {
            table.asymmetric() || kinds.computes_size_charges(&spec.pricing.kind)
        });
        let probe_block = needs_asym
            .then_some(latest_block_number)
            .flatten()
            .map(BlockIdentifier::Number);

        match signer {
            Err(err) => row.failures.push(format!("{err:#}")),
            Ok(signer) => {
                let updater = signer.address();
                row.updater = Some(updater);

                let calldata = encode_calldata(IS_UPDATER_SIG, &[Value::Address(updater)])?;
                // Concurrently: the authorization answer and the balance are independent
                // reads, so paying their latency one after the other is pure waste on a
                // remote endpoint.
                //
                // An answer that is not a clean bool is as good as a call failure: whatever
                // answered did not confirm authorization. Kept distinct from a confirmed
                // "no" — see `authorization_failure`.
                let (answer, balance) = tokio::join!(
                    call_view(client, config.target, calldata, None, probe_block.clone()),
                    crate::bounded(
                        client.get_balance(updater, BlockIdentifier::Tag(BlockTag::Latest))
                    ),
                );
                row.authorized = clean_bool(answer.ok().as_deref());
                row.failures.extend(authorization_failure(
                    config.target,
                    updater,
                    row.authorized,
                ));

                let (runway, warning) = runway_row(
                    updater,
                    balance.ok(),
                    base_fee,
                    crate::update::update_gas_limit(
                        spec.size_table.as_ref(),
                        spec.retail_delta.is_some(),
                    ),
                );
                row.runway = runway;
                row.warnings.extend(warning);
            }
        }

        let (failures, warnings) = symbol_verdicts(
            spec,
            base_symbol.as_deref(),
            quote_symbol.as_deref(),
            symbol_read_failed,
        );
        row.failures.extend(failures);
        row.warnings.extend(warnings);

        // Both checks below can fail to run against a target that *is* a contract — an RPC
        // blip, a response that does not decode. A check that did not run is not a check
        // that passed, so each such path warns rather than leaving the row looking clean.
        if check_target {
            // One read answers both questions: pairVaults(lane) is the account this lane fills
            // from, and a pair is registered exactly when that is nonzero. It is the same slot
            // the pusher's `vaultFor` read resolves on the run path.
            let calldata = encode_calldata(PAIR_VAULTS_SIG, &[Value::Uint(spec.lane)])?;
            let answer = call_view(client, config.target, calldata, None, None)
                .await
                .ok();
            if spec.size_table.is_some() {
                // Any vault and token answer: the probe asks only whether the getter exists.
                // Pinned to the same block as `isUpdater` and the `update` probe below when
                // `needs_asym`, so an upgrade or authorization change between reads cannot mix
                // answers from different blocks.
                let zero = Value::Address(Address::zero());
                let calldata = encode_calldata(FILLS_SIG, &[zero.clone(), zero])?;
                let fills = call_view(client, config.target, calldata, None, probe_block)
                    .await
                    .ok();
                let answered = fills_answered(fills.as_deref());
                row.failures
                    .extend(size_table_failure(config.target, answered));
                // `fills` alone cannot tell a single-table PropAMM from one that also reads
                // `FLAG_ASYM_TABLE`. Probed only when this pair can actually publish that flag
                // and once `fills` answered and the updater is authorized, so an unauthorized
                // `from` cannot mask its auth failure as a flags error.
                if needs_asym
                    && answered
                    && row.authorized == Some(true)
                    && let Some(updater) = row.updater
                {
                    let probe = match latest_block_number {
                        Some(block) => {
                            let calldata = asym_table_probe_calldata(spec.lane, block)?;
                            crate::rpc::call_as_at(
                                client,
                                updater,
                                config.target,
                                calldata,
                                BlockIdentifier::Number(block),
                            )
                            .await
                            .map_err(|err| format!("{err:#}"))
                        }
                        None => Err("the latest block could not be read".to_owned()),
                    };
                    row.failures.extend(asym_table_failure(
                        config.target,
                        probe.as_ref().map_err(String::as_str),
                    ));
                }
            }
            // A PropAMM without retail flow refuses every update that carries a retail delta. Only
            // one with retail flow has `retailSigners`, so any clean answer means it is supported.
            if spec.retail_delta.is_some() {
                let calldata =
                    encode_calldata(RETAIL_SIGNERS_SIG, &[Value::Address(Address::zero())])?;
                let answer = call_view(client, config.target, calldata, None, None)
                    .await
                    .ok();
                if clean_bool(answer.as_deref()).is_none() {
                    row.failures.push(format!(
                        "this pair sets retail_delta, and retailSigners(0x0) on {:#x} did not \
                         answer: either the PropAMM does not price retail flow, and would refuse \
                         every update published with a retail delta (upgrade it, or remove \
                         retail_delta), or the call itself failed",
                        config.target
                    ));
                }
            }
            match check_registered_pair(answer.as_deref()) {
                RegisteredPair::Registered(vault) => {
                    row.vault = Some(vault);
                    // Both sides of the pair at once: two independent balanceOf reads.
                    let calldata = encode_calldata(BALANCE_OF_SIG, &[Value::Address(vault)])?;
                    let (token0_balance, token1_balance) = tokio::join!(
                        call_view(client, spec.tokens.0, calldata.clone(), None, None),
                        call_view(client, spec.tokens.1, calldata.clone(), None, None),
                    );
                    for (token, answer) in [
                        (spec.tokens.0, token0_balance),
                        (spec.tokens.1, token1_balance),
                    ] {
                        let balance = match decode_one("r(uint256)", answer.ok().as_deref()) {
                            Some(Value::Uint(balance)) => Some(balance),
                            _ => None,
                        };
                        match balance {
                            Some(balance) if balance.is_zero() => row.warnings.push(format!(
                                "vault {vault:#x} holds none of {token:#x}; swaps on this \
                                 pair revert with EmptyVault"
                            )),
                            Some(_) => {}
                            None => row.warnings.push(format!(
                                "could not read balanceOf({vault:#x}) on {token:#x}, so the \
                                 vault-balance check did not run for that token"
                            )),
                        }
                        row.failures.extend(size_table_vault_failure(
                            vault,
                            token,
                            balance,
                            spec.size_table.is_some(),
                        ));
                    }
                }
                RegisteredPair::NotRegistered => row.failures.push(format!(
                    "lane {:#x} is not a registered pair on {:#x}; the target would never \
                     read it",
                    spec.lane, config.target
                )),
                RegisteredPair::Unreadable => {
                    row.warnings.push(format!(
                        "could not read pairVaults({:#x}) on {:#x}, so the registered-pair and \
                         vault-balance checks did not run for this pair",
                        spec.lane, config.target
                    ));
                    if spec.size_table.is_some() {
                        row.failures.push(format!(
                            "this pair sets size_charges, and pairVaults({:#x}) could not be \
                             read, so whether its vault holds more than PropAMM counts fills \
                             in is unknown; run the check again",
                            spec.lane
                        ));
                    }
                }
            }
        }

        rows.push(row);
    }

    // After every row exists, because the check is about two rows at once.
    for (index, failure) in duplicate_updater_failures(&rows) {
        rows[index].failures.push(failure);
    }

    Ok(Report {
        target: config.target,
        base_fee,
        warnings,
        failures,
        rows,
    })
}

/// What a pair's on-chain symbols say about it, as `(failures, warnings)`: the band warning,
/// and every source's stream/token cross-check. Separated from `build_report`, like
/// `check_symbol`, so every branch is testable without a chain. `symbol_read_failed` is
/// whether a symbol is missing because the call for it failed, rather than because the token
/// has none to read: [`unreadable_symbols`] words the two apart.
pub(crate) fn symbol_verdicts(
    spec: &crate::config::PairSpec,
    base_symbol: Option<&str>,
    quote_symbol: Option<&str>,
    symbol_read_failed: bool,
) -> (Vec<String>, Vec<String>) {
    let mut failures = Vec::new();
    let mut warnings: Vec<String> = band_warning(spec).into_iter().collect();

    // A venue symbol is the one hand-written field that can be catastrophically wrong:
    // publishing BTC's price on the WETH lane is arbitraged within a block. Every source is
    // checked, since one wrong venue in an average is still a wrong price. The decision
    // itself lives in `check_symbol`, tested independently of the chain.
    if let Some(feeds) = &spec.feeds {
        let mut unreadable = false;
        for source in &feeds.sources {
            match check_symbol(
                source.venue,
                &source.symbol,
                base_symbol,
                quote_symbol,
                spec.allow_symbol_mismatch,
            ) {
                SymbolCheck::Match | SymbolCheck::MismatchAllowed { .. } => {}
                // Refused unless the pair opted in, and then still said.
                SymbolCheck::StandIn { quoted_in } => match stand_in_failure(
                    source.venue,
                    &source.symbol,
                    &quoted_in,
                    quote_symbol,
                    spec.allow_symbol_mismatch,
                ) {
                    Some(failure) => failures.push(failure),
                    None => warnings.push(format!(
                        "{} stream {:?} is quoted in {quoted_in}, not {}; averaged as if they \
                         were at par",
                        source.venue,
                        source.symbol,
                        quote_symbol.unwrap_or("the quote token")
                    )),
                },
                SymbolCheck::Mismatch { expected } => {
                    // `check_symbol` only returns `Mismatch` when both symbols were read.
                    let b = base_symbol.expect("Mismatch implies both symbols were read");
                    let q = quote_symbol.expect("Mismatch implies both symbols were read");
                    failures.push(format!(
                        "{} stream {:?} does not match the declared pair {b}/{q}, which reads \
                         {expected:?} there; set allow_symbol_mismatch = true if this is \
                         deliberate",
                        source.venue, source.symbol
                    ));
                }
                SymbolCheck::Unreadable => unreadable = true,
            }
        }
        // The cross-check is the guard against publishing one asset's price on another's
        // lane, so a pair it could not run for does not pass on a warning: it fails unless
        // the pair opted out. Once per pair, not per source: the symbols are the pair's.
        if unreadable {
            match unreadable_symbols(symbol_read_failed, spec.allow_symbol_mismatch) {
                Ok(warning) => warnings.push(warning),
                Err(failure) => failures.push(failure),
            }
        }
    }
    (failures, warnings)
}

/// Why a source quoted in another dollar cannot run, if it cannot. The composite averages
/// sources without converting them, so a USD or USDT market on a USDC pair is averaged as if
/// the two were at par, and through a depeg of either the pair publishes the wrong price.
/// `allow_symbol_mismatch` is the pair's way to say it averages them at par
/// knowingly; `build_report` then keeps the at-par warning.
pub(crate) fn stand_in_failure(
    venue: crate::venue::VenueId,
    stream: &str,
    quoted_in: &str,
    quote_symbol: Option<&str>,
    allow_mismatch: bool,
) -> Option<String> {
    if allow_mismatch {
        return None;
    }
    let quote = quote_symbol.unwrap_or("the quote token");
    Some(format!(
        "{venue} stream {stream:?} is quoted in {quoted_in}, not {quote}, and the average does \
         not convert it: through a depeg of either it publishes the wrong price. Use a {quote} \
         market, or set allow_symbol_mismatch = true to average it at par knowingly"
    ))
}

/// The warning a pair with no `min_mid`/`max_mid` earns, if it earns one. Carried over from
/// the single-pair CLI's --min-mid/--max-mid note: bounds are optional, so a pair without
/// them is the default and would otherwise be invisible. A pair with a market earns it, and
/// so does a kind with no market, which is bounded by less: only `delta < 1` and a nonzero
/// mid stand between its output and the chain. So does a `fixed` mid with no market, banded
/// or not, which only an `unguarded` stanza can run: nothing compares it with
/// a market, and the band can only compare the constant with itself.
fn band_warning(spec: &crate::config::PairSpec) -> Option<String> {
    if spec.feeds.is_none() && spec.pricing.kind == "fixed" {
        return Some(
            "pricing `fixed` is unguarded: it publishes the same mid whatever the market does, \
             and this pair streams no market, so nothing compares its price with one. For a real \
             pair, give it a symbol: it then stops quoting whenever the market leaves its quote"
                .to_owned(),
        );
    }
    if !spec.band.is_unset() {
        return None;
    }
    match (&spec.feeds, spec.pricing.kind.as_str()) {
        (None, kind) => Some(format!(
            "no min_mid/max_mid set, and pricing `{kind}` has no market to be checked against, \
             so nothing bounds this pair's published mid but a nonzero value; whatever the \
             pricer computes goes on chain as-is"
        )),
        (Some(_), _) => Some(
            "no min_mid/max_mid set, so nothing bounds this pair's published mid; a corrupt \
             feed would go on chain as-is and the first fill would price against it"
                .to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::UPDATE_GAS_LIMIT;

    /// A pair with no `min_mid`/`max_mid` says so when something could push its mid
    /// anywhere: a feed, or a custom pricer, which nothing but `delta < 1` and a nonzero
    /// mid bounds (the core never compares a mid with the market, even when there is one).
    /// A pair with a band does not, unless its mid is `fixed` and it streams nothing: a band
    /// around a constant bounds nothing, and nothing compares that constant with a market.
    #[test]
    fn a_pair_nothing_bounds_is_warned_about() {
        let spec = |text: &str| {
            crate::config::parse_config(text, 18)
                .unwrap()
                .pairs
                .remove(0)
        };
        let custom = crate::config::tests_support::CUSTOM;
        let no_market = custom.replace("symbol  = \"ETHUSDC\"\n", "");
        assert!(!no_market.contains("symbol"), "{no_market}");
        let banded = no_market.replace("key_env", "min_mid = \"1000\"\nkey_env");

        let feed = band_warning(&spec(custom)).expect("a custom pricer over a feed");
        assert!(feed.contains("min_mid/max_mid"), "{feed}");
        let alone = band_warning(&spec(&no_market)).expect("a custom pricer with no market");
        assert!(
            alone.contains("min_mid/max_mid") && alone.contains("skewed"),
            "{alone}"
        );
        assert_eq!(band_warning(&spec(&banded)), None);

        let fixed = band_warning(&stable_pair(BAND, FIXED))
            .expect("a fixed mid with no market, banded or not");
        assert!(fixed.contains("no market"), "{fixed}");
        let streamed = format!("{STREAM}{BAND}");
        assert_eq!(band_warning(&stable_pair(&streamed, FIXED)), None);
    }

    /// One USDC/USDT pair priced by `pricing`, with `lines` added to its stanza.
    fn stable_pair(lines: &str, pricing: &str) -> crate::config::PairSpec {
        let text = format!(
            "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n\
             [[pairs]]\n\
             tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
             \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
             key_env = \"UPDATER_KEY_USDC_USDT\"\n\
             {lines}\
             pricing = {pricing}\n\
             [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
        );
        crate::config::parse_config(&text, 18)
            .unwrap()
            .pairs
            .remove(0)
    }

    /// The old deploy template's stable pair: 1.0001, 2 bp.
    const FIXED: &str = r#"{ kind = "fixed", mid = "1.0001", delta = "0.0002" }"#;
    const STREAM: &str = "symbol = \"USDCUSDT\"\n";
    const BAND: &str = "min_mid = \"0.995\"\nmax_mid = \"1.005\"\n";

    /// A WETH/USDC pair streaming Coinbase's ETH-USD, a market in another dollar, with
    /// `extra` added to its stanza.
    fn weth_usdc_from_usd(extra: &str) -> crate::config::PairSpec {
        let text = crate::config::tests_support::CUSTOM.replace(
            "symbol  = \"ETHUSDC\"\n",
            &format!("sources = [{{ venue = \"coinbase\", symbol = \"ETH-USD\" }}]\n{extra}"),
        );
        crate::config::parse_config(&text, 18)
            .unwrap()
            .pairs
            .remove(0)
    }

    /// A pair that opts in to averaging a market in another dollar passes, and is still told
    /// that it is averaged at par; one that does not fails.
    #[test]
    fn a_stand_in_the_pair_allows_is_still_reported_as_averaged_at_par() {
        let (failures, _) =
            symbol_verdicts(&weth_usdc_from_usd(""), Some("WETH"), Some("USDC"), false);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].contains("allow_symbol_mismatch"),
            "{failures:?}"
        );

        let allowed = weth_usdc_from_usd("allow_symbol_mismatch = true\n");
        let (failures, warnings) = symbol_verdicts(&allowed, Some("WETH"), Some("USDC"), false);
        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("averaged as if they were at par")),
            "{warnings:?}"
        );
    }

    /// A check that did not run is not a check that passed: a pair whose symbols could not be
    /// read fails, and one that opted out is still told its stream/token cross-check did not
    /// run.
    #[test]
    fn an_unread_symbol_says_the_cross_check_did_not_run() {
        let feed = r#"{ kind = "feed" }"#;
        let streamed = stable_pair(STREAM, feed);
        let (failures, _) = symbol_verdicts(&streamed, None, Some("USDT"), false);
        assert!(
            failures.iter().any(|f| f.contains("nothing checked")),
            "{failures:?}"
        );

        let opted_out = format!("{STREAM}allow_symbol_mismatch = true\n");
        let (failures, warnings) =
            symbol_verdicts(&stable_pair(&opted_out, feed), None, Some("USDT"), false);
        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("stream/token cross-check did not run")),
            "{warnings:?}"
        );
    }

    /// The template every compose deployment starts from passes preflight's pair verdicts:
    /// its stable pair streams USDCUSDT inside a [0.995, 1.005] band.
    #[test]
    fn the_deploy_example_passes_preflights_pair_verdicts() {
        let template = include_str!("../../deploy/config.example.toml").replace(
            "target = \"0x0000000000000000000000000000000000000000\"",
            "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"",
        );
        let config = crate::config::parse_config(&template, 18).expect("the template parses");
        let symbol = |token: Address| match format!("{token:#x}").as_str() {
            "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2" => "WETH",
            "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48" => "USDC",
            "0xdac17f958d2ee523a2206206994597c13d831ec7" => "USDT",
            other => panic!("unexpected token {other}"),
        };
        for spec in &config.pairs {
            // `tokens` is address-sorted; the cross-check reads them as declared, base first.
            let (a, b) = spec.tokens;
            let (base, quote) = if spec.invert { (b, a) } else { (a, b) };
            let (failures, _) =
                symbol_verdicts(spec, Some(symbol(base)), Some(symbol(quote)), false);
            assert!(failures.is_empty(), "{failures:?}");
        }
        let stable = config
            .pairs
            .iter()
            .find(|spec| symbol(spec.tokens.1) == "USDT")
            .expect("the template keeps a USDC/USDT pair");
        let feeds = stable.feeds.as_ref().expect("it streams");
        assert_eq!(feeds.sources[0].symbol, "USDCUSDT");
        let at = |text: &str| crate::feed::parse_decimal_scaled(text, 18).unwrap();
        assert_eq!(stable.band.min, Some(at("0.995")));
        assert_eq!(stable.band.max, Some(at("1.005")));
    }

    /// Builds the cell the way `rows` does, from a threshold and a block count. Named
    /// `cell` rather than `window_cell` so it cannot shadow the function under test.
    fn cell(window: Option<((&str, u32), u64)>) -> String {
        let breaker = window.map(
            |((fraction, decimals), blocks)| crate::breaker::BreakerConfig {
                threshold_scaled: None,
                window: Some(crate::breaker::WindowConfig {
                    threshold_scaled: crate::feed::parse_decimal_scaled(fraction, decimals)
                        .unwrap(),
                    blocks,
                    span: std::time::Duration::from_secs(blocks * crate::update::BLOCK_TIME_SECS),
                }),
                decimals,
            },
        );
        super::window_cell(breaker)
    }

    /// A configured window is reported, and a pair without one reads as unarmed rather
    /// than as blank — the same reason the `breaker` column exists at all.
    #[test]
    fn the_window_column_reports_both_halves_of_the_setting() {
        let armed = cell(Some((("0.20", 6), 1000)));
        assert_eq!(armed, "20.00%@1000b");
        assert!(
            armed.len() <= WINDOW_COLUMN_WIDTH,
            "{armed} overflows its column"
        );
        assert_eq!(cell(None), "-");
    }

    /// Mirrors `percent_never_exceeds_the_width_the_check_table_reserves` in `breaker.rs`
    /// for this column: `window_cell` appends `@<blocks>b` to `percent`'s own longest
    /// rendering, and `MAX_BREAKER_WINDOW_BLOCKS` caps the block count at four digits, so
    /// the longest legal cell is `percent`'s widest string plus up to six more characters.
    #[test]
    fn window_cell_never_exceeds_the_width_the_check_table_reserves() {
        // The block count comes from the cap, not a literal: raising
        // `MAX_BREAKER_WINDOW_BLOCKS` to five digits must fail this test rather than
        // silently truncate the column again.
        let blocks = crate::config::MAX_BREAKER_WINDOW_BLOCKS;
        let widest = cell(Some((("0.000000001", 9), blocks)));
        assert_eq!(widest, format!("0.00000010%@{blocks}b"));
        assert!(
            widest.len() <= WINDOW_COLUMN_WIDTH,
            "{widest} is {} chars, wider than the column reserves",
            widest.len()
        );
    }

    #[test]
    fn aliases_wrapped_tokens_to_their_binance_asset() {
        assert_eq!(crate::venues::unwrap_alias("WETH"), "ETH");
        assert_eq!(crate::venues::unwrap_alias("WBTC"), "BTC");
        // Unknown symbols compare literally.
        assert_eq!(crate::venues::unwrap_alias("USDC"), "USDC");
        assert_eq!(crate::venues::unwrap_alias("PEPE"), "PEPE");
    }

    #[test]
    fn expected_symbol_follows_the_declared_order() {
        // A pair declared WETH/USDC reads ETHUSDC, never USDCETH: order is what makes a
        // transposed tokens array detectable.
        assert_eq!(
            crate::venue::VenueId::Binance.expected_symbol("WETH", "USDC"),
            "ETHUSDC"
        );
        assert_eq!(
            crate::venue::VenueId::Binance.expected_symbol("USDC", "WETH"),
            "USDCETH"
        );
        assert_eq!(
            crate::venue::VenueId::Binance.expected_symbol("WBTC", "USDC"),
            "BTCUSDC"
        );
        assert_eq!(
            crate::venue::VenueId::Binance.expected_symbol("USDC", "USDT"),
            "USDCUSDT"
        );
    }

    #[test]
    fn check_symbol_matches_every_real_pair() {
        assert_eq!(
            check_symbol(
                crate::venue::VenueId::Binance,
                "ETHUSDC",
                Some("WETH"),
                Some("USDC"),
                false
            ),
            SymbolCheck::Match
        );
        assert_eq!(
            check_symbol(
                crate::venue::VenueId::Binance,
                "BTCUSDC",
                Some("WBTC"),
                Some("USDC"),
                false
            ),
            SymbolCheck::Match
        );
        assert_eq!(
            check_symbol(
                crate::venue::VenueId::Binance,
                "USDCUSDT",
                Some("USDC"),
                Some("USDT"),
                false
            ),
            SymbolCheck::Match
        );
    }

    /// A lowercase symbol is the canonical Binance *stream* name, and `spawn_feed`
    /// lowercases whatever it is given to build the URL — so a lowercase config entry
    /// streams prices perfectly. Comparing case-sensitively made that config a hard
    /// preflight failure that refused to start the run, and told the operator to set
    /// `allow_symbol_mismatch = true` on a pair that does not mismatch.
    #[test]
    fn check_symbol_ignores_case_because_the_feed_does() {
        for stream in ["ETHUSDC", "ethusdc", "EthUsdc"] {
            assert_eq!(
                check_symbol(
                    crate::venue::VenueId::Binance,
                    stream,
                    Some("WETH"),
                    Some("USDC"),
                    false
                ),
                SymbolCheck::Match,
                "{stream} is the same market as ETHUSDC"
            );
        }
        // Case tolerance must not extend to a genuinely different asset.
        assert_eq!(
            check_symbol(
                crate::venue::VenueId::Binance,
                "btcusdc",
                Some("WETH"),
                Some("USDC"),
                false
            ),
            SymbolCheck::Mismatch {
                expected: "ETHUSDC".to_owned()
            }
        );
    }

    /// A target that is not a contract, or whose code could not be read, fails the report,
    /// and says which it is: a codeless address, a delegated EOA, and an RPC that failed are
    /// different remedies.
    #[test]
    fn every_target_that_is_not_a_contract_fails_and_says_why() {
        let target = Address::from_low_u64_be(0xbeef);
        assert_eq!(target_failure(target, TargetKind::Contract), None);

        let eoa = target_failure(target, TargetKind::Eoa).expect("a codeless target fails");
        assert!(eoa.contains("no code"), "unexpected wording: {eoa}");

        // The three reasons must stay distinguishable: different causes, and only one of
        // them ("the RPC failed") leaves the target possibly fine.
        let unknown = target_failure(target, TargetKind::Unknown).expect("an unread target fails");
        let delegated =
            target_failure(target, TargetKind::DelegatedEoa).expect("a delegated EOA fails");
        for failure in [&eoa, &delegated] {
            assert!(
                failure.contains("skipped") && failure.contains(&format!("{target:#x}")),
                "every failure must name the skip and the target: {failure}"
            );
        }
        assert!(unknown.contains(&format!("{target:#x}")), "{unknown}");
        assert!(unknown.contains("RPC failed"), "{unknown}");
        assert!(delegated.contains("7702"), "{delegated}");
        assert_ne!(eoa, unknown);
        assert_ne!(eoa, delegated);
        assert_ne!(unknown, delegated);
    }

    /// `U256`'s `*` panics on overflow and the base fee comes off the wire, so this must
    /// answer rather than abort. Zero is not a fallback here — it is the correct answer, as
    /// no balance can cover a per-update cost that does not fit a uint256.
    #[test]
    fn runway_survives_a_base_fee_that_overflows_the_cost_of_an_update() {
        assert_eq!(runway_updates(U256::MAX, UPDATE_GAS_LIMIT, U256::MAX), 0);
        // Just inside the boundary the product still fits, so a real answer comes back.
        let biggest_priceable = U256::MAX / U256::from(UPDATE_GAS_LIMIT);
        assert_eq!(
            runway_updates(U256::MAX, UPDATE_GAS_LIMIT, biggest_priceable),
            1
        );
    }

    #[test]
    fn check_symbol_flags_a_stream_naming_a_different_asset() {
        // The case this check exists for: publishing BTC's price on the WETH/USDC lane.
        let result = check_symbol(
            crate::venue::VenueId::Binance,
            "BTCUSDC",
            Some("WETH"),
            Some("USDC"),
            false,
        );
        assert_eq!(
            result,
            SymbolCheck::Mismatch {
                expected: "ETHUSDC".to_owned()
            }
        );
    }

    #[test]
    fn check_symbol_flags_a_transposed_pair() {
        // Same tokens, reversed order: the declared orientation is what makes this
        // detectable, so it gets its own case rather than folding into the mismatch above.
        let result = check_symbol(
            crate::venue::VenueId::Binance,
            "ETHUSDC",
            Some("USDC"),
            Some("WETH"),
            false,
        );
        assert_eq!(
            result,
            SymbolCheck::Mismatch {
                expected: "USDCETH".to_owned()
            }
        );
    }

    /// A market in another dollar is averaged as if at par, so through a
    /// depeg of either the pair publishes the wrong price. It fails preflight unless the pair
    /// opts in with `allow_symbol_mismatch`; then `build_report` keeps the at-par warning.
    #[test]
    fn an_unconverted_dollar_stand_in_fails_unless_the_pair_opts_in() {
        use crate::venue::VenueId;
        let usd = stand_in_failure(VenueId::Coinbase, "ETH-USD", "USD", Some("USDC"), false)
            .expect("USD averaged as USDC");
        for needle in [
            "coinbase",
            "\"ETH-USD\"",
            "USD,",
            "USDC",
            "allow_symbol_mismatch",
        ] {
            assert!(usd.contains(needle), "{needle}: {usd}");
        }
        assert!(
            stand_in_failure(VenueId::Binance, "ETHUSDT", "USDT", Some("USDC"), false).is_some(),
            "USDT averaged as USDC"
        );
        assert_eq!(
            stand_in_failure(VenueId::Coinbase, "ETH-USD", "USD", Some("USDC"), true),
            None,
            "the pair opted in"
        );
    }

    /// A USDC or USDT pair read from the base's USDC, USDT or USD market is classified as a
    /// stand-in, not a mismatch; a different base never is, nor a stand-in for any other
    /// quote. Whether a stand-in may run is `stand_in_failure`'s call.
    #[test]
    fn a_dollar_stand_in_passes_and_a_wrong_asset_does_not() {
        use crate::venue::VenueId;
        let check =
            |venue, stream, quote| check_symbol(venue, stream, Some("WETH"), Some(quote), false);
        assert_eq!(
            check(VenueId::Coinbase, "ETH-USD", "USDC"),
            SymbolCheck::StandIn {
                quoted_in: "USD".into()
            }
        );
        assert_eq!(
            check(VenueId::Okx, "ETH-USDT", "USDC"),
            SymbolCheck::StandIn {
                quoted_in: "USDT".into()
            }
        );
        assert_eq!(
            check(VenueId::Binance, "ethusdc", "USDT"),
            SymbolCheck::StandIn {
                quoted_in: "USDC".into()
            }
        );
        // The wrong asset is still a mismatch, in any dollar.
        assert!(matches!(
            check(VenueId::Coinbase, "BTC-USD", "USDC"),
            SymbolCheck::Mismatch { .. }
        ));
        assert!(matches!(
            check(VenueId::Binance, "BTCUSDC", "USDC"),
            SymbolCheck::Mismatch { .. }
        ));
        // Other dollars, and other quotes, are not stand-ins.
        assert!(matches!(
            check(VenueId::Binance, "ETHFDUSD", "USDC"),
            SymbolCheck::Mismatch { .. }
        ));
        assert!(matches!(
            check_symbol(
                VenueId::Binance,
                "ETHUSDT",
                Some("WETH"),
                Some("DAI"),
                false
            ),
            SymbolCheck::Mismatch { .. }
        ));
    }

    #[test]
    fn check_symbol_lets_allow_mismatch_downgrade_a_real_mismatch() {
        // Identical inputs to the mismatch case above, but for the opt-out flag: proves
        // allow_mismatch is what changes the outcome, and nothing else.
        let result = check_symbol(
            crate::venue::VenueId::Binance,
            "BTCUSDC",
            Some("WETH"),
            Some("USDC"),
            true,
        );
        assert_eq!(
            result,
            SymbolCheck::MismatchAllowed {
                expected: "ETHUSDC".to_owned()
            }
        );
    }

    /// A pair whose symbols cannot be read used to pass with a warning, which left the
    /// tokens the cross-check cannot vouch for as the ones nothing checked at all.
    #[test]
    fn unreadable_symbols_fail_the_pair_unless_it_opted_out() {
        let failure = unreadable_symbols(false, false).expect_err("no opt-out: a failure");
        assert!(
            failure.contains("allow_symbol_mismatch = true"),
            "the failure names the way out: {failure}"
        );
        let warning = unreadable_symbols(false, true).expect("opted out: a warning");
        assert!(
            warning.contains("did not run"),
            "opted out, the row still says the check did not run: {warning}"
        );
    }

    /// A read that never got an answer fails the pair too, and must not send the operator
    /// to the opt-out: set for a timeout, it turns the check off for a pair that would
    /// have passed it, and nothing turns it back on.
    #[test]
    fn a_symbol_read_the_rpc_failed_is_not_blamed_on_the_pair() {
        let failure = unreadable_symbols(true, false).expect_err("still a failure");
        assert!(failure.contains("RPC endpoint"), "{failure}");
        assert!(
            !failure.contains("= true"),
            "must not tell the operator to opt out: {failure}"
        );
        let warning = unreadable_symbols(true, true).expect("opted out: a warning");
        assert!(warning.contains("the call failed"), "{warning}");
    }

    /// Updates go to the target, so the target answers whether a key may send them. One that
    /// does not answer `isUpdater(address)` (a registry-era PropAMM, a wrong address) fails
    /// the pair as an unconfirmed authorization, never as a "no" that sends the operator to
    /// authorize the key.
    #[tokio::test]
    async fn a_target_that_does_not_answer_is_updater_fails_the_pair() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let config = crate::config::parse_config(
            "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n\
             [[pairs]]\n\
             tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
             \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
             key_env = \"UPDATER_KEY_USDC_USDT\"\n\
             pricing = { kind = \"fixed\", mid = \"1.0001\", delta = \"0.0002\" }\n\
             [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n",
            18,
        )
        .unwrap();
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        let kinds = crate::kinds::Kinds::shipped();
        let auth_failures = |report: &Report| -> Vec<String> {
            report.rows[0]
                .failures
                .iter()
                .filter(|f| f.contains("authorized updater"))
                .cloned()
                .collect()
        };

        let report = build_report(&client, &config, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(report.rows[0].authorized, Some(true));
        assert_eq!(auth_failures(&report), Vec::<String>::new());

        rpc.set_revert("isUpdater(address)", Vec::new());
        let report = build_report(&client, &config, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(report.rows[0].authorized, None);
        assert!(!report.ok());
        let failures = auth_failures(&report);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            failures[0].starts_with("could not check"),
            "{}",
            failures[0]
        );
        assert!(failures[0].contains("registry-era"), "{}", failures[0]);
    }

    /// A pair with `size_charges` publishes `FLAG_SIZE_TABLE`, which a PropAMM from before
    /// size tables refuses: every update would revert. The target answers whether it reads
    /// them through `fills(address,address)`, and one that does not fails the pair; a pair
    /// without the table is not asked.
    #[tokio::test]
    async fn a_pair_with_size_charges_fails_on_a_target_without_fills() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let config_with = |charges: &str| {
            crate::config::parse_config(
                &format!(
                    "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n\
                     [[pairs]]\n\
                     tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
                     \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
                     key_env = \"UPDATER_KEY_USDC_USDT\"\n\
                     {charges}\
                     pricing = {{ kind = \"fixed\", mid = \"1.0001\", delta = \"0.0002\" }}\n\
                     [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
                ),
                18,
            )
            .unwrap()
        };
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        let kinds = crate::kinds::Kinds::shipped();
        rpc.set_vault(Address::from_low_u64_be(0x99));
        let table_failures = |report: &Report| -> Vec<String> {
            report.rows[0]
                .failures
                .iter()
                .filter(|f| f.contains("size_charges"))
                .cloned()
                .collect()
        };
        let with = config_with("size_charges = \"10:0, rest:5\"\n");
        let without = config_with("");

        let report = build_report(&client, &with, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(table_failures(&report), Vec::<String>::new());

        rpc.set_balance(Address::from_low_u64_be(0x99), U256::one() << 104);
        let report = build_report(&client, &with, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(
            table_failures(&report).len(),
            2,
            "{:?}",
            table_failures(&report)
        );
        rpc.set_balance(Address::from_low_u64_be(0x99), U256::one());

        rpc.set_revert("fills(address,address)", Vec::new());
        let report = build_report(&client, &with, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert!(!report.ok());
        let failures = table_failures(&report);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("FLAG_SIZE_TABLE"), "{}", failures[0]);

        let report = build_report(&client, &without, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(table_failures(&report), Vec::<String>::new());

        // A vault past the bits fills are counted in fails a pair with a table, on each
        // token it holds too much of, and only such a pair.
        rpc.set_revert("fills(address,address)", Vec::new());
        rpc.set_balance(Address::from_low_u64_be(0x99), U256::one() << 104);
        let report = build_report(&client, &without, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(table_failures(&report), Vec::<String>::new());
    }

    /// A pair with `retail_delta` fails on a target that does not answer `retailSigners` with
    /// a clean bool, whether or not its vault could be read; a pair without one is not asked.
    #[tokio::test]
    async fn a_pair_with_a_retail_delta_fails_on_a_target_without_retail_flow() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let without = one_pair_config(false);
        let mut with = one_pair_config(false);
        with.pairs[0].retail_delta = Some(crate::retail::RetailDelta::parse("0.0001").unwrap());
        let retail_failures = |report: &Report| {
            report.rows[0]
                .failures
                .iter()
                .filter(|f| f.contains("retailSigners"))
                .count()
        };

        let report = report_against(&rpc, &with).await;
        assert_eq!(retail_failures(&report), 0, "{:?}", report.rows[0].failures);

        let mut dirty = vec![0u8; 32];
        dirty[0] = 1;
        for ret in [Vec::new(), dirty, vec![0u8; 64]] {
            rpc.set_retail_signers(ret.clone());
            let report = report_against(&rpc, &with).await;
            assert_eq!(retail_failures(&report), 1, "{}", hex::encode(&ret));
            assert!(!report.ok());
        }

        rpc.set_revert("retailSigners(address)", Vec::new());
        assert_eq!(retail_failures(&report_against(&rpc, &with).await), 1);
        assert_eq!(retail_failures(&report_against(&rpc, &without).await), 0);

        rpc.set_revert("pairVaults(uint256)", Vec::new());
        assert_eq!(retail_failures(&report_against(&rpc, &with).await), 1);
    }

    /// A vault balance, or the vault itself, that could not be read fails a pair with
    /// `size_charges`, whose bound it leaves unknown, and only warns for one without.
    #[tokio::test]
    async fn an_unread_vault_balance_fails_only_a_pair_with_size_charges() {
        for (unread_call, failures) in [("balanceOf(address)", 2), ("pairVaults(uint256)", 1)] {
            unread_vault_check(unread_call, failures).await;
        }
    }

    async fn unread_vault_check(unread_call: &str, failures: usize) {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let config_with = |charges: &str| {
            crate::config::parse_config(
                &format!(
                    "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n\
                     [[pairs]]\n\
                     tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
                     \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
                     key_env = \"UPDATER_KEY_USDC_USDT\"\n\
                     {charges}\
                     pricing = {{ kind = \"fixed\", mid = \"1.0001\", delta = \"0.0002\" }}\n\
                     [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
                ),
                18,
            )
            .unwrap()
        };
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        let kinds = crate::kinds::Kinds::shipped();
        rpc.set_vault(Address::from_low_u64_be(0x99));
        rpc.set_revert(unread_call, Vec::new());
        let unread = |report: &Report| -> Vec<String> {
            report.rows[0]
                .failures
                .iter()
                .filter(|f| f.contains("could not be read"))
                .cloned()
                .collect()
        };

        let with = config_with("size_charges = \"10:0, rest:5\"\n");
        let report = build_report(&client, &with, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(
            unread(&report).len(),
            failures,
            "{unread_call}: {:?}",
            report.rows[0].failures
        );
        assert!(!report.ok());

        let without = config_with("");
        let report = build_report(&client, &without, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert_eq!(unread(&report), Vec::<String>::new());
        assert!(
            report.rows[0]
                .warnings
                .iter()
                .any(|w| w.contains("check did not run") || w.contains("checks did not run")),
            "{unread_call}: {:?}",
            report.rows[0].warnings
        );
    }

    /// Only one word answers `fills`: nothing, an empty answer, or more than a word is what a
    /// target without the getter, or something else, returns.
    #[test]
    fn fills_answers_with_one_word() {
        assert!(fills_answered(Some(&[0u8; 32])));
        assert!(!fills_answered(None));
        assert!(!fills_answered(Some(&[])));
        assert!(!fills_answered(Some(&[0u8; 31])));
        assert!(!fills_answered(Some(&[0u8; 64])));
    }

    /// Every `FLAG_ASYM_TABLE` probe outcome classifies cleanly: only an empty return passes,
    /// `UnsupportedUpdateFlags` is called out by name, any other revert or RPC error fails
    /// closed.
    #[test]
    fn asym_table_probe_fails_closed_on_revert_unexpected_return_or_error() {
        let target = Address::from_low_u64_be(0x77);
        assert_eq!(
            asym_table_failure(target, Ok(&CallOutcome::Returned(Vec::new()))),
            None
        );
        let non_empty =
            asym_table_failure(target, Ok(&CallOutcome::Returned(vec![0u8; 32]))).unwrap();
        assert!(non_empty.contains("unexpected byte"), "{non_empty}");

        let mut unsupported = unsupported_update_flags_selector().to_vec();
        unsupported.extend_from_slice(&[0u8; 31]);
        unsupported.push(crate::update::FLAG_SIZE_TABLE | crate::update::FLAG_ASYM_TABLE);
        let flags_err =
            asym_table_failure(target, Ok(&CallOutcome::Reverted(unsupported))).unwrap();
        assert!(
            flags_err.contains("UnsupportedUpdateFlags") && flags_err.contains("FLAG_ASYM_TABLE"),
            "{flags_err}"
        );

        let bare_revert =
            asym_table_failure(target, Ok(&CallOutcome::Reverted(Vec::new()))).unwrap();
        assert!(
            bare_revert.contains("no revert data") && bare_revert.contains("FLAG_ASYM_TABLE"),
            "{bare_revert}"
        );

        let other_revert =
            asym_table_failure(target, Ok(&CallOutcome::Reverted(vec![0xde, 0xad]))).unwrap();
        assert!(other_revert.contains("0xdead"), "{other_revert}");

        let rpc_err = asym_table_failure(target, Err("node unreachable")).unwrap();
        assert!(
            rpc_err.contains("FLAG_ASYM_TABLE") && rpc_err.contains("node unreachable"),
            "{rpc_err}"
        );
    }

    /// A target that answers `fills` yet refuses `FLAG_ASYM_TABLE` (a single-table PropAMM)
    /// fails any pair that can publish that flag — a per-side table in the file, or a custom
    /// pricing kind that may compute one even from a symmetric config — while leaving static
    /// symmetric pairs (`fixed`, `feed`, `volatile`) and pairs without `size_charges` passing.
    /// An unread latest block fails closed, and an unauthorized updater fails on authorization
    /// without emitting a spurious flags error.
    #[tokio::test]
    async fn a_pair_with_size_charges_fails_on_a_target_refusing_asym_table() {
        use crate::{
            pricing::{BuildCtx, Diagnostics, Pricer, PricerOutput, Refusal, TickCtx},
            rpc_mock::MockRpc,
        };

        struct Custom;
        impl Pricer for Custom {
            fn price(&mut self, _: &TickCtx, _: &mut Diagnostics) -> Result<PricerOutput, Refusal> {
                Ok(PricerOutput::new(U256::one(), U256::exp10(18)))
            }
        }

        let config_with = |charges: &str, pricing: &str| {
            crate::config::parse_config(
                &format!(
                    "target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n\
                     [[pairs]]\n\
                     tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
                     \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
                     key_env = \"UPDATER_KEY_USDC_USDT\"\n\
                     {charges}\
                     pricing = {pricing}\n\
                     [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
                ),
                18,
            )
            .unwrap()
        };
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        let mut kinds = crate::kinds::Kinds::shipped();
        kinds.insert(
            "custom",
            crate::kinds::fn_factory(|_: toml::Table, _: &mut BuildCtx| Ok(Custom)),
        );
        // Shipped kinds publish only the file's table; custom and unknown kinds fail closed.
        for shipped in ["fixed", "feed", "volatile"] {
            assert!(!kinds.computes_size_charges(shipped), "{shipped}");
        }
        assert!(kinds.computes_size_charges("custom"));
        assert!(kinds.computes_size_charges("unregistered"));

        let fixed = "{ kind = \"fixed\", mid = \"1.0001\", delta = \"0.0002\" }";
        let custom = "{ kind = \"custom\" }";
        let sym_fixed = config_with("size_charges = \"10:0, rest:5\"\n", fixed);
        let asym_fixed = config_with(
            "size_charges = \"10:0, rest:5\"\nsize_charges_selling_base = \"5:0, rest:50\"\n",
            fixed,
        );
        let sym_custom = config_with("size_charges = \"10:0, rest:5\"\n", custom);
        let without = config_with("", custom);

        // Probe calldata itself carries an asymmetric size table at the asked block.
        let probe = asym_table_probe_calldata(sym_custom.pairs[0].lane, 100).unwrap();
        let decoded = ethrex_l2_sdk::calldata::decode_calldata(
            "update(uint256,uint256,uint64,uint256[],bytes)",
            ethrex_common::Bytes::from(probe),
        )
        .unwrap();
        let [
            Value::Uint(lane),
            Value::Uint(header),
            Value::Uint(max_ts),
            Value::Array(ext),
            _,
        ] = decoded.as_slice()
        else {
            panic!("unexpected probe encoding");
        };
        let ext: Vec<U256> = ext
            .iter()
            .map(|w| match w {
                Value::Uint(v) => *v,
                _ => panic!("expected uint256"),
            })
            .collect();
        let stored = crate::update::decode_quote(*header, &ext).unwrap();
        assert_eq!(*lane, sym_custom.pairs[0].lane);
        assert_eq!(stored.block, 100);
        assert_eq!(*max_ts, U256::from(u64::MAX));
        assert!(stored.values.0.size_charges.unwrap().asymmetric());

        // Single-table PropAMM: answers `fills`, reverts `update` with UnsupportedUpdateFlags.
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        rpc.set_vault(Address::from_low_u64_be(0x99));
        let mut unsupported = unsupported_update_flags_selector().to_vec();
        unsupported.extend_from_slice(&[0u8; 31]);
        unsupported.push(crate::update::FLAG_SIZE_TABLE | crate::update::FLAG_ASYM_TABLE);
        rpc.set_revert(
            "update(uint256,uint256,uint64,uint256[],bytes)",
            unsupported,
        );

        // A static symmetric pair never sends FLAG_ASYM_TABLE, so it still passes and keeps
        // reading `isUpdater` and `fills` at `latest`.
        let report = build_report(&client, &sym_fixed, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert!(report.ok(), "{:?}", report.rows[0].failures);
        assert_eq!(
            rpc.call_blocks_for("isUpdater(address)"),
            [serde_json::json!("latest")]
        );
        assert_eq!(
            rpc.call_blocks_for("fills(address,address)"),
            [serde_json::json!("latest")]
        );
        assert!(
            rpc.call_blocks_for("update(uint256,uint256,uint64,uint256[],bytes)")
                .is_empty()
        );

        // Both a per-side config and a custom kind (even on a symmetric config) fail, with
        // `isUpdater`, `fills` and `update` all pinned to the same block (100 = 0x64).
        for (name, cfg) in [("asym_fixed", &asym_fixed), ("sym_custom", &sym_custom)] {
            let froms_before = rpc.call_froms().len();
            let report = build_report(&client, cfg, lookup, &kinds, TargetKind::Contract)
                .await
                .unwrap();
            assert!(!report.ok(), "{name} should fail");
            assert!(
                report.rows[0]
                    .failures
                    .iter()
                    .any(|f| f.contains("UnsupportedUpdateFlags") && f.contains("FLAG_ASYM_TABLE")),
                "{name}: {:?}",
                report.rows[0].failures
            );
            assert!(
                rpc.call_froms()[froms_before..].contains(&report.rows[0].updater.unwrap()),
                "{name}: probe must simulate from the authorized updater"
            );
            for sig in [
                "isUpdater(address)",
                "fills(address,address)",
                "update(uint256,uint256,uint64,uint256[],bytes)",
            ] {
                assert_eq!(
                    rpc.call_blocks_for(sig).last(),
                    Some(&serde_json::json!("0x64")),
                    "{name}: {sig} must be pinned to the probe block"
                );
            }
        }

        // Pair without `size_charges` is not probed and keeps reading `isUpdater` at `latest`.
        let report = build_report(&client, &without, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert!(report.ok(), "{:?}", report.rows[0].failures);
        assert_eq!(
            rpc.call_blocks_for("isUpdater(address)").last(),
            Some(&serde_json::json!("latest"))
        );

        // Unauthorized updater fails on authorization alone, without a spurious flags error.
        let not_authorized =
            encode_calldata("r(bool)", &[Value::Bool(false)]).unwrap()[4..].to_vec();
        rpc.set_is_updater(not_authorized);
        let report = build_report(&client, &sym_custom, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert!(!report.ok());
        assert!(
            !report.rows[0]
                .failures
                .iter()
                .any(|f| f.contains("FLAG_ASYM_TABLE")),
            "{:?}",
            report.rows[0].failures
        );

        // On a PropAMM that accepts FLAG_ASYM_TABLE, both pass; if the latest block could not
        // be read, the probe fails closed.
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        rpc.set_vault(Address::from_low_u64_be(0x99));
        for cfg in [&asym_fixed, &sym_custom] {
            let report = build_report(&client, cfg, lookup, &kinds, TargetKind::Contract)
                .await
                .unwrap();
            assert!(report.ok(), "{:?}", report.rows[0].failures);
        }

        rpc.fail_next("eth_getBlockByNumber", 1);
        let report = build_report(&client, &sym_custom, lookup, &kinds, TargetKind::Contract)
            .await
            .unwrap();
        assert!(!report.ok());
        assert!(
            report.rows[0]
                .failures
                .iter()
                .any(|f| f.contains("FLAG_ASYM_TABLE") && f.contains("latest block")),
            "{:?}",
            report.rows[0].failures
        );
    }

    /// A pair with a table fails on a vault holding more than `FILL_MASK` of a token, or one
    /// whose balance could not be read; one without a table does not, and neither does a
    /// vault at the mask.
    #[test]
    fn a_size_table_vault_past_the_fill_bits_fails() {
        let (vault, token) = (Address::from_low_u64_be(1), Address::from_low_u64_be(2));
        let most = (U256::one() << 104) - 1;
        assert_eq!(
            size_table_vault_failure(vault, token, Some(most), true),
            None
        );
        let failure = size_table_vault_failure(vault, token, Some(most + 1), true).unwrap();
        assert!(failure.contains("size_charges"), "{failure}");
        let unread = size_table_vault_failure(vault, token, None, true).unwrap();
        assert!(unread.contains("could not be read"), "{unread}");
        assert_eq!(
            size_table_vault_failure(vault, token, Some(most + 1), false),
            None
        );
        assert_eq!(size_table_vault_failure(vault, token, None, false), None);
    }

    /// The lines of Solidity `source` containing `name`, trimmed, with comments of either kind
    /// taken out first.
    fn declarations(source: &str, name: &str) -> Vec<String> {
        let mut code = String::new();
        let mut rest = source;
        while !rest.is_empty() {
            let start = rest
                .find("//")
                .unwrap_or(rest.len())
                .min(rest.find("/*").unwrap_or(rest.len()));
            code.push_str(&rest[..start]);
            rest = &rest[start..];
            if rest.starts_with("//") {
                rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
            } else if rest.starts_with("/*") {
                let end = rest.find("*/").expect("an unclosed block comment");
                code.push(' ');
                rest = &rest[end + 2..];
            }
        }
        code.lines()
            .map(str::trim)
            .filter(|line| line.contains(name))
            .map(str::to_owned)
            .collect()
    }

    /// A declaration commented out either way does not count, and one behind a comment does.
    #[test]
    fn declarations_skip_comments() {
        let source = "// uint256 constant X = 1;\n\
                      /// uint256 constant X = 2;\n\
                      /*\nuint256 constant X = 3;\n*/\n\
                      /* drifted */ uint256 constant X = 4;\n\
                      uint256 y; // uint256 constant X = 5;\n";
        assert_eq!(
            declarations(source, "constant X"),
            ["uint256 constant X = 4;"]
        );
    }

    /// `FILL_BITS` is the contract's: `PropAMM.FILL_MASK` is `2^FILL_BITS - 1`.
    #[test]
    fn the_fill_bits_are_the_contracts() {
        let source = include_str!("../../contracts/src/PropAMM.sol");
        let mask = format!(
            "uint256 constant FILL_MASK = (1 << {}) - 1;",
            crate::size_table::FILL_BITS
        );
        assert_eq!(declarations(source, "constant FILL_MASK"), [mask]);
        // The getter the probe calls is the one the contract declares.
        assert_eq!(FILLS_SIG, "fills(address,address)");
        assert_eq!(
            declarations(source, "public fills"),
            ["mapping(address vault => mapping(address token => uint256)) public fills;"]
        );
    }

    /// The quote header's version and flags are the contract's.
    #[test]
    fn the_update_flags_are_the_contracts() {
        let source = include_str!("../../contracts/src/PropAMM.sol");
        assert_eq!(
            declarations(source, "constant UPDATE_VERSION"),
            [format!(
                "uint8 constant UPDATE_VERSION = {};",
                crate::update::UPDATE_VERSION
            )]
        );
        for (name, flag) in [
            ("FLAG_WIDE_MID", crate::update::FLAG_WIDE_MID),
            ("FLAG_SIZE_TABLE", crate::update::FLAG_SIZE_TABLE),
            ("FLAG_RETAIL_DELTA", crate::update::FLAG_RETAIL_DELTA),
            ("FLAG_ASYM_TABLE", crate::update::FLAG_ASYM_TABLE),
        ] {
            assert_eq!(
                declarations(source, &format!("constant {name}")),
                [format!("uint256 constant {name} = {flag:#04x};")]
            );
        }
        // The mask the contract takes is these four and nothing more, as the updater's is.
        assert_eq!(
            declarations(source, "constant SUPPORTED_FLAGS"),
            [
                "uint256 constant SUPPORTED_FLAGS = FLAG_WIDE_MID | FLAG_SIZE_TABLE | FLAG_RETAIL_DELTA | FLAG_ASYM_TABLE;"
            ]
        );
        assert_eq!(
            crate::update::SUPPORTED_FLAGS,
            crate::update::FLAG_WIDE_MID
                | crate::update::FLAG_SIZE_TABLE
                | crate::update::FLAG_RETAIL_DELTA
                | crate::update::FLAG_ASYM_TABLE
        );
        assert_eq!(
            UNSUPPORTED_UPDATE_FLAGS_SIG,
            "UnsupportedUpdateFlags(uint256)"
        );
        assert_eq!(
            declarations(source, "error UnsupportedUpdateFlags"),
            ["error UnsupportedUpdateFlags(uint256 flags);"]
        );
    }

    /// A config with one pair, the shape the preflight tests below build a report for.
    fn one_pair_config(allow_no_pairs: bool) -> Config {
        let pairs = if allow_no_pairs {
            "pairs = []\n".to_owned()
        } else {
            "[[pairs]]\n\
             tokens  = [\"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48\", \
             \"0xdAC17F958D2ee523a2206206994597C13D831ec7\"]\n\
             key_env = \"UPDATER_KEY_USDC_USDT\"\n\
             pricing = { kind = \"fixed\", mid = \"1.0001\", delta = \"0.0002\" }\n\
             [[builder]]\nname = \"b\"\nendpoint = \"wss://b.example/ws\"\napi_key = \"k\"\n"
                .to_owned()
        };
        crate::config::parse_config_with(
            &format!("target = \"0x70997970C51812dc3A010C7d01b50e0d17dc79C8\"\n{pairs}"),
            18,
            allow_no_pairs,
        )
        .unwrap()
    }

    async fn report_against(rpc: &crate::rpc_mock::MockRpc, config: &Config) -> Report {
        rpc.set_vault(Address::from_slice(&[0x99; 20]));
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        let kind = read_target_kind(&client, config.target).await;
        build_report(
            &client,
            config,
            lookup,
            &crate::kinds::Kinds::shipped(),
            kind,
        )
        .await
        .unwrap()
    }

    /// Updates go to the target, so a target that is not a contract fails the report, even
    /// when whatever answers there says yes to `isUpdater`, and even with no pair to check.
    #[tokio::test]
    async fn a_target_that_is_not_a_contract_fails_the_report() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let delegated = format!("0xef0100{}", "11".repeat(20));
        for config in [one_pair_config(false), one_pair_config(true)] {
            assert!(
                report_against(&rpc, &config).await.ok(),
                "a contract target passes"
            );
            for code in ["0x", delegated.as_str()] {
                rpc.set_code(code);
                let report = report_against(&rpc, &config).await;
                assert!(
                    !report.ok(),
                    "code {code} passed with {} pairs",
                    config.pairs.len()
                );
                let lines = report.failure_lines();
                assert!(
                    lines
                        .iter()
                        .any(|line| line.contains(&format!("{:#x}", config.target))),
                    "the failure names the target: {lines:?}"
                );
            }
            // Nor does a target whose code could not be read: nothing said it is a contract,
            // and with no pair active nothing else asks it anything.
            rpc.set_failing("eth_getCode", true);
            let reads = rpc.calls("eth_getCode").len();
            let report = report_against(&rpc, &config).await;
            assert_eq!(rpc.calls("eth_getCode").len() - reads, 2, "asked twice");
            assert!(
                !report.ok(),
                "unread code passed with {} pairs",
                config.pairs.len()
            );
            assert!(
                report
                    .failure_lines()
                    .iter()
                    .any(|line| line.contains("RPC failed")),
                "{:?}",
                report.failure_lines()
            );
            rpc.set_failing("eth_getCode", false);
            rpc.set_code("0x6001600052");
            // One failed read is asked again before it counts, and one that answers is not.
            rpc.fail_next("eth_getCode", 1);
            let reads = rpc.calls("eth_getCode").len();
            let report = report_against(&rpc, &config).await;
            assert_eq!(rpc.calls("eth_getCode").len() - reads, 2, "asked again");
            assert!(report.ok(), "{:?}", report.failure_lines());
            let reads = rpc.calls("eth_getCode").len();
            assert!(report_against(&rpc, &config).await.ok());
            assert_eq!(rpc.calls("eth_getCode").len() - reads, 1, "asked once");
        }
    }

    /// Code that could not be read fails the report, and the target's pair checks still run
    /// there, so the report names every problem at once: a pair it does not list, a key it
    /// does not confirm.
    #[tokio::test]
    async fn an_unreadable_target_still_has_its_pairs_checked() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let config = one_pair_config(false);
        rpc.set_failing("eth_getCode", true);
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let lookup = |name: &str| (name == "UPDATER_KEY_USDC_USDT").then(|| key.to_owned());
        rpc.set_vault(Address::zero());
        let report = build_report(
            &client,
            &config,
            lookup,
            &crate::kinds::Kinds::shipped(),
            read_target_kind(&client, config.target).await,
        )
        .await
        .unwrap();
        assert!(
            !report.ok(),
            "an unlisted pair passed: {:?}",
            report.warnings
        );
        assert!(
            report.rows[0]
                .failures
                .iter()
                .any(|f| f.contains("not a registered pair")),
            "{:?}",
            report.rows[0].failures
        );
        // And the key has to be confirmed there: what an address that is not a PropAMM
        // answers (nothing) fails the report as surely as a code read would have.
        rpc.set_vault(Address::from_low_u64_be(0x99));
        rpc.set_is_updater(Vec::new());
        let report = build_report(
            &client,
            &config,
            lookup,
            &crate::kinds::Kinds::shipped(),
            read_target_kind(&client, config.target).await,
        )
        .await
        .unwrap();
        assert!(
            !report.ok(),
            "an unconfirmed key passed: {:?}",
            report.warnings
        );
        assert!(
            report.rows[0]
                .failures
                .iter()
                .any(|f| f.contains("could not check whether")),
            "{:?}",
            report.rows[0].failures
        );
    }

    /// `isUpdater` confirms an updater only with a clean ABI bool: exactly one word, zero or
    /// one. Anything else answering there is not a PropAMM, whatever its first word holds.
    #[tokio::test]
    async fn only_a_clean_bool_from_is_updater_confirms_the_key() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let config = one_pair_config(false);
        let word = |last: u8| {
            let mut w = vec![0u8; 32];
            w[31] = last;
            w
        };
        // A dirty byte anywhere above the last, under a one or a zero.
        let dirty = |at: usize, last: u8| {
            let mut ret = word(last);
            ret[at] = 1;
            ret
        };
        for (ret, authorized) in [
            (word(1), Some(true)),
            (dirty(0, 1), None),
            (dirty(30, 1), None),
            (dirty(0, 0), None),
            (dirty(30, 0), None),
            (word(0), Some(false)),
            (word(2), None),
            ([word(0x20), word(1)].concat(), None),
            ([word(1), word(1)].concat(), None),
            (word(1)[..31].to_vec(), None),
            (Vec::new(), None),
        ] {
            rpc.set_is_updater(ret.clone());
            let report = report_against(&rpc, &config).await;
            assert_eq!(
                report.rows[0].authorized,
                authorized,
                "{}",
                hex::encode(&ret)
            );
            assert_eq!(
                report.ok(),
                authorized == Some(true),
                "{}",
                hex::encode(&ret)
            );
        }
    }

    /// The three things asking a token for its symbol can come to, against a node: a
    /// symbol, a token that has none (it reverts), and a node that does not answer.
    #[tokio::test]
    async fn a_token_with_no_symbol_is_told_apart_from_a_call_that_failed() {
        use crate::rpc_mock::MockRpc;
        let rpc = MockRpc::spawn(100).await;
        let client = EthClient::new(url::Url::parse(&rpc.url).unwrap()).unwrap();
        let (named, nameless) = (
            Address::from_slice(&[0xa0; 20]),
            Address::from_slice(&[0xb0; 20]),
        );

        rpc.set_symbol(named, "USDC");
        assert_eq!(
            read_symbol(&client, named).await,
            SymbolRead::Read("USDC".to_owned())
        );
        assert_eq!(token_symbol(&client, named).await.as_deref(), Some("USDC"));

        rpc.set_revert("symbol()", Vec::new());
        assert_eq!(read_symbol(&client, nameless).await, SymbolRead::Unreadable);

        // Asked twice before it is called a failure, and then it is the RPC's, not the
        // token's.
        let before = rpc.calls("eth_call").len();
        rpc.set_failing("eth_call", true);
        assert_eq!(read_symbol(&client, named).await, SymbolRead::Failed);
        assert_eq!(rpc.calls("eth_call").len() - before, 2);
        assert_eq!(token_symbol(&client, named).await, None);
    }

    #[test]
    fn check_symbol_is_unreadable_when_either_symbol_is_missing_even_with_allow_mismatch() {
        // allow_symbol_mismatch means "I know this stream differs from the tokens"; it
        // must not be readable as "skip this check silently" when the check cannot even
        // run. Covers both partial cases and both-missing, each with the flag on and off.
        for allow_mismatch in [false, true] {
            assert_eq!(
                check_symbol(
                    crate::venue::VenueId::Binance,
                    "ETHUSDC",
                    None,
                    Some("USDC"),
                    allow_mismatch
                ),
                SymbolCheck::Unreadable
            );
            assert_eq!(
                check_symbol(
                    crate::venue::VenueId::Binance,
                    "ETHUSDC",
                    Some("WETH"),
                    None,
                    allow_mismatch
                ),
                SymbolCheck::Unreadable
            );
            assert_eq!(
                check_symbol(
                    crate::venue::VenueId::Binance,
                    "ETHUSDC",
                    None,
                    None,
                    allow_mismatch
                ),
                SymbolCheck::Unreadable
            );
        }
    }

    /// The 0xef0100 designator is what an EIP-7702 delegated EOA carries. It has code and
    /// is not a contract, so equating the two would run PropAMM checks against whatever it
    /// currently delegates to.
    #[test]
    fn a_delegated_eoa_is_not_mistaken_for_a_contract() {
        // The real code at the e2e target (anvil account 1) on mainnet, read
        // with `cast code 0x70997970C51812dc3A010C7d01b50e0d17dc79C8`. 0xef0100 followed
        // by the 20-byte delegate address.
        let delegated =
            hex::decode("ef01000e04736a85433445ef602d07946671685ec94647").expect("valid hex");
        assert_eq!(delegated.len(), 23);
        assert_eq!(
            classify_target(Some(&delegated)),
            TargetKind::DelegatedEoa,
            "the target-side checks cannot apply to a delegated EOA"
        );
    }

    #[test]
    fn classify_target_separates_the_four_states_the_report_renders_differently() {
        // Real contract bytecode starts with the constructor/dispatcher, never 0xef.
        assert_eq!(
            classify_target(Some(&hex::decode("60806040523480156100").unwrap())),
            TargetKind::Contract
        );
        assert_eq!(classify_target(Some(&[])), TargetKind::Eoa);
        // A failed read is its own state: never silently promoted to "contract".
        assert_eq!(classify_target(None), TargetKind::Unknown);
        // Both halves of the designator are required. 23 bytes with another prefix is
        // ordinary (if implausible) code, and the prefix on any other length is not a
        // designator — neither may be waved through as a delegation.
        let mut wrong_prefix = vec![0u8; 23];
        wrong_prefix[..3].copy_from_slice(&[0xef, 0x01, 0x01]);
        assert_eq!(classify_target(Some(&wrong_prefix)), TargetKind::Contract);
        let mut wrong_length = vec![0u8; 24];
        wrong_length[..3].copy_from_slice(&[0xef, 0x01, 0x00]);
        assert_eq!(classify_target(Some(&wrong_length)), TargetKind::Contract);
    }

    #[test]
    fn an_unreadable_registered_pair_check_is_not_a_failed_one() {
        let encode =
            |vault| encode_calldata("r(address)", &[Value::Address(vault)]).unwrap()[4..].to_vec();
        let vault = Address::from_low_u64_be(0xfeed);
        assert_eq!(
            check_registered_pair(Some(&encode(vault))),
            RegisteredPair::Registered(vault)
        );
        // The one hard failure: the target answered, and the answer was "no such pair".
        assert_eq!(
            check_registered_pair(Some(&encode(Address::zero()))),
            RegisteredPair::NotRegistered
        );
        // The call itself failed — the check did not run, which is not the same as the
        // target saying the lane is unregistered, and must not render as a clean row.
        assert_eq!(check_registered_pair(None), RegisteredPair::Unreadable);
        // Answered, but with something that is not an address: too short, a word with bytes
        // above an address's, or more than one word.
        assert_eq!(
            check_registered_pair(Some(b"not abi encoded")),
            RegisteredPair::Unreadable
        );
        let mut high = encode(vault);
        high[11] = 1;
        assert_eq!(
            check_registered_pair(Some(&high)),
            RegisteredPair::Unreadable
        );
        let mut long = encode(vault);
        long.extend_from_slice(&[0u8; 32]);
        assert_eq!(
            check_registered_pair(Some(&long)),
            RegisteredPair::Unreadable
        );
    }

    #[test]
    fn decode_one_treats_a_failed_call_and_an_undecodable_answer_alike() {
        let vault = Address::from_low_u64_be(0xfeed);
        let encoded =
            encode_calldata("r(address)", &[Value::Address(vault)]).unwrap()[4..].to_vec();
        assert_eq!(
            decode_one("r(address)", Some(&encoded)),
            Some(Value::Address(vault))
        );
        assert_eq!(decode_one("r(address)", None), None);
        assert_eq!(decode_one("r(address)", Some(b"garbage")), None);
        // Decoded against the wrong type: an answer that does not fit is not an answer.
        assert_eq!(decode_one("r(bool)", Some(b"")), None);
    }

    #[test]
    fn two_pairs_sharing_a_signer_address_fail_and_name_each_other() {
        let shared = Address::from_low_u64_be(0xaaa1);
        let mut first = row("WETH/USDC", Some(true), Some(4_100));
        first.key_env = "UPDATER_KEY_WETH_USDC".to_owned();
        first.updater = Some(shared);
        let mut second = row("WBTC/USDC", Some(true), Some(3_880));
        second.key_env = "UPDATER_KEY_WBTC_USDC".to_owned();
        second.updater = Some(shared);
        // Otherwise identical to the two above — authorized, funded, its key resolved —
        // so the only thing that can spare it is having its own address.
        let mut third = row("USDC/USDT", Some(true), Some(2_000));
        third.key_env = "UPDATER_KEY_USDC_USDT".to_owned();
        third.updater = Some(Address::from_low_u64_be(0xbbb2));

        let mut rows = vec![first, second, third];
        let failures = duplicate_updater_failures(&rows);
        assert_eq!(
            failures.len(),
            2,
            "both participants must be flagged: {failures:?}"
        );
        for (index, failure) in failures {
            rows[index].failures.push(failure);
        }
        assert!(rows[0].failures[0].contains("UPDATER_KEY_WBTC_USDC"));
        assert!(rows[1].failures[0].contains("UPDATER_KEY_WETH_USDC"));
        assert!(
            rows[2].failures.is_empty(),
            "the pair with its own key must stay clean"
        );

        // And the report the operator sees says so, rather than exiting 0 on a config the
        // run then refuses to start.
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows,
        };
        assert!(!report.ok(), "a duplicate signer must fail --check");
    }

    #[test]
    fn pairs_whose_keys_did_not_resolve_are_not_duplicates_of_each_other() {
        // Two rows with no address at all — the bootstrap case, where nothing is set yet.
        // Reporting them as sharing a key would be a fabricated failure on the exact run
        // an operator uses to find out what to configure.
        let mut first = row("WETH/USDC", None, None);
        first.updater = None;
        let mut second = row("WBTC/USDC", None, None);
        second.updater = None;
        assert!(duplicate_updater_failures(&[first, second]).is_empty());
    }

    #[test]
    fn distinct_signer_addresses_produce_no_failures() {
        let mut first = row("WETH/USDC", Some(true), Some(4_100));
        first.updater = Some(Address::from_low_u64_be(0xaaa1));
        let mut second = row("WBTC/USDC", Some(true), Some(3_880));
        second.updater = Some(Address::from_low_u64_be(0xbbb2));
        assert!(duplicate_updater_failures(&[first, second]).is_empty());
    }

    /// The addresses an operator has to fund, authorize and monitor must be visible on a
    /// report where nothing is wrong — every other mention of them lives inside a failure
    /// or a warning that a healthy deployment never produces.
    #[test]
    fn a_healthy_report_still_shows_every_signer_address() {
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![
                row("WETH/USDC", Some(true), Some(4_100)),
                row("WBTC/USDC", Some(true), Some(3_880)),
            ],
        };
        assert!(report.ok(), "this report has nothing wrong with it");
        let text = report.render();
        assert!(
            text.contains("updater"),
            "the column needs a header: {text}"
        );
        // Short, like the vault, so the table fits a terminal; the `addUpdater` hint prints
        // the address in full when the target does not know it.
        assert!(
            text.contains(&short_address(Address::from_low_u64_be(0xaaa1))),
            "the signer address must appear on a clean row: {text}"
        );
    }

    #[test]
    fn a_row_whose_key_did_not_resolve_renders_no_address() {
        let mut unset = row("USDC/USDT", None, None);
        unset.updater = None;
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![unset],
        };
        let text = report.render();
        assert!(text.contains("USDC/USDT"));
        assert!(
            !text.contains("0x0000000000000000000000000000000000000000"),
            "an unresolved key must not render as the zero address: {text}"
        );
    }

    /// A guard the run could not build fails the check and is shown under its row: the
    /// contract is that `--check` passes only where the run would start.
    #[test]
    fn a_guard_that_cannot_be_built_fails_the_check_and_is_shown() {
        let rows = vec![PriceRow {
            label: "WETH/USDC".to_owned(),
            invert: false,
            sample: Ok(crate::pricing::PricerOutput::new(
                U256::from(1u64),
                U256::from(2u64),
            )),
            note: None,
            venues: Vec::new(),
            guard_error: Some(
                "[[pairs.guards]] `share_band`: the pricer declared no diagnostic `base_share`"
                    .to_owned(),
            ),
        }];
        assert!(
            !prices_ok(&rows),
            "a guard that cannot build is a run that cannot start"
        );
        let text = render_prices(&rows, 18);
        assert!(
            text.contains("guards: [[pairs.guards]] `share_band`"),
            "{text}"
        );
        // A feed that never delivered and a guard that cannot build are two failures, and
        // the row shows both rather than stopping at the first.
        let both = vec![PriceRow {
            label: "WETH/USDC".to_owned(),
            invert: false,
            sample: Err("no price for ETHUSDC within 15s".to_owned()),
            note: None,
            venues: Vec::new(),
            guard_error: Some("[[pairs.guards]] `spread_cap`: no such kind".to_owned()),
        }];
        let text = render_prices(&both, 18);
        assert!(
            text.contains("no price: no price for ETHUSDC")
                && text.contains("guards: [[pairs.guards]] `spread_cap`"),
            "{text}"
        );
    }

    /// An inverted lane publishes a number nobody can check by eye. The reciprocal line is
    /// what makes it auditable, so it is the thing to assert.
    #[test]
    fn an_inverted_pair_prints_the_price_in_its_market_direction() {
        let mid = crate::feed::parse_decimal_scaled("0.000249876", 18).unwrap();
        let delta = crate::feed::parse_decimal_scaled("0.00005", 18).unwrap();
        let rows = vec![PriceRow {
            label: "WETH/USDC".to_owned(),
            invert: true,
            sample: Ok(crate::pricing::PricerOutput::new(delta, mid)),
            note: None,
            venues: Vec::new(),
            guard_error: None,
        }];
        assert!(prices_ok(&rows));
        let text = render_prices(&rows, 18);
        assert!(text.contains("0.000249876"), "the published mid: {text}");
        assert!(text.contains("0.00005"), "the published delta: {text}");
        // ~1/0.000249876, in the direction the label reads.
        assert!(text.contains("4001.9"), "the reciprocal: {text}");
        assert!(text.contains("USDC per WETH"), "which direction: {text}");
    }

    #[test]
    fn a_direct_pair_prints_no_reciprocal() {
        // Same shape of row as the inverted case above, differing only in `invert`, so
        // the absence of the extra line can only come from the orientation.
        let mid = crate::feed::parse_decimal_scaled("0.9998", 18).unwrap();
        let delta = crate::feed::parse_decimal_scaled("0.0005", 18).unwrap();
        let rows = vec![PriceRow {
            label: "USDC/USDT".to_owned(),
            invert: false,
            sample: Ok(crate::pricing::PricerOutput::new(delta, mid)),
            note: None,
            venues: Vec::new(),
            guard_error: None,
        }];
        let text = render_prices(&rows, 18);
        assert!(text.contains("0.9998"));
        assert!(
            !text.contains('≈'),
            "a direct pair's mid already reads the familiar way: {text}"
        );
    }

    /// A feed that never delivers fails `--check`, because it also aborts the run. A check
    /// that passes where the run refuses to start is worse than no check.
    #[test]
    fn a_pair_whose_feed_delivered_nothing_fails_the_check_and_says_why() {
        let rows = vec![
            PriceRow {
                label: "USDC/USDT".to_owned(),
                invert: false,
                sample: Ok(crate::pricing::PricerOutput::new(
                    U256::from(5u64),
                    U256::from(9u64),
                )),
                note: None,
                venues: Vec::new(),
                guard_error: None,
            },
            PriceRow {
                label: "WBTC/USDC".to_owned(),
                invert: false,
                sample: Err("no price for BTCUSDC within 15s".to_owned()),
                note: None,
                venues: Vec::new(),
                guard_error: None,
            },
        ];
        assert!(!prices_ok(&rows), "a dead feed must fail --check");
        let text = render_prices(&rows, 18);
        assert!(text.contains("WBTC/USDC"), "which pair: {text}");
        assert!(text.contains("no price for BTCUSDC"), "and why: {text}");
        // The pairs that did work are still listed, so one dead symbol does not hide the
        // rest of the table.
        assert!(text.contains("USDC/USDT"), "{text}");
    }

    #[test]
    fn a_pair_with_no_readable_symbols_still_gets_a_reciprocal_line() {
        // The lane fallback has no `base/quote` to word the direction with, so it says so
        // rather than printing a nonsense pairing.
        let rows = vec![PriceRow {
            label: "lane 0x85053f65".to_owned(),
            invert: true,
            sample: Ok(crate::pricing::PricerOutput::new(
                U256::from(1u64),
                U256::exp10(18),
            )),
            note: None,
            venues: Vec::new(),
            guard_error: None,
        }];
        let text = render_prices(&rows, 18);
        assert!(text.contains("≈ 1 in the market's own direction"), "{text}");
    }

    /// The size charges a pair would publish are part of its row: the only place a table the
    /// pricer computed can be read before it is on chain.
    #[test]
    fn a_check_row_shows_the_size_charges_it_would_publish() {
        let quote = crate::pricing::PricerOutput::new(U256::one(), U256::exp10(18));
        let table = crate::pricing::SizeCharges::parse("4.25:0, rest:100").unwrap();
        let row = |sample| PriceRow {
            label: "WETH/USDC".to_owned(),
            invert: false,
            sample: Ok(sample),
            note: None,
            venues: Vec::new(),
            guard_error: None,
        };
        let text = render_prices(&[row(quote.with_size_charges(table))], 18);
        assert!(text.contains("size charges 4.25:0, rest:100"), "{text}");
        let text = render_prices(&[row(quote)], 18);
        assert!(!text.contains("size charges"), "{text}");
    }

    /// A pair's runway is priced at its own gas limit: a size table raises it, so the same
    /// balance funds fewer of that pair's updates.
    #[test]
    fn the_runway_is_priced_at_the_pairs_gas_limit() {
        let updater = Address::from_low_u64_be(0xaaa1);
        let base_fee = U256::from(1_000_000_000u64);
        let balance = U256::from(UPDATE_GAS_LIMIT) * base_fee * 1_000u64;
        let (plain, _) = runway_row(updater, Some(balance), Some(base_fee), UPDATE_GAS_LIMIT);
        assert_eq!(plain, Some(1_000));
        let table = crate::size_table::SizeCharges::parse("10:0, rest:5").unwrap();
        let limit = crate::update::update_gas_limit(Some(&table), false);
        let (with_table, _) = runway_row(updater, Some(balance), Some(base_fee), limit);
        assert_eq!(with_table, Some(balance.as_u64() / (limit * 1_000_000_000)),);
        assert!(with_table < plain);
    }

    /// An `isUpdater` call that failed did not answer "no". The remedy for a real "no" is a
    /// mainnet transaction, so handing it out for an unreadable answer costs money and
    /// teaches the operator nothing — they authorize an already-authorized key, watch the
    /// run fail again, and never suspect the endpoint.
    #[test]
    fn an_unreadable_authorization_check_does_not_tell_the_operator_to_call_add_updater() {
        let target = Address::from_low_u64_be(0x1234);
        let updater = Address::from_low_u64_be(0xaaa1);

        assert_eq!(authorization_failure(target, updater, Some(true)), None);

        // A confirmed "no" keeps the remedy, because there the remedy is right.
        let refused = authorization_failure(target, updater, Some(false))
            .expect("an unauthorized key must fail the check");
        assert!(
            refused.contains("addUpdater"),
            "unexpected wording: {refused}"
        );
        assert!(refused.contains(&format!("{updater:#x}")));

        // The same key, the same target, the same fail-closed outcome — only the answer's
        // readability differs, so only that can change the message.
        let unreadable = authorization_failure(target, updater, None)
            .expect("an unverifiable authorization must still fail the check");
        assert!(
            !unreadable.contains("addUpdater("),
            "an unreadable answer must not prescribe a mainnet transaction: {unreadable}"
        );
        assert!(
            unreadable.contains("could not check"),
            "and must say the check did not run: {unreadable}"
        );
    }

    /// A failed balance read used to become balance zero, which the report stated as
    /// "{updater} has no ETH; its updates cannot pay base fee" — definite, possibly false,
    /// and with a remedy that changes nothing. The mirror of the unreadable base fee that
    /// had to stop rendering as "unlimited".
    #[test]
    fn an_unreadable_balance_renders_as_unknown_rather_than_as_an_empty_key() {
        let updater = Address::from_low_u64_be(0xaaa1);
        let base_fee = U256::from(1_000_000_000u64);

        let (runway, warning) = runway_row(updater, None, Some(base_fee), UPDATE_GAS_LIMIT);
        assert_eq!(
            runway, None,
            "an unreadable balance must not price a runway at all"
        );
        let warning = warning.expect("and must not pass silently either");
        assert!(warning.contains("unknown"), "unexpected wording: {warning}");
        assert!(
            !warning.contains("has no ETH"),
            "an unreadable balance is not an empty one: {warning}"
        );
        // Rendered, the column reads `unknown` and never `0`.
        let mut row = row("WETH/USDC", Some(true), runway);
        row.warnings.push(warning);
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(base_fee),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![row],
        };
        let text = report.render();
        assert!(text.contains("unknown"), "{text}");
        assert!(
            report.ok(),
            "an unreadable balance is a warning, not a failure"
        );
    }

    #[test]
    fn a_genuinely_empty_key_still_says_so() {
        // Same call as the unreadable case above but with a real, readable zero: the
        // "has no ETH" warning must survive the fix that stopped fabricating it.
        let updater = Address::from_low_u64_be(0xaaa1);
        let base_fee = U256::from(1_000_000_000u64);
        let (runway, warning) = runway_row(
            updater,
            Some(U256::zero()),
            Some(base_fee),
            UPDATE_GAS_LIMIT,
        );
        assert_eq!(runway, Some(0));
        let warning = warning.expect("a key with no ETH must be warned about");
        assert!(
            warning.contains("has no ETH"),
            "unexpected wording: {warning}"
        );

        // And a low-but-nonzero balance keeps its own distinct warning.
        let per_update = U256::from(UPDATE_GAS_LIMIT) * base_fee;
        let (runway, warning) = runway_row(
            updater,
            Some(per_update * 10u64),
            Some(base_fee),
            UPDATE_GAS_LIMIT,
        );
        assert_eq!(runway, Some(10));
        assert!(warning.expect("10 updates is low").contains("~10 updates"));

        // A comfortable balance says nothing at all.
        let (runway, warning) = runway_row(
            updater,
            Some(per_update * (LOW_RUNWAY + 1)),
            Some(base_fee),
            UPDATE_GAS_LIMIT,
        );
        assert_eq!(runway, Some(LOW_RUNWAY + 1));
        assert_eq!(warning, None);
    }

    #[test]
    fn an_unreadable_base_fee_leaves_the_runway_unknown_without_a_per_row_warning() {
        // The report-level warning already covers every pair at once, so a per-row line
        // would be noise — but the runway must still be `None`, not a number.
        let updater = Address::from_low_u64_be(0xaaa1);
        let (runway, warning) = runway_row(updater, Some(U256::exp10(18)), None, UPDATE_GAS_LIMIT);
        assert_eq!(runway, None);
        assert_eq!(warning, None);
    }

    #[test]
    fn runway_counts_updates_a_balance_can_pay_for() {
        let gas = 36_740u64;
        let base_fee = U256::from(1_000_000_000u64); // 1 gwei
        let per_update = U256::from(gas) * base_fee;
        assert_eq!(runway_updates(per_update * 10u64, gas, base_fee), 10);
        // Truncates rather than rounding up: a partial update is not an update.
        assert_eq!(
            runway_updates(per_update * 10u64 - U256::one(), gas, base_fee),
            9
        );
        assert_eq!(runway_updates(U256::zero(), gas, base_fee), 0);
        // A zero base fee must not divide by zero.
        assert_eq!(runway_updates(per_update, gas, U256::zero()), u64::MAX);
    }

    /// A refused reload names every failure by its pair, so the reason reaches the page.
    #[test]
    fn failure_lines_name_each_failure_by_its_pair() {
        let mut bad = row("WETH/USDC", Some(true), Some(10_000));
        bad.failures
            .push("coinbase stream \"BTC-USD\" does not match the declared pair".to_owned());
        let good = row("USDC/USDT", Some(true), Some(10_000));
        let report = Report {
            target: Address::zero(),
            base_fee: None,
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![good, bad],
        };
        assert!(!report.ok());
        assert_eq!(
            report.failure_lines(),
            ["WETH/USDC: coinbase stream \"BTC-USD\" does not match the declared pair"]
        );
    }

    fn row(label: &str, authorized: Option<bool>, runway: Option<u64>) -> Row {
        Row {
            label: label.to_owned(),
            lane: U256::from(0x85053f65u64),
            orientation: "USDC/WETH inverted".to_owned(),
            stream: "ETHUSDC".to_owned(),
            pricing: "feed".to_owned(),
            vault: Some(Address::from_low_u64_be(0xfeed)),
            breaker: "-".to_owned(),
            window: "-".to_owned(),

            guards: "-".to_owned(),
            key_env: "UPDATER_KEY_WETH_USDC".to_owned(),
            updater: Some(Address::from_low_u64_be(0xaaa1)),
            authorized,
            runway,
            failures: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// `symbol()` returns a dynamic string, which ethrex cannot decode as `string` — it has
    /// no such type. `bytes` has an identical ABI encoding, so this proves the substitution
    /// round-trips rather than assuming it.
    #[test]
    fn a_dynamic_string_return_decodes_through_the_bytes_type() {
        // Imported locally: this test is written in Step 1, before the module-level
        // `Value` import arrives with the on-chain checks in Step 5.
        use ethrex_l2_common::calldata::Value;
        use ethrex_l2_sdk::calldata::encode_calldata;
        let encoded = encode_calldata(
            "r(bytes)",
            &[Value::Bytes("WETH".as_bytes().to_vec().into())],
        )
        .expect("encoding must succeed");
        // Return data carries no selector, so strip the one encode_calldata prepended.
        let decoded = crate::decode_return_data("r(bytes)", &encoded[4..]).expect("decode");
        match decoded.as_slice() {
            [Value::Bytes(bytes)] => {
                assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), "WETH");
            }
            other => panic!("expected one Bytes value, got {other:?}"),
        }
        // And the type this code originally tried to use is genuinely unavailable.
        assert!(
            crate::decode_return_data("r(string)", &encoded[4..]).is_err(),
            "if ethrex gains a string type, token_symbol can be simplified"
        );
    }

    #[test]
    fn a_clean_report_is_ok_and_lists_every_pair() {
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![
                row("WETH/USDC", Some(true), Some(4_100)),
                row("WBTC/USDC", Some(true), Some(3_880)),
            ],
        };
        assert!(report.ok());
        let text = report.render();
        assert!(text.contains("WETH/USDC"));
        assert!(text.contains("WBTC/USDC"));
        // The lane column, truncated to its identifying leading digits.
        assert!(text.contains("0x85053f65"));
    }

    #[test]
    fn short_address_keeps_the_ends() {
        assert_eq!(
            short_address(Address::from_low_u64_be(0xfeed)),
            "0x0000…feed"
        );
    }

    /// Each row names the account its pair fills from. Vaults are per pair, so a table that
    /// showed one vault for the target would say nothing; a row whose vault could not be read
    /// shows a dash like every other unread column, and the warning says why.
    #[test]
    fn the_report_names_each_pairs_vault_in_short_form() {
        let with_vault = row("WETH/USDC", Some(true), Some(4_100));
        let mut without = row("WBTC/USDC", Some(true), Some(3_880));
        without.vault = None;
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![with_vault, without],
        };
        let text = report.render();
        let header = text.lines().find(|l| l.starts_with("pair ")).unwrap();
        assert!(header.contains(" vault "), "{header}");
        let weth = text.lines().find(|l| l.starts_with("WETH/USDC")).unwrap();
        assert!(weth.contains("0x0000…feed"), "{weth}");
        let wbtc = text.lines().find(|l| l.starts_with("WBTC/USDC")).unwrap();
        assert!(!wbtc.contains("0x0000…feed"), "{wbtc}");
    }

    #[test]
    fn a_failing_report_still_renders_every_row_and_is_not_ok() {
        // The bootstrap case: nothing is authorized, one key is missing entirely. The
        // report must still show all three rows so the operator can act on them.
        let mut unauthorized = row("WETH/USDC", Some(false), Some(4_100));
        unauthorized
            .failures
            .push("updater 0x0000…aaa1 is not authorized; call addUpdater(0x0000…aaa1)".to_owned());
        let mut unset = row("USDC/USDT", None, None);
        unset.updater = None;
        unset
            .failures
            .push("UPDATER_KEY_USDC_USDT is not set".to_owned());
        let mut unfunded = row("WBTC/USDC", Some(true), Some(0));
        unfunded.warnings.push("updater has no ETH".to_owned());

        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![unauthorized, unfunded, unset],
        };
        assert!(!report.ok(), "a report with failures must not be ok");
        let text = report.render();
        assert!(text.contains("WETH/USDC"));
        assert!(text.contains("WBTC/USDC"));
        assert!(text.contains("USDC/USDT"));
        assert!(text.contains("addUpdater"));
        assert!(text.contains("is not set"));
        assert!(text.contains("no ETH"));
    }

    #[test]
    fn warnings_alone_keep_the_report_ok() {
        let mut warned = row("WBTC/USDC", Some(true), Some(10));
        warned.warnings.push("vault holds no USDC".to_owned());
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_000_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![warned],
        };
        assert!(report.ok(), "warnings must not fail the check");
    }

    #[test]
    fn runway_renders_as_unknown_when_the_base_fee_could_not_be_read() {
        // A row whose runway is None because the base fee itself could not be read —
        // distinct from a row whose key was never resolved, but rendered the same way,
        // since in both cases runway genuinely is not known.
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: None,
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![row("WETH/USDC", Some(true), None)],
        };
        let text = report.render();
        assert!(text.contains("unknown"));
        assert!(
            !text.contains("unlimited"),
            "an unreadable base fee must never render as unlimited runway: {text}"
        );
    }

    #[test]
    fn a_genuine_zero_base_fee_still_renders_as_unlimited() {
        // A zero base fee is real on a local anvil with no fee market, so that path must
        // stay distinguishable from an RPC failure: same runway value, different base_fee.
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::zero()),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![row("WETH/USDC", Some(true), Some(u64::MAX))],
        };
        assert!(report.render().contains("unlimited"));
    }

    #[test]
    fn render_shows_the_base_fee_value_or_unknown() {
        let readable = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: Some(U256::from(1_500_000_000u64)),
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![row("WETH/USDC", Some(true), Some(4_100))],
        };
        assert!(readable.render().contains("base fee  1500000000 wei"));

        let unreadable = Report {
            base_fee: None,
            ..readable
        };
        assert!(unreadable.render().contains("base fee  unknown"));
    }

    /// A `guards` column appears only when some pair configured a registered guard, so a
    /// file with none renders exactly as it always has.
    #[test]
    fn check_shows_a_guards_column_only_when_some_pair_has_one() {
        let plain = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: None,
            warnings: Vec::new(),
            failures: Vec::new(),
            rows: vec![
                row("WETH/USDC", Some(true), None),
                row("USDC/USDT", Some(true), None),
            ],
        };
        assert!(!plain.render().contains("guards"), "{}", plain.render());
        let mut guarded = plain;
        guarded.rows[1].guards = "cap limit 2, dispersion 0.3%".to_owned();
        let text = guarded.render();
        let header = text
            .lines()
            .find(|l| l.starts_with("pair "))
            .expect("header");
        assert!(
            header.contains(" window ") && header.contains(" guards "),
            "{header}"
        );
        assert!(text.contains("cap limit 2, dispersion 0.3%"), "{text}");
        let plain_row = text.lines().find(|l| l.starts_with("WETH/USDC")).unwrap();
        assert!(
            plain_row.contains(" - "),
            "the unguarded row shows `-` in the column: {plain_row}"
        );
    }

    #[test]
    fn report_level_warnings_are_rendered() {
        let report = Report {
            target: Address::from_low_u64_be(0x1234),
            base_fee: None,
            warnings: vec!["could not read the base fee".to_owned()],
            failures: Vec::new(),
            rows: vec![row("WETH/USDC", Some(true), None)],
        };
        assert!(report.render().contains("could not read the base fee"));
        assert!(report.ok(), "warnings must not fail the check");

        // A failure of the report as a whole fails it with no pair at all, and is printed
        // and listed under the target.
        let failed = Report {
            failures: vec!["target 0x1234 has no code".to_owned()],
            rows: Vec::new(),
            ..report
        };
        assert!(!failed.ok());
        assert!(failed.render().contains("FAIL: target 0x1234 has no code"));
        assert_eq!(
            failed.failure_lines(),
            ["target: target 0x1234 has no code"]
        );
    }
}
