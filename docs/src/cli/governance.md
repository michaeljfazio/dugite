# Governance

Dugite CLI supports Conway-era governance operations as defined in [CIP-1694](https://cips.cardano.org/cip/CIP-1694). This includes DRep management, voting, and governance action creation.

## DRep Operations

### Generate DRep Keys

```bash
dugite-cli governance drep key-gen \
  --signing-key-file drep.skey \
  --verification-key-file drep.vkey
```

### Get DRep ID

```bash
# Bech32 format (default)
dugite-cli governance drep id \
  --drep-verification-key-file drep.vkey

# Hex format
dugite-cli governance drep id \
  --drep-verification-key-file drep.vkey \
  --output-format hex
```

### DRep Registration

Create a DRep registration certificate:

```bash
dugite-cli governance drep registration-certificate \
  --drep-verification-key-file drep.vkey \
  --key-reg-deposit-amt 500000000 \
  --anchor-url "https://example.com/drep-metadata.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --out-file drep-reg.cert
```

The `--key-reg-deposit-amt` should match the current DRep deposit parameter (currently 500 ADA = 500000000 lovelace on mainnet).

### DRep Retirement

```bash
dugite-cli governance drep retirement-certificate \
  --drep-verification-key-file drep.vkey \
  --deposit-amt 500000000 \
  --out-file drep-retire.cert
```

### DRep Update

Update DRep metadata:

```bash
dugite-cli governance drep update-certificate \
  --drep-verification-key-file drep.vkey \
  --anchor-url "https://example.com/drep-metadata-v2.json" \
  --anchor-data-hash "d4e5f6a7..." \
  --out-file drep-update.cert
```

## Voting

### Create a Vote

Votes can be cast by DReps, SPOs, or Constitutional Committee members:

**DRep vote:**

```bash
dugite-cli governance vote create \
  --governance-action-tx-id "a1b2c3d4..." \
  --governance-action-index 0 \
  --yes \
  --drep-verification-key-file drep.vkey \
  --out-file vote.json
```

**SPO vote:**

```bash
dugite-cli governance vote create \
  --governance-action-tx-id "a1b2c3d4..." \
  --governance-action-index 0 \
  --no \
  --cold-verification-key-file cold.vkey \
  --out-file vote.json
```

**Constitutional Committee vote:**

```bash
dugite-cli governance vote create \
  --governance-action-tx-id "a1b2c3d4..." \
  --governance-action-index 0 \
  --yes \
  --cc-hot-verification-key-file cc-hot.vkey \
  --out-file vote.json
```

### Vote Values

| Option | Description |
|-------|-------------|
| `--yes` | Vote in favor |
| `--no` | Vote against |
| `--abstain` | Abstain from voting |

### Voters

One of these options says who votes:

| Voter | Options |
|-------|---------|
| DRep | `--drep-verification-key`, `--drep-verification-key-file`, `--drep-key-hash`, `--drep-script-hash` |
| Stake pool | `--stake-pool-verification-key`, `--stake-pool-verification-extended-key`, `--cold-verification-key-file`, `--stake-pool-id` |
| Constitutional committee | `--cc-hot-verification-key`, `--cc-hot-verification-key-file`, `--cc-hot-key-hash`, `--cc-hot-script-hash` |

### Vote with Anchor

Attach rationale metadata to a vote:

```bash
dugite-cli governance vote create \
  --governance-action-tx-id "a1b2c3d4..." \
  --governance-action-index 0 \
  --yes \
  --drep-verification-key-file drep.vkey \
  --anchor-url "https://example.com/vote-rationale.json" \
  --anchor-data-hash "e5f6a7b8..." \
  --out-file vote.json
```

With `--check-anchor-data-hash`, the text is downloaded and must have this hash.

## Governance Actions

The commands and their options are those of cardano-cli 12. Every `create-*` command and
`update-committee` have in common:

| Option | Meaning |
|--------|---------|
| `--mainnet` or `--testnet` | The network of the stake addresses in the action |
| `--governance-action-deposit` | The deposit in lovelace, `govActionDeposit` of the protocol parameters |
| `--deposit-return-stake-address`, `-verification-key`, `-verification-key-file`, `-key-hash` or `-script-file` | Who gets the deposit back |
| `--anchor-url`, `--anchor-data-hash` | The text about the proposal, and its hash |
| `--check-anchor-data` | Download the text and compare the hash |

An `ipfs://` URL is downloaded through the gateway in the environment variable `IPFS_GATEWAY_URI`.

### Old Names

These names of earlier versions still work and are not in the help. A line on stderr gives the new
name.

| Old | New |
|-----|-----|
| `--deposit` | `--governance-action-deposit` |
| `--return-addr`, which also gave the network | `--deposit-return-stake-address`, with `--mainnet` or `--testnet` |
| `--vote yes`, `--vote no`, `--vote abstain` | `--yes`, `--no`, `--abstain` |
| `--add-cc-cold-verification-key-hash HASH,EPOCH` | `--add-cc-cold-verification-key-hash HASH --epoch EPOCH` |
| `--protocol-parameters-update FILE` | An option for each parameter |
| `action create-hard-fork-initiation` | `action create-hardfork` |
| `action create-update-committee` | `action update-committee` |
| `action hash-anchor-data` | `hash anchor-data` |

### Info Action

A governance action that carries no on-chain effect (used for signaling):

```bash
dugite-cli governance action create-info \
  --anchor-url "https://example.com/proposal.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --out-file info-action.json
```

### No Confidence Motion

Express no confidence in the current constitutional committee:

```bash
dugite-cli governance action create-no-confidence \
  --anchor-url "https://example.com/no-confidence.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --prev-governance-action-tx-id "d4e5f6a7..." \
  --prev-governance-action-index 0 \
  --out-file no-confidence.json
```

### New Constitution

Propose a new constitution:

```bash
dugite-cli governance action create-constitution \
  --anchor-url "https://example.com/constitution-proposal.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --constitution-url "https://example.com/constitution.txt" \
  --constitution-hash "e5f6a7b8..." \
  --constitution-script-hash "b8c9d0e1..." \
  --out-file new-constitution.json
```

### Hard Fork Initiation

Propose a protocol version change:

```bash
dugite-cli governance action create-hardfork \
  --anchor-url "https://example.com/hardfork.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --protocol-major-version 10 \
  --protocol-minor-version 0 \
  --out-file hardfork.json
```

### Protocol Parameters Update

Propose changes to protocol parameters:

```bash
dugite-cli governance action create-protocol-parameters-update \
  --anchor-url "https://example.com/pp-update.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --max-tx-size 16384 \
  --monetary-expansion 0.003 \
  --max-tx-execution-units "(10000000000, 14000000)" \
  --prev-governance-action-tx-id "d4e5f6a7..." \
  --prev-governance-action-index 0 \
  --constitution-script-hash "b8c9d0e1..." \
  --out-file pp-update.json
```

`--prev-governance-action-tx-id`/`--prev-governance-action-index` (the
enacted-action chain pointer) and `--constitution-script-hash` (the optional
guardrail script hash) may be omitted.

There is an option for each parameter; `--help` lists them. The units of `--max-tx-execution-units` and
its like are `(STEPS, MEMORY)`. The two prices go together, and so do the thresholds of the pools and
those of the DReps. The parameters of the Dijkstra era need `dijkstra` in front of `governance`.

The changes can also come from a file, with the old option `--protocol-parameters-update pp-changes.json`
and without the options for single parameters. The file is an object with the new values of the parameters that change, and no
others. The names and the form of the values are those of `query protocol-parameters`:

```json
{
  "maxTxSize": 16384,
  "monetaryExpansion": 0.003,
  "maxTxExecutionUnits": { "memory": 14000000, "steps": 10000000000 },
  "govActionLifetime": 6,
  "dRepActivity": 20
}
```

| Values | Parameters |
|---|---|
| Whole numbers | `txFeePerByte`, `txFeeFixed`, `maxBlockBodySize`, `maxTxSize`, `maxBlockHeaderSize`, `stakeAddressDeposit`, `stakePoolDeposit`, `poolRetireMaxEpoch`, `stakePoolTargetNum`, `minPoolCost`, `utxoCostPerByte`, `maxValueSize`, `collateralPercentage`, `maxCollateralInputs`, `committeeMinSize`, `committeeMaxTermLength`, `govActionLifetime`, `govActionDeposit`, `dRepDeposit`, `dRepActivity` |
| Fractions, taken exactly as written | `poolPledgeInfluence`, `monetaryExpansion`, `treasuryCut`, `minFeeRefScriptCostPerByte` |
| `{"memory": .., "steps": ..}` | `maxTxExecutionUnits`, `maxBlockExecutionUnits` |
| `{"priceMemory": .., "priceSteps": ..}` | `executionUnitPrices` |
| `{"PlutusV1": [..], "PlutusV2": [..], "PlutusV3": [..], "PlutusV4": [..]}`, each language optional | `costModels` |
| An object with all thresholds of the group | `poolVotingThresholds`, `dRepVotingThresholds` |

An unknown name, `null`, a value of the wrong type or range, and the same parameter twice are errors
that name the field. dugite-cli up to 2.8.0 ignored many of them, left out half of the parameters
above, swapped memory and steps, and wrote `govActionLifetime`, `govActionDeposit` and `drepDeposit`
(another name for `dRepDeposit`) as other parameters. Do not submit an action file that it made.

### Update Committee

Propose changes to the constitutional committee:

```bash
dugite-cli governance action update-committee \
  --anchor-url "https://example.com/committee-update.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --remove-cc-cold-verification-key-hash "old_member_hash" \
  --add-cc-cold-verification-key-hash "new_member_hash" \
  --epoch 500 \
  --threshold "2/3" \
  --out-file committee-update.json
```

`--epoch` is the one in which the term of the added member ends. For more members, repeat the two
options together. A member can also be given with `-verification-key`, `-verification-key-file` or
`-script-hash` after `--add-cc-cold` and `--remove-cc-cold`.

### Treasury Withdrawal

Propose a withdrawal from the treasury:

```bash
dugite-cli governance action create-treasury-withdrawal \
  --anchor-url "https://example.com/withdrawal.json" \
  --anchor-data-hash "a1b2c3d4..." \
  --testnet \
  --governance-action-deposit 100000000000 \
  --deposit-return-stake-address "stake_test1uq..." \
  --funds-receiving-stake-verification-key-file recipient.vkey \
  --transfer 50000000000 \
  --out-file treasury-withdrawal.json
```

For more receivers, repeat the two options together. Instead of a key file, a receiver can have
`-address`, `-verification-key`, `-key-hash` or `-script-file` after `--funds-receiving-stake`.

## Hash Anchor Data

Compute the Blake2b-256 hash of an anchor data file:

```bash
# Binary file
dugite-cli hash anchor-data \
  --file-binary proposal.json

# Text file
dugite-cli hash anchor-data \
  --file-text proposal.txt
```

## Viewing Actions and Votes

```bash
dugite-cli governance action view --action-file info-action.json
dugite-cli governance vote view --vote-file vote.json --output-yaml
```

The output is that of cardano-cli 12: JSON, or YAML with `--output-yaml`, and with `--out-file` it goes
into a file. An action with parameters that only Dijkstra has needs `dijkstra` in front.

## Submitting Governance Actions

Governance actions and votes are submitted as part of transactions. Include the certificate or vote file when building the transaction:

```bash
# Submit a DRep registration
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --certificate-file drep-reg.cert \
  --out-file tx.body

dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --signing-key-file drep.skey \
  --out-file tx.signed

dugite-cli transaction submit \
  --tx-file tx.signed \
  --socket-path ./node.sock \
  --testnet-magic 2
```
