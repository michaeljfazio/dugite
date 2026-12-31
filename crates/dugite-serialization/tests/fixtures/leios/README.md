Endorser blocks that cardano-node 12.0.1 forged and certified on a local network of three pools
(network magic 42), taken from its `leios.imm.db`. `<slot>` is the slot of the announcing block.

- `<slot>.body`: the endorser block, a map from transaction hash to transaction size.
- `<slot>.txs`: its transactions, one after the other, without anything between them.

`<slot>.client` is the block at this slot, which certifies the endorser block before it, as a
cardano-node 12.0.1 on that chain sent it over LocalChainSync.
