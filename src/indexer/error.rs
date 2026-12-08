use crate::{
    clients::{beacon::types::BlockIdResolutionError, common::ClientError},
    indexer::tasks::sse_indexing::SSEIndexingError,
    synchronizer::error::SynchronizerError,
};

#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    #[error("failed to retrieve blobscan's sync state: {0}")]
    IndexerStateRetrievalError(#[from] ClientError),
    // `#[source]`, here and on `SSEIndexingError::EventHandlingError`: without it, the
    // chain stops at this error, and `main` cannot report the cause. A hoodi crash after
    // every reorg was reported only as "Failed to index block with root '0x…' at slot N"
    // for three weeks.
    #[error("task \"{task_name}\" failed: {error}")]
    IndexingTaskError {
        task_name: String,
        #[source]
        error: IndexerTaskError,
    },
    #[error(transparent)]
    SynchronizerError(#[from] SynchronizerError),
    #[error(transparent)]
    BlockIdResolutionFailed(#[from] BlockIdResolutionError),
}

#[derive(Debug, thiserror::Error)]
pub enum IndexerTaskError {
    #[error(transparent)]
    SSEIndexingError(#[from] SSEIndexingError),
    #[error(transparent)]
    SynchronizerError(#[from] SynchronizerError),
}

#[cfg(test)]
mod tests {
    use alloy::primitives::B256;
    use anyhow::{anyhow, Context};

    use super::*;
    use crate::{
        slots_processor::error::{SlotProcessingError, SlotsProcessorError},
        utils::error::format_error_chain,
    };

    /// The error of a head event, as `main` reports it, carries the cause beneath the block.
    #[test]
    fn a_failed_head_event_reports_its_cause() {
        let cause = Err::<(), _>(anyhow!(
            "Receipt does not match transaction 0x01 in block 7"
        ))
        .context("Failed to index block with root '0x02' at slot 9")
        .unwrap_err();
        let block_error = SlotsProcessorError::FailedBlockProcessing {
            block_root: B256::repeat_byte(2),
            slot: 9,
            error: SlotProcessingError::Other(cause),
        };
        let error = IndexerError::IndexingTaskError {
            task_name: "sse-indexing".into(),
            error: IndexerTaskError::SSEIndexingError(SSEIndexingError::EventHandlingError {
                event: "head".into(),
                error: block_error.into(),
            }),
        };

        let message = format_error_chain(&error);

        assert!(
            message.starts_with("task \"sse-indexing\" failed: failed to handle event \"head\""),
            "{message}"
        );
        assert!(
            message.contains("Failed to index block with root '0x02' at slot 9"),
            "{message}"
        );
        assert!(
            message.ends_with("Receipt does not match transaction 0x01 in block 7"),
            "{message}"
        );
        assert_eq!(
            message.matches("Failed to index block").count(),
            1,
            "{message}"
        );
    }
}
