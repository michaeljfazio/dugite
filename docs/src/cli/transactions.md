# Transactions

Dugite CLI supports the full transaction lifecycle: building, signing, submitting, and inspecting transactions.

## Building a Transaction

```bash
dugite-cli transaction build \
  --tx-in <tx_hash>#<index> \
  --tx-out <address>+<lovelace> \
  --change-address <address> \
  --socket-path <node.sock> \
  --testnet-magic <magic> \
  --out-file tx.body
```

`transaction build-raw` accepts the identical flag set and produces
identical output — it exists only so scripts that call `cardano-cli
transaction build-raw` work unchanged. It also writes a body without a
`--tx-out`, as cardano-cli does, and does not warn of collateral without a limit (see `--tx-in-collateral`).

Both write a whole transaction, type `Tx ConwayEra`, without signatures but with its scripts and
metadata. cardano-cli 11.7 writes the same file, so each program can sign, witness and assemble what
the other has built.

### Arguments

| Argument | Description |
|----------|-------------|
| `--tx-in` | Transaction input in `tx_hash#index` format. Can be specified multiple times |
| `--tx-out` | Transaction output in `address+lovelace` format, with a payment or Byron address. Tokens follow as `+3 policy_id.asset_name`. The other forms of cardano-cli, such as `"address 5000000 lovelace"`, are accepted too. Can be specified multiple times |
| `--change-address` | Payment or Byron address to receive change. Required for auto-balance mode, refused with `--fee` |
| `--fee` | Fee in lovelace. If omitted and `--socket-path` is set, the fee is computed automatically (auto-balance mode, see below); required without `--socket-path`. With a fee the outputs are written as given: they, the fee and the deposits must add up to the inputs |
| `--invalid-before` | First slot in which the transaction is valid (optional) |
| `--ttl`, `--invalid-hereafter` | Time-to-live slot number (optional) |
| `--certificate-file` | Path to a certificate file to include (can be repeated) |
| `--withdrawal` | Withdrawal in `stake_address+lovelace` format (can be repeated). Of an account that is given twice the last amount counts, as in cardano-cli |
| `--metadata-json-file` | Path to a JSON metadata file (optional, repeatable). Each top-level key is a metadata label (an unsigned 64-bit integer) |
| `--metadata-cbor-file` | Path to a raw CBOR metadata file: a map from label to metadatum (optional, repeatable) |
| `--json-metadata-no-schema` | Convert JSON metadata with cardano-cli's "no schema" mapping (the default): `0x`-prefixed lowercase hex strings become bytes, numeric object keys become integers |
| `--json-metadata-detailed-schema` | Convert JSON metadata with cardano-cli's "detailed schema" mapping (`{"int": ...}`, `{"bytes": ...}`, `{"string": ...}`, `{"list": [...]}`, `{"map": [{"k": ..., "v": ...}]}`) |
| `--auxiliary-script-file` | Native script for the auxiliary data (can be repeated). A Plutus script is not written, with a warning; cardano-cli leaves it out without one |
| `--out-canonical-cbor` | Write canonical CBOR (RFC 7049, section 3.9). As in cardano-cli, the hashes in the body stay those of the form without the option: if datums, redeemers or auxiliary data change, dugite-cli warns, because a node refuses the transaction |
| `--out-file` | Output file for the transaction body |

#### Plutus and Conway flags

| Argument | Description |
|----------|-------------|
| `--protocol-params-file` | Protocol parameters, as `query protocol-parameters` writes them. A transaction with a Plutus script needs them for the hash over the cost models: from this file, or from the node with `--socket-path`. As in cardano-cli, a cost model is a list, or an object with the names of the parameters |
| `--tx-in-collateral` | Collateral input for Plutus scripts, format `tx_hash#index` (can be repeated). Without the next two options all of it is lost if a script fails. `cardano-cli transaction build` adds them by itself, dugite-cli does not: `build` warns, and `build-raw` writes the transaction without a word, as in cardano-cli |
| `--tx-out-return-collateral` | Output, in the format of `--tx-out`, that gets the rest of the collateral back if a Plutus script fails: the collateral inputs without `--tx-total-collateral`, with all their tokens |
| `--tx-total-collateral` | Lovelace that the transaction loses if a Plutus script fails. A node wants at least `collateralPercentage` of the fee, 150 % on mainnet |
| `--script-valid`, `--script-invalid` | Whether the Plutus scripts succeed. The default is `--script-valid`. With `--script-invalid` the collateral is lost |
| `--required-signer` | Signing key file of a required signer, a payment, stake pool or genesis delegate key (can be repeated). The transaction gets the hash of the verification key, no signature |
| `--required-signer-hash` | Required signer key hash, hex (can be repeated) |
| `--mint` | Mint/burn tokens as in cardano-cli: `"5 policy_id.asset_name + -3 policy_id.asset_name"`. The scripts of all its policies follow it, and without them it is refused. dugite-cli's own form for one asset, `policy_id.asset_name+quantity` or `...-quantity` to burn, works too |
| `--read-only-tx-in-reference` | Reference input visible to Plutus scripts but not consumed (CIP-31), format `tx_hash#index` (can be repeated) |
| `--tx-out-inline-datum-file`, `--tx-out-inline-datum-cbor-file`, `--tx-out-inline-datum-value` | Inline datum (CIP-32) of the `--tx-out` before it: a JSON file in the detailed schema, `{"int": 42}`; a file with CBOR; or JSON without a schema, where `42` is a number and `{"int": 42}` a map |
| `--tx-out-datum-hash`, `--tx-out-datum-hash-file`, `--tx-out-datum-hash-cbor-file`, `--tx-out-datum-hash-value` | Only the hash of a datum in the `--tx-out` before it: the hash itself, or the datum in the same three forms. Whoever spends the output needs the datum |
| `--tx-out-datum-embed-file`, `--tx-out-datum-embed-cbor-file`, `--tx-out-datum-embed-value` | The same, and the transaction has the datum too. This needs the protocol parameters, as a Plutus script does |
| `--tx-out-reference-script-file` | Reference script (CIP-33), native or Plutus, of the `--tx-out` before it |
| `--vote-file` | Vote file of dugite-cli or cardano-cli to include (Conway governance). Can be repeated; two votes of one voter on the same action are refused |
| `--proposal-file` | Governance proposal file to include (Conway governance, can be repeated) |
| `--treasury-donation` | Lovelace that the transaction gives to the treasury |
| `--current-treasury-value` | The lovelace in the treasury, for Plutus scripts to see. If it is not the right one, a node refuses the transaction. `build` takes the number too, where `cardano-cli transaction build` has the option without one and asks the node |
| `--calculate-plutus-script-cost` | Not supported yet: refused before any file is written. The costs are computed by the CLI, not by the node; use `cardano-cli conway transaction calculate-plutus-script-cost` |

#### Scripts

An input, a mint, a certificate, a withdrawal, a vote file and a proposal can have a script. Its options
have the same names as in cardano-cli and belong to the one before them: replace `X` by `tx-in`, `mint`,
`certificate`, `withdrawal`, `vote` or `proposal`. If there is none before them, or it has these options
already, they belong to the next one. Put each script directly after its owner to be clear. `--mint` is
given once and has a script for each of its policies: all of them belong to it, also those before it.

| Argument | Description |
|----------|-------------|
| `--X-script-file` | Native script or Plutus script. A Plutus script needs a redeemer and execution units too, a native script takes neither |
| `--X-redeemer-file`, `--X-redeemer-cbor-file`, `--X-redeemer-value` | Redeemer: a JSON file in the detailed schema, `{"int": 42}`; a file with CBOR; or JSON without a schema, `42` |
| `--X-execution-units` | Execution units budget, format `mem,steps`, or `(steps,mem)` as in cardano-cli |
| `--tx-in-datum-file`, `--tx-in-datum-cbor-file`, `--tx-in-datum-value`, `--tx-in-inline-datum-present` | Datum of an input with a Plutus script, in the same three forms, or in the output that is spent. Only a PlutusV3 script can do without one |

A script that is in an output already, as a reference script (CIP-33), is not sent again. The output
becomes a reference input:

| Argument | Description |
|----------|-------------|
| `--X-tx-in-reference` | Output with the Plutus script, format `tx_hash#index`. For an input it is `--spending-tx-in-reference` |
| `--X-plutus-script-v2`, `--X-plutus-script-v3` | Language of that script; for an input `--spending-plutus-script-v2` and `-v3`. Votes and proposals take only `-v3` |
| `--X-reference-tx-in-redeemer-file` and so on | Redeemer, execution units and, for an input, datum: the names above with `X-reference-tx-in` for `X`, for an input with `spending-reference-tx-in` |
| `--simple-script-tx-in-reference`, `--simple-minting-script-tx-in-reference` | Output with a native script, for an input and for a mint |
| `--policy-id` | Policy ID of a minting script in an output |

As in cardano-cli, dugite-cli does not check that a script is the one that its certificate, withdrawal,
vote, proposal or input needs. The minting scripts must be exactly those of the policies in `--mint`. A
registration certificate without a deposit needs no witness, and its script is left out. Of a
certificate or proposal that is given twice the last script counts, of a voter in several vote files the
script of the first file.

```bash
dugite-cli transaction build-raw \
  --tx-in <tx_hash>#0 --tx-in-collateral <tx_hash>#0 \
  --tx-total-collateral 300000 --tx-out-return-collateral "$PAYMENT+4700000" \
  --mint "5 $POLICY.746f6b656e" --mint-script-file policy.script \
  --withdrawal "$STAKE+1000000" --withdrawal-tx-in-reference <tx_hash>#3 \
    --withdrawal-plutus-script-v3 --withdrawal-reference-tx-in-redeemer-value 42 \
    --withdrawal-reference-tx-in-execution-units 1000000,500000000 \
  --protocol-params-file params.json \
  --tx-out "$PAYMENT+2000000+5 $POLICY.746f6b656e" \
  --fee 200000 --out-file tx.raw
```

The collateral input has 5 ada here. If a script fails, 0.3 ada are lost and 4.7 ada come back.

dugite-cli refuses an account that is given twice in `--withdrawal` and has a Plutus script: cardano-cli
writes the account once and a redeemer for each time. If an account or an input that is given twice
stands before one with a Plutus script, cardano-cli writes the redeemer for the wrong place, and no node
accepts the transaction. dugite-cli writes it for the right one.

The options of the scripts above, the datums and `--tx-out-reference-script-file` belong to what
stands before them, as in cardano-cli:

```bash
dugite-cli transaction build-raw \
  --tx-in <tx_hash>#0 \
  --tx-in <tx_hash>#1 --tx-in-script-file script.plutus --tx-in-datum-file datum.json \
    --tx-in-redeemer-file redeemer.json --tx-in-execution-units 1000000,500000000 \
  --tx-in-collateral <tx_hash>#2 \
  --tx-total-collateral 300000 --tx-out-return-collateral "$PAYMENT+4700000" \
  --protocol-params-file params.json \
  --tx-out "$PAYMENT+2000000" \
  --tx-out "$SCRIPT+3000000" --tx-out-inline-datum-value 42 \
  --fee 200000 --out-file tx.raw
```

If there is none before them, or it has these options already, they belong to the next one, as in
cardano-cli: a second datum after a `--tx-out` is that of the next output. Without a next one they are
refused. Put them directly after their owner to be clear. For inputs and outputs `INDEX:VALUE` names
it instead, counted from 0 in the order of the command line: `--tx-out-inline-datum-value 1:42`, `--tx-in-script-file 1:script.plutus`.
A file whose own name starts with a number and a colon needs its folder before it: `./0:r.json`.

Datums and redeemers get the same bytes as in cardano-cli. A datum hash is over the bytes, so an
output that was locked with the hash of the same value in other bytes, for example with lists that
start with their length, needs exactly those bytes. Put them into a file and check it with
`transaction hash-script-data --script-data-cbor-file`, then give it as `--tx-in-datum-cbor-file`.

#### Auto-balance mode

When `--socket-path` or `CARDANO_NODE_SOCKET_PATH` is given and `--fee` is **not** explicitly set,
`transaction build` connects to the node, queries UTxO values for the given
inputs and the current protocol parameters, computes the fee automatically,
derives a change output at `--change-address`, and writes a balanced
transaction — matching `cardano-cli transaction build`'s behavior (as
opposed to `build-raw`'s fully manual fee/change accounting):

```bash
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --out-file tx.body
```

| Argument | Description |
|----------|-------------|
| `--socket-path` | Path to the node's Unix domain socket, else `CARDANO_NODE_SOCKET_PATH`. Enables auto-balance mode when `--fee` is omitted |
| `--mainnet` | Use mainnet (network magic 764824073) |
| `--testnet-magic` | Testnet network magic (e.g. 2 for preview, 1 for preprod) |

The fee and the change are those of `cardano-cli transaction build`. Withdrawals, refunds and the
inputs pay for the outputs, the deposits of certificates and proposals, and the fee; what is left goes
to the change address. The fee allows for more key witnesses than the transaction needs, as in
cardano-cli. These are errors, and no file is written:

- an input or reference input that the node does not know
- too little ada or too few tokens in the inputs
- an output or a change below the minimum lovelace. If exactly nothing is left, there is no change output
- a transaction with an embedded datum, or that needs or has a script (an input, `--mint`, a script credential, a guardrails script)
  or spends from a Byron address. This is not supported yet: use `--fee`, and with a Plutus script also `--tx-total-collateral` and
  `--tx-out-return-collateral`, or the whole collateral inputs are lost if the script fails
- a node that is not in the Conway era

A command that asks the node needs one of the two, or the environment variable `CARDANO_NODE_NETWORK_ID` (`mainnet` or a magic number); so does `transaction submit`.

### Example: Simple ADA Transfer

```bash
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --ttl 50000000 \
  --out-file tx.body
```

### Multi-Asset Outputs

To include native tokens in an output, use the extended format:

```
address+lovelace+quantity policy_id.asset_name
```

Example:

```bash
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+2000000+100 a1b2c3...d4e5f6.4d79546f6b656e" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --out-file tx.body
```

The asset name is in hex. Quote the whole argument for the shell, because of the space; quotes inside it are refused.

Several tokens are separated with `+`:

```
address+2000000+100 policy1.asset1+50 policy2.asset2
```

### Including Certificates

```bash
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --certificate-file stake-reg.cert \
  --certificate-file stake-deleg.cert \
  --out-file tx.body
```

### Including Metadata

Create a metadata JSON file with integer keys:

```json
{
  "674": {
    "msg": ["Hello, Cardano!"]
  }
}
```

```bash
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --metadata-json-file metadata.json \
  --out-file tx.body
```

The metadata is attached exactly as cardano-cli attaches it: label `674` sits
at the top level of the transaction metadata, inside Alonzo-era auxiliary data
(`#6.259({0: metadata})`), and the body's auxiliary data hash is its
Blake2b-256. Text and byte strings are limited to 64 bytes and integers to
`-(2^64-1) .. 2^64-1`; out-of-range values are refused with cardano-cli's
error messages. When several metadata files give the same label, the file
given first on the command line wins.

## Dijkstra Transactions

`dijkstra transaction` has the same commands for a node in the Dijkstra era. `build` and `build-raw`
write type `Tx DijkstraEra`, the file that cardano-cli 12 writes. The era has no `--script-valid` and
`--script-invalid`, and four more options, each of which can be repeated:

| Argument | Description |
|----------|-------------|
| `--signed-sub-tx-file` | A signed sub-transaction. Its inputs, outputs, deposits and scripts count in the balance and in the fee |
| `--direct-deposit` | Payment into a stake address, `stake_address+lovelace` |
| `--account-balance-interval` | The balance of an account that the transaction needs |
| `--starting-account-balance-interval` | The same, for the balance before the transaction and its sub-transactions |

A sub-transaction can give more than it takes, and then the transaction around it has to pay for the
rest. `build` does that without being asked, as cardano-cli does, but it prints on stderr which
sub-transactions these are and how much each lacks. With `--fee`, and in `build-raw`, it does not know
the inputs, so look at the outputs yourself: `transaction view` prints every sub-transaction.

Scripts can be guards of a transaction, and a PlutusV4 script can be used wherever a Plutus script
can:

| Argument | Description |
|----------|-------------|
| `--guard-script-file` | A script that has to agree to the transaction. A Plutus script has to be PlutusV4 and needs a redeemer (`--guard-redeemer-file`, `-cbor-file` or `-value`) and `--guard-execution-units`, a native script takes neither |
| `--guard-script-hash` | A script of which only the hash is given |
| `--guard-key-hash` | A key that has to sign, as `--required-signer-hash` |
| `--top-level-guard-key-hash`, `--top-level-guard-script-hash`, `--top-level-guard-script-file` | In a sub-transaction: a guard that the transaction around it has to have. `--top-level-guard-datum-*` gives a script its datum |

`dijkstra sub-transaction build-raw` takes the scripts, datums, metadata and other fields of
`transaction build-raw`, but it runs only PlutusV4 scripts. If it runs one it needs
`--protocol-params-file`.

`sign`, `witness`, `assemble`, `txid`, `calculate-min-fee` and `submit` take the era
from the file, with or without `dijkstra` in front.

## Signing a Transaction

```bash
dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --out-file tx.signed
```

Multiple signing keys can be provided:

```bash
dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --signing-key-file stake.skey \
  --out-file tx.signed
```

A transaction that has signatures already keeps them, so several people can sign one after another.

## Submitting a Transaction

```bash
dugite-cli transaction submit \
  --tx-file tx.signed \
  --socket-path ./node.sock \
  --testnet-magic 2
```

The node validates the transaction (Phase-1 and Phase-2 for Plutus transactions) and, if valid, adds it to the mempool for propagation.

## Viewing a Transaction

```bash
dugite-cli transaction view --tx-file tx.signed
```

It prints the type, the size and the hash of the transaction, and then every field of its body: the inputs, the outputs with their whole addresses, tokens, datums and reference scripts, the fee, the certificates, the withdrawals, the votes and so on. Of a Dijkstra transaction also the direct deposits, the guards, the conditions for account balances, and the body of each sub-transaction in the same way. A field that this version does not know is printed as `Unknown field`, with its CBOR. So read the output before you sign a transaction that you have from someone else.

`debug transaction view` prints what cardano-cli 12 prints of a transaction, in JSON or with
`--output-yaml` in YAML. cardano-cli leaves out the network, the auxiliary data hash and the script data
hash, which `transaction view` has. With `--tx-body-file` instead of `--tx-file` it leaves out the
signatures:

```bash
dugite-cli debug transaction view --tx-file tx.signed
```

`debug transaction view` shows everything in a Conway transaction, as cardano-cli 11.7 does, in JSON or
with `--output-yaml` in YAML. With `--tx-body-file` instead of `--tx-file` it leaves out the
signatures:

```bash
dugite-cli debug transaction view --tx-file tx.signed
```

## Transaction ID

Compute the transaction hash:

```bash
dugite-cli transaction txid --tx-file tx.body
```

Works with signed and unsigned transactions. The output is that of cardano-cli:

```json
{
    "txhash": "f3eb20cbb0f551eb877a486d6a4c6616930a9c78846734f28dd1fd9dc75c601b"
}
```

`--output-text` prints the hash alone, for scripts, and `--output-yaml` prints YAML.

## Calculate Minimum Fee

```bash
dugite-cli transaction calculate-min-fee \
  --tx-body-file tx.body \
  --witness-count 2 \
  --protocol-params-file protocol-params.json
```

Output:

```json
{
    "fee": 168449
}
```

`--output-text` prints `168449 Lovelace` and `--output-yaml` prints `fee: 168449`. The fee is that of the transaction with `--witness-count` more key witnesses:

- `txFeeFixed + txFeePerByte * size`
- the execution units of the Plutus scripts at `executionUnitPrices`
- the reference scripts: give their total size with `--reference-script-size`. The price per byte rises by a fifth every 25600 bytes.

Use `--byron-witness-count` for inputs at Byron addresses. Each counts as 145 bytes, as in cardano-cli. The witness for an old Daedalus address with a derivation path is larger, so there the fee can be too low: add 44 lovelace (`txFeePerByte`) for each byte more. A protocol parameters file that lacks one of the values is refused. So is a file with a transaction of an era before Conway. For a Dijkstra transaction the file must have the parameters of Dijkstra.

To get the current protocol parameters:

```bash
dugite-cli query protocol-parameters \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --out-file protocol-params.json
```

## Calculate Minimum Required UTxO

Compute the minimum lovelace required for a transaction output to satisfy the ledger, `(160 + size of the output) * utxoCostPerByte`. The lovelace in `--tx-out` does not count:

```bash
dugite-cli transaction calculate-min-required-utxo \
  --protocol-params-file protocol-params.json \
  --tx-out "addr_test1qz...+0+1 policy1"
```

Output:

```
Coin 1120600
```

This is particularly useful when constructing outputs that carry native tokens, since the minimum lovelace depends on the byte-size of the value bundle (number of policy IDs, asset names, and quantities).

## Creating Witnesses

For multi-signature workflows, you can create witnesses separately and assemble them:

### Create a Witness

```bash
dugite-cli transaction witness \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --out-file payment.witness
```

### Assemble a Transaction

```bash
dugite-cli transaction assemble \
  --tx-body-file tx.body \
  --witness-file payment.witness \
  --witness-file stake.witness \
  --out-file tx.signed
```

## Policy ID

Compute the policy ID (Blake2b-224 hash) of a native script or a Plutus script:

```bash
dugite-cli transaction policyid --script-file policy.script
```

## Script Files

Every option that takes a script file reads the same files as cardano-cli:

- a native script as JSON, or a text envelope of type `SimpleScript`;
- a text envelope of type `PlutusScriptV1`, `PlutusScriptV2` or `PlutusScriptV3`. The program may be
  wrapped in one or in two CBOR byte strings; both files give the same script and the same hash.

`hash script`, `transaction policyid` and the script options of `transaction build` refuse a Plutus script that does not
decode. As in cardano-cli, `--tx-out-reference-script-file` and `--stake-script-file` do not look
inside: a reference script or a script credential made from a broken file can lock funds for good, so
check the file with `hash script` first.

## Hash Script Data

Print the hash of a datum, the value that a script output carries when it names
its datum by hash:

```bash
dugite-cli transaction hash-script-data --script-data-file datum.json
```

Exactly one of these is required:

| Argument | Description |
|----------|-------------|
| `--script-data-file` | JSON file in the detailed schema: `{"int": 42}` |
| `--script-data-value` | JSON without a schema: `42` is a number, `{"int": 42}` is a map |
| `--script-data-cbor-file` | CBOR file; the hash is taken over its bytes as they are |

## Complete Workflow

```bash
# 1. Query UTxOs to find inputs
dugite-cli query utxo \
  --address addr_test1qz... \
  --socket-path ./node.sock \
  --testnet-magic 2

# 2. Get protocol parameters for fee calculation
dugite-cli query protocol-parameters \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --out-file pp.json

# 3. Build the transaction. The second output is the change: the input less 5000000 and the fee
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qr...+5000000" \
  --tx-out "addr_test1qz...+4800000" \
  --fee 200000 \
  --out-file tx.body

# 4. Calculate the exact fee
dugite-cli transaction calculate-min-fee \
  --tx-body-file tx.body \
  --witness-count 1 \
  --protocol-params-file pp.json

# 5. Repeat step 3 with that --fee, and with the change that is left then

# 6. Sign
dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --out-file tx.signed

# 7. Submit
dugite-cli transaction submit \
  --tx-file tx.signed \
  --socket-path ./node.sock \
  --testnet-magic 2
```
