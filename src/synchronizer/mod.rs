use std::fmt::Debug;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::join_all;
use tokio::task::JoinHandle;
use tracing::{debug, info, Instrument};

#[cfg(test)]
use mockall::automock;

use crate::{
    clients::blobscan::types::BlockTimeBoundary,
    clients::{
        beacon::types::{BlockHeader, BlockId},
        blobscan::types::BlockchainSyncState,
    },
    context::CommonContext,
    slots_processor::{
        block_time_boundaries::{boundaries_between_ranges, ExecutionBlockRef, RangeEnds},
        error::SlotsProcessorError,
        send_block_time_boundaries, SlotsProcessor,
    },
};

use self::error::{SlotsChunksErrors, SynchronizerError};

pub mod error;

pub type SynchronizerResult = Result<(), SynchronizerError>;

#[async_trait]
#[cfg_attr(test, automock)]
pub trait CommonSynchronizer: Send + Sync {
    fn set_checkpoint(&mut self, checkpoint: Option<CheckpointType>);
    fn set_last_synced_block(&mut self, last_synced_block: Option<BlockHeader>);
    async fn sync_block(&mut self, block_id: BlockId) -> SynchronizerResult;
    async fn sync_slots(&mut self, initial_slot: u32, final_slot: u32) -> SynchronizerResult;
}

#[derive(Debug)]
pub struct SynchronizerBuilder {
    min_slots_per_thread: u32,
    checkpoint: Option<CheckpointType>,
    last_synced_block: Option<BlockHeader>,
}

pub struct Synchronizer {
    context: Box<dyn CommonContext>,
    min_slots_per_thread: u32,
    checkpoint: Option<CheckpointType>,
    last_synced_block: Option<BlockHeader>,
    /// The execution block that `last_synced_block` or a block before it made part of the
    /// chain last. Only when the synchronizer goes forward. The next processor starts from it, so
    /// that it does not get it again from the execution client.
    last_synced_execution_block: Option<ExecutionBlockRef>,
}

/// What the processor of one range of slots returns.
struct RangeOutcome {
    last_processed_block: Option<BlockHeader>,
    ends: RangeEnds,
    block_time_boundaries: Vec<BlockTimeBoundary>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CheckpointType {
    Lower,
    Upper,
}

impl Default for SynchronizerBuilder {
    fn default() -> Self {
        SynchronizerBuilder {
            min_slots_per_thread: 50,
            checkpoint: Some(CheckpointType::Upper),
            last_synced_block: None,
        }
    }
}

impl SynchronizerBuilder {
    pub fn new() -> Self {
        SynchronizerBuilder::default()
    }

    pub fn with_checkpoint(&mut self, checkpoint: Option<CheckpointType>) -> &mut Self {
        self.checkpoint = checkpoint;

        self
    }

    pub fn with_last_synced_block(&mut self, last_synced_block: BlockHeader) -> &mut Self {
        self.last_synced_block = Some(last_synced_block);

        self
    }

    pub fn build(&self, context: Box<dyn CommonContext>) -> Synchronizer {
        Synchronizer {
            context,
            min_slots_per_thread: self.min_slots_per_thread,
            checkpoint: self.checkpoint,
            last_synced_block: self.last_synced_block.clone(),
            last_synced_execution_block: None,
        }
    }
}

impl Synchronizer {
    async fn process_slots(&mut self, from_slot: u32, to_slot: u32) -> SynchronizerResult {
        let is_reverse_sync = to_slot < from_slot;
        let unprocessed_slots = to_slot.abs_diff(from_slot);
        let min_slots_per_thread = std::cmp::min(unprocessed_slots, self.min_slots_per_thread);
        let slots_per_thread = std::cmp::max(
            min_slots_per_thread,
            unprocessed_slots / self.context.syncing_settings().concurrency,
        );
        let num_threads = std::cmp::max(1, unprocessed_slots / slots_per_thread);
        let remaining_slots = unprocessed_slots % num_threads;

        let mut handles: Vec<JoinHandle<Result<RangeOutcome, SlotsProcessorError>>> = vec![];

        for i in 0..num_threads {
            let is_first_thread = i == 0;
            let is_last_thread = i == num_threads - 1;
            let thread_total_slots =
                slots_per_thread + if is_last_thread { remaining_slots } else { 0 };
            let thread_initial_slot = if is_reverse_sync {
                from_slot - i * slots_per_thread
            } else {
                from_slot + i * slots_per_thread
            };
            let thread_final_slot = if is_reverse_sync {
                thread_initial_slot - thread_total_slots
            } else {
                thread_initial_slot + thread_total_slots
            };

            let synchronizer_thread_span = tracing::debug_span!(
                parent:  &tracing::Span::current(),
                "thread",
                thread = i,
                chunk_initial_slot = thread_initial_slot,
                chunk_final_slot = thread_final_slot
            );

            let last_processed_block_header = if is_first_thread {
                self.last_synced_block.clone()
            } else {
                None
            };
            let mut slots_processor =
                SlotsProcessor::new(self.context.clone(), last_processed_block_header);

            if is_first_thread && !is_reverse_sync {
                slots_processor =
                    slots_processor.with_last_execution_block(self.last_synced_execution_block);
            }

            // The range with the oldest slots gets the parent of its oldest execution block from
            // the execution client. For the other ranges, the range before gives it (see below).
            let has_oldest_slots = if is_reverse_sync {
                is_last_thread
            } else {
                is_first_thread
            };

            if !has_oldest_slots {
                slots_processor = slots_processor.with_oldest_parent_from_caller();
            }

            let handle = tokio::spawn(
                async move {
                    slots_processor
                        .process_slots(thread_initial_slot, thread_final_slot)
                        .await?;

                    let first = slots_processor.first_execution_block();
                    let last = slots_processor.last_execution_block();
                    let ends = if is_reverse_sync {
                        RangeEnds {
                            oldest: last,
                            newest: first,
                        }
                    } else {
                        RangeEnds {
                            oldest: first,
                            newest: last,
                        }
                    };

                    Ok(RangeOutcome {
                        block_time_boundaries: slots_processor.take_block_time_boundaries(),
                        last_processed_block: slots_processor.last_processed_block,
                        ends,
                    })
                }
                .instrument(synchronizer_thread_span)
                .in_current_span(),
            );

            handles.push(handle);
        }

        let handle_outputs = join_all(handles).await;

        let mut errors = vec![];
        let mut last_thread_block: Option<BlockHeader> = None;
        let mut outcomes = vec![];

        for handle in handle_outputs {
            match handle {
                Ok(thread_result) => match thread_result {
                    Ok(outcome) => {
                        if let Some(block_header) = outcome.last_processed_block.clone() {
                            last_thread_block = Some(block_header);
                        }

                        outcomes.push(outcome);
                    }
                    Err(error) => errors.push(error),
                },
                Err(error) => {
                    let err = anyhow!("Synchronizer thread panicked: {:?}", error);

                    errors.push(err.into());
                }
            }
        }

        if !errors.is_empty() {
            return Err(SynchronizerError::FailedParallelSlotsProcessing {
                initial_slot: from_slot,
                final_slot: to_slot,
                chunk_errors: SlotsChunksErrors(errors),
            });
        }

        // All the ranges are complete, so all the slots of the chunk are indexed. Only now can
        // the block time boundaries be sent: Blobscan uses an hour when it has the boundaries at
        // its start and at its end, and an hour can be in more than one range.
        let ranges = if is_reverse_sync {
            outcomes
                .iter()
                .rev()
                .map(|outcome| outcome.ends)
                .collect::<Vec<_>>()
        } else {
            outcomes
                .iter()
                .map(|outcome| outcome.ends)
                .collect::<Vec<_>>()
        };
        let mut boundaries =
            boundaries_between_ranges(&ranges, self.context.network().fork_activation_times)
                .map_err(
                    |error| SynchronizerError::FailedBlockTimeBoundariesIndexing {
                        initial_slot: from_slot,
                        final_slot: to_slot,
                        error,
                    },
                )?;

        boundaries.extend(
            outcomes
                .iter_mut()
                .flat_map(|outcome| std::mem::take(&mut outcome.block_time_boundaries)),
        );
        boundaries.sort_by_key(|boundary| boundary.boundary_time);

        send_block_time_boundaries(self.context.as_ref(), boundaries)
            .await
            .map_err(
                |error| SynchronizerError::FailedBlockTimeBoundariesIndexing {
                    initial_slot: from_slot,
                    final_slot: to_slot,
                    error: error.into(),
                },
            )?;

        if let Some(last_thread_block) = last_thread_block {
            self.last_synced_block = Some(last_thread_block);
        }

        self.last_synced_execution_block = if is_reverse_sync {
            None
        } else {
            ranges.iter().rev().find_map(|range| range.newest)
        };

        Ok(())
    }

    async fn save_sync_progress(&self, last_synced_slot: u32) -> SynchronizerResult {
        let checkpointing_enabled = !self.context.syncing_settings().disable_checkpoints;

        if checkpointing_enabled {
            if let Some(checkpoint) = self.checkpoint {
                let mut last_lower_synced_slot = None;
                let mut last_upper_synced_slot = None;
                let mut last_upper_synced_block_root = None;
                let mut last_upper_synced_block_slot = None;

                if checkpoint == CheckpointType::Lower {
                    last_lower_synced_slot = last_synced_slot.into();
                } else if checkpoint == CheckpointType::Upper {
                    last_upper_synced_slot = last_synced_slot.into();
                    last_upper_synced_block_root =
                        self.last_synced_block.as_ref().map(|block| block.root);
                    last_upper_synced_block_slot =
                        self.last_synced_block.as_ref().map(|block| block.slot);
                }

                if let Err(error) = self
                    .context
                    .blobscan_client()
                    .update_sync_state(BlockchainSyncState {
                        last_finalized_block: None,
                        last_lower_synced_slot,
                        last_upper_synced_slot,
                        last_upper_synced_block_root,
                        last_upper_synced_block_slot,
                    })
                    .await
                {
                    let new_synced_slot = match last_lower_synced_slot.or(last_upper_synced_slot) {
                            Some(slot) => slot,
                            None => return Err(SynchronizerError::Other(anyhow!(
                                "Failed to get new last synced slot: last_lower_synced_slot and last_upper_synced_slot are both None"
                            )))
                        };

                    return Err(SynchronizerError::FailedSlotCheckpointSave {
                        slot: new_synced_slot,
                        error,
                    });
                }

                debug!(
                    new_last_lower_synced_slot = last_lower_synced_slot,
                    new_last_upper_synced_slot = last_upper_synced_slot,
                    "Sync progress saved. Last synced slot saved…"
                );
            }
        }

        Ok(())
    }
}

#[async_trait]
impl CommonSynchronizer for Synchronizer {
    fn set_checkpoint(&mut self, checkpoint: Option<CheckpointType>) {
        self.checkpoint = checkpoint;
    }

    fn set_last_synced_block(&mut self, last_synced_block: Option<BlockHeader>) {
        self.last_synced_block = last_synced_block;
        // The execution block of the new last synced block is not known.
        self.last_synced_execution_block = None;
    }

    async fn sync_block(&mut self, block_id: BlockId) -> SynchronizerResult {
        let mut slots_processor =
            SlotsProcessor::new(self.context.clone(), self.last_synced_block.clone())
                .with_last_execution_block(self.last_synced_execution_block);

        slots_processor.process_block(block_id).await?;

        let last_execution_block = slots_processor.last_execution_block();

        if let Some(block_header) = slots_processor.last_processed_block {
            self.save_sync_progress(block_header.slot).await?;
            self.last_synced_block = Some(block_header);
            self.last_synced_execution_block = last_execution_block;
        }

        Ok(())
    }

    async fn sync_slots(&mut self, initial_slot: u32, final_slot: u32) -> SynchronizerResult {
        let is_reverse_sync = final_slot < initial_slot;
        let mut current_slot = initial_slot;
        let mut unprocessed_slots = final_slot.abs_diff(current_slot);

        if unprocessed_slots == 1 {
            info!(slot = initial_slot, "Syncing {unprocessed_slots} slot…");
        } else {
            info!(
                initial_slot,
                final_slot, "Syncing {unprocessed_slots} slots…"
            );
        }

        while unprocessed_slots > 0 {
            let checkpoint_size = self.context.syncing_settings().checkpoint_size;
            let slots_chunk = std::cmp::min(unprocessed_slots, checkpoint_size);
            let initial_chunk_slot = current_slot;
            let final_chunk_slot = if is_reverse_sync {
                current_slot - slots_chunk
            } else {
                current_slot + slots_chunk
            };

            let sync_slots_chunk_span = tracing::debug_span!(
                parent: &tracing::Span::current(),
                "checkpoint",
                checkpoint_initial_slot = initial_chunk_slot,
                checkpoint_final_slot = final_chunk_slot
            );

            self.process_slots(initial_chunk_slot, final_chunk_slot)
                .instrument(sync_slots_chunk_span)
                .await?;

            let last_slot = if is_reverse_sync {
                final_chunk_slot + 1
            } else {
                final_chunk_slot - 1
            };

            self.save_sync_progress(last_slot).await?;

            current_slot = if is_reverse_sync {
                current_slot - slots_chunk
            } else {
                current_slot + slots_chunk
            };

            unprocessed_slots -= slots_chunk;
        }

        Ok(())
    }
}
