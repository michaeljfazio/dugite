# Stake Address Commands

The `dugite-cli stake-address` subcommands manage stake key generation, reward address construction, and certificate creation for staking operations.

## key-gen

Generate a stake key pair:

```bash
dugite-cli stake-address key-gen \
  --verification-key-file stake.vkey \
  --signing-key-file stake.skey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | Yes | Output path for the stake verification key |
| `--signing-key-file` | Yes | Output path for the stake signing key |

## build

Build a stake (reward) address from a stake verification key or a script:

```bash
dugite-cli stake-address build \
  --stake-verification-key-file stake.vkey \
  --testnet-magic 2
```

| Flag | Required | Default | Description |
|------|----------|---------|-------------|
| `--stake-verification-key`, `--stake-verification-key-file`, `--stake-key-hash` or `--stake-script-file` | Yes, one | | The key, its file, its hash, or a script |
| `--mainnet` or `--testnet-magic` | Yes, or `CARDANO_NODE_NETWORK_ID` | | Network of the address |
| `--out-file` | No | | Output file (prints to stdout if omitted) |

## registration-certificate

Create a stake address registration certificate:

```bash
# Conway era (with deposit)
dugite-cli stake-address registration-certificate \
  --stake-verification-key-file stake.vkey \
  --key-reg-deposit-amt 2000000 \
  --out-file stake-reg.cert

# Legacy Shelley era (no deposit parameter)
dugite-cli stake-address registration-certificate \
  --stake-verification-key-file stake.vkey \
  --out-file stake-reg.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| Stake credential | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| `--key-reg-deposit-amt` | No | Deposit amount in lovelace (Conway era; omit for legacy Shelley cert) |
| `--out-file` | Yes | Output path for the certificate |

The deposit amount should match the current `stakeAddressDeposit` protocol parameter (typically 2 ADA = 2000000 lovelace).

## deregistration-certificate

Create a stake address deregistration certificate to reclaim the deposit:

```bash
dugite-cli stake-address deregistration-certificate \
  --stake-verification-key-file stake.vkey \
  --key-reg-deposit-amt 2000000 \
  --out-file stake-dereg.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| Stake credential | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| `--key-reg-deposit-amt` | No | Deposit refund amount (Conway era; omit for legacy Shelley cert) |
| `--out-file` | Yes | Output path for the certificate |

## delegation-certificate

Create a stake delegation certificate to delegate to a stake pool:

```bash
dugite-cli stake-address delegation-certificate \
  --stake-verification-key-file stake.vkey \
  --stake-pool-id pool1abc... \
  --out-file delegation.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| Stake credential | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| Stake pool | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| `--out-file` | Yes | Output path for the certificate |

## vote-delegation-certificate

Create a vote delegation certificate (Conway era) to delegate voting power to a DRep:

```bash
# Delegate to a specific DRep
dugite-cli stake-address vote-delegation-certificate \
  --stake-verification-key-file stake.vkey \
  --drep-verification-key-file drep.vkey \
  --out-file vote-deleg.cert

# Delegate to always-abstain
dugite-cli stake-address vote-delegation-certificate \
  --stake-verification-key-file stake.vkey \
  --always-abstain \
  --out-file vote-deleg.cert

# Delegate to always-no-confidence
dugite-cli stake-address vote-delegation-certificate \
  --stake-verification-key-file stake.vkey \
  --always-no-confidence \
  --out-file vote-deleg.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| Stake credential | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| DRep | Yes | One of the [options below](#naming-a-credential-a-pool-or-a-drep) |
| `--out-file` | Yes | Output path for the certificate |

## Naming a credential, a pool or a DRep

The certificate commands take exactly one option of each kind they need. Without one, or with two of a
kind, they fail, as in `cardano-cli`.

| Kind | Options |
|------|---------|
| Stake credential | `--stake-verification-key` (bech32 or hex), `--stake-verification-key-file`, `--stake-key-hash`, `--stake-script-file`, `--stake-address` |
| Stake pool | `--stake-pool-id` (bech32 or hex), `--stake-pool-verification-key`, `--stake-pool-verification-extended-key`, `--cold-verification-key-file` |
| DRep | `--drep-verification-key`, `--drep-verification-key-file`, `--drep-key-hash`, `--drep-script-hash`, `--always-abstain`, `--always-no-confidence` |

## key-hash

Get the Blake2b-224 hash of a stake verification key:

```bash
dugite-cli stake-address key-hash \
  --stake-verification-key-file stake.vkey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--stake-verification-key` or `--stake-verification-key-file` | Yes, one | The key (bech32 or hex) or its file |
| `--out-file` | No | Output file (prints to stdout if omitted) |

This is the cardano-cli-compatible equivalent of `dugite-cli key
verification-key-hash --verification-key-file stake.vkey` (see
[Key Generation](key-generation.md)).

## Complete Staking Workflow

```bash
# 1. Generate stake keys
dugite-cli stake-address key-gen \
  --verification-key-file stake.vkey \
  --signing-key-file stake.skey

# 2. Create registration certificate
dugite-cli stake-address registration-certificate \
  --stake-verification-key-file stake.vkey \
  --key-reg-deposit-amt 2000000 \
  --out-file stake-reg.cert

# 3. Create delegation certificate
dugite-cli stake-address delegation-certificate \
  --stake-verification-key-file stake.vkey \
  --stake-pool-id pool1abc... \
  --out-file delegation.cert

# 4. Submit both in a single transaction
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --certificate-file stake-reg.cert \
  --certificate-file delegation.cert \
  --out-file tx.body

dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --signing-key-file stake.skey \
  --out-file tx.signed

dugite-cli transaction submit \
  --tx-file tx.signed \
  --socket-path ./node.sock \
  --testnet-magic 2
```
