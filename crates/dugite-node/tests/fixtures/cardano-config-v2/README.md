# cardano-node 11.2 `cardano-config` enveloped network configs

The published configs cardano-node 11.2 reads through `cardano-config`: the
`{ "$schema", "Version": 2, "MinNodeVersion": "11.2.0", "Configuration": { … } }`
envelope. Nothing here was edited. They name no Dijkstra genesis, which cardano-node 12.0
and dugite require, so the tests check that they are refused as they are and then add one. The tests in
`crates/dugite-node/src/node/config_envelope_startup_tests.rs` copy each config
into a temporary directory next to dugite's own genesis files for the same
network (`config/<network>/*-genesis.json`, renamed to the names the config
gives), then load, validate and start a `Node` on it.

| File | Source | Blake2b-256 |
|---|---|---|
| `mainnet/mainnet-config.json` | IntersectMBO/cardano-node tag `11.2.3` (`2d0649f2bd81`), `configuration/cardano/mainnet-config.json` | `5e405de2160ff0fe4adf25ab255d81a0355a640ac2f1088bbdc6ae8a950b7d8a` |
| `mainnet/mainnet-checkpoints.json` | same tag, `configuration/cardano/mainnet-checkpoints.json` | `3e6dee5bae7acc6d870187e72674b37c929be8c66e62a552cf6a876b1af31ade` |
| `preprod/config.json` | `https://book.play.dev.cardano.org/environments-pre/preprod/config.json`, fetched 2026-12-03 | `b925f8debd632f4f239013ec53f5f7d6c948e797bb1483d98ec3a892f53d5572` |
| `preview/config.json` | `https://book.play.dev.cardano.org/environments-pre/preview/config.json`, fetched 2026-12-03 | `2179c3c32efe0d152643073832821302698b46902cb8a1687d3f8985dd065575` |
| `preview/checkpoints.json` | `https://book.play.dev.cardano.org/environments-pre/preview/checkpoints.json`, fetched 2026-12-03 | `bb5056ff1ced9d68dd99720695789664f6bf6f0cb02a4010df09b813e225ac51` |

cardano-node's `environments-pre` mainnet config is the same document as the
`11.2.3` one, with the genesis files named `byron-genesis.json` and so on rather
than `mainnet-byron-genesis.json`.

Licence: cardano-node is Apache-2.0; the `book.play.dev.cardano.org` site is
built from input-output-hk/cardano-playground, also Apache-2.0. The genesis
hashes in these configs equal the hashes of dugite's own `config/<network>/`
genesis files.
