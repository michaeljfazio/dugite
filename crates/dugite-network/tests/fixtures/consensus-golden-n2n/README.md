Haskell-written node-to-node wire values, copied unchanged from ouroboros-consensus
`release-ouroboros-consensus-5.4.0.1`,
`ouroboros-consensus-cardano/golden/cardano/CardanoNodeToNodeVersion2/`.

* `Header_<era>`: the `SerialisedHeader` a ChainSync `MsgRollForward` carries:
  `[era, #6.24(bstr)]`, Byron `[0, [[isEbb, size], #6.24(bstr)]]`.
* `Block_<era>`: the payload of a BlockFetch `MsgBlock`: `#6.24(bstr([era, block]))`.

Used by `tests/n2n_wire_goldens.rs`.
