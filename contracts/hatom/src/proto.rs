//! Hand-written protobuf types for the `x/liquid`, tokenfactory and bank-metadata messages.
//!
//! Field numbers checked against `cosmos/gaia` v27.3.0 `proto/gaia/liquid/v1beta1/tx.proto`
//! and `cosmos/tokenfactory` v0.53.5 `proto/osmosis/tokenfactory/v1beta1/tx.proto`.

#[derive(Clone, PartialEq, prost::Message)]
pub struct Coin {
    #[prost(string, tag = "1")]
    pub denom: String,
    #[prost(string, tag = "2")]
    pub amount: String,
}

// ---- x/liquid ----

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgTokenizeShares {
    #[prost(string, tag = "1")]
    pub delegator_address: String,
    #[prost(string, tag = "2")]
    pub validator_address: String,
    #[prost(message, optional, tag = "3")]
    pub amount: Option<Coin>,
    #[prost(string, tag = "4")]
    pub tokenized_share_owner: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgTokenizeSharesResponse {
    #[prost(message, optional, tag = "1")]
    pub amount: Option<Coin>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgRedeemTokensForShares {
    #[prost(string, tag = "1")]
    pub delegator_address: String,
    #[prost(message, optional, tag = "2")]
    pub amount: Option<Coin>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgRedeemTokensForSharesResponse {
    #[prost(message, optional, tag = "1")]
    pub amount: Option<Coin>,
}

// ---- tokenfactory ----

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgCreateDenom {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(string, tag = "2")]
    pub subdenom: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgMint {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(message, optional, tag = "2")]
    pub amount: Option<Coin>,
    #[prost(string, tag = "3")]
    pub mint_to_address: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgBurn {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(message, optional, tag = "2")]
    pub amount: Option<Coin>,
    #[prost(string, tag = "3")]
    pub burn_from_address: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MsgSetDenomMetadata {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(message, optional, tag = "2")]
    pub metadata: Option<Metadata>,
}

/// `cosmos.bank.v1beta1.Metadata`
#[derive(Clone, PartialEq, prost::Message)]
pub struct Metadata {
    #[prost(string, tag = "1")]
    pub description: String,
    #[prost(message, repeated, tag = "2")]
    pub denom_units: Vec<DenomUnit>,
    #[prost(string, tag = "3")]
    pub base: String,
    #[prost(string, tag = "4")]
    pub display: String,
    #[prost(string, tag = "5")]
    pub name: String,
    #[prost(string, tag = "6")]
    pub symbol: String,
    #[prost(string, tag = "7")]
    pub uri: String,
    #[prost(string, tag = "8")]
    pub uri_hash: String,
}

/// `cosmos.bank.v1beta1.DenomUnit`
#[derive(Clone, PartialEq, prost::Message)]
pub struct DenomUnit {
    #[prost(string, tag = "1")]
    pub denom: String,
    #[prost(uint32, tag = "2")]
    pub exponent: u32,
    #[prost(string, repeated, tag = "3")]
    pub aliases: Vec<String>,
}

impl From<&cosmwasm_std::Coin> for Coin {
    fn from(c: &cosmwasm_std::Coin) -> Self {
        Coin {
            denom: c.denom.clone(),
            amount: c.amount.to_string(),
        }
    }
}

impl Coin {
    /// The cosmwasm coin; an error when the amount is not an integer.
    pub fn to_std(&self) -> Result<cosmwasm_std::Coin, cosmwasm_std::StdError> {
        Ok(cosmwasm_std::Coin {
            denom: self.denom.clone(),
            amount: self.amount.parse()?,
        })
    }
}
