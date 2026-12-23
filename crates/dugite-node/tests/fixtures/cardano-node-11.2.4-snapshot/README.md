# Ledger snapshots of cardano-node 11.2.4

`1030/`, `1084/` and `1167/` are ledger snapshots, named by their slot, as the cardano-node
11.2.4 release's own `db-analyser` stored them. Nothing in them was edited. All three are in
epoch 5 of a synthesized Conway chain:

| Slot | Block | Reward update (`nesRu`) |
|---|---|---|
| 1030 | 518 | not started |
| 1084 | 547 | being computed (`Pulsing`) |
| 1167 | 590 | complete |

`1210/state`, `1290/state` and `1420/state` are what cardano-node had later on the same chain:
after the epoch boundary at slot 1200, while the next reward update is being computed, and
after the boundary at slot 1400. `blocks-1032-1420.cbor` is the 202 blocks after slot 1030 up
to slot 1420, one after the other, as they are in the chunk files of the ImmutableDB.

The chain has two pools, four delegators and two DReps, `epochLength` 200, `k` 10 and `f` 0.5.
Its blocks are empty, so the fee pot is 0; the rewards come from the reserves. The treasury, the reserves, the likelihoods and the snapshots have
values from five epochs.

How they were made, offline and with the binaries of the release (their SHA-256 is in its
`SHA256-ALL.txt`):

1. `cardano-cli conway genesis create-testnet-data --spec-shelley shelley-spec.json --pools 2
   --stake-delegators 4 --drep-keys 2 --utxo-keys 2 --total-supply 40000000000000000
   --delegated-supply 30000000000000000 --testnet-magic 42 --start-time 2026-01-01T00:00:00Z`
2. A node configuration with these genesis files and every `Test<Era>HardForkAtEpoch` up to
   Conway at 0.
3. `db-synthesizer --config config.json --db db --bulk-credentials-file bulk.json -s 1190 -f`
4. The same with `-s 600 -a`, which appends to the chain up to slot 1790.
5. `db-analyser --db db --config config.json --in-mem --store-ledger 1030`, and again with
   1084, 1165 (it stores at the next block, slot 1167), 1210, 1290 and 1420.

`shelley-genesis.json` is the genesis of step 1. The keys are not kept, so a new run gives
other hashes.

Used by `src/node/haskell_snapshot_import_tests.rs`.
