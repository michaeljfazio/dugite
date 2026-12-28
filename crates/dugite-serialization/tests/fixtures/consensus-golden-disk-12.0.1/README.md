Ledger states as ouroboros-consensus of cardano-node 12.0.1 writes them to disk, copied unchanged
from IntersectMBO/ouroboros-consensus commit `ea09ca5b783e3a71c3d71a131235d0fa053ab900`,
`ouroboros-consensus-cardano/golden/cardano/disk/`.

Each is an `ExtLedgerState` (`encodeDiskExtLedgerState`) in the named era. A node's `state`
file has the version in front: `[3, ExtLedgerState]`. The values inside are examples, not a
state that a chain can reach. See `../consensus-golden-disk/` for those of cardano-node 11.2.4.

Licence: Apache-2.0, Copyright 2019-2023 Input Output Global Inc (IOG), INTERSECT 2023-2024.

Used by `src/haskell_snapshot/tests.rs`.
