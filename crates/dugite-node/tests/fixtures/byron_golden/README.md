Byron block pieces from the cardano-ledger golden CBOR tests.

Source: IntersectMBO/cardano-ledger at 085b8cc6b17c808b241d00096dfa27c0fcd09f12,
`eras/byron/ledger/impl/golden/cbor/block/{BoundaryBlockHeader,BoundaryBody,Header,Body,ExtraBodyData}`.
Each upstream file is a hex dump (`NNN: <hex>` lines); these are the same bytes
with the offsets and newlines removed.

They are encoder golden vectors, not a stretch of chain: the pieces do not
chain. `mithril.rs` assembles an EBB, main, main sequence from them and
rewrites the `prev_hash` fields so each names the decoder's hash of the block
before. That checks that the chunk probe handles Byron EBB and main block
shapes; it does NOT check that the decoder's EBB or Byron header hash equals
the hash the next real Byron block names (that needs real chain bytes).
