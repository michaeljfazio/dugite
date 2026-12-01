# cardano-node 11.2.2 capture

`cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor` is the `tag(24)` payload of a
real `cardano-node 11.2.2` (`ghcr.io/intersectmbo/cardano-node:11.2.2`, git rev
`875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4`) reply to `cardano-cli query ledger-state`
(`GetCBOR DebugNewEpochState`): a bare `NewEpochState`, 15692 bytes. Nothing in it was
written by hand.

How it was captured:

1. `cardano-cli conway genesis create-testnet-data` (the same image) for a one-pool devnet:
   1 pool, 20 stake delegators (all on the pool), protocol version 10 (Conway),
   `epochLength` 200, `slotLength` 0.2, magic 42, `k` 40, `f` 0.5.
2. The 11.2.2 node ran offline as the sole block producer on that genesis (in Docker,
   no peers) until epoch 4.
3. `cardano-cli query ledger-state` was pointed at a unix-socket tee relay in front of the
   node's N2C socket. The relay logged the reply bytes; the mux frames of mini-protocol 7
   were reassembled and the `tag(24)` bytes taken from the `MsgResult`.

What it pins (see `haskell_snapshot::tests::a_real_cardano_node_11_2_2_new_epoch_state_decodes_with_its_wrapped_snapshots`
and `n2c_query::encoding::tests::snapshots_bytes_match_a_real_cardano_node_11_2_2_capture`):

- `SnapShots` is `array(4)[Mark, Set, Go, fee]` with WRAPPED snapshots:
  `Mark = array(3)[SnapShot, msEpochNo (= 4), msLeiosCommitteeSize (= 0)]`,
  `Set = array(2)[SnapShot, LeiosCommittee (= array(0))]`, `Go = array(1)[SnapShot]`.
- A snapshot's pool entry is `array(11)` with `spssBlsKey = array(0)` (`SNothing`) at index 5.
- `psStakePools` holds `StakePoolState` as `array(11)`, `spsBlsKey` after the VRF hash.

This is a different node version from the oracle of the devnet cli-parity suite
(cardano-node 11.0.1), whose snapshots are bare with 10-field pools.
