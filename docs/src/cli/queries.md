# Queries

Dugite CLI provides a comprehensive set of queries against a running node via the N2C (Node-to-Client) protocol over a Unix domain socket.

Every query needs the network of the node: `--mainnet`, `--testnet-magic <N>` (the examples use 2, preview), or the environment variable `CARDANO_NODE_NETWORK_ID` (`mainnet` or a magic number), which an option overrides. Without any of them the command fails, as in `cardano-cli`.

A query is answered from the state at the tip of the node's chain. With `--immutable-tip` it is the state
at the last block that the node cannot roll back; `--volatile-tip` names the default.
`protocol-parameters`, `tx-mempool` and `non-myopic-member-rewards` do not have these options.

The queries that print JSON print YAML with `--output-yaml`, and `--out-file` writes the output to a
file. Exceptions: `slot-number`, `treasury`, `era-history` and `non-myopic-member-rewards`
have no YAML.

A text from the chain can hold control characters. They are escaped in every format, so they cannot
control your terminal. There are two differences from cardano-cli, which writes these characters as they
are:

- In JSON, dugite-cli writes U+007F to U+009F as `\u007f` to `\u009f`. A JSON reader gets the same text
  from both.
- In an error message, which can quote a file or the node, dugite-cli writes a control character as
  `\u{82}`. Line breaks and tabs stay.

## Chain Tip

Query the current chain tip:

```bash
dugite-cli query tip --socket-path ./node.sock --testnet-magic 2
```

Output:

```json
{
    "slot": 73429851,
    "hash": "a1b2c3d4e5f6...",
    "block": 2847392,
    "epoch": 170,
    "era": "Conway",
    "syncProgress": "99.87"
}
```

## UTxO Query

Query UTxOs at a specific address:

```bash
dugite-cli query utxo \
  --address addr_test1qz... \
  --socket-path ./node.sock \
  --testnet-magic 2
```

Or by transaction input reference, or the entire UTxO set with `--whole-utxo` (warning: very large on
mainnet):

```bash
dugite-cli query utxo \
  --tx-in "abc123...#0" \
  --tx-in "def456...#1" \
  --socket-path ./node.sock \
  --testnet-magic 2

dugite-cli query utxo --whole-utxo --socket-path ./node.sock --testnet-magic 2
```

Exactly one of `--address`, `--tx-in` and `--whole-utxo` must be provided. The first two may be repeated.

| Flag | Description |
|------|-------------|
| `--output-json` | JSON (the default) |
| `--output-text` | A table |
| `--output-yaml` | YAML |
| `--output-cbor-hex`, `--output-cbor-bin` | The outputs as the ledger encodes them |
| `--out-file` | Optional output file. Default is stdout |

The output is what cardano-cli prints. As JSON:

```json
{
    "abc123...#0": {
        "address": "addr_test1qz...",
        "datum": null,
        "datumhash": null,
        "inlineDatum": null,
        "inlineDatumRaw": null,
        "referenceScript": null,
        "value": {
            "<policy id>": {
                "<asset name in hex>": 7
            },
            "lovelace": 10000000
        }
    }
}
```

A node in an era before Babbage has no inline datum and no reference script, and before Alonzo no
datum: these fields, and `NoDatum` in the text, are then left out.

As text, without the address and the reference script:

```
                           TxHash                                 TxIx        Amount
--------------------------------------------------------------------------------------
abc123...     0        10000000 lovelace + 7 <policy id>.<asset name in hex> + NoDatum
```

## Protocol Parameters

Query current protocol parameters:

```bash
# Print to stdout
dugite-cli query protocol-parameters \
  --socket-path ./node.sock \
  --testnet-magic 2

# Save to file
dugite-cli query protocol-parameters \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --out-file protocol-params.json
```

The output is the JSON object that cardano-cli 11.7 prints: the same names, order and number
format, for the parameters of the era the node is in. If the query fails or the reply cannot be
read, the command prints an error and exits with code 1.

## Stake Distribution

Query the stake distribution across all registered pools:

```bash
dugite-cli query stake-distribution \
  --socket-path ./node.sock \
  --testnet-magic 2
```

Output is JSON by default (matching cardano-cli), keyed by pool ID hex with
each pool's stake expressed as an exact `num/den` fraction of the stake in
circulation (maximum supply minus reserves); pass `--output-text` for the human-readable table below, or
`--out-file` to write to a file instead of stdout.

JSON output (default):

```json
{
  "<pool_id_hex>": {
    "poolId": "<pool_id_hex>",
    "stakeFraction": "1/8523"
  }
}
```

`--output-text` output:

```
PoolId                                                       Stake Fraction
--------------------------------------------------------------------------------
<pool_id_hex>                                                    0.0001173413

Total pools: 3200
```

## Stake Address Info

Query delegation and rewards for a stake address:

```bash
dugite-cli query stake-address-info \
  --address stake_test1uz... \
  --socket-path ./node.sock \
  --testnet-magic 2
```

The address may belong to a key (`stake1u...`, `stake_test1u...`) or to a script (`stake17...`,
`stake_test17...`). The output is cardano-cli's; `--output-yaml` and `--out-file` work as
they do there:

```json
[
    {
        "address": "stake_test1uz...",
        "govActionDeposits": {},
        "rewardAccountBalance": 5234000,
        "stakeDelegation": {
            "stakePoolBech32": "pool1...",
            "stakePoolHex": "44..."
        },
        "stakeRegistrationDeposit": 2000000,
        "voteDelegation": "alwaysAbstain"
    }
]
```

`[]` means that the address is not registered. An address that is not a stake address, or that
belongs to another network than the one given, is refused with exit code 1.

## Stake Pools

List the IDs of all registered stake pools (use [Pool State](#pool-state)
below for the pledge/cost/margin of a specific pool):

```bash
dugite-cli query stake-pools \
  --socket-path ./node.sock \
  --testnet-magic 2
```

Output is a JSON array of bech32 pool IDs by default (matching cardano-cli),
sorted by raw hash bytes; `--output-text` prints the same IDs
newline-separated instead. `--out-file` writes to a file instead of stdout.
`--output-yaml` prints them as YAML.

JSON output (default):

```json
[
    "pool1abc...",
    "pool1def..."
]
```

## Pool State

Query the registered parameters of one or more pools, the parameters that take effect at the
next epoch, and the epoch of retirement. `--stake-pool-id` takes `pool1...` or hex and can be
repeated; `--all-stake-pools` asks for every pool. One of the two is required:

```bash
dugite-cli query pool-state \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --stake-pool-id pool1abc...
```

The output is cardano-cli's JSON, by pool ID in hex:

```json
{
    "4444...": {
        "futurePoolParams": null,
        "poolParams": {
            "spsCost": 170000000,
            "spsDeposit": 500000000,
            "spsMargin": 0.03,
            "spsPledge": 1000000,
            ...
        },
        "retiring": null
    }
}
```

`query pool-params` is the older name of the command and prints the same.

## Non-Myopic Member Rewards

Query expected (non-myopic) member rewards for hypothetical delegator
stakes, matching `cardano-cli query non-myopic-member-rewards`. Returns the
expected lovelace reward for each requested stake amount against every
registered pool, as cardano-ledger estimates it: from the last reward pot,
the pool's block history, its rank among the pools and its pledge (a pool
below its pledge pays 0) — used as input to pool-ranking tools. Each stake is sent as `Left coin` of the request's
`Set (Either Coin (Credential Staking))` and the reply is keyed the same way:

```bash
dugite-cli query non-myopic-member-rewards \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --stake 1000000000
```

`--stake` may be repeated for multiple hypothetical stake values (in
lovelace); it defaults to 1 ADA when omitted.

## Stake Snapshots

Query the mark/set/go stake snapshots, with the same options for the pools:

```bash
dugite-cli query stake-snapshot \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --all-stake-pools

# One pool
dugite-cli query stake-snapshot \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --stake-pool-id pool1abc...
```

The output is cardano-cli's JSON: `stakeMark`, `stakeSet` and `stakeGo` in lovelace, for each
pool under `pools` and for all stake under `total`.

## Governance State (Conway)

Query the overall governance state:

```bash
dugite-cli query gov-state --socket-path ./node.sock --testnet-magic 2
```

The output is cardano-cli's JSON, with the fields `committee`, `constitution`,
`currentPParams`, `futurePParams`, `nextRatifyState`, `previousPParams` and `proposals`.
`--out-file` writes it to a file. `--output-text` prints a summary instead, which cardano-cli
does not have:

```
Governance State (Conway)
========================
Committee Members: 7
Constitution:     ipfs://bafkrei...
Active Proposals: 2

Proposals:
Type                 TxId             Deposit (ADA) Proposed  Expires
--------------------------------------------------------------------
InfoAction           a1b2c3d4#0              100000      742      748
TreasuryWithdrawals  d4e5f6a7#1              100000      743      749
```

## DRep State (Conway)

Query registered DReps. Exactly one DRep selector is required — there is no
bare "all DReps" default:

```bash
# All DReps
dugite-cli query drep-state --all-dreps --socket-path ./node.sock --testnet-magic 2

# Specific DRep by key hash
dugite-cli query drep-state \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --drep-key-hash a1b2c3d4...
```

| Flag | Description |
|------|-------------|
| `--all-dreps` | Query for all DReps |
| `--drep-key-hash` | Filter by DRep key hash (28-byte blake2b-224 hex) |
| `--drep-script-hash` | Filter by DRep script hash (28-byte hex) |
| `--drep-verification-key` | Derive the DRep key hash from a verification key hex string |
| `--drep-verification-key-file` | Derive the DRep key hash from a verification key text-envelope file |
| `--include-stake` | Include each DRep's delegated stake in the response |
| `--output-json` | Format output as JSON (the cardano-cli default) |
| `--output-yaml` | Format output as YAML (mutually exclusive with `--output-json`) |
| `--out-file` | Optional output file. Default is stdout |

These selector flags are mutually exclusive — pass exactly one.

Output:

```json
[
    [
        {
            "keyHash": "a1b2c3d4..."
        },
        {
            "anchor": {
                "dataHash": "e5f6a7b8...",
                "url": "https://example.com/drep-metadata.json"
            },
            "deposit": 500000000,
            "expiry": 412
        }
    ]
]
```

## Committee State (Conway)

Query the constitutional committee:

```bash
dugite-cli query committee-state --socket-path ./node.sock --testnet-magic 2
```

It prints every member. These options select some of them; each can be repeated, and a member has to
match one option of every group that is given:

- cold credential: `--cold-verification-key`, `--cold-verification-key-file`,
  `--cold-verification-key-hash`, `--cold-script-hash`
- hot credential: `--hot-key`, `--hot-key-file`, `--hot-key-hash`, `--hot-script-hash`
- status: `--active`, `--expired`, `--unrecognized`

The output is the JSON cardano-cli prints:

```json
{
    "committee": {
        "keyHash-65fc709a5e019b8aba76f6977c1c8770e4b36fa76f434efc588747b7": {
            "expiration": 300,
            "hotCredsAuthStatus": {
                "contents": null,
                "tag": "MemberResigned"
            },
            "nextEpochChange": {
                "contents": 350,
                "tag": "TermAdjusted"
            },
            "status": "Active"
        }
    },
    "epoch": 150,
    "threshold": {
        "denominator": 3,
        "numerator": 2
    }
}
```

## Transaction Mempool

Query the node's transaction mempool:

```bash
# Mempool info (size, capacity, tx count)
dugite-cli query tx-mempool info --socket-path ./node.sock --testnet-magic 2

# The first transaction in the mempool
dugite-cli query tx-mempool next-tx --socket-path ./node.sock --testnet-magic 2

# Check if a specific transaction is in the mempool
dugite-cli query tx-mempool tx-exists a1b2c3d4... \
  --socket-path ./node.sock \
  --testnet-magic 2
```

`--output-yaml` prints YAML instead of JSON, and `--out-file` writes to a file.

Info output:

```json
{
    "capacityInBytes": 178176,
    "numberOfTxs": 12,
    "sizeInBytes": 45320,
    "slot": 73429851
}
```

## Treasury

Query the treasury balance (matches `cardano-cli query treasury`, which
reports treasury only — not reserves):

```bash
dugite-cli query treasury --socket-path ./node.sock --testnet-magic 2
```

The default output is the bare lovelace integer (cardano-cli-compatible):

```
1234567890000000
```

`--output-text` prints a human-readable summary that includes both treasury
and reserves:

```
Account State
=============
Treasury: 1234567890000000 lovelace (1234567 ADA)
Reserves: 9876543210000000 lovelace (9876543 ADA)
```

`--out-file` writes the selected format to a file instead of stdout.

## Constitution (Conway)

Query the current constitution:

```bash
dugite-cli query constitution --socket-path ./node.sock --testnet-magic 2
```

Output:

```json
{
    "anchor": {
        "dataHash": "a1b2c3d4e5f6...",
        "url": "https://constitution.gov/hash.json"
    },
    "script": "fa24fb30..."
}
```

`script` is left out if the constitution has no guardrails script.

## Ratification State (Conway)

Query what the next epoch boundary enacts and removes, by the votes counted so far:

```bash
dugite-cli query ratify-state --socket-path ./node.sock --testnet-magic 2
```

The output is cardano-cli's JSON: the proposals in `enactedGovActions`, the IDs of the expired
ones in `expiredGovActions`, the state after enactment in `nextEnactState`, and
`ratificationDelayed`.

## Governance Proposals (Conway)

Query active governance action proposals, matching `cardano-cli query
proposals`:

```bash
# All live proposals
dugite-cli query proposals --socket-path ./node.sock --testnet-magic 2

# Filter to a specific proposal
dugite-cli query proposals \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --governance-action-tx-id a1b2c3d4... \
  --governance-action-index 0
```

The output is cardano-cli's JSON, a list of the proposals with their votes.

| Flag | Description |
|------|-------------|
| `--all-proposals` | Return all proposals (default) |
| `--governance-action-tx-id` | Transaction ID of one proposal (requires `--governance-action-index`) |
| `--governance-action-index` | Its index in the transaction (requires `--governance-action-tx-id`) |
| `--out-file` | Optional output file. Default is stdout |

## Slot Number

Convert a wall-clock time to a Cardano slot number:

```bash
dugite-cli query slot-number \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --utc-time "2026-03-20T12:00:00Z"
```

Output:

```
Slot: 73851200
```

This is useful for computing TTL values or verifying that a specific point in time falls within a given epoch.

## KES Period Info

Query KES period information for an operational certificate:

```bash
dugite-cli query kes-period-info \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --op-cert-file opcert.cert
```

The output is cardano-cli's: a verdict on the KES period and one on the counter, then JSON,
or YAML with `--output-yaml`. `--out-file` writes the JSON or YAML to a file; the verdict still
goes to stdout.

```
✓ Operational certificate's KES period is within the correct KES period interval
✓ The operational certificate counter agrees with the node protocol state counter
{
    "qKesCurrentKesPeriod": 418,
    "qKesEndKesInterval": 462,
    "qKesKesKeyExpiry": "2022-05-01T21:44:51Z",
    "qKesMaxKESEvolutions": 62,
    "qKesNodeStateOperationalCertificateNumber": 3,
    "qKesOnDiskOperationalCertificateNumber": 3,
    "qKesRemainingSlotsInKesPeriod": 5637600,
    "qKesSlotsPerKesPeriod": 129600,
    "qKesStartKesInterval": 400
}
```

A certificate is valid from `qKesStartKesInterval` up to, but not including,
`qKesEndKesInterval`. Outside that interval the remaining slots and the expiry time are `null`.
The certificate's counter must equal the node's or be one higher; the node's is `null` until
the pool's first block. The exit code is 0 in all these cases, as in cardano-cli: read the
verdict, not the exit code.

The verdict is relative to the node's tip: a node that is still syncing can show an expired
certificate as valid. The KES signing key on disk is not compared with the certificate.

## Leadership Schedule

Compute the slots a stake pool is expected to mint a block in, matching
`cardano-cli query leadership-schedule`. This queries the running node for
live stake and epoch state (via `--socket-path`) rather than taking manual
stake/coefficient inputs:

```bash
dugite-cli query leadership-schedule \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --genesis config/preview/shelley-genesis.json \
  --stake-pool-id pool1abc... \
  --vrf-signing-key-file vrf.skey \
  --current
```

| Flag | Required | Description |
|------|----------|-------------|
| `--socket-path` | Yes, or `CARDANO_NODE_SOCKET_PATH` | Path to the node socket. Overrides the variable |
| `--mainnet` | One of the two, or `CARDANO_NODE_NETWORK_ID` | Use the mainnet magic ID |
| `--testnet-magic` | See `--mainnet` | Testnet magic ID |
| `--genesis` | Yes | Shelley genesis file path |
| `--stake-pool-id` | One of the four | Stake pool ID (Bech32 or hex) |
| `--stake-pool-verification-key` | One of the four | Stake pool verification key (Bech32 or hex) |
| `--stake-pool-verification-extended-key` | One of the four | Stake pool extended verification key (Bech32 or hex) |
| `--cold-verification-key-file` | One of the four | Path to the cold verification key file |
| `--vrf-signing-key-file` | Yes | Path to the VRF signing key |
| `--current` | One of the two | Leadership schedule for the current epoch |
| `--next` | One of the two | Leadership schedule for the following epoch |
| `--output-json` | No | Format output as JSON (default) |
| `--output-text` | No | Format output as text |
| `--output-yaml` | No | Format output as YAML |
| `--out-file` | No | Optional output file. Default is stdout |

The epoch's slots and their times come from the node's era history, so they are right on networks
that start with Byron epochs. The query needs a node in Conway or later.

`--next` has an answer only near the end of the epoch, when the next epoch's nonce and stake
distribution are fixed. Before that the command exits with an error that says why, as
`cardano-cli` does:

- `Error while calculating the slot range`: the node's era history does not reach the next epoch
  yet.
- `The current stake distribution is currently unstable`: the tip is not yet within `4k/f` slots
  of the end of the epoch (172,800 on mainnet and preprod). The message gives the slot to wait
  for.
- `Candidate nonce is still evolving`: the next epoch's nonce is not fixed yet.

With either option, `The stake pool: "..." has no stake` means that the pool is not in that epoch's
stake distribution, so it leads no slot. For `--next` the command also says this for a pool that has
delegators who together hold nothing; `cardano-cli` prints an empty schedule for such a pool.

## Ledger State (Debug)

Show the whole ledger state, as `cardano-cli` prints it: accounts, pools, DReps, governance, the
stake snapshots and the pending rewards. On mainnet the output is very large.

```bash
# JSON (default)
dugite-cli query ledger-state --socket-path ./node.sock --testnet-magic 2

# The state as the node encodes it
dugite-cli query ledger-state \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --output-text \
  --out-file ledger-state.cbor
```

| Flag | Description |
|------|-------------|
| `--output-json` | JSON, as `cardano-cli` prints it (default) |
| `--output-yaml` | The same as YAML |
| `--output-text` | The CBOR of the node's `NewEpochState`, as `cardano-cli` writes it |
| `--out-file` | Optional output file. Default is stdout |

`utxo` is always empty, and `possibleRewardUpdate` is `null` while the node still calculates the
rewards. The output is very large on mainnet, and the command holds the whole state in memory.

A likelihood in `likelihoodsNM` is the nearest number to the exact value on every platform.
`cardano-cli` takes it from the C library that it is built with, which can give the next number up or
down: then the last digit differs, and two builds of `cardano-cli` can differ from each other too.

A state that the command cannot read is an error that names the field; `cardano-cli` prints
an annotated CBOR dump and succeeds.

## Protocol State (Debug)

Show the protocol (consensus) state: the evolving, candidate, epoch, lab and last epoch block
nonces, the last slot, and the highest operational certificate counter seen from each pool:

```bash
# JSON (default)
dugite-cli query protocol-state --socket-path ./node.sock --testnet-magic 2

# The state as the node encodes it
dugite-cli query protocol-state \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --output-cbor-hex
```

| Flag | Description |
|------|-------------|
| `--output-json` | JSON, as cardano-cli prints it (default) |
| `--output-yaml` | The same as YAML |
| `--output-cbor-hex` | The state's CBOR, base16 |
| `--output-cbor-bin` | The state's CBOR |
| `--out-file` | Optional output file. Default is stdout |
