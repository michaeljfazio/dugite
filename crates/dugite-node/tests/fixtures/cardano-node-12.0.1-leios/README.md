# Ledger states of cardano-node 12.0.1 around certified endorser blocks

`31/`, `51/`, `71/`, `88/`, `618/` and `1206/` are ledger snapshots, named by their slot, as the
cardano-node 12.0.1 release's own `db-analyser` stored them. Nothing in them was edited.

The chain comes from a local network of three cardano-node 12.0.1 pools with `f` 0.2, `k` 5, 600
slots per epoch, network magic 42 and every era up to Dijkstra from epoch 0. It announces endorser
blocks at slots 40, 64 and 71, and the next blocks, at slots 51, 71 and 88, certify them. The
snapshots are the states before the first, after each of the three, and after the epoch boundaries
at slots 600 and 1200. The blocks after slot 88 have no transactions.

`blocks-34-1206.cbor` is the 235 blocks after slot 31 up to slot 1206, one after the other, as they
are in the chunk files of the ImmutableDB. The endorser blocks are in
`crates/dugite-serialization/tests/fixtures/leios`, from the nodes' LeiosDB.

`db-analyser --db db1 --config configuration.yaml --in-mem --db-validation minimum-block-validation
--store-ledger 51` stored the state at slot 51, and the others the same way.

The genesis files are those of the network. The keys are not kept.

Used by `src/node/leios_ledger_tests.rs`.
