Haskell-written node-to-node wire values, copied unchanged from ouroboros-consensus
`release-ouroboros-consensus-5.4.0.1`,
`ouroboros-consensus-cardano/golden/cardano/CardanoNodeToNodeVersion2/`.

* `Header_<era>`: the `SerialisedHeader` a ChainSync `MsgRollForward` carries:
  `[era, #6.24(bstr)]`, Byron `[0, [[isEbb, size], #6.24(bstr)]]`.
* `Block_<era>`: the payload of a BlockFetch `MsgBlock`: `#6.24(bstr([era, block]))`.
* `GenTx_<era>`: a TxSubmission2 `GenTx`: `[era, #6.24(bstr(tx))]` (Byron: `[0, [tag, payload]]`, no tag 24).

`Header_Dijkstra` and `Block_Dijkstra` are those of ouroboros-consensus 6.1.0.0 (commit
`ea09ca5b783e`, cardano-node 12.0.1): the release above had a draft of that era.

Used by `tests/n2n_wire_goldens.rs` and dugite-serialization's `tests/dijkstra_block_codec.rs`.
