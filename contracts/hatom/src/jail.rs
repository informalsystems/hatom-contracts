//! `ReportJailed`: permissionless removal of a basket validator that stays out of the bonded set
//! (jailed, tombstoned or unbonded).
//!
//! A record (`jailed_since`) keeps two accumulated clocks, fed by sightings of the validator
//! (`ReportJailed`, anyone; `Compound`, the bot). The time between two sightings goes to the
//! clock of the state seen at the first one, up to `jail_unsighted_cap_s` (6 hours on the Hub):
//! - time OUT (`out_served_s`): once it reaches the delay (a third of the unbonding time), a
//!   report while it's out removes the validator: weight 0, the other weights scaled up pro rata
//!   (`math::remove_weight`), rebate cooldown as for any basket change;
//! - time BONDED (`bonded_served_s`, the probation): once it reaches the probation (as long as
//!   the delay), a sighting bonded clears the record.
//!
//! Neither clock is ever reset while the record exists, so a record ends after at most
//! delay + probation of sighted time, and brief outages or brief returns only add their length
//! (plus the time to the next sighting) to one side. The cap means a long gap without sightings
//! (a bot outage) counts as at most 6 hours either way; sightings at least that often count exactly.
//!
//! Rebates are paused while a weighted validator is out of the bonded set or above the commission
//! maximum (live, see `quote::rebates_paused`; only the first opens a record), during the
//! commission hold (`hold_end`: from a Compound that saw one above the maximum until the cooldown
//! after the first Compound that sees it back under), and
//! while a record has served half the delay out (`half_served`), so the last stretch before a
//! removal is at least that long. A record neither opens nor ends a hold; a removal ends it (the
//! removal's own cooldown follows).
//!
//! The reports only keep the bookkeeping: every entry point reads the active set itself (a mint
//! adds no stake to a validator out of it, a rebate is never paid while one with a weight is out),
//! whether a validator was reported or not.
//!
//! Tombstoning isn't visible to contracts without a new gRPC allowlist entry, so tombstoned
//! validators wait out the delay like any other.

use cosmwasm_std::{DepsMut, Env, Order, Response, StdResult, Storage, Timestamp};

use crate::active_set::ActiveSet;
use crate::math::remove_weight;
use crate::msg::Params;

pub use crate::valuation::{delay_of, half_served, hold_end, Clock};

fn secs(from: Timestamp, to: Timestamp) -> u64 {
    to.seconds().saturating_sub(from.seconds())
}

use crate::error::ContractError;
use crate::state::{ValidatorState, ACCOUNTING, BASKET, CONFIG};

/// Time out of the bonded set, as sighted.
pub fn out_served(s: &ValidatorState) -> u64 {
    s.out_served_s
}

/// Bonded time on probation, as sighted.
pub fn bonded_served(s: &ValidatorState) -> u64 {
    s.bonded_served_s
}

/// Last seen out: when a report removes it if it stays out (and is sighted at least every
/// `unsighted_cap_s` until then).
pub fn removable_at(s: &ValidatorState, delay_s: u64) -> Option<Timestamp> {
    s.out_since?;
    s.last_seen_at
        .map(|t| t.plus_seconds(delay_s.saturating_sub(s.out_served_s)))
}

/// Last seen bonded: when a report clears the record if it stays bonded.
pub fn clears_at(s: &ValidatorState, probation_s: u64) -> Option<Timestamp> {
    s.seen_bonded_at?;
    s.last_seen_at
        .map(|t| t.plus_seconds(probation_s.saturating_sub(s.bonded_served_s)))
}

/// Empties `s`'s jail record (its clocks, sightings and delay); the weight and the commission hold
/// stay.
pub fn clear_record(s: &mut ValidatorState) {
    s.jailed_since = None;
    s.out_since = None;
    s.seen_bonded_at = None;
    s.last_seen_at = None;
    s.out_served_s = 0;
    s.bonded_served_s = 0;
    s.delay_s = 0;
}

/// Open a record: first sighting out.
fn open_record(s: &mut ValidatorState, now: Timestamp, delay_s: u64) {
    clear_record(s);
    s.jailed_since = Some(now);
    s.out_since = Some(now);
    s.last_seen_at = Some(now);
    s.delay_s = delay_s;
}

/// What sighting a validator bonded or not did to its record.
#[derive(Debug, PartialEq)]
pub enum Seen {
    /// No record, or nothing new (a second sighting at the same time).
    Unchanged,
    /// Seen in the same state as last time, later.
    Again,
    /// Seen bonded after being seen out: the probation clock runs (again).
    Probation,
    /// Bonded for the whole probation: record cleared.
    Cleared,
    /// Seen out after being seen bonded: the out clock runs (again).
    Out,
}

/// Advance `s`'s record for one sighting of the validator (`bonded` or not) at `now`. The time
/// since the previous sighting goes to the clock of the state seen then, up to the cap: the
/// validator may have switched at any time in between, and a long unsighted gap (a bot outage)
/// must neither remove it nor clear it.
pub fn observe(s: &mut ValidatorState, bonded: bool, now: Timestamp, c: Clock) -> Seen {
    if s.jailed_since.is_none() {
        return Seen::Unchanged;
    }

    let last = s.last_seen_at.unwrap_or(now);
    let gap = secs(last, now).min(c.unsighted_cap_s);
    let was_out = s.out_since.is_some();

    if was_out {
        s.out_served_s += gap;
    } else {
        s.bonded_served_s += gap;
    }

    s.last_seen_at = Some(now);
    let switched = bonded == was_out;
    if switched {
        (s.out_since, s.seen_bonded_at) = if bonded {
            (None, Some(now))
        } else {
            (Some(now), None)
        };
    }

    if bonded && s.bonded_served_s >= c.probation_s {
        clear_record(s);
        return Seen::Cleared;
    }

    match (switched, bonded) {
        (true, true) => Seen::Probation,
        (true, false) => Seen::Out,
        (false, _) if now > last => Seen::Again,
        _ => Seen::Unchanged,
    }
}

/// `ReportJailed` (SPEC §7): a sighting of a weighted validator. In the bonded set it advances the
/// probation or clears the record (`NotJailed` when there is none). Out of it, it opens or advances
/// the record, and once the time out reaches the removal delay it removes the validator (weight 0,
/// the others scaled pro rata, the rebate cooldown).
pub fn report_jailed(
    deps: DepsMut,
    env: Env,
    validator: String,
) -> Result<Response, ContractError> {
    let now = env.block.time;

    // Only validators with a weight: one at 0 is already being removed.
    let mut state = BASKET
        .may_load(deps.storage, &validator)?
        .filter(|s| s.weight_bps > 0)
        .ok_or_else(|| ContractError::NotInBasket(validator.clone()))?;

    let res = Response::new()
        .add_attribute("action", "report_jailed")
        .add_attribute("validator", &validator);

    let params = CONFIG.load(deps.storage)?.params;
    let c = Clock::of(&params);

    // One reading of the active set: the reported validator and, when it is back in the set, the
    // basket's for the rebate pause (`rebates_paused`).
    let mut set = ActiveSet::new(&deps.querier);

    if set.ask(std::slice::from_ref(&validator))?[0].is_some() {
        if state.jailed_since.is_none() {
            return Err(ContractError::NotJailed(validator));
        }

        // A second sighting at the same time changes nothing but still succeeds, so it can't
        // make a bot's bundled tx revert.
        let stage = match observe(&mut state, true, now, c) {
            Seen::Probation => "probation",
            Seen::Cleared => "cleared",
            _ => "seen",
        };

        BASKET.save(deps.storage, &validator, &state)?;

        let mut res = res.add_attribute("stage", stage);
        if let Some(t) = clears_at(&state, c.probation_s) {
            res = res
                .add_attribute("out_served_s", state.out_served_s.to_string())
                .add_attribute("bonded_served_s", bonded_served(&state).to_string())
                .add_attribute("clears_at", t.seconds().to_string());
        }

        let paused = rebates_paused(deps.storage, &mut set, now, c, &params)?;
        return Ok(res.add_attribute("rebates_paused", paused.to_string()));
    }

    // Out of the bonded set: a weighted validator is out, so rebates are off either way.
    let stage = if state.jailed_since.is_none() {
        open_record(&mut state, now, c.delay_s);
        "recorded"
    } else {
        match observe(&mut state, false, now, c) {
            Seen::Out => "out",
            _ => "seen",
        }
    };

    let served = out_served(&state);
    let delay = delay_of(&state, c);
    if served < delay {
        let removable_at = removable_at(&state, delay).unwrap_or(now);
        BASKET.save(deps.storage, &validator, &state)?;
        return Ok(res
            .add_attribute("stage", stage)
            .add_attribute("out_served_s", served.to_string())
            .add_attribute("removable_at", removable_at.seconds().to_string())
            .add_attribute("rebates_paused", "true"));
    }

    let (weights, until) =
        remove_validator(deps.storage, &validator, now, params.rebate_cooldown_s)?;
    Ok(res
        .add_attribute("stage", "removed")
        .add_attribute("out_served_s", served.to_string())
        .add_attribute("weights", weights)
        .add_attribute("rebates_paused_until", until.seconds().to_string())
        .add_attribute("rebates_paused", "true"))
}

/// A permissionless removal (`ReportJailed`): weight 0 for `validator`, the others scaled up pro
/// rata to sum to 10 000 again
/// (`math::remove_weight`), its jail record and commission hold cleared, rebates off for the
/// cooldown (never shortened; it replaces an open hold and outlasts a running one). Returns the
/// new weights (`v:w,…`) and the cooldown's end. The validator is drained like any removed one
/// (burns first); nothing is ever redelegated.
pub fn remove_validator(
    storage: &mut dyn Storage,
    validator: &str,
    now: Timestamp,
    cooldown_s: u64,
) -> Result<(String, Timestamp), ContractError> {
    let entries: Vec<(String, ValidatorState)> = BASKET
        .range(storage, None, None, Order::Ascending)
        .collect::<StdResult<_>>()?;
    let index = entries
        .iter()
        .position(|(v, _)| v == validator)
        .ok_or_else(|| ContractError::NotInBasket(validator.to_string()))?;

    let old: Vec<u32> = entries.iter().map(|(_, s)| s.weight_bps).collect();
    let new = remove_weight(&old, index)
        .ok_or_else(|| ContractError::LastWeightedValidator(validator.to_string()))?;

    // The entry stays, even if it looks empty: `AssertInvariants` drops weight-0 entries once
    // the chain shows them drained, so a delegation can never fall out of the valuation.
    let mut weights = vec![];
    for ((v, mut s), w) in entries.into_iter().zip(new) {
        s.weight_bps = w;
        if v == validator {
            clear_record(&mut s);
            s.above_max_seen_at = None;
            s.hold_until = None;
        }
        if w > 0 {
            weights.push(format!("{v}:{w}"));
        }
        BASKET.save(storage, &v, &s)?;
    }

    // A weight change, like `SetBasket`: rebates off for the cooldown (never shortened).
    let mut acc = ACCOUNTING.load(storage)?;
    acc.rebates_paused_until = acc.rebates_paused_until.max(now.plus_seconds(cooldown_s));
    ACCOUNTING.save(storage, &acc)?;

    Ok((weights.join(","), acc.rebates_paused_until))
}

/// Same rule as the pricing (`quote::rebates_paused`), from storage and the active set (`set`: the
/// report's reading, asked about each weighted validator up to the first one out): the cooldown, a
/// jail record past half the delay, a commission hold, or any weighted validator out of the active
/// set or above the commission maximum.
fn rebates_paused(
    storage: &dyn Storage,
    set: &mut ActiveSet,
    now: Timestamp,
    c: Clock,
    p: &Params,
) -> StdResult<bool> {
    let acc = ACCOUNTING.load(storage)?;
    if now < acc.rebates_paused_until {
        return Ok(true);
    }

    for item in BASKET.range(storage, None, None, Order::Ascending) {
        let (v, s) = item?;
        if half_served(&s, now, c)
            || hold_end(&s).is_some_and(|t| now < t)
            || (s.weight_bps > 0
                && set.ask(std::slice::from_ref(&v))?[0]
                    .is_none_or(|r| r > p.max_validator_commission))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Record one sighting of the bonded set (`bonded[i]` for `validators[i]`) in the basket's
/// jail records. Returns the validators whose probation (re)started, whose record was cleared,
/// and that were seen out again.
pub fn observe_all(
    storage: &mut dyn Storage,
    validators: &[String],
    bonded: &[bool],
    now: Timestamp,
    c: Clock,
) -> StdResult<[Vec<String>; 3]> {
    let [mut started, mut cleared, mut out] = [vec![], vec![], vec![]];

    for (v, &b) in validators.iter().zip(bonded) {
        let Some(mut s) = BASKET.may_load(storage, v)? else {
            continue;
        };

        let list = match observe(&mut s, b, now, c) {
            Seen::Unchanged => continue,
            Seen::Again => None,
            Seen::Probation => Some(&mut started),
            Seen::Cleared => Some(&mut cleared),
            Seen::Out => Some(&mut out),
        };

        BASKET.save(storage, v, &s)?;
        if let Some(list) = list {
            list.push(v.clone());
        }
    }
    Ok([started, cleared, out])
}
