# Stake Pool Commands

The `dugite-cli stake-pool` subcommands manage stake pool key generation, pool registration, and operational certificate issuance.

## key-gen

Generate pool cold keys and an operational certificate counter:

```bash
dugite-cli stake-pool key-gen \
  --cold-verification-key-file cold.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-counter-file opcert.counter
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Output path for the cold verification key |
| `--cold-signing-key-file` | Yes | Output path for the cold signing key |
| `--operational-certificate-counter-file` | Yes | Output path for the opcert issue counter |

## id

Get the pool ID (Blake2b-224 hash of the cold verification key):

```bash
dugite-cli stake-pool id \
  --cold-verification-key-file cold.vkey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Path to the cold verification key |

## vrf-key-gen

Generate a VRF key pair:

```bash
dugite-cli stake-pool vrf-key-gen \
  --verification-key-file vrf.vkey \
  --signing-key-file vrf.skey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | Yes | Output path for the VRF verification key |
| `--signing-key-file` | Yes | Output path for the VRF signing key |

## kes-key-gen

Generate a KES key pair:

```bash
dugite-cli stake-pool kes-key-gen \
  --verification-key-file kes.vkey \
  --signing-key-file kes.skey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | Yes | Output path for the KES verification key |
| `--signing-key-file` | Yes | Output path for the KES signing key |

## issue-op-cert

Issue an operational certificate:

```bash
dugite-cli stake-pool issue-op-cert \
  --kes-verification-key-file kes.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-issue-counter-file opcert.counter \
  --kes-period 400 \
  --out-file opcert.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| `--kes-verification-key-file` | Yes | Path to the KES verification key |
| `--cold-signing-key-file` | Yes | Path to the cold signing key |
| `--operational-certificate-issue-counter-file` | Yes | Path to the opcert issue counter. Same spellings as `node issue-op-cert`: `--operational-certificate-issue-counter` and the legacy `--operational-certificate-counter-file` are accepted as aliases |
| `--kes-period` | Yes | Current KES period |
| `--out-file` | Yes | Output path for the operational certificate |

This is the same underlying implementation as `node issue-op-cert` (see
[Node Commands](node-commands.md)) — the two subcommands are interchangeable.

## registration-certificate

Create a stake pool registration certificate:

```bash
dugite-cli stake-pool registration-certificate \
  --cold-verification-key-file cold.vkey \
  --vrf-verification-key-file vrf.vkey \
  --pledge 500000000 \
  --cost 340000000 \
  --margin 0.02 \
  --reward-account-verification-key-file stake.vkey \
  --pool-owner-verification-key-file stake.vkey \
  --single-host-pool-relay relay.example.com --pool-relay-port 3001 \
  --metadata-url "https://example.com/pool-metadata.json" \
  --metadata-hash "a1b2c3d4..." \
  --testnet-magic 2 \
  --out-file pool-reg.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Path to the cold verification key |
| `--vrf-verification-key-file` | Yes | Path to the VRF verification key |
| `--pledge` | Yes | Pledge amount in lovelace |
| `--cost` | Yes | Fixed cost per epoch in lovelace |
| `--margin` | Yes | Pool margin from 0 to 1, kept as an exact fraction: `0.02`, `2e-2` or `1/50` |
| `--reward-account-verification-key-file` | Yes | Stake key for the reward account |
| `--pool-owner-verification-key-file` | Yes | Pool owner stake key (can be repeated) |
| `--pool-relay-ipv4` | No | IPv4 address of a relay |
| `--pool-relay-ipv6` | No | IPv6 address of a relay |
| `--pool-relay-port` | With an address or a single host | Port of that relay; there is no default |
| `--single-host-pool-relay` | No | DNS name of a relay with an A or AAAA record |
| `--multi-host-pool-relay` | No | DNS name with an SRV record (e.g., `_cardano._tcp.example.com`); it has no port |
| `--metadata-url` | With `--metadata-hash` | URL to pool metadata JSON, at most 128 bytes |
| `--metadata-hash` | With `--metadata-url` | Blake2b-256 hash of the metadata file (64 hex digits) |
| `--mainnet` or `--testnet-magic` | Yes, or `CARDANO_NODE_NETWORK_ID` | Network of the reward account |
| `--out-file` | Yes | Output path for the certificate |

The relay options can be repeated and work as in cardano-cli. The certificate has the relays in
the order of the command line. A relay with an address has `--pool-relay-ipv4`,
`--pool-relay-ipv6` or both, and one `--pool-relay-port`. After `--single-host-pool-relay` comes
its `--pool-relay-port`:

```bash
  --pool-relay-ipv4 203.0.113.7 --pool-relay-ipv6 2001:db8::7 --pool-relay-port 3001 \
  --single-host-pool-relay relay.example.com --pool-relay-port 3001 \
  --multi-host-pool-relay _cardano._tcp.example.com \
```

## metadata-hash

Compute the Blake2b-256 hash of a pool metadata file:

```bash
dugite-cli stake-pool metadata-hash \
  --pool-metadata-file pool-metadata.json
```

Output:

```
a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2
```

This hash is required when registering a pool. The metadata file must be served at the URL specified in the registration certificate and the hash must match. The file contents at that URL are checked by other nodes during pool discovery.

**Example pool metadata file:**

```json
{
  "name": "Sandstone Pool",
  "description": "A Cardano stake pool running Dugite",
  "ticker": "SAND",
  "homepage": "https://sandstone.io"
}
```

## retirement-certificate

Create a stake pool retirement certificate:

```bash
dugite-cli stake-pool retirement-certificate \
  --cold-verification-key-file cold.vkey \
  --epoch 500 \
  --out-file pool-retire.cert
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Path to the cold verification key |
| `--epoch` | Yes | Epoch at which the pool retires |
| `--out-file` | Yes | Output path for the certificate |

## Complete Pool Registration Workflow

```bash
# 1. Generate all keys
dugite-cli stake-pool key-gen \
  --cold-verification-key-file cold.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-counter-file opcert.counter

dugite-cli stake-pool vrf-key-gen \
  --verification-key-file vrf.vkey \
  --signing-key-file vrf.skey

dugite-cli stake-pool kes-key-gen \
  --verification-key-file kes.vkey \
  --signing-key-file kes.skey

# 2. Issue operational certificate
dugite-cli stake-pool issue-op-cert \
  --kes-verification-key-file kes.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-counter-file opcert.counter \
  --kes-period 400 \
  --out-file opcert.cert

# 3. Create registration certificate
dugite-cli stake-pool registration-certificate \
  --cold-verification-key-file cold.vkey \
  --vrf-verification-key-file vrf.vkey \
  --pledge 500000000 \
  --cost 340000000 \
  --margin 0.02 \
  --reward-account-verification-key-file stake.vkey \
  --pool-owner-verification-key-file stake.vkey \
  --single-host-pool-relay relay.example.com --pool-relay-port 3001 \
  --metadata-url "https://example.com/pool.json" \
  --metadata-hash "a1b2c3..." \
  --testnet-magic 2 \
  --out-file pool-reg.cert

# 4. Submit registration in a transaction
dugite-cli transaction build \
  --tx-in "abc123...#0" \
  --tx-out "addr_test1qz...+5000000" \
  --change-address "addr_test1qp..." \
  --socket-path ./node.sock \
  --testnet-magic 2 \
  --certificate-file pool-reg.cert \
  --out-file tx.body

dugite-cli transaction sign \
  --tx-body-file tx.body \
  --signing-key-file payment.skey \
  --signing-key-file cold.skey \
  --signing-key-file stake.skey \
  --out-file tx.signed

dugite-cli transaction submit \
  --tx-file tx.signed \
  --socket-path ./node.sock \
  --testnet-magic 2
```
