# Real preview transactions carrying legacy cost models

Consumed by `legacy_cost_models_of_real_preview_txs_decode_and_one_value_short_is_refused` in
`crates/dugite-ledger/tests/map_duplicate_key_decode.rs`.

Each `tx_<hash8>.hex` is the wire CBOR of a preview Babbage transaction (decoder version 7)
that cardano-node accepted, fetched on 2026-12-03 from Koios:

    curl -s -X POST https://preview.koios.rest/api/v1/tx_cbor \
      -H 'content-type: application/json' \
      -d '{"_tx_hashes":["<full tx hash>"]}'

blake2b-256 of each file's transaction body equals the tx hash.

| file | tx | block | epoch | update proposal |
|------|----|-------|-------|-----------------|
| `tx_edb991bb.hex` | `edb991bbbfcb05dbccaea6660db60bbfe25c52dec086273cf131a6c21e923ed2` | 13,065 | 3 | 3 genesis keys, each key 18 = { 0: 166 values, 1: 175 values } |
| `tx_4f5be2c3.hex` | `4f5be2c3c53d485c7d6a844b5eac2c3bebf195f754beabfbf4c4e1549c32153b` | 34,636 | 8 | 7 genesis keys, each key 18 = { 0: 166 values, 1: 175 values } |

166 (PlutusV1) and 175 (PlutusV2) are exactly what `decodeCostModelLegacy` requires below
decoder version 9 (cardano-ledger 95b369053fd3 `libs/cardano-ledger-core/src/Cardano/Ledger/Plutus/CostModels.hs`
L299-307 `costModelInitParamCount`, L391-408).
