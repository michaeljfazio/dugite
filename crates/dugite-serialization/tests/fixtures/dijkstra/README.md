Real blocks of the preview testnet around its hard fork to the Dijkstra era (protocol version
12, 28 December 2026), as `[era_tag, block]`: the form in the ChainDB and inside the tag 24 of a
BlockFetch `MsgBlock`. `expected.tsv` says what is in each.

* `dijkstra_131760020`, `_131770082`, `_131787516`, `_131787700`: fetched on 28 December 2026
  over NodeToNodeV_15 from preview's public bootstrap relay, kept byte for byte.
* `dijkstra_131760054`: the header as the relay sent it over ChainSync. The block was not
  fetched. Its body is that of an empty block, `83 80 f6 f6`, which is the body the header's
  body hash and body size (4) name.
* `conway_131759954`: the last block of chunk 30499 of an ImmutableDB from a Mithril snapshot of
  preview. Its hash is the previous hash in the first Dijkstra block.

The hashes, block numbers, body sizes and transaction counts of the Dijkstra blocks in
`expected.tsv` are Koios's (`blocks` of preview), so they do not come from the code under test. The
hash of the Conway block is that of the snapshot's secondary index, which cardano-node wrote.

The blocks are public chain data.

`golden_tx.cbor` is no chain data: it is `eras/dijkstra/impl/golden/tx.cbor` of cardano-ledger
(Apache-2.0) at the revision of cardano-node 12.0.1, the transaction `exampleDijkstraTx` of its
test library as its encoder writes it.

`endorser_block_132019278.cbor` is the endorser block of the first Leios certificate of preview's
chain, announced in the block at slot 132019278, as a cardano-node 12.0.1 stored it.
