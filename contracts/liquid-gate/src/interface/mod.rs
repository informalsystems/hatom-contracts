//! The Inflow vault and control center messages the gate uses, vendored from the hydro repo at
//! commit `8a61041`: `packages/interface/src/inflow_vault.rs` and
//! `packages/interface/src/inflow_control_center.rs`. Only the types, and the enum variants, that
//! the gate and its mocks use; the field names and the serde attributes (`cw_serde`) are hydro's,
//! so the JSON is the same. The `QueryResponses` derives (schema only) are left out.

pub mod inflow_control_center;
pub mod inflow_vault;

#[cfg(test)]
mod tests {
    use super::{inflow_control_center as cc, inflow_vault as vault};
    use cosmwasm_std::{from_json, to_json_string, Uint128};

    /// The JSON the vault and the control center (hydro `8a61041`) send and accept.
    #[test]
    fn vendored_json_matches_hydro() {
        fn s<T: serde::Serialize>(m: &T) -> String {
            to_json_string(m).unwrap()
        }
        assert_eq!(
            s(&vault::ExecuteMsg::Deposit { on_behalf_of: None }),
            r#"{"deposit":{"on_behalf_of":null}}"#
        );
        assert_eq!(
            s(&vault::ExecuteMsg::Withdraw {
                on_behalf_of: Some("u".into())
            }),
            r#"{"withdraw":{"on_behalf_of":"u"}}"#
        );
        for (q, j) in [
            (vault::QueryMsg::Config {}, r#"{"config":{}}"#),
            (
                vault::QueryMsg::SharesEquivalentValue {
                    shares: Uint128::new(1),
                },
                r#"{"shares_equivalent_value":{"shares":"1"}}"#,
            ),
            (
                vault::QueryMsg::AvailableForDeployment {},
                r#"{"available_for_deployment":{}}"#,
            ),
            (
                vault::QueryMsg::WithdrawalQueueInfo {},
                r#"{"withdrawal_queue_info":{}}"#,
            ),
            (
                vault::QueryMsg::ControlCenterPoolInfo {},
                r#"{"control_center_pool_info":{}}"#,
            ),
            (
                vault::QueryMsg::DryRunDeposit {
                    amount: Uint128::new(2),
                },
                r#"{"dry_run_deposit":{"amount":"2"}}"#,
            ),
        ] {
            assert_eq!(s(&q), j);
        }
        assert_eq!(s(&cc::QueryMsg::Config {}), r#"{"config":{}}"#);
        assert_eq!(s(&cc::QueryMsg::PoolInfo {}), r#"{"pool_info":{}}"#);

        let r: vault::ConfigResponse = from_json(
            r#"{"config":{"deposit_denom":"d","vault_shares_denom":"s","control_center_contract":"c","token_info_provider_contract":null,"max_withdrawals_per_user":10}}"#,
        )
        .unwrap();
        assert_eq!(r.config.vault_shares_denom, "s");
        let r: vault::WithdrawalQueueInfoResponse = from_json(
            r#"{"info":{"total_shares_burned":"1","total_withdrawal_amount":"2","non_funded_withdrawal_amount":"3"}}"#,
        )
        .unwrap();
        assert_eq!(r.info.non_funded_withdrawal_amount, Uint128::new(3));
        let r: cc::ConfigResponse = from_json(r#"{"config":{"deposit_cap":"4"}}"#).unwrap();
        assert_eq!(r.config.deposit_cap, Uint128::new(4));
        let r: cc::PoolInfoResponse =
            from_json(r#"{"total_pool_value":"5","total_shares_issued":"6"}"#).unwrap();
        assert_eq!(r.total_shares_issued, Uint128::new(6));
    }
}
