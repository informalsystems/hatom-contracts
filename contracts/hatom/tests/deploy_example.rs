//! `deploy/hub-instantiate.example.json`: with its placeholders replaced, it parses, passes
//! `Params::validate` and instantiates on the mocked chain.

mod common;

use common::*;
use cosmwasm_std::testing::MockApi;
use cosmwasm_std::Uint128;
use hatom::msg::{InstantiateMsg, MIN_INITIAL_DEPOSIT};

const EXAMPLE: &str = include_str!("../../../deploy/hub-instantiate.example.json");

/// The example with every placeholder replaced by a valid address of the mocked chain.
fn filled() -> InstantiateMsg {
    let api = MockApi::default();
    let json = EXAMPLE
        .replace("<ADMIN_MULTISIG>", api.addr_make("multisig").as_str())
        .replace("<FEE_RECIPIENT>", api.addr_make("fee_recipient").as_str())
        .replace("<OPERATOR_1>", api.addr_make("operator_1").as_str())
        .replace("<OPERATOR_2>", api.addr_make("operator_2").as_str())
        .replace("<VALIDATOR_1>", &val(0));

    assert!(!json.contains('<'), "a placeholder is left: {json}");
    serde_json::from_str(&json).expect("the example parses as an InstantiateMsg")
}

#[test]
fn the_example_passes_validate() {
    let msg = filled();

    msg.params.validate().unwrap();
    assert!(msg.initial_deposit.u128() >= MIN_INITIAL_DEPOSIT);
    assert_eq!(msg.basket.iter().map(|e| e.weight_bps).sum::<u32>(), 10_000);
}

#[test]
fn the_example_instantiates() {
    let msg = filled();
    let deposit = msg.initial_deposit;
    let params = msg.params;
    let c = Chain::with(3, |m| *m = msg);
    let cfg: hatom::state::Config = c.q(hatom::msg::QueryMsg::Config {});

    assert_eq!(cfg.fee_bps, 0);
    assert_eq!(cfg.operators.len(), 2);
    assert_eq!(c.st.borrow().bal(c.me.as_str(), &c.denom), deposit.u128());
    assert_eq!(params.max_basket_size, None);
    assert_eq!(params.unbonding_time_s, 21 * 86_400);
    assert_eq!(deposit, Uint128::new(ATOM));
    c.check_invariants();
}
