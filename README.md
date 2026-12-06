# Blobscan indexer <a href="#"><img align="right" src=".github/assets/logo.svg" height="80px" /></a>

The indexer for the [Blobscan](https://github.com/Blobscan/blobscan) explorer implemented in Rust.

# Installation and usage

Check out our [documentation website](https://docs.blobscan.com/docs/indexer).

```
./blob-indexer --help
Blobscan's indexer for blob transactions (EIP-4844).

Usage: blob-indexer [OPTIONS]

Options:
  -f, --from-slot <FROM_SLOT>
          Slot to start indexing from
  -t, --to-slot <TO_SLOT>
          Slot to stop indexing at
  -n, --num-threads <NUM_THREADS>
          Number of threads used for parallel indexing
  -s, --slots-per-save <SLOTS_PER_SAVE>
          Amount of slots to be processed before saving latest slot in the database
  -c, --disable-sync-checkpoint-save
          Disable slot checkpoint saving when syncing
  -d, --disable-sync-historical
          Disable backfill indexing thread
  -h, --help
          Print help
  -V, --version
          Print version
```

# Sponsors

We extend our gratitude to each one of them. Thank you 🙏

<p>
  <a href="https://ethereum.foundation">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://esp.ethereum.foundation/_next/static/media/esp-logo.96fc01cc.svg"/>
      <img alt="paradigm logo" src="https://esp.ethereum.foundation/_next/static/media/esp-logo.96fc01cc.svg" width="auto" height="50"/>
    </picture>
  </a>
  &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://www.optimism.io">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ethereum-optimism/brand-kit/main/assets/svg/Profile-Logo.svg"/>
      <img alt="optimism" src="https://raw.githubusercontent.com/ethereum-optimism/brand-kit/main/assets/svg/Profile-Logo.svg" width="auto" height="50"/>
    </picture>
  </a>
  &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://scroll.io">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://scroll.io/static/media/Scroll_InvertedLogo.ea3b717f2a3ae7275378c2d43550dd38.svg"/>
      <img alt="context logo" src="https://scroll.io/static/media/Scroll_FullLogo.07032ebd8a84b79128eb669f2822bc5e.svg" width="auto" height="50"/>
    </picture>
  </a>
  &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://www.ethswarm.org">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://docs.ethswarm.org/img/logo.svg"/>
      <img alt="context logo" src="https://docs.ethswarm.org/img/logo.svg" width="auto" height="50"/>
    </picture>
  </a>
</p>


#

[Join us on Discord!](https://discordapp.com/invite/fmqrqhkjHY/)


### Transaction execution fees

The indexer requests execution receipts for blob transactions and sends
`gasUsed`, `effectiveGasPrice`, transaction `input`, and `executionStatus` to Blobscan.
Execution status is `success` for receipt status `0x1` and `failed` for `0x0`.
A missing or invalid status fails the block attempt. It also
sends the block's `baseFeePerGas`. Gas quantities use hexadecimal strings.
The existing `gasPrice` field keeps its current meaning.

Receipt requests have a 16-second timeout and a limit of four concurrent
requests per block. A missing receipt is tried up to five times, with a
500-millisecond delay. A missing required field or an inconsistent receipt
fails the block attempt. Failed transaction execution does not remove its fees.

Deploy the Blobscan database migration and compatible ingestion API before
this indexer version. Historical records can be updated with the monorepo's
RPC backfill command without downloading blobs again.

### Block time boundaries

Blobscan stores only the blocks with blobs. The blob space metrics also need
the number of blocks without blobs. For this, the indexer sends block time
boundaries to `PUT /indexer/block-time-boundaries`.

A boundary time is a full UTC hour or a fork activation time of the network.
Its boundary is the last execution block before that time: its number, hash and
timestamp. The indexer finds it from two consecutive blocks: the parent is the
boundary of each boundary time after the parent and at or before the child. If
a gap between two blocks has more than one boundary time, each one gets the same
block.

Blobscan uses an hour only when it has the boundaries at its start and at its
end. Thus the indexer sends a boundary only after it indexed all the slots of
the hour before it:

- When it syncs, it processes the ranges of a chunk at the same time, and an
  hour can be in more than one range. It sends all the boundaries of the chunk
  in one call, after all the ranges are complete. The boundaries between two
  ranges come from the last block of one range and the first block of the next.
- Forward sync continues each chunk from the last execution block of the chunk
  before. Only the first block of a sync gets its parent from the execution
  client.
- Reverse sync sends the boundaries between a chunk and the older chunk next to
  it with the older chunk, after its slots are indexed. For the first chunk, the
  block after its newest block comes from the execution client, because those
  slots were indexed before.
- In live mode, it sends the boundaries of each head at once. It keeps the
  execution block of the previous head, so it does not get it again from the
  execution client. While a catch-up task indexes the slots before the first
  head, live mode keeps its boundaries and sends them after catch-up is
  complete.

If a block is not the child of the block next to it, an execution block is
missing: the beacon node gave no header for a slot that has a block. The indexer
then stops with an "Execution gap" error, and it does not continue without the
block and its blobs. In live mode and in forward sync, the reorg handling first
gets the skipped blocks from the beacon node.

From Gloas on, the number and the timestamp of a payload come from the
execution client. After a reorg, the indexer sends the boundaries of the new
blocks again, and Blobscan replaces the old ones.

Blobscan refuses a boundary time that is not a full hour or a fork activation
time that it knows. The fork activation times of each network are in
`src/network.rs`. They must agree with `@blobscan/chains`. Devnets and networks
without fork activation times get only the full hours. Deploy the Blobscan API
with this endpoint before this indexer version.
