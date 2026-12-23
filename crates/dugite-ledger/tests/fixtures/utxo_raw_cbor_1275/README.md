# Real preprod transactions for stored-output raw CBOR (#1275)

Consumed by `crates/dugite-ledger/tests/utxo_raw_cbor_persistence.rs`.

Each `tx_<hash8>.hex` is the wire CBOR of a preprod Conway transaction that
cardano-node accepted, fetched on 2026-11-29 from Koios:

    curl -s -X POST https://preprod.koios.rest/api/v1/tx_cbor \
      -H 'content-type: application/json' \
      -d '{"_tx_hashes":["<full tx hash>"]}'

The inputs and reference inputs below come from Koios `tx_info` with
`_inputs: true` on the spending txs.

| file | tx | block (slot) | role |
|------|----|--------------|------|
| `tx_8ec13824.hex` | `8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451` | 5,182,916 (133,860,054) | producing: output #0 carries reference timelock `a5dd2449…7bea`; output #1 is locked by it |
| `tx_ebccf64c.hex` | `ebccf64ce29571dde8bfaf2e7f741582254a937cf862082188ffa697d00cffd3` | 5,182,921 (133,860,142) | spending: input `8ec13824…#1`, reference input `8ec13824…#0` |
| `tx_1af1e563.hex` | `1af1e563f9e574ecd52a59daf929ea8c777fa70fdd53ed470b270e42550e67d9` | 5,184,809 (133,901,363) | producing: output #0 carries reference timelock `a69b61fe…b454`; output #1 is locked by it |
| `tx_28afe751.hex` | `28afe751287e7f5ee7df73545027960ea0cb1687d07a64937550f0fdac1c0b83` | 5,184,810 (133,901,388) | spending: input `1af1e563…#1`, reference input `1af1e563…#0` |

Both scripts are large multisig timelocks (an `atLeast` of 160 keys, and an
`all` of 24 `atLeast`s) whose top list is written with an indefinite length. `blake2b_224(0x00 || original bytes)` equals the
script hash Koios reports and the payment credential of output #1. dugite's
encoder writes a list of more than 23 scripts the same way, so the test stores
the same script with the list's length written (`98 n`, the same number of
bytes) and locks output #1 with its hash: a re-encode of that hashes
differently, which the test asserts.

The stored UTxOs are not separate fixtures: the test decodes the producing tx
with `decode_transaction` and takes outputs #0 and #1, exactly the values
block application inserts into the UTxO set.
