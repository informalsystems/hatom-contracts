# hATOM

A liquid staking token over a weighted list of Cosmos Hub validators: mint with ATOM or with LSM
shares, burn for LSM shares (an instant exit to staked ATOM), rewards compounded into the stake,
one fee on rewards. One CosmWasm contract on the Hub's `x/liquid` and tokenfactory.

**Licence:** Apache License 2.0, see [LICENSE](LICENSE) and [NOTICE](NOTICE).

**Specification:** [docs/SPEC.md](docs/SPEC.md) (messages, roles, settings, invariants).

## Layout

| Path | What |
|---|---|
| `contracts/hatom/src` | The contract: `contract.rs` (entry points, roles, the basket), `ops.rs` (mints, burns), `compound.rs` (Compound, AssertInvariants), `jail.rs` (ReportJailed), `query.rs` (queries, simulations); the pricing (`pricing.rs`, `quote.rs`, `math.rs`), the valuation (`valuation.rs`, `accrual.rs`), the bonded-set reader (`active_set.rs`), the Hub's messages (`chain.rs`, `proto.rs`) |
| `contracts/hatom/tests` | Flow and property tests on a mocked chain (`tests/common`) |
| `contracts/liquid-gate/src` | The liquid gate, next to the Inflow ATOM vault: enter the vault with ATOM (mint hATOM and deposit, or vault shares from the gate's inventory with a bonus), leave it to ATOM (now from a buffer, or booked at the maturity of the gate's own unbonding batches). `contract.rs` (entry points, admin, invariants), `trade.rs` (entries, exits), `batch.rs` (Unwind, ProcessBatch), `pricing.rs`, `curve.rs`, `query.rs`; hATOM's messages from the `hatom` crate (`hatom.rs`), the vault's vendored from hydro (`interface/`); tests on a mocked chain (`testing.rs`, `testing_mocks.rs`) |
| `scripts/` | `build.sh` (the optimized wasm, checked by `check-wasm.sh`), `check.sh` (the standing checks), `localnet.sh` (a throwaway gaiad chain), `e2e.sh` (hATOM end-to-end on it), `e2e-gate.sh` (the liquid gate end-to-end, with hydro's Inflow vault and control center) |

## Build and test

```sh
cargo test
cargo clippy --all-targets -- -D warnings      # clippy.toml pins the optimizer's rustc (1.86)
scripts/check.sh                               # the above, the release-profile suite, the overflow guard
scripts/build.sh                               # artifacts/{hatom,liquid_gate}.wasm (cosmwasm/optimizer 0.17.0), then check-wasm.sh
# end-to-end on a local gaiad: v28.0.0 is needed (x/liquid, tokenfactory, wasm), taken from the PATH
# or from GAIAD=/path/to/gaiad
LOCALNET_HOME=/tmp/hatom-localnet scripts/localnet.sh
LOCALNET_HOME=/tmp/hatom-localnet scripts/e2e.sh
# the liquid gate end-to-end (about 20 min): gaiad v29 by its full path (the script refuses a
# wrapper or the gaiad on the PATH), with the hydro vault and control center wasms (hydro 8a61041)
export GAIAD=/full/path/to/gaiad-v29 LOCALNET_HOME=/tmp/liquid-gate-localnet
scripts/localnet.sh
VAULT_WASM=.../vault_cosmoshub.wasm CC_WASM=.../control_center.wasm scripts/e2e-gate.sh
# its long phase (about 2 h 45 min): the chain's max_entries refusing an undelegation, skipped
UNBONDING_TIME=9000s MAX_ENTRIES=1 scripts/localnet.sh   # on a fresh LOCALNET_HOME
E2E_GATE_LONG=1 VAULT_WASM=... CC_WASM=... scripts/e2e-gate.sh
```
