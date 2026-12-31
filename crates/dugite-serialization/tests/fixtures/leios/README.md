Endorser blocks that cardano-node 12.0.1 forged and certified on a local network of three pools
(network magic 42), taken from its `leios.imm.db`. `<slot>` is the slot of the announcing block.

- `<slot>.body`: the endorser block, a map from transaction hash to transaction size.
- `<slot>.txs`: its transactions, one after the other, without anything between them.

`<slot>.client` is the block at this slot, which certifies the endorser block before it, as a
cardano-node 12.0.1 on that chain sent it over LocalChainSync.

`preview/` has the first certified endorser block of preview, from a cardano-node 12.0.1 there:

- `132019297.block`: the block that announces it, and `132019316.block`: the block that certifies
  it, both as they are in the node's ChainDB.
- `132019297.body`: the endorser block. Its hash is the announced one.
- `132019316.client`: the certifying block as the node sent it over LocalChainSync, the same bytes on
  NodeToClientV_23 and NodeToClientV_24.
