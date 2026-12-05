//! Block time boundaries.
//!
//! Blobscan stores only the blocks with blobs, so it cannot count the blocks of an hour. The
//! blob space metrics need this number. A block time boundary gives it: it is the last execution
//! block before a boundary time. A boundary time is a full UTC hour or a fork activation time.
//! The number of blocks between two boundary times is the difference of the block numbers of
//! their boundaries.
//!
//! The indexer finds the boundaries from two consecutive blocks of the chain: a parent and its
//! child. The parent is the boundary of each boundary time after the parent and at or before the
//! child. If a gap between the two blocks has more than one boundary time, all of them get the
//! parent.

use alloy::primitives::{B256, U64};
use serde::Deserialize;

use crate::clients::blobscan::types::BlockTimeBoundary;

const SECONDS_PER_HOUR: u64 = 3600;

/// An execution block of the chain: what the indexer needs to find the boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionBlockRef {
    pub hash: B256,
    pub parent_hash: B256,
    pub number: u64,
    /// Unix time in seconds.
    pub timestamp: u64,
}

/// The fields of an `eth_getBlockByHash` response that the indexer reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionBlockHeaderResponse {
    pub hash: B256,
    pub parent_hash: B256,
    pub number: U64,
    pub timestamp: U64,
}

impl From<ExecutionBlockHeaderResponse> for ExecutionBlockRef {
    fn from(header: ExecutionBlockHeaderResponse) -> Self {
        Self {
            hash: header.hash,
            parent_hash: header.parent_hash,
            number: header.number.to(),
            timestamp: header.timestamp.to(),
        }
    }
}

/// Returns the boundary times after `from` and at or before `to`, in order. A fork activation
/// time at a full hour occurs one time.
pub fn boundary_times(from: u64, to: u64, fork_activation_times: &[u64]) -> Vec<u64> {
    let first_full_hour = (from / SECONDS_PER_HOUR + 1) * SECONDS_PER_HOUR;

    let mut times = (first_full_hour..=to)
        .step_by(SECONDS_PER_HOUR as usize)
        .chain(
            fork_activation_times
                .iter()
                .copied()
                .filter(|time| from < *time && *time <= to),
        )
        .collect::<Vec<_>>();

    times.sort_unstable();
    times.dedup();

    times
}

/// Returns the boundaries between `parent` and its `child`: for each boundary time after the
/// parent and at or before the child, the parent is the last block before that time.
pub fn boundaries_between(
    parent: &ExecutionBlockRef,
    child: &ExecutionBlockRef,
    fork_activation_times: &[u64],
) -> Vec<BlockTimeBoundary> {
    boundary_times(parent.timestamp, child.timestamp, fork_activation_times)
        .into_iter()
        .map(|boundary_time| BlockTimeBoundary {
            boundary_time,
            block_number: parent.number,
            block_hash: parent.hash,
            block_timestamp: parent.timestamp,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2025-12-09T14:00:00Z, and the BPO1 activation time on mainnet (14:21:11).
    const HOUR: u64 = 1765288800;
    const FORK: u64 = 1765290071;

    fn block(number: u64, timestamp: u64) -> ExecutionBlockRef {
        ExecutionBlockRef {
            hash: B256::repeat_byte(number as u8),
            parent_hash: B256::repeat_byte(number as u8 - 1),
            number,
            timestamp,
        }
    }

    #[test]
    fn no_boundary_between_two_blocks_of_the_same_hour() {
        assert!(boundary_times(HOUR + 12, HOUR + 24, &[]).is_empty());
    }

    /// A block exactly at the full hour is not before it, so the boundary is its parent.
    #[test]
    fn a_block_at_the_full_hour_makes_its_parent_the_boundary() {
        assert_eq!(boundary_times(HOUR - 12, HOUR, &[]), vec![HOUR]);
    }

    /// The parent is at the full hour, so it is not before it: the boundary was sent before.
    #[test]
    fn a_parent_at_the_full_hour_is_not_a_boundary_of_it() {
        assert!(boundary_times(HOUR, HOUR + 12, &[]).is_empty());
    }

    #[test]
    fn a_fork_activation_time_is_a_boundary_time() {
        assert_eq!(boundary_times(FORK - 12, FORK, &[FORK]), vec![FORK]);
        assert!(boundary_times(FORK, FORK + 12, &[FORK]).is_empty());
    }

    #[test]
    fn a_fork_activation_time_at_a_full_hour_occurs_one_time() {
        assert_eq!(boundary_times(HOUR - 12, HOUR, &[HOUR]), vec![HOUR]);
    }

    /// Missed slots can make a gap with more than one boundary time.
    #[test]
    fn a_gap_gives_all_its_boundary_times_in_order() {
        assert_eq!(
            boundary_times(HOUR - 12, HOUR + 2 * SECONDS_PER_HOUR, &[FORK]),
            vec![
                HOUR,
                FORK,
                HOUR + SECONDS_PER_HOUR,
                HOUR + 2 * SECONDS_PER_HOUR
            ]
        );
    }

    #[test]
    fn the_parent_is_the_boundary_of_each_boundary_time() {
        let parent = block(10, HOUR - 12);
        let child = block(11, FORK + 1);

        assert_eq!(
            boundaries_between(&parent, &child, &[FORK]),
            vec![
                BlockTimeBoundary {
                    boundary_time: HOUR,
                    block_number: 10,
                    block_hash: parent.hash,
                    block_timestamp: HOUR - 12,
                },
                BlockTimeBoundary {
                    boundary_time: FORK,
                    block_number: 10,
                    block_hash: parent.hash,
                    block_timestamp: HOUR - 12,
                },
            ]
        );
    }

    #[test]
    fn the_request_uses_the_field_names_of_the_api() {
        let boundary = BlockTimeBoundary {
            boundary_time: HOUR,
            block_number: 10,
            block_hash: B256::repeat_byte(0x0a),
            block_timestamp: HOUR - 12,
        };

        assert_eq!(
            serde_json::to_value(boundary).unwrap(),
            serde_json::json!({
                "boundaryTime": HOUR,
                "blockNumber": 10,
                "blockHash": B256::repeat_byte(0x0a),
                "blockTimestamp": HOUR - 12,
            })
        );
    }
}
