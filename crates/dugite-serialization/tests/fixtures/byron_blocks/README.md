# Real Byron blocks

Every file here is a real, unmodified Byron-era block as it appears on chain
(HFC envelope `[era, block]`, hex). None is edited; tests that tamper copy the
bytes in memory.

* `pallas_byron1.hex` .. `pallas_byron8.hex`: the eight `byronN.block` test
  vectors of the `txpipe/pallas` repository (`test_data/`), hex text
  concatenated onto one line. 1-6 are mainnet main blocks (0, 2, 0, 1, 1, 1
  transactions; 5 also carries an update proposal and 1 vote), 7 is a block of the old
  Byron testnet (magic 1097911063) with 6 transactions, 8 is a preprod main
  block with an update proposal and 7 votes. They were checked, not trusted:
  every one decodes, and the proof recomputed from its body equals the proof in
  its header (a fabricated block would not).
* `preprod_byron_era.hex`: the ENTIRE preprod Byron era, one block per line, 46
  blocks: the epoch-0 boundary block (EBB, first line) followed by 45 signed
  main blocks, up to slot 84242. Fetched from the public preprod relay
  `preprod-node.play.dev.cardano.org:3001` over node-to-node ChainSync from
  Origin plus BlockFetch of the whole range (each header's hash and slot taken
  from the chain, no re-encoding). Byron preprod has no transactions: the blocks
  carry update-proposal traffic (blocks 2 and 23: one proposal, 7 votes each).
  Applying them from `config/preprod/byron-genesis.json` in `ValidateAll`
  mode is the test `whole_preprod_byron_era_applies_validate_all_from_genesis`.
* `mainnet_tx_blocks.txt`: 42 more real mainnet Byron main blocks that carry
  transactions (143 in all), one `<header hash> <hex of [1, block]>` per line,
  fetched by (slot, hash) over node-to-node BlockFetch from a public mainnet
  relay. Chosen from epochs 1, 2, 10, 40, 80, 120, 160 and 200 (the first
  blocks with transactions and the busiest ones of each), plus the two epoch-1
  blocks that redeem AVVM vouchers (slots 28005 and 33249). Blocks the relay
  served wrapped as `[4, #6.24(bytes)]` are stored as the inner `[1, block]`.
  Not edited; the decoder's header hash equals the hash on each line.
* `mainnet_tx_utxos.json`: for every input of those transactions (and of the
  mainnet pallas blocks 2, 4, 5, 6) that is not created in the same block, the
  output it spends: `"<txid>#<ix>": {"address": <Byron address wire bytes hex>,
  "lovelace": n}`, taken from a public Cardano indexer's UTxO/transaction data
  (Base58 addresses decoded to their CBOR). The addresses are what the
  witness-verification tests (`dugite-ledger/tests/byron_tx_witnesses.rs`) pair
  with each witness.
