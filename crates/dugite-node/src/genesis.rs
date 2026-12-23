use anyhow::{Context, Result};
use dugite_ledger::SlotConfig;
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::GenesisSlotLength;
use dugite_primitives::transaction::{DRep, Rational};
use dugite_primitives::value::Lovelace;
use num_bigint::{BigInt, BigUint};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use tracing::{debug, info};

// ──────────────────────────────────────────────────────────────────────────
// Byron genesis
// ──────────────────────────────────────────────────────────────────────────

/// Byron genesis configuration (compatible with cardano-node byron-genesis.json)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
// Fields populated by serde deserialization from cardano-node genesis JSON
pub struct ByronGenesis {
    /// AVVM (Ada Voucher Vending Machine) distribution: base64 pubkey → lovelace
    #[serde(default)]
    pub avvm_distr: HashMap<String, String>,
    /// Non-AVVM initial balances: base58 Byron address → lovelace
    #[serde(default)]
    pub non_avvm_balances: HashMap<String, String>,
    /// Bootstrap stakeholders: KeyHash hex → weight. The KEY SET is the
    /// genesis-key authority (`gdGenesisKeyHashes`) both the delegation and
    /// update-proposal state machines gate on (issue #1084); the weight
    /// itself is irrelevant to that gate.
    #[serde(default, rename = "bootStakeholders")]
    pub boot_stakeholders: HashMap<String, u64>,
    /// Heavy (genesis-key) delegation certificates: issuer KeyHash hex → cert.
    #[serde(default, rename = "heavyDelegation")]
    pub heavy_delegation: HashMap<String, ByronHeavyDelegationEntry>,
    /// System start time (POSIX timestamp)
    #[serde(rename = "startTime")]
    pub _start_time: u64,
    /// Block version data (fee policy, slot duration, etc.)
    #[serde(default)]
    pub block_version_data: ByronBlockVersionData,
    /// Protocol constants (k, protocol magic)
    #[serde(default)]
    pub protocol_consts: ByronProtocolConsts,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
// Fields populated by serde deserialization from cardano-node genesis JSON
pub struct ByronBlockVersionData {
    #[serde(default)]
    pub slot_duration: String,
    // These are the GENESIS values — `UPI.State.adoptedProtocolParameters`
    // (issue #1084) is seeded from them at startup, then Byron's on-chain
    // update system may move them: measured at mainnet Byron epoch 100,
    // cardano-node reports maxBlockSize 32768 / maxTxSize 8192 where genesis
    // says 2000000 / 4096. `seed_byron_genesis` is the ONLY place these are
    // read as "the adopted values" — everywhere else must read
    // `LedgerState.byron.update.adopted_protocol_parameters` instead.
    #[serde(default, rename = "maxBlockSize")]
    pub max_block_size: String,
    #[serde(default, rename = "maxHeaderSize")]
    pub max_header_size: String,
    #[serde(default, rename = "maxTxSize")]
    pub max_tx_size: String,
    #[serde(default, rename = "maxProposalSize")]
    pub max_proposal_size: String,
    #[serde(default, rename = "scriptVersion")]
    pub script_version: u16,
    #[serde(default, rename = "mpcThd")]
    pub mpc_thd: String,
    #[serde(default, rename = "heavyDelThd")]
    pub heavy_del_thd: String,
    #[serde(default, rename = "updateVoteThd")]
    pub update_vote_thd: String,
    #[serde(default, rename = "updateProposalThd")]
    pub update_proposal_thd: String,
    #[serde(default, rename = "updateImplicit")]
    pub update_implicit: String,
    #[serde(default, rename = "softforkRule")]
    pub softfork_rule: ByronSoftforkRule,
    #[serde(default, rename = "txFeePolicy")]
    pub tx_fee_policy: ByronTxFeePolicy,
    #[serde(default, rename = "unlockStakeEpoch")]
    pub unlock_stake_epoch: String,
}

/// `heavyDelegation` map value — one heavyweight delegation certificate as
/// carried in genesis JSON. `cert` is the certificate's signature
/// (hex-encoded 64 bytes); `issuer_pk` is the issuer's raw 64-byte extended
/// verification key (standard base64) — both verified via
/// [`ByronGenesis::heavy_delegation_certs`] (issue #1092). `omega` is the
/// certificate's target epoch — always 0 in every real genesis.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByronHeavyDelegationEntry {
    #[serde(default)]
    pub cert: String,
    #[serde(default, rename = "delegatePk")]
    pub delegate_pk: String,
    #[serde(default, rename = "issuerPk")]
    pub issuer_pk: String,
    #[serde(default)]
    pub omega: u64,
}

/// `softforkRule` — genesis JSON encodes it as an OBJECT (`{initThd, minThd,
/// thdDecrement}`), unlike the on-chain `upprop` wire form, which is a plain
/// 3-tuple. Each value is a `LovelacePortion` numerator over the implicit
/// 1e15 denominator, same scale as the on-chain form.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByronSoftforkRule {
    #[serde(default, rename = "initThd")]
    pub init_thd: String,
    #[serde(default, rename = "minThd")]
    pub min_thd: String,
    #[serde(default, rename = "thdDecrement")]
    pub thd_decrement: String,
}

/// Byron's on-chain `txFeePolicy`, as the genesis file stores it.
///
/// These were parsed into `_summand` / `_multiplier` and DISCARDED, while
/// `ByronFeePolicy` in dugite-ledger hardcoded mainnet's values — and its comment
/// claimed "dugite does not yet parse the Byron `txFeePolicy`", which was not
/// true: it parsed it and dropped it. That is #1067's shape, a field decoded for
/// want of a destination, and it means any network whose genesis carries
/// DIFFERENT values would have been validated against mainnet's from block 1.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByronTxFeePolicy {
    /// `a`, the constant summand, in NANO scale (value x 1e9).
    #[serde(default, rename = "summand")]
    pub summand: String,
    /// `b`, the per-byte multiplier, in NANO scale (value x 1e9).
    #[serde(default, rename = "multiplier")]
    pub multiplier: String,
}

/// The nano scale both `txFeePolicy` values are stored in.
///
/// The struct's previous comment said "both values are x1e12". It is 1e9, and
/// the arithmetic settles it against the real files: mainnet and preprod both
/// carry `summand = 155381000000000` and `multiplier = 43946000000`, and only
/// 1e9 yields Byron's documented `a = 155381` lovelace and
/// `b = 43.946 = 21973/500`. Using 1e12 would have made every Byron minimum fee
/// a thousandfold too small — i.e. accepted transactions cardano-node rejects.
const BYRON_FEE_POLICY_NANO: u64 = 1_000_000_000;

/// The protocol major version at which the Conway era begins.
///
/// Used to decide whether a genesis file *starts* in Conway. A network below
/// this reaches Conway through the Babbage->Conway translation, which is where
/// upstream injects Conway's upgrade parameters; one at or above it never makes
/// that hop and needs them from genesis.
const CONWAY_PROTOCOL_MAJOR: u64 = 9;

impl ByronTxFeePolicy {
    /// `(summand_lovelace, (mult_num, mult_den))` in exact rational form.
    ///
    /// Returns `None` if either field is absent/unparseable, or if the summand is
    /// not a whole number of lovelace after de-scaling — Byron's `a` is a
    /// `Lovelace`, so a fractional value means the genesis is not one this code
    /// can honour, and silently truncating it would put a wrong fee on a
    /// consensus path.
    pub fn to_exact(&self) -> Option<(u64, (u64, u64))> {
        let summand_nano: u128 = self.summand.parse().ok()?;
        let mult_nano: u128 = self.multiplier.parse().ok()?;
        let nano = BYRON_FEE_POLICY_NANO as u128;
        if !summand_nano.is_multiple_of(nano) {
            return None;
        }
        let summand = u64::try_from(summand_nano / nano).ok()?;
        // Reduce mult_nano / 1e9 to lowest terms; the multiplier is genuinely
        // fractional (mainnet's is 21973/500) and must stay exact, because the
        // fee is `a + ceiling(size * b)` over exact rationals.
        let g = gcd_u128(mult_nano, nano).max(1);
        Some((
            summand,
            (
                u64::try_from(mult_nano / g).ok()?,
                u64::try_from(nano / g).ok()?,
            ),
        ))
    }
}

impl ByronBlockVersionData {
    /// Convert to the ledger's `ByronProtocolParameters`, for genesis seeding
    /// (issue #1084). `None` if any field fails to parse — a malformed
    /// genesis is a startup-fatal condition the caller reports, not a value
    /// this conversion silently defaults.
    pub fn to_protocol_parameters(
        &self,
    ) -> Option<dugite_ledger::eras::byron::ByronProtocolParameters> {
        let (tx_summand, tx_mult) = self.tx_fee_policy.to_exact()?;
        Some(dugite_ledger::eras::byron::ByronProtocolParameters {
            script_version: self.script_version,
            slot_duration: self.slot_duration.parse().ok()?,
            max_block_size: self.max_block_size.parse().ok()?,
            max_header_size: self.max_header_size.parse().ok()?,
            max_tx_size: self.max_tx_size.parse().ok()?,
            max_proposal_size: self.max_proposal_size.parse().ok()?,
            mpc_thd: self.mpc_thd.parse().ok()?,
            heavy_del_thd: self.heavy_del_thd.parse().ok()?,
            update_vote_thd: self.update_vote_thd.parse().ok()?,
            update_proposal_thd: self.update_proposal_thd.parse().ok()?,
            update_implicit: self.update_implicit.parse().ok()?,
            soft_fork_rule: (
                self.softfork_rule.init_thd.parse().ok()?,
                self.softfork_rule.min_thd.parse().ok()?,
                self.softfork_rule.thd_decrement.parse().ok()?,
            ),
            tx_fee_policy: (tx_summand, tx_mult),
            unlock_stake_epoch: self.unlock_stake_epoch.parse().ok()?,
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByronProtocolConsts {
    pub k: u64,
    pub protocol_magic: u64,
}

/// A genesis UTxO entry (address bytes + lovelace amount)
#[derive(Debug, Clone)]
pub struct GenesisUtxoEntry {
    pub address: Vec<u8>,
    pub lovelace: u64,
}

impl ByronGenesis {
    /// Load the Byron genesis and compute its Blake2b-256 hash.
    ///
    /// The hash is taken over the canonical re-rendering of the JSON, not over the
    /// file's bytes, as `readGenesisData` does it (cardano-ledger,
    /// `Cardano.Chain.Genesis.Data`):
    /// `GenesisHash $ hashRaw (renderCanonicalJSON genesisDataJSON)`. A Byron
    /// chain's first block names it as its parent.
    pub fn load_with_hash(path: &Path) -> Result<(Self, dugite_primitives::hash::Hash32)> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Byron genesis: {}", path.display()))?;
        let genesis: Self = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Byron genesis: {}", path.display()))?;
        // Byron block application takes its fee policy and `maxTxSize` from the
        // state this genesis seeds. A `blockVersionData` that does not convert
        // would leave `ByronSubState::default()` (a zero fee policy, 4096 bytes):
        // refuse to start rather than validate Byron transactions against it.
        genesis
            .block_version_data
            .to_protocol_parameters()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Byron genesis {}: blockVersionData does not convert to protocol parameters \
                     (a field is unparseable, or the txFeePolicy summand is not whole lovelace)",
                    path.display()
                )
            })?;
        let hash = byron_genesis_hash(content.as_bytes())?;
        debug!(
            genesis_hash = %hash.to_hex(),
            "Byron genesis hash computed"
        );
        Ok((genesis, hash))
    }

    /// Get the protocol magic from the genesis config
    pub fn protocol_magic(&self) -> u64 {
        self.protocol_consts.protocol_magic
    }

    /// Get the security parameter k
    pub fn security_param(&self) -> u64 {
        self.protocol_consts.k
    }

    /// Get the Byron slot duration in milliseconds from genesis config.
    /// Falls back to 20000ms (20s) if not specified or unparseable.
    pub fn slot_duration_ms(&self) -> u64 {
        self.block_version_data
            .slot_duration
            .parse::<u64>()
            .unwrap_or(20_000)
    }

    /// `bootStakeholders`' key set as `Hash28` — the genesis-key authority
    /// (`gdGenesisKeyHashes`) both the delegation and update-proposal state
    /// machines gate on (issue #1084). Weights are irrelevant to that gate.
    pub fn allowed_delegators(
        &self,
    ) -> std::collections::BTreeSet<dugite_primitives::hash::Hash28> {
        self.boot_stakeholders
            .keys()
            .filter_map(|hex| dugite_primitives::hash::Hash28::from_hex(hex).ok())
            .collect()
    }

    /// `heavyDelegation` as [`dugite_ledger::eras::byron::GenesisHeavyDelegationCert`]s,
    /// for genesis seeding (issue #1084, and #1092's signature verification —
    /// design doc §3.3). The map KEY is already the issuer's KeyHash; the
    /// delegate is derived from `delegatePk` (a raw 64-byte extended
    /// verification key, standard base64) via the ledger's `byron_key_hash`.
    /// `cert` is the certificate's own signature (hex-encoded 64 bytes) and
    /// `issuerPk` is the issuer's raw verification key (standard base64) —
    /// both needed to verify the certificate, not just to derive its hashes.
    /// An entry that fails to parse is skipped with a warning rather than
    /// failing genesis load outright — matches `initial_utxos`'s posture on
    /// a malformed individual entry.
    pub fn heavy_delegation_certs(
        &self,
    ) -> Vec<dugite_ledger::eras::byron::GenesisHeavyDelegationCert> {
        use base64::Engine;
        self.heavy_delegation
            .iter()
            .filter_map(|(issuer_hex, entry)| {
                let issuer = match dugite_primitives::hash::Hash28::from_hex(issuer_hex) {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(issuer_hex, "Byron heavyDelegation: bad issuer hash: {e}");
                        return None;
                    }
                };
                let delegate_vk =
                    match base64::engine::general_purpose::STANDARD.decode(&entry.delegate_pk) {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(
                                issuer_hex,
                                "Byron heavyDelegation: bad delegatePk base64: {e}"
                            );
                            return None;
                        }
                    };
                let issuer_vk =
                    match base64::engine::general_purpose::STANDARD.decode(&entry.issuer_pk) {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(
                                issuer_hex,
                                "Byron heavyDelegation: bad issuerPk base64: {e}"
                            );
                            return None;
                        }
                    };
                let signature = match hex::decode(&entry.cert) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(issuer_hex, "Byron heavyDelegation: bad cert hex: {e}");
                        return None;
                    }
                };
                let delegate = dugite_ledger::eras::byron::byron_key_hash(&delegate_vk);
                Some(dugite_ledger::eras::byron::GenesisHeavyDelegationCert {
                    issuer,
                    delegate,
                    issuer_vk,
                    delegate_vk,
                    signature,
                    omega: entry.omega,
                })
            })
            .collect()
    }

    /// Extract the initial UTxO set from both nonAvvmBalances and avvmDistr.
    ///
    /// Returns decoded address bytes and lovelace amounts for all non-zero balances.
    /// For nonAvvmBalances, addresses are base58-decoded directly.
    /// For avvmDistr, base64url Ed25519 public keys are converted to Byron redeem addresses.
    /// The genesis UTxO, including ZERO-VALUE entries.
    ///
    /// cardano-ledger keeps them, and both maps go through the same unfiltered
    /// path:
    ///
    /// ```haskell
    /// -- Cardano/Chain/UTxO/GenesisUTxO.hs
    /// genesisUtxo config = UTxO.fromBalances (avvmBalances <> nonAvvmBalances)
    /// -- Cardano/Chain/UTxO/UTxO.hs
    /// fromBalances = ... . concat . fmap (fromTxOut . uncurry TxOut)
    /// fromTxOut out = fromList [(TxInUtxo (coerce . serializeCborHash $ txOutAddress out) 0, out)]
    /// -- Cardano/Chain/Common/Lovelace.hs
    /// mkLovelace c | c <= maxLovelaceVal = Right (Lovelace c)
    /// ```
    ///
    /// a plain `M.toList` with no filter, and zero IS a valid Lovelace — only
    /// the upper bound is checked. Each TxIn is derived by hashing the output
    /// ADDRESS, so N distinct addresses give N distinct TxIns.
    ///
    /// dugite used to `continue` past zero-value entries, which made its UTxO
    /// set SMALLER than cardano-node's. Measured on preprod, whose Byron genesis
    /// carries 8 `nonAvvmBalances` entries of which SEVEN are zero:
    /// cardano-node's own dump reports count 8 at Byron epochs 1-3 where dugite
    /// reported 1. The balances agreed to the lovelace, which is exactly why
    /// every check that sums was blind to it.
    ///
    /// It is a false REJECT on block validity: a transaction spending one of
    /// those outputs is accepted by cardano-node — the UTxO exists — and was
    /// rejected here with `InputNotFound`, because it was never created.
    ///
    /// Shelley's `initialFunds` has the same property and the same fix; see
    /// `Cardano/Ledger/Shelley/Genesis.hs::genesisUTxO`, another unfiltered
    /// comprehension.
    pub fn initial_utxos(&self) -> Vec<GenesisUtxoEntry> {
        let mut entries = Vec::new();
        let protocol_magic = self.protocol_consts.protocol_magic;

        // Process nonAvvmBalances (base58 Byron addresses)
        for (addr_str, lovelace_str) in &self.non_avvm_balances {
            let lovelace: u64 = match lovelace_str.parse() {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Decode base58 Byron address
            match bs58::decode(addr_str).into_vec() {
                Ok(addr_bytes) => {
                    entries.push(GenesisUtxoEntry {
                        address: addr_bytes,
                        lovelace,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to decode Byron genesis address: {}: {}",
                        &addr_str[..40.min(addr_str.len())],
                        e
                    );
                }
            }
        }

        let non_avvm_count = entries.len();

        // Process avvmDistr (base64url Ed25519 public keys → Byron redeem addresses)
        for (pubkey_b64, lovelace_str) in &self.avvm_distr {
            let lovelace: u64 = match lovelace_str.parse() {
                Ok(v) => v,
                Err(_) => continue,
            };

            match Self::avvm_to_address(pubkey_b64, protocol_magic) {
                Ok(addr_bytes) => {
                    entries.push(GenesisUtxoEntry {
                        address: addr_bytes,
                        lovelace,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to convert AVVM key to address: {}: {}",
                        &pubkey_b64[..20.min(pubkey_b64.len())],
                        e
                    );
                }
            }
        }

        let avvm_count = entries.len() - non_avvm_count;
        debug!(
            non_avvm = non_avvm_count,
            avvm = avvm_count,
            total = entries.len(),
            total_lovelace = entries.iter().map(|e| e.lovelace).sum::<u64>(),
            "Byron genesis: extracted initial UTxOs"
        );

        entries
    }

    /// Convert an AVVM base64url Ed25519 public key to a Byron redeem address.
    ///
    /// The AVVM distribution uses base64url-encoded 32-byte Ed25519 verification keys.
    /// These are converted to Byron redeem addresses following the Haskell reference:
    /// 1. Decode base64url → 32-byte Ed25519 public key
    /// 2. Build SpendingData::Redeem with the raw key bytes
    /// 3. Compute addrRoot = Blake2b-224(SHA3-256(CBOR([AddrType::Redeem, spending_data, attributes])))
    /// 4. Construct CRC-protected Byron address CBOR
    fn avvm_to_address(pubkey_b64: &str, protocol_magic: u64) -> Result<Vec<u8>> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        // Decode base64url key (Haskell normalizes -/_ to +/ before standard base64)
        let key_bytes = URL_SAFE_NO_PAD
            .decode(pubkey_b64)
            .or_else(|_| {
                // Try with padding
                use base64::engine::general_purpose::URL_SAFE;
                URL_SAFE.decode(pubkey_b64)
            })
            .or_else(|_| {
                // Try standard base64 as fallback
                use base64::engine::general_purpose::STANDARD;
                STANDARD.decode(pubkey_b64)
            })
            .with_context(|| "Invalid base64 AVVM key")?;

        anyhow::ensure!(
            key_bytes.len() == 32,
            "AVVM key must be 32 bytes, got {}",
            key_bytes.len()
        );

        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(&key_bytes);

        // Build network tag: None for mainnet (764824073), Some(cbor(magic)) for testnets
        let network_tag = if protocol_magic == 764824073 {
            None
        } else {
            // Network tag is CBOR-serialized protocol magic as bytes
            let mut tag_buf = Vec::new();
            minicbor::encode(protocol_magic as u32, &mut tag_buf)
                .map_err(|e| anyhow::anyhow!("CBOR encode network tag: {e}"))?;
            Some(tag_buf)
        };

        // Build the redeem address via the in-house ByronAddressPayload (M6b).
        let payload = dugite_primitives::address::byron::ByronAddressPayload::new_redeem(
            &pubkey,
            network_tag,
        );
        Ok(payload.to_wire_bytes())
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Shelley genesis
// ──────────────────────────────────────────────────────────────────────────

/// The ledger's network (Haskell `Globals.networkId`): the Shelley genesis
/// `networkId` (cardano-node's `sgNetworkId`) when there is a genesis, else
/// derived from the magic (only mainnet's magic is Mainnet). Block apply and
/// the mempool validators all take the network from here.
pub fn ledger_network_id(
    shelley_genesis: Option<&ShelleyGenesis>,
    network_magic: u64,
) -> dugite_primitives::network::NetworkId {
    use dugite_primitives::network::NetworkId;
    match shelley_genesis {
        // Loading admits only "Mainnet" and "Testnet" (`deserialize_network_id`).
        Some(g) if g.network_id == "Mainnet" => NetworkId::Mainnet,
        Some(_) => NetworkId::Testnet,
        None if network_magic == NetworkId::Mainnet.magic() => NetworkId::Mainnet,
        None => NetworkId::Testnet,
    }
}

/// The Shelley genesis `networkId` is Haskell's `Network`, whose JSON instance
/// is the generic one for two nullary constructors: exactly `"Testnet"` or
/// `"Mainnet"` (cardano-ledger 95b369053fd3,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/BaseTypes.hs` L885-888:
/// `data Network = Testnet | Mainnet deriving (..., ToJSON, FromJSON, ...)`).
/// cardano-node refuses any other value at genesis load, so dugite does too
/// rather than guess a network from the magic.
fn deserialize_network_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match s.as_str() {
        "Mainnet" | "Testnet" => Ok(s),
        other => Err(serde::de::Error::custom(format!(
            "networkId must be \"Mainnet\" or \"Testnet\", got {other:?}"
        ))),
    }
}

/// Haskell `ListMap k v` (cardano-ledger 95b369053fd3, `libs/cardano-data/src/Data/ListMap.hs`
/// L109-122): a JSON object as a list of parsed pairs. One key or value that does not parse
/// refuses the file.
///
/// The order is aeson's `KM.toList`, ascending by key text, not the order in the file: the
/// document is a `Data.Map` before `ListMap` sees it. Only an injection FILE keeps its own
/// order (see [`read_injection_file`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListMap<K, V>(pub Vec<(K, V)>);

impl<K, V> Default for ListMap<K, V> {
    fn default() -> Self {
        ListMap(Vec::new())
    }
}

impl<K, V> ListMap<K, V> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, (K, V)> {
        self.0.iter()
    }
}

/// `FromJSONKey`: a type a genesis object key parses into.
pub trait GenesisKey: Sized {
    fn from_key(key: &str) -> std::result::Result<Self, String>;
}

/// `KeyHash`: `hashFromTextAsHex`, hex of exactly the hash's length.
impl GenesisKey for Hash28 {
    fn from_key(key: &str) -> std::result::Result<Self, String> {
        Hash28::from_hex(key).map_err(|e| format!("invalid key hash {key:?}: {e}"))
    }
}

impl<'de, K: GenesisKey, V: Deserialize<'de>> Deserialize<'de> for ListMap<K, V> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        BTreeMap::<String, V>::deserialize(d)?
            .into_iter()
            .map(|(k, v)| Ok((K::from_key(&k).map_err(serde::de::Error::custom)?, v)))
            .collect::<std::result::Result<_, _>>()
            .map(ListMap)
    }
}

/// An `initialFunds` address, as the bytes the file gives.
///
/// `parseAddr` (cardano-ledger 95b369053fd3, `Cardano/Ledger/Address.hs` L250-261):
///
/// ```haskell
/// parseAddr t = do
///   bytes <- either badHex return (B16.decode (Text.encodeUtf8 t))
///   decodeAddr bytes
///   where
///     badHex h = fail $ "Addresses are expected in hex encoding for now: " ++ show h
/// ```
///
/// Hex only, never bech32, and `decodeAddr` is the strict decoder: no byte left over, a
/// pointer in range, and no reward account (which is not an `Addr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenesisAddress(pub Vec<u8>);

impl GenesisKey for GenesisAddress {
    fn from_key(key: &str) -> std::result::Result<Self, String> {
        use dugite_primitives::Address;
        let bytes = hex::decode(key).map_err(|e| {
            format!("initialFunds: addresses are expected in hex encoding, got {key:?}: {e}")
        })?;
        match Address::from_bytes_at_decoder_version(&bytes, 9) {
            Ok(Address::Reward(_)) => Err(format!(
                "initialFunds: {key} is a reward account, not an address"
            )),
            Ok(_) => Ok(GenesisAddress(bytes)),
            Err(e) => Err(format!("initialFunds: invalid address {key}: {e}")),
        }
    }
}

/// Shelley genesis configuration (compatible with cardano-node shelley-genesis.json).
///
/// Required and optional keys are those of `FromJSON ShelleyGenesis` (cardano-ledger
/// 95b369053fd3, `Shelley/Genesis.hs` L494-513): `genDelegs` and `initialFunds` are `.:`,
/// `staking` and `extraConfig` are `.:?`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelleyGenesis {
    #[serde(deserialize_with = "within::<u32, _>")]
    pub network_magic: u64,
    #[serde(deserialize_with = "deserialize_network_id")]
    pub network_id: String,
    pub system_start: String,
    #[serde(deserialize_with = "de_active_slots_coeff")]
    pub active_slots_coeff: AlonzoRational,
    pub security_param: u64,
    pub epoch_length: u64,
    /// Exact, in microseconds; see [`GenesisSlotLength`] for the Haskell parse it reproduces.
    pub slot_length: GenesisSlotLength,
    pub max_lovelace_supply: u64,
    pub max_k_e_s_evolutions: u64,
    pub slots_per_k_e_s_period: u64,
    pub update_quorum: u64,
    pub protocol_params: ShelleyGenesisProtocolParams,
    /// Genesis delegation keys: genesis_credential_hash → (delegate_hash, vrf_hash).
    /// Present on all networks; used for BFT overlay in early Shelley.
    pub gen_delegs: ListMap<Hash28, GenDelegPair>,
    /// Initial UTxO set for the Shelley era: address to lovelace. Empty on
    /// mainnet/preview/preprod; used by custom devnets.
    pub initial_funds: ListMap<GenesisAddress, u64>,
    /// Initial staking configuration: pool registrations and stake delegations.
    /// Absent on mainnet/preview/preprod; used by custom devnets.
    #[serde(default)]
    pub staking: Option<ShelleyGenesisStaking>,
    /// `extraConfig`: initial funds and staking data injected outside the legacy
    /// `initialFunds` / `staking` fields (cardano-cli 11.7 `create-testnet-data`
    /// writes them here). Read by [`ShelleyGenesis::load_with_hash`], which folds
    /// the resolved data into `initial_funds` and `staking`; see
    /// [`ShelleyExtraConfig`].
    #[serde(default)]
    pub extra_config: Option<ShelleyExtraConfig>,
}

/// `ShelleyExtraConfig` (cardano-ledger `95b369053fd3`,
/// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Genesis.hs` L214-260): three
/// optional injection sources, each absent (`NoInjection`) unless the key is
/// present. `FromJSON` is `obj .:? "initialFunds" .!= NoInjection` and likewise
/// `stakePools`, `stakeCredentials` (L255-260).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelleyExtraConfig {
    #[serde(default)]
    pub initial_funds: Option<InjectionData<GenesisAddress, u64>>,
    #[serde(default)]
    pub stake_pools: Option<InjectionData<Hash28, ShelleyGenesisPool>>,
    #[serde(default)]
    pub stake_credentials: Option<InjectionData<Hash28, Hash28>>,
}

/// `InjectionData k v` as JSON (same file, L833-846): an object with either
/// `"data": {key: value, ..}` (embedded) or `"file": [path segments]` plus
/// `"hash": <blake2b-256 hex>` (read from a file next to the genesis and
/// hash-checked); neither is `NoInjection`; BOTH `file` and `data` is a parse
/// error.
#[derive(Debug, Clone, Deserialize)]
#[serde(bound(deserialize = "K: GenesisKey, V: Deserialize<'de>"))]
pub struct InjectionData<K, V> {
    #[serde(default)]
    pub file: Option<Vec<String>>,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default = "no_injected_data")]
    pub data: Option<ListMap<K, V>>,
}

fn no_injected_data<K, V>() -> Option<ListMap<K, V>> {
    None
}

/// A genesis delegation pair: delegate key hash and VRF key hash.
#[derive(Debug, Clone, Deserialize)]
pub struct GenDelegPair {
    pub delegate: Hash28,
    pub vrf: Hash32,
}

/// Initial staking configuration from Shelley genesis. Both keys are required
/// (`FromJSON ShelleyGenesisStaking`, `Shelley/Genesis.hs` L521-526).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShelleyGenesisStaking {
    /// Pool registrations: pool id to pool parameters.
    pub pools: ListMap<Hash28, ShelleyGenesisPool>,
    /// Stake delegations: stake key hash to pool id.
    pub stake: ListMap<Hash28, Hash28>,
}

/// A pool registration entry in Shelley genesis staking config: `FromJSON
/// (StakePoolParams era)` (cardano-ledger 95b369053fd3, `State/StakePool.hs` L589-604):
///
/// ```haskell
/// -- Preserved for backward-compatibility,
/// -- "publicKey" and "rewardAccount" are old misnomers.
/// StakePoolParams
///   <$> ((obj .: "poolId") <|> (obj .: "publicKey"))
///   <*> obj .: "vrf"
///   <*> obj .:? "blsKey" .!= SNothing
///   <*> obj .: "pledge"
///   <*> obj .: "cost"
///   <*> obj .: "margin"
///   <*> ((obj .: "accountAddress") <|> (obj .: "rewardAccount"))
///   <*> obj .: "owners"
///   <*> obj .: "relays"
///   <*> obj .: "metadata"
/// ```
///
/// `publicKey` is the POOL ID under its old name, not the VRF key hash. The pool is
/// registered under the key of its map entry, not under this field (`Map.insert poolId`,
/// `Shelley/Transition.hs` L534-540).
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawGenesisPool")]
pub struct ShelleyGenesisPool {
    pub vrf: Hash32,
    pub pledge: u64,
    pub cost: u64,
    /// `ppMargin :: UnitInterval`
    pub margin: AlonzoRational,
    pub account_address: GenesisAccountAddress,
    pub owners: BTreeSet<Hash28>,
    pub relays: Vec<GenesisRelay>,
    pub metadata: Option<GenesisPoolMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawGenesisPool {
    pool_id: Option<Hash28>,
    public_key: Option<Hash28>,
    vrf: Hash32,
    #[serde(default)]
    bls_key: Option<serde_json::Value>,
    pledge: u64,
    cost: u64,
    #[serde(deserialize_with = "de_pool_margin")]
    margin: AlonzoRational,
    account_address: Option<GenesisAccountAddress>,
    reward_account: Option<GenesisAccountAddress>,
    owners: BTreeSet<Hash28>,
    relays: Vec<GenesisRelay>,
    // `Option::deserialize` makes the key required, and `null` still `None`.
    #[serde(deserialize_with = "Option::deserialize")]
    metadata: Option<GenesisPoolMetadata>,
}

impl TryFrom<RawGenesisPool> for ShelleyGenesisPool {
    type Error = String;

    fn try_from(raw: RawGenesisPool) -> std::result::Result<Self, String> {
        if raw.pool_id.or(raw.public_key).is_none() {
            return Err("genesis pool: missing field `poolId`".into());
        }
        if raw.bls_key.is_some() {
            // Haskell keeps the key; the ledger state here has nowhere to put it.
            return Err("genesis pool: `blsKey` is not supported".into());
        }
        let account_address = raw
            .account_address
            .or(raw.reward_account)
            .ok_or("genesis pool: missing field `accountAddress`")?;
        Ok(ShelleyGenesisPool {
            vrf: raw.vrf,
            pledge: raw.pledge,
            cost: raw.cost,
            margin: raw.margin,
            account_address,
            owners: raw.owners,
            relays: raw.relays,
            metadata: raw.metadata,
        })
    }
}

/// `FromJSON AccountAddress` (`Cardano/Ledger/Address.hs` L231-237): `network` and
/// `credential`, both required.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GenesisAccountAddress {
    #[serde(deserialize_with = "deserialize_network_id")]
    network: String,
    credential: GenesisCredential,
}

/// `FromJSON (Credential kr)` (`Cardano/Ledger/Credential.hs` L159-165).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum GenesisCredential {
    #[serde(rename = "scriptHash", alias = "script hash")]
    Script(Hash28),
    #[serde(rename = "keyHash", alias = "key hash")]
    Key(Hash28),
}

impl GenesisAccountAddress {
    /// The 29 bytes of the reward address.
    pub fn to_bytes(&self) -> Vec<u8> {
        let (script_bit, hash) = match self.credential {
            GenesisCredential::Key(h) => (0x00, h),
            GenesisCredential::Script(h) => (0x10, h),
        };
        let network = u8::from(self.network == "Mainnet");
        let mut bytes = vec![0xe0 | script_bit | network];
        bytes.extend_from_slice(hash.as_bytes());
        bytes
    }
}

/// `FromJSON StakePoolRelay` (`State/StakePool.hs` L374-394).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub enum GenesisRelay {
    #[serde(rename = "single host address")]
    SingleHostAddr {
        port: Option<u16>,
        #[serde(rename = "IPv4")]
        ipv4: Option<std::net::Ipv4Addr>,
        #[serde(rename = "IPv6")]
        ipv6: Option<std::net::Ipv6Addr>,
    },
    #[serde(rename = "single host name")]
    SingleHostName {
        port: Option<u16>,
        #[serde(rename = "dnsName")]
        dns_name: String,
    },
    #[serde(rename = "multi host name")]
    MultiHostName {
        #[serde(rename = "dnsName")]
        dns_name: String,
    },
}

impl GenesisRelay {
    pub fn to_ledger(&self) -> dugite_primitives::transaction::Relay {
        use dugite_primitives::transaction::Relay;
        match self.clone() {
            GenesisRelay::SingleHostAddr { port, ipv4, ipv6 } => Relay::SingleHostAddr {
                port,
                ipv4: ipv4.map(|ip| ip.octets()),
                // The ledger holds the wire bytes: four little-endian `Word32`s.
                ipv6: ipv6.map(|ip| {
                    let mut octets = ip.octets();
                    octets.chunks_exact_mut(4).for_each(<[u8]>::reverse);
                    octets
                }),
            },
            GenesisRelay::SingleHostName { port, dns_name } => {
                Relay::SingleHostName { port, dns_name }
            }
            GenesisRelay::MultiHostName { dns_name } => Relay::MultiHostName { dns_name },
        }
    }
}

/// `FromJSON PoolMetadata` (`State/StakePool.hs` L345-350): the hash is hex of any length.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GenesisPoolMetadata {
    pub url: String,
    #[serde(deserialize_with = "de_hex")]
    pub hash: Vec<u8>,
}

/// `parseJsonBase16` (`State/StakePool.hs` L352-357).
fn de_hex<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
    let text = String::deserialize(d)?;
    hex::decode(&text).map_err(|e| serde::de::Error::custom(format!("invalid hex {text:?}: {e}")))
}

/// `extraEntropy`: `parseNonce` of the Shelley genesis parameters (cardano-ledger
/// 8af7a3a915, `Shelley/Genesis.hs` L427-437), an object with `"tag": "NeutralNonce"`, or
/// `"tag": "Nonce"` and the hash under `"contents"`. Holds the ledger's own form, where
/// [`Hash32::ZERO`] is `NeutralNonce`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawNonce")]
pub struct GenesisNonce(pub Hash32);

#[derive(Deserialize)]
struct RawNonce {
    tag: String,
    #[serde(default)]
    contents: Option<serde_json::Value>,
}

impl TryFrom<RawNonce> for GenesisNonce {
    type Error = String;

    fn try_from(raw: RawNonce) -> std::result::Result<Self, String> {
        match raw.tag.as_str() {
            "NeutralNonce" => Ok(Self(Hash32::ZERO)),
            "Nonce" => {
                let contents = raw
                    .contents
                    .ok_or("protocolParams.extraEntropy: missing field `contents`")?;
                let hash: Hash32 = serde_json::from_value(contents)
                    .map_err(|e| format!("protocolParams.extraEntropy: {e}"))?;
                if hash == Hash32::ZERO {
                    // Haskell keeps this apart from `NeutralNonce`; the ledger state cannot.
                    return Err("protocolParams.extraEntropy: an all-zero nonce is not \
                                supported"
                        .into());
                }
                Ok(Self(hash))
            }
            tag => Err(format!("protocolParams.extraEntropy: unknown tag `{tag}`")),
        }
    }
}

/// A number Haskell reads as a narrower type than the `u64` it is kept in: `Word32` for
/// `networkMagic` (`Shelley/Genesis.hs` L309), and per `Shelley/PParams.hs` L106-118 `Word32`
/// for `maxBlockBodySize`, `maxTxSize` and `eMax` and `Word16` for `maxBlockHeaderSize` and
/// `nOpt`. A larger one is refused.
fn within<'de, T, D>(d: D) -> std::result::Result<u64, D::Error>
where
    T: Deserialize<'de> + Into<u64>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(d).map(Into::into)
}

/// `Version` (cardano-ledger 8af7a3a915, `Cardano/Ledger/Binary/Version.hs` L63, L86-87):
/// at most `MaxVersion`.
fn de_protocol_major<'de, D>(d: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    const MAX_VERSION: u64 = 13;
    let major = u64::deserialize(d)?;
    if major > MAX_VERSION {
        return Err(serde::de::Error::custom(format!(
            "protocolVersion.major: {major} is above the highest version, {MAX_VERSION}"
        )));
    }
    Ok(major)
}

/// `.:? key .!= mempty`: a missing or `null` amount is 0.
fn null_as_zero<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    Ok(Option::<u64>::deserialize(d)?.unwrap_or(0))
}

/// Protocol parameters of the Shelley genesis. Required and optional keys are those of
/// `FromJSON LegacyJSONPParams` (cardano-ledger 8af7a3a915, `Shelley/Genesis.hs` L403-425):
/// only `minUTxOValue` and `minPoolCost` may be left out.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelleyGenesisProtocolParams {
    pub min_fee_a: u64,
    pub min_fee_b: u64,
    #[serde(deserialize_with = "within::<u32, _>")]
    pub max_block_body_size: u64,
    #[serde(deserialize_with = "within::<u32, _>")]
    pub max_tx_size: u64,
    #[serde(deserialize_with = "within::<u16, _>")]
    pub max_block_header_size: u64,
    pub key_deposit: u64,
    pub pool_deposit: u64,
    #[serde(deserialize_with = "within::<u32, _>")]
    pub e_max: u64,
    #[serde(alias = "nOpt", deserialize_with = "within::<u16, _>")]
    pub n_opt: u64,
    /// `NonNegativeInterval`
    #[serde(deserialize_with = "de_a0")]
    pub a0: AlonzoRational,
    #[serde(deserialize_with = "de_rho")]
    pub rho: AlonzoRational,
    #[serde(deserialize_with = "de_tau")]
    pub tau: AlonzoRational,
    #[serde(default, deserialize_with = "null_as_zero")]
    pub min_pool_cost: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    pub min_u_tx_o_value: u64,
    /// Decentralisation parameter (d). 1 = fully federated, 0 = fully decentralised.
    /// Deprecated since Babbage (always 0 in Conway).
    #[serde(
        alias = "decentralisationParam",
        deserialize_with = "de_decentralisation_param"
    )]
    pub decentralisation_param: AlonzoRational,
    pub extra_entropy: GenesisNonce,
    pub protocol_version: ProtocolVersion,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProtocolVersion {
    #[serde(deserialize_with = "de_protocol_major")]
    pub major: u64,
    #[serde(deserialize_with = "within::<u32, _>")]
    pub minor: u64,
}

impl ShelleyGenesis {
    /// Validate genesis parameters that would cause panics or undefined behavior
    /// if zero.
    ///
    /// Called from `load_with_hash` immediately after deserialization so that
    /// degenerate genesis files are rejected at startup rather than causing
    /// divide-by-zero / modulo-by-zero panics later in consensus.
    ///
    /// Issues #545 E8/E9 (consensus defense-in-depth via `checked_div` /
    /// `checked_rem`) and #546 (startup rejection) both contribute here.
    pub fn validate(&self) -> Result<()> {
        if self.slots_per_k_e_s_period == 0 {
            anyhow::bail!(
                "Invalid Shelley genesis: slotsPerKESPeriod is 0 — \
                 this would cause a divide-by-zero in KES period validation. \
                 Expected a positive value (mainnet/preview/preprod use 129600)."
            );
        }
        if self.max_k_e_s_evolutions == 0 {
            anyhow::bail!(
                "Invalid Shelley genesis: maxKESEvolutions is 0 — \
                 every block's KES key would be immediately expired. \
                 Expected a positive value (mainnet/preview/preprod use 62)."
            );
        }
        if self.epoch_length == 0 {
            anyhow::bail!(
                "Invalid Shelley genesis: epochLength is 0 — \
                 this would cause a modulo-by-zero in the nonce contribution window check. \
                 Expected a positive value (mainnet uses 432000)."
            );
        }
        if self.security_param == 0 {
            anyhow::bail!(
                "Invalid Shelley genesis: securityParam (k) is 0 — \
                 the stability window would collapse to zero, preventing any block from \
                 being considered stable. Expected a positive value (mainnet uses 2160)."
            );
        }
        Ok(())
    }

    /// Load the Shelley genesis and compute its Blake2b-256 hash.
    ///
    /// The hash is computed over the raw file content (canonical JSON), matching
    /// the Cardano reference implementation. This hash is used as the initial
    /// value for the rolling nonce (eta_v) in consensus.
    pub fn load_with_hash(path: &Path) -> Result<(Self, dugite_primitives::hash::Hash32)> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Shelley genesis: {}", path.display()))?;
        let mut genesis: Self = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Shelley genesis: {}", path.display()))?;
        genesis.validate()?;
        // The hash stays computed over the ORIGINAL file bytes (below); resolving
        // `extraConfig` changes the in-memory value only.
        genesis
            .resolve_extra_config(path.parent())
            .with_context(|| format!("Shelley genesis extraConfig: {}", path.display()))?;
        genesis
            .check_delegations_target_registered_pools()
            .with_context(|| format!("Shelley genesis staking: {}", path.display()))?;
        let hash = dugite_primitives::hash::blake2b_256(content.as_bytes());
        debug!(
            genesis_hash = %hash.to_hex(),
            "Shelley genesis hash computed"
        );
        Ok((genesis, hash))
    }

    /// Fold `extraConfig` into `initial_funds` and `staking`, the way cardano-ledger
    /// resolves them when it builds the initial ledger state.
    ///
    /// Per field (`resolveInjectionSource`, cardano-ledger `95b369053fd3`
    /// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Transition.hs` L497-517, as
    /// cardano-api 11.12 `LedgerState.hs` L1598-1643 repeats it for a parsed genesis):
    ///
    /// * no `extraConfig`, or its source for this field is absent: the legacy field;
    /// * its source is present and the legacy field is empty: the source;
    /// * both non-empty: an error (`InjectionConflictingSources`), never a merge or
    ///   a silent preference.
    ///
    /// Injection is refused on Mainnet (`InjectionNotAllowedOnMainnet`,
    /// `Transition.hs` L253, L278, L649-650). `base_dir` is where an `InjectionFromFile`
    /// source is read from (`SomeHasFS` mounted at the genesis file's directory in
    /// cardano-api); `None` refuses file sources.
    pub fn resolve_extra_config(&mut self, base_dir: Option<&Path>) -> Result<()> {
        let Some(extra) = self.extra_config.clone() else {
            return Ok(());
        };
        let mainnet = self.network_id == "Mainnet";
        let funds = resolve_injection(
            "initialFunds",
            extra.initial_funds.as_ref(),
            std::mem::take(&mut self.initial_funds),
            base_dir,
            mainnet,
        )?;
        self.initial_funds = funds;

        let (legacy_pools, legacy_stake, had_staking) = match self.staking.take() {
            Some(s) => (s.pools, s.stake, true),
            None => (ListMap::default(), ListMap::default(), false),
        };
        let pools = resolve_injection(
            "stakePools",
            extra.stake_pools.as_ref(),
            legacy_pools,
            base_dir,
            mainnet,
        )?;
        let stake = resolve_injection(
            "stakeCredentials",
            extra.stake_credentials.as_ref(),
            legacy_stake,
            base_dir,
            mainnet,
        )?;
        if had_staking || !pools.is_empty() || !stake.is_empty() {
            self.staking = Some(ShelleyGenesisStaking { pools, stake });
        }
        // The sources are now folded into the legacy fields: clear them, so that
        // resolving this (already-resolved) genesis again is a no-op instead of
        // an `InjectionConflictingSources` error. cardano-api 11.12
        // `resolveShelleyInitialFunds` (`LedgerState.hs` L1637-1643) does the same
        // (`secInitialFunds = NoInjection`) for the field it resolves.
        self.extra_config = Some(ShelleyExtraConfig::default());
        Ok(())
    }

    /// Refuse a genesis that delegates a stake credential to a pool it does not
    /// register.
    ///
    /// cardano-ledger `95b369053fd3`
    /// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Transition.hs` L286-299
    /// (`injectStakeCredentials`, and L582-586 for the deprecated
    /// `shelleyRegisterInitialAccounts`): each delegation is applied only when
    /// ``stakePool `Map.member` stakePools``; ``otherwise = error $
    /// delegationInvariantMsg ..`` ("Delegation of .. to an unregistered stake
    /// pool .."). cardano-node aborts building the initial ledger state. dugite
    /// used to seed the delegation anyway, pointing at a pool that does not
    /// exist.
    ///
    pub fn check_delegations_target_registered_pools(&self) -> Result<()> {
        let Some(staking) = &self.staking else {
            return Ok(());
        };
        let registered: BTreeSet<Hash28> = staking.pools.iter().map(|(id, _)| *id).collect();
        for (cred, pool) in staking.stake.iter() {
            if !registered.contains(pool) {
                anyhow::bail!(
                    "Delegation of {cred} to an unregistered stake pool {pool}: the \
                     genesis staking delegates to a pool it does not register"
                );
            }
        }
        Ok(())
    }

    /// Apply genesis parameters to protocol parameters, keeping Conway-era
    /// defaults for fields not present in Shelley genesis.
    pub fn apply_to_protocol_params(&self, params: &mut ProtocolParameters) {
        let gp = &self.protocol_params;
        params.min_fee_a = gp.min_fee_a;
        params.min_fee_b = gp.min_fee_b;
        params.max_block_body_size = gp.max_block_body_size;
        params.max_tx_size = gp.max_tx_size;
        params.max_block_header_size = gp.max_block_header_size;
        params.key_deposit = Lovelace(gp.key_deposit);
        params.pool_deposit = Lovelace(gp.pool_deposit);
        params.e_max = gp.e_max;
        params.n_opt = gp.n_opt;
        params.a0 = gp.a0.to_rational();
        params.rho = gp.rho.to_rational();
        params.tau = gp.tau.to_rational();
        params.min_pool_cost = Lovelace(gp.min_pool_cost);
        // Flat Shelley/Allegra/Mary minimum UTxO value (issue #919). Haskell
        // `getMinCoinTxOut` returns this directly for Shelley/Allegra and
        // scales it in Mary's `scaledMinDeposit` — see
        // `ProtocolParameters::min_coin_for_output`.
        params.min_utxo_value = Lovelace(gp.min_u_tx_o_value);
        params.protocol_version_major = gp.protocol_version.major;
        params.protocol_version_minor = gp.protocol_version.minor;
        params.active_slots_coeff = self.active_slots_coeff.to_rational();
        params.d = gp.decentralisation_param.to_rational();
    }

    /// Derive the SlotConfig for Plutus time conversion, anchored at the
    /// Shelley hard-fork boundary.
    ///
    /// Cardano's Plutus `slotToPOSIXTime` (and the Ouroboros HardFork history
    /// `slotToWallclock`) translate Shelley-era slots relative to the Shelley
    /// era's *own* start, NOT relative to the Byron network genesis.  For
    /// mainnet, Byron used 20-second slots from 2017-09-23; the Shelley hard
    /// fork occurred at epoch 208, absolute slot 4,492,800 (2020-07-29
    /// 21:44:51 UTC).  A linear conversion anchored at the Byron network start
    /// with zero_slot=0 places a Shelley slot roughly 2.75 years too early,
    /// causing every time/deadline-checking script to spuriously fail.
    ///
    /// Cross-validated against Haskell `Ouroboros.Consensus.HardFork.History
    /// .Qry.slotToWallclock`: the formula uses `boundTime eraStart` as the
    /// anchor — i.e. the era's start boundary, not the network genesis.
    ///
    /// Parameters:
    /// - `shelley_transition_epoch`: The epoch at which Byron ended and Shelley
    ///   started (e.g. 208 for mainnet, 4 for preprod, 0 for preview/devnets).
    /// - `byron_epoch_size`: Slots per Byron epoch (10 * security_param k, e.g.
    ///   21600 for mainnet/preprod, 0 for preview since Byron never existed).
    /// - `byron_slot_duration_ms`: Duration of a Byron slot in milliseconds
    ///   (20000 for mainnet/preprod, unused when transition_epoch == 0).
    ///
    /// For networks where `shelley_transition_epoch == 0` (preview, devnets),
    /// the Shelley era starts at slot 0 so this collapses to the simpler
    /// `(system_start, 0)` anchor, which is correct.
    ///
    /// Mainnet verification:
    ///   zero_slot = 208 * 21600 = 4_492_800
    ///   zero_time = 1_506_203_091_000 + 4_492_800 * 20_000 = 1_596_059_091_000
    pub fn slot_config(
        &self,
        shelley_transition_epoch: u64,
        byron_epoch_size: u64,
        byron_slot_duration_ms: u64,
    ) -> SlotConfig {
        let network_start_ms = chrono::DateTime::parse_from_rfc3339(&self.system_start)
            .map(|dt| dt.timestamp_millis() as u64)
            .unwrap_or(0);

        // First absolute slot of the Shelley era.
        // For instant-transition networks (epoch 0) this is 0.
        let zero_slot = shelley_transition_epoch.saturating_mul(byron_epoch_size);

        // Wall-clock time (POSIX ms) at the Shelley era start.
        // For instant-transition networks zero_slot==0 so zero_time==network_start_ms.
        let zero_time =
            network_start_ms.saturating_add(zero_slot.saturating_mul(byron_slot_duration_ms));

        // SlotConfig counts milliseconds; a genesis slot length is a whole number of them, and
        // at most `GenesisSlotLength::MAX_MICROS`, so this conversion cannot fail.
        let slot_length_ms = u32::try_from(self.slot_length.as_millis())
            .expect("GenesisSlotLength is at most u32::MAX milliseconds");

        SlotConfig {
            zero_time,
            zero_slot,
            slot_length: slot_length_ms,
            // Per-tx safe-zone horizon is injected by the tx validator
            // (`LedgerTxValidator::validate`) using
            // `EraHistory::safe_zone_horizon_slot(ledger_tip)` immediately
            // before each `evaluate_plutus_scripts` call. The static
            // SlotConfig built here has no per-tip knowledge.
            safe_zone_horizon_slot: None,
        }
    }

    /// Convert genesis delegations to wire-format triples for N2C encoding.
    ///
    /// Each entry is (genesis_key_hash_28, delegate_key_hash_28, vrf_hash_32) as raw bytes.
    pub fn gen_delegs_entries(&self) -> Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        self.gen_delegs
            .iter()
            .map(|(genesis, pair)| {
                (
                    genesis.as_bytes().to_vec(),
                    pair.delegate.as_bytes().to_vec(),
                    pair.vrf.as_bytes().to_vec(),
                )
            })
            .collect()
    }

    /// Extract initial UTxO entries from Shelley genesis `initialFunds`.
    ///
    /// The resulting `GenesisUtxoEntry` can be fed to `seed_genesis_utxos()` since the
    /// Haskell node uses the same TxId derivation as Byron genesis:
    /// `TxId = Blake2b_256(raw_address_bytes)`, `TxIx = 0`.
    ///
    /// No zero-value skip, for the same reason as Byron's:
    /// `Cardano/Ledger/Shelley/Genesis.hs::genesisUTxO` is an unfiltered comprehension over
    /// `sgInitialFunds`, keying each TxIn on the address via `initialFundsPseudoTxIn`.
    /// Omitting a zero-value entry leaves an input cardano-node has and dugite does not.
    pub fn initial_utxos(&self) -> Vec<GenesisUtxoEntry> {
        let entries: Vec<_> = self
            .initial_funds
            .iter()
            .map(|(address, lovelace)| GenesisUtxoEntry {
                address: address.0.clone(),
                lovelace: *lovelace,
            })
            .collect();
        if !entries.is_empty() {
            let total: u64 = entries.iter().map(|e| e.lovelace).sum();
            info!(
                count = entries.len(),
                total_lovelace = total,
                "Shelley genesis: parsed initialFunds"
            );
        }
        entries
    }
}

/// Refuse two genesis files that disagree on the security parameter.
///
/// This is stricter than cardano-node. There the chain also has ONE k, but the check is only
/// `k = assert (kByron == kShelley) kByron` (ouroboros-consensus 5.5.0.0,
/// `Ouroboros/Consensus/Cardano/Node.hs` L790-791, with `kByron` L613-614 and `kShelley`
/// L662-663), and GHC drops the assert from an optimised build: a released cardano-node
/// starts on such files and runs on the Byron value. dugite reads the Shelley one for its
/// rollback window, so it refuses rather than run with a different window.
pub fn check_one_security_param(byron: &ByronGenesis, shelley: &ShelleyGenesis) -> Result<()> {
    let (byron_k, shelley_k) = (byron.security_param(), shelley.security_param);
    anyhow::ensure!(
        byron_k == shelley_k,
        "the Byron genesis protocolConsts.k is {byron_k} but the Shelley genesis securityParam \
         is {shelley_k}: the chain has one security parameter. dugite is stricter than \
         cardano-node here, which would run on the Byron value; make the two files agree"
    );
    Ok(())
}

/// `resolveInjectionSource` for one field. See [`ShelleyGenesis::resolve_extra_config`].
fn resolve_injection<K: GenesisKey + Clone, V: serde::de::DeserializeOwned + Clone>(
    name: &str,
    source: Option<&InjectionData<K, V>>,
    legacy: ListMap<K, V>,
    base_dir: Option<&Path>,
    mainnet: bool,
) -> Result<ListMap<K, V>> {
    let Some(source) = source else {
        return Ok(legacy);
    };
    match (&source.file, &source.data) {
        (None, None) => Ok(legacy), // NoInjection
        (Some(_), Some(_)) => {
            anyhow::bail!("extraConfig.{name}: cannot specify both \"file\" and \"data\" fields")
        }
        (file, data) => {
            if mainnet {
                anyhow::bail!("Injection of {name} is not allowed on Mainnet");
            }
            if !legacy.is_empty() {
                anyhow::bail!(
                    "Conflicting injection sources: Both legacy and 'extraConfig.{name}' are \
                     specified. Please use only one source."
                );
            }
            match (file, data) {
                (_, Some(data)) => Ok(data.clone()),
                (Some(segments), None) => {
                    let hash = source.hash.as_deref().with_context(|| {
                        format!("extraConfig.{name}: \"file\" source needs a \"hash\"")
                    })?;
                    read_injection_file(name, segments, hash, base_dir)
                }
                (None, None) => unreachable!("handled above"),
            }
        }
    }
}

/// `InjectionFromFile`: read the JSON object in `<base_dir>/<segments>`, and check the
/// file's Blake2b-256 against the declared hash (`foldInjectionData`,
/// `Shelley/Genesis.hs` L849-931: `InjectionHashMismatch` L857, `InjectionParseError` L864, `foldInjectionData` L874-931).
///
/// Haskell streams the file (`streamJsonObject`, L896-926), so its pairs keep the FILE's order.
fn read_injection_file<K: GenesisKey, V: serde::de::DeserializeOwned>(
    name: &str,
    segments: &[String],
    expected_hash: &str,
    base_dir: Option<&Path>,
) -> Result<ListMap<K, V>> {
    let base = base_dir.with_context(|| {
        format!("extraConfig.{name}: a file source needs the genesis file's directory")
    })?;
    // The path is a list of segments under the genesis directory (an `FsPath`
    // mounted there). A segment that climbs out of it, or names another place, is
    // refused rather than followed.
    let mut path = base.to_path_buf();
    for seg in segments {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['/', '\\']) {
            anyhow::bail!("extraConfig.{name}: invalid file path segment {seg:?}");
        }
        path.push(seg);
    }
    let bytes = std::fs::read(&path).with_context(|| {
        format!(
            "extraConfig.{name}: reading injection file {}",
            path.display()
        )
    })?;
    let actual = dugite_primitives::hash::blake2b_256(&bytes).to_hex();
    if !actual.eq_ignore_ascii_case(expected_hash) {
        anyhow::bail!(
            "Hash mismatch for injection file {}: expected {expected_hash}, got {actual}",
            path.display()
        );
    }
    serde_json::from_slice::<FileOrder<K, V>>(&bytes)
        .map(|entries| ListMap(entries.0))
        .with_context(|| format!("Parse error in injection file {}", path.display()))
}

/// The pairs of a JSON object in the order the document gives them.
struct FileOrder<K, V>(Vec<(K, V)>);

impl<'de, K: GenesisKey, V: Deserialize<'de>> Deserialize<'de> for FileOrder<K, V> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Pairs<K, V>(std::marker::PhantomData<(K, V)>);
        impl<'de, K: GenesisKey, V: Deserialize<'de>> serde::de::Visitor<'de> for Pairs<K, V> {
            type Value = Vec<(K, V)>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut pairs = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, V>()? {
                    let key = K::from_key(&key).map_err(serde::de::Error::custom)?;
                    pairs.push((key, value));
                }
                Ok(pairs)
            }
        }
        d.deserialize_map(Pairs(std::marker::PhantomData))
            .map(FileOrder)
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Alonzo genesis
// ──────────────────────────────────────────────────────────────────────────

/// Alonzo genesis configuration (compatible with cardano-node alonzo-genesis.json)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlonzoGenesis {
    pub lovelace_per_u_tx_o_word: u64,
    pub execution_prices: AlonzoExPrices,
    pub max_tx_ex_units: AlonzoExUnits,
    pub max_block_ex_units: AlonzoExUnits,
    pub max_value_size: u64,
    pub collateral_percentage: u64,
    pub max_collateral_inputs: u64,
    pub cost_models: AlonzoCostModels,
    /// Haskell `agExtraConfig :: StrictMaybe AlonzoExtraConfig` (#1046).
    ///
    /// Written by `cardano-cli ... create-testnet-data`, absent from
    /// mainnet/preview/preprod. See
    /// [`AlonzoGenesis::apply_extra_config_cost_models`] for the semantics —
    /// it is a `curPParams`-only, per-language override and the ONLY way a node
    /// gets a cost model it was not handed by a genesis field or an on-chain
    /// PPU.
    #[serde(default)]
    pub extra_config: Option<AlonzoExtraConfig>,
}

/// Haskell `AlonzoExtraConfig { aecCostModels :: Maybe CostModels }`
/// (`eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Genesis.hs`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlonzoExtraConfig {
    #[serde(default)]
    pub cost_models: InjectedCostModels,
}

/// The Alonzo genesis `costModels`: a PlutusV1 model and nothing else.
///
/// cardano-ledger 95b369053fd3, `Alonzo/Genesis.hs` L227 and L235-237:
///
/// ```haskell
/// cms <- parseCostModels False [PlutusV1] =<< o .: "costModels"
/// ...
///   case Map.toList (costModelsValid cms) of
///     [] -> fail "Expected \"PlutusV1\" cost model to be supplied"
/// ```
///
/// `parseCostModels False [PlutusV1]` (`Plutus/CostModels.hs` L207-237) looks up the
/// `PlutusV1` key only: a model under any other language is not read, and does not reach the
/// protocol parameters. The model must have exactly the 166 parameters PlutusV1 started with
/// (`guardNumberOfParameters`, L260-269).
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawCostModels")]
pub struct AlonzoCostModels {
    pub plutus_v1: Vec<i64>,
}

/// `extraConfig.costModels`: `parseCostModels True []` (`Alonzo/Genesis.hs` L110-114), so any
/// language may be there and an array may have any length.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(try_from = "Option<RawCostModels>")]
pub struct InjectedCostModels {
    pub plutus_v1: Option<Vec<i64>>,
    pub plutus_v2: Option<Vec<i64>>,
    pub plutus_v3: Option<Vec<i64>>,
}

/// One `Object`-or-`Array` cost model per language key; every other key is ignored, as
/// `o .:? fromString (show lang)` never asks for it.
#[derive(Deserialize)]
struct RawCostModels {
    #[serde(rename = "PlutusV1")]
    plutus_v1: Option<RawCostModel>,
    #[serde(rename = "PlutusV2")]
    plutus_v2: Option<serde_json::Value>,
    #[serde(rename = "PlutusV3")]
    plutus_v3: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "expected an array or an object of integers")]
enum RawCostModel {
    Array(Vec<i64>),
    Object(BTreeMap<String, i64>),
}

/// The PlutusV1 parameter names of an Alonzo genesis file, one per line, in the order of the
/// `ParamName` enumeration (`plutusV1ParamNames`, `Plutus/CostModels.hs` L311-324), which for
/// these names is the alphabetical one.
const PLUTUS_V1_PARAM_NAMES: &str = include_str!("plutus_v1_genesis_param_names.txt");
const PLUTUS_V1_INIT_PARAM_COUNT: usize = 166;
const PLUTUS_V3_INIT_PARAM_COUNT: usize = 251;

impl RawCostModel {
    fn len(&self) -> usize {
        match self {
            RawCostModel::Array(a) => a.len(),
            RawCostModel::Object(o) => o.len(),
        }
    }

    /// The parameters in `ParamName` order. An object must name each of them
    /// (`costModelFromMap`, L271-281).
    fn into_plutus_v1(self) -> std::result::Result<Vec<i64>, String> {
        match self {
            RawCostModel::Array(costs) => Ok(costs),
            RawCostModel::Object(named) => PLUTUS_V1_PARAM_NAMES
                .lines()
                .map(|name| {
                    named.get(name).copied().ok_or_else(|| {
                        format!("PlutusV1: parameter name missing from cost model: {name:?}")
                    })
                })
                .collect(),
        }
    }
}

impl TryFrom<RawCostModels> for AlonzoCostModels {
    type Error = String;

    fn try_from(raw: RawCostModels) -> std::result::Result<Self, String> {
        let v1 = raw
            .plutus_v1
            .ok_or("costModels: expected \"PlutusV1\" cost model to be supplied")?;
        check_param_count("PlutusV1", v1.len(), PLUTUS_V1_INIT_PARAM_COUNT)?;
        Ok(AlonzoCostModels {
            plutus_v1: v1.into_plutus_v1()?,
        })
    }
}

impl TryFrom<Option<RawCostModels>> for InjectedCostModels {
    type Error = String;

    fn try_from(raw: Option<RawCostModels>) -> std::result::Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        // Haskell also takes an object of parameter names here. cardano-cli writes arrays,
        // and the PlutusV2/V3 name order is not known to this parser, so an object is
        // refused rather than read in a wrong order.
        let array = |lang: &str, value: Option<serde_json::Value>| {
            value
                .map(|v| {
                    serde_json::from_value::<Vec<i64>>(v).map_err(|e| {
                        format!("extraConfig.costModels.{lang}: expected an array of integers: {e}")
                    })
                })
                .transpose()
        };
        Ok(InjectedCostModels {
            plutus_v1: raw.plutus_v1.map(|m| m.into_plutus_v1()).transpose()?,
            plutus_v2: array("PlutusV2", raw.plutus_v2)?,
            plutus_v3: array("PlutusV3", raw.plutus_v3)?,
        })
    }
}

/// `guardNumberOfParameters` (`Plutus/CostModels.hs` L260-269).
fn check_param_count(lang: &str, got: usize, want: usize) -> std::result::Result<(), String> {
    if got == want {
        return Ok(());
    }
    Err(format!(
        "{lang}: number of parameters supplied {got} does not match the expected number of {want}"
    ))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlonzoExPrices {
    /// Older cardano-cli emits `prSteps`; cardano-cli 11.0.0.0+ emits `priceSteps`.
    #[serde(alias = "priceSteps")]
    pub pr_steps: AlonzoRational,
    /// Older cardano-cli emits `prMem`; cardano-cli 11.0.0.0+ emits `priceMemory`.
    #[serde(alias = "priceMemory")]
    pub pr_mem: AlonzoRational,
}

/// An Alonzo genesis execution price: Haskell `NonNegativeInterval`, i.e.
/// `BoundedRatio NonNegativeInterval Word64` in `[0, maxBound :: Word64]`,
/// held as the exact reduced fraction.
///
/// The JSON value is read as its exact text (`RawValue`), never through
/// `f64`, and parsed by Haskell's rules (cardano-ledger 95b369053fd3,
/// `libs/cardano-ledger-core/src/Cardano/Ledger/BaseTypes.hs` lines 438-463):
///
/// ```haskell
/// instance Bounded (BoundedRatio b Word64) => FromJSON (BoundedRatio b Word64) where
///   parseJSON = \case
///     rational@(Object _) -> parseWith fromRationalEither rational
///     sci -> parseWith fromScientificBoundedRatioWord64 sci
/// ```
///
/// A refused price is a refused genesis. The node must not start on a price
/// that differs from the one Haskell would load, nor on one Haskell would not
/// load at all. Reading through `f64` did both: `0.10000000000000000000001`
/// loaded as 1/10 (Haskell: too precise), `18446744073709551615` was refused
/// (Haskell: accepted), and `33333333333333334000000000000000` loaded as
/// `3689348814741910323/200000`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Box<serde_json::value::RawValue>")]
pub struct AlonzoRational {
    numerator: u64,
    denominator: u64,
}

/// The Haskell type a genesis ratio is parsed as; they share `FromJSON (BoundedRatio b Word64)`
/// and differ only in `Bounded`:
///
/// * `NonNegativeInterval`: `[0, maxBound % 1]` (a0, Alonzo prices)
/// * `UnitInterval`: `[0, 1]` (rho, tau, decentralisationParam, every voting threshold)
/// * `PositiveUnitInterval`: `[1 % 10^19, 1]` (activeSlotsCoeff)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatioBounds {
    NonNegative,
    Unit,
    PositiveUnit,
}

fn de_ratio<'de, D>(
    d: D,
    label: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Box::<serde_json::value::RawValue>::deserialize(d)?;
    parse_bounded_ratio_word64(raw.get(), bounds)
        .map_err(|e| serde::de::Error::custom(format!("{label}: {e}")))
}

/// One `deserialize_with` function per genesis field, so a refusal names the field.
macro_rules! ratio_field {
    ($name:ident, $label:literal, $bounds:expr) => {
        fn $name<'de, D>(d: D) -> std::result::Result<AlonzoRational, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            de_ratio(d, $label, $bounds)
        }
    };
}

ratio_field!(de_pool_margin, "staking.pools.margin", RatioBounds::Unit);
ratio_field!(de_a0, "protocolParams.a0", RatioBounds::NonNegative);
ratio_field!(de_rho, "protocolParams.rho", RatioBounds::Unit);
ratio_field!(de_tau, "protocolParams.tau", RatioBounds::Unit);
ratio_field!(
    de_decentralisation_param,
    "protocolParams.decentralisationParam",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_motion_no_confidence,
    "dRepVotingThresholds.motionNoConfidence",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_committee_normal,
    "dRepVotingThresholds.committeeNormal",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_committee_no_confidence,
    "dRepVotingThresholds.committeeNoConfidence",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_update_to_constitution,
    "dRepVotingThresholds.updateToConstitution",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_hard_fork_initiation,
    "dRepVotingThresholds.hardForkInitiation",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_pp_network_group,
    "dRepVotingThresholds.ppNetworkGroup",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_pp_economic_group,
    "dRepVotingThresholds.ppEconomicGroup",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_pp_technical_group,
    "dRepVotingThresholds.ppTechnicalGroup",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_pp_gov_group,
    "dRepVotingThresholds.ppGovGroup",
    RatioBounds::Unit
);
ratio_field!(
    de_dvt_treasury_withdrawal,
    "dRepVotingThresholds.treasuryWithdrawal",
    RatioBounds::Unit
);
ratio_field!(
    de_pvt_motion_no_confidence,
    "poolVotingThresholds.motionNoConfidence",
    RatioBounds::Unit
);
ratio_field!(
    de_pvt_committee_normal,
    "poolVotingThresholds.committeeNormal",
    RatioBounds::Unit
);
ratio_field!(
    de_pvt_committee_no_confidence,
    "poolVotingThresholds.committeeNoConfidence",
    RatioBounds::Unit
);
ratio_field!(
    de_pvt_hard_fork_initiation,
    "poolVotingThresholds.hardForkInitiation",
    RatioBounds::Unit
);
ratio_field!(
    de_pvt_pp_security_group,
    "poolVotingThresholds.ppSecurityGroup",
    RatioBounds::Unit
);

/// serde `deserialize_with` for `activeSlotsCoeff` (`PositiveUnitInterval`), held as the exact
/// reduced ratio Haskell's `FromJSON` produces; every consumer reads the ratio, none a float.
fn de_active_slots_coeff<'de, D>(d: D) -> std::result::Result<AlonzoRational, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_ratio(d, "activeSlotsCoeff", RatioBounds::PositiveUnit)
}

impl TryFrom<Box<serde_json::value::RawValue>> for AlonzoRational {
    type Error = String;

    fn try_from(raw: Box<serde_json::value::RawValue>) -> std::result::Result<Self, Self::Error> {
        parse_bounded_ratio_word64(raw.get(), RatioBounds::NonNegative)
    }
}

/// Haskell `FromJSON (BoundedRatio b Word64)` on the exact JSON text of the value, for the
/// interval type `bounds` names (`NonNegativeInterval`, `UnitInterval` or
/// `PositiveUnitInterval`). `pub` so the genesis fuzz target, which compiles this file in,
/// can compare it directly against an independent reference.
pub fn parse_bounded_ratio_word64(
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let text = text.trim();
    if text.starts_with('{') {
        return parse_bounded_ratio_object(text, bounds);
    }
    let n = ExactDecimal::parse(text)
        .ok_or_else(|| format!("Value is not a number: {text}"))?
        .normalize();
    // `fromScientificBoundedRatioWord64 (normalize -> sci)`:
    //   | coeff < 0 = failWith "negative" sci
    //   | exp10 <= 0 = do
    //       when (exp10 < -maxDecimalsWord64) $ failWith "too precise" sci
    //       fromRationalEither (coeff % (10 ^ negate exp10))
    //   | otherwise = do
    //       when (maxDecimalsWord64 < exp10) $ failWith "too big" sci
    //       fromRationalEither (coeff * 10 ^ exp10 % 1)
    // with `maxDecimalsWord64 = 19` (BaseTypes.hs 209-210). A zero coefficient
    // normalises to 0e0, so -0 is 0.
    if n.coeff == BigUint::ZERO {
        return bounded_ratio(BigInt::ZERO, BigInt::from(1u8), text, bounds);
    }
    if n.negative {
        return Err(format!("Value is negative: {text}"));
    }
    let coeff = BigInt::from(n.coeff);
    if n.exp10 <= 0 {
        if n.exp10 < -19 {
            return Err(format!("Value is too precise: {text}"));
        }
        bounded_ratio(
            coeff,
            BigInt::from(10u8).pow(n.exp10.unsigned_abs() as u32),
            text,
            bounds,
        )
    } else {
        if n.exp10 > 19 {
            return Err(format!("Value is too big: {text}"));
        }
        bounded_ratio(
            coeff * BigInt::from(10u8).pow(n.exp10 as u32),
            BigInt::from(1u8),
            text,
            bounds,
        )
    }
}

/// The object spelling: aeson's `FromJSON (Ratio Integer)`
///
/// ```haskell
/// objParser = withObject "Rational" $ \obj -> do
///     numerator <- obj .: "numerator"
///     denominator <- obj .: "denominator"
///     if denominator == 0
///     then fail "Ratio denominator was 0"
///     else pure $ numerator % denominator
/// ```
///
/// then `fromRationalEither` on the reduced fraction. Each field is an aeson
/// `Integer` (`parseIntegral`): any JSON number whose value is integral
/// (`1e3`, `1.0`, negatives), with the parsed exponent bounded to +-1024.
fn parse_bounded_ratio_object(
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let fields: HashMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_str(text).map_err(|e| format!("Rational object: {e}"))?;
    let field = |name: &str| -> std::result::Result<BigInt, String> {
        let raw = fields
            .get(name)
            .ok_or_else(|| format!("Rational object: key \"{name}\" not found"))?;
        let raw = raw.get().trim();
        let d = ExactDecimal::parse(raw)
            .ok_or_else(|| format!("Rational {name}: expected Number, got {raw}"))?;
        // `withBoundedScientific_`: the exponent as parsed, before normalising.
        if d.exp10.abs() > 1024 {
            return Err(format!(
                "Rational {name}: found a number with exponent {}, but it must not be \
                 greater than 1024 or less than -1024",
                d.exp10
            ));
        }
        // `floatingOrInteger`: integral after normalising, or refused.
        let n = d.normalize();
        if n.exp10 < 0 {
            return Err(format!("Rational {name}: unexpected floating number {raw}"));
        }
        let magnitude = BigInt::from(n.coeff) * BigInt::from(10u8).pow(n.exp10 as u32);
        Ok(if n.negative { -magnitude } else { magnitude })
    };
    let numerator = field("numerator")?;
    let denominator = field("denominator")?;
    if denominator == BigInt::ZERO {
        return Err(format!("Ratio denominator was 0: {text}"));
    }
    bounded_ratio(numerator, denominator, text, bounds)
}

/// `n % d` (reduced, denominator positive), then Haskell `fromRationalEither`:
/// `fromRationalBoundedRatio` refuses a numerator or denominator outside
/// `Word64` (BaseTypes.hs 353-364), and `fromRatioBoundedRatio` a value outside
/// `[0, maxBound % 1]`, which a `Word64` numerator over a positive `Word64`
/// denominator already satisfies.
fn bounded_ratio(
    n: BigInt,
    d: BigInt,
    text: &str,
    bounds: RatioBounds,
) -> std::result::Result<AlonzoRational, String> {
    let (mut n, mut d) = (n, d);
    if d < BigInt::ZERO {
        n = -n;
        d = -d;
    }
    let g = gcd_bigint(n.magnitude().clone(), d.magnitude().clone());
    if g > BigUint::from(1u8) {
        let g = BigInt::from(g);
        n /= &g;
        d /= &g;
    }
    let out_of_bounds = || format!("Value is outside of bounds: {text}");
    let numerator = u64::try_from(&n).map_err(|_| out_of_bounds())?;
    let denominator = u64::try_from(&d).map_err(|_| out_of_bounds())?;
    // `fromRatioBoundedRatio`: `r < lowerBound || r > upperBound` is `Nothing`. The ratio is
    // already reduced and both terms are Word64, so cross-multiplying in u128 is exact.
    let (n128, d128) = (u128::from(numerator), u128::from(denominator));
    let above_one = n128 > d128;
    let below_epsilon = n128 * 10_000_000_000_000_000_000u128 < d128; // < 1 % 10^19
    let outside = match bounds {
        RatioBounds::NonNegative => false,
        RatioBounds::Unit => above_one,
        RatioBounds::PositiveUnit => above_one || below_epsilon,
    };
    if outside {
        return Err(out_of_bounds());
    }
    Ok(AlonzoRational {
        numerator,
        denominator,
    })
}

fn gcd_bigint(mut a: BigUint, mut b: BigUint) -> BigUint {
    while b != BigUint::ZERO {
        let t = &a % &b;
        a = b;
        b = t;
    }
    a
}

/// A JSON number read exactly: `(-1)^negative * coeff * 10^exp10`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExactDecimal {
    negative: bool,
    coeff: BigUint,
    exp10: i64,
}

impl ExactDecimal {
    /// Parse JSON number text (`-? int (. frac)? ([eE] [+-]? digits)?`). The
    /// exponent is `exp - len(frac)`, as aeson's parser builds the
    /// `Scientific`. `None` for anything else, or an exponent beyond `i64`.
    fn parse(s: &str) -> Option<Self> {
        let (negative, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (mantissa, exp) = match rest.split_once(['e', 'E']) {
            Some((m, e)) => {
                let e = e.strip_prefix('+').unwrap_or(e);
                (m, e.parse::<i64>().ok()?)
            }
            None => (rest, 0),
        };
        let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if int_part.is_empty()
            || !int_part.bytes().all(|c| c.is_ascii_digit())
            || !frac_part.bytes().all(|c| c.is_ascii_digit())
            || (mantissa.contains('.') && frac_part.is_empty())
        {
            return None;
        }
        let digits = format!("{int_part}{frac_part}");
        let coeff = BigUint::parse_bytes(digits.as_bytes(), 10)?;
        let exp10 = exp.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
        Some(ExactDecimal {
            negative,
            coeff,
            exp10,
        })
    }

    /// `Data.Scientific.normalize`: trailing zeros of the coefficient move into
    /// the exponent; zero is `0e0`.
    fn normalize(mut self) -> Self {
        if self.coeff == BigUint::ZERO {
            self.exp10 = 0;
            self.negative = false;
            return self;
        }
        let ten = BigUint::from(10u8);
        while (&self.coeff % &ten) == BigUint::ZERO {
            self.coeff /= &ten;
            self.exp10 = self.exp10.saturating_add(1);
        }
        self
    }
}

impl AlonzoRational {
    /// Test fixtures only; real values arrive through the exact-text parser.
    #[cfg(test)]
    pub(crate) fn new(numerator: u64, denominator: u64) -> Self {
        AlonzoRational {
            numerator,
            denominator,
        }
    }

    // Read by the unit tests and by the genesis fuzz target, which compiles
    // this file in directly; the node itself reads the two accessors below.
    #[allow(dead_code)]
    pub fn to_rational(&self) -> Rational {
        Rational {
            numerator: self.numerator,
            denominator: self.denominator,
        }
    }

    pub fn numerator(&self) -> u64 {
        self.numerator
    }

    pub fn denominator(&self) -> u64 {
        self.denominator
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlonzoExUnits {
    /// Older cardano-cli emits `exUnitsMem`; cardano-cli 11.0.0.0+ emits `memory`.
    #[serde(alias = "memory")]
    pub ex_units_mem: u64,
    /// Older cardano-cli emits `exUnitsSteps`; cardano-cli 11.0.0.0+ emits `steps`.
    #[serde(alias = "steps")]
    pub ex_units_steps: u64,
}

impl AlonzoGenesis {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Alonzo genesis: {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Alonzo genesis: {}", path.display()))
    }

    /// Load the genesis file and compute its Blake2b-256 hash.
    ///
    /// The hash is computed over the raw file content (canonical JSON), matching
    /// the Cardano reference implementation.
    pub fn load_with_hash(path: &Path) -> Result<(Self, dugite_primitives::hash::Hash32)> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Alonzo genesis: {}", path.display()))?;
        let genesis: Self = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Alonzo genesis: {}", path.display()))?;
        let hash = dugite_primitives::hash::blake2b_256(content.as_bytes());
        debug!(
            genesis_hash = %hash.to_hex(),
            "Alonzo genesis hash computed"
        );
        Ok((genesis, hash))
    }

    /// Apply Alonzo genesis parameters to protocol parameters
    pub fn apply_to_protocol_params(&self, params: &mut ProtocolParameters) {
        debug!(
            max_tx_ex_mem = self.max_tx_ex_units.ex_units_mem,
            max_tx_ex_steps = self.max_tx_ex_units.ex_units_steps,
            max_val_size = self.max_value_size,
            collateral_pct = self.collateral_percentage,
            "Applying Alonzo genesis params"
        );

        // Execution unit prices
        params.execution_costs.step_price = Rational {
            numerator: self.execution_prices.pr_steps.numerator(),
            denominator: self.execution_prices.pr_steps.denominator(),
        };
        params.execution_costs.mem_price = Rational {
            numerator: self.execution_prices.pr_mem.numerator(),
            denominator: self.execution_prices.pr_mem.denominator(),
        };

        // Execution unit limits
        params.max_tx_ex_units.mem = self.max_tx_ex_units.ex_units_mem;
        params.max_tx_ex_units.steps = self.max_tx_ex_units.ex_units_steps;
        params.max_block_ex_units.mem = self.max_block_ex_units.ex_units_mem;
        params.max_block_ex_units.steps = self.max_block_ex_units.ex_units_steps;

        // Size and collateral
        params.max_val_size = self.max_value_size;
        params.collateral_percentage = self.collateral_percentage;
        params.max_collateral_inputs = self.max_collateral_inputs;

        // UTxO cost
        let lovelace_per_word = self.lovelace_per_u_tx_o_word;
        // Convert lovelacePerUTxOWord -> adaPerUTxOByte using the exact
        // formula from cardano-ledger's Babbage translation:
        //
        //   coinsPerUTxOWordToCoinsPerUTxOByte (CoinPerWord (Coin c)) =
        //       CoinPerByte (CompactCoin (fromIntegral (c `div` 8)))
        //
        // ref: eras/babbage/impl/src/Cardano/Ledger/Babbage/PParams.hs
        //      (function `coinsPerUTxOWordToCoinsPerUTxOByte`)
        //
        // This is the canonical Haskell-side conversion, not an
        // approximation — the Alonzo genesis value is denominated in
        // lovelace per 8-byte word and Babbage exposes the per-byte rate
        // by integer division.  Babbage+ chains override this via a
        // protocol-parameter update before any UTxO costs are checked
        // against it, so the (rare, single-lovelace) rounding loss from
        // integer division is unobservable at consensus level.
        params.ada_per_utxo_byte = Lovelace(lovelace_per_word / 8);
        // Preserve the exact word-denominated value too (issue #919):
        // Alonzo's own `utxoEntrySize * coinsPerUTxOWord` minimum-UTxO
        // formula needs the LOSSLESS word value, not the lossy `/8`
        // byte-denominated derivation above (which is Babbage/Conway's
        // formula and must never be applied while PV <= 6 is in force).
        params.coins_per_utxo_word = Lovelace(lovelace_per_word);

        params.cost_models.plutus_v1 = Some(self.cost_models.plutus_v1.clone());
    }

    /// Apply `extraConfig.costModels` — Haskell `alonzoInjectCostModels` /
    /// `overrideCostModels` (#1046).
    ///
    /// `cardano-ledger`'s `AlonzoGenesis` carries an optional
    /// `agExtraConfig :: StrictMaybe AlonzoExtraConfig` whose sole field is
    /// `aecCostModels :: Maybe CostModels`
    /// (`eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Genesis.hs`). The transition
    /// config applies it in
    /// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Transition.hs`:
    ///
    /// ```haskell
    /// alonzoInjectCostModels cfg =
    ///   case agExtraConfig $ cfg ^. tcTranslationContextL of
    ///     SNothing -> id
    ///     SJust aec -> overrideCostModels (aecCostModels aec)
    ///
    /// overrideCostModels = \case
    ///   Nothing -> id
    ///   -- Injected cost models override the era-translated ones (the
    ///   -- fixed-length PlutusV1/PlutusV3 genesis fields), so a testnet can
    ///   -- carry full cost models without an on-chain parameter update.
    ///   Just cms ->
    ///     nesEsL . curPParamsEpochStateL . ppCostModelsL
    ///       %~ flip updateCostModels (CostModelsUpdate cms)
    /// ```
    ///
    /// Two properties are load-bearing and are why this is a SEPARATE method
    /// rather than part of [`Self::apply_to_protocol_params`]:
    ///
    /// 1. **`curPParamsEpochStateL` only.** The override never touches
    ///    `prevPParams`. That is exactly why cardano-node reports
    ///    `cur = [V1, V2, V3]` but `prev = [V1, V3]` on a `create-testnet-data`
    ///    devnet — the shape #994 observed and could not explain.
    /// 2. **`updateCostModels` is a per-language update**, not a wholesale
    ///    replacement: languages named in `extraConfig` override, others are
    ///    retained.
    ///
    /// This is the ONLY mechanism by which a node acquires a cost model it was
    /// not given by a genesis field or an on-chain PPU. cardano-ledger has no
    /// "default PlutusV2" anywhere — `defaultV2CostModel` lives in **cardano-api**
    /// (`Cardano.Api.Genesis.Internal`) and is a value written INTO a generated
    /// genesis file, not a runtime injection. dugite used to hardcode that
    /// constant and inject it unconditionally, which happened to match on the
    /// devnet (where `create-testnet-data` writes the identical values into
    /// `extraConfig`) while being wrong on mainnet/preview/preprod, whose
    /// alonzo-genesis files carry no `extraConfig` at all and whose
    /// cardano-node therefore has NO PlutusV2 until a real PPU installs one.
    pub fn apply_extra_config_cost_models(&self, params: &mut ProtocolParameters) {
        let Some(extra) = self.extra_config.as_ref() else {
            return;
        };
        let injected = &extra.cost_models;
        for (lang, from, to) in [
            (
                "PlutusV1",
                &injected.plutus_v1,
                &mut params.cost_models.plutus_v1,
            ),
            (
                "PlutusV2",
                &injected.plutus_v2,
                &mut params.cost_models.plutus_v2,
            ),
            (
                "PlutusV3",
                &injected.plutus_v3,
                &mut params.cost_models.plutus_v3,
            ),
        ] {
            if let Some(costs) = from {
                *to = Some(costs.clone());
                debug!(
                    lang,
                    count = costs.len(),
                    "Applied cost model from Alonzo genesis extraConfig (curPParams only)"
                );
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Conway genesis
// ──────────────────────────────────────────────────────────────────────────

/// The Conway genesis constitution: `anchor` required, `script` optional (cardano-ledger
/// 95b369053fd3, `Conway/Governance/Procedures.hs` L1025-1029).
#[derive(Debug, Clone, Deserialize)]
pub struct ConwayGenesisConstitution {
    pub anchor: ConwayGenesisAnchor,
    /// The guardrail script hash.
    #[serde(default)]
    pub script: Option<Hash28>,
}

/// `FromJSON Anchor` (`BaseTypes.hs` L1020-1024): both fields required.
#[derive(Debug, Clone, Deserialize)]
pub struct ConwayGenesisAnchor {
    pub url: String,
    #[serde(rename = "dataHash")]
    pub data_hash: Hash32,
}

impl ConwayGenesisAnchor {
    pub fn to_ledger(&self) -> dugite_primitives::transaction::Anchor {
        dugite_primitives::transaction::Anchor {
            url: self.url.clone(),
            data_hash: self.data_hash,
        }
    }
}

/// `parseCredential` (`Credential.hs` L170-189): `scriptHash-<hex>` or `keyHash-<hex>`, the
/// hex being exactly 28 bytes.
impl GenesisKey for Credential {
    fn from_key(key: &str) -> std::result::Result<Self, String> {
        let (credential, hash): (fn(Hash28) -> Credential, _) = match key.split_once('-') {
            Some(("scriptHash", hash)) => (Credential::Script, hash),
            Some(("keyHash", hash)) => (Credential::VerificationKey, hash),
            _ => return Err(format!("invalid credential: {key:?}")),
        };
        Hash28::from_hex(hash)
            .map(credential)
            .map_err(|e| format!("invalid hash {hash:?}: {e}"))
    }
}

/// A genesis DRep: `FromJSON DRepState` (`DRep.hs` L213-221). `expiry` and `deposit` are
/// required, `anchor` is not, and any `delegators` are ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct GenesisDRepState {
    pub expiry: u64,
    #[serde(default)]
    pub anchor: Option<ConwayGenesisAnchor>,
    pub deposit: u64,
}

/// The part of `ConwayExtraConfig` (`Conway/Genesis.hs` L99-103) dugite injects.
#[derive(Debug, Clone, Deserialize)]
pub struct ConwayExtraConfig {
    #[serde(default, rename = "initialDReps")]
    pub initial_dreps: Option<InjectionData<Credential, GenesisDRepState>>,
    #[serde(default)]
    pub delegs: Option<InjectionData<Credential, GenesisDelegatee>>,
}

/// The value of a `delegs` entry (cardano-ledger 8af7a3a915, `Conway/TxCert.hs` L401-409): a
/// `poolId`, a `dRep` or both; an object with neither is refused.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawDelegatee")]
pub struct GenesisDelegatee {
    pub pool_id: Option<Hash28>,
    pub drep: Option<DRep>,
}

#[derive(Deserialize)]
struct RawDelegatee {
    #[serde(default, rename = "poolId")]
    pool_id: Option<Hash28>,
    #[serde(default, rename = "dRep")]
    drep: Option<String>,
}

impl TryFrom<RawDelegatee> for GenesisDelegatee {
    type Error = String;

    fn try_from(raw: RawDelegatee) -> std::result::Result<Self, String> {
        if raw.pool_id.is_none() && raw.drep.is_none() {
            return Err("Object does not contain a dRep or a poolId field".into());
        }
        Ok(GenesisDelegatee {
            pool_id: raw.pool_id,
            drep: raw.drep.as_deref().map(parse_drep).transpose()?,
        })
    }
}

/// `parseDRep` (`DRep.hs` L148-155): `drep-alwaysAbstain`, `drep-alwaysNoConfidence`,
/// `drep-keyHash-<hex>` or `drep-scriptHash-<hex>`.
fn parse_drep(text: &str) -> std::result::Result<DRep, String> {
    match text.split_once('-') {
        Some(("drep", "alwaysAbstain")) => Ok(DRep::Abstain),
        Some(("drep", "alwaysNoConfidence")) => Ok(DRep::NoConfidence),
        Some(("drep", credential)) => Ok(match Credential::from_key(credential)? {
            Credential::VerificationKey(hash) => DRep::KeyHash(hash.to_hash32_padded()),
            Credential::Script(hash) => DRep::ScriptHash(hash),
        }),
        _ => Err(format!("Invalid DRep: {text:?}")),
    }
}

/// What a Conway genesis injects into a chain that starts in Conway.
#[derive(Debug, Clone, Default)]
pub struct ConwayInjection {
    pub initial_dreps: ListMap<Credential, GenesisDRepState>,
    pub delegs: ListMap<Credential, GenesisDelegatee>,
}

/// Conway genesis configuration (compatible with cardano-node conway-genesis.json)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConwayGenesis {
    pub pool_voting_thresholds: PoolVotingThresholds,
    #[serde(alias = "dRepVotingThresholds")]
    pub d_rep_voting_thresholds: DRepVotingThresholds,
    pub committee_min_size: u64,
    pub committee_max_term_length: u64,
    pub gov_action_lifetime: u64,
    pub gov_action_deposit: u64,
    #[serde(alias = "dRepDeposit")]
    pub d_rep_deposit: u64,
    #[serde(alias = "dRepActivity")]
    pub d_rep_activity: u64,
    /// `ucppMinFeeRefScriptCostPerByte :: NonNegativeInterval` (cardano-ledger 95b369053fd3,
    /// `Conway/PParams.hs` L756, read by `o .: "minFeeRefScriptCostPerByte"` L1095): any exact
    /// decimal or `{numerator, denominator}` Word64 ratio, not only an integer.
    #[serde(deserialize_with = "de_min_fee_ref_script_cost_per_byte")]
    pub min_fee_ref_script_cost_per_byte: AlonzoRational,
    /// `parseCostModelAsArray False PlutusV3` (`Conway/PParams.hs` L1096): an array of exactly
    /// 251 integers.
    #[serde(deserialize_with = "de_plutus_v3_cost_model")]
    pub plutus_v3_cost_model: Vec<i64>,
    pub constitution: ConwayGenesisConstitution,
    #[serde(default, rename = "initialDReps")]
    pub initial_dreps: ListMap<Credential, GenesisDRepState>,
    #[serde(default)]
    pub delegs: ListMap<Credential, GenesisDelegatee>,
    pub committee: GenesisCommittee,
    #[serde(default)]
    pub extra_config: Option<ConwayExtraConfig>,
}

/// The genesis `committee` object: `members` and `threshold`, both required (cardano-ledger
/// 95b369053fd3, `Conway/Governance/Procedures.hs` L656-662). `threshold` is a `UnitInterval`,
/// parsed from the exact JSON text.
#[derive(Debug, Clone, Deserialize)]
pub struct GenesisCommittee {
    pub members: ListMap<Credential, u64>,
    #[serde(deserialize_with = "de_committee_threshold")]
    pub threshold: AlonzoRational,
}

fn de_min_fee_ref_script_cost_per_byte<'de, D>(
    d: D,
) -> std::result::Result<AlonzoRational, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_ratio(d, "minFeeRefScriptCostPerByte", RatioBounds::NonNegative)
}

fn de_committee_threshold<'de, D>(d: D) -> std::result::Result<AlonzoRational, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_ratio(d, "committee.threshold", RatioBounds::Unit)
}

fn de_plutus_v3_cost_model<'de, D>(d: D) -> std::result::Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let costs = Vec::<i64>::deserialize(d)?;
    check_param_count("PlutusV3", costs.len(), PLUTUS_V3_INIT_PARAM_COUNT)
        .map_err(serde::de::Error::custom)?;
    Ok(costs)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolVotingThresholds {
    #[serde(deserialize_with = "de_pvt_committee_normal")]
    pub committee_normal: AlonzoRational,
    #[serde(deserialize_with = "de_pvt_committee_no_confidence")]
    pub committee_no_confidence: AlonzoRational,
    #[serde(deserialize_with = "de_pvt_hard_fork_initiation")]
    pub hard_fork_initiation: AlonzoRational,
    #[serde(deserialize_with = "de_pvt_motion_no_confidence")]
    pub motion_no_confidence: AlonzoRational,
    #[serde(deserialize_with = "de_pvt_pp_security_group")]
    pub pp_security_group: AlonzoRational,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DRepVotingThresholds {
    #[serde(deserialize_with = "de_dvt_motion_no_confidence")]
    pub motion_no_confidence: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_committee_normal")]
    pub committee_normal: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_committee_no_confidence")]
    pub committee_no_confidence: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_update_to_constitution")]
    pub update_to_constitution: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_hard_fork_initiation")]
    pub hard_fork_initiation: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_pp_network_group")]
    pub pp_network_group: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_pp_economic_group")]
    pub pp_economic_group: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_pp_technical_group")]
    pub pp_technical_group: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_pp_gov_group")]
    pub pp_gov_group: AlonzoRational,
    #[serde(deserialize_with = "de_dvt_treasury_withdrawal")]
    pub treasury_withdrawal: AlonzoRational,
}

impl ConwayGenesis {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Conway genesis: {}", path.display()))?;
        serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Conway genesis: {}", path.display()))
    }

    /// Load the genesis file and compute its Blake2b-256 hash.
    ///
    /// The hash is computed over the raw file content (canonical JSON), matching
    /// the Cardano reference implementation.
    pub fn load_with_hash(path: &Path) -> Result<(Self, dugite_primitives::hash::Hash32)> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read Conway genesis: {}", path.display()))?;
        let genesis: Self = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse Conway genesis: {}", path.display()))?;
        let hash = dugite_primitives::hash::blake2b_256(content.as_bytes());
        debug!(
            genesis_hash = %hash.to_hex(),
            "Conway genesis hash computed"
        );
        Ok((genesis, hash))
    }

    /// Apply Conway genesis parameters to protocol parameters
    pub fn apply_to_protocol_params(&self, params: &mut ProtocolParameters) {
        debug!(
            drep_deposit = self.d_rep_deposit,
            drep_activity = self.d_rep_activity,
            gov_action_deposit = self.gov_action_deposit,
            gov_action_lifetime = self.gov_action_lifetime,
            committee_min_size = self.committee_min_size,
            "Applying Conway genesis params"
        );

        // Governance parameters
        params.drep_deposit = Lovelace(self.d_rep_deposit);
        params.drep_activity = self.d_rep_activity;
        params.gov_action_deposit = Lovelace(self.gov_action_deposit);
        params.gov_action_lifetime = self.gov_action_lifetime;
        params.committee_min_size = self.committee_min_size;
        params.committee_max_term_length = self.committee_max_term_length;

        // DRep voting thresholds
        let dvt = &self.d_rep_voting_thresholds;
        params.dvt_no_confidence = dvt.motion_no_confidence.to_rational();
        params.dvt_committee_normal = dvt.committee_normal.to_rational();
        params.dvt_committee_no_confidence = dvt.committee_no_confidence.to_rational();
        params.dvt_constitution = dvt.update_to_constitution.to_rational();
        params.dvt_hard_fork = dvt.hard_fork_initiation.to_rational();
        params.dvt_treasury_withdrawal = dvt.treasury_withdrawal.to_rational();
        params.dvt_pp_network_group = dvt.pp_network_group.to_rational();
        params.dvt_pp_economic_group = dvt.pp_economic_group.to_rational();
        params.dvt_pp_technical_group = dvt.pp_technical_group.to_rational();
        params.dvt_pp_gov_group = dvt.pp_gov_group.to_rational();

        params.min_fee_ref_script_cost_per_byte =
            self.min_fee_ref_script_cost_per_byte.to_rational();

        // PlutusV3 cost model from Conway genesis — ONLY when genesis itself
        // declares a Conway-or-later protocol version.
        //
        // Upstream never puts V3 into the initial parameters. It arrives with
        // the Babbage->Conway translation:
        //
        //   -- cardano-ledger, Conway/PParams.hs :: upgradeConwayPParams
        //   cppCostModels = updateCostModels bppCostModels
        //                     (mkCostModels [(PlutusV3, ucppPlutusV3CostModel)])
        //
        // a per-language INSERT over Babbage's {V1,V2}. dugite applied it at
        // STARTUP instead, so every pre-Conway epoch carried a V3 cost model
        // cardano-node does not have. MEASURED on preprod against the node's own
        // state: epochs 7-13 (Alonzo and early Babbage) read
        // `costModels {PlutusV1, PlutusV3}` where the oracle reads `{PlutusV1}`.
        // #1046's mechanism exactly, one language later — an era's genesis field
        // applied outside the era that introduces it.
        //
        // It cannot simply be deleted: `ConwayRules::on_era_transition` seeds V3
        // only for `from_era == Babbage`, and a devnet whose genesis IS Conway
        // never makes that hop, so nothing would ever seed it there — which is
        // #764's failure (empty `language_views` => wrong `script_data_hash` on
        // every V3 transaction).
        //
        // Note that gap is DUGITE'S, not upstream's. Consensus runs the whole
        // translation chain even when every fork triggers at epoch 0:
        // `injectInitialExtLedgerState` calls `State.extendToSlot ... (SlotNo 0)`,
        // which walks the telescope one era at a time and so still executes
        // Babbage->Conway (`HardFork/Combinator/Embed/Nary.hs`). dugite collapses
        // that into a single hop, which is why it needs a startup seed where
        // upstream needs none.
        //
        // The condition is DERIVED from genesis rather than pinned to a network:
        // Conway is protocol version 9, so a genesis declaring major >= 9 begins
        // in Conway and will get no Babbage->Conway translation; anything lower
        // reaches Conway through that translation and must not have V3 early.
        // Measured across the real files — mainnet 2, preprod 2, preview 6,
        // devnet 10 — so the split lands exactly on the networks that need each
        // branch.
        let v3 = &self.plutus_v3_cost_model;
        if params.protocol_version_major >= CONWAY_PROTOCOL_MAJOR {
            debug!(
                count = v3.len(),
                pv = params.protocol_version_major,
                "Loaded PlutusV3 cost model from Conway genesis (genesis begins in Conway)"
            );
            params.cost_models.plutus_v3 = Some(v3.clone());
        } else {
            debug!(
                pv = params.protocol_version_major,
                "Conway genesis carries a PlutusV3 cost model, but genesis begins \
                 before Conway — leaving it to the Babbage->Conway translation"
            );
        }

        // #1046: NO default PlutusV2 injection.
        //
        // dugite used to hardcode cardano-api's `defaultV2CostModel` here and
        // inject it whenever V2 was absent. cardano-ledger has no such default:
        // a node's cost models come from the genesis FIELDS, from
        // `agExtraConfig.aecCostModels` (see
        // `AlonzoGenesis::apply_extra_config_cost_models`), or from an on-chain
        // PPU — and nowhere else. `defaultV2CostModel` lives in cardano-api's
        // `Cardano.Api.Genesis.Internal` as a value written INTO a generated
        // genesis file, not as a runtime fallback.
        //
        // The injection was invisible on the devnet only because
        // `create-testnet-data` writes those exact 175 values into
        // `extraConfig.costModels.PlutusV2`, so the wrong mechanism produced the
        // right numbers there. On mainnet/preview/preprod there is no
        // `extraConfig` at all, so cardano-node has NO PlutusV2 until a real PPU
        // installs one, and dugite reported one it should not have had — a
        // `costModels` wire divergence, and a latent
        // accept-where-Haskell-rejects (a V2 script would EXECUTE on dugite and
        // fail on cardano-node with `CollectErrors [NoCostModel PlutusV2]`).

        // Pool voting thresholds
        let pvt = &self.pool_voting_thresholds;
        params.pvt_motion_no_confidence = pvt.motion_no_confidence.to_rational();
        params.pvt_committee_normal = pvt.committee_normal.to_rational();
        params.pvt_committee_no_confidence = pvt.committee_no_confidence.to_rational();
        params.pvt_hard_fork = pvt.hard_fork_initiation.to_rational();
        params.pvt_pp_security_group = pvt.pp_security_group.to_rational();
    }

    /// The committee quorum threshold, `(numerator, denominator)`.
    pub fn committee_threshold(&self) -> (u64, u64) {
        let t = &self.committee.threshold;
        (t.numerator(), t.denominator())
    }

    /// The committee members and their expiry epochs. Byte 28 of the key is the credential
    /// type (`Credential::to_typed_hash32`).
    pub fn committee_members(&self) -> Vec<([u8; 32], u64)> {
        self.committee
            .members
            .iter()
            .map(|(cred, expiry)| (*cred.to_typed_hash32().as_bytes(), *expiry))
            .collect()
    }

    pub fn to_ledger_constitution(&self) -> dugite_primitives::transaction::Constitution {
        dugite_primitives::transaction::Constitution {
            anchor: self.constitution.anchor.to_ledger(),
            script_hash: self.constitution.script,
        }
    }

    /// Everything to inject into a chain that starts in Conway, from this file in `base_dir`.
    ///
    /// Stricter than cardano-node in one point: a delegation to a pool the Shelley genesis does
    /// not register is refused. There the account keeps the delegation to a pool that does not
    /// exist; for `staking.stake` it refuses the same thing itself (`delegationInvariantMsg`).
    pub fn injection(
        &self,
        base_dir: Option<&Path>,
        shelley: Option<&ShelleyGenesis>,
    ) -> Result<ConwayInjection> {
        let mainnet = shelley.is_some_and(|g| g.network_id == "Mainnet");
        let delegs = self.delegs(base_dir, mainnet)?;
        let staking = shelley.and_then(|g| g.staking.as_ref());
        for (credential, delegatee) in delegs.iter() {
            if let Some(pool) = &delegatee.pool_id {
                anyhow::ensure!(
                    staking.is_some_and(|s| s.pools.iter().any(|(id, _)| id == pool)),
                    "delegs: {credential:?} delegates to pool {pool}, which the Shelley genesis \
                     does not register (dugite is stricter than cardano-node here)"
                );
            }
        }
        Ok(ConwayInjection {
            initial_dreps: self.initial_dreps(base_dir, mainnet)?,
            delegs,
        })
    }

    /// `delegs` or `extraConfig.delegs`, never both, and refused on Mainnet, as
    /// [`Self::initial_dreps`].
    fn delegs(
        &self,
        base_dir: Option<&Path>,
        mainnet: bool,
    ) -> Result<ListMap<Credential, GenesisDelegatee>> {
        if mainnet && !self.delegs.is_empty() {
            anyhow::bail!("Injection of delegs is not allowed on Mainnet");
        }
        resolve_injection(
            "delegs",
            self.extra_config
                .as_ref()
                .and_then(|extra| extra.delegs.as_ref()),
            self.delegs.clone(),
            base_dir,
            mainnet,
        )
    }

    /// The DReps to inject into a chain that starts in Conway: `initialDReps` or
    /// `extraConfig.initialDReps`, never both (`conwayRegisterInitialFundsThenStaking`,
    /// `Conway/Transition.hs` L164-175). Refused on Mainnet, whichever holds them
    /// (`injectDRepsThenDelegs` L95, `tcInitialDRepsL` L147-151). `base_dir` is the genesis
    /// file's directory.
    pub fn initial_dreps(
        &self,
        base_dir: Option<&Path>,
        mainnet: bool,
    ) -> Result<ListMap<Credential, GenesisDRepState>> {
        if mainnet && !self.initial_dreps.is_empty() {
            anyhow::bail!("Injection of initialDReps is not allowed on Mainnet");
        }
        resolve_injection(
            "initialDReps",
            self.extra_config
                .as_ref()
                .and_then(|extra| extra.initial_dreps.as_ref()),
            self.initial_dreps.clone(),
            base_dir,
            mainnet,
        )
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Dijkstra genesis
// ──────────────────────────────────────────────────────────────────────────

// The parsed shape lives in `dugite-primitives::genesis::dijkstra` so other
// crates (`dugite-ledger`, tests) can consume it without depending on
// `dugite-node`.  This module only provides the file-loading wrapper that
// mirrors `AlonzoGenesis::load_with_hash` / `ConwayGenesis::load_with_hash`.

pub use dugite_primitives::genesis::DijkstraGenesis;

/// File-system loader for `dijkstra-genesis.json` that also returns the
/// Blake2b-256 hash of the raw file bytes (canonical JSON), matching the
/// Cardano reference implementation's genesis-file hashing convention.
pub fn load_dijkstra_genesis_with_hash(
    path: &Path,
) -> Result<(DijkstraGenesis, dugite_primitives::hash::Hash32)> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read Dijkstra genesis: {}", path.display()))?;
    let genesis = DijkstraGenesis::from_json_str(&content)
        .with_context(|| format!("Failed to parse Dijkstra genesis: {}", path.display()))?;
    let hash = dugite_primitives::hash::blake2b_256(content.as_bytes());
    debug!(
        genesis_hash = %hash.to_hex(),
        "Dijkstra genesis hash computed"
    );
    Ok((genesis, hash))
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

// ──────────────────────────────────────────────────────────────────────────
// Canonical-JSON genesis hashing (Byron)
// ──────────────────────────────────────────────────────────────────────────

/// Append `value` to `out` as CANONICAL JSON: object keys sorted, no whitespace.
///
/// Keys are sorted EXPLICITLY rather than leaning on `serde_json::Map` being a
/// `BTreeMap`. That is only true while the `preserve_order` feature is off, and
/// cargo unifies features across the whole graph — one dependency enabling it
/// would silently reorder every object and change every hash produced here,
/// with no compile error and no test failure outside the vectors below.
fn write_canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String((*k).clone()).to_string());
                out.push(':');
                write_canonical_json(&map[*k], out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(v, out);
            }
            out.push(']');
        }
        // Scalars: serde_json's own compact rendering is already canonical.
        other => out.push_str(&other.to_string()),
    }
}

/// Hash a Byron genesis file the way cardano-node does.
///
/// Byron does NOT hash the file bytes. It hashes a canonical-JSON
/// re-serialisation, which is why `cardano-cli` exposes
/// `byron genesis print-genesis-hash` separately from `latest genesis hash`.
/// Hashing the raw bytes of the very same file yields a different value, and
/// dugite's shipped configs recorded that wrong value for years because nothing
/// ever verified them (#1080).
///
/// Confirmed against two independent real files, not one: mainnet's published
/// `5f20df93…` and preprod's `d4b8de7a…`, the latter being the value
/// cardano-node itself computed when handed dugite's own copy. Both are pinned
/// in `byron_genesis_hash_matches_cardano_node`.
pub fn byron_genesis_hash(bytes: &[u8]) -> Result<dugite_primitives::hash::Hash32> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).context("Byron genesis is not valid JSON")?;
    let mut canonical = String::new();
    write_canonical_json(&value, &mut canonical);
    Ok(dugite_primitives::hash::blake2b_256(canonical.as_bytes()))
}

/// Every genesis file the repository ships (`config/{mainnet,preprod,preview}`), loaded through
/// the SAME entry points node startup uses (`*Genesis::load_with_hash`, then
/// `apply_to_protocol_params`), with every value pinned. Written against the API that exists on
/// both sides of the exact-ratio change, so the identical test runs on `origin/main`'s parser
/// and on this one: the pinned values are what `origin/main` loads, and what this loads.
#[cfg(test)]
mod real_genesis_files_tests {
    use super::*;

    const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config");

    fn r(n: u64, d: u64) -> Rational {
        Rational {
            numerator: n,
            denominator: d,
        }
    }

    fn path(net: &str, file: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{ROOT}/{net}/{file}"))
    }

    /// `config.json` pins each genesis file's hash; startup refuses a mismatch.
    fn config_hash(net: &str, key: &str) -> String {
        let cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path(net, "config.json")).unwrap())
                .unwrap();
        // The shipped configs are cardano-node's `cardano-config` envelope, which
        // keeps the pairs under `Configuration.Protocol`.
        cfg["Configuration"]["Protocol"][key]
            .as_str()
            .or_else(|| cfg[key].as_str())
            .unwrap_or_else(|| panic!("{net}: config.json pins no {key}"))
            .to_string()
    }

    #[test]
    fn every_shipped_genesis_file_loads_to_the_pinned_values() {
        // (network, magic, epoch length, k, protocol major)
        for (net, magic, epoch_len, k, major) in [
            ("mainnet", 764_824_073, 432_000, 2160, 2),
            ("preprod", 1, 432_000, 2160, 2),
            ("preview", 2, 86_400, 432, 6),
        ] {
            // Byron
            let (_, byron_hash) = ByronGenesis::load_with_hash(&path(net, "byron-genesis.json"))
                .unwrap_or_else(|e| panic!("{net} Byron genesis refused: {e:#}"));
            assert_eq!(byron_hash.to_hex(), config_hash(net, "ByronGenesisHash"));

            // Shelley
            let (shelley, shelley_hash) =
                ShelleyGenesis::load_with_hash(&path(net, "shelley-genesis.json"))
                    .unwrap_or_else(|e| panic!("{net} Shelley genesis refused: {e:#}"));
            assert_eq!(
                shelley_hash.to_hex(),
                config_hash(net, "ShelleyGenesisHash")
            );
            assert_eq!(shelley.network_magic, magic, "{net}");
            assert_eq!(shelley.epoch_length, epoch_len, "{net}");
            assert_eq!(shelley.security_param, k, "{net}");
            assert_eq!(shelley.active_slots_coeff.to_rational(), r(1, 20), "{net}");
            assert_eq!(shelley.max_lovelace_supply, 45_000_000_000_000_000, "{net}");
            assert_eq!(shelley.slots_per_k_e_s_period, 129_600, "{net}");
            assert_eq!(shelley.max_k_e_s_evolutions, 62, "{net}");
            assert_eq!(shelley.update_quorum, 5, "{net}");

            // Alonzo
            let (alonzo, alonzo_hash) =
                AlonzoGenesis::load_with_hash(&path(net, "alonzo-genesis.json"))
                    .unwrap_or_else(|e| panic!("{net} Alonzo genesis refused: {e:#}"));
            assert_eq!(alonzo_hash.to_hex(), config_hash(net, "AlonzoGenesisHash"));
            assert_eq!(
                alonzo.execution_prices.pr_steps.to_rational(),
                r(721, 10_000_000),
                "{net} priceSteps"
            );
            assert_eq!(
                alonzo.execution_prices.pr_mem.to_rational(),
                r(577, 10_000),
                "{net} priceMem"
            );

            // Conway
            let (conway, conway_hash) =
                ConwayGenesis::load_with_hash(&path(net, "conway-genesis.json"))
                    .unwrap_or_else(|e| panic!("{net} Conway genesis refused: {e:#}"));
            assert_eq!(conway_hash.to_hex(), config_hash(net, "ConwayGenesisHash"));

            // The whole protocol-parameter set startup derives from them.
            let mut p = ProtocolParameters::mainnet_defaults();
            shelley.apply_to_protocol_params(&mut p);
            alonzo.apply_to_protocol_params(&mut p);
            conway.apply_to_protocol_params(&mut p);

            assert_eq!(p.min_fee_a, 44, "{net}");
            assert_eq!(p.min_fee_b, 155_381, "{net}");
            assert_eq!(p.max_block_body_size, 65_536, "{net}");
            assert_eq!(p.max_tx_size, 16_384, "{net}");
            assert_eq!(p.max_block_header_size, 1_100, "{net}");
            assert_eq!(p.key_deposit, Lovelace(2_000_000), "{net}");
            assert_eq!(p.pool_deposit, Lovelace(500_000_000), "{net}");
            assert_eq!(p.e_max, 18, "{net}");
            assert_eq!(p.n_opt, 150, "{net}");
            assert_eq!(p.min_pool_cost, Lovelace(340_000_000), "{net}");
            assert_eq!(p.protocol_version_major, major, "{net}");
            assert_eq!(p.a0, r(3, 10), "{net} a0");
            assert_eq!(p.rho, r(3, 1000), "{net} rho");
            assert_eq!(p.tau, r(1, 5), "{net} tau");
            assert_eq!(p.d, r(1, 1), "{net} d");
            assert_eq!(p.active_slots_coeff, r(1, 20), "{net}");
            assert_eq!(p.dvt_no_confidence, r(67, 100), "{net}");
            assert_eq!(p.dvt_committee_normal, r(67, 100), "{net}");
            assert_eq!(p.dvt_committee_no_confidence, r(3, 5), "{net}");
            assert_eq!(p.dvt_constitution, r(3, 4), "{net}");
            assert_eq!(p.dvt_hard_fork, r(3, 5), "{net}");
            assert_eq!(p.dvt_pp_network_group, r(67, 100), "{net}");
            assert_eq!(p.dvt_pp_economic_group, r(67, 100), "{net}");
            assert_eq!(p.dvt_pp_technical_group, r(67, 100), "{net}");
            assert_eq!(p.dvt_pp_gov_group, r(3, 4), "{net}");
            assert_eq!(p.dvt_treasury_withdrawal, r(67, 100), "{net}");
            for pvt in [
                &p.pvt_motion_no_confidence,
                &p.pvt_committee_normal,
                &p.pvt_committee_no_confidence,
                &p.pvt_hard_fork,
                &p.pvt_pp_security_group,
            ] {
                assert_eq!(*pvt, r(51, 100), "{net} pvt");
            }
            assert_eq!(p.collateral_percentage, 150, "{net}");
            assert_eq!(p.max_collateral_inputs, 3, "{net}");
            assert_eq!(p.max_val_size, 5_000, "{net}");
            assert_eq!(p.drep_deposit, Lovelace(500_000_000), "{net}");
            assert_eq!(p.drep_activity, 20, "{net}");
            assert_eq!(p.gov_action_deposit, Lovelace(100_000_000_000), "{net}");
        }
    }

    /// A real shipped file with ONE value replaced by one the exact parser refuses must make the
    /// startup loader fail, naming the field (cardano-node refuses the same genesis).
    #[test]
    fn a_real_genesis_file_with_one_non_exact_value_is_refused_by_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let shelley = std::fs::read_to_string(path("mainnet", "shelley-genesis.json")).unwrap();
        let broken = shelley.replace("\"rho\": 0.003", "\"rho\": 6.777777777777778e66");
        assert_ne!(shelley, broken, "the fixture edit must apply");
        let file = dir.path().join("shelley-genesis.json");
        std::fs::write(&file, broken).unwrap();
        let err = match ShelleyGenesis::load_with_hash(&file) {
            Ok(_) => panic!("a Shelley genesis with rho = 6.78e66 loaded"),
            Err(e) => format!("{e:#}"),
        };
        eprintln!("loader refused: {err}");
        assert!(
            err.contains("rho"),
            "the refusal must name the field: {err}"
        );
    }
}

/// Genesis ratios are parsed exactly, as Haskell parses them (cardano-ledger
/// `95b369053fd32422695a81fb7d5289d6dd35eee2`).
///
/// `ShelleyGenesis` reads `activeSlotsCoeff :: PositiveUnitInterval` and, in `protocolParams`,
/// `a0 :: NonNegativeInterval` and `rho`, `tau`, `decentralisationParam :: UnitInterval`
/// (`Shelley/Genesis.hs` L311 and `Shelley/PParams.hs` L120-126); `ConwayGenesis` reads fifteen
/// `UnitInterval` voting thresholds (`Conway/PParams.hs` L305-311, L348-356, L433-446). All go
/// through `FromJSON (BoundedRatio b Word64)` (`BaseTypes.hs` L438-463): the number is a
/// `Scientific`, `normalize`d (trailing zeros dropped), refused when negative, when it has more
/// than 19 decimals ("too precise") or an exponent above 19 ("too big"), then `boundRational`
/// refuses a reduced term outside `Word64` or a value outside the type's `Bounded` range
/// (`UnitInterval` `[0, 1]`, `PositiveUnitInterval` `[1 % 10^19, 1]`); the object spelling
/// `{"numerator", "denominator"}` is accepted too.
#[cfg(test)]
mod genesis_rational_exactness_tests {
    use super::*;

    const PREVIEW_SHELLEY: &str = include_str!("../../../config/preview/shelley-genesis.json");
    const PREVIEW_CONWAY: &str = include_str!("../../../config/preview/conway-genesis.json");

    fn r(n: u64, d: u64) -> Rational {
        Rational {
            numerator: n,
            denominator: d,
        }
    }

    /// Replace the JSON value of `field` (first occurrence at or after `section`) by `value`
    /// text, verbatim: the file text is never routed through `serde_json::Value`/`f64`.
    fn set(text: &str, section: &str, field: &str, value: &str) -> String {
        let start = text.find(section).unwrap_or_else(|| panic!("no {section}"));
        let key = format!("\"{field}\"");
        let k = start
            + text[start..]
                .find(&key)
                .unwrap_or_else(|| panic!("no {field}"));
        let colon = k + text[k..].find(':').unwrap() + 1;
        let end = colon + text[colon..].find([',', '\n', '}']).unwrap();
        format!("{} {value}{}", &text[..colon], &text[end..])
    }

    fn shelley(field: &str, value: &str) -> std::result::Result<ShelleyGenesis, String> {
        let (section, field) = match field {
            "activeSlotsCoeff" => ("", field),
            f => ("\"protocolParams\"", f),
        };
        serde_json::from_str(&set(PREVIEW_SHELLEY, section, field, value))
            .map_err(|e| e.to_string())
    }

    fn conway(group: &str, field: &str, value: &str) -> std::result::Result<ConwayGenesis, String> {
        serde_json::from_str(&set(PREVIEW_CONWAY, group, field, value)).map_err(|e| e.to_string())
    }

    fn applied(g: &ShelleyGenesis) -> ProtocolParameters {
        let mut p = ProtocolParameters::mainnet_defaults();
        g.apply_to_protocol_params(&mut p);
        p
    }

    /// `activeSlotsCoeff` is held and applied as the exact ratio, never an `f64`
    /// (`ProtocolParameters::active_slot_coeff_rational` is what the leader check, the
    /// windows and the rewards read). Each of these used to be re-approximated: more than six
    /// decimals rounded to millionths, 1e-7 became `(0, 1)` and panicked, 17+ digits read as a
    /// different f64.
    #[test]
    fn active_slots_coeff_is_applied_exactly() {
        for (text, want) in [
            ("0.05", (1u64, 20u64)),
            ("5e-2", (1, 20)),
            ("0.0500001", (500_001, 10_000_000)),
            ("0.0499999", (499_999, 10_000_000)),
            ("0.0000001", (1, 10_000_000)),
            (
                "0.30000000000000001",
                (30_000_000_000_000_001, 100_000_000_000_000_000),
            ),
            (
                "0.9999999999999999999",
                (9_999_999_999_999_999_999, 10_000_000_000_000_000_000),
            ),
            (r#"{"numerator": 1, "denominator": 3}"#, (1, 3)),
            ("1", (1, 1)),
        ] {
            let g = shelley("activeSlotsCoeff", text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(
                applied(&g).active_slot_coeff_rational(),
                want,
                "activeSlotsCoeff = {text}"
            );
        }
    }

    /// The shipped mainnet, preprod and preview genesis files all carry `0.05`, which is exactly
    /// `1 % 20`: the exact path hands the leader check, the windows and the rewards the same
    /// ratio the float round trip produced, so their values are unchanged.
    #[test]
    fn shipped_networks_keep_the_one_in_twenty_coefficient() {
        for net in ["mainnet", "preprod", "preview"] {
            let text = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../../config/{net}/shelley-genesis.json")),
            )
            .unwrap();
            let g: ShelleyGenesis = serde_json::from_str(&text).unwrap();
            assert_eq!(applied(&g).active_slot_coeff_rational(), (1, 20), "{net}");
            // 3k/f and 4k/f, as the node derives them.
            let k = g.security_param;
            assert_eq!(dugite_consensus::stability_window_slots(k, (1, 20)), 60 * k);
        }
    }

    /// Values Haskell refuses; each must fail the parse, naming the field.
    #[test]
    fn a_value_haskell_refuses_is_refused_naming_the_field() {
        for (field, value, why) in [
            // the saturating inputs: 6.78e66 became u64::MAX/10^6 through `as u64`
            ("rho", "6.777777777777778e66", "too big"),
            ("rho", "3.33e31", "too big"),
            ("tau", "1.0e300", "too big"),
            ("a0", "3.111111111111111e48", "too big"),
            ("decentralisationParam", "1.6666666666666667e56", "too big"),
            // negative used to saturate to 0
            ("a0", "-0.5", "negative"),
            // more than 19 decimals that does not reduce
            ("rho", "0.00000000000000000000001", "too precise"),
            ("rho", "0.12345678901234567890123", "too precise"),
            // above 1 for a UnitInterval (`fromRatioBoundedRatio`: r > upperBound)
            ("rho", "1.5", "outside of bounds"),
            ("tau", "2", "outside of bounds"),
            (
                "decentralisationParam",
                "1.0000000000000000001",
                "outside of bounds",
            ),
            // activeSlotsCoeff is a PositiveUnitInterval: (0, 1]
            ("activeSlotsCoeff", "0", "outside of bounds"),
            ("activeSlotsCoeff", "1.5", "outside of bounds"),
            ("activeSlotsCoeff", "-0.05", "negative"),
        ] {
            let err = shelley(field, value)
                .err()
                .unwrap_or_else(|| panic!("{field} = {value} must be refused"));
            assert!(err.contains(why), "{field} = {value}: {err}");
            assert!(
                err.contains(field),
                "{field} = {value} must name the field: {err}"
            );
        }
        for (group, field) in [
            ("dRepVotingThresholds", "motionNoConfidence"),
            ("dRepVotingThresholds", "treasuryWithdrawal"),
            ("poolVotingThresholds", "ppSecurityGroup"),
            ("poolVotingThresholds", "hardForkInitiation"),
        ] {
            for (value, why) in [
                ("6.777777777777778e66", "too big"),
                ("1.01", "outside of bounds"),
            ] {
                let err = conway(group, field, value)
                    .err()
                    .unwrap_or_else(|| panic!("{group}.{field} = {value} must be refused"));
                assert!(err.contains(why), "{group}.{field} = {value}: {err}");
                assert!(err.contains(&format!("{group}.{field}")), "{err}");
            }
        }
    }

    /// Values Haskell accepts; each must load to exactly the ratio the decimal denotes.
    #[test]
    fn a_value_haskell_accepts_loads_exactly() {
        for (value, want) in [
            // (a) more than 19 digits that still reduce: `normalize` drops the zeros first
            ("0.50000000000000000000", r(1, 2)),
            ("0.30000000000000000000000", r(3, 10)),
            // (b) exponent notation
            ("1e-2", r(1, 100)),
            ("5E-1", r(1, 2)),
            ("2.5e-1", r(1, 4)),
            // (c) more than 17 significant digits: an f64 reads these as a different number
            (
                "0.1234567890123456789",
                r(1_234_567_890_123_456_789, 10_000_000_000_000_000_000),
            ),
            (
                "0.9999999999999999999",
                r(9_999_999_999_999_999_999, 10_000_000_000_000_000_000),
            ),
            // the object spelling
            (r#"{"numerator": 1, "denominator": 3}"#, r(1, 3)),
            (r#"{"numerator": 2, "denominator": 6}"#, r(1, 3)),
            // the edges of UnitInterval
            ("0", r(0, 1)),
            ("-0", r(0, 1)),
            ("1", r(1, 1)),
            ("1.0", r(1, 1)),
        ] {
            let g = shelley("rho", value).unwrap_or_else(|e| panic!("rho = {value}: {e}"));
            assert_eq!(applied(&g).rho, want, "rho = {value}");
        }
        // NonNegativeInterval: a0 may exceed 1, up to maxBound
        let g = shelley("a0", "18446744073709551615").unwrap();
        assert_eq!(applied(&g).a0, r(u64::MAX, 1));
        let g = shelley("a0", "1e19").unwrap();
        assert_eq!(applied(&g).a0, r(10_000_000_000_000_000_000, 1));
        // PositiveUnitInterval: (0, 1]
        let g = shelley("activeSlotsCoeff", "1e-19").unwrap();
        assert_eq!(
            g.active_slots_coeff.to_rational(),
            r(1, 10_000_000_000_000_000_000)
        );
        let g = shelley("activeSlotsCoeff", "1").unwrap();
        assert_eq!(g.active_slots_coeff.to_rational(), r(1, 1));
        // Conway thresholds
        let g = conway(
            "dRepVotingThresholds",
            "treasuryWithdrawal",
            "0.1234567890123456789",
        )
        .unwrap();
        let mut p = ProtocolParameters::mainnet_defaults();
        g.apply_to_protocol_params(&mut p);
        assert_eq!(
            p.dvt_treasury_withdrawal,
            r(1_234_567_890_123_456_789, 10_000_000_000_000_000_000)
        );
    }

    /// The Shelley and Conway fuzz regressions under `fuzz/regressions/genesis_parse` (the real
    /// preview files with one value replaced), through the real deserialisers.
    #[test]
    fn the_shelley_and_conway_fuzz_regressions_have_haskells_verdicts() {
        macro_rules! file {
            ($n:literal) => {
                include_str!(concat!("../../../fuzz/regressions/genesis_parse/", $n))
            };
        }
        for text in [
            file!("shelley-rho-saturating.json"),
            file!("shelley-rho-above-one.json"),
            file!("shelley-tau-too-precise.json"),
        ] {
            assert!(serde_json::from_str::<ShelleyGenesis>(text).is_err());
        }
        // `0.30000000000000001` is exact in Haskell (30000000000000001 % 10^17); an f64 reads it
        // as 0.3.
        let g: ShelleyGenesis =
            serde_json::from_str(file!("shelley-asc-17-digits-not-f64.json")).unwrap();
        assert_eq!(
            g.active_slots_coeff.to_rational(),
            r(30_000_000_000_000_001, 100_000_000_000_000_000)
        );
        let g: ShelleyGenesis =
            serde_json::from_str(file!("shelley-a0-19-digits-exact.json")).unwrap();
        assert_eq!(
            applied(&g).a0,
            r(1_234_567_890_123_456_789, 10_000_000_000_000_000_000)
        );
        for text in [
            file!("conway-dvt-saturating.json"),
            file!("conway-pvt-above-one.json"),
        ] {
            assert!(serde_json::from_str::<ConwayGenesis>(text).is_err());
        }
        let g: ConwayGenesis =
            serde_json::from_str(file!("conway-dvt-19-digits-exact.json")).unwrap();
        let mut p = ProtocolParameters::mainnet_defaults();
        g.apply_to_protocol_params(&mut p);
        assert_eq!(p.dvt_committee_normal, r(1, 2));
    }

    /// The four minimised inputs the nightly `genesis_parse` job crashed on (runs 45984311743,
    /// 46133283340, 46249387542, 46720873707): a bare number in an execution-price slot that
    /// does not fit a `Word64` ratio. Haskell's parse fails ("too big"); dugite's must too, on
    /// the real `AlonzoGenesis` deserialiser. (Fixed earlier by the exact Alonzo price parser;
    /// pinned here as the regression.)
    #[test]
    fn the_nightly_crash_inputs_are_refused_by_the_alonzo_parser() {
        // the exact bytes libFuzzer saved, as committed under `fuzz/regressions/genesis_parse`
        let inputs = [
            include_str!("../../../fuzz/regressions/genesis_parse/crash-ce9c93e4c99b572fe6541ef666a8c74572b94f1c"),
            include_str!("../../../fuzz/regressions/genesis_parse/crash-73e78c26d07baad83e2a1f1efb961d41294a4977"),
            include_str!("../../../fuzz/regressions/genesis_parse/crash-836e0b40d5da4e647cb1742b130a53313a5cc683"),
            include_str!("../../../fuzz/regressions/genesis_parse/crash-60aa9c61ddb8fc5ab86ba94ff498040d496d24d1"),
        ];
        for text in inputs {
            let parsed = serde_json::from_str::<AlonzoGenesis>(text);
            assert!(
                parsed.is_err(),
                "{text:?} must be refused, parsed {:?}",
                parsed.map(|g| g.execution_prices.pr_steps.to_rational())
            );
        }
    }

    /// `minFeeRefScriptCostPerByte :: NonNegativeInterval` and the committee
    /// `threshold :: UnitInterval` go through the same `FromJSON (BoundedRatio b Word64)` as
    /// every other genesis ratio: they load as the exact ratio, and are refused outside their
    /// bounds. They used to be read as a `u64` / `as_u64` object pair, so `15.5` and `0.5` were
    /// refused or dropped where Haskell loads them, and a threshold above 1 was kept.
    #[test]
    fn min_fee_ref_script_cost_and_committee_threshold_follow_haskell() {
        let with_cost = |v: &str| set(PREVIEW_CONWAY, "", "minFeeRefScriptCostPerByte", v);
        let load = |t: String| serde_json::from_str::<ConwayGenesis>(&t);
        for (v, want) in [
            ("15", r(15, 1)),
            ("15.5", r(31, 2)),
            ("1.5e1", r(15, 1)),
            (r#"{"numerator": 31, "denominator": 2}"#, r(31, 2)),
        ] {
            let g = load(with_cost(v)).unwrap_or_else(|e| panic!("{v}: {e}"));
            let mut p = ProtocolParameters::mainnet_defaults();
            g.apply_to_protocol_params(&mut p);
            assert_eq!(p.min_fee_ref_script_cost_per_byte, want, "{v}");
        }
        for (v, why) in [
            ("-1", "negative"),
            ("0.00000000000000000000001", "too precise"),
            ("1e20", "too big"),
            ("null", "not a number"),
        ] {
            let err = load(with_cost(v))
                .err()
                .unwrap_or_else(|| panic!("{v}"))
                .to_string();
            assert!(err.contains(why), "{v}: {err}");
            assert!(err.contains("minFeeRefScriptCostPerByte"), "{err}");
        }

        let with_threshold = |v: &str| {
            let t = PREVIEW_CONWAY.replace(
                "\"threshold\": {\n      \"numerator\": 2,\n      \"denominator\": 3\n    }",
                &format!("\"threshold\": {v}"),
            );
            assert_ne!(t, PREVIEW_CONWAY, "fixture layout changed");
            t
        };
        assert_eq!(
            load(with_threshold(r#"{"numerator": 2, "denominator": 3}"#))
                .unwrap()
                .committee_threshold(),
            (2, 3)
        );
        // a plain decimal threshold was silently dropped (`None`) before
        assert_eq!(
            load(with_threshold("0.5")).unwrap().committee_threshold(),
            (1, 2)
        );
        assert_eq!(
            load(with_threshold("1")).unwrap().committee_threshold(),
            (1, 1)
        );
        for (v, why) in [
            ("1.5", "outside of bounds"),
            (r#"{"numerator": 4, "denominator": 3}"#, "outside of bounds"),
            ("-0.5", "negative"),
            ("1e30", "too big"),
        ] {
            let err = load(with_threshold(v))
                .err()
                .unwrap_or_else(|| panic!("{v}"))
                .to_string();
            assert!(err.contains(why), "{v}: {err}");
            assert!(err.contains("committee.threshold"), "{err}");
        }
    }
}

#[cfg(test)]
mod alonzo_price_bounds_tests {
    use super::*;

    /// An Alonzo genesis with the given JSON for both execution prices, loaded
    /// through `AlonzoGenesis::load`, the entry point node startup uses.
    fn load_with_prices(price_steps: &str, price_memory: &str) -> Result<AlonzoGenesis> {
        let json = format!(
            r#"{{
                "lovelacePerUTxOWord": 34482,
                "executionPrices": {{ "priceSteps": {price_steps}, "priceMemory": {price_memory} }},
                "maxTxExUnits": {{ "exUnitsMem": 10000000, "exUnitsSteps": 10000000000 }},
                "maxBlockExUnits": {{ "exUnitsMem": 50000000, "exUnitsSteps": 40000000000 }},
                "maxValueSize": 5000,
                "collateralPercentage": 150,
                "maxCollateralInputs": 3,
                "costModels": {{ "PlutusV1": {v1:?} }}
            }}"#,
            v1 = [0i64; PLUTUS_V1_INIT_PARAM_COUNT]
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("alonzo-genesis.json");
        std::fs::write(&path, json).expect("write genesis");
        AlonzoGenesis::load(&path)
    }

    fn refusal(price_memory: &str) -> String {
        match load_with_prices("0.0000721", price_memory) {
            Ok(g) => panic!(
                "priceMemory {price_memory} must refuse the genesis, as Haskell's \
                 FromJSON NonNegativeInterval does; it loaded as {}/{}",
                g.execution_prices.pr_mem.numerator(),
                g.execution_prices.pr_mem.denominator()
            ),
            Err(e) => format!("{e:#}"),
        }
    }

    /// The nightly fuzz crash: an out-of-range float price loaded as a
    /// DIFFERENT price (`3689348814741910323/200000`, about 1.8e13) instead of
    /// being refused. Haskell: coefficient 33333333333333334 * 10^15 reduces to
    /// a numerator above `maxBound :: Word64`, so `fromRationalEither` fails
    /// with "outside of bounds".
    #[test]
    fn out_of_range_float_price_refuses_the_genesis() {
        let err = refusal("33333333333333334000000000000000");
        assert!(err.contains("outside of bounds"), "{err}");
        assert!(err.contains("Failed to parse Alonzo genesis"), "{err}");
    }

    /// The fuzz artifact itself, verbatim: it must now fail to parse rather
    /// than reach the conversion.
    #[test]
    fn fuzz_crash_artifact_no_longer_parses() {
        let artifact = "[1\n, \t [5\n,33333333333333333333333333333339], \t [1\n,9], \t [1\n,9]\n,[1\n,9],9\n,0\n,9]\n";
        let err = serde_json::from_str::<AlonzoGenesis>(artifact)
            .expect_err("the crash artifact must be refused");
        assert!(err.to_string().contains("outside of bounds"), "{err}");
    }

    /// `exp10 < -maxDecimalsWord64` is "too precise" in Haskell even when the
    /// reduced fraction fits: 1.048576e-14 = 2^20 / 10^20 = 1/5^20. dugite
    /// used to load it as 1/95367431640625.
    #[test]
    fn too_precise_float_price_refuses_the_genesis() {
        let err = refusal("1.048576e-14");
        assert!(err.contains("too precise"), "{err}");
    }

    /// `coeff < 0` is "negative"; dugite used to load -0.5 as 0/1.
    #[test]
    fn negative_float_price_refuses_the_genesis() {
        let err = refusal("-0.5");
        assert!(err.contains("negative"), "{err}");
    }

    /// aeson's `FromJSON (Ratio a)`: "Ratio denominator was 0".
    #[test]
    fn zero_denominator_price_refuses_the_genesis() {
        let err = refusal(r#"{ "numerator": 577, "denominator": 0 }"#);
        assert!(err.contains("denominator was 0"), "{err}");
    }

    /// The bounds check must not move an accepted price: mainnet's prices in
    /// float spelling convert exactly as before, and the struct spelling is
    /// untouched.
    #[test]
    fn mainnet_prices_still_load_exactly() {
        for (steps, mem) in [
            ("0.0000721", "0.0577"),
            ("7.21e-5", "5.77e-2"),
            (
                r#"{ "numerator": 721, "denominator": 10000000 }"#,
                r#"{ "numerator": 577, "denominator": 10000 }"#,
            ),
        ] {
            let g = load_with_prices(steps, mem).expect("mainnet prices must load");
            let s = g.execution_prices.pr_steps.to_rational();
            let m = g.execution_prices.pr_mem.to_rational();
            assert_eq!((s.numerator, s.denominator), (721, 10_000_000), "{steps}");
            assert_eq!((m.numerator, m.denominator), (577, 10_000), "{mem}");
        }
        // Zero and the largest exactly-representable integer are in bounds.
        let g = load_with_prices("0", "9007199254740992").expect("in bounds");
        assert_eq!(g.execution_prices.pr_steps.to_rational().numerator, 0);
        assert_eq!(
            g.execution_prices.pr_mem.to_rational().numerator,
            9_007_199_254_740_992
        );
    }

    fn price(json: &str) -> std::result::Result<(u64, u64), String> {
        serde_json::from_str::<AlonzoRational>(json)
            .map(|r| (r.numerator(), r.denominator()))
            .map_err(|e| e.to_string())
    }

    /// Haskell reads the price as an exact `Scientific`; reading it through
    /// `f64` diverged in both directions. Each row is Haskell's verdict.
    #[test]
    fn number_prices_follow_haskell_exactly() {
        let refused: &[(&str, &str)] = &[
            // f64 rounded this to 0.1 and accepted 1/10.
            ("0.10000000000000000000001", "too precise"),
            // f64 underflowed to 0 and accepted 0/1.
            ("1e-400", "too precise"),
            // f64 rounded it into u64 range and accepted it.
            ("1844674407370955161.7", "outside of bounds"),
            ("33333333333333334000000000000000", "outside of bounds"),
            ("1.048576e-14", "too precise"),
            ("-0.5", "negative"),
            ("1e20", "too big"),
            ("\"0.5\"", "not a number"),
        ];
        for (json, why) in refused {
            let err = price(json).expect_err(json);
            assert!(err.contains(why), "{json}: {err}");
        }
        let accepted: &[(&str, (u64, u64))] = &[
            // f64 could not hold it and refused.
            ("18446744073709551615", (u64::MAX, 1)),
            // f64 kept 17 significant digits of it.
            (
                "0.1234567890123456789",
                (1_234_567_890_123_456_789, 10_000_000_000_000_000_000),
            ),
            ("0.0000721", (721, 10_000_000)),
            ("0.0577", (577, 10_000)),
            ("7.21e-5", (721, 10_000_000)),
            ("5.77E-2", (577, 10_000)),
            ("0", (0, 1)),
            ("-0", (0, 1)),
            ("0.0e5", (0, 1)),
            ("1.8446744073709551615e19", (u64::MAX, 1)),
            ("1e-19", (1, 10_000_000_000_000_000_000)),
            ("1000000000000000000000e-20", (10, 1)),
        ];
        for (json, want) in accepted {
            assert_eq!(
                price(json).unwrap_or_else(|e| panic!("{json}: {e}")),
                *want,
                "{json}"
            );
        }
    }

    /// aeson's `FromJSON (Ratio Integer)` reads each field as an `Integer`,
    /// reduces, then bounds-checks: wider than `u64/u64` on input.
    #[test]
    fn object_prices_follow_haskell_exactly() {
        let accepted: &[(&str, (u64, u64))] = &[
            (
                r#"{"numerator":36893488147419103230,"denominator":10}"#,
                (3689348814741910323, 1),
            ),
            (r#"{"numerator":-1,"denominator":-2}"#, (1, 2)),
            (r#"{"numerator":1e3,"denominator":1}"#, (1000, 1)),
            (r#"{"numerator":1.0,"denominator":2}"#, (1, 2)),
            (r#"{"numerator":2,"denominator":4}"#, (1, 2)),
            (
                r#"{"numerator":721,"denominator":10000000}"#,
                (721, 10_000_000),
            ),
            (
                r#"{"denominator":10000,"numerator":577,"extra":true}"#,
                (577, 10_000),
            ),
        ];
        for (json, want) in accepted {
            assert_eq!(
                price(json).unwrap_or_else(|e| panic!("{json}: {e}")),
                *want,
                "{json}"
            );
        }
        let refused: &[(&str, &str)] = &[
            (r#"{"numerator":1,"denominator":0}"#, "denominator was 0"),
            (r#"{"numerator":1,"denominator":-2}"#, "outside of bounds"),
            (
                r#"{"numerator":18446744073709551616,"denominator":1}"#,
                "outside of bounds",
            ),
            (
                r#"{"numerator":1.5,"denominator":2}"#,
                "unexpected floating number",
            ),
            (
                r#"{"numerator":1e1025,"denominator":1}"#,
                "greater than 1024",
            ),
            (r#"{"numerator":"1","denominator":2}"#, "expected Number"),
            (r#"{"numerator":1}"#, "\"denominator\" not found"),
        ];
        for (json, why) in refused {
            let err = price(json).expect_err(json);
            assert!(err.contains(why), "{json}: {err}");
        }
    }

    /// Every network genesis shipped in `config/` still loads, with its prices.
    #[test]
    fn shipped_network_alonzo_genesis_files_still_load() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        for net in ["mainnet", "preprod", "preview"] {
            let path = root.join(net).join("alonzo-genesis.json");
            let g = AlonzoGenesis::load(&path)
                .unwrap_or_else(|e| panic!("{net} alonzo genesis must load: {e:#}"));
            let s = g.execution_prices.pr_steps.to_rational();
            let m = g.execution_prices.pr_mem.to_rational();
            assert_eq!((s.numerator, s.denominator), (721, 10_000_000), "{net}");
            assert_eq!((m.numerator, m.denominator), (577, 10_000), "{net}");
        }
    }
}

#[cfg(test)]
mod byron_fee_policy_tests {
    use super::*;

    /// The values mainnet AND preprod both carry, verbatim from their
    /// `byron-genesis.json`. Pinned as a FIXTURE of what the files say, not as
    /// the policy dugite uses — the point of the change these test is that the
    /// policy comes from the file.
    const REAL_SUMMAND_NANO: &str = "155381000000000";
    const REAL_MULTIPLIER_NANO: &str = "43946000000";

    fn policy(summand: &str, multiplier: &str) -> ByronTxFeePolicy {
        ByronTxFeePolicy {
            summand: summand.to_string(),
            multiplier: multiplier.to_string(),
        }
    }

    /// The de-scaling reproduces Byron's documented `a = 155381` and
    /// `b = 21973/500`, which is what fixes the 1e9-vs-1e12 question the struct's
    /// old comment got wrong.
    #[test]
    fn real_genesis_descales_to_byrons_documented_a_and_b() {
        let (summand, (num, den)) = policy(REAL_SUMMAND_NANO, REAL_MULTIPLIER_NANO)
            .to_exact()
            .expect("the real mainnet/preprod policy must parse");
        assert_eq!(summand, 155_381, "a, in lovelace");
        assert_eq!((num, den), (21_973, 500), "b, exact and in lowest terms");
        // 21973/500 == 43.946, cross-multiplied so the check stays in integers:
        // a float comparison could pass on a value that merely rounds the same.
        assert_eq!(num * 1_000, den * 43_946, "b must be exactly 43.946");
    }

    /// The scale is 1e9. If it were 1e12 the summand would de-scale to 155
    /// lovelace instead of 155381 — a thousandfold-too-small minimum fee, i.e.
    /// accepting transactions cardano-node rejects. This is the assertion that
    /// goes red if anyone "corrects" the scale back to the old comment's claim.
    #[test]
    fn the_scale_is_nano_not_pico() {
        let (summand, _) = policy(REAL_SUMMAND_NANO, REAL_MULTIPLIER_NANO)
            .to_exact()
            .unwrap();
        assert_eq!(summand, 155_381);
        assert_ne!(summand, 155, "155 is what a 1e12 scale would produce");
    }

    /// A fractional summand is REFUSED rather than truncated. Byron's `a` is a
    /// `Lovelace`; rounding one silently would put a wrong fee on a consensus
    /// path, which is precisely what a pinned constant did before.
    #[test]
    fn a_non_integral_summand_is_refused_not_rounded() {
        assert_eq!(
            policy("155381000000001", REAL_MULTIPLIER_NANO).to_exact(),
            None
        );
        // And the boundary just below, so the check is not accidentally lenient.
        assert_eq!(policy("999999999", REAL_MULTIPLIER_NANO).to_exact(), None);
    }

    /// A multiplier that is a whole number still reduces correctly, and one that
    /// is not stays exact — no float anywhere in the path.
    #[test]
    fn multiplier_stays_exact_whole_or_fractional() {
        // 2e9 / 1e9 = 2/1
        let (_, mult) = policy(REAL_SUMMAND_NANO, "2000000000").to_exact().unwrap();
        assert_eq!(mult, (2, 1));
        // 1 / 1e9 — the smallest representable, must NOT collapse to 0
        let (_, mult) = policy(REAL_SUMMAND_NANO, "1").to_exact().unwrap();
        assert_eq!(mult, (1, 1_000_000_000));
    }

    #[test]
    fn garbage_and_empty_are_refused() {
        assert_eq!(policy("", REAL_MULTIPLIER_NANO).to_exact(), None);
        assert_eq!(policy(REAL_SUMMAND_NANO, "not-a-number").to_exact(), None);
        assert_eq!(ByronTxFeePolicy::default().to_exact(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `json` with every key Haskell requires that it does not give taken from the shipped
    /// preview Conway genesis.
    fn conway_with_the_rest(json: &str) -> ConwayGenesis {
        let mut all: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(include_str!("../../../config/preview/conway-genesis.json"))
                .unwrap();
        all.extend(
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json).unwrap(),
        );
        serde_json::from_str(&serde_json::to_string(&all).unwrap()).expect("conway genesis parses")
    }

    #[test]
    fn test_conway_genesis_parses_constitution() {
        let json = r#"{
            "poolVotingThresholds": {
                "committeeNormal": 0.51, "committeeNoConfidence": 0.51,
                "hardForkInitiation": 0.51, "motionNoConfidence": 0.51,
                "ppSecurityGroup": 0.51
            },
            "dRepVotingThresholds": {
                "motionNoConfidence": 0.67, "committeeNormal": 0.67,
                "committeeNoConfidence": 0.6, "updateToConstitution": 0.75,
                "hardForkInitiation": 0.6, "ppNetworkGroup": 0.67,
                "ppEconomicGroup": 0.67, "ppTechnicalGroup": 0.67,
                "ppGovGroup": 0.75, "treasuryWithdrawal": 0.67
            },
            "committeeMinSize": 0, "committeeMaxTermLength": 365,
            "govActionLifetime": 6, "govActionDeposit": 1000000000,
            "dRepDeposit": 500000000, "dRepActivity": 20,
            "constitution": {
                "anchor": {
                    "url": "https://example.com/constitution.md",
                    "dataHash": "ca41a91f399259bcefe57f9858e91f6d00e1a38d6d9c63d4052914ea7bd70cb2"
                }
            }
        }"#;
        let genesis = conway_with_the_rest(json);
        let ledger_const = genesis.to_ledger_constitution();
        assert_eq!(
            ledger_const.anchor.url,
            "https://example.com/constitution.md"
        );
        assert!(ledger_const.script_hash.is_none());
        // initialDReps absent → empty
        assert!(genesis.initial_dreps(None, false).unwrap().is_empty());
    }

    /// A Conway genesis carrying a PlutusV3 cost model, minimal but complete
    /// enough to deserialise.
    fn conway_genesis_with_v3() -> ConwayGenesis {
        let json = r#"{
            "poolVotingThresholds": {
                "committeeNormal": 0.51, "committeeNoConfidence": 0.51,
                "hardForkInitiation": 0.51, "motionNoConfidence": 0.51,
                "ppSecurityGroup": 0.51
            },
            "dRepVotingThresholds": {
                "motionNoConfidence": 0.67, "committeeNormal": 0.67,
                "committeeNoConfidence": 0.6, "updateToConstitution": 0.75,
                "hardForkInitiation": 0.6, "ppNetworkGroup": 0.67,
                "ppEconomicGroup": 0.67, "ppTechnicalGroup": 0.67,
                "ppGovGroup": 0.75, "treasuryWithdrawal": 0.67
            },
            "committeeMinSize": 0, "committeeMaxTermLength": 365,
            "govActionLifetime": 6, "govActionDeposit": 1000000000,
            "dRepDeposit": 500000000, "dRepActivity": 20
        }"#;
        let mut genesis = conway_with_the_rest(json);
        genesis.plutus_v3_cost_model = vec![11, 22, 33];
        genesis
    }

    /// A genesis that begins BEFORE Conway must not carry a PlutusV3 cost model
    /// in its initial parameters. Upstream inserts V3 in `upgradeConwayPParams`,
    /// i.e. at the Babbage->Conway translation, so any earlier epoch has none.
    ///
    /// RED under the previous code, which applied the field unconditionally:
    /// measured on preprod, epochs 7-13 read `{PlutusV1, PlutusV3}` against
    /// cardano-node's `{PlutusV1}`.
    #[test]
    fn conway_genesis_v3_cost_model_is_withheld_before_conway() {
        let g = conway_genesis_with_v3();
        // mainnet and preprod declare major 2; preview declares 6.
        for pv in [2u64, 6, 8] {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            params.cost_models.plutus_v3 = None;

            g.apply_to_protocol_params(&mut params);

            assert_eq!(
                params.cost_models.plutus_v3, None,
                "genesis at protocol major {pv} begins before Conway, so V3 must \
                 wait for the Babbage->Conway translation that introduces it"
            );
        }
    }

    /// The other half, and the reason the field cannot simply be dropped:
    /// `ConwayRules::on_era_transition` seeds V3 only for `from_era == Babbage`,
    /// so a devnet whose genesis IS Conway never makes that hop. Withholding it
    /// there would leave `language_views` empty and give every PlutusV3
    /// transaction a wrong `script_data_hash` — #764's failure.
    #[test]
    fn conway_genesis_v3_cost_model_is_applied_when_genesis_begins_in_conway() {
        let g = conway_genesis_with_v3();
        // `create-testnet-data` writes major 10.
        for pv in [CONWAY_PROTOCOL_MAJOR, 10, 11] {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            params.cost_models.plutus_v3 = None;

            g.apply_to_protocol_params(&mut params);

            assert_eq!(
                params.cost_models.plutus_v3,
                Some(vec![11, 22, 33]),
                "genesis at protocol major {pv} begins in Conway, so nothing else \
                 will ever seed V3"
            );
        }
    }

    #[test]
    fn test_parse_alonzo_genesis() {
        let json = r#"{
            "lovelacePerUTxOWord": 34482,
            "executionPrices": {
                "prSteps": { "numerator": 721, "denominator": 10000000 },
                "prMem": { "numerator": 577, "denominator": 10000 }
            },
            "maxTxExUnits": { "exUnitsMem": 10000000, "exUnitsSteps": 10000000000 },
            "maxBlockExUnits": { "exUnitsMem": 50000000, "exUnitsSteps": 40000000000 },
            "maxValueSize": 5000,
            "collateralPercentage": 150,
            "maxCollateralInputs": 3,
            "costModels": {
                "PlutusV1": PV1
            }
        }"#
        .replace("PV1", &format!("{:?}", [0i64; PLUTUS_V1_INIT_PARAM_COUNT]));

        let genesis: AlonzoGenesis = serde_json::from_str(&json).unwrap();
        assert_eq!(genesis.max_value_size, 5000);
        assert_eq!(genesis.collateral_percentage, 150);
        assert_eq!(genesis.max_collateral_inputs, 3);
        assert_eq!(genesis.max_tx_ex_units.ex_units_mem, 10000000);
        assert_eq!(genesis.max_block_ex_units.ex_units_steps, 40000000000);
        assert_eq!(genesis.execution_prices.pr_steps.numerator(), 721);
        assert_eq!(genesis.execution_prices.pr_mem.denominator(), 10000);

        let mut pp = ProtocolParameters::mainnet_defaults();
        genesis.apply_to_protocol_params(&mut pp);
        assert_eq!(pp.max_val_size, 5000);
        assert_eq!(pp.collateral_percentage, 150);
        assert_eq!(pp.max_tx_ex_units.mem, 10000000);
        assert_eq!(pp.execution_costs.step_price.numerator, 721);
    }

    #[test]
    fn test_parse_conway_genesis() {
        let json = r#"{
            "poolVotingThresholds": {
                "committeeNormal": 0.51,
                "committeeNoConfidence": 0.51,
                "hardForkInitiation": 0.51,
                "motionNoConfidence": 0.51,
                "ppSecurityGroup": 0.51
            },
            "dRepVotingThresholds": {
                "motionNoConfidence": 0.67,
                "committeeNormal": 0.67,
                "committeeNoConfidence": 0.6,
                "updateToConstitution": 0.75,
                "hardForkInitiation": 0.6,
                "ppNetworkGroup": 0.67,
                "ppEconomicGroup": 0.67,
                "ppTechnicalGroup": 0.67,
                "ppGovGroup": 0.75,
                "treasuryWithdrawal": 0.67
            },
            "committeeMinSize": 7,
            "committeeMaxTermLength": 146,
            "govActionLifetime": 6,
            "govActionDeposit": 100000000000,
            "dRepDeposit": 500000000,
            "dRepActivity": 20,
            "minFeeRefScriptCostPerByte": 15
        }"#;

        let genesis = conway_with_the_rest(json);
        assert_eq!(genesis.committee_min_size, 7);
        assert_eq!(genesis.d_rep_deposit, 500000000);
        assert_eq!(genesis.gov_action_deposit, 100000000000);
        assert_eq!(genesis.d_rep_activity, 20);

        let mut pp = ProtocolParameters::mainnet_defaults();
        genesis.apply_to_protocol_params(&mut pp);
        assert_eq!(pp.drep_deposit, Lovelace(500000000));
        assert_eq!(pp.gov_action_deposit, Lovelace(100000000000));
        assert_eq!(pp.committee_min_size, 7);
        assert_eq!(pp.committee_max_term_length, 146);
        // DRep voting thresholds
        assert_eq!(pp.dvt_constitution.numerator, 3);
        assert_eq!(pp.dvt_constitution.denominator, 4); // 0.75
    }

    #[test]
    fn test_conway_genesis_committee_members() {
        let json = r#"{
            "poolVotingThresholds": {
                "committeeNormal": 0.51, "committeeNoConfidence": 0.51,
                "hardForkInitiation": 0.51, "motionNoConfidence": 0.51, "ppSecurityGroup": 0.51
            },
            "dRepVotingThresholds": {
                "motionNoConfidence": 0.67, "committeeNormal": 0.67, "committeeNoConfidence": 0.6,
                "updateToConstitution": 0.75, "hardForkInitiation": 0.6, "ppNetworkGroup": 0.67,
                "ppEconomicGroup": 0.67, "ppTechnicalGroup": 0.67, "ppGovGroup": 0.75,
                "treasuryWithdrawal": 0.67
            },
            "committeeMinSize": 1,
            "committeeMaxTermLength": 146,
            "govActionLifetime": 6,
            "govActionDeposit": 100000000,
            "dRepDeposit": 500000000,
            "dRepActivity": 20,
            "committee": {
                "members": {
                    "scriptHash-ff9babf23fef3f54ec29132c07a8e23807d7b395b143ecd8ff79f4c7": 1000,
                    "keyHash-aabbccdd00112233445566778899aabbccddeeff0011223344556677": 500
                },
                "threshold": { "numerator": 2, "denominator": 3 }
            }
        }"#;

        let genesis = conway_with_the_rest(json);

        // Threshold
        let (num, den) = genesis.committee_threshold();
        assert_eq!(num, 2);
        assert_eq!(den, 3);

        // Members
        let members = genesis.committee_members();
        assert_eq!(members.len(), 2);

        // Check the scriptHash member (28-byte credential padded to 32)
        let script_hash_hex = "ff9babf23fef3f54ec29132c07a8e23807d7b395b143ecd8ff79f4c7";
        let expected_bytes = hex::decode(script_hash_hex).unwrap();
        let found = members.iter().any(|(hash, exp)| {
            hash[..28] == expected_bytes[..]
                && hash[28] == 0x01
                && hash[29..] == [0, 0, 0]
                && *exp == 1000
        });
        assert!(
            found,
            "scriptHash member not found with correct expiration and type byte"
        );

        // Check keyHash member
        let found_key = members.iter().any(|(_, exp)| *exp == 500);
        assert!(
            found_key,
            "keyHash member not found with correct expiration"
        );
    }

    #[test]
    fn test_parse_byron_genesis() {
        let json = r#"{
            "avvmDistr": {
                "Y2FyZGFubyBpcyBhd2Vzb21l": "1000000"
            },
            "nonAvvmBalances": {
                "37btjrVyb4KEB2STADSsj3MYSAdj52X9FgGzKZEiHbsyZH1r39ZZRH6FvkSRMxaVBMPKknvEPYhHPV1Qgr6FSNLF1sfhaMQ4bDYB2Y3FNkPZCz": "3333000000",
                "2cWKMJemoBajcwN6kT4oHXBH5JTwHtCFhVYKDRAS1QbjKZJj8GUZPF7v9G5DxaJfmUqidz": "999000000"
            },
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1654041600,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxTxSize": "4096",
                "txFeePolicy": {
                    "summand": "155381000000000",
                    "multiplier": "43946000000"
                }
            },
            "protocolConsts": {
                "k": 2160,
                "protocolMagic": 764824073
            }
        }"#;

        let genesis: ByronGenesis = serde_json::from_str(json).unwrap();
        assert_eq!(genesis.protocol_magic(), 764824073);
        assert_eq!(genesis.security_param(), 2160);
        assert_eq!(genesis._start_time, 1654041600);
        assert_eq!(genesis.non_avvm_balances.len(), 2);
        assert_eq!(genesis.avvm_distr.len(), 1);
        assert_eq!(genesis.block_version_data.slot_duration, "20000");
        assert_eq!(genesis.block_version_data.max_block_size, "2000000");

        // Test initial_utxos extraction
        let utxos = genesis.initial_utxos();
        assert_eq!(utxos.len(), 2);
        // Verify lovelace amounts
        let total: u64 = utxos.iter().map(|e| e.lovelace).sum();
        assert_eq!(total, 3333000000 + 999000000);
    }

    #[test]
    fn test_parse_shelley_genesis() {
        let json = r#"{
            "networkMagic": 2,
            "networkId": "Testnet",
            "systemStart": "2022-10-25T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 432,
            "epochLength": 86400,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {}, "initialFunds": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44,
                "minFeeB": 155381,
                "maxBlockBodySize": 65536,
                "maxTxSize": 16384,
                "maxBlockHeaderSize": 1100,
                "keyDeposit": 2000000,
                "poolDeposit": 500000000,
                "eMax": 18,
                "nOpt": 150,
                "a0": 0.3,
                "rho": 0.003,
                "tau": 0.2,
                "minPoolCost": 340000000,
                "minUTxOValue": 1000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            }
        }"#;

        let genesis: ShelleyGenesis = serde_json::from_str(json).unwrap();
        assert_eq!(genesis.network_magic, 2);
        assert_eq!(genesis.system_start, "2022-10-25T00:00:00Z");
        assert_eq!(
            genesis.active_slots_coeff.to_rational(),
            Rational {
                numerator: 1,
                denominator: 20
            }
        );
        assert_eq!(genesis.epoch_length, 86400);
        assert_eq!(genesis.protocol_params.n_opt, 150);
        assert_eq!(genesis.protocol_params.min_pool_cost, 340000000);

        // Apply to protocol params
        let mut pp = ProtocolParameters::mainnet_defaults();
        genesis.apply_to_protocol_params(&mut pp);
        assert_eq!(pp.n_opt, 150);
        assert_eq!(pp.min_pool_cost, Lovelace(340000000));
        assert_eq!(pp.max_block_body_size, 65536);

        // The ledger's network is the genesis `networkId`, whatever the magic.
        use dugite_primitives::network::NetworkId;
        assert_eq!(ledger_network_id(Some(&genesis), 2), NetworkId::Testnet);
        let mut private_mainnet = genesis.clone();
        private_mainnet.network_id = "Mainnet".to_string();
        assert_eq!(
            ledger_network_id(Some(&private_mainnet), 42),
            NetworkId::Mainnet,
            "a private network whose genesis says Mainnet is a Mainnet ledger"
        );
        let mut testnet_on_mainnet_magic = genesis.clone();
        testnet_on_mainnet_magic.network_id = "Testnet".to_string();
        assert_eq!(
            ledger_network_id(Some(&testnet_on_mainnet_magic), 764_824_073),
            NetworkId::Testnet
        );
        // No genesis: the magic decides (only mainnet's is Mainnet).
        assert_eq!(ledger_network_id(None, 764_824_073), NetworkId::Mainnet);
        assert_eq!(ledger_network_id(None, 1), NetworkId::Testnet);

        // Any other `networkId` is a genesis-load error, as in cardano-node.
        for bad in ["Preprod", "mainnet", "testnet", ""] {
            let json = json.replace(
                r#""networkId": "Testnet""#,
                &format!(r#""networkId": "{bad}""#),
            );
            let err = serde_json::from_str::<ShelleyGenesis>(&json)
                .expect_err(&format!("networkId {bad:?} must be refused"));
            assert!(
                err.to_string().contains("networkId must be"),
                "{bad:?}: {err}"
            );
        }
    }

    /// `slotLength` is `NominalDiffTimeMicro` in cardano-ledger (rev 95b369053fd3
    /// `Shelley/Genesis.hs` L316, read at L506): a sub-second value loads, exactly, and the
    /// Plutus slot configuration counts it in milliseconds. A string, the value `0`, and a length
    /// that is not a whole millisecond are refused at load.
    #[test]
    fn test_parse_shelley_genesis_sub_second_slot_length() {
        let with = |slot_length: &str| {
            let json = format!(
                r#"{{"networkMagic": 42, "networkId": "Testnet",
                    "systemStart": "2022-10-25T00:00:00Z", "activeSlotsCoeff": 0.05,
                    "securityParam": 10, "epochLength": 500, "slotLength": {slot_length},
                    "maxLovelaceSupply": 45000000000000000, "maxKESEvolutions": 62,
                    "slotsPerKESPeriod": 129600, "genDelegs": {{}}, "initialFunds": {{}}, "updateQuorum": 5,
                    "protocolParams": {{"extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381,
                        "maxBlockBodySize": 65536, "maxTxSize": 16384,
                        "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                        "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                        "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                        "minUTxOValue": 1000000,
                        "protocolVersion": {{"major": 6, "minor": 0}}}}}}"#
            );
            serde_json::from_str::<ShelleyGenesis>(&json)
        };
        for (text, micros, ms) in [
            ("0.2", 200_000u64, 200u32),
            ("0.1", 100_000, 100),
            ("0.29", 290_000, 290),
            // 1.001 through an f64 is 1 000 999 µs.
            ("1.001", 1_001_000, 1_001),
            ("1", 1_000_000, 1_000),
        ] {
            let g = with(text).unwrap_or_else(|e| panic!("slotLength {text}: {e}"));
            assert_eq!(g.slot_length.as_micros(), micros, "{text}");
            assert_eq!(g.slot_config(0, 21_600, 20_000).slot_length, ms, "{text}");
        }
        for text in ["\"0.2\"", "0", "-1", "0.0005", "1e1025"] {
            assert!(with(text).is_err(), "slotLength {text} is refused");
        }
    }

    #[test]
    fn test_byron_genesis_load_with_hash() {
        // Write a temporary Byron genesis JSON file and verify load_with_hash
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("byron-genesis.json");
        let json = r#"{
            "avvmDistr": {},
            "nonAvvmBalances": {},
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1654041600,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxHeaderSize": "2000000",
                "maxTxSize": "4096",
                "maxProposalSize": "700",
                "scriptVersion": 0,
                "mpcThd": "20000000000000",
                "heavyDelThd": "300000000000",
                "updateVoteThd": "1000000000000",
                "updateProposalThd": "100000000000000",
                "updateImplicit": "10000",
                "softforkRule": {
                    "initThd": "900000000000000",
                    "minThd": "600000000000000",
                    "thdDecrement": "50000000000000"
                },
                "txFeePolicy": { "summand": "155381000000000", "multiplier": "43946000000" },
                "unlockStakeEpoch": "18446744073709551615"
            },
            "protocolConsts": { "k": 2160, "protocolMagic": 764824073 }
        }"#;
        std::fs::write(&path, json).unwrap();

        let (genesis, hash) = ByronGenesis::load_with_hash(&path).unwrap();
        assert_eq!(genesis.protocol_magic(), 764824073);
        assert_eq!(genesis.security_param(), 2160);

        // The hash is that of the canonical JSON, whatever the file's layout.
        let expected = byron_genesis_hash(json.as_bytes()).unwrap();
        assert_eq!(hash, expected);
        assert_ne!(hash, dugite_primitives::hash::blake2b_256(json.as_bytes()));

        // Hash should be non-zero
        assert_ne!(hash, dugite_primitives::hash::Hash32::ZERO);
    }

    /// A Byron genesis whose `blockVersionData` does not convert is refused at load:
    /// the ledger would otherwise keep `ByronSubState::default()` (a zero fee policy
    /// and a 4096-byte `maxTxSize`) and validate Byron transactions against it.
    #[test]
    fn a_byron_genesis_with_unconvertible_block_version_data_is_refused() {
        let real = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/mainnet/byron-genesis.json"),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.json");
        std::fs::write(&good, &real).unwrap();
        ByronGenesis::load_with_hash(&good).expect("the real genesis loads");
        for (from, to) in [
            ("\"maxTxSize\": \"4096\"", "\"maxTxSize\": \"four\""),
            (
                "\"summand\": \"155381000000000\"",
                "\"summand\": \"155381000000001\"",
            ),
        ] {
            assert!(real.contains(from), "{from}");
            let bad = dir.path().join("bad.json");
            std::fs::write(&bad, real.replacen(from, to, 1)).unwrap();
            let err = ByronGenesis::load_with_hash(&bad).unwrap_err().to_string();
            assert!(err.contains("does not convert"), "{err}");
        }
    }

    /// Every Byron address in the three REAL genesis files still decodes as Haskell does.
    ///
    /// `Address::from_bytes` sends header `0x82` to `decodeBootstrapAddress` (cardano-ledger
    /// `95b369053fd3`, `Cardano/Ledger/Address.hs` L655-663 and L700-703): the whole buffer is a
    /// CRC-protected `[tag24 payload, crc32]` with a well-formed payload. The genesis UTxO is what
    /// `seed_byron_genesis` puts at those addresses, and every Shelley-or-later output that spends
    /// toward one goes through the same decoder, so a real address refused here would be a false
    /// reject on a live network. mainnet is 14,505 AVVM (redeem) addresses, preprod and preview
    /// are each 8 `nonAvvmBalances` addresses (network magic 1 and 2).
    #[test]
    fn every_real_byron_genesis_address_decodes_under_the_strict_decoder() {
        use dugite_primitives::address::Address;
        use dugite_primitives::network::NetworkId;
        for (net, count, network) in [
            ("mainnet", 14_505usize, NetworkId::Mainnet),
            ("preprod", 8, NetworkId::Testnet),
            ("preview", 8, NetworkId::Testnet),
        ] {
            let path = std::path::PathBuf::from(format!("../../config/{net}/byron-genesis.json"));
            assert!(path.exists(), "{}", path.display());
            let (genesis, _hash) = ByronGenesis::load_with_hash(&path).unwrap();
            let utxos = genesis.initial_utxos();
            assert_eq!(utxos.len(), count, "{net}: genesis outputs");
            for (i, entry) in utxos.iter().enumerate() {
                let decoded = Address::from_bytes(&entry.address)
                    .unwrap_or_else(|e| panic!("{net} #{i}: {e}"));
                let Address::Byron(byron) = &decoded else {
                    panic!("{net} #{i}: expected a Byron address, got {decoded:?}");
                };
                assert_eq!(byron.payload, entry.address, "{net} #{i}: kept verbatim");
                assert_eq!(decoded.to_bytes(), entry.address, "{net} #{i}: round trip");
                assert_eq!(
                    decoded.ledger_network(),
                    Some(network),
                    "{net} #{i}: the address names its network"
                );
            }
        }
    }

    /// Issue #1092: `heavy_delegation_certs()` must expose the raw
    /// issuer/delegate keys and signature — not just the resolved
    /// `Hash28`s `heavy_delegation_pairs()` (its pre-#1092 name) used to —
    /// so `seed_byron_genesis` can verify each certificate
    /// (`Certificate.hs::isValid`, design doc §3.3).
    #[test]
    fn test_byron_genesis_heavy_delegation_certs_from_mainnet_file() {
        let path = std::path::Path::new("../../config/mainnet/byron-genesis.json");
        if !path.exists() {
            return; // skip if config files not available
        }
        let (genesis, _hash) = ByronGenesis::load_with_hash(path).unwrap();
        let certs = genesis.heavy_delegation_certs();
        assert_eq!(
            certs.len(),
            7,
            "mainnet has exactly 7 heavyDelegation certs"
        );
        for cert in &certs {
            assert_eq!(cert.issuer_vk.len(), 64);
            assert_eq!(cert.delegate_vk.len(), 64);
            assert_eq!(cert.signature.len(), 64);
            assert_eq!(cert.omega, 0);
            assert_eq!(
                dugite_ledger::eras::byron::byron_key_hash(&cert.delegate_vk),
                cert.delegate,
                "the resolved delegate hash must match the raw delegate_vk it was derived from"
            );
        }
        // Every issuer must be a distinct genesis key, and every delegate a
        // distinct delegate — mainnet's 7 genesis keys each delegate to a
        // DIFFERENT operational key.
        let issuers: std::collections::BTreeSet<_> = certs.iter().map(|c| c.issuer).collect();
        let delegates: std::collections::BTreeSet<_> = certs.iter().map(|c| c.delegate).collect();
        assert_eq!(issuers.len(), 7);
        assert_eq!(delegates.len(), 7);
    }

    #[test]
    fn test_shelley_genesis_load_with_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shelley-genesis.json");
        let json = r#"{
            "networkMagic": 2,
            "networkId": "Testnet",
            "systemStart": "2022-10-25T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 432,
            "epochLength": 86400,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {}, "initialFunds": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44,
                "minFeeB": 155381,
                "maxBlockBodySize": 65536,
                "maxTxSize": 16384,
                "maxBlockHeaderSize": 1100,
                "keyDeposit": 2000000,
                "poolDeposit": 500000000,
                "eMax": 18,
                "nOpt": 150,
                "a0": 0.3,
                "rho": 0.003,
                "tau": 0.2,
                "minPoolCost": 340000000,
                "minUTxOValue": 1000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            }
        }"#;
        std::fs::write(&path, json).unwrap();

        let (genesis, hash) = ShelleyGenesis::load_with_hash(&path).unwrap();
        assert_eq!(genesis.network_magic, 2);

        // Hash should be deterministic
        let expected = dugite_primitives::hash::blake2b_256(json.as_bytes());
        assert_eq!(hash, expected);
        assert_ne!(hash, dugite_primitives::hash::Hash32::ZERO);
    }

    #[test]
    fn test_genesis_hash_differs_between_files() {
        let dir = tempfile::tempdir().unwrap();

        let path1 = dir.path().join("genesis1.json");
        let json1 = r#"{
            "avvmDistr": {},
            "nonAvvmBalances": {},
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1654041600,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxHeaderSize": "2000000",
                "maxTxSize": "4096",
                "maxProposalSize": "700",
                "scriptVersion": 0,
                "mpcThd": "20000000000000",
                "heavyDelThd": "300000000000",
                "updateVoteThd": "1000000000000",
                "updateProposalThd": "100000000000000",
                "updateImplicit": "10000",
                "softforkRule": {
                    "initThd": "900000000000000",
                    "minThd": "600000000000000",
                    "thdDecrement": "50000000000000"
                },
                "txFeePolicy": { "summand": "155381000000000", "multiplier": "43946000000" },
                "unlockStakeEpoch": "18446744073709551615"
            },
            "protocolConsts": { "k": 2160, "protocolMagic": 764824073 }
        }"#;
        std::fs::write(&path1, json1).unwrap();

        let path2 = dir.path().join("genesis2.json");
        let json2 = r#"{
            "avvmDistr": {},
            "nonAvvmBalances": {},
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1654041600,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxHeaderSize": "2000000",
                "maxTxSize": "4096",
                "maxProposalSize": "700",
                "scriptVersion": 0,
                "mpcThd": "20000000000000",
                "heavyDelThd": "300000000000",
                "updateVoteThd": "1000000000000",
                "updateProposalThd": "100000000000000",
                "updateImplicit": "10000",
                "softforkRule": {
                    "initThd": "900000000000000",
                    "minThd": "600000000000000",
                    "thdDecrement": "50000000000000"
                },
                "txFeePolicy": { "summand": "155381000000000", "multiplier": "43946000000" },
                "unlockStakeEpoch": "18446744073709551615"
            },
            "protocolConsts": { "k": 2160, "protocolMagic": 1 }
        }"#;
        std::fs::write(&path2, json2).unwrap();

        let (_, hash1) = ByronGenesis::load_with_hash(&path1).unwrap();
        let (_, hash2) = ByronGenesis::load_with_hash(&path2).unwrap();

        // Different genesis files must produce different hashes
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_avvm_to_address_produces_valid_byron_address() {
        // Use a known AVVM key from mainnet genesis
        let pubkey_b64 = "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=";
        let addr_bytes = ByronGenesis::avvm_to_address(pubkey_b64, 764824073).unwrap();

        // Should be valid CBOR that decodes as a Byron address
        let payload =
            dugite_primitives::address::byron::ByronAddressPayload::from_wire_bytes(&addr_bytes)
                .unwrap();

        // Redeem address type
        assert_eq!(
            payload.addr_type,
            dugite_primitives::address::byron::ByronAddrType::Redeem
        );
        // Address root should be 28 bytes
        assert_eq!(payload.root.len(), 28);
    }

    #[test]
    fn test_avvm_to_address_mainnet_no_network_tag() {
        let pubkey_b64 = "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=";
        let addr_bytes = ByronGenesis::avvm_to_address(pubkey_b64, 764824073).unwrap();

        let payload =
            dugite_primitives::address::byron::ByronAddressPayload::from_wire_bytes(&addr_bytes)
                .unwrap();

        // Mainnet should have empty attributes (CBOR-encoded empty map = 0xa0)
        assert_eq!(
            payload.attributes.as_slice(),
            &[0xa0],
            "Mainnet AVVM address should have empty attributes map"
        );
    }

    #[test]
    fn test_avvm_to_address_testnet_has_network_tag() {
        let pubkey_b64 = "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=";
        // Preview testnet magic = 2
        let addr_bytes = ByronGenesis::avvm_to_address(pubkey_b64, 2).unwrap();

        let payload =
            dugite_primitives::address::byron::ByronAddressPayload::from_wire_bytes(&addr_bytes)
                .unwrap();

        // Testnet should have non-empty attributes (network tag attribute present)
        assert!(
            !payload.attributes.is_empty() && payload.attributes != [0xa0],
            "Testnet AVVM address should have network tag, got attributes={:?}",
            payload.attributes
        );
    }

    #[test]
    fn test_avvm_tx_hash_deterministic() {
        let pubkey_b64 = "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=";
        let addr_bytes = ByronGenesis::avvm_to_address(pubkey_b64, 764824073).unwrap();

        // The tx hash should be blake2b_256 of the address bytes
        let tx_hash = dugite_primitives::hash::blake2b_256(&addr_bytes);

        // Re-derive and check determinism
        let addr_bytes2 = ByronGenesis::avvm_to_address(pubkey_b64, 764824073).unwrap();
        let tx_hash2 = dugite_primitives::hash::blake2b_256(&addr_bytes2);

        assert_eq!(tx_hash, tx_hash2, "AVVM tx hash must be deterministic");
    }

    #[test]
    fn test_avvm_genesis_initial_utxos() {
        let json = r#"{
            "avvmDistr": {
                "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=": "9999300000000",
                "-0Np4pyTOWF26iXWVIvu6fhz9QupwWRS2hcCaOEYlw0=": "3760024000000"
            },
            "nonAvvmBalances": {},
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1506203091,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxTxSize": "4096",
                "txFeePolicy": { "summand": "155381000000000", "multiplier": "43946000000" }
            },
            "protocolConsts": { "k": 2160, "protocolMagic": 764824073 }
        }"#;

        let genesis: ByronGenesis = serde_json::from_str(json).unwrap();
        let utxos = genesis.initial_utxos();

        assert_eq!(utxos.len(), 2, "Should have 2 AVVM UTxOs");
        let total: u64 = utxos.iter().map(|e| e.lovelace).sum();
        assert_eq!(total, 9999300000000 + 3760024000000);

        // Each address should be valid Byron CBOR
        for entry in &utxos {
            let payload = dugite_primitives::address::byron::ByronAddressPayload::from_wire_bytes(
                &entry.address,
            )
            .unwrap();
            assert_eq!(
                payload.addr_type,
                dugite_primitives::address::byron::ByronAddrType::Redeem
            );
        }
    }

    #[test]
    fn test_mixed_avvm_and_non_avvm_utxos() {
        let json = r#"{
            "avvmDistr": {
                "-0BJDi-gauylk4LptQTgjMeo7kY9lTCbZv12vwOSTZk=": "1000000"
            },
            "nonAvvmBalances": {
                "37btjrVyb4KEB2STADSsj3MYSAdj52X9FgGzKZEiHbsyZH1r39ZZRH6FvkSRMxaVBMPKknvEPYhHPV1Qgr6FSNLF1sfhaMQ4bDYB2Y3FNkPZCz": "2000000"
            },
            "bootStakeholders": {},
            "heavyDelegation": {},
            "startTime": 1506203091,
            "blockVersionData": {
                "slotDuration": "20000",
                "maxBlockSize": "2000000",
                "maxTxSize": "4096",
                "txFeePolicy": { "summand": "155381000000000", "multiplier": "43946000000" }
            },
            "protocolConsts": { "k": 2160, "protocolMagic": 764824073 }
        }"#;

        let genesis: ByronGenesis = serde_json::from_str(json).unwrap();
        let utxos = genesis.initial_utxos();

        assert_eq!(utxos.len(), 2, "Should have 1 non-AVVM + 1 AVVM");
        let total: u64 = utxos.iter().map(|e| e.lovelace).sum();
        assert_eq!(total, 3000000);
    }

    #[test]
    fn test_shelley_genesis_gen_delegs() {
        let json = r#"{
            "networkMagic": 2,
            "networkId": "Testnet",
            "systemStart": "2022-10-25T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 432,
            "epochLength": 86400,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "initialFunds": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            },
            "genDelegs": {
                "12b0f443d02861948a0fce9541916b014e8402984c7b83ad70a834ce": {
                    "delegate": "7c54a168c731f2f44ced620f3cca7c2bd90731cab223d5167aa994e6",
                    "vrf": "62d546a35e1be66a2b06e29558ef33f4222f1c466adbb59b52d800964d4e60ec"
                },
                "93fd5083ff20e7ab5570948831730073143bea5a5d5539852ed45889": {
                    "delegate": "3b783a80aeceb95567b3468bfcb4a9a57a904b02e6eb7ca5a85fda81",
                    "vrf": "50ca594e6c1aa30dce4e9c2d3a5c3e0a37a4e84d2d8f23f42fded2bd73a132e7"
                }
            }
        }"#;

        let genesis: ShelleyGenesis = serde_json::from_str(json).unwrap();
        assert_eq!(genesis.gen_delegs.0.len(), 2);

        let entries = genesis.gen_delegs_entries();
        assert_eq!(entries.len(), 2);

        // Verify byte lengths: genesis key hash = 28, delegate hash = 28, VRF hash = 32
        for (genesis_hash, delegate_hash, vrf_hash) in &entries {
            assert_eq!(
                genesis_hash.len(),
                28,
                "Genesis key hash should be 28 bytes"
            );
            assert_eq!(delegate_hash.len(), 28, "Delegate hash should be 28 bytes");
            assert_eq!(vrf_hash.len(), 32, "VRF hash should be 32 bytes");
        }
    }

    #[test]
    fn test_shelley_genesis_gen_delegs_from_preview_file() {
        // Load the actual preview Shelley genesis and verify genDelegs parse
        let path = std::path::Path::new("../../config/preview/shelley-genesis.json");
        if !path.exists() {
            return; // skip if config files not available
        }
        let (genesis, _hash) = ShelleyGenesis::load_with_hash(path).unwrap();
        let entries = genesis.gen_delegs_entries();
        assert!(
            !entries.is_empty(),
            "Preview Shelley genesis should have genDelegs"
        );
        // Preview has 7 genesis delegates
        assert_eq!(entries.len(), 7);
    }

    #[test]
    fn test_shelley_genesis_initial_funds() {
        let json = r#"{
            "networkMagic": 42,
            "networkId": "Testnet",
            "systemStart": "2024-01-01T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 10,
            "epochLength": 500,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            },
            "initialFunds": {
                "6000000000000000000000000000000000000000000000000000000001": 1000000000,
                "6000000000000000000000000000000000000000000000000000000002": 2000000000
            }
        }"#;

        let genesis: ShelleyGenesis = serde_json::from_str(json).unwrap();
        assert_eq!(genesis.initial_funds.0.len(), 2);

        let utxos = genesis.initial_utxos();
        assert_eq!(utxos.len(), 2);

        let total: u64 = utxos.iter().map(|e| e.lovelace).sum();
        assert_eq!(total, 3000000000);

        // Verify addresses are valid decoded bytes
        for utxo in &utxos {
            assert!(
                !utxo.address.is_empty(),
                "Address bytes should not be empty"
            );
        }
    }

    #[test]
    fn test_shelley_genesis_staking() {
        let json = r#"{
            "networkMagic": 42,
            "networkId": "Testnet",
            "systemStart": "2024-01-01T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 10,
            "epochLength": 500,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {}, "initialFunds": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            },
            "staking": {
                "pools": {
                    "00000000000000000000000000000000000000000000000000000001": {
                        "cost": 340000000,
                        "margin": 0.02,
                        "metadata": null,
                        "owners": ["00000000000000000000000000000000000000000000000000000099"],
                        "pledge": 100000000,
                        "poolId": "00000000000000000000000000000000000000000000000000000001",
                        "vrf": "62d546a35e1be66a2b06e29558ef33f4222f1c466adbb59b52d800964d4e60ec",
                        "relays": [],
                        "rewardAccount": {
                            "credential": { "keyHash": "00000000000000000000000000000000000000000000000000000099" },
                            "network": "Testnet"
                        }
                    }
                },
                "stake": {
                    "00000000000000000000000000000000000000000000000000000099": "00000000000000000000000000000000000000000000000000000001"
                }
            }
        }"#;

        let genesis: ShelleyGenesis = serde_json::from_str(json).unwrap();
        let staking = genesis.staking.as_ref().unwrap();
        assert_eq!(staking.pools.0.len(), 1);
        assert_eq!(staking.stake.0.len(), 1);

        // Verify pool fields
        let pool = &staking.pools.0[0].1;
        assert_eq!(pool.cost, 340000000);
        assert_eq!(pool.pledge, 100000000);
        assert_eq!(pool.owners.len(), 1);
    }

    #[test]
    fn test_shelley_genesis_empty_optional_fields() {
        // Verify that ShelleyGenesis parses correctly when genDelegs,
        // initialFunds, and staking are absent (mainnet/preview/preprod case)
        let json = r#"{
            "networkMagic": 2,
            "networkId": "Testnet",
            "systemStart": "2022-10-25T00:00:00Z",
            "activeSlotsCoeff": 0.05,
            "securityParam": 432,
            "epochLength": 86400,
            "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62,
            "slotsPerKESPeriod": 129600,
            "genDelegs": {}, "initialFunds": {}, "updateQuorum": 5,
            "protocolParams": {
                "extraEntropy": { "tag": "NeutralNonce" }, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
                "poolDeposit": 500000000, "eMax": 18, "nOpt": 150, "a0": 0.3,
                "rho": 0.003, "tau": 0.2, "minPoolCost": 340000000,
                "protocolVersion": { "major": 6, "minor": 0 }
            }
        }"#;

        let genesis: ShelleyGenesis = serde_json::from_str(json).unwrap();
        assert!(genesis.gen_delegs.is_empty());
        assert!(genesis.initial_funds.is_empty());
        assert!(genesis.staking.is_none());
        assert!(genesis.gen_delegs_entries().is_empty());
        assert!(genesis.initial_utxos().is_empty());
    }

    // ── Issue #545 E8/E9 tests: ShelleyGenesis::validate() ────────────────

    /// Helper: build a minimal valid ShelleyGenesis struct for testing.
    fn make_valid_shelley_genesis() -> ShelleyGenesis {
        ShelleyGenesis {
            network_magic: 2,
            network_id: "Testnet".to_string(),
            system_start: "2022-10-25T00:00:00Z".to_string(),
            active_slots_coeff: AlonzoRational::new(1, 20),
            security_param: 2160,
            epoch_length: 432000,
            slot_length: GenesisSlotLength::from_secs(1),
            max_lovelace_supply: 45_000_000_000_000_000,
            max_k_e_s_evolutions: 62,
            slots_per_k_e_s_period: 129600,
            update_quorum: 5,
            protocol_params: ShelleyGenesisProtocolParams {
                min_fee_a: 44,
                min_fee_b: 155381,
                max_block_body_size: 65536,
                max_tx_size: 16384,
                max_block_header_size: 1100,
                key_deposit: 2000000,
                pool_deposit: 500000000,
                e_max: 18,
                n_opt: 150,
                a0: AlonzoRational::new(3, 10),
                rho: AlonzoRational::new(3, 1000),
                tau: AlonzoRational::new(1, 5),
                decentralisation_param: AlonzoRational::new(1, 2),
                extra_entropy: GenesisNonce(Hash32::ZERO),
                min_pool_cost: 340000000,
                min_u_tx_o_value: 1000000,
                protocol_version: ProtocolVersion { major: 2, minor: 0 },
            },
            gen_delegs: Default::default(),
            initial_funds: Default::default(),
            staking: None,
            extra_config: None,
        }
    }

    #[test]
    fn issue_545_e8_valid_genesis_passes_validate() {
        let genesis = make_valid_shelley_genesis();
        assert!(
            genesis.validate().is_ok(),
            "Valid genesis should pass validate()"
        );
    }

    #[test]
    fn issue_545_e8_slots_per_kes_period_zero_rejected() {
        let mut genesis = make_valid_shelley_genesis();
        genesis.slots_per_k_e_s_period = 0;
        let result = genesis.validate();
        assert!(
            result.is_err(),
            "slotsPerKESPeriod=0 must be rejected, got: {result:?}"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("slotsPerKESPeriod"),
            "Error must mention slotsPerKESPeriod, got: {msg}"
        );
    }

    #[test]
    fn issue_545_e8_max_kes_evolutions_zero_rejected() {
        let mut genesis = make_valid_shelley_genesis();
        genesis.max_k_e_s_evolutions = 0;
        let result = genesis.validate();
        assert!(
            result.is_err(),
            "maxKESEvolutions=0 must be rejected, got: {result:?}"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("maxKESEvolutions"),
            "Error must mention maxKESEvolutions, got: {msg}"
        );
    }

    #[test]
    fn issue_545_e9_epoch_length_zero_rejected() {
        let mut genesis = make_valid_shelley_genesis();
        genesis.epoch_length = 0;
        let result = genesis.validate();
        assert!(
            result.is_err(),
            "epochLength=0 must be rejected, got: {result:?}"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("epochLength"),
            "Error must mention epochLength, got: {msg}"
        );
    }

    #[test]
    fn issue_545_e9_security_param_zero_rejected() {
        let mut genesis = make_valid_shelley_genesis();
        genesis.security_param = 0;
        let result = genesis.validate();
        assert!(
            result.is_err(),
            "securityParam=0 must be rejected, got: {result:?}"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("securityParam"),
            "Error must mention securityParam, got: {msg}"
        );
    }

    // ── SlotConfig anchoring tests ────────────────────────────────────────────

    /// Build a minimal ShelleyGenesis for slot_config tests.
    fn shelley_genesis_for_slot_config(system_start: &str, slot_length_s: u64) -> ShelleyGenesis {
        ShelleyGenesis {
            network_magic: 764824073,
            network_id: "Mainnet".to_string(),
            system_start: system_start.to_string(),
            active_slots_coeff: AlonzoRational::new(1, 20),
            security_param: 2160,
            epoch_length: 432000,
            slot_length: GenesisSlotLength::from_secs(slot_length_s),
            max_lovelace_supply: 45_000_000_000_000_000,
            max_k_e_s_evolutions: 62,
            slots_per_k_e_s_period: 129600,
            update_quorum: 5,
            protocol_params: ShelleyGenesisProtocolParams {
                min_fee_a: 44,
                min_fee_b: 155381,
                max_block_body_size: 65536,
                max_tx_size: 16384,
                max_block_header_size: 1100,
                key_deposit: 2000000,
                pool_deposit: 500000000,
                e_max: 18,
                n_opt: 150,
                a0: AlonzoRational::new(3, 10),
                rho: AlonzoRational::new(3, 1000),
                tau: AlonzoRational::new(1, 5),
                decentralisation_param: AlonzoRational::new(0, 1),
                extra_entropy: GenesisNonce(Hash32::ZERO),
                min_pool_cost: 340000000,
                min_u_tx_o_value: 1000000,
                protocol_version: ProtocolVersion { major: 8, minor: 0 },
            },
            gen_delegs: Default::default(),
            initial_funds: Default::default(),
            staking: None,
            extra_config: None,
        }
    }

    /// Mainnet: systemStart = "2017-09-23T21:44:51Z" (Byron network start).
    /// Shelley hard fork occurred at epoch 208, slot 4_492_800.
    /// Byron epoch size = 21_600 slots (10 * k=2160).
    /// Byron slot duration = 20_000 ms.
    ///
    /// Expected Shelley anchor:
    ///   zero_slot = 208 * 21_600 = 4_492_800
    ///   zero_time = 1_506_203_091_000 + 4_492_800 * 20_000 = 1_596_059_091_000
    ///
    /// This matches the known-correct SlotConfig::default() mainnet constants and
    /// the proof-of-correctness test in crates/dugite-uplc/tests/zz_slotcfg_probe.rs.
    #[test]
    fn slot_config_mainnet_anchors_at_shelley_start() {
        let sg = shelley_genesis_for_slot_config("2017-09-23T21:44:51Z", 1);
        // Mainnet: k=2160, epoch_size=10*k=21600, Byron slot=20s, transition epoch 208
        let shelley_transition_epoch = 208u64;
        let byron_epoch_size = 21_600u64; // 10 * k
        let byron_slot_duration_ms = 20_000u64; // 20 seconds

        let sc = sg.slot_config(
            shelley_transition_epoch,
            byron_epoch_size,
            byron_slot_duration_ms,
        );

        assert_eq!(
            sc.zero_slot, 4_492_800,
            "zero_slot must be the first Shelley slot (208 * 21600)"
        );
        assert_eq!(
            sc.zero_time, 1_596_059_091_000,
            "zero_time must be the Shelley hard-fork POSIX time in ms \
             (2020-07-29 21:44:51 UTC), not the Byron network start"
        );
        assert_eq!(sc.slot_length, 1_000, "Shelley slot length must be 1000 ms");
    }

    /// Preview testnet: shelley_transition_epoch=0, so the Shelley era starts
    /// at slot 0 and zero_time == system_start.  Byron params are irrelevant.
    #[test]
    fn slot_config_preview_zero_transition() {
        // Preview system_start = "2022-10-25T00:00:00Z" = 1666656000_000 ms
        let sg = shelley_genesis_for_slot_config("2022-10-25T00:00:00Z", 1);
        let sc = sg.slot_config(0, 0, 20_000);

        assert_eq!(
            sc.zero_slot, 0,
            "Preview: zero_slot must be 0 (instant Shelley transition)"
        );
        assert_eq!(
            sc.zero_time, 1_666_656_000_000,
            "Preview: zero_time must equal system_start ms"
        );
        assert_eq!(sc.slot_length, 1_000);
    }

    /// Preprod testnet: shelley_transition_epoch=4, byron_epoch_size=21600,
    /// byron_slot_duration_ms=20000. system_start = "2022-06-01T00:00:00Z".
    ///
    ///   zero_slot = 4 * 21600 = 86400
    ///   zero_time = 1654041600000 + 86400 * 20000 = 1654041600000 + 1728000000 = 1655769600000
    ///
    /// Cross-check: Shelley hard fork on preprod = 2022-06-21 00:00:00 UTC = 1655769600 s.
    #[test]
    fn slot_config_preprod_anchors_at_shelley_start() {
        let sg = shelley_genesis_for_slot_config("2022-06-01T00:00:00Z", 1);
        let sc = sg.slot_config(4, 21_600, 20_000);

        assert_eq!(sc.zero_slot, 86_400, "Preprod: zero_slot = 4 * 21600");
        assert_eq!(
            sc.zero_time, 1_655_769_600_000,
            "Preprod: zero_time must be 2022-06-21 00:00:00 UTC in ms"
        );
        assert_eq!(sc.slot_length, 1_000);
    }

    // ── #1046: cost models come from genesis fields / extraConfig / PPU ─────
    //
    // cardano-ledger has NO default PlutusV2. `alonzoInjectCostModels`
    // (eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Transition.hs) applies
    // `agExtraConfig.aecCostModels` and nothing else:
    //
    //   alonzoInjectCostModels cfg =
    //     case agExtraConfig $ cfg ^. tcTranslationContextL of
    //       SNothing -> id
    //       SJust aec -> overrideCostModels (aecCostModels aec)
    //
    //   overrideCostModels (Just cms) =
    //     nesEsL . curPParamsEpochStateL . ppCostModelsL
    //       %~ flip updateCostModels (CostModelsUpdate cms)
    //
    // Two properties under test: cur-only, and per-language update.

    fn alonzo_genesis_json(extra_config: Option<&str>) -> String {
        let extra = match extra_config {
            Some(e) => format!(", \"extraConfig\": {e}"),
            None => String::new(),
        };
        format!(
            r#"{{
              "lovelacePerUTxOWord": 34482,
              "executionPrices": {{ "prSteps": {{"numerator":721,"denominator":10000000}},
                                    "prMem": {{"numerator":577,"denominator":10000}} }},
              "maxTxExUnits": {{ "exUnitsMem": 10000000, "exUnitsSteps": 10000000000 }},
              "maxBlockExUnits": {{ "exUnitsMem": 50000000, "exUnitsSteps": 40000000000 }},
              "maxValueSize": 5000,
              "collateralPercentage": 150,
              "maxCollateralInputs": 3,
              "costModels": {{ "PlutusV1": {v1:?} }}
              {extra}
            }}"#,
            v1 = [1i64; PLUTUS_V1_INIT_PARAM_COUNT]
        )
    }

    /// A real-network shape (no `extraConfig`): PlutusV2 must stay ABSENT.
    /// This is the #1046 regression — dugite used to inject a hardcoded
    /// `defaultV2CostModel` here, giving it a cost model cardano-node does not
    /// have. Reachable consequence: a V2 script would EXECUTE on dugite and fail
    /// on cardano-node with `CollectErrors [NoCostModel PlutusV2]`.
    #[test]
    fn alonzo_genesis_without_extra_config_yields_no_plutus_v2() {
        let g: AlonzoGenesis = serde_json::from_str(&alonzo_genesis_json(None)).unwrap();
        assert!(
            g.extra_config.is_none(),
            "mainnet/preview/preprod alonzo-genesis has no extraConfig"
        );

        let mut params = ProtocolParameters::mainnet_defaults();
        params.cost_models.plutus_v1 = None;
        params.cost_models.plutus_v2 = None;
        params.cost_models.plutus_v3 = None;

        g.apply_to_protocol_params(&mut params);
        g.apply_extra_config_cost_models(&mut params);

        assert_eq!(params.cost_models.plutus_v1, Some(vec![1; 166]));
        assert_eq!(
            params.cost_models.plutus_v2, None,
            "no extraConfig ⇒ NO PlutusV2 cost model (#1046); cardano-ledger has \
             no default and dugite must not invent one"
        );
    }

    /// A `create-testnet-data` devnet shape: `extraConfig` supplies V1+V2, so
    /// PlutusV2 IS present — and V1 is OVERRIDDEN, since `updateCostModels` is a
    /// per-language update. This is what keeps devnet parity intact without the
    /// hardcoded default (#994's stated fear).
    #[test]
    fn alonzo_genesis_extra_config_overrides_per_language() {
        let g: AlonzoGenesis = serde_json::from_str(&alonzo_genesis_json(Some(
            r#"{ "costModels": { "PlutusV1": [10, 20, 30], "PlutusV2": [40, 50] } }"#,
        )))
        .unwrap();

        let mut params = ProtocolParameters::mainnet_defaults();
        params.cost_models.plutus_v1 = None;
        params.cost_models.plutus_v2 = None;
        params.cost_models.plutus_v3 = None;

        g.apply_to_protocol_params(&mut params);
        // Stand in for the Conway genesis contributing its V3 field before the
        // override runs — the override must not disturb it.
        params.cost_models.plutus_v3 = Some(vec![7, 8, 9]);
        g.apply_extra_config_cost_models(&mut params);

        assert_eq!(
            params.cost_models.plutus_v1,
            Some(vec![10, 20, 30]),
            "extraConfig OVERRIDES the era-translated V1"
        );
        assert_eq!(
            params.cost_models.plutus_v2,
            Some(vec![40, 50]),
            "extraConfig supplies V2 — this is where the devnet's V2 comes from"
        );
        assert_eq!(
            params.cost_models.plutus_v3,
            Some(vec![7, 8, 9]),
            "a language NOT named in extraConfig is retained (per-language update, \
             not a wholesale replacement)"
        );
    }

    /// The devnet's real generated genesis carries V2 in `extraConfig`, NOT in
    /// the top-level `costModels`. Pinning the shape, because reading only the
    /// top-level field is what made #994 conclude no genesis file supplied V2.
    #[test]
    fn devnet_style_extra_config_is_where_v2_actually_lives() {
        let g: AlonzoGenesis = serde_json::from_str(&alonzo_genesis_json(Some(
            r#"{ "costModels": { "PlutusV2": [99] } }"#,
        )))
        .unwrap();

        assert_eq!(
            g.extra_config.and_then(|e| e.cost_models.plutus_v2),
            Some(vec![99]),
            "V2 lives in extraConfig.costModels"
        );
    }

    // ── extraConfig: initial funds and staking (cardano-cli 11.7) ────────────
    //
    // cardano-ledger 95b369053fd3 `Shelley/Genesis.hs` L494-513 (`FromJSON
    // ShelleyGenesis`: `initialFunds` required, `staking` optional, `extraConfig`
    // optional) and `Shelley/Transition.hs` L497-517 (`resolveInjectionSource`):
    // absent source -> legacy; source present and legacy empty -> source; both
    // non-empty -> `InjectionConflictingSources`.

    /// A real cardano-cli 11.7.0.0 `create-testnet-data` genesis (one pool, 20
    /// delegators, 21 funded addresses): `initialFunds` and the staking data are
    /// under `extraConfig`, the legacy `initialFunds` is `{}`.
    const CLI_11_7_GENESIS: &str =
        include_str!("../tests/fixtures/cardano-cli-11.7-genesis/shelley-genesis.json");

    fn write_genesis(dir: &Path, json: &str) -> std::path::PathBuf {
        let path = dir.join("shelley-genesis.json");
        std::fs::write(&path, json).unwrap();
        path
    }

    /// The 11.0-style layout of the same genesis: the `extraConfig` data moved into
    /// the legacy `initialFunds` and `staking` fields, `extraConfig` gone.
    fn legacy_layout(json: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
        let extra = v.as_object_mut().unwrap().remove("extraConfig").unwrap();
        v["initialFunds"] = extra["initialFunds"]["data"].clone();
        v["staking"] = serde_json::json!({
            "pools": extra["stakePools"]["data"],
            "stake": extra["stakeCredentials"]["data"],
        });
        serde_json::to_string(&v).unwrap()
    }

    type Seeded = (Vec<(Vec<u8>, u64)>, Vec<String>, Vec<(String, String)>);

    fn seeded(g: &ShelleyGenesis) -> Seeded {
        let mut funds: Vec<_> = g
            .initial_utxos()
            .into_iter()
            .map(|e| (e.address, e.lovelace))
            .collect();
        funds.sort();
        let staking = g.staking.clone().unwrap_or_default();
        let mut pools: Vec<_> = staking.pools.iter().map(|(id, _)| id.to_hex()).collect();
        pools.sort();
        let mut stake: Vec<_> = staking
            .stake
            .iter()
            .map(|(cred, pool)| (cred.to_hex(), pool.to_hex()))
            .collect();
        stake.sort();
        (funds, pools, stake)
    }

    #[test]
    fn a_cardano_cli_11_7_genesis_seeds_the_same_funds_pools_and_delegations_as_the_11_0_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_genesis(dir.path(), CLI_11_7_GENESIS);
        let (g, hash) = ShelleyGenesis::load_with_hash(&path).unwrap();
        let (funds, pools, stake) = seeded(&g);
        assert_eq!(funds.len(), 21, "the 21 funded addresses");
        assert_eq!(pools.len(), 1, "the one pool");
        assert_eq!(stake.len(), 20, "the 20 delegations");
        assert!(stake.iter().all(|(_, p)| *p == pools[0]));

        // The same data in the 11.0 layout.
        let dir2 = tempfile::tempdir().unwrap();
        let legacy_json = legacy_layout(CLI_11_7_GENESIS);
        let (g2, hash2) =
            ShelleyGenesis::load_with_hash(&write_genesis(dir2.path(), &legacy_json)).unwrap();
        assert_eq!(seeded(&g2), (funds, pools, stake));

        // The hash is over the ORIGINAL file bytes, whichever layout.
        assert_eq!(
            hash,
            dugite_primitives::hash::blake2b_256(CLI_11_7_GENESIS.as_bytes())
        );
        assert_eq!(
            hash2,
            dugite_primitives::hash::blake2b_256(legacy_json.as_bytes())
        );
        assert_ne!(hash, hash2);
    }

    /// Edit the fixture's JSON.
    fn with(json: &str, edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
        edit(&mut v);
        serde_json::to_string(&v).unwrap()
    }

    #[test]
    fn extra_config_and_a_non_empty_legacy_field_are_a_conflict_not_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        // Legacy initialFunds non-empty AND extraConfig.initialFunds present.
        let json = with(CLI_11_7_GENESIS, |v| {
            v["initialFunds"] = serde_json::json!({ format!("60{}", "00".repeat(28)): 1 });
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(
            format!("{e:#}").contains("Conflicting injection sources")
                && format!("{e:#}").contains("extraConfig.initialFunds"),
            "{e:#}"
        );
        // Same for the staking fields.
        let json = with(CLI_11_7_GENESIS, |v| {
            let pool = v["extraConfig"]["stakePools"]["data"]
                .as_object()
                .unwrap()
                .clone();
            v["staking"] = serde_json::json!({ "pools": pool, "stake": {} });
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(format!("{e:#}").contains("extraConfig.stakePools"), "{e:#}");
    }

    #[test]
    fn an_absent_source_leaves_the_legacy_field_and_an_empty_legacy_field_takes_the_source() {
        let dir = tempfile::tempdir().unwrap();
        // extraConfig names only stakePools: initialFunds stays legacy.
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            let pools = v["staking"]["pools"].clone();
            v["staking"]["pools"] = serde_json::json!({});
            v["extraConfig"] = serde_json::json!({ "stakePools": { "data": pools } });
        });
        let (g, _) = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap();
        let (funds, pools, stake) = seeded(&g);
        assert_eq!((funds.len(), pools.len(), stake.len()), (21, 1, 20));
        // An empty extraConfig object changes nothing.
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            v["extraConfig"] = serde_json::json!({});
        });
        let (g, _) = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap();
        assert_eq!(seeded(&g).0.len(), 21);
    }

    #[test]
    fn a_file_source_is_read_and_hash_checked() {
        let dir = tempfile::tempdir().unwrap();
        let funds_json = serde_json::to_string(
            &serde_json::from_str::<serde_json::Value>(CLI_11_7_GENESIS).unwrap()["extraConfig"]
                ["initialFunds"]["data"],
        )
        .unwrap();
        std::fs::write(dir.path().join("funds.json"), &funds_json).unwrap();
        let hash = dugite_primitives::hash::blake2b_256(funds_json.as_bytes()).to_hex();
        let json = with(CLI_11_7_GENESIS, |v| {
            v["extraConfig"]["initialFunds"] =
                serde_json::json!({ "file": ["funds.json"], "hash": hash });
        });
        let (g, _) = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap();
        assert_eq!(g.initial_utxos().len(), 21);

        // A wrong hash is refused.
        let bad = with(&json, |v| {
            v["extraConfig"]["initialFunds"]["hash"] = serde_json::json!("00".repeat(32));
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &bad)).unwrap_err();
        assert!(format!("{e:#}").contains("Hash mismatch"), "{e:#}");
        // `file` and `data` together are refused; so is a path that leaves the directory.
        let both = with(&json, |v| {
            v["extraConfig"]["initialFunds"]["data"] = serde_json::json!({});
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &both)).unwrap_err();
        assert!(format!("{e:#}").contains("cannot specify both"), "{e:#}");
        let escape = with(&json, |v| {
            v["extraConfig"]["initialFunds"]["file"] = serde_json::json!(["..", "funds.json"]);
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &escape)).unwrap_err();
        assert!(
            format!("{e:#}").contains("invalid file path segment"),
            "{e:#}"
        );
    }

    #[test]
    fn an_empty_data_source_beside_a_non_empty_legacy_field_is_still_a_conflict() {
        // `{"data": {}}` parses to `EmbeddedInjection` of an empty map, not
        // `NoInjection` (`Genesis.hs` L833-846: `(Nothing, Just d) -> EmbeddedInjection
        // d`), so `resolveInjectionSource` (`Transition.hs` L497-517) takes the
        // `otherwise` branch and throws `InjectionConflictingSources`.
        let dir = tempfile::tempdir().unwrap();
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            v["extraConfig"] = serde_json::json!({ "initialFunds": { "data": {} } });
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(
            format!("{e:#}").contains("Both legacy and 'extraConfig.initialFunds'"),
            "{e:#}"
        );
        // Same for a staking field.
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            v["extraConfig"] = serde_json::json!({ "stakeCredentials": { "data": {} } });
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(
            format!("{e:#}").contains("Both legacy and 'extraConfig.stakeCredentials'"),
            "{e:#}"
        );
    }

    #[test]
    fn resolving_an_already_resolved_genesis_is_a_no_op() {
        // cardano-api 11.12 `resolveShelleyInitialFunds` (`LedgerState.hs` L1637-1643)
        // clears the source it folded, so a second resolution does not trip
        // `InjectionConflictingSources`.
        let dir = tempfile::tempdir().unwrap();
        let (mut g, _) =
            ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), CLI_11_7_GENESIS)).unwrap();
        let once = seeded(&g);
        g.resolve_extra_config(Some(dir.path()))
            .expect("a second resolution succeeds");
        assert_eq!(seeded(&g), once, "and changes nothing");
        assert_eq!(once.0.len(), 21);
    }

    #[test]
    fn a_delegation_to_an_unregistered_pool_is_refused() {
        // `Transition.hs` L286-299 (and L582-586 for the legacy path): `error $
        // delegationInvariantMsg ..`. Both layouts.
        let dir = tempfile::tempdir().unwrap();
        let unregistered = "ab".repeat(28);
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            let stake = v["staking"]["stake"].as_object_mut().unwrap();
            let first = stake.keys().next().unwrap().clone();
            stake[&first] = serde_json::json!(unregistered);
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(
            format!("{e:#}").contains(&format!("to an unregistered stake pool {unregistered}")),
            "{e:#}"
        );
        // A pool id that differs from the registered one only in hex case is the same pool.
        let json = with(&legacy_layout(CLI_11_7_GENESIS), |v| {
            let stake = v["staking"]["stake"].as_object_mut().unwrap();
            for p in stake.values_mut() {
                *p = serde_json::json!(p.as_str().unwrap().to_uppercase());
            }
        });
        let (g, _) = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap();
        assert_eq!(seeded(&g).2.len(), 20);
    }

    #[test]
    fn injection_is_refused_on_mainnet() {
        let dir = tempfile::tempdir().unwrap();
        let json = with(CLI_11_7_GENESIS, |v| {
            v["networkId"] = serde_json::json!("Mainnet")
        });
        let e = ShelleyGenesis::load_with_hash(&write_genesis(dir.path(), &json)).unwrap_err();
        assert!(format!("{e:#}").contains("not allowed on Mainnet"), "{e:#}");
    }
}
