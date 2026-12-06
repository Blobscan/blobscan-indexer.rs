//! Execution client calls that read only the header fields that the block time boundaries need.
//!
//! The block types of alloy need all the fields of a block. These calls read only the hash, the
//! parent hash, the number and the timestamp.

use alloy::{
    network::Ethereum,
    primitives::{BlockNumber, BlockTimestamp, B256, U64},
    providers::Provider,
    transports::TransportError,
};
use serde::Deserialize;

/// An execution block of the chain: the fields that the block time boundaries need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionBlockHeader {
    pub hash: B256,
    pub parent_hash: B256,
    pub number: BlockNumber,
    /// Unix time in seconds.
    pub timestamp: BlockTimestamp,
}

/// The fields of an `eth_getBlockByHash` or `eth_getBlockByNumber` response that the indexer
/// reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionBlockHeaderResponse {
    hash: B256,
    parent_hash: B256,
    number: U64,
    timestamp: U64,
}

impl From<ExecutionBlockHeaderResponse> for ExecutionBlockHeader {
    fn from(header: ExecutionBlockHeaderResponse) -> Self {
        Self {
            hash: header.hash,
            parent_hash: header.parent_hash,
            number: header.number.to(),
            timestamp: header.timestamp.to(),
        }
    }
}

/// Returns the header of the execution block with `hash`, or `None` if the execution client
/// does not know it.
pub async fn get_block_header_by_hash(
    provider: &dyn Provider<Ethereum>,
    hash: B256,
) -> Result<Option<ExecutionBlockHeader>, TransportError> {
    let header = provider
        .client()
        .request::<_, Option<ExecutionBlockHeaderResponse>>("eth_getBlockByHash", (hash, false))
        .await?;

    Ok(header.map(Into::into))
}

/// Returns the header of the canonical execution block with `number`, or `None` if the execution
/// client does not have a block with that number.
pub async fn get_block_header_by_number(
    provider: &dyn Provider<Ethereum>,
    number: BlockNumber,
) -> Result<Option<ExecutionBlockHeader>, TransportError> {
    let header = provider
        .client()
        .request::<_, Option<ExecutionBlockHeaderResponse>>(
            "eth_getBlockByNumber",
            (U64::from(number), false),
        )
        .await?;

    Ok(header.map(Into::into))
}
