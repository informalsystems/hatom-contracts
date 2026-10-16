//! The Cosmos Hub's messages the contract sends: gaia's `x/liquid` and the osmosis-style
//! tokenfactory, as `Any` messages.

use cosmwasm_std::{AnyMsg, Binary, Coin, CosmosMsg, StdError, StdResult, SubMsgResponse, Uint128};
use prost::Message;

use crate::proto;

/// gaia's `x/liquid` (the Hub since v25).
pub const LIQUID_TYPE_PREFIX: &str = "/gaia.liquid.v1beta1";
/// `cosmos/tokenfactory` on the Hub.
pub const TOKENFACTORY_TYPE_PREFIX: &str = "/osmosis.tokenfactory.v1beta1";
/// The bond denom's decimals (uatom): the LST's display unit has as many.
pub const BOND_DENOM_DECIMALS: u32 = 6;

/// A `CosmosMsg::Any` of `value`, protobuf-encoded, under `type_url`.
fn any_msg(type_url: String, value: impl Message) -> CosmosMsg {
    CosmosMsg::Any(AnyMsg {
        type_url,
        value: Binary::new(value.encode_to_vec()),
    })
}

/// `MsgTokenizeShares`: tokenizes `amount` of `delegator`'s delegation to `validator` into LSM
/// shares, whose records `tokenized_share_owner` owns.
pub fn tokenize_shares(
    delegator: &str,
    validator: &str,
    amount: Coin,
    tokenized_share_owner: &str,
) -> CosmosMsg {
    any_msg(
        format!("{LIQUID_TYPE_PREFIX}.MsgTokenizeShares"),
        proto::MsgTokenizeShares {
            delegator_address: delegator.to_string(),
            validator_address: validator.to_string(),
            amount: Some((&amount).into()),
            tokenized_share_owner: tokenized_share_owner.to_string(),
        },
    )
}

/// `MsgRedeemTokensForShares`: redeems `shares` held by `delegator` into a native delegation of
/// `delegator`.
pub fn redeem_tokens(delegator: &str, shares: &Coin) -> CosmosMsg {
    any_msg(
        format!("{LIQUID_TYPE_PREFIX}.MsgRedeemTokensForShares"),
        proto::MsgRedeemTokensForShares {
            delegator_address: delegator.to_string(),
            amount: Some(shares.into()),
        },
    )
}

/// tokenfactory `MsgCreateDenom`: creates `factory/{sender}/{subdenom}`, with `sender` as its admin.
pub fn create_denom(sender: &str, subdenom: &str) -> CosmosMsg {
    any_msg(
        format!("{TOKENFACTORY_TYPE_PREFIX}.MsgCreateDenom"),
        proto::MsgCreateDenom {
            sender: sender.to_string(),
            subdenom: subdenom.to_string(),
        },
    )
}

/// tokenfactory `MsgSetDenomMetadata`: sets the metadata of `sender`'s denom.
pub fn set_denom_metadata(sender: &str, metadata: proto::Metadata) -> CosmosMsg {
    any_msg(
        format!("{TOKENFACTORY_TYPE_PREFIX}.MsgSetDenomMetadata"),
        proto::MsgSetDenomMetadata {
            sender: sender.to_string(),
            metadata: Some(metadata),
        },
    )
}

/// Mint straight to `recipient` (`mintToAddress` is allowed on the Hub).
pub fn mint(sender: &str, denom: &str, amount: Uint128, recipient: &str) -> CosmosMsg {
    any_msg(
        format!("{TOKENFACTORY_TYPE_PREFIX}.MsgMint"),
        proto::MsgMint {
            sender: sender.to_string(),
            amount: Some(proto::Coin {
                denom: denom.to_string(),
                amount: amount.to_string(),
            }),
            mint_to_address: recipient.to_string(),
        },
    )
}

/// Burn from the sender's own balance. `burnFromAddress` must stay empty: burn-from is
/// disabled on the Hub and any value is rejected.
pub fn burn(sender: &str, denom: &str, amount: Uint128) -> CosmosMsg {
    any_msg(
        format!("{TOKENFACTORY_TYPE_PREFIX}.MsgBurn"),
        proto::MsgBurn {
            sender: sender.to_string(),
            amount: Some(proto::Coin {
                denom: denom.to_string(),
                amount: amount.to_string(),
            }),
            burn_from_address: String::new(),
        },
    )
}

/// The type URL of the `msg_responses` entry of a tokenize (`decode_msg_response`).
pub fn tokenize_response_type() -> String {
    format!("{LIQUID_TYPE_PREFIX}.MsgTokenizeSharesResponse")
}

/// The type URL of the `msg_responses` entry of a redeem (`decode_msg_response`).
pub fn redeem_response_type() -> String {
    format!("{LIQUID_TYPE_PREFIX}.MsgRedeemTokensForSharesResponse")
}

/// Decode the first `msg_responses` entry of a submessage result, checking its type URL.
pub fn decode_msg_response<T: Message + Default>(
    res: &SubMsgResponse,
    expected_type_url: &str,
) -> StdResult<T> {
    let r = res
        .msg_responses
        .first()
        .ok_or_else(|| StdError::generic_err("no msg_responses in reply"))?;

    if r.type_url != expected_type_url {
        return Err(StdError::generic_err(format!(
            "unexpected msg response {} (wanted {expected_type_url})",
            r.type_url
        )));
    }

    T::decode(r.value.as_slice()).map_err(|e| StdError::generic_err(e.to_string()))
}

/// Coin carried in a tokenize or redeem response.
pub fn response_coin(coin: Option<proto::Coin>) -> StdResult<Coin> {
    coin.ok_or_else(|| StdError::generic_err("empty msg response"))?
        .to_std()
}

/// Parse an LSM share denom `{valoper}/{record_id}`.
pub fn parse_lsm_denom(denom: &str) -> StdResult<(&str, u64)> {
    let err = || StdError::generic_err(format!("not an LSM share denom: {denom}"));
    let (valoper, id) = denom.split_once('/').ok_or_else(err)?;
    if valoper.is_empty() || valoper.contains('/') {
        return Err(err());
    }

    let id = id.parse::<u64>().map_err(|_| err())?;

    Ok((valoper, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsm_denoms() {
        assert_eq!(
            parse_lsm_denom("cosmosvaloper1abc/42").unwrap(),
            ("cosmosvaloper1abc", 42)
        );
        assert!(parse_lsm_denom("factory/cosmos1abc/hatom").is_err());
        assert!(parse_lsm_denom(
            "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
        )
        .is_err());
        assert!(parse_lsm_denom("uatom").is_err());
        assert!(parse_lsm_denom("/5").is_err());
    }
}
