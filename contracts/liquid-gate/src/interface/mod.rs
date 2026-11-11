//! The Inflow vault and control center, as the gate sees them. The messages the gate sends are
//! vendored from the hydro repo at commit `8a61041` (`packages/interface/src/inflow_vault.rs` and
//! `packages/interface/src/inflow_control_center.rs`): only the enum variants the gate sends, the
//! field names and the serde attributes (`cw_serde`) as hydro's, so the JSON is the same; the
//! schema-only `QueryResponses` derives are left out. The answers the gate reads are its own
//! structs (plain `Deserialize`, only the fields it uses), so a field the vault or the control
//! center adds later is ignored; hydro's full answers are kept for the tests (`vendored`).

pub mod inflow_control_center;
pub mod inflow_vault;

#[cfg(test)]
mod tests {
    use super::{inflow_control_center as cc, inflow_vault as vault};
    use crate::testing_mocks::tolerant;
    use cosmwasm_std::{from_json, to_json_string, Addr, Uint128};

    /// The messages' JSON, as the vault and the control center (hydro `8a61041`) accept it; their
    /// answers, as they send them, parsed by the gate, also with fields added later.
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

        // The answers: hydro's JSON, as it is and with unknown fields added, parsed by the gate.
        let r: vault::ConfigResponse = tolerant(&vault::vendored::ConfigResponse {
            config: vault::vendored::Config {
                deposit_denom: "d".into(),
                vault_shares_denom: "s".into(),
                control_center_contract: Addr::unchecked("c"),
                token_info_provider_contract: None,
                max_withdrawals_per_user: 10,
            },
        });
        assert_eq!(
            r.config,
            vault::Config {
                deposit_denom: "d".into(),
                vault_shares_denom: "s".into(),
                control_center_contract: Addr::unchecked("c"),
            }
        );
        let r: vault::WithdrawalQueueInfoResponse =
            tolerant(&vault::vendored::WithdrawalQueueInfoResponse {
                info: vault::vendored::WithdrawalQueueInfo {
                    total_shares_burned: Uint128::new(1),
                    total_withdrawal_amount: Uint128::new(2),
                    non_funded_withdrawal_amount: Uint128::new(3),
                },
            });
        assert_eq!(r.info.non_funded_withdrawal_amount, Uint128::new(3));
        let r: cc::ConfigResponse = tolerant(&cc::vendored::ConfigResponse {
            config: cc::vendored::Config {
                deposit_cap: Uint128::new(4),
            },
        });
        assert_eq!(r.config.deposit_cap, Uint128::new(4));
        let r: cc::PoolInfoResponse = tolerant(&cc::vendored::PoolInfoResponse {
            total_pool_value: Uint128::new(5),
            total_shares_issued: Uint128::new(6),
        });
        assert_eq!(
            r,
            cc::PoolInfoResponse {
                total_pool_value: Uint128::new(5),
                total_shares_issued: Uint128::new(6),
            }
        );
        // The bare `Uint128` answers (`SharesEquivalentValue`, `AvailableForDeployment`,
        // `DryRunDeposit`): a JSON string, nothing to add a field to.
        assert_eq!(from_json::<Uint128>(br#""7""#).unwrap(), Uint128::new(7));
    }
}
