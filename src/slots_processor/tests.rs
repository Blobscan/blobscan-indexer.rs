//! `index_block` and the reorg path against mocked clients. Blocks of all forks get their raw
//! blobs from `/eth/v1/beacon/blobs`, and the indexer computes the KZG proofs. A Gloas block
//! indexes the payload of its parent, if the parent is full.

use std::sync::{atomic::AtomicBool, Arc, Mutex};

use alloy::{
    eips::eip4844::{kzg_to_versioned_hash, HeapBlob},
    network::Ethereum,
    providers::{Provider, ProviderBuilder},
    transports::mock::Asserter,
};
use c_kzg::{ethereum_kzg_settings, Blob as KzgBlob};
use serde_json::{json, Value};

use super::*;
use crate::{
    clients::execution::ExecutionBlockHeader,
    clients::{
        beacon::{
            types::{Block as BeaconBlock, BlockExecutionPayload, KzgCommitment},
            MockCommonBeaconClient,
        },
        blobscan::{
            types::{BlobscanBlock, BlockTimeBoundary},
            MockCommonBlobscanClient,
        },
    },
    context::{CommonContext, SyncingSettings},
    network::{Network, NetworkName},
    synchronizer::{error::SynchronizerError, CommonSynchronizer, SynchronizerBuilder},
    utils::kzg::{compute_blob_proof, PLACEHOLDER_PROOF},
};

const EXECUTION_BLOCK: &str = include_str!("test_data/sepolia_execution_block.json");
const SLOT: u32 = 11384159;

fn ready<T: Send + 'static>(
    value: T,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>> {
    Box::pin(std::future::ready(value))
}

#[derive(Clone)]
struct TestContext {
    beacon: Arc<MockCommonBeaconClient>,
    blobscan: Arc<MockCommonBlobscanClient>,
    provider: Arc<dyn Provider<Ethereum>>,
    network: Network,
    settings: Arc<SyncingSettings>,
}

impl CommonContext for TestContext {
    fn beacon_client(&self) -> &dyn crate::clients::beacon::CommonBeaconClient {
        self.beacon.as_ref()
    }

    fn blobscan_client(&self) -> &dyn crate::clients::blobscan::CommonBlobscanClient {
        self.blobscan.as_ref()
    }

    fn network(&self) -> &Network {
        &self.network
    }

    fn provider(&self) -> &dyn Provider<Ethereum> {
        self.provider.as_ref()
    }

    fn syncing_settings(&self) -> &SyncingSettings {
        &self.settings
    }
}

/// What the indexer sent to Blobscan for the blobs.
#[derive(Debug, Clone, PartialEq)]
struct IndexedBlob {
    commitment: B256,
    proof: B256x48,
    index: u32,
}
type B256x48 = alloy::primitives::FixedBytes<48>;

fn blob(seed: u8) -> HeapBlob {
    let mut bytes = vec![0u8; 131_072];

    for (i, chunk) in bytes.chunks_mut(32).enumerate() {
        chunk[1] = seed;
        chunk[2] = (i % 251) as u8;
    }

    HeapBlob::new(&bytes).unwrap()
}

fn commitment_of(blob: &HeapBlob) -> KzgCommitment {
    let kzg_blob = KzgBlob::from_bytes(blob.inner().as_ref()).unwrap();

    KzgCommitment::from_slice(
        ethereum_kzg_settings(0)
            .blob_to_kzg_commitment(&kzg_blob)
            .unwrap()
            .to_bytes()
            .as_ref(),
    )
}

/// The real sepolia block 11942470 (the payload of slot 11384159), trimmed to two blob
/// transactions, with their versioned hashes replaced by those of `commitments`.
fn execution_block_json(commitments: &[KzgCommitment]) -> Value {
    let mut block: Value = serde_json::from_str(EXECUTION_BLOCK).unwrap();

    for (tx, commitment) in block["transactions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(commitments)
    {
        tx["blobVersionedHashes"] = json!([kzg_to_versioned_hash(commitment.as_ref())]);
    }

    block
}

const PARENT_ROOT: B256 = B256::repeat_byte(0xbb);
const CHILD_ROOT: B256 = B256::repeat_byte(0xcc);
const PAYLOAD_HASH: B256 = B256::repeat_byte(0x07);
const OLDER_PAYLOAD_HASH: B256 = B256::repeat_byte(0x06);

/// A Gloas block at `SLOT` whose bid commits to `PAYLOAD_HASH` with `commitments`.
fn gloas_block(commitments: Vec<KzgCommitment>) -> BeaconBlock {
    BeaconBlock {
        blob_kzg_commitments: Some(commitments),
        execution_payload: Some(BlockExecutionPayload::Bid {
            block_hash: PAYLOAD_HASH,
            parent_block_hash: OLDER_PAYLOAD_HASH,
        }),
        parent_root: B256::repeat_byte(0x01),
        slot: SLOT,
    }
}

/// A Gloas child of the block at `PARENT_ROOT` whose bid builds on `parent_block_hash`. Its own
/// commitments must never be indexed with it.
fn gloas_child(parent_block_hash: B256) -> BeaconBlock {
    BeaconBlock {
        blob_kzg_commitments: Some(vec![commitment_of(&blob(99))]),
        execution_payload: Some(BlockExecutionPayload::Bid {
            block_hash: B256::repeat_byte(0x08),
            parent_block_hash,
        }),
        parent_root: PARENT_ROOT,
        slot: SLOT + 1,
    }
}

fn pre_gloas_block(commitments: Vec<KzgCommitment>) -> BeaconBlock {
    BeaconBlock {
        execution_payload: Some(BlockExecutionPayload::InBody {
            block_hash: PAYLOAD_HASH,
            block_number: 11942470,
            parent_hash: OLDER_PAYLOAD_HASH,
            timestamp: 1762364412,
        }),
        ..gloas_block(commitments)
    }
}

/// Makes `get_block` answer with `blocks`, by block root. Other roots are not found.
fn expect_blocks(beacon: &mut MockCommonBeaconClient, blocks: Vec<(B256, BeaconBlock)>) {
    beacon.expect_get_block().returning(move |block_id| {
        let block = blocks
            .iter()
            .find(|(root, _)| BlockId::Hash(*root) == block_id)
            .map(|(_, block)| block.clone());

        ready(Ok(block))
    });
}

/// A full Gloas parent at `PARENT_ROOT` with `commitments`, and its child at `CHILD_ROOT`.
fn expect_full_parent(beacon: &mut MockCommonBeaconClient, commitments: Vec<KzgCommitment>) {
    expect_blocks(
        beacon,
        vec![
            (PARENT_ROOT, gloas_block(commitments)),
            (CHILD_ROOT, gloas_child(PAYLOAD_HASH)),
        ],
    );
}

struct Harness {
    processor: SlotsProcessor,
    indexed: Arc<Mutex<Vec<Vec<IndexedBlob>>>>,
    provider_asserter: Asserter,
    payloads: Arc<Mutex<Vec<Value>>>,
}

fn receipt_json(tx: &Value, block: &Value) -> Value {
    json!({
        "transactionHash": tx["hash"],
        "blockHash": block["hash"],
        "blockNumber": block["number"],
        "gasUsed": "0x5208",
        "effectiveGasPrice": tx["gasPrice"],
        "status": "0x1",
    })
}

fn harness(beacon: MockCommonBeaconClient, execution_responses: Vec<Value>) -> Harness {
    let mut responses = vec![];
    for block in execution_responses {
        responses.push(block.clone());
        if let Some(txs) = block["transactions"].as_array() {
            responses.extend(txs.iter().map(|tx| receipt_json(tx, &block)));
        }
    }
    harness_with_receipts(beacon, responses)
}

fn harness_with_receipts(
    beacon: MockCommonBeaconClient,
    execution_responses: Vec<Value>,
) -> Harness {
    let indexed = Arc::new(Mutex::new(vec![]));
    let sink = indexed.clone();
    let mut blobscan = MockCommonBlobscanClient::new();

    let payloads = Arc::new(Mutex::new(vec![]));
    let payload_sink = payloads.clone();
    blobscan
        .expect_index()
        .returning(move |block, transactions, blobs| {
            payload_sink
                .lock()
                .unwrap()
                .push(json!({"block": block, "transactions": transactions}));
            sink.lock().unwrap().push(
                blobs
                    .iter()
                    .map(|b| IndexedBlob {
                        commitment: B256::from_slice(&b.commitment.as_slice()[..32]),
                        proof: b.proof,
                        index: b.index,
                    })
                    .collect(),
            );

            ready(Ok(()))
        });

    let provider_asserter = Asserter::new();

    for response in execution_responses {
        provider_asserter.push_success(&response);
    }

    let provider = ProviderBuilder::new().connect_mocked_client(provider_asserter.clone());
    let context = TestContext {
        beacon: Arc::new(beacon),
        blobscan: Arc::new(blobscan),
        provider: Arc::new(provider),
        network: Network {
            name: NetworkName::Devnet,
            chain_id: 11155111,
            dencun_fork_slot: 0,
            epoch: 0,
            fork_activation_times: &[],
        },
        settings: Arc::new(SyncingSettings {
            concurrency: 1,
            checkpoint_size: 1,
            disable_checkpoints: true,
        }),
    };

    Harness {
        processor: SlotsProcessor::new(Box::new(context), None),
        indexed,
        provider_asserter,
        payloads,
    }
}

fn proof_for(blob: &HeapBlob, commitment: &KzgCommitment) -> B256x48 {
    compute_blob_proof(blob, commitment).unwrap()
}

/// The child builds on the payload of its parent, so the parent is full: the child indexes the
/// payload, the blobs and the commitments of the parent.
#[tokio::test(start_paused = true)]
async fn gloas_block_indexes_the_payload_of_its_full_parent() {
    let blobs = vec![blob(1), blob(2)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let raw = blobs.clone();
    let mut beacon = MockCommonBeaconClient::new();

    expect_full_parent(&mut beacon, commitments.clone());
    beacon
        .expect_get_blobs()
        .withf(|block_id| *block_id == BlockId::Slot(SLOT))
        .times(1)
        .returning(move |_| ready(Ok(Some(raw.clone()))));

    let h = harness(beacon, vec![execution_block_json(&commitments)]);

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    let indexed = h.indexed.lock().unwrap();

    assert_eq!(indexed.len(), 1, "the block must be indexed exactly once");
    assert_eq!(indexed[0].len(), 2);
    let payloads = h.payloads.lock().unwrap();
    assert_eq!(payloads[0]["block"]["slot"], SLOT);
    assert_eq!(payloads[0]["block"]["baseFeePerGas"], "0x10");
    for tx in payloads[0]["transactions"].as_array().unwrap() {
        assert_eq!(tx["input"], "0x");
        assert_eq!(tx["gasUsed"], "0x5208");
        assert_eq!(tx["executionStatus"], "success");
        assert!(tx["effectiveGasPrice"].is_string());
    }

    for (i, indexed_blob) in indexed[0].iter().enumerate() {
        assert_eq!(indexed_blob.proof, proof_for(&blobs[i], &commitments[i]));
        assert_ne!(
            indexed_blob.proof, PLACEHOLDER_PROOF,
            "a real proof, not the infinity placeholder"
        );
    }
}

/// The child builds on an older payload, so the builder of the parent did not send its payload (or
/// it came too late). There is nothing to index, and the execution client is not asked.
#[tokio::test(start_paused = true)]
async fn gloas_block_with_an_empty_parent_indexes_nothing() {
    let commitments = vec![commitment_of(&blob(3))];
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(
        &mut beacon,
        vec![
            (PARENT_ROOT, gloas_block(commitments)),
            (CHILD_ROOT, gloas_child(OLDER_PAYLOAD_HASH)),
        ],
    );
    beacon.expect_get_blobs().never();

    let h = harness(beacon, vec![]);

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert!(h.indexed.lock().unwrap().is_empty());
}

/// The first Gloas block: the payload of its pre-Gloas parent was indexed with the parent.
#[tokio::test(start_paused = true)]
async fn first_gloas_block_does_not_index_its_pre_gloas_parent_again() {
    let commitments = vec![commitment_of(&blob(4))];
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(
        &mut beacon,
        vec![
            (PARENT_ROOT, pre_gloas_block(commitments)),
            (CHILD_ROOT, gloas_child(PAYLOAD_HASH)),
        ],
    );
    beacon.expect_get_blobs().never();

    let h = harness(beacon, vec![]);

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert!(h.indexed.lock().unwrap().is_empty());
}

/// The payload is part of the chain, but the execution client gets it a little after the beacon
/// node.
#[tokio::test(start_paused = true)]
async fn an_execution_client_that_is_a_little_behind_is_tried_again() {
    let blobs = vec![blob(5), blob(6)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let raw = blobs.clone();
    let mut beacon = MockCommonBeaconClient::new();

    expect_full_parent(&mut beacon, commitments.clone());
    beacon
        .expect_get_blobs()
        .returning(move |_| ready(Ok(Some(raw.clone()))));

    let mut responses = vec![Value::Null; RETRY_MAX_ATTEMPTS as usize - 1];
    responses.push(execution_block_json(&commitments));
    let h = harness(beacon, responses);

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_eq!(h.indexed.lock().unwrap().len(), 1);
}

/// The child shows that the payload is part of the chain. If the execution client does not know
/// it, the execution client is behind: this is an error, so that the block is tried again. It
/// must not be skipped as a payload that the builder did not send.
#[tokio::test(start_paused = true)]
async fn a_full_payload_that_the_execution_client_does_not_know_is_an_error() {
    let commitments = vec![commitment_of(&blob(7))];
    let mut beacon = MockCommonBeaconClient::new();

    expect_full_parent(&mut beacon, commitments);
    beacon.expect_get_blobs().never();

    let h = harness(beacon, vec![Value::Null; RETRY_MAX_ATTEMPTS as usize]);

    let err = h
        .processor
        .index_block(CHILD_ROOT)
        .await
        .expect_err("the block must not be skipped");

    assert!(format!("{err:?}").contains("not found"), "{err:?}");
    assert!(h.indexed.lock().unwrap().is_empty());
    assert!(
        h.provider_asserter.read_q().is_empty(),
        "every attempt must have asked the execution client"
    );
}

#[tokio::test(start_paused = true)]
async fn gloas_blob_that_does_not_match_its_commitment_is_rejected() {
    let blobs = [blob(8), blob(9)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    // Same count, but the node returned the blobs of another block at this slot (a reorg).
    let other_block_blobs = vec![blob(10), blob(11)];
    let mut beacon = MockCommonBeaconClient::new();

    expect_full_parent(&mut beacon, commitments.clone());
    beacon
        .expect_get_blobs()
        .returning(move |_| ready(Ok(Some(other_block_blobs.clone()))));

    let h = harness(beacon, vec![execution_block_json(&commitments)]);

    let err = h
        .processor
        .index_block(CHILD_ROOT)
        .await
        .expect_err("mismatched blobs must not be indexed");

    assert!(format!("{err:?}").contains("does not match"), "{err:?}");
    assert!(h.indexed.lock().unwrap().is_empty());
}

/// A pre-Gloas block indexes its own payload. It gets its blobs from the same endpoint as a
/// Gloas block, and its proofs are computed too.
#[tokio::test(start_paused = true)]
async fn pre_gloas_block_is_indexed_with_computed_proofs() {
    let blobs = vec![blob(12), blob(13)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let raw = blobs.clone();
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(
        &mut beacon,
        vec![(CHILD_ROOT, pre_gloas_block(commitments.clone()))],
    );
    beacon
        .expect_get_blobs()
        .times(1)
        .returning(move |_| ready(Ok(Some(raw.clone()))));

    let h = harness(beacon, vec![execution_block_json(&commitments)]);

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    let indexed = h.indexed.lock().unwrap();

    assert_eq!(indexed.len(), 1);

    for (i, indexed_blob) in indexed[0].iter().enumerate() {
        assert_eq!(indexed_blob.proof, proof_for(&blobs[i], &commitments[i]));
        assert_ne!(indexed_blob.proof, PLACEHOLDER_PROOF);
    }
}

/// The node gave fewer blobs than the block has commitments: the block at the slot changed.
#[tokio::test(start_paused = true)]
async fn blobs_that_do_not_match_the_commitment_count_are_rejected() {
    let blobs = [blob(14), blob(15)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let raw = vec![blobs[0].clone()];
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(
        &mut beacon,
        vec![(CHILD_ROOT, pre_gloas_block(commitments.clone()))],
    );
    beacon
        .expect_get_blobs()
        .returning(move |_| ready(Ok(Some(raw.clone()))));

    let h = harness(beacon, vec![execution_block_json(&commitments)]);

    let err = h
        .processor
        .index_block(CHILD_ROOT)
        .await
        .expect_err("a different number of blobs must not be indexed");

    assert!(format!("{err:?}").contains("possibly reorged"), "{err:?}");
    assert!(h.indexed.lock().unwrap().is_empty());
}

/// A Gloas chain from slot 10 to slot 13. A is full (B builds on its payload), B is empty (C
/// builds on the payload of A), and C is full (H builds on its payload).
fn gloas_chain() -> Vec<(B256, BeaconBlock)> {
    let block = |slot: u32, parent: u8, hash: u8, parent_hash: u8| BeaconBlock {
        blob_kzg_commitments: None,
        execution_payload: Some(BlockExecutionPayload::Bid {
            block_hash: B256::repeat_byte(hash),
            parent_block_hash: B256::repeat_byte(parent_hash),
        }),
        parent_root: B256::repeat_byte(parent),
        slot,
    };

    vec![
        (B256::repeat_byte(0xa0), block(10, 0x90, 0x0a, 0x09)),
        (B256::repeat_byte(0xb0), block(11, 0xa0, 0x0b, 0x0a)),
        (B256::repeat_byte(0xc0), block(12, 0xb0, 0x0c, 0x0a)),
        (B256::repeat_byte(0xd0), block(13, 0xc0, 0x0d, 0x0c)),
    ]
}

async fn canonical_path_to(blobscan_block: BlobscanBlock) -> Option<Vec<(B256, B256)>> {
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(&mut beacon, gloas_chain());

    let h = harness(beacon, vec![]);

    h.processor
        .get_canonical_block_path(&blobscan_block, B256::repeat_byte(0xd0))
        .await
        .unwrap()
        .map(|path| {
            path.iter()
                .map(|block| (block.root, block.execution_block_hash))
                .collect()
        })
}

/// The path has only the payloads that became part of the chain: C's payload (with H), not B's.
#[tokio::test]
async fn the_reorg_path_has_only_the_payloads_of_full_blocks() {
    let path = canonical_path_to(BlobscanBlock {
        hash: B256::repeat_byte(0x0a),
        number: 1,
        slot: 10,
    })
    .await;

    assert_eq!(
        path,
        Some(vec![(B256::repeat_byte(0xd0), B256::repeat_byte(0x0c))])
    );
}

/// B is empty, so its payload is not on the chain and is not a common ancestor.
#[tokio::test]
async fn the_payload_of_an_empty_block_is_not_a_common_ancestor() {
    let path = canonical_path_to(BlobscanBlock {
        hash: B256::repeat_byte(0x0b),
        number: 2,
        slot: 11,
    })
    .await;

    assert_eq!(path, None);
}

/// The head makes the payload of the Blobscan block part of the chain: it is the common ancestor,
/// and nothing must be forwarded.
#[tokio::test]
async fn the_payload_confirmed_by_the_head_is_a_common_ancestor() {
    let path = canonical_path_to(BlobscanBlock {
        hash: B256::repeat_byte(0x0c),
        number: 3,
        slot: 12,
    })
    .await;

    assert_eq!(path, Some(vec![]));
}

/// A block before Gloas does not need its parent to find its payload. Thus the match is found
/// also when the beacon node does not have the parent (for example, a checkpoint-synced node).
#[tokio::test]
async fn a_pre_gloas_match_does_not_need_the_parent() {
    let head_root = B256::repeat_byte(0xe0);
    let mut beacon = MockCommonBeaconClient::new();

    // The parent of the head is not in the list, so the beacon node does not find it.
    expect_blocks(&mut beacon, vec![(head_root, pre_gloas_block(vec![]))]);

    let h = harness(beacon, vec![]);

    let path = h
        .processor
        .get_canonical_block_path(
            &BlobscanBlock {
                hash: PAYLOAD_HASH,
                number: 11942470,
                slot: SLOT,
            },
            head_root,
        )
        .await
        .unwrap();

    assert_eq!(path.map(|path| path.len()), Some(0));
}

/// Indexes the blocks of `gloas_chain` at `roots`, in that order, and returns how many blocks
/// the processor got from the beacon node.
async fn beacon_requests_to_index(roots: &[u8]) -> usize {
    let requests = Arc::new(Mutex::new(0));
    let counter = requests.clone();
    let blocks = gloas_chain();
    let mut beacon = MockCommonBeaconClient::new();

    beacon.expect_get_block().returning(move |block_id| {
        *counter.lock().unwrap() += 1;

        let block = blocks
            .iter()
            .find(|(root, _)| BlockId::Hash(*root) == block_id)
            .map(|(_, block)| block.clone());

        ready(Ok(block))
    });

    let h = harness(beacon, vec![]);

    for root in roots {
        h.processor
            .index_block(B256::repeat_byte(*root))
            .await
            .unwrap();
    }

    let count = *requests.lock().unwrap();

    count
}

/// Forward: the parent of each block is the block before it, so the processor gets it only one
/// time.
#[tokio::test]
async fn going_forward_gets_each_block_one_time() {
    assert_eq!(beacon_requests_to_index(&[0xb0, 0xc0, 0xd0]).await, 4);
}

/// Back: the next block is the parent of the block before it, so the processor gets it only one
/// time.
#[tokio::test]
async fn going_back_gets_each_block_one_time() {
    assert_eq!(beacon_requests_to_index(&[0xd0, 0xc0, 0xb0]).await, 4);
}

/// A Gloas block for the reorg tests, with no blobs: `root`, `slot` and `parent` root, and the
/// `hash` and `parent_hash` of its bid. Each byte stands for a 32-byte value.
fn bid_block(root: u8, slot: u32, parent: u8, hash: u8, parent_hash: u8) -> (B256, BeaconBlock) {
    (
        B256::repeat_byte(root),
        BeaconBlock {
            blob_kzg_commitments: None,
            execution_payload: Some(BlockExecutionPayload::Bid {
                block_hash: B256::repeat_byte(hash),
                parent_block_hash: B256::repeat_byte(parent_hash),
            }),
            parent_root: B256::repeat_byte(parent),
            slot,
        },
    )
}

fn header(root: u8, parent: u8, slot: u32) -> BlockHeader {
    BlockHeader {
        root: B256::repeat_byte(root),
        parent_root: B256::repeat_byte(parent),
        slot,
    }
}

/// What the processor sent to Blobscan in a reorg test.
#[derive(Debug, Default)]
struct ReorgOutcome {
    /// The calls to `handle_reorg`, as (rewound, forwarded).
    calls: Vec<(Vec<B256>, Vec<B256>)>,
    boundaries: Vec<BlockTimeBoundary>,
}

/// Runs `process_block_header` for `new_head`, after the processor processed `old_head`.
/// Blobscan has the payloads in `blobscan_blocks`, as (slot, hash). The execution client answers
/// `eth_getBlockByHash` with `execution_blocks`, in that order (see `execution_header`).
async fn handle_reorg(
    chain: Vec<(B256, BeaconBlock)>,
    blobscan_blocks: Vec<(u32, u8)>,
    execution_blocks: Vec<Value>,
    old_head: BlockHeader,
    new_head: BlockHeader,
) -> ReorgOutcome {
    handle_reorg_after(
        chain,
        blobscan_blocks,
        execution_blocks,
        old_head,
        None,
        new_head,
    )
    .await
}

/// `handle_reorg`, for a processor whose last execution block is `last_execution_block`.
async fn handle_reorg_after(
    chain: Vec<(B256, BeaconBlock)>,
    blobscan_blocks: Vec<(u32, u8)>,
    execution_blocks: Vec<Value>,
    old_head: BlockHeader,
    last_execution_block: Option<ExecutionBlockHeader>,
    new_head: BlockHeader,
) -> ReorgOutcome {
    let mut beacon = MockCommonBeaconClient::new();
    let mut blobscan = MockCommonBlobscanClient::new();
    let calls = Arc::new(Mutex::new(vec![]));
    let sink = calls.clone();

    expect_blocks(&mut beacon, chain);
    blobscan.expect_get_block().returning(move |slot| {
        let block = blobscan_blocks
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|(slot, hash)| BlobscanBlock {
                hash: B256::repeat_byte(*hash),
                number: *slot,
                slot: *slot,
            });

        ready(Ok(block))
    });
    blobscan
        .expect_handle_reorg()
        .returning(move |rewound, forwarded| {
            sink.lock().unwrap().push((rewound, forwarded));

            ready(Ok(()))
        });
    // The processor finds the boundaries. Only the synchronizer sends them.
    blobscan.expect_index_block_time_boundaries().never();
    // The blocks in these tests have no blobs, so nothing is indexed.
    blobscan.expect_index().never();

    let asserter = Asserter::new();

    for block in &execution_blocks {
        asserter.push_success(block);
    }

    let context = TestContext {
        beacon: Arc::new(beacon),
        blobscan: Arc::new(blobscan),
        provider: Arc::new(ProviderBuilder::new().connect_mocked_client(asserter.clone())),
        network: Network {
            name: NetworkName::Devnet,
            chain_id: 11155111,
            dencun_fork_slot: 0,
            epoch: 0,
            fork_activation_times: &[],
        },
        settings: Arc::new(SyncingSettings {
            concurrency: 1,
            checkpoint_size: 1,
            disable_checkpoints: true,
        }),
    };
    let mut processor = SlotsProcessor::new(Box::new(context), Some(old_head))
        .with_last_execution_block(last_execution_block);

    processor
        .process_block_header(new_head, Direction::Forward)
        .await
        .unwrap();

    assert!(
        asserter.read_q().is_empty(),
        "the processor must ask for all the execution blocks"
    );

    let calls = calls.lock().unwrap().clone();
    let boundaries = processor.take_block_time_boundaries();

    ReorgOutcome { calls, boundaries }
}

async fn handle_reorg_calls(
    chain: Vec<(B256, BeaconBlock)>,
    blobscan_blocks: Vec<(u32, u8)>,
    execution_blocks: Vec<Value>,
    old_head: BlockHeader,
    new_head: BlockHeader,
) -> Vec<(Vec<B256>, Vec<B256>)> {
    handle_reorg(chain, blobscan_blocks, execution_blocks, old_head, new_head)
        .await
        .calls
}

/// An `eth_getBlockByHash` result with the fields that the boundaries need. Each byte stands for
/// a 32-byte hash.
fn execution_header(hash: u8, parent_hash: u8, number: u64, timestamp: u64) -> Value {
    json!({
        "hash": B256::repeat_byte(hash),
        "parentHash": B256::repeat_byte(parent_hash),
        "number": format!("{number:#x}"),
        "timestamp": format!("{timestamp:#x}"),
    })
}

// 2025-12-09T14:00:00Z.
const HOUR: u64 = 1765288800;

/// The old chain is A <- B <- C (old head), and B builds on the payload of A. Blobscan has the
/// payloads of A (slot 10) and B (slot 11).
///
/// The new chain is A <- B <- C1 <- D1 <- E1 (new head). C1 builds on the payload of A, so B is
/// empty on the new chain. D1 and E1 make C1 and D1 full.
///
/// The payload of B must be rewound, and the payloads of C1 and D1 must be forwarded, the
/// oldest first.
#[tokio::test(start_paused = true)]
async fn a_reorg_that_empties_a_block_rewinds_its_payload() {
    let chain = vec![
        bid_block(0xa0, 10, 0x90, 0x0a, 0x09),
        bid_block(0xb0, 11, 0xa0, 0x0b, 0x0a),
        bid_block(0xc0, 12, 0xb0, 0x0c, 0x0b),
        bid_block(0xc1, 12, 0xb0, 0x1c, 0x0a),
        bid_block(0xd1, 13, 0xc1, 0x1d, 0x1c),
        bid_block(0xe1, 14, 0xd1, 0x1e, 0x1d),
    ];

    let outcome = handle_reorg(
        chain,
        vec![(10, 0x0a), (11, 0x0b)],
        // The forwarded D1 makes C1 part of the chain, and C1 is the first block of the hour. The
        // processor has no execution block yet, so it also asks for the parent of C1 (A). Then
        // E1 makes D1 part of the chain.
        vec![
            execution_header(0x1c, 0x0a, 3, HOUR + 12),
            execution_header(0x0a, 0x09, 1, HOUR - 12),
            execution_header(0x1d, 0x1c, 4, HOUR + 24),
        ],
        header(0xc0, 0xb0, 12),
        header(0xe1, 0xd1, 14),
    )
    .await;

    // The boundary of the hour is sent again, with the block of the new chain.
    assert_eq!(
        outcome.boundaries,
        vec![BlockTimeBoundary {
            boundary_time: HOUR,
            block_number: 1,
            block_hash: B256::repeat_byte(0x0a),
            block_timestamp: HOUR - 12,
        }]
    );
    assert_eq!(
        outcome.calls,
        vec![(
            vec![B256::repeat_byte(0x0b)],
            vec![B256::repeat_byte(0x1c), B256::repeat_byte(0x1d)]
        )]
    );
}

/// The same reorg, after the processor made the payload of B part of the chain. B is not on the
/// new chain, so the forwarded C1 does not build on it. This is not an execution gap: the
/// processor gets the parent of C1 from the execution client.
#[tokio::test(start_paused = true)]
async fn a_reorg_does_not_compare_the_new_blocks_with_the_old_chain() {
    let chain = vec![
        bid_block(0xa0, 10, 0x90, 0x0a, 0x09),
        bid_block(0xb0, 11, 0xa0, 0x0b, 0x0a),
        bid_block(0xc0, 12, 0xb0, 0x0c, 0x0b),
        bid_block(0xc1, 12, 0xb0, 0x1c, 0x0a),
        bid_block(0xd1, 13, 0xc1, 0x1d, 0x1c),
        bid_block(0xe1, 14, 0xd1, 0x1e, 0x1d),
    ];
    let payload_of_b = ExecutionBlockHeader {
        hash: B256::repeat_byte(0x0b),
        parent_hash: B256::repeat_byte(0x0a),
        number: 2,
        timestamp: HOUR - 6,
    };

    let outcome = handle_reorg_after(
        chain,
        vec![(10, 0x0a), (11, 0x0b)],
        vec![
            execution_header(0x1c, 0x0a, 3, HOUR + 12),
            execution_header(0x0a, 0x09, 1, HOUR - 12),
            execution_header(0x1d, 0x1c, 4, HOUR + 24),
        ],
        header(0xc0, 0xb0, 12),
        Some(payload_of_b),
        header(0xe1, 0xd1, 14),
    )
    .await;

    assert_eq!(
        outcome.boundaries,
        vec![BlockTimeBoundary {
            boundary_time: HOUR,
            block_number: 1,
            block_hash: B256::repeat_byte(0x0a),
            block_timestamp: HOUR - 12,
        }]
    );
}

/// The old head C and the new head C2 are children of B, and both build on the payload of B.
/// Blobscan already has that payload, so there is nothing to rewind or forward.
#[tokio::test(start_paused = true)]
async fn a_reorg_to_a_sibling_that_keeps_the_parent_full_does_nothing() {
    let chain = vec![
        bid_block(0xa0, 10, 0x90, 0x0a, 0x09),
        bid_block(0xb0, 11, 0xa0, 0x0b, 0x0a),
        bid_block(0xc0, 12, 0xb0, 0x0c, 0x0b),
        bid_block(0xc2, 12, 0xb0, 0x2c, 0x0b),
    ];

    let calls = handle_reorg_calls(
        chain,
        vec![(10, 0x0a), (11, 0x0b)],
        // C2 makes B part of the chain. The processor also asks for the parent of B.
        vec![
            execution_header(0x0b, 0x0a, 2, HOUR + 24),
            execution_header(0x0a, 0x09, 1, HOUR + 12),
        ],
        header(0xc0, 0xb0, 12),
        header(0xc2, 0xb0, 12),
    )
    .await;

    assert!(calls.is_empty(), "{calls:?}");
}

/// A route memory of its own, so tests do not share the process wide one.
fn route_memory(raw_first: bool) -> &'static AtomicBool {
    Box::leak(Box::new(AtomicBool::new(raw_first)))
}

/// Mocks for one pre-Gloas block with two blobs, and a harness that uses `memory`.
fn route_harness(
    memory: &'static AtomicBool,
    mock_routes: impl FnOnce(&mut MockCommonBeaconClient),
) -> (Harness, Vec<HeapBlob>, Vec<KzgCommitment>) {
    let blobs = vec![blob(21), blob(22)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let mut beacon = MockCommonBeaconClient::new();

    expect_blocks(
        &mut beacon,
        vec![(CHILD_ROOT, pre_gloas_block(commitments.clone()))],
    );
    mock_routes(&mut beacon);

    let mut h = harness(beacon, vec![execution_block_json(&commitments)]);

    h.processor = h.processor.with_route_memory(memory);

    (h, blobs, commitments)
}

fn assert_indexed_with_real_proofs(h: &Harness, blobs: &[HeapBlob], commitments: &[KzgCommitment]) {
    let indexed = h.indexed.lock().unwrap();

    assert_eq!(indexed.len(), 1, "the block must be indexed exactly once");
    assert_eq!(indexed[0].len(), 2);

    for (i, indexed_blob) in indexed[0].iter().enumerate() {
        assert_eq!(indexed_blob.proof, proof_for(&blobs[i], &commitments[i]));
    }
}

/// The node answers 404 on `/blobs` (a gnosis node): the sidecars route gives the blobs, and the
/// indexer asks that route first from then on.
#[tokio::test(start_paused = true)]
async fn blobs_route_404_falls_back_to_sidecars_and_remembers_it() {
    let memory = route_memory(true);
    let raw = vec![blob(21), blob(22)];
    let (h, blobs, commitments) = route_harness(memory, |beacon| {
        beacon
            .expect_get_blobs()
            .times(1)
            .returning(|_| ready(Ok(None)));
        beacon
            .expect_get_blob_sidecar_blobs()
            .times(1)
            .returning(move |_| ready(Ok(Some(raw.clone()))));
    });

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(!memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// With the memory on sidecars, the `/blobs` route is not asked at all while sidecars work.
#[tokio::test(start_paused = true)]
async fn remembered_sidecars_route_is_asked_first() {
    let memory = route_memory(false);
    let raw = vec![blob(21), blob(22)];
    let (h, blobs, commitments) = route_harness(memory, |beacon| {
        beacon.expect_get_blobs().never();
        beacon
            .expect_get_blob_sidecar_blobs()
            .times(1)
            .returning(move |_| ready(Ok(Some(raw.clone()))));
    });

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(!memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// A node that serves `/blobs` never gets a sidecars request (a sepolia node answers 404 there).
#[tokio::test(start_paused = true)]
async fn working_blobs_route_does_not_touch_sidecars() {
    let memory = route_memory(true);
    let raw = vec![blob(21), blob(22)];
    let (h, blobs, commitments) = route_harness(memory, |beacon| {
        beacon
            .expect_get_blobs()
            .times(1)
            .returning(move |_| ready(Ok(Some(raw.clone()))));
        beacon.expect_get_blob_sidecar_blobs().never();
    });

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// The remembered route stops working (the node changed): the other one takes over.
#[tokio::test(start_paused = true)]
async fn remembered_route_that_stops_working_switches_back() {
    let memory = route_memory(false);
    let raw = vec![blob(21), blob(22)];
    let (h, blobs, commitments) = route_harness(memory, |beacon| {
        beacon
            .expect_get_blob_sidecar_blobs()
            .times(1)
            .returning(|_| ready(Ok(None)));
        beacon
            .expect_get_blobs()
            .times(1)
            .returning(move |_| ready(Ok(Some(raw.clone()))));
    });

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// Expects `times` requests for the blobs of `block_id` on one route: `/eth/v1/beacon/blobs` if
/// `raw` is true, `/eth/v1/beacon/blob_sidecars` if not. Each request gets the result of `respond`.
fn expect_blobs_request(
    beacon: &mut MockCommonBeaconClient,
    raw: bool,
    block_id: BlockId,
    times: usize,
    respond: impl Fn() -> crate::clients::common::ClientResult<Option<Vec<HeapBlob>>> + Send + 'static,
) {
    if raw {
        beacon
            .expect_get_blobs()
            .withf(move |id| *id == block_id)
            .times(times)
            .returning(move |_| ready(respond()));
    } else {
        beacon
            .expect_get_blob_sidecar_blobs()
            .withf(move |id| *id == block_id)
            .times(times)
            .returning(move |_| ready(respond()));
    }
}

/// The node gives an empty list by slot, but gives the blobs by block root (on 2026-11-09,
/// Lighthouse v8.3.0-rc.0 on Sepolia did this after the Gloas fork). The indexer gets them by the
/// root of the full parent, the block that has the payload, and does not wait to retry.
#[tokio::test(start_paused = true)]
async fn gloas_blobs_missing_by_slot_are_fetched_by_the_parent_block_root() {
    let blobs = vec![blob(31), blob(32)];
    let commitments: Vec<_> = blobs.iter().map(commitment_of).collect();
    let raw = blobs.clone();
    let mut beacon = MockCommonBeaconClient::new();

    expect_full_parent(&mut beacon, commitments.clone());
    expect_blobs_request(&mut beacon, true, BlockId::Slot(SLOT), 1, || {
        Ok(Some(vec![]))
    });
    expect_blobs_request(&mut beacon, false, BlockId::Slot(SLOT), 1, || Ok(None));
    expect_blobs_request(
        &mut beacon,
        true,
        BlockId::Hash(PARENT_ROOT),
        1,
        move || Ok(Some(raw.clone())),
    );

    let memory = route_memory(true);
    let mut h = harness(beacon, vec![execution_block_json(&commitments)]);

    h.processor = h.processor.with_route_memory(memory);

    let started = tokio::time::Instant::now();

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert_eq!(started.elapsed(), Duration::ZERO, "no retry delay");
    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// Blobs by block root are not the correct blobs: the block is not indexed.
#[tokio::test(start_paused = true)]
async fn blobs_by_block_root_are_verified_against_the_commitments() {
    let memory = route_memory(true);
    let (h, _, _) = route_harness(memory, |beacon| {
        expect_blobs_request(beacon, true, BlockId::Slot(SLOT), 1, || Ok(Some(vec![])));
        expect_blobs_request(beacon, false, BlockId::Slot(SLOT), 1, || Ok(None));
        expect_blobs_request(beacon, true, BlockId::Hash(CHILD_ROOT), 1, || {
            Ok(Some(vec![blob(41), blob(42)]))
        });
    });

    let err = h
        .processor
        .index_block(CHILD_ROOT)
        .await
        .expect_err("blobs that do not match the commitments must not be indexed");

    assert!(format!("{err:?}").contains("does not match"), "{err:?}");
    assert!(h.indexed.lock().unwrap().is_empty());
}

/// A node that is not a supernode gives an error for blobs by block root (#146). The error
/// counts as no blobs: the fetch waits and tries again, and gets the blobs by slot.
#[tokio::test(start_paused = true)]
async fn block_root_error_waits_and_retries_the_slot() {
    let memory = route_memory(true);
    let raw = vec![blob(21), blob(22)];
    let slot_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (h, blobs, commitments) = route_harness(memory, |beacon| {
        let cannot_rebuild =
            || Err(anyhow!("Insufficient data columns to reconstruct blobs").into());

        expect_blobs_request(beacon, true, BlockId::Slot(SLOT), 2, move || {
            let attempt = slot_attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            Ok(Some(if attempt == 0 { vec![] } else { raw.clone() }))
        });
        expect_blobs_request(beacon, false, BlockId::Slot(SLOT), 1, || Ok(None));
        expect_blobs_request(beacon, true, BlockId::Hash(CHILD_ROOT), 1, cannot_rebuild);
        expect_blobs_request(beacon, false, BlockId::Hash(CHILD_ROOT), 1, cannot_rebuild);
    });

    let started = tokio::time::Instant::now();

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    assert!(
        started.elapsed() >= RETRY_DELAY,
        "the fetch must wait before it tries again"
    );
    assert_indexed_with_real_proofs(&h, &blobs, &commitments);
    assert!(memory.load(std::sync::atomic::Ordering::Relaxed));
}

/// No route has the blobs, by slot or by block root: the fetch retries all of them, then fails
/// and indexes nothing.
#[tokio::test(start_paused = true)]
async fn no_route_or_block_id_has_blobs_fails_after_retrying_all() {
    let memory = route_memory(true);
    let (h, _, _) = route_harness(memory, |beacon| {
        for block_id in [BlockId::Slot(SLOT), BlockId::Hash(CHILD_ROOT)] {
            for raw in [true, false] {
                expect_blobs_request(
                    beacon,
                    raw,
                    block_id.clone(),
                    RETRY_MAX_ATTEMPTS as usize,
                    || Ok(None),
                );
            }
        }
    });

    let err = h
        .processor
        .index_block(CHILD_ROOT)
        .await
        .expect_err("no blobs anywhere");

    assert!(format!("{err:?}").contains("Blobs not found"), "{err:?}");
    assert!(h.indexed.lock().unwrap().is_empty());
}

fn fee_harness(receipt_changes: impl FnOnce(&mut Value), null_attempts: usize) -> Harness {
    let raw = vec![blob(42)];
    let commitments: Vec<_> = raw.iter().map(commitment_of).collect();
    let mut beacon = MockCommonBeaconClient::new();
    expect_blocks(
        &mut beacon,
        vec![(CHILD_ROOT, pre_gloas_block(commitments.clone()))],
    );
    beacon
        .expect_get_blobs()
        .returning(move |_| ready(Ok(Some(raw.clone()))));
    let mut block = execution_block_json(&commitments);
    block["transactions"].as_array_mut().unwrap().truncate(1);
    block["transactions"][0]["input"] = json!("0x001234");
    let mut receipt = receipt_json(&block["transactions"][0], &block);
    receipt_changes(&mut receipt);
    let mut responses = vec![block];
    responses.extend(vec![Value::Null; null_attempts]);
    responses.push(receipt);
    harness_with_receipts(beacon, responses)
}

#[tokio::test(start_paused = true)]
async fn indexes_receipt_fees_and_calldata_even_when_execution_fails() {
    let h = fee_harness(
        |r| {
            r["status"] = json!("0x0");
            r["effectiveGasPrice"] = json!("0x20");
        },
        0,
    );
    h.processor.index_block(CHILD_ROOT).await.unwrap();
    let payloads = h.payloads.lock().unwrap();
    let payload = &payloads[0];
    assert_eq!(payload["block"]["baseFeePerGas"], "0x10");
    let tx = &payload["transactions"][0];
    assert_eq!(tx["gasUsed"], "0x5208");
    assert_eq!(tx["effectiveGasPrice"], "0x20");
    assert_eq!(tx["input"], "0x001234");
    assert_eq!(tx["executionStatus"], "failed");
    assert_ne!(tx["effectiveGasPrice"], tx["gasPrice"]);
}

#[tokio::test(start_paused = true)]
async fn retries_a_receipt_that_is_not_yet_available() {
    let h = fee_harness(|_| {}, RECEIPT_RETRY_DELAYS.len());
    h.processor.index_block(CHILD_ROOT).await.unwrap();
    assert_eq!(h.payloads.lock().unwrap().len(), 1);
    assert!(h.provider_asserter.read_q().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_receipt_prevents_indexing() {
    let h = fee_harness(|_| {}, RECEIPT_RETRY_DELAYS.len() + 1);
    let started = tokio::time::Instant::now();
    let err = h.processor.index_block(CHILD_ROOT).await.unwrap_err();
    // Every delay was waited: the node had the whole time to catch up.
    assert_eq!(
        started.elapsed(),
        RECEIPT_RETRY_DELAYS.iter().sum::<Duration>()
    );
    assert!(format!("{err:?}").contains("Receipt for transaction"));
    assert!(h.payloads.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn rejects_receipts_from_another_transaction_or_block() {
    // A receipt with another block hash is not rejected at once: the receipts of the block come
    // by its hash (see the `*_by_block_hash` tests).
    for field in ["transactionHash", "blockNumber"] {
        let h = fee_harness(
            |r| {
                r[field] = if field == "blockNumber" {
                    json!("0x1")
                } else {
                    json!(B256::ZERO)
                };
            },
            0,
        );
        let err = h.processor.index_block(CHILD_ROOT).await.unwrap_err();
        assert!(
            format!("{err:?}").contains("Receipt does not match"),
            "{err:?}"
        );
        assert!(h.payloads.lock().unwrap().is_empty());
    }
}

/// After a reorg, the node gives the receipt of the transaction in the block that the reorg
/// removed. `block_receipts` gives the responses to `eth_getBlockReceipts`, from the correct
/// receipt.
fn stale_receipt_harness(block_receipts: impl FnOnce(Value) -> Vec<Value>) -> Harness {
    let mut correct = None;
    let h = fee_harness(
        |r| {
            correct = Some(r.clone());
            r["blockHash"] = json!(B256::repeat_byte(0xee));
        },
        0,
    );
    for response in block_receipts(correct.unwrap()) {
        h.provider_asserter.push_success(&response);
    }
    h
}

#[tokio::test(start_paused = true)]
async fn gets_the_receipts_by_block_hash_when_a_receipt_is_from_another_block() {
    let h = stale_receipt_harness(|correct| {
        let other_tx = json!({
            "transactionHash": B256::repeat_byte(0x77),
            "blockHash": correct["blockHash"],
            "blockNumber": correct["blockNumber"],
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x10",
            "status": "0x1",
        });
        // The node does not know the block yet, then gives all the receipts of the block.
        vec![Value::Null, json!([other_tx, correct])]
    });

    h.processor.index_block(CHILD_ROOT).await.unwrap();

    let payloads = h.payloads.lock().unwrap();
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["transactions"][0]["gasUsed"], "0x5208");
    assert!(h.provider_asserter.read_q().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_block_receipts_by_block_hash_prevent_indexing() {
    let h = stale_receipt_harness(|_| vec![Value::Null; RECEIPT_RETRY_DELAYS.len() + 1]);

    let err = h.processor.index_block(CHILD_ROOT).await.unwrap_err();

    assert!(format!("{err:?}").contains("Receipts of block"), "{err:?}");
    assert!(h.payloads.lock().unwrap().is_empty());
    assert!(h.provider_asserter.read_q().is_empty());
}

#[tokio::test(start_paused = true)]
async fn block_receipts_by_block_hash_without_the_transaction_prevent_indexing() {
    let h = stale_receipt_harness(|_| vec![json!([])]);

    let err = h.processor.index_block(CHILD_ROOT).await.unwrap_err();

    assert!(
        format!("{err:?}").contains("not in the receipts of block"),
        "{err:?}"
    );
    assert!(h.payloads.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn block_receipts_by_block_hash_from_another_block_are_rejected() {
    let h = stale_receipt_harness(|mut correct| {
        correct["blockNumber"] = json!("0x1");
        vec![json!([correct])]
    });

    let err = h.processor.index_block(CHILD_ROOT).await.unwrap_err();

    assert!(
        format!("{err:?}").contains("Receipt does not match"),
        "{err:?}"
    );
    assert!(h.payloads.lock().unwrap().is_empty());
    // The receipt that is rejected is the one by block hash, not the first one.
    assert!(h.provider_asserter.read_q().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_receipt_price_is_not_treated_as_zero() {
    let h = fee_harness(
        |r| {
            r.as_object_mut().unwrap().remove("effectiveGasPrice");
        },
        0,
    );
    assert!(h.processor.index_block(CHILD_ROOT).await.is_err());
    assert!(h.payloads.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_or_invalid_receipt_status_prevents_indexing() {
    for status in [None, Some(json!("0x2")), Some(Value::Null)] {
        let h = fee_harness(
            |r| {
                if let Some(status) = status {
                    r["status"] = status;
                } else {
                    r.as_object_mut().unwrap().remove("status");
                }
            },
            0,
        );
        assert!(h.processor.index_block(CHILD_ROOT).await.is_err());
        assert!(h.payloads.lock().unwrap().is_empty());
    }
}

/// A pre-Gloas block without blobs: `root`, `slot` and `parent` root, and the `hash`,
/// `parent_hash`, number and timestamp of its payload. Each byte stands for a 32-byte value.
fn payload_block(
    root: u8,
    slot: u32,
    parent: u8,
    hash: u8,
    parent_hash: u8,
    timestamp: u64,
) -> (B256, BeaconBlock) {
    (
        B256::repeat_byte(root),
        BeaconBlock {
            blob_kzg_commitments: None,
            execution_payload: Some(BlockExecutionPayload::InBody {
                block_hash: B256::repeat_byte(hash),
                block_number: hash as u32,
                parent_hash: B256::repeat_byte(parent_hash),
                timestamp,
            }),
            parent_root: B256::repeat_byte(parent),
            slot,
        },
    )
}

struct BoundaryHarness {
    processor: SlotsProcessor,
    asserter: Asserter,
}

/// A processor for `chain`, whose blocks have no blobs (see `boundary_context`).
fn boundary_harness(
    chain: Vec<(B256, BeaconBlock)>,
    execution_blocks: Vec<Value>,
    fork_activation_times: &'static [u64],
) -> BoundaryHarness {
    let (context, _, asserter) = boundary_context(
        chain,
        execution_blocks,
        fork_activation_times,
        SyncingSettings {
            concurrency: 1,
            checkpoint_size: 1,
            disable_checkpoints: true,
        },
    );

    BoundaryHarness {
        processor: SlotsProcessor::new(Box::new(context), None),
        asserter,
    }
}

/// A context for `chain`, whose blocks have no blobs. The beacon node finds the blocks by root
/// and their headers by slot or root. The execution client answers `eth_getBlockByHash` and
/// `eth_getBlockByNumber` with `execution_blocks`, in that order. Each call that sends boundaries
/// is kept.
#[allow(clippy::type_complexity)]
fn boundary_context(
    chain: Vec<(B256, BeaconBlock)>,
    execution_blocks: Vec<Value>,
    fork_activation_times: &'static [u64],
    settings: SyncingSettings,
) -> (
    TestContext,
    Arc<Mutex<Vec<Vec<BlockTimeBoundary>>>>,
    Asserter,
) {
    let mut beacon = MockCommonBeaconClient::new();
    let mut blobscan = MockCommonBlobscanClient::new();
    let boundaries = Arc::new(Mutex::new(vec![]));
    let sink = boundaries.clone();
    let headers = chain
        .iter()
        .map(|(root, block)| BlockHeader {
            root: *root,
            parent_root: block.parent_root,
            slot: block.slot,
        })
        .collect::<Vec<_>>();

    expect_blocks(&mut beacon, chain);
    beacon.expect_get_block_header().returning(move |block_id| {
        let header = headers
            .iter()
            .find(|header| {
                BlockId::Slot(header.slot) == block_id || BlockId::Hash(header.root) == block_id
            })
            .cloned();

        ready(Ok(header))
    });
    blobscan
        .expect_index_block_time_boundaries()
        .returning(move |boundaries| {
            sink.lock().unwrap().push(boundaries);

            ready(Ok(()))
        });
    blobscan.expect_index().never();

    let asserter = Asserter::new();

    for block in &execution_blocks {
        asserter.push_success(block);
    }

    let context = TestContext {
        beacon: Arc::new(beacon),
        blobscan: Arc::new(blobscan),
        provider: Arc::new(ProviderBuilder::new().connect_mocked_client(asserter.clone())),
        network: Network {
            name: NetworkName::Devnet,
            chain_id: 11155111,
            dencun_fork_slot: 0,
            epoch: 0,
            fork_activation_times,
        },
        settings: Arc::new(settings),
    };

    (context, boundaries, asserter)
}

fn boundary(time: u64, hash: u8, timestamp: u64) -> BlockTimeBoundary {
    BlockTimeBoundary {
        boundary_time: time,
        block_number: hash as u64,
        block_hash: B256::repeat_byte(hash),
        block_timestamp: timestamp,
    }
}

/// Pre-Gloas blocks at slots 10, 11 and 13. Slot 12 is missed. The block at slot 13 is the first
/// block of the hour, and the block at slot 11 is the last block before it.
fn chain_across_an_hour() -> Vec<(B256, BeaconBlock)> {
    vec![
        payload_block(0xa0, 10, 0x90, 0x0a, 0x09, HOUR - 36),
        payload_block(0xb0, 11, 0xa0, 0x0b, 0x0a, HOUR - 24),
        payload_block(0xd0, 13, 0xb0, 0x0d, 0x0b, HOUR),
    ]
}

/// Forward: the boundary is sent when the processor gets to the first block at or after the
/// boundary time. Only the parent of the first block comes from the execution client.
#[tokio::test(start_paused = true)]
async fn forward_sends_the_last_block_before_the_hour() {
    let mut h = boundary_harness(
        chain_across_an_hour(),
        vec![execution_header(0x09, 0x08, 9, HOUR - 48)],
        &[],
    );

    h.processor.process_slots(10, 14).await.unwrap();

    assert!(h.asserter.read_q().is_empty());
    assert_eq!(
        h.processor.take_block_time_boundaries(),
        vec![boundary(HOUR, 0x0b, HOUR - 24)]
    );
}

/// The first block of a range is after the boundary time, so its parent from the execution
/// client is the boundary. Thus a boundary between two ranges is not lost.
#[tokio::test(start_paused = true)]
async fn forward_gets_the_boundary_before_the_first_block_of_the_range() {
    let mut h = boundary_harness(
        chain_across_an_hour(),
        vec![execution_header(0x0b, 0x0a, 0x0b, HOUR - 24)],
        &[],
    );

    h.processor.process_slots(13, 14).await.unwrap();

    assert_eq!(
        h.processor.take_block_time_boundaries(),
        vec![boundary(HOUR, 0x0b, HOUR - 24)]
    );
}

/// Back: the processor finds the boundaries between the blocks of its range only. It gets no
/// block from the execution client: the synchronizer finds the boundaries at the ends of the
/// range, here the fork activation time before the block at slot 10.
#[tokio::test(start_paused = true)]
async fn back_finds_only_the_boundaries_between_the_blocks_of_the_range() {
    static FORKS: [u64; 1] = [HOUR - 40];

    let mut h = boundary_harness(chain_across_an_hour(), vec![], &FORKS);

    h.processor.process_slots(14, 10).await.unwrap();

    assert_eq!(
        h.processor.take_block_time_boundaries(),
        vec![boundary(HOUR, 0x0b, HOUR - 24)]
    );
}

/// Back: the beacon node gives no header for slot 12, but slot 12 has a block (0x0c). Thus the
/// block at slot 11 is not the parent of the block at slot 13. The slot fails, so that the
/// indexer does not continue without the block and its blobs.
#[tokio::test(start_paused = true)]
async fn back_fails_when_the_beacon_node_skips_a_block() {
    let chain = vec![
        payload_block(0xa0, 10, 0x90, 0x0a, 0x09, HOUR - 36),
        payload_block(0xb0, 11, 0xa0, 0x0b, 0x0a, HOUR - 24),
        payload_block(0xd0, 13, 0xc0, 0x0d, 0x0c, HOUR),
    ];
    let mut h = boundary_harness(chain, vec![], &[]);

    let error = h.processor.process_slots(14, 10).await.unwrap_err();

    assert!(
        matches!(
            &error,
            SlotsProcessorError::FailedSlotsProcessing {
                failed_slot: 11,
                ..
            }
        ),
        "{error:?}"
    );
    let message = crate::utils::error::format_error_chain(&error);
    assert!(message.contains("Execution gap"), "{message}");
    assert!(h.processor.take_block_time_boundaries().is_empty());
}

/// Forward: the beacon node gave no header for slot 12, but slot 12 has a block. The block at
/// slot 13 does not build on the last processed block, so the processor handles it as a reorg:
/// it forwards the skipped block from the beacon node, and the boundaries are complete.
/// Blobscan has the block at slot 10, the common ancestor.
#[tokio::test(start_paused = true)]
async fn forward_indexes_a_block_that_the_beacon_node_skipped() {
    let chain = vec![
        payload_block(0xa0, 10, 0x90, 0x0a, 0x09, HOUR - 36),
        payload_block(0xb0, 11, 0xa0, 0x0b, 0x0a, HOUR - 24),
        payload_block(0xc0, 12, 0xb0, 0x0c, 0x0b, HOUR - 12),
        payload_block(0xd0, 13, 0xc0, 0x0d, 0x0c, HOUR),
    ];
    let last_execution_block = ExecutionBlockHeader {
        hash: B256::repeat_byte(0x0b),
        parent_hash: B256::repeat_byte(0x0a),
        number: 0x0b,
        timestamp: HOUR - 24,
    };

    let outcome = handle_reorg_after(
        chain,
        vec![(10, 0x0a)],
        vec![execution_header(0x0a, 0x09, 0x0a, HOUR - 36)],
        header(0xb0, 0xa0, 11),
        Some(last_execution_block),
        header(0xd0, 0xc0, 13),
    )
    .await;

    assert_eq!(
        outcome.calls,
        vec![(
            vec![],
            vec![
                B256::repeat_byte(0x0b),
                B256::repeat_byte(0x0c),
                B256::repeat_byte(0x0d)
            ]
        )]
    );
    assert_eq!(outcome.boundaries, vec![boundary(HOUR, 0x0c, HOUR - 12)]);
}

/// Forward, with no reorg detection: the first block of a range does not build on the execution
/// block that the caller gave. The slot fails. The processor does not get the missing parent
/// from the execution client and continue without the block and its blobs.
#[tokio::test(start_paused = true)]
async fn forward_fails_when_a_block_does_not_build_on_the_last_execution_block() {
    let chain = vec![payload_block(0xd0, 13, 0xc0, 0x0d, 0x0c, HOUR)];
    let last_execution_block = ExecutionBlockHeader {
        hash: B256::repeat_byte(0x0b),
        parent_hash: B256::repeat_byte(0x0a),
        number: 0x0b,
        timestamp: HOUR - 24,
    };
    let mut h = boundary_harness(chain, vec![], &[]);

    h.processor = h
        .processor
        .with_last_execution_block(Some(last_execution_block));

    let error = h.processor.process_slots(13, 14).await.unwrap_err();

    let message = crate::utils::error::format_error_chain(&error);
    assert!(message.contains("Execution gap"), "{message}");
    assert!(message.contains("Missing execution blocks: 1"), "{message}");
}

/// The genesis block has no parent, so there is no block before its time.
#[tokio::test(start_paused = true)]
async fn the_genesis_block_has_no_boundary() {
    let mut h = boundary_harness(
        vec![payload_block(0xa0, 0, 0x00, 0x0a, 0x00, HOUR)],
        vec![],
        &[],
    );

    h.processor.process_slots(0, 1).await.unwrap();

    assert!(h.processor.take_block_time_boundaries().is_empty());
}

/// Gloas: the child makes the payload of its full parent part of the chain. The bid has no
/// number and no timestamp, so they come from the execution client.
#[tokio::test(start_paused = true)]
async fn gloas_gets_the_number_and_timestamp_from_the_execution_client() {
    let chain = vec![
        bid_block(0xa0, 10, 0x90, 0x0a, 0x09),
        bid_block(0xb0, 11, 0xa0, 0x0b, 0x0a),
    ];
    let mut h = boundary_harness(
        chain,
        vec![
            execution_header(0x0a, 0x09, 0x0a, HOUR + 12),
            execution_header(0x09, 0x08, 0x09, HOUR - 12),
        ],
        &[],
    );

    h.processor.process_slots(11, 12).await.unwrap();

    assert!(h.asserter.read_q().is_empty());
    assert_eq!(
        h.processor.take_block_time_boundaries(),
        vec![boundary(HOUR, 0x09, HOUR - 12)]
    );
}

/// Pre-Gloas blocks at slots 48 to 51. The full hour is between the blocks at slots 49 and 50,
/// and the fork time `HOUR + 6` is between the blocks at slots 50 and 51.
fn chain_across_two_ranges(parent_hash_at_slot_50: u8) -> Vec<(B256, BeaconBlock)> {
    vec![
        payload_block(0xa0, 48, 0x90, 0x30, 0x2f, HOUR - 24),
        payload_block(0xb0, 49, 0xa0, 0x31, 0x30, HOUR - 12),
        payload_block(0xc0, 50, 0xb0, 0x32, parent_hash_at_slot_50, HOUR),
        payload_block(0xd0, 51, 0xc0, 0x33, 0x32, HOUR + 12),
    ]
}

static FORK_IN_SECOND_RANGE: [u64; 1] = [HOUR + 6];

/// Two ranges of 50 slots in one chunk, processed at the same time.
fn two_ranges_context(
    chain: Vec<(B256, BeaconBlock)>,
    execution_blocks: Vec<Value>,
) -> (
    TestContext,
    Arc<Mutex<Vec<Vec<BlockTimeBoundary>>>>,
    Asserter,
) {
    boundary_context(
        chain,
        execution_blocks,
        &FORK_IN_SECOND_RANGE,
        SyncingSettings {
            concurrency: 2,
            checkpoint_size: 100,
            disable_checkpoints: true,
        },
    )
}

/// Forward, two ranges: the boundary between them comes from the last block of the first range
/// and the first block of the second range. The second range does not get the parent of its
/// first block from the execution client. All the boundaries of the chunk are sent in one call,
/// after the two ranges are complete.
#[tokio::test(start_paused = true)]
async fn forward_ranges_send_their_boundaries_after_the_chunk() {
    let (context, boundaries, asserter) = two_ranges_context(
        chain_across_two_ranges(0x31),
        vec![execution_header(0x2f, 0x2e, 0x2f, HOUR - 36)],
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer.sync_slots(0, 100).await.unwrap();

    assert!(asserter.read_q().is_empty());
    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![
            boundary(HOUR, 0x31, HOUR - 12),
            boundary(HOUR + 6, 0x32, HOUR),
        ]]
    );
}

/// Back, two ranges: the same boundaries. No range gets a block from outside the chunk. The
/// synchronizer asks the execution client for the block after the newest block of the first
/// chunk, here there is none.
#[tokio::test(start_paused = true)]
async fn backward_ranges_send_their_boundaries_after_the_chunk() {
    let (context, boundaries, asserter) =
        two_ranges_context(chain_across_two_ranges(0x31), vec![Value::Null]);
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer.sync_slots(100, 0).await.unwrap();

    assert!(asserter.read_q().is_empty());
    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![
            boundary(HOUR, 0x31, HOUR - 12),
            boundary(HOUR + 6, 0x32, HOUR),
        ]]
    );
}

/// The block at slot 50 builds on block 0x29, not on the last block of the first range: an
/// execution block between the two ranges is missing. The chunk fails, and no boundary is sent.
#[tokio::test(start_paused = true)]
async fn a_missing_block_between_two_ranges_fails_the_chunk() {
    let (context, boundaries, _) = two_ranges_context(
        chain_across_two_ranges(0x29),
        vec![execution_header(0x2f, 0x2e, 0x2f, HOUR - 36)],
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    let error = synchronizer.sync_slots(0, 100).await.unwrap_err();

    assert!(
        matches!(
            error,
            SynchronizerError::FailedBlockTimeBoundariesIndexing { .. }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("Execution gap"), "{error}");
    assert!(boundaries.lock().unwrap().is_empty());
}

/// Live mode: each head gets a new processor. The synchronizer gives it the execution block of
/// the previous head, so only the first head gets its parent from the execution client. Each
/// head sends its boundaries at once.
#[tokio::test(start_paused = true)]
async fn live_heads_reuse_the_execution_block_of_the_previous_head() {
    let (context, boundaries, asserter) = boundary_context(
        chain_across_an_hour(),
        vec![execution_header(0x0a, 0x09, 0x0a, HOUR - 36)],
        &[],
        SyncingSettings {
            concurrency: 1,
            checkpoint_size: 1,
            disable_checkpoints: true,
        },
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer
        .sync_block(BlockId::Hash(B256::repeat_byte(0xb0)))
        .await
        .unwrap();
    assert!(boundaries.lock().unwrap().is_empty());

    synchronizer
        .sync_block(BlockId::Hash(B256::repeat_byte(0xd0)))
        .await
        .unwrap();

    assert!(asserter.read_q().is_empty());
    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![boundary(HOUR, 0x0b, HOUR - 24)]]
    );
}

fn one_range_per_chunk(slots_per_chunk: u32) -> SyncingSettings {
    SyncingSettings {
        concurrency: 1,
        checkpoint_size: slots_per_chunk,
        disable_checkpoints: true,
    }
}

/// Back, two chunks: slots 13 and 12, then slots 11 and 10. The boundary of the hour is between
/// the block at slot 11 (second chunk) and the block at slot 13 (first chunk). It is the end of
/// an hour whose slots are in the second chunk, so it is sent only after the second chunk.
#[tokio::test(start_paused = true)]
async fn back_sends_the_boundary_between_two_chunks_after_the_older_chunk() {
    let (context, boundaries, asserter) = boundary_context(
        chain_across_an_hour(),
        // No execution block after the newest block of the first chunk.
        vec![Value::Null],
        &[],
        one_range_per_chunk(2),
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer.sync_slots(14, 10).await.unwrap();

    assert!(asserter.read_q().is_empty());
    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![boundary(HOUR, 0x0b, HOUR - 24)]]
    );
}

/// Back: the slots after the first chunk were indexed before this sync. The block after the
/// newest block of the chunk comes from the execution client, and the boundary between the two
/// blocks is sent with the chunk.
#[tokio::test(start_paused = true)]
async fn back_gets_the_block_after_the_first_chunk_from_the_execution_client() {
    let (context, boundaries, asserter) = boundary_context(
        chain_across_an_hour(),
        vec![execution_header(0x0d, 0x0b, 0x0d, HOUR)],
        &[],
        one_range_per_chunk(2),
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer.sync_slots(12, 10).await.unwrap();

    assert!(asserter.read_q().is_empty());
    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![boundary(HOUR, 0x0b, HOUR - 24)]]
    );
}

/// Back, two chunks: slot 12 has a block (0x0c), but the beacon node gives no header for it.
/// The block at slot 11 is not the parent of the oldest block of the first chunk, so the second
/// chunk fails, and no boundary is sent.
#[tokio::test(start_paused = true)]
async fn back_fails_when_a_block_is_missing_between_two_chunks() {
    let chain = vec![
        payload_block(0xa0, 10, 0x90, 0x0a, 0x09, HOUR - 36),
        payload_block(0xb0, 11, 0xa0, 0x0b, 0x0a, HOUR - 24),
        payload_block(0xd0, 13, 0xc0, 0x0d, 0x0c, HOUR),
    ];
    let (context, boundaries, _) =
        boundary_context(chain, vec![Value::Null], &[], one_range_per_chunk(2));
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    let error = synchronizer.sync_slots(14, 10).await.unwrap_err();

    assert!(
        matches!(
            error,
            SynchronizerError::FailedBlockTimeBoundariesIndexing {
                initial_slot: 12,
                ..
            }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("Execution gap"), "{error}");
    assert!(boundaries.lock().unwrap().is_empty());
}

/// Live mode during a catch-up: the synchronizer holds the boundaries of the heads. The first
/// head after the hold ends sends them with its own, in one call.
#[tokio::test(start_paused = true)]
async fn live_heads_hold_their_boundaries_until_the_hold_ends() {
    static FORK_AFTER_THE_HOUR: [u64; 1] = [HOUR + 6];

    let mut chain = chain_across_an_hour();

    chain.push(payload_block(0xe0, 14, 0xd0, 0x0e, 0x0d, HOUR + 12));

    let (context, boundaries, _) = boundary_context(
        chain,
        vec![execution_header(0x0a, 0x09, 0x0a, HOUR - 36)],
        &FORK_AFTER_THE_HOUR,
        one_range_per_chunk(1),
    );
    let mut synchronizer = SynchronizerBuilder::new().build(Box::new(context));

    synchronizer.set_hold_block_time_boundaries(true);

    for root in [0xb0, 0xd0] {
        synchronizer
            .sync_block(BlockId::Hash(B256::repeat_byte(root)))
            .await
            .unwrap();
    }

    assert!(boundaries.lock().unwrap().is_empty());

    synchronizer.set_hold_block_time_boundaries(false);
    synchronizer
        .sync_block(BlockId::Hash(B256::repeat_byte(0xe0)))
        .await
        .unwrap();

    assert_eq!(
        *boundaries.lock().unwrap(),
        vec![vec![
            boundary(HOUR, 0x0b, HOUR - 24),
            boundary(HOUR + 6, 0x0d, HOUR),
        ]]
    );
}
