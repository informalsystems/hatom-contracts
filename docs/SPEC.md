# hATOM: specification

One CosmWasm contract on the Cosmos Hub (`contracts/hatom`): a liquid staking token (LST) over a
weighted list of validators (the basket). Holders mint it with ATOM or with LSM shares of the
basket's validators, and burn it for LSM shares (an instant exit to staked ATOM). Rewards are
compounded into the stake; one fee on rewards goes to a fee recipient.

Chain: the Hub's `x/liquid` (tokenize and redeem LSM shares), its tokenfactory (`mintToAddress`
allowed, `burnFrom` disabled), and wasm's gRPC accept-list entry for the staking module's
`Query/Validator`. The bond denom is read from the chain (`BondedDenom`); amounts are its base
units (6 decimals).

## 1. Roles

| Role | Who | May |
|---|---|---|
| wasm admin | set at `MsgInstantiateContract` (`--admin`; intended: a multisig) | `migrate` (no notice: the chain's own `MsgMigrateContract`) |
| admin | `Config.admin`, set at instantiate | `SetBasket`, `SetFee`, `SetOperators`, `TransferAdmin`, `Unpause`, `Pause` |
| pending admin | `Config.pending_admin` (`TransferAdmin`) | `AcceptAdmin` (becomes the admin) |
| operators | `Config.operators` (`SetOperators`) | `Pause` only |
| anyone | | `MintFromNative`, `MintFromLsm`, `Burn`, `Compound`, `ReportJailed`, `Sweep`, every query |
| the contract itself | | `AssertInvariants` (the last message of every operation) |

## 2. Settings (`InstantiateMsg`)

`admin`, `subdenom` (the denom is `factory/{contract}/{subdenom}`, created at instantiate), `name`,
`symbol`, `description` (the denom's metadata; display unit `subdenom`, 6 decimals), `basket`,
`fee_bps` and `fee_recipient`, `operators`, `params`, `initial_deposit`.

`Params` (fixed at instantiate; a migration can change them), validated by `Params::validate`:

| Param | Bounds | Meaning |
|---|---|---|
| `max_validator_commission` | ≤ 50% | a basket validator's commission at `SetBasket`; no mint, LSM deposit or Compound adds stake to a validator above it, and rebates are off while a weighted validator is above it and, once a Compound has seen it there, until `rebate_cooldown_s` after the first Compound that sees it back under (the hold, §6); it still counts as bonded (no jail record) |
| `max_basket_size` | `None` or ≥ 1 | the basket's size cap, optional; `None` is recommended: every entry must be bonded, so the active set bounds the basket |
| `imbalance.lambda` | ≤ 10 | the imbalance score's steepness |
| `imbalance.max_fee_bps` | ≤ 2,000 | entries whose exact imbalance fee is above it are refused |
| `imbalance.max_rebate_bps` | ≤ 500 | the largest rebate, per operation |
| `imbalance.budget_cap_bps` | ≤ 1,000 | the rebate budget's cap, as a share of the delegations |
| `rebate_cooldown_s` | ≤ 30 days | rebates off after a basket change or a jail removal, and the commission hold's length (§6; at 0 the hold lasts until the next Compound that sees the validator back under) |
| `unbonding_time_s` | 1 s to 60 days | a copy of the Hub's unbonding time, kept by the wasm admin (below): the jail removal delay is a third of it |
| `release_floor_s` | 1 hour to 1 day | the least time a true-up is released over |
| `default_legs`, `max_legs` | 1 ≤ default ≤ max ≤ 50 | the fan-out of a default mint, burn and Compound delegation; a caller's `max_legs` cap |

`fee_bps` ≤ `MAX_FEE_BPS` = 5,000 (50% of rewards). `initial_deposit` ≥ `MIN_INITIAL_DEPOSIT` =
1,000,000 (1 ATOM): it is minted to the contract and stays there forever (§4, first depositor). A
larger one reduces the rounding each later deposit can lose to a rate inflation (one unit of the
LST at most). The funds sent pay the tokenfactory's denom creation fee and the deposit.

`unbonding_time_s` is set by hand because a contract cannot query the x/staking params. It must
mirror the Hub's `unbonding_time`: when a governance change to it passes, the wasm admin updates
the param by a migration (the only way params change). Until then the jail removal delay and the
probation drift: too short if the Hub's unbonding time grew, too long if it shrank. If the staking
params ever become queryable by contracts, it would be read from the chain instead.

## 3. Messages

Funds are taken by `MintFromNative`, `MintFromLsm` and `Burn` only; every other message refuses
them. As defence in depth, no message starts while another operation is between its `execute` and
its `AssertInvariants` (`OP_GUARD`). While paused: `MintFromNative`, `MintFromLsm`, `Burn`, `Compound`
and `ReportJailed` are refused, and so are the three simulations.

| Message | Effect |
|---|---|
| `MintFromNative { validator?, recipient?, max_legs?, min_out? }` | delegates the ATOM sent (to `validator`, or water-filled over the `default_legs`/`max_legs` most under-weight bonded validators at or under the commission maximum; refused with `NoMintTarget` when there is none) and mints at the rate before it, net of the imbalance fee or plus the rebate |
| `MintFromLsm { recipient?, min_out? }` | redeems each LSM share sent (each a basket validator's, bonded, at or under the commission maximum) into a native delegation, then prices the whole deposit once at the last redeem reply and mints once |
| `Burn { recipient?, share_owner?, max_legs?, split?, min_out? }` | burns the LST sent; pays its fair value (the largest payout with `payout ≤ value − penalty(payout) + rebate(payout)`) in LSM shares tokenized from the delegations: the contract's plan (the most over-weight validators it holds stake with, widened until the penalty is within `max_fee_bps` or the plan covers every candidate or 50 of them), or the caller's `split` (shares in bps; the exact penalty charged, never refused for it). `share_owner` owns the tokenize-share records |
| `Compound {}` | reads every validator's pending rewards (one `DelegationTotalRewards`, read raw: only the bond denom's amounts are parsed, floored, so no coin of another denom donated to a validator's rewards pool can fail it), claims them all, takes `fee_bps` of them and of the idle rewards not yet through the fee (`U`), delegates the rest (less one unit per withdrawal, kept idle) to the `default_legs` most under-weight bonded validators at or under the commission maximum (none: the rewards stay idle, through the fee, until a Compound finds one), mints the fee to `fee_recipient`, locks the holders' gain (§5), records a jail sighting for each validator, and a sighting above the commission maximum for each weighted validator bonded above it (`above_max_seen_at`: the hold of §6 is open), and for each weighted one with an open sighting now bonded at or under it, the hold's end `rebate_cooldown_s` from now (`hold_until`, the sighting closed) |
| `ReportJailed { validator }` | a sighting of a weighted validator in or out of the bonded set (§7) |
| `Sweep { denom }` | sends the contract's whole balance of `denom` to the fee recipient; never the bond denom or the LST (rewards in other denoms included: §8) |
| `SetBasket { basket }` | 1 to `max_basket_size` entries, weights > 0 summing to 10,000, each once, no uppercase letter, each bonded and at or under the commission maximum; validators left out keep their stake at weight 0 until burns drain it (any delegation on the chain, rounding dust included, keeps one), their commission hold cleared; jail records cleared; a kept validator keeps its hold; rebates off for the cooldown (never shortened) |
| `SetFee { fee_bps, fee_recipient }` | first charges the old fee on `U` (minted to the old recipient, closed by `AssertInvariants`), then sets both: the new fee applies to rewards claimed from then on (§8); the rate doesn't move |
| `SetOperators { operators }` | replaces the list |
| `TransferAdmin { admin }` / `AcceptAdmin {}` | two-step transfer; a new proposal replaces a pending one; the old admin keeps every right until the acceptance |
| `Pause {}` / `Unpause {}` | admin or operator / admin |
| `AssertInvariants { value_before, supply_before, idle_before? }` | the contract itself only (§4) |

Replies: each redeem of `MintFromLsm` (the last one prices and mints), each tokenize of `Burn`
(the shares sent to the recipient; the response's data lists every share).

Queries: `Config`, `Basket` (weights, delegations, expected, jail records, the commission hold:
the open sighting above the maximum and the stored end), `State` (supply, value, rate, idle, `U`,
budget, lock, the rebate pause, its cooldown's end, the commission hold: open, or its end while it
runs, the pause), `Rate`, `SimulateMintNative`,
`SimulateDeposit`, `SimulateBurn` (the execution's own pricing over the same snapshot).

## 4. Invariants

Checked by `AssertInvariants`, appended to every operation (mints, burns, Compound, `SetFee`), the
whole transaction reverting otherwise:

1. **Supply**: the LST supply equals `minted − burned` (the contract's books). Between operations
   the bank supply must be at most `minted − burned`; a lower supply (LST burned outside the
   contract) is recorded as burned at the start of the next operation (`outside_burned` in its
   response) and at a migration, after which the supply equals `minted − burned`. A supply above
   it is refused.
2. **Auto-claims**: the idle increase since the operation's start (rewards its delegation changes
   claimed) is locked at its holders' share, never shown at once.
3. **Delegations**: each delegation matches what the contract expects within 2 units of rounding,
   either way, and 1 more upward per LSM share of the validator the operation redeemed (each
   redeem's unbond truncates and leaves a fraction of a unit in a validator whose tokens/shares
   ratio is not 1, part of it the contract's), and is re-synced. Weight-0 validators are dropped once drained. What the contract
   expects is the chain's delegation at the operation's start plus the operation's own changes:
   every operation (mints, burns, Compound, `SetFee`'s fee charge) first re-syncs each
   validator's books to the chain's delegation in its snapshot. A rise since the last operation
   (the contract's share of the rounding dust other delegators' unbonds, tokenizes and
   redelegations leave on a validator whose tokens/shares ratio is not 1) is accepted whatever
   its size (`drift_validator`, `drift_amount`); a fall is a slash (`slashed_validator`,
   `slashed_amount`). The value and the rate already count the chain's delegation, so neither
   moves, and no fee is taken on the dust.
4. **Rate**: the rate (holders' value / supply) never decreases for existing holders (tolerance:
   `2n + 2` units), except by a loss the lock could not cover (reported).
5. **Dead shares**: the contract's own LST balance stays at least `MIN_INITIAL_DEPOSIT`.

And by construction:

- **Rounding** always in the favour of the existing holders (the pool), against the caller: units
  minted floored, value paid floored, the lock's remainder rounded up (so less is released, never
  more).
- **Imbalance fee path independence**: the penalty is the exact increase of
  `Φ = λ · Σ (x_i − w_i·T)² / T`; rebates are only ever reduced (by the per-operation cap, the
  budget, or a pause), so no sequence of operations takes more than the budget gives; the budget
  is filled by penalties only and capped (`budget_cap_bps`; the excess is the holders', released
  through the lock, §5).
- **Exits are never refused for their imbalance fee** (`quote::plan_exit` widens the plan; a split
  is charged its exact fee); a burn is refused only when the delegations it may take from cannot
  cover its fair payout (never a partial payout), or by the caller's `min_out` (§8: idle ATOM
  above what the delegations can pay).
- **Compound ordering**: withdrawals first, delegations ordered so each is covered by what was
  claimed so far (else the Compound fails).
- **First depositor**: the `initial_deposit` is delegated and minted 1:1 to the contract at
  instantiate and can never leave it (the contract sends none of its own LST, and a `Burn` burns
  only the units it was sent): the supply
  never returns to 0, so no first depositor sets the rate, and a donation raises it for the dead
  shares and every holder pro rata.

## 5. The rate

`holders_value = D + (idle − U) + U·(1 − f) − budget − Lk(now)`, with `D` the delegations, `U` the
idle rewards not yet through the fee, `f = fee_bps / 10,000`, `budget` the imbalance budget, `Lk`
the locked surplus. Pending (unclaimed) rewards count 0 until the Compound that claims them. Every
true-up (a Compound's gain, an auto-claim, the budget above its cap, §6) is locked and released
linearly over `max(release_floor_s, time since the last Compound)`; a later, shorter addition never
compresses a longer window. So the rate never jumps at a moment anyone can trigger, and a long gap
between Compounds is released over the gap. An exiting holder is paid at this rate, so leaves
behind the rewards not compounded yet and the part still locked (§8).

## 6. The imbalance pool

An entry that moves the basket away from its weights pays an imbalance fee, and pays it by
receiving fewer tokens: nothing is sent anywhere. At a rate of 1, 100 ATOM in with a fee of
1 ATOM mints 99 hATOM. All 100 ATOM are delegated; the extra 1 ATOM has no hATOM against it. That
ATOM is the imbalance pool (`imbalance_budget` in `State`): part of the delegations, but
subtracted when the rate is computed. Before the mint: 1,000 ATOM delegated, 1,000 hATOM, rate 1.
After: 1,100 ATOM delegated, 1,099 hATOM, a pool of 1; with the pool left out the rate is
(1,100 − 1) / 1,099 = 1.

Bonuses (rebates, for an entry or an exit that moves the basket toward its weights) are paid only
from the pool, never more than it holds (and at most `max_rebate_bps` of the operation).

It is kept outside the rate so that:
- holders never pay for bonuses: they come out of fees other users paid;
- fees and bonuses don't make the rate jump, so there is nothing to front-run;
- it doesn't leak to exiting holders: a burn is paid at the rate, without the pool, which stays
  to fund later bonuses.

When bonuses switch off (`State.rebates_paused`): for the cooldown after a basket change, while a
weighted validator is out of the bonded set or a jail record has served half its delay (§7), and
while a weighted validator is above the commission maximum, plus a hold after it. The last one, in
plain words: a validator above the maximum gets no new stake (mints, LSM deposits and Compound skip
it), so its share drifts below its weight. With bonuses on, anyone could earn a bonus for
"rebalancing" a gap that the token itself is creating (mint, wait for a Compound, burn from the
validators that grew), paid out of the pool other users filled. Switching bonuses off while it lasts
closes that.

The hold: once a Compound has seen a weighted validator above the maximum, bonuses stay off until
a Compound sees it back at or under the maximum, and for `rebate_cooldown_s` (7 days in the planned
deployment) after that one. The cooldown starts from the first Compound that sees it under, not
from when it lowered its commission or from the last sighting above: a gap in Compounds (a bot
outage, the admin's pause, a Compound that keeps failing) never ends the hold, it only makes it
longer. Without it, the moment the validator lowers its commission the gap is still there, bonuses are on,
and the first to fill it is paid the pool for a gap the pause left: anyone, or the validator's own
operator, who could raise and lower its commission round after round and collect what the other
users paid in during each breach. With the hold, default mints and Compounds fill the gap again as
soon as the validator is under the maximum, with no bonus; a breach longer than the cooldown can
refill (about `rebate_cooldown_s` divided by the validator's weight: four weeks at 25%) leaves part
of it at the hold's end, rebated to whoever fills it then. The admin's removal within the cooldown
avoids that. A toggle costs its operator the hold: a cooldown of no bonuses for everyone, per
round, counted from a Compound, not from its own timing. Each Compound that sees the validator
above the maximum records it (`Basket.above_max_seen_at`; the Compound's `above_max_commission`
attribute) and the hold is open (`State.commission_hold_open`); the first that sees it back under
closes the sighting and stores the hold's end (`Basket.hold_until`; the Compound's
`commission_hold_started` attribute), shown in `State.commission_hold_until` while it runs (never
a past end). A breach no Compound saw sets no hold. When the admin removes the validator (`SetBasket`), its hold is
cleared and the usual rebate cooldown after a basket change applies instead; a validator kept in
the new basket keeps its hold as it is (an open one still waits for a Compound that sees it
under). A jail removal clears it the same
way (the removal's cooldown applies).

The cost: a validator can switch bonuses off for everyone by raising its commission, until a
cooldown after a Compound sees it lowered again or after the admin removes it; it shows in `State.rebates_paused`.
The intended practice: the admin removes a validator that goes above the commission maximum (the
deployment's planned maximum is 5%) quickly, with `SetBasket`, which ends the pause after the usual
rebate cooldown. Monitoring bots should alert on it.

Fees keep applying while it lasts. Default mints fill the other validators, which are over their
weights by the excluded one's shortfall, so each default mint pays about
`λ · 2w · n/(n−1) · d/T` of its amount (`w` the excluded validator's weight, `n` the number of
weighted validators, `d/T` its shortfall as a share of the delegations; four equal validators:
`λ · (2/3) · d/T`). With four equal validators, one of them above the maximum, a 1,000,000 ATOM
pool and 1,000 ATOM of default mints a day, the fee reaches about 17 bps after 90 days at
λ = 0.1. With a steep curve (a high λ: at λ = 10 in the same example, from about day 25 with a
`max_fee_bps` of 5%) the fee passes `max_fee_bps` and default mints are refused
(`ImbalanceTooHigh`; pinned mints onto the other validators too, sooner), so the token takes no
new ATOM until the admin acts. Exits are never refused for it.

The cap, `budget_cap_bps`, is a share of the delegations. Above it, the excess is the holders',
released through the lock (§5): every reading moves it from the budget into the lock, which leaves
the holders' value unchanged, and every operation stores the move, at its start and in its
`AssertInvariants` (after its own change to the delegations and the budget). So a fall of the
delegations, a large burn's or a slash's, lowers the cap without a jump of the rate that a mint
before and a burn after could take: the excess reaches the holders in full over the release time.
Nothing builds up above the cap. Raising the cap later (a migration) moves nothing back (what is
locked stays locked); lowering it moves the new excess into the lock at the next reading.

## 7. Validators out of the bonded set

Every entry point reads the bonded set itself (`active_set`: one `Query/Validator` per validator;
if the chain refuses the path, the whole set once):

- a pinned mint into, or an LSM deposit of, a validator out of the set (or above the commission
  maximum) is refused; a default mint and Compound delegate only to bonded validators at or under
  the commission maximum (a default mint is refused when there is none; Compound then leaves the
  rewards idle);
- rebates are off while any weighted validator is out of the set or above the commission maximum
  (§6; a burn asks the set only when it would pay a rebate), during the hold (§6: from a Compound
  that saw one above the maximum until the cooldown after the first Compound that sees it under), during a cooldown, and while a jail record has served half
  its delay; a validator above the maximum is still in the set: it opens no jail record, and only
  the admin's `SetBasket` removes it. A jail record neither opens nor ends a hold; a jail removal
  clears the validator's hold (the removal's cooldown applies);
- a burn takes from any validator the contract holds stake with, bonded or not, as the chain
  allows tokenizing it.

`ReportJailed` (anyone) only keeps the bookkeeping that removes a validator: a record with two
clocks (time out, time back on probation), fed by sightings (reports and Compounds), each gap
between sightings counted at most `delay/28`. Once out for the delay (a third of
`unbonding_time_s`, the admin-kept copy of the Hub's unbonding time, §2), a report sets its weight to 0 and scales the others pro rata (rebate
cooldown); once bonded for the probation (as long), the record clears.

A gap counts for the state seen at the sighting that opens it: a gap that ends with the validator
back in the set still counts as time out, and a gap that ends with it out counts as time on
probation. So at each switch, up to the cap (6 hours on the Hub) can be counted for the wrong
state: as time out when the validator was already back, or as time on probation when it was already
out.

## 8. Trust and limits

- The admin can pause every operation, exits included, for as long as it likes (only the admin
  resumes); set the fee up to 50% of rewards at once; change the basket at any time (validators
  left out are drained by burns, never redelegated).
- The wasm admin can migrate to any code at once.
- The basket is never larger than the active set (180 on the Hub); a burn takes at most 50
  validators' shares by the default plan's widening (more only to cover its amount) and 50 legs by
  a split (each tokenize ~0.46M gas); a Compound claims every validator (about 6.5M gas at 46
  validators; the Hub's block is 75M).
- No cap on a validator's share or on the total supply.

Behaviours to know:

- **Rewards in other denoms.** Staking on the Hub also pays consumer-chain rewards in other
  denoms. They are not counted for holders, and `Sweep` (anyone) sends them to the fee recipient.
  This is by design.
- **Bank transfers of ATOM.** A plain bank transfer of ATOM to the contract raises the rate at
  once: it is not spread over time like rewards, so it can be front-run (mint before, burn
  after). Incentives should not be sent that way.
- **hATOM burned outside the contract.** It lowers the supply without changing the value, so it
  also raises the rate at once and can be front-run the same way. The contract records it as
  burned at the start of the next operation (§4).
- **The liquid staking caps.** On gaia v29, `x/liquid` counts only tokenized shares as liquid
  staked: a tokenize adds to the count, a redeem subtracts, and ordinary delegations (the
  contract's included) don't count. Mints, LSM deposits and Compound never meet the caps; only a
  burn's tokenize does. If the Hub's global cap (25% of bonded ATOM) were ever reached, burns would
  be refused, like every tokenization on the Hub: exits are unavailable while the cap is full, and
  resume with no action from the contract once there is room again. The per-validator cap is 100%
  on the Hub.
- **Fee changes.** A new fee applies to rewards claimed from then on, including rewards that built
  up before the change but were not compounded yet.
- **Exits and pending rewards.** An exiting holder is paid at the rate, which includes neither the
  rewards since the last Compound nor the part of earlier ones still being released; those go to
  the remaining holders. Regular compounding keeps this small.
- **Pauses and jailed validators.** A pause also delays a jailed validator's removal: its clock
  doesn't run while paused (`ReportJailed` and Compound are paused). The admin can change the
  basket during a pause.
- **Idle ATOM above the delegations.** When undelegated ATOM (a donation, rewards left idle)
  exceeds what the delegations can pay, the last exits can be refused (`InsufficientDelegation`)
  until a Compound delegates it. Integrators retry after a Compound (anyone may send one). When no
  basket validator can take stake (each out of the set or above the commission maximum), a
  Compound cannot delegate it: the idle (the rewards since then, and the exits' auto-claimed
  rewards) grows, and the last exits wait for the admin's `SetBasket` with a validator that can,
  then a Compound. No value is lost meanwhile; default mints are refused (`NoMintTarget`).

## 9. Protections and why they exist

- **Operation guard, `AssertInvariants`.** CosmWasm runs a message's whole tree before the next
  message, so nothing can normally start between an operation's `execute` and its
  `AssertInvariants`; the guard enforces it anyway (defence in depth, against a chain hook or a
  bug), and a missing final message fails loudly. That last message re-checks the supply, each delegation against
  the contract's books, the rate and the dead shares (§4), reverting the whole transaction on any
  mismatch. Messages other than the three entries refuse funds: a coin sent with them would be
  stranded or, in the bond denom, silently counted as rewards.
- **Pricing.** The imbalance penalty is exact and never capped, and rebates only ever shrink, so no
  sequence of operations takes more than the budget gives (§4). Entries above `max_fee_bps` are
  refused so a caller learns the price before paying it; exits are never refused for their fee
  (a refusal would trap the holder), and never paid partially (the difference would go to the
  other holders). Removal legs under a floor are folded into a larger one, since each leg is an
  LSM share redeemed on its own and a dust leg can redeem to zero tokens and fail the transaction.
  Every rounding is in the existing holders' favour, against the caller; `min_out` is the caller's guard on every operation.
- **Compound.** Withdrawals come first and delegations follow ordered by surplus, so each is
  covered by what was claimed so far; one unit per withdrawal is held back, since a withdrawal can
  pay one unit less than the query reports. The lock and its release windows keep the rate from
  jumping at a moment anyone can trigger. There is no minimum interval between Compounds: the
  release floor spreads every true-up anyway, and a cycler entering before each Compound and
  leaving a release window later gains a fraction of a basis point per cycle (`tests/flows.rs`).
- **Basket and commission.** A basket is validated when set (size, weights, bonded, under the
  commission maximum). The commission maximum also holds for every new stake (pinned and default
  mints, deposits, Compound); the rebate pause and the commission hold (§6) cover the gap that
  leaves. The removal of a validator above the maximum stays the admin's (`SetBasket`), who is
  expected to act quickly.
- **Jail clocks.** A permissionless removal needs the validator out of the set for the delay, in
  sighted time, with each unsighted gap capped (§7), so neither a short outage nor a bot outage
  removes a healthy validator, and brief returns never reset the clock.
- **Settings.** `Params` are checked against fixed ceilings once, at instantiate, and then cannot
  change except by a migration: no message can move them. The fee is one rate, applied at once
  and bounded by `MAX_FEE_BPS`, which caps what a compromised admin key can take; changing it
  charges the old rate on the idle rewards first, so the rate does not move.
- **Pause and upgrades.** The admin's pause has no time bound. It covers `Compound` and
  `ReportJailed` too: pausing them only delays the reinvestment (the rewards keep accruing on the
  chain and are released over the paused time at the next Compound) and the jail bookkeeping (each
  unsighted gap counts at most 6 hours either way). The wasm admin migrates at once, as in plain
  CosmWasm, and is meant to be a multisig; a migration never goes backwards and never to another
  contract.
- **Dead shares.** `initial_deposit` (at least 1 ATOM) is delegated and minted 1:1 to the contract
  at instantiate and never leaves it, so the supply never returns to 0 and no first depositor
  sets the rate.
- **Reading the bonded set.** The answer to `Query/Validator` is decoded by prost-derived structs
  that hold only the fields read: the last occurrence of a scalar wins, unknown fields are
  skipped, and a read field under another wire type or a cut answer is the error
  `malformed validator answer`. `status` and the two strings are declared as a 64-bit integer and
  bytes, so a status past 32 bits is not BONDED and a name that is not valid UTF-8 is simply not
  the one asked about. If the chain refuses the query path, the whole set is read once instead
  (§7), so no operation breaks on a chain upgrade.
- **Overflow.** Overflow checks stay on in every crate of the release build, dependencies
  included (`scripts/overflow-guard.sh`).

## 10. Operating notes

- The bot should Compound at least every 24 hours. A validator's commission changes at most once
  per 24 hours on the Hub, so then every breach of the commission maximum is sighted by a Compound
  and sets the commission hold (§6); a breach between two Compounds sets none. Anyone can
  Compound, so a monitoring bot that sees a validator above the maximum can send one itself.
- Before the deployment, rebuild the wasm from the committed tree with `scripts/build.sh` and
  compare its checksum (`artifacts/checksums.txt`) with the code stored on chain.
- Monitoring should alert on a validator above the commission maximum, on a jailed one, and on
  `State.rebates_paused`.
