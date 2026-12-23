Ledger states as ouroboros-consensus writes them to disk, copied unchanged from
IntersectMBO/ouroboros-consensus commit `88ae3dbc203891130b77247d9efd0f5606da1533`
(release 5.5.0.0, cardano-node 11.2.4), `ouroboros-consensus-cardano/golden/cardano/disk/`.

Each is an `ExtLedgerState` (`encodeDiskExtLedgerState`) in the named era. A node's `state`
file has the version in front: `[1, ExtLedgerState]`. The values inside are examples, not a
state that a chain can reach.

Licence: Apache-2.0, Copyright 2019-2023 Input Output Global Inc (IOG), INTERSECT 2023-2024.

Used by `src/haskell_snapshot/tests.rs`.
