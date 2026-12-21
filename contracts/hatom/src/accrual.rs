//! Rewards in the rate (pure: no storage, no queries).
//!
//! **The estimate.** The holders' value counts no pending rewards between readings: a Compound
//! reads every validator's pending rewards exactly (`DelegationTotalRewards`, the bond denom's
//! amounts only, floored) and claims them all, so the estimate of what is pending is 0 after it, and
//! never above the chain's pending (a delegation's pending rewards never decrease between two
//! claims).
//!
//! **True-ups go to the lock.** Whenever rewards arrive (a Compound's claims, or an auto-claim by a
//! delegation change), the holders' share of them is added to a locked surplus, released linearly
//! over at least `release_floor_s` (and over the whole time since the last Compound, if longer): the
//! rate never jumps at a moment anyone can trigger or predict, so no sandwich profits from it. The
//! rate lags the chain by about one Compound interval.
//!
//! **The holders' value** (the rate's numerator):
//! `D + (idle − U) + U·(1 − f) − budget − Lk(now)`,
//! with `U` the idle rewards not yet through the fee, `f` the fee rate. Saturates at 0.

use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Decimal256, Timestamp, Uint128, Uint256};

/// A surplus locked at true-ups and released linearly.
#[cw_serde]
#[derive(Default, Copy, Eq)]
pub struct Lock {
    pub locked: Uint128,
    pub locked_at: Timestamp,
    pub locked_until: Timestamp,
}

impl Lock {
    /// What's still locked at `now`: `⌈locked × (until − now) / (until − at)⌉` (rounded up, so
    /// releases round down, in the existing holders' favour).
    pub fn remaining(&self, now: Timestamp) -> Uint128 {
        if now >= self.locked_until || self.locked.is_zero() {
            return Uint128::zero();
        }

        let total = self
            .locked_until
            .seconds()
            .saturating_sub(self.locked_at.seconds());
        let left = self.locked_until.seconds() - now.seconds().max(self.locked_at.seconds());
        if total == 0 {
            return Uint128::zero();
        }

        let num = Uint256::from(self.locked) * Uint256::from(left);
        let den = Uint256::from(total);
        let ceil = num / den
            + if (num % den).is_zero() {
                Uint256::zero()
            } else {
                Uint256::one()
            };

        Uint128::try_from(ceil)
            .unwrap_or(self.locked)
            .min(self.locked)
    }

    /// Lock `x` more: the remainder and `x` are released together until the later of the
    /// current end and `now + release_s`. A long window (a long gap's true-up) is never
    /// compressed by a later, shorter one; additions can delay a
    /// release, never speed it up.
    pub fn add(&mut self, now: Timestamp, x: Uint128, release_s: u64) {
        let rem = self.remaining(now);

        self.locked = rem + x;
        self.locked_at = now;
        self.locked_until = now.plus_seconds(release_s).max(if rem.is_zero() {
            now
        } else {
            self.locked_until
        });
    }

    /// Take up to `x` from what's still locked (a negative true-up); returns what was taken.
    pub fn take(&mut self, now: Timestamp, x: Uint128) -> Uint128 {
        let rem = self.remaining(now);
        let took = rem.min(x);
        let until = self.locked_until.max(now);

        self.locked = rem - took;
        self.locked_at = now;
        self.locked_until = until;

        took
    }
}

/// The parts of the holders' value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Valuation {
    /// Actual delegations (`AllDelegations`).
    pub delegated: Uint128,
    /// The bond-denom balance that belongs to holders (escrows excluded).
    pub idle: Uint128,
    /// Of `idle`, rewards not yet through fees.
    pub unfeed: Uint128,
    /// The fee rate on rewards.
    pub fee_rate: Decimal256,
    /// The imbalance budget as it counts now (capped).
    pub budget: Uint128,
    /// `Lk(now)`.
    pub locked: Uint128,
}

impl Valuation {
    /// The holders' value (SPEC §5): `D + (idle − U) + U·(1 − f) − budget − Lk`, floored at 0, with `U`
    /// (`unfeed`) counted up to the idle.
    pub fn holders_value(&self) -> Uint256 {
        let fee_free =
            Uint256::from(self.delegated) + Uint256::from(self.idle.saturating_sub(self.unfeed));
        let raw = Uint256::from(self.unfeed.min(self.idle));
        let net = raw.mul_floor(Decimal256::one() - self.fee_rate.min(Decimal256::one()));

        (fee_free + net)
            .saturating_sub(Uint256::from(self.budget))
            .saturating_sub(Uint256::from(self.locked))
    }
}

/// A true-up's effect on the holders' value, before the lock absorbs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delta {
    /// The value would rise by this: lock it.
    Gain(Uint128),
    /// The value would fall by this (only a bug or a chain change could make an estimate exceed
    /// the actual): take it from the lock first.
    Loss(Uint128),
}

/// An auto-claim of `claimed` (idle credited by delegation changes): none of it was in the
/// holders' value, and it enters it at `1 − f` (it joins the idle not yet through the fee).
pub fn claim_true_up(claimed: Uint128, f: Decimal256) -> Delta {
    let keep = Decimal256::one() - f.min(Decimal256::one());
    delta(Uint256::zero(), Uint256::from(claimed).mul_floor(keep))
}

/// The `Delta` from a value `before` to one `after`: a `Gain` or a `Loss` of the difference, clamped
/// to `Uint128::MAX`.
fn delta(before: Uint256, after: Uint256) -> Delta {
    let clamp = |v: Uint256| Uint128::try_from(v).unwrap_or(Uint128::MAX);

    if after >= before {
        Delta::Gain(clamp(after - before))
    } else {
        Delta::Loss(clamp(before - after))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: u64) -> Timestamp {
        Timestamp::from_seconds(1_000 + s)
    }

    #[test]
    fn the_lock_releases_linearly_rounding_for_holders() {
        let mut l = Lock::default();
        assert_eq!(l.remaining(t(0)), Uint128::zero());
        l.add(t(0), Uint128::new(1_000), 100);
        assert_eq!(l.remaining(t(0)), Uint128::new(1_000));
        assert_eq!(l.remaining(t(1)), Uint128::new(990));
        assert_eq!(l.remaining(t(33)), Uint128::new(670));
        assert_eq!(l.remaining(t(99)), Uint128::new(10));
        assert_eq!(l.remaining(t(100)), Uint128::zero());

        // Rounded up: 7 over 3 s is 7, 5 (4.67), 3 (2.33), 0.
        let mut l = Lock::default();
        l.add(t(0), Uint128::new(7), 3);
        assert_eq!([0, 1, 2, 3].map(|s| l.remaining(t(s)).u128()), [7, 5, 3, 0]);
    }

    #[test]
    fn additions_respread_and_takes_come_off_the_remainder() {
        let mut l = Lock::default();
        l.add(t(0), Uint128::new(1_000), 100);
        l.add(t(50), Uint128::new(100), 100);
        assert_eq!(l.remaining(t(50)), Uint128::new(600));
        assert_eq!(l.remaining(t(100)), Uint128::new(300));
        assert_eq!(l.take(t(100), Uint128::new(50)), Uint128::new(50));
        assert_eq!(l.remaining(t(100)), Uint128::new(250));
        assert_eq!(l.remaining(t(125)), Uint128::new(125));
        assert_eq!(l.take(t(125), Uint128::new(1_000)), Uint128::new(125));
        assert_eq!(l.remaining(t(126)), Uint128::zero());
    }

    /// A long window isn't compressed by a later, shorter addition.
    #[test]
    fn a_short_addition_never_compresses_a_long_window() {
        let mut l = Lock::default();
        l.add(t(0), Uint128::new(3_000), 3_000);
        l.add(t(10), Uint128::new(1), 100);
        assert_eq!(l.locked_until, t(3_000));
        // Released no faster than the long window alone would (plus the addition).

        assert!(l.remaining(t(110)).u128() >= 3_000 - 110);
        // A longer addition extends it.
        l.add(t(20), Uint128::new(1), 5_000);
        assert_eq!(l.locked_until, t(5_020));
    }

    /// Lk is non-increasing between additions, 0 at `locked_until`, and what's released
    /// never exceeds what was added minus what was taken.
    #[test]
    fn released_never_exceeds_added() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = |k: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % k
        };
        for _ in 0..200 {
            let mut l = Lock::default();
            let (mut added, mut taken, mut now) = (0u128, 0u128, 0u64);
            let mut last = 0u128;
            for _ in 0..200 {
                now += rnd(40);
                let rem = l.remaining(t(now)).u128();
                assert!(rem <= last, "Lk rose without an addition");
                assert!(rem <= added - taken);
                match rnd(4) {
                    0 => {
                        let x = rnd(1_000_000) as u128;
                        l.add(t(now), Uint128::new(x), 1 + rnd(200));
                        added += x;
                    }
                    1 => taken += l.take(t(now), Uint128::new(rnd(1_000) as u128)).u128(),
                    _ => {}
                }
                last = l.remaining(t(now)).u128();
            }
            assert_eq!(l.remaining(t(now + 1_000)), Uint128::zero());
        }
    }

    #[test]
    fn a_claim_is_locked_at_its_holders_share() {
        let f = Decimal256::percent(10);
        assert_eq!(
            claim_true_up(Uint128::new(1_000), f),
            Delta::Gain(Uint128::new(900))
        );
        assert_eq!(
            claim_true_up(Uint128::new(7), f),
            Delta::Gain(Uint128::new(6))
        );
        assert_eq!(
            claim_true_up(Uint128::zero(), f),
            Delta::Gain(Uint128::zero())
        );
    }

    #[test]
    fn holders_value_formula() {
        let v = Valuation {
            delegated: Uint128::new(1_000_000),
            idle: Uint128::new(5_000),
            unfeed: Uint128::new(2_000),
            fee_rate: Decimal256::percent(10),
            budget: Uint128::new(500),
            locked: Uint128::new(700),
        };
        // 1 000 000 + 3 000 + 2 000·0.9 − 500 − 700
        assert_eq!(v.holders_value(), Uint256::from(1_003_600u128));

        let empty = Valuation {
            budget: Uint128::new(1),
            ..Default::default()
        };
        assert_eq!(empty.holders_value(), Uint256::zero());
    }
}
