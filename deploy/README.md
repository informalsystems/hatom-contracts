# Deploying hATOM on the Cosmos Hub

`hub-instantiate.example.json` is the `InstantiateMsg` recommended for the Hub, every setting filled
in. Only Hydro's values are placeholders: `<ADMIN_MULTISIG>`, `<FEE_RECIPIENT>`, `<OPERATOR_1>`,
`<OPERATOR_2>`, and the basket, which `scripts/basket-from-delegations.sh` produces. A unit test
(`contracts/hatom/tests/deploy_example.rs`) replaces the placeholders with valid addresses, checks
`Params::validate` and instantiates the message on the mocked chain.

## 1. Build and store the code

Build from the committed tree, then check the checksum:

```sh
scripts/build.sh

cat artifacts/checksums.txt
```

Store `artifacts/hatom.wasm` with a `MsgStoreCode` (`gaiad tx wasm store`). Compare the code hash the
chain reports for the stored code with `artifacts/checksums.txt`:

```sh
gaiad q wasm code-info <CODE_ID> --node <NODE>
```

## 2. Build the basket

The basket is the validator list of the stake that is deposited at instantiate (for example the
DAO's current delegations). The script reads the delegator's delegations and prints each
validator's share in basis points, summing to exactly 10,000:

```sh
scripts/basket-from-delegations.sh <DELEGATOR> <NODE> > basket.json
```

It warns on stderr, and keeps the validator in the list, for each validator that is not bonded,
jailed or above the commission maximum, and, when `MAX_BASKET_SIZE` is set, when the list is longer than it. A
validator under one basis point of the stake cannot be in a basket (weights are above 0): the script
leaves it out and says so. `MAX_COMMISSION` (default `0.05`) follows the message's setting, and `MAX_BASKET_SIZE` (default
none) the message's `max_basket_size` when it has one. Fix every warning before the instantiate: `basket` is checked
against the chain (each validator bonded, at or under the commission maximum, no more than
`max_basket_size` when set).

Paste the array into the `basket` field of the message.

## 3. Instantiate

The funds are `initial_deposit` plus the tokenfactory's denom creation fee, both in `uatom`. Read the
fee from the chain:

```sh
gaiad q tokenfactory params --node <NODE>
```

With a fee of 10 ATOM and an `initial_deposit` of 1 ATOM, the funds are `11000000uatom`:

```sh
gaiad tx wasm instantiate <CODE_ID> "$(jq -c . hub-instantiate.json)" \
  --label hatom \
  --admin <ADMIN_MULTISIG> \
  --amount 11000000uatom \
  --from <KEY> --node <NODE> --chain-id cosmoshub-4
```

`--admin` is the wasm admin, who can migrate the contract at once: it is the multisig. `admin` in the
message is the contract's admin (basket, fee, operators, pause): the same multisig. The deposit is
delegated over the basket and minted to the contract itself, where it stays for good.

## 4. The settings

| Setting | Value | Why |
|---|---|---|
| `subdenom`, `name`, `symbol`, `description` | `hatom`, `Staked ATOM`, `hATOM`, `Liquid staked ATOM` | the denom is `factory/<contract>/hatom`, with these metadata |
| `fee_bps` | `0` | no fee on rewards at launch; the admin can set it later, up to 50% |
| `fee_recipient` | `<FEE_RECIPIENT>` | takes the fee once it is above 0, and the `Sweep` of other denoms |
| `operators` | `<OPERATOR_1>`, `<OPERATOR_2>` | may pause only; two keys so the pause does not wait for one |
| `max_validator_commission` | `0.05` | the highest commission a basket validator may charge; the Hub's own minimum is 5%, so a basket validator is at the minimum and any raise is a breach |
| `max_basket_size` | `null` | no limit of its own: every basket validator must be bonded, so the Hub's active set bounds the basket, and the delegation program can grow to the whole set without a migration; the costs are below |
| `imbalance.lambda` | `0.1` | a gentle curve: a mixed entry pays a few basis points, and a skewed one pays more |
| `imbalance.max_fee_bps` | `500` | an entry is refused beyond 5% of its amount, so a caller never pays more than that; exits are never refused for it |
| `imbalance.max_rebate_bps` | `100` | a rebate is at most 1% of an operation |
| `imbalance.budget_cap_bps` | `100` | the pool of fees kept for rebates is at most 1% of the delegations; the rest is the holders' |
| `rebate_cooldown_s` | `604800` (7 days) | rebates stay off for a week after a basket change, a jail removal, or a validator back under the commission maximum |
| `unbonding_time_s` | `1814400` (21 days) | the Hub's unbonding time; a jailed validator is removed after a third of it (7 days) |
| `release_floor_s` | `12600` (3.5 hours) | each Compound's gain is released over at least this long, or over the gap since the last Compound when that is longer |
| `default_legs` | `4` | a default mint, burn or Compound delegation spreads over the 4 most under-weight (or over-weight) validators |
| `max_legs` | `50` | the contract's ceiling for a caller's `max_legs`; 50 burn legs fit in a Hub block |
| `initial_deposit` | `1000000` (1 ATOM) | the contract's minimum: the supply is never zero; see below |

### `max_basket_size`

The message sets no limit: every basket validator must be bonded, so the Hub's active set bounds
the basket, and the admin chooses the list's size. Its cost grows about linearly with it. Measured
on a localnet (gaiad v28, 183 bonded validators, wasm sha256
`c0edda5c71f658e9d570e877c7179ca951d50ee4b099de731cab20876cbbb960`), gas at a basket of 46, 100
and 180 validators:

| Operation | 46 | 100 | 180 |
|---|---|---|---|
| Mint (default) | 1,291,424 | 1,792,827 | 2,530,766 |
| LSM deposit (one share) | 1,161,303 | 1,733,352 | 2,563,577 |
| Burn (default) | 2,250,027 | 2,756,684 | 3,502,515 |
| Compound | 5,098,759 | 10,428,389 | 18,316,643 |
| `SetFee` | 626,230 | 1,018,208 | 1,594,385 |
| Instantiate | 7.46M | 13.44M | 22.30M |
| Query `State` | 335k | 639k | 1,086k |
| Query `Rate` | 243k | 439k | 727k |
| Query `SimulateMintNative` | 337k | 642k | 1,092k |
| Query `SimulateDeposit` | 336k | 641k | 1,090k |
| Query `SimulateBurn` | 341k | 651k | 1,137k |

At the full active set no query exceeds about 1.14M, against the default 3M smart-query limit. The
largest transaction, Compound at 18.3M, is about a quarter of the Hub's 75M block. Burns touch at
most `max_legs` validators for their delegations, whatever the basket's size.

The settings are fixed at instantiate; changing one takes a migration.

### `initial_deposit`

The deposit is delegated over the basket and minted to the contract itself, so the supply of hATOM
is never zero. That defeats the first-depositor attack: a donation to inflate the rate costs the
donor everything, and a later depositor loses at most one unit to rounding. The deposit stays in
the contract for good, delegated and earning for the holders. 1 ATOM, the contract's minimum, is
enough because the first large deposit follows at once.

## 5. After the instantiate

The admin (the multisig):

- Sets the operators with `SetOperators` if they change.
- Keeps the basket within the commission maximum and the bonded set: a validator that goes above
  `0.05`, or leaves the bonded set, is removed with `SetBasket`.
- Resumes after a pause with `Unpause` (operators can only pause).

Monitoring, from a bot or a dashboard:

- **Compound at least every 24 hours** (anyone can send it). A validator's commission changes at
  most once per 24 hours on the Hub, so a Compound that often sees every breach of the commission
  maximum and starts the commission hold.
- **Alert on a validator above the commission maximum** (`Basket`: `above_max_seen_at`, or the
  validator's commission on the chain). A monitoring bot that sees one can send a Compound itself.
- **Alert on a validator that is jailed or out of the bonded set**, and send `ReportJailed` for it
  every few blocks until it is removed or back.
- **Alert on `State.rebates_paused`**: a rebate pause means a basket change, a jail, or a breach of
  the commission maximum is not yet resolved.
