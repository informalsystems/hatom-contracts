# Changelog

## 0.1.2

- `hatom`: a coin of another denom in the pending rewards no longer stops Compound. Anyone can
  donate coins of any denom to a validator's rewards pool (`MsgDepositValidatorRewardsPool`), and
  the typed `DelegationTotalRewards` query read every amount as a `Decimal256`: a coin above its
  maximum (~1.16 × 10^59) failed the query, and Compound with it, for as long as it stayed pending.
  The query is now read raw and only the bond denom's amounts are parsed (floored, as before);
  the readings are unchanged. No state change at migration.
- Wasm: `artifacts/hatom.wasm` sha256 `78c677a9350c820fe697b9f4a10b2ce051f0f34123d42d690242eac50102c8d3`.
- Code ID: 942

## 0.1.1

- `hatom`: hATOM burned outside the contract is booked as burned at the start of the next
  operation (`outside_burned` in its response) and at migration. A bank supply above
  `minted − burned` is refused. The supply check at the end of each operation stays exact.
- Wasm: `artifacts/hatom.wasm` sha256 `d358520d48ec4da409c9f353f3b90b5356bada64254867b5536cb98bd3563ee0`.
- Code ID: 913

## 0.1.0

- `hatom`: first release, a liquid staking token over a weighted list of Cosmos Hub validators.
  Includes the fixes from the audit in `audits/`.
- Wasm: sha256 `0edd27f15ce9c934f8e805a1e29e513a6f6281594beaf3a21a58b7958c0fb4c4`.
- Code ID: 846
