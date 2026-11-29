# Real preprod transactions for redeemer-index order

Consumed by `crates/dugite-ledger/tests/redeemer_order_real_txs.rs`.

Each `tx_<hash8>.hex` is the wire CBOR of a preprod Conway transaction that
cardano-node accepted, fetched on 2026-11-29 from Koios:

    curl -s -X POST https://preprod.koios.rest/api/v1/tx_cbor \
      -H 'content-type: application/json' \
      -d '{"_tx_hashes":["<full tx hash>"]}'

| file | tx | block | shape |
|------|----|-------|-------|
| `tx_44c3ef4e.hex` | `44c3ef4e2a05ad6c1d0dac3a3dcfb1fc7b9c567f861ad0aad75d8fcd77d019b4` | 2,840,033 | withdrawals: script account `f01411f2..` (0) + key account `e03cefec..` (163,932); Reward redeemer `(3, 0)`; also 3 Spend, 4 Mint, certs, 7 reference inputs |
| `tx_341ff9ca.hex` | `341ff9cae97463757c9a0bd7a70edf908e7dcde7e5b48043f1626c69f0441e31` | 3,821,269 | voters: DRep key `0c383145..`, DRep native script `aef58176..`, DRep PlutusV3 script `d1f8737a..`; Vote redeemer `(4, 1)` |
| `tx_396f8a9c.hex` | `396f8a9cce5785e000ab33c15f51a9e986f38e1c6f55a9610460ff3abaf59dbf` | 3,828,415 | same voters, Vote `(4, 1)` |
| `tx_3d6e3286.hex` | `3d6e3286b2ccc47054b1536b27f1e40e6705f695ae4cb5e2cb270bec23f31bea` | 3,828,455 | same voters, Vote `(4, 1)` |

`tx_44c3ef4e.utxos.json` holds the 12 UTxOs that tx spends or references
(5 inputs, 7 reference inputs), from Koios `utxo_info` with `_extended: true`:

    curl -s -X POST https://preprod.koios.rest/api/v1/utxo_info \
      -H 'content-type: application/json' \
      -d '{"_utxo_refs":["<txid>#<ix>", ...], "_extended": true}'

`address_hex` is the bech32 address decoded to raw bytes. The seven
`reference_script` entries are PlutusV2 scripts; the test asserts
`blake2b_224(0x02 || bytes)` equals the hash Koios reports, so the scripts
that satisfy the Plutus-script filter are the real ones. Values are lovelace
only: the redeemer-index checks do not read multi-assets or datums, and the
test filters its assertions to the redeemer-index errors.

The Vote txs need no UTxO context: their only script witnesses are in the
witness set, and the redeemer checks do not consult inputs for Vote.
