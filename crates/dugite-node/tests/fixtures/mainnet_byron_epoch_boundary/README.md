# Mainnet Byron epoch 0 / epoch 1 boundary

Three real, unmodified mainnet blocks (`[era tag, block]`, raw CBOR, the bytes the relay sent):

| file | chain index | block number | slot | header hash |
|---|---|---|---|---|
| `1_last_main_block_of_epoch0.cbor` | 21586 | 21586 | 21599 | `3bd04916b6bc2ad849d519cfae4ffe3b1a1660c098dbcd3e884073dd54bc8911` |
| `2_epoch1_ebb.cbor` | 21587 | 21586 (shared with its predecessor) | 21600 | `1941d944df546dea699791c318aeb9cc63b94e4cdb133d79856cda35bf7ecbb1` |
| `3_first_main_block_of_epoch1.cbor` | 21588 | 21587 | 21600 | `9b01d07036df8705bc0454bb9c3c1c0df5e626f4753b74250898e3278cfb8eaa` |

This is the first mid-chain epoch boundary block (EBB) of mainnet: the EBB shares its predecessor's
block number and its successor's slot. (The EBB is 648 KB because an EBB body lists the epoch's
21600 slot leaders; the other two blocks are under 700 bytes.)

## Provenance

Fetched read-only on 2026-12-01 from the public mainnet relay `backbone.cardano.iog.io:3001`
(resolved to 3.135.125.51) over node-to-node (version 15, network magic 764824073): ChainSync from
Origin, one header per chain index up to index 21588 (hash = blake2b-256 of `[isEbb, header]`, slot
from the header), then BlockFetch of the range index 21586 to 21588. Nothing was re-encoded. The
fetch used a throwaway client built on `dugite-network`'s own mux, handshake and mini-protocol
codecs (not committed).

## Checks

A public cross-check of the hashes was not available (Koios here serves preview). The blocks verify
against each other instead: the EBB's `prev_hash` is block 1's hash, block 3's `prev_hash` is the
EBB's hash, and each decoded header hashes to the hash in the table (asserted by the tests that use
them). The block numbers and slots in the table are the ones the decoder reads from the headers.
