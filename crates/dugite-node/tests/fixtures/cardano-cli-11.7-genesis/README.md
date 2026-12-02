# cardano-cli 11.7 `create-testnet-data` Shelley genesis

`shelley-genesis.json` is the Shelley genesis written by `cardano-cli 11.7.0.0`
(`ghcr.io/intersectmbo/cardano-node:11.2.2`, git rev `875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4`)
for a one-pool devnet:

```
cardano-cli conway genesis create-testnet-data --testnet-magic 42 --genesis-keys 3 \
  --pools 1 --stake-delegators 20 --utxo-keys 1 --total-supply 60000000000000000 \
  --delegated-supply 30000000000000000 --start-time 2026-12-01T00:00:00Z ...
```

(spec files: the repo's `testnet/local-devnet/config/spec/` merged over the cli's defaults,
`epochLength` 100, `slotLength` 1.) Nothing was edited by hand. It holds public data only: no
signing keys.

Where cardano-cli 11.0 wrote the funded addresses and staking data in the top-level `initialFunds`
and `staking` fields, 11.7 writes the legacy `initialFunds` as `{}` and puts the data under
`extraConfig` (`initialFunds`, `stakePools`, `stakeCredentials`, each `{"data": {...}}`): 21 funded
addresses, 1 pool, 20 delegations.
