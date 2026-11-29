# Byron inputs covered by vkey witnesses (preprod)

Fixtures for `crates/dugite-ledger/tests/byron_input_vkey_witness.rs`.

## Provenance

Both files were produced on 2026-11-29 from the public Koios preprod REST API
(`https://preprod.koios.rest/api/v1`). No transformation beyond reformatting
(the Byron base58 address is also stored decoded to its raw CBOR bytes).

- `txs.json`: `POST /tx_cbor` with `{"_tx_hashes": [...]}`. Eight preprod Conway
  transactions, blocks 3,158,876 to 3,166,218 (epoch 196). Each has only vkey
  witnesses (witness-set key 0) and no bootstrap witnesses (key 2); all were
  accepted on chain. The `inputs` list is read from the CBOR body.
- `utxos.json`: `POST /utxo_info` with `{"_utxo_refs": [...], "_extended": true}`
  for every input of those transactions (12 UTxOs, all at one of two Byron
  addresses).

| tx (block) | Byron address (root) |
|---|---|
| `0c22edee...` (3,158,876), `9a4e8c7a...` (3,158,937), `b676a35c...` (3,162,742), `567fb25b...` (3,162,851) | `FHnt4NL7yPXtiYgxWx33wH6JXA9cYxzGAgVG1iMmaX9muBogARkHTRkUox4g4aR` (`533bcb8d...`) |
| `e81e592f...` (3,166,109), `783fdae2...` (3,166,148), `e1a3c346...` (3,166,164), `9908140a...` (3,166,218) | `FHnt4NL7yPY7kuogsAwpwgb4Rh1YW89soHcKAWqmFQXfStMgZx3WVUKDNzC2AHw` (`ab63bad7...`) |

For every transaction `blake2b_224(vkey)` of the witness equals the Byron
address root, which is the only equality `validateNeededWitnesses` tests.
