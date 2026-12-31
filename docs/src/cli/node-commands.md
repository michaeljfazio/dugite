# Node Commands

The `dugite-cli node` subcommands manage cold keys, KES keys, VRF keys, and operational certificates for block producer setup.

> Signing keys are written with mode `0600` (owner only), also over an existing file with wider
> rights. A payment, stake, cold, genesis, DRep or committee key never overwrites a read-only
> file, so `chmod 400` protects it. KES and VRF keys replace whatever is there. cardano-node
> refuses to start with a VRF key file that other users can access.

## key-gen

Generate a cold key pair and an operational certificate issue counter:

```bash
dugite-cli node key-gen \
  --cold-verification-key-file cold.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-issue-counter-file opcert.counter
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Output path for the cold verification key |
| `--cold-signing-key-file` | Yes | Output path for the cold signing key |
| `--operational-certificate-issue-counter-file` | Yes | Output path for the opcert issue counter. Canonical cardano-cli spelling; `--operational-certificate-issue-counter` and the legacy `--operational-certificate-counter-file` are accepted as aliases |
| `--key-output-bech32` | No | Write keys as bech32 instead of a text envelope (cardano-cli), instead of `--key-output-text-envelope` |
| `--key-output-text-envelope` | No | Write keys as a text envelope (default; cardano-cli) |
| `--key-output-format` | No | Deprecated cardano-cli spelling: `text-envelope` or `bech32`. Superseded by the two flags above but still accepted |

The cold key identifies your stake pool. Keep the signing key offline (air-gapped) after initial setup.

## key-gen-KES

Generate a KES (Key Evolving Signature) key pair. The canonical cardano-cli
subcommand casing is `key-gen-KES` (cardano-cli itself rejects the lowercase
form); dugite also accepts `key-gen-kes` as a backward-compatible alias.

```bash
dugite-cli node key-gen-KES \
  --verification-key-file kes.vkey \
  --signing-key-file kes.skey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | Yes | Output path for the KES verification key |
| `--signing-key-file` | Yes | Output path for the KES signing key |
| `--signing-key-file-in-place` | No | Instead of `--signing-key-file`: write into the file itself, which keeps its owner, permissions and hard links |
| `--key-output-bech32` | No | Write keys as bech32 instead of a text envelope |
| `--key-output-text-envelope` | No | Write keys as a text envelope (default) |
| `--key-output-format` | No | Deprecated: `text-envelope` or `bech32` |

KES keys are rotated periodically. Each key is valid for a limited number of KES periods (62 periods on mainnet, approximately 90 days total).

## key-gen-VRF

Generate a VRF (Verifiable Random Function) key pair. Canonical casing is
`key-gen-VRF`; `key-gen-vrf` is accepted as an alias.

```bash
dugite-cli node key-gen-VRF \
  --verification-key-file vrf.vkey \
  --signing-key-file vrf.skey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | Yes | Output path for the VRF verification key |
| `--signing-key-file` | Yes | Output path for the VRF signing key |
| `--signing-key-file-in-place` | No | Instead of `--signing-key-file`: write into the file itself, which keeps its owner, permissions and hard links |
| `--key-output-bech32` | No | Write keys as bech32 instead of a text envelope |
| `--key-output-text-envelope` | No | Write keys as a text envelope (default) |
| `--key-output-format` | No | Deprecated: `text-envelope` or `bech32` |

VRF keys are used for slot leader election and do not need rotation.

## key-gen-BLS

Generate a BLS key pair, which a pool registers in the Dijkstra era to vote for Leios endorser
blocks. The options are those of `key-gen-VRF`.

```bash
dugite-cli node key-gen-BLS \
  --verification-key-file bls.vkey \
  --signing-key-file bls.skey
```

`dijkstra stake-pool bls-registration-certificate online` makes the certificate that adds the key to
a pool, with the pool's other parameters as the node has them. `offline` takes the parameters as
options, or from the output of `query pool-state` (`--pool-state-file`).

## key-hash-VRF

Get the Blake2b-256 hash of a VRF verification key. Canonical casing is
`key-hash-VRF`; `key-hash-vrf` is accepted as an alias.

```bash
dugite-cli node key-hash-VRF \
  --verification-key-file vrf.vkey
```

| Flag | Required | Description |
|------|----------|-------------|
| `--verification-key-file` | One of these two | Path to the VRF verification key file |
| `--verification-key` | One of these two | VRF verification key as an inline bech32 or hex STRING (cardano-cli alternative to the `-file` form) |
| `--out-file` | No | Write the hash to a file instead of stdout |

Note this hash uses Blake2b-256 (32 bytes) — a different convention from
`key verification-key-hash`, which is Blake2b-224 (28 bytes) and rejects
VRF/KES key types outright.

## issue-op-cert

Issue an operational certificate binding the cold key to the current KES key:

```bash
dugite-cli node issue-op-cert \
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
| `--operational-certificate-issue-counter-file` | Yes | Path to the opcert issue counter (incremented automatically). `--operational-certificate-issue-counter` and `--operational-certificate-counter-file` are accepted as aliases |
| `--kes-period` | Yes | Current KES period (`current_slot / slots_per_kes_period`) |
| `--out-file` | Yes | Output path for the operational certificate |

The opcert must be regenerated each time you rotate KES keys. The counter file is incremented each time to prevent replay attacks.

The counter file must be the one that belongs to the cold key. A file that is damaged, of another
type or of another cold key is an error, and then no certificate is written. As in
cardano-cli the counter is written first and then the certificate, so that a number is never used
twice. Both files are tried before that. If the certificate still cannot be written, the error tells
how to set the counter back: do so, because the chain refuses a certificate more than one above the
pool's last one. If the counter file is lost, make a new one with
`node new-counter`, and take the number from the pool's last certificate on chain plus one
(`query kes-period-info` shows it).

## new-counter

Create a new operational certificate issue counter (useful if the original counter is lost):

```bash
dugite-cli node new-counter \
  --cold-verification-key-file cold.vkey \
  --counter-value 5 \
  --operational-certificate-issue-counter-file opcert.counter
```

| Flag | Required | Description |
|------|----------|-------------|
| `--cold-verification-key-file` | Yes | Path to the cold verification key |
| `--counter-value` | Yes | Counter value to set |
| `--operational-certificate-issue-counter-file` | Yes | Output path for the counter file. `--operational-certificate-issue-counter` and `--operational-certificate-counter-file` are accepted as aliases |
