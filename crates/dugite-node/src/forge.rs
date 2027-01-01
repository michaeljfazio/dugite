use anyhow::{Context, Result};
use dugite_crypto::kes::KesHotKey;
use dugite_crypto::keys::{TextEnvelope, TextEnvelopeError};
use dugite_crypto::leios::VotingKey;
use dugite_primitives::block::{
    Block, BlockHeader, DijkstraBlockCerts, EbReferencesAnnouncement, LeiosCert, OperationalCert,
    ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::Transaction;
use std::path::Path;
use tracing::{debug, warn};

/// Block producer credentials loaded from disk
pub struct BlockProducerCredentials {
    /// VRF secret key (32 bytes)
    pub vrf_skey: [u8; 32],
    /// VRF verification key (32 bytes)
    pub vrf_vkey: [u8; 32],
    /// Cold verification key (extracted from opcert)
    pub cold_vkey: Vec<u8>,
    /// KES signing key (Sum6Kes) of the current period
    pub kes_skey: KesHotKey,
    /// KES verification key (hot key from opcert)
    pub kes_vkey: Vec<u8>,
    /// Operational certificate sequence number
    pub opcert_sequence: u64,
    /// KES period from the operational certificate
    pub opcert_kes_period: u64,
    /// Operational certificate cold key signature
    pub opcert_sigma: Vec<u8>,
    /// Pool ID (hash of cold verification key)
    pub pool_id: Hash28,
    /// The keys to vote on endorser blocks with. A pool without any does not vote.
    pub voting_keys: Vec<VotingKey>,
}

/// A forging credential file is not there: cardano-api's `FileDoesNotExistError`,
/// raised when `doesFileExist` is false (cardano-api 11.12.0.0 `Error.hs`
/// L113-122). On SIGHUP this, and no other failure, disables forging.
#[derive(Debug)]
pub struct CredentialFileMissing(pub std::path::PathBuf);

impl std::fmt::Display for CredentialFileMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "file not found or not readable: {}", self.0.display())
    }
}

impl std::error::Error for CredentialFileMissing {}

/// Refuse a VRF signing key file that users other than its owner and group have any
/// permission on, and warn about one that its group has any on.
///
/// cardano-node makes this check once, at startup, before it reads the genesis files or
/// the keys, and whether or not the KES key and the certificate are given
/// (`checkVRFFilePermissions`, cardano-node 11.2.4 `Cardano/Node/Run.hs` L208 and
/// L882-901). It makes none for the KES key, and none when a SIGHUP re-reads the files
/// (`updateBlockForging`). Like `getFileStatus`, this follows a symbolic link.
///
/// Elsewhere than on Unix cardano-node looks for generic access rights among the file
/// attributes, where Windows never reports them, so there is nothing to refuse.
pub fn check_vrf_key_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .with_context(|| format!("Failed to read VRF skey: {}", path.display()))?
            .permissions()
            .mode();
        let file = path.display();
        if mode & 0o007 != 0 {
            anyhow::bail!(
                "VRF private key file at: {file} has \"other\" file permissions (mode {:04o}). \
                 Please remove all \"other\" file permissions: chmod 600 {file}",
                mode & 0o7777
            );
        }
        if mode & 0o070 != 0 {
            warn!(
                "VRF private key file at: {file} has \"group\" file permissions (mode {:04o}). \
                 Please remove all \"group\" file permissions: chmod 600 {file}",
                mode & 0o7777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// `readBlsSigningKeys` (cardano-node 12.0.1 `Protocol/Shelley.hs`): the file has one text
/// envelope, or an array of them, for a key that is being replaced beside its successor.
///
/// A file that cannot be read, for whatever reason, counts as one that is not there
/// (`CredentialsReadError`, `Run.hs` `wasFileRemovedFromScope`). As for the KES key, there is no
/// check of the file's permissions (`checkVRFFilePermissions` is for the VRF key alone).
fn read_voting_keys(path: &Path) -> Result<Vec<VotingKey>> {
    let file = path.display();
    let envelopes = TextEnvelope::several_from_file(path).map_err(|e| match e {
        TextEnvelopeError::Io { .. } => {
            anyhow::Error::new(e).context(CredentialFileMissing(path.to_path_buf()))
        }
        _ => e.into(),
    })?;
    let keys = envelopes.into_iter().enumerate().map(|(i, envelope)| {
        let read = || -> Result<VotingKey> {
            envelope.expect_type(VotingKey::ENVELOPE_TYPE)?;
            VotingKey::from_secret(&envelope.into_secret_bytes()?)
                .context("cborHex is no BLS12-381 secret key")
        };
        read().with_context(|| format!("Key {i} of the BLS signing key file {file}"))
    });
    keys.collect()
}

/// `readFileTextEnvelope`: [`CredentialFileMissing`] unless `path` is an existing
/// file (a directory, or a path that cannot be examined, is not one), then the
/// envelope.
fn read_credential_envelope(path: &Path) -> Result<TextEnvelope> {
    if !std::fs::metadata(path).is_ok_and(|m| !m.is_dir()) {
        return Err(CredentialFileMissing(path.to_path_buf()).into());
    }
    Ok(TextEnvelope::from_file(path)?)
}

impl BlockProducerCredentials {
    /// Load block producer credentials from VRF key, KES key, and operational certificate.
    ///
    /// The cold verification key is extracted from the opcert (which contains it
    /// as a second CBOR element), matching cardano-node behavior. The cold signing
    /// key is NOT needed at runtime.
    ///
    /// The files are read in cardano-node's order, VRF key, BLS keys, certificate, KES key
    /// (`readLeaderCredentialsSingleton`, `opCertKesKeyCheck`, cardano-node
    /// 12.0.1 `Protocol/Shelley.hs`): the first failure is the one reported, and
    /// a SIGHUP acts on which one it was.
    pub fn load(
        vrf_skey_path: &Path,
        kes_skey_path: &Path,
        opcert_path: &Path,
        bls_skey_path: Option<&Path>,
    ) -> Result<Self> {
        // Load VRF signing key via text envelope.
        let vrf_env = read_credential_envelope(vrf_skey_path)
            .with_context(|| format!("Failed to read VRF skey: {}", vrf_skey_path.display()))?;
        vrf_env
            .expect_type_one_of(&["VrfSigningKey_PraosVRF", "VrfSigningKey_ed25519_bip32"])
            .with_context(|| {
                format!(
                    "VRF skey file has wrong type: {} (expected VrfSigningKey_PraosVRF)",
                    vrf_env.type_
                )
            })?;
        let vrf_key_bytes = vrf_env.into_secret_bytes()?;
        // cardano-node generates 64-byte VRF secret key files: the first 32 bytes are
        // the secret seed (scalar) and the last 32 bytes are the public key.  Both 32-byte
        // (seed-only) and 64-byte (expanded) formats are accepted for compatibility with
        // keys generated by any version of cardano-cli.
        let mut vrf_skey = [0u8; 32];
        match vrf_key_bytes.len() {
            32 => vrf_skey.copy_from_slice(&vrf_key_bytes),
            64 => vrf_skey.copy_from_slice(&vrf_key_bytes[..32]),
            n => anyhow::bail!(
                "VRF secret key must be 32 or 64 bytes, got {n}; \
                 expected either a 32-byte seed or a 64-byte expanded key \
                 as generated by cardano-cli"
            ),
        }

        // Derive VRF public key from secret key
        let vrf_keypair = dugite_crypto::vrf::generate_vrf_keypair_from_secret(&vrf_skey);
        let vrf_vkey = vrf_keypair.public_key;

        let voting_keys = bls_skey_path.map(read_voting_keys).transpose()?;

        // Load operational certificate via text envelope.
        // Opcert CBOR format: ([kes_vkey, sequence, kes_period, sigma], cold_vkey)
        let opcert_env = read_credential_envelope(opcert_path)
            .with_context(|| format!("Failed to read opcert: {}", opcert_path.display()))?;
        opcert_env
            .expect_type_one_of(&["NodeOperationalCertificate", "OperationalCertificate"])
            .with_context(|| {
                format!(
                    "opcert file has wrong type: {} (expected NodeOperationalCertificate)",
                    opcert_env.type_
                )
            })?;
        let opcert_cbor = hex::decode(&opcert_env.cbor_hex)?;

        let mut decoder = minicbor::Decoder::new(&opcert_cbor);
        // Opcert CBOR from cardano-cli: array(2) [ array(4)[kes_vkey, seq, kes_period, sigma], cold_vkey ]
        // The outer array wraps the OCert (itself array(4)) and the cold verification key.
        let outer_len = decoder.array()?;
        let (kes_vkey_bytes, opcert_sequence, opcert_kes_period, opcert_sigma, cold_vkey) =
            if outer_len == Some(2) {
                // Standard cardano-cli format: array(2)[array(4)[...], cold_vkey]
                let inner_len = decoder.array()?;
                if inner_len != Some(4) {
                    anyhow::bail!("Expected inner OCert array(4), got array({:?})", inner_len,);
                }
                let kes_vkey = decoder.bytes()?.to_vec();
                let seq = decoder.u64()?;
                let kes_period = decoder.u64()?;
                let sigma = decoder.bytes()?.to_vec();
                let cold = decoder.bytes()?.to_vec();
                (kes_vkey, seq, kes_period, sigma, cold)
            } else {
                // Legacy flat format: array(4 or 5) [kes_vkey, seq, kes_period, sigma, ?cold_vkey]
                let kes_vkey = decoder.bytes()?.to_vec();
                let seq = decoder.u64()?;
                let kes_period = decoder.u64()?;
                let sigma = decoder.bytes()?.to_vec();
                let cold = if outer_len == Some(5) {
                    decoder.bytes()?.to_vec()
                } else {
                    // No cold_vkey in opcert; load from cold.vkey in same directory.
                    let opcert_dir = opcert_path.parent().unwrap_or(Path::new("."));
                    let cold_vkey_path = opcert_dir.join("cold.vkey");
                    let cold_env = TextEnvelope::from_file(&cold_vkey_path).with_context(|| {
                        format!(
                            "Opcert has no cold_vkey; failed to load {}",
                            cold_vkey_path.display()
                        )
                    })?;
                    cold_env.raw_cbor_bytes()?
                };
                (kes_vkey, seq, kes_period, sigma, cold)
            };

        if cold_vkey.len() != 32 {
            anyhow::bail!(
                "Cold verification key must be 32 bytes, got {}",
                cold_vkey.len(),
            );
        }

        // Load KES signing key via text envelope.
        let kes_env = read_credential_envelope(kes_skey_path)
            .with_context(|| format!("Failed to read KES skey: {}", kes_skey_path.display()))?;
        kes_env
            .expect_type("KesSigningKey_ed25519_kes_2^6")
            .with_context(|| {
                format!(
                    "KES skey file has wrong type: {} (expected KesSigningKey_ed25519_kes_2^6)",
                    kes_env.type_
                )
            })?;
        let raw_kes_bytes = kes_env.into_secret_bytes()?;

        // cardano-cli / cardano-node text envelope files store only the raw
        // 608-byte key material (Sum6Kes::SIZE) without the 4-byte period
        // counter that the upstream KES crate appends at runtime: the key of period 0.
        // The node moves it forward to the current period.
        //
        // If the file already contains 612 bytes (e.g. a key file written by a
        // previous Dugite session that persisted the buffer) we accept it as-is.
        let kes_skey = KesHotKey::from_key_file(&raw_kes_bytes).map_err(|_| {
            anyhow::anyhow!(
                "KES secret key must be {} bytes (raw key material) or {} bytes \
                 (key material + period counter), got {}. \
                 Expected a key file generated by cardano-cli or cardano-node.",
                dugite_crypto::kes::KES_SECRET_KEY_SIZE,
                dugite_crypto::kes::KES_SECRET_KEY_BUFFER_SIZE,
                raw_kes_bytes.len(),
            )
        })?;

        // cardano-node 11.2.3 `Cardano.Node.Protocol.Shelley.opCertKesKeyCheck`
        // (cardano-node/src/Cardano/Node/Protocol/Shelley.hs L210-227): the KES
        // key handed to the node must be the one the certificate names, else
        // the node refuses to start:
        //
        //   let opCertSpecifiedKesKeyhash = verificationKeyHash $ getHotKey opCert
        //       suppliedKesKeyHash = verificationKeyHash $ getVerificationKey kesSKey
        //   if suppliedKesKeyHash /= opCertSpecifiedKesKeyhash
        //   then left $ MismatchedKesKey (unFile kesFile) (unFile certFile)
        //
        //   -- same file, `prettyError`:
        //   prettyError (MismatchedKesKey kesFp certFp) =
        //        "The KES key provided at: " <> pshow kesFp
        //     <> " does not match the KES key specified in the operational "
        //     <> "certificate at: " <> pshow certFp
        //
        // That is the ONLY check cardano-node makes on the certificate when it
        // loads the forging credentials (`readLeaderCredentialsSingleton`; the
        // bulk-credentials path makes none). It neither verifies the cold-key
        // signature over the certificate (`cardano-keys` 11.0.0.0
        // `Cardano.Keys.OperationalCertificate`: the `FromCBOR` instance only
        // decodes) nor looks at the KES period: that is judged at forge time
        // by consensus (`praosCheckCanForge`, ouroboros-consensus-protocol
        // 5.4.0.1 `Protocol/Praos.hs` L697-717, `PraosCannotForgeKeyNotUsableYet`;
        // `HotKey.evolve` per slot). The root verification key of a Sum6Kes key
        // is the same at every evolution, so the period stored in the key file
        // does not matter here.
        let supplied_kes_vkey = kes_skey.public_key().map_err(|e| {
            anyhow::anyhow!(
                "KES signing key at {} cannot be read: {e}",
                kes_skey_path.display()
            )
        })?;
        if supplied_kes_vkey.as_slice() != kes_vkey_bytes.as_slice() {
            anyhow::bail!(
                "The KES key provided at: {:?} does not match the KES key specified in the \
                 operational certificate at: {:?}",
                kes_skey_path.display().to_string(),
                opcert_path.display().to_string(),
            );
        }

        // Pool ID = blake2b-224 of the cold verification key
        let pool_id = dugite_primitives::hash::blake2b_224(&cold_vkey);

        Ok(BlockProducerCredentials {
            vrf_skey,
            vrf_vkey,
            cold_vkey,
            kes_skey,
            kes_vkey: kes_vkey_bytes,
            opcert_sequence,
            opcert_kes_period,
            opcert_sigma,
            pool_id,
            voting_keys: voting_keys.unwrap_or_default(),
        })
    }
}

/// Build CBOR byte string representation of `data`.
///
/// Wraps `data` in the smallest valid CBOR byte string header.
/// Used by tests to construct synthetic key envelopes.
#[cfg(test)]
fn wrap_cbor(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 3);
    match data.len() {
        0..=23 => out.push(0x40 | data.len() as u8),
        24..=255 => {
            out.push(0x58);
            out.push(data.len() as u8);
        }
        256..=65535 => {
            out.push(0x59);
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        }
        n => {
            out.push(0x5a);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(data);
    out
}

/// Configuration for the block producer
pub struct BlockProducerConfig {
    /// Protocol version to stamp on forged blocks
    pub protocol_version: ProtocolVersion,
    /// The lowest protocol version that the header may name
    /// (`LedgerState::oldest_header_major_after_tick`). A block that names less is not signed.
    pub oldest_header_major: u64,
    /// `maxBlockBodySize` of the ledger ticked to the slot. A larger block is not signed.
    pub max_block_body_size: u64,
    /// Current era for the forged block
    pub era: Era,
    /// Slots per KES period (from genesis config)
    pub slots_per_kes_period: u64,
    /// Maximum number of KES key evolutions permitted for one operational
    /// certificate (genesis `maxKESEvolutions`), i.e. the policy bound
    /// `[opcert_kes_period, opcert_kes_period + max_kes_evolutions)`.
    ///
    /// This is a GENESIS-SOURCED policy value, not the Sum6Kes structural
    /// depth (`dugite_crypto::kes` supports exactly 62 evolutions regardless
    /// of genesis — see `dugite-crypto/src/kes.rs`). Real networks can and do
    /// configure a smaller policy bound than the structural ceiling (e.g. a
    /// short-KES devnet overlay with `maxKESEvolutions=10`), and this field
    /// must reflect whatever the chain's genesis actually declares so the
    /// forge-side bound matches `dugite_consensus::praos::validate_kes_period`
    /// exactly (issue #1054).
    pub max_kes_evolutions: u64,
}

impl Default for BlockProducerConfig {
    fn default() -> Self {
        BlockProducerConfig {
            // The forging path uses NodeConfig::node_protocol_version().
            protocol_version: ProtocolVersion {
                major: 11,
                minor: 0,
            },
            oldest_header_major: 0,
            max_block_body_size: 90112,
            era: Era::Conway,
            slots_per_kes_period: 129600,
            // Matches the checked-in devnet genesis default AND the Sum6Kes
            // structural ceiling, so tests/defaults that don't care about a
            // custom policy bound keep working unchanged. Production forging
            // always overrides this from `self.consensus.max_kes_evolutions`
            // (genesis-sourced) — see `node/mod.rs`.
            max_kes_evolutions: 62,
        }
    }
}

/// Forge a new block from mempool transactions.
///
/// Returns the constructed block and its CBOR encoding.
/// The block header is signed with the KES secret key at the appropriate period.
pub fn forge_block(
    creds: &BlockProducerCredentials,
    config: &BlockProducerConfig,
    slot: SlotNo,
    block_number: BlockNo,
    prev_hash: Hash32,
    epoch_nonce: &Hash32,
    transactions: Vec<Transaction>,
) -> Result<(Block, Vec<u8>)> {
    forge_announcing_block(
        creds,
        config,
        slot,
        block_number,
        prev_hash,
        epoch_nonce,
        transactions,
        None,
        None,
    )
}

/// [`forge_block`], and the block has this certificate of the endorser block that the one before
/// it announced, and announces this one itself. Only a Dijkstra block can. With a certificate it
/// has no transactions: those of the endorser block take their place.
#[allow(clippy::too_many_arguments)]
pub fn forge_announcing_block(
    creds: &BlockProducerCredentials,
    config: &BlockProducerConfig,
    slot: SlotNo,
    block_number: BlockNo,
    prev_hash: Hash32,
    epoch_nonce: &Hash32,
    transactions: Vec<Transaction>,
    certificate: Option<LeiosCert>,
    announcement: Option<EbReferencesAnnouncement>,
) -> Result<(Block, Vec<u8>)> {
    if (announcement.is_some() || certificate.is_some()) && config.era < Era::Dijkstra {
        anyhow::bail!(
            "a block of {:?} announces and certifies no endorser block",
            config.era
        );
    }
    if certificate.is_some() && !transactions.is_empty() {
        anyhow::bail!("a block that certifies an endorser block has no transactions of its own");
    }
    if config.protocol_version.major < config.oldest_header_major {
        anyhow::bail!(
            "this release supports protocol version {} and the chain is at {}: every node would \
             refuse the block, so it is not signed. Upgrade dugite",
            config.protocol_version.major,
            config.oldest_header_major
        );
    }

    // Generate VRF proof for this slot
    let vrf_seed = dugite_consensus::slot_leader::vrf_input(epoch_nonce, slot);
    let (vrf_proof, vrf_output) =
        dugite_crypto::vrf::generate_vrf_proof(&creds.vrf_skey, &vrf_seed)
            .map_err(|e| anyhow::anyhow!("VRF proof generation failed: {e}"))?;

    // cardano-node makes no Peras certificate (`fbPerasCert = Nothing`, ouroboros-consensus 12.0.1
    // `NodeKernel/Forge.hs`). The body of a Dijkstra block is hashed and measured as one piece.
    let certifies = certificate.is_some();
    let dijkstra = (config.era == Era::Dijkstra).then(|| DijkstraBlockCerts {
        leios: certificate,
        ..DijkstraBlockCerts::default()
    });
    let (body_hash, body_size) = match &dijkstra {
        Some(certs) => {
            let body = dugite_serialization::encode_dijkstra_block_body(&transactions, certs);
            (blake2b_256(&body), body.len() as u64)
        }
        None => (
            dugite_serialization::compute_block_body_hash(&transactions),
            compute_body_size(&transactions),
        ),
    };
    // The selection leaves room for the framing of the block, so this never happens. If it did,
    // every node would refuse the block, and its signature would have used up the slot.
    if body_size > config.max_block_body_size {
        anyhow::bail!(
            "the block body has {body_size} bytes, more than maxBlockBodySize {} ({} transactions): \
             not signed",
            config.max_block_body_size,
            transactions.len()
        );
    }

    // Compute the nonce VRF contribution stamped on the header for Praos
    // (Babbage/Conway/Dijkstra). On the wire this field carries:
    //
    //     eta = blake2b_256("N" || vrf_output_bytes)
    //
    // This matches the legacy decoder's `HeaderBody::nonce_vrf_output()` for Babbage+
    // (which performs the same single Blake2b over the "N"-prefixed raw VRF
    // output), so any node decoding our forged block reads back the same eta
    // we produced here.
    //
    // Haskell's `vrfNonceValue` (Praos/VRF.hs) is a *double* Blake2b:
    //   Nonce(Blake2b_256(Blake2b_256("N" || vrf_output_bytes)))
    //
    // The first hash happens HERE at forge time and is what we serialise into
    // the block. The second hash happens later when the block is applied:
    // `dugite_ledger::eras::common::compute_shelley_nonce` does
    // `eta_hash = blake2b_256(header.nonce_vrf_output)` before mixing the
    // result into the evolving nonce — so the on-chain evolving-nonce update
    // ends up incorporating the same `Blake2b_256(Blake2b_256(...))` value
    // that Haskell's `vrfNonceValue` produces. Do NOT remove either hash.
    let nonce_vrf_output = {
        let mut tagged = Vec::with_capacity(1 + vrf_output.len());
        tagged.push(b'N');
        tagged.extend_from_slice(&vrf_output);
        blake2b_256(&tagged).to_vec()
    };

    // Build the block header
    let header = BlockHeader {
        header_hash: Hash32::ZERO, // Will be set after encoding
        prev_hash,
        issuer_vkey: creds.cold_vkey.clone(),
        vrf_vkey: creds.vrf_vkey.to_vec(),
        vrf_result: VrfOutput {
            output: vrf_output.to_vec(),
            proof: vrf_proof.to_vec(),
        },
        block_number,
        slot,
        epoch_nonce: *epoch_nonce,
        body_size,
        body_hash,
        operational_cert: OperationalCert {
            hot_vkey: creds.kes_vkey.clone(),
            sequence_number: creds.opcert_sequence,
            kes_period: creds.opcert_kes_period,
            sigma: creds.opcert_sigma.clone(),
        },
        protocol_version: config.protocol_version,
        kes_signature: vec![], // Set after signing below
        nonce_vrf_output,
        nonce_vrf_proof: vec![], // Praos blocks have single VRF, no separate nonce proof
        header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
        leios: None,
    };
    // Dijkstra's header also says whether the body has a Leios certificate, and which endorser
    // block is announced, if any.
    let header = match &dijkstra {
        Some(_) => dugite_serialization::into_dijkstra_header(header, certifies, announcement),
        None => header,
    };

    // Encode the header body for KES signing: the same function the verifier re-encodes with
    // (`serialize' (pvMajor ..) headerBody`), so signer and verifier cannot drift apart.
    let header_body_cbor = dugite_serialization::encode_header_body_for_kes(&header);

    // KES signing: evolve key to the correct period and sign the header body
    let current_slot_kes_period = slot.0 / config.slots_per_kes_period;
    let kes_period_offset = current_slot_kes_period.saturating_sub(creds.opcert_kes_period);

    // Validate KES period offset is within the genesis-configured policy bound
    // (`config.max_kes_evolutions`), NOT the Sum6Kes structural ceiling of 62.
    // Using >= to match consensus validation at praos.rs
    // (`validate_kes_period`), which also uses >= against the same
    // genesis-sourced `max_kes_evolutions` — the forge side and the receive
    // side must reject at the identical boundary or a block forged here could
    // be one dugite (and Haskell) would reject (issue #1054).
    if kes_period_offset >= config.max_kes_evolutions {
        anyhow::bail!(
            "KES key expired: current period {} - opcert period {} = offset {} > max {}. \
             Rotate your KES key and issue a new operational certificate.",
            current_slot_kes_period,
            creds.opcert_kes_period,
            kes_period_offset,
            config.max_kes_evolutions
        );
    }

    // The offset is below `max_kes_evolutions`; a value that does not fit is no period.
    let kes_signature = creds
        .kes_skey
        .sign(
            u32::try_from(kes_period_offset).unwrap_or(u32::MAX),
            &header_body_cbor,
        )
        .map_err(|e| anyhow::anyhow!("KES signing failed: {e}"))?;
    debug!(
        kes_period = kes_period_offset,
        slot_kes_period = current_slot_kes_period,
        opcert_kes_period = creds.opcert_kes_period,
        "KES signature produced"
    );

    // Compute the canonical block header hash from the FULL header CBOR
    // (header_body + KES signature), NOT just the header body.
    //
    // The Cardano block hash is blake2b_256 of the serialized Header struct,
    // which is a 2-element CBOR array: [header_body_cbor, kes_signature].
    // Using header_body_cbor alone produces a wrong hash that peers cannot
    // verify, causing block rejection and wrong prev_hash in subsequent blocks.
    // Dijkstra's covers the same two without the CBOR around them, so the era decides.
    let full_header_cbor = dugite_serialization::encode_block_header(&header, &kes_signature);
    let header_hash = dugite_serialization::header_hash(config.era, &full_header_cbor)
        .context("the forged header does not have the form of its era: not signed")?;

    // Build the final block with correct header hash
    let mut block = Block {
        header,
        transactions,
        era: config.era,
        raw_cbor: None,
        // dugite never forges a Byron (OBFT) block — forging is Praos/Conway+
        // only.
        byron: None,
        dijkstra: dijkstra.map(Box::new),
    };
    block.header.header_hash = header_hash;
    block.header.kes_signature = kes_signature.clone();

    // Encode the full block
    let block_cbor = dugite_serialization::encode_block(&block, &kes_signature);
    block.raw_cbor = Some(block_cbor.clone());

    debug!(
        slot = slot.0,
        block_number = block_number.0,
        tx_count = block.transactions.len(),
        body_size = body_size,
        header_hash = %header_hash,
        "Block forged"
    );

    Ok((block, block_cbor))
}

/// Compute approximate body size from transactions
/// Compute the block body size matching Haskell's `bbodySz` field.
///
/// The body size is the total byte count of the 4 segregated components:
///   CBOR_array(tx_bodies) + CBOR_array(witness_sets) + CBOR_map(aux_data) + CBOR_array(invalid_indices)
///
/// This must match the structure used by `compute_block_body_hash` and `encode_block`.
fn compute_body_size(transactions: &[Transaction]) -> u64 {
    use dugite_serialization::encode::{
        encode_aux_data_segment, encode_invalid_indices_segment, encode_tx_bodies_segment,
        encode_witness_sets_segment,
    };

    // All four segments are sized via the SAME shared encoders that
    // encode_block/compute_block_body_hash write to the wire, so the declared
    // body_size can never diverge from the emitted bytes.
    //
    // Both classes of framing bug this has produced came from a hand-rolled
    // duplicate here: #932 (definite-length aux map header over-declared by 1
    // byte above 255 aux entries) and #938 (definite-length tx_bodies /
    // witness_sets / invalid_indices array headers, where Haskell's
    // `encodeFoldableEncoder` switches to indefinite above 23 transactions).
    (encode_tx_bodies_segment(transactions).len()
        + encode_witness_sets_segment(transactions).len()
        + encode_aux_data_segment(transactions).len()
        + encode_invalid_indices_segment(transactions).len()) as u64
}

/// Check if we are the slot leader for a given slot.
///
/// Uses exact rational arithmetic for both sigma (pool_stake/total_stake)
/// and f (f_num/f_den) to avoid f64 precision loss at decision boundaries.
pub fn check_slot_leadership(
    creds: &BlockProducerCredentials,
    slot: SlotNo,
    epoch_nonce: &Hash32,
    pool_stake: u64,
    total_active_stake: u128,
    active_slot_coeff_rational: (u64, u64),
) -> bool {
    if total_active_stake == 0 || pool_stake == 0 {
        return false;
    }
    let vrf_seed = dugite_consensus::slot_leader::vrf_input(epoch_nonce, slot);
    let (f_num, f_den) = active_slot_coeff_rational;
    match dugite_crypto::vrf::generate_vrf_proof(&creds.vrf_skey, &vrf_seed) {
        Ok((_proof, output)) => dugite_consensus::slot_leader::is_slot_leader_rational(
            &output,
            pool_stake,
            total_active_stake,
            f_num,
            f_den,
        ),
        Err(e) => {
            debug!("VRF proof failed for slot {}: {e}", slot.0);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::transaction::TransactionBody;
    use std::collections::BTreeMap;

    fn make_test_credentials() -> BlockProducerCredentials {
        let vrf_kp = dugite_crypto::vrf::generate_vrf_keypair();
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key();
        let cold_vkey = cold_vk.to_bytes().to_vec();

        // Generate a KES key pair for testing
        let seed = [42u8; 32];
        let (kes_sk, kes_pk) = dugite_crypto::kes::kes_keygen(&seed).unwrap();

        BlockProducerCredentials {
            vrf_skey: *vrf_kp.secret_key(),
            vrf_vkey: vrf_kp.public_key,
            cold_vkey: cold_vkey.clone(),
            kes_skey: KesHotKey::new(kes_sk),
            kes_vkey: kes_pk.to_vec(),
            opcert_sequence: 0,
            opcert_kes_period: 0,
            opcert_sigma: vec![0u8; 64],
            pool_id: dugite_primitives::hash::blake2b_224(&cold_vkey),
            voting_keys: Vec::new(),
        }
    }

    /// Same as `make_test_credentials` but with a caller-supplied VRF seed
    /// so the resulting credentials are bit-for-bit reproducible. Use in
    /// any test whose pass/fail criterion depends on a specific VRF
    /// output (e.g. slot-leader Bernoulli sampling).
    fn make_deterministic_test_credentials(vrf_seed: [u8; 32]) -> BlockProducerCredentials {
        let vrf_kp = dugite_crypto::vrf::generate_vrf_keypair_from_secret(&vrf_seed);
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key();
        let cold_vkey = cold_vk.to_bytes().to_vec();

        let seed = [42u8; 32];
        let (kes_sk, kes_pk) = dugite_crypto::kes::kes_keygen(&seed).unwrap();

        BlockProducerCredentials {
            vrf_skey: *vrf_kp.secret_key(),
            vrf_vkey: vrf_kp.public_key,
            cold_vkey: cold_vkey.clone(),
            kes_skey: KesHotKey::new(kes_sk),
            kes_vkey: kes_pk.to_vec(),
            opcert_sequence: 0,
            opcert_kes_period: 0,
            opcert_sigma: vec![0u8; 64],
            pool_id: dugite_primitives::hash::blake2b_224(&cold_vkey),
            voting_keys: Vec::new(),
        }
    }

    #[test]
    fn test_forge_empty_block() {
        let creds = make_test_credentials();
        let config = BlockProducerConfig::default();
        let epoch_nonce = Hash32::from_bytes([42u8; 32]);

        let (block, cbor) = forge_block(
            &creds,
            &config,
            SlotNo(1000),
            BlockNo(100),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        )
        .expect("forge_block should succeed");

        assert_eq!(block.transactions.len(), 0);
        assert_eq!(block.header.slot, SlotNo(1000));
        assert_eq!(block.header.block_number, BlockNo(100));
        assert_ne!(block.header.header_hash, Hash32::ZERO);
        assert!(!cbor.is_empty());
    }

    #[test]
    fn test_forge_block_with_transactions() {
        let creds = make_test_credentials();
        let config = BlockProducerConfig::default();
        let epoch_nonce = Hash32::from_bytes([42u8; 32]);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![dugite_primitives::transaction::TransactionInput {
                    transaction_id: Hash32::ZERO,
                    index: 0,
                }],
                outputs: vec![dugite_primitives::transaction::TransactionOutput {
                    address: dugite_primitives::address::Address::Enterprise(
                        dugite_primitives::address::EnterpriseAddress {
                            network: dugite_primitives::network::NetworkId::Mainnet,
                            payment: dugite_primitives::credentials::Credential::VerificationKey(
                                Hash28::from_bytes([0u8; 28]),
                            ),
                        },
                    ),
                    value: dugite_primitives::value::Value::lovelace(1_000_000),
                    datum: dugite_primitives::transaction::OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: dugite_primitives::value::Lovelace(200_000),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: dugite_primitives::transaction::TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };

        let (block, _cbor) = forge_block(
            &creds,
            &config,
            SlotNo(2000),
            BlockNo(200),
            Hash32::ZERO,
            &epoch_nonce,
            vec![tx],
        )
        .expect("forge_block should succeed");

        assert_eq!(block.transactions.len(), 1);
        assert!(block.header.body_size > 0);

        // As large as a body may be, it is signed; one byte larger, it is not.
        let forge_with_limit = |max_block_body_size| {
            let config = BlockProducerConfig {
                max_block_body_size,
                ..Default::default()
            };
            forge_block(
                &creds,
                &config,
                SlotNo(2000),
                BlockNo(200),
                Hash32::ZERO,
                &epoch_nonce,
                block.transactions.clone(),
            )
        };
        let size = block.header.body_size;
        assert!(forge_with_limit(size).is_ok());
        let refused = forge_with_limit(size - 1).unwrap_err().to_string();
        assert!(refused.contains("maxBlockBodySize"), "{refused}");
    }

    #[test]
    fn test_check_slot_leadership() {
        // Use a deterministic VRF key + nonce so the bounds we assert below
        // hold for every CI run. The previous version called
        // `generate_vrf_keypair()` which seeds from the OS CSPRNG; with
        // f = 0.05 over 100 slots the probability of zero wins is
        // (0.95)^100 ≈ 0.6%, flaking on ~1-in-170 runs. Switching to a
        // fixed seed + a 500-slot horizon drives the flake probability
        // below 10^-11 while keeping the test's intent intact.
        let creds = make_deterministic_test_credentials([13u8; 32]);
        let epoch_nonce = Hash32::from_bytes([42u8; 32]);

        // With 100% stake (pool=1000, total=1000), expected wins ≈ 500 * 0.05 = 25.
        // f = 1/20 = 0.05
        let mut leader_count = 0;
        for i in 0..500 {
            if check_slot_leadership(&creds, SlotNo(i), &epoch_nonce, 1000, 1000, (1, 20)) {
                leader_count += 1;
            }
        }

        // With f=0.05 and 100% stake, expect ~25 leader slots out of 500.
        // The bounds are generous (the chance of escaping them under a
        // genuine implementation regression is still tiny).
        assert!(
            leader_count > 0,
            "Should win some slots with 100% stake (got {leader_count})"
        );
        assert!(
            leader_count < 250,
            "Should not win too many slots with f=0.05 (got {leader_count})"
        );
    }

    #[test]
    fn test_check_slot_leadership_zero_stake() {
        let creds = make_test_credentials();
        let epoch_nonce = Hash32::from_bytes([42u8; 32]);

        for i in 0..100 {
            assert!(
                !check_slot_leadership(&creds, SlotNo(i), &epoch_nonce, 0, 1000, (1, 20)),
                "Zero stake should never be leader"
            );
        }
    }

    // ─── VRF key loading tests ────────────────────────────────────────────────

    /// Build a minimal JSON text-envelope with cborHex set to the CBOR encoding
    /// of `raw_key_bytes`.  This is the format produced by cardano-cli.
    fn make_vrf_skey_json(raw_key_bytes: &[u8]) -> (tempfile::NamedTempFile, String) {
        use std::io::Write;
        let cbor = wrap_cbor(raw_key_bytes);
        let cbor_hex = hex::encode(&cbor);
        let json = format!(
            r#"{{"type":"VrfSigningKey_PraosVRF","description":"VRF Signing Key","cborHex":"{cbor_hex}"}}"#
        );
        let mut f = tempfile::NamedTempFile::new().expect("tempfile");
        f.write_all(json.as_bytes()).expect("write");
        (f, cbor_hex)
    }

    /// Made by cardano-cli 12.0.1 `node key-gen-BLS`, for a test network that is gone.
    const BLS_KEY: &str = r#"{
        "type": "BlsSigningKey_bls12-381-BLS-Signature-Minimal-Signature-Size",
        "description": "BLS12-381 signing key",
        "cborHex": "58201253a4e9b63bc5b221d4da3bae52acefed15e9a16ac7dfe5fbe6b603e461868b"
    }"#;
    /// Blake2b-256 of the public key in the .vkey file that it wrote with it.
    const BLS_KEY_HASH: &str = "28a0d5d924f4243eabd3c56b393db4f14c80344b1fc53d38e043ebdaf1b3af56";

    fn voting_keys(content: &[u8]) -> anyhow::Result<Vec<VotingKey>> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        read_voting_keys(file.path())
    }

    /// `readBlsSigningKeys`: one envelope, or an array of any length, in its order.
    #[test]
    fn a_bls_key_file_has_one_key_or_an_array() {
        let hashes = |content: &str| -> Vec<String> {
            let keys = voting_keys(content.as_bytes()).expect("the file is good");
            let hash = |key: &VotingKey| dugite_crypto::leios::hash_public_key(key.public_key());
            keys.iter().map(|key| hash(key).to_hex()).collect()
        };
        let other = BLS_KEY.replace("58201253", "58200253");
        assert_eq!(hashes(BLS_KEY), [BLS_KEY_HASH]);
        let two = hashes(&format!(" [{other}, {BLS_KEY}]"));
        assert_eq!(two[1], BLS_KEY_HASH);
        assert_ne!(two[0], BLS_KEY_HASH);
        assert!(hashes("[]").is_empty());
    }

    /// One bad key refuses the file, and neither the error nor `Debug` shows any part of a key.
    #[test]
    fn a_bad_bls_key_file_is_refused_without_showing_it() {
        let secret = &BLS_KEY[BLS_KEY.find("5820").unwrap()..][..68];
        let zero = "0".repeat(64);
        let too_large = "f".repeat(64);
        let bad = [
            BLS_KEY.replace("BlsSigningKey", "VrfSigningKey"),
            BLS_KEY.replace("8b\"", "\""),
            BLS_KEY.replace("8b\"", "8\""),
            BLS_KEY.replace("8b\"", "8b00\""),
            BLS_KEY.replace(&secret[4..], &zero),
            BLS_KEY.replace(&secret[4..], &too_large),
            BLS_KEY.replace("\"cborHex\"", "\"cbor\""),
            BLS_KEY.replace("\"cborHex\": \"", "\"cborHex\": 1"),
            format!("[{BLS_KEY}, null]"),
            format!("[{BLS_KEY}"),
            format!("\"{secret}\""),
            String::new(),
        ];
        for content in bad {
            let error = voting_keys(content.as_bytes()).expect_err(&content);
            assert!(error.downcast_ref::<CredentialFileMissing>().is_none());
            let shown = format!("{error:#} {error:?}");
            assert!(!shown.contains(&secret[4..12]), "{shown}");
        }
        voting_keys(&[0xff, 0xfe]).expect_err("not UTF-8");
        let key = voting_keys(BLS_KEY.as_bytes()).unwrap().remove(0);
        assert_eq!(format!("{key:?}"), format!("VotingKey({BLS_KEY_HASH})"));
    }

    /// Build a minimal KES skey JSON envelope containing `raw_key_bytes`.
    fn make_kes_skey_json(raw_key_bytes: &[u8]) -> tempfile::NamedTempFile {
        use std::io::Write;
        let cbor = wrap_cbor(raw_key_bytes);
        let cbor_hex = hex::encode(&cbor);
        let json = format!(
            r#"{{"type":"KesSigningKey_ed25519_kes_2^6","description":"KES Signing Key","cborHex":"{cbor_hex}"}}"#
        );
        let mut f = tempfile::NamedTempFile::new().expect("tempfile");
        f.write_all(json.as_bytes()).expect("write");
        f
    }

    /// Build a minimal opcert JSON envelope in the standard cardano-cli format:
    /// array(2) [ array(4)[kes_vkey(32), seq(u64), kes_period(u64), sigma(64)], cold_vkey(32) ]
    fn make_opcert_json(kes_vkey: &[u8; 32], cold_vkey: &[u8; 32]) -> tempfile::NamedTempFile {
        use std::io::Write;
        // Encode outer array(2) [ array(4)[...], cold_vkey_bstr ]
        // Header bytes: 0x82=array(2), 0x84=array(4), 0x58 0xNN=bstr(NN bytes), 0x00=uint(0)
        let mut cbor = vec![
            0x82u8, // array(2)
            0x84u8, // array(4)
            0x58, 32, // bstr(32) — kes_vkey
        ];
        cbor.extend_from_slice(kes_vkey);
        cbor.extend_from_slice(&[
            0x00, // seq = 0
            0x00, // kes_period = 0
            0x58, 64, // bstr(64) — sigma
        ]);
        cbor.extend_from_slice(&[0u8; 64]);
        cbor.extend_from_slice(&[0x58, 32]); // bstr(32) — cold_vkey
        cbor.extend_from_slice(cold_vkey);

        let cbor_hex = hex::encode(&cbor);
        let json = format!(
            r#"{{"type":"NodeOperationalCertificate","description":"Operational Certificate","cborHex":"{cbor_hex}"}}"#
        );
        let mut f = tempfile::NamedTempFile::new().expect("tempfile");
        f.write_all(json.as_bytes()).expect("write");
        f
    }

    /// Helper: load credentials from temp files and return the vrf_skey bytes.
    fn load_vrf_skey_from_raw(raw_vrf: &[u8]) -> anyhow::Result<[u8; 32]> {
        // Generate a real KES key pair for the skey file
        let seed = [0xABu8; 32];
        let (kes_sk_bytes, kes_pk_bytes) = dugite_crypto::kes::kes_keygen(&seed).unwrap();

        // Cold key (Ed25519)
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key().to_bytes();

        // KES vkey is always 32 bytes (the public key half of Sum6Kes)
        let kes_vkey: [u8; 32] = kes_pk_bytes[..32].try_into().unwrap();

        let (vrf_file, _) = make_vrf_skey_json(raw_vrf);
        let kes_file = make_kes_skey_json(&kes_sk_bytes);
        let opcert_file = make_opcert_json(&kes_vkey, &cold_vk);

        let creds = BlockProducerCredentials::load(
            vrf_file.path(),
            kes_file.path(),
            opcert_file.path(),
            None,
        )?;
        Ok(creds.vrf_skey)
    }

    /// cardano-cli pre-8.x VRF key files contain exactly 32 bytes (the secret seed).
    #[test]
    fn test_load_vrf_skey_32_bytes() {
        let kp = dugite_crypto::vrf::generate_vrf_keypair();
        let loaded = load_vrf_skey_from_raw(kp.secret_key())
            .expect("32-byte VRF key must load successfully");
        assert_eq!(
            loaded,
            *kp.secret_key(),
            "loaded secret key should equal the original seed"
        );
    }

    /// cardano-node / cardano-cli 8.x+ VRF key files contain 64 bytes:
    /// bytes[0..32] = secret seed, bytes[32..64] = public key.
    /// We must accept this format and use only the first 32 bytes as the seed.
    #[test]
    fn test_load_vrf_skey_64_bytes() {
        let kp = dugite_crypto::vrf::generate_vrf_keypair();
        // Construct the 64-byte expanded key as cardano-node writes it
        let mut expanded = [0u8; 64];
        expanded[..32].copy_from_slice(kp.secret_key());
        expanded[32..].copy_from_slice(&kp.public_key);

        let loaded =
            load_vrf_skey_from_raw(&expanded).expect("64-byte VRF key must load successfully");
        assert_eq!(
            loaded,
            *kp.secret_key(),
            "loaded secret seed should equal the first 32 bytes of the 64-byte key"
        );
    }

    /// The VRF proof produced from a 64-byte-encoded key must be identical
    /// to the proof produced from the 32-byte-only key, since both encode
    /// the same secret seed.
    #[test]
    fn test_vrf_proof_same_from_32_or_64_byte_key() {
        let kp = dugite_crypto::vrf::generate_vrf_keypair();
        let mut expanded = [0u8; 64];
        expanded[..32].copy_from_slice(kp.secret_key());
        expanded[32..].copy_from_slice(&kp.public_key);

        let seed_32 = load_vrf_skey_from_raw(kp.secret_key()).unwrap();
        let seed_64 = load_vrf_skey_from_raw(&expanded).unwrap();
        assert_eq!(
            seed_32, seed_64,
            "seed extracted from 32-byte and 64-byte key must be identical"
        );

        // Both seeds must produce the same VRF proof for the same input
        let input = [0x42u8; 32];
        let (proof_32, output_32) =
            dugite_crypto::vrf::generate_vrf_proof(&seed_32, &input).unwrap();
        let (proof_64, output_64) =
            dugite_crypto::vrf::generate_vrf_proof(&seed_64, &input).unwrap();
        assert_eq!(proof_32, proof_64, "VRF proofs must be identical");
        assert_eq!(output_32, output_64, "VRF outputs must be identical");
    }

    /// An invalid key length (e.g., 48 bytes) must return a clear error.
    #[test]
    fn test_load_vrf_skey_invalid_length() {
        let result = load_vrf_skey_from_raw(&[0u8; 48]);
        assert!(
            result.is_err(),
            "48-byte VRF key must be rejected as invalid"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("48"),
            "error message must include the actual length (got: {err})"
        );
    }

    fn dijkstra_config() -> BlockProducerConfig {
        BlockProducerConfig {
            protocol_version: ProtocolVersion {
                major: 12,
                minor: 0,
            },
            oldest_header_major: 12,
            era: Era::Dijkstra,
            ..Default::default()
        }
    }

    fn forge(config: &BlockProducerConfig, txs: Vec<Transaction>) -> Result<(Block, Vec<u8>)> {
        let nonce = Hash32::from_bytes([42u8; 32]);
        let prev = Hash32::from_bytes([7u8; 32]);
        let creds = make_test_credentials();
        forge_block(
            &creds,
            config,
            SlotNo(1000),
            BlockNo(100),
            prev,
            &nonce,
            txs,
        )
    }

    /// The transactions of blocks that cardano-node 12.0.1 forged on preview, forged again: the
    /// body is the same to the byte, and so are its hash and its size in the header.
    #[test]
    fn a_dijkstra_block_has_the_body_that_cardano_node_makes_of_its_transactions() {
        let dir = format!(
            "{}/../dugite-serialization/tests/fixtures/dijkstra",
            env!("CARGO_MANIFEST_DIR")
        );
        let mut transactions = 0;
        for name in ["131760054", "131770082"] {
            let real = std::fs::read(format!("{dir}/dijkstra_{name}.cbor")).unwrap();
            let span = dugite_serialization::split_block(&real[2..])
                .unwrap()
                .body_span;
            let body = &real[2..][span];
            let decoded = dugite_serialization::decode_block(&real).unwrap();
            let (header, txs) = (decoded.header, decoded.transactions);
            transactions += txs.len();
            let (block, cbor) = forge(&dijkstra_config(), txs).unwrap();

            let parts = dugite_serialization::split_block(&cbor[2..]).unwrap();
            assert_eq!(cbor[..2], [0x82, 8]);
            assert!(cbor[2..][parts.body_span] == body[..], "{name}");
            assert_eq!(parts.header.body_hash, header.body_hash, "{name}");
            assert_eq!(parts.header.body_size, header.body_size, "{name}");
            assert_eq!(parts.header.header_hash, block.header.header_hash);
            assert_eq!(parts.certs, Default::default());
            // The nonce is not in the block: the decoder leaves it out.
            let mut decoded = dugite_serialization::decode_block(&cbor).unwrap().header;
            decoded.epoch_nonce = block.header.epoch_nonce;
            assert_eq!(decoded, block.header, "{name}");
        }
        assert!(transactions > 0, "control");
    }

    #[test]
    fn a_dijkstra_header_certifies_and_announces_nothing_and_is_signed_whole() {
        let (block, cbor) = forge(&dijkstra_config(), vec![]).unwrap();
        let header = dugite_serialization::decode_block(&cbor).unwrap().header;
        let leios = header.leios.as_ref().unwrap();
        assert!(!leios.contains_leios_cert);
        assert_eq!(leios.eb_announcement, None);
        assert_eq!(header.protocol_version.major, 12);
        dugite_crypto::kes::kes_verify_bytes(
            header
                .operational_cert
                .hot_vkey
                .as_slice()
                .try_into()
                .unwrap(),
            0,
            &header.kes_signature,
            &leios.body_cbor,
        )
        .unwrap();
        assert_eq!(
            block.dijkstra.as_deref(),
            Some(&DijkstraBlockCerts::default())
        );
    }

    #[test]
    fn a_dijkstra_body_over_the_limit_is_not_signed() {
        let (block, _) = forge(&dijkstra_config(), vec![]).unwrap();
        let limit = |max_block_body_size| BlockProducerConfig {
            max_block_body_size,
            ..dijkstra_config()
        };
        assert!(forge(&limit(block.header.body_size), vec![]).is_ok());
        assert!(forge(&limit(block.header.body_size - 1), vec![]).is_err());
    }

    #[test]
    fn a_block_that_names_less_than_the_version_of_the_chain_is_not_signed() {
        let config = BlockProducerConfig {
            oldest_header_major: 13,
            ..dijkstra_config()
        };
        let error = forge(&config, vec![]).unwrap_err().to_string();
        assert!(error.contains("supports protocol version 12"), "{error}");
        assert!(error.contains("the chain is at 13"), "{error}");
    }

    #[test]
    fn test_header_hash_deterministic() {
        let creds = make_test_credentials();
        let config = BlockProducerConfig::default();
        let epoch_nonce = Hash32::from_bytes([42u8; 32]);

        let (block1, _) = forge_block(
            &creds,
            &config,
            SlotNo(1000),
            BlockNo(100),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        )
        .unwrap();

        let (block2, _) = forge_block(
            &creds,
            &config,
            SlotNo(1000),
            BlockNo(100),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        )
        .unwrap();

        assert_eq!(block1.header.header_hash, block2.header.header_hash);
    }

    // ─── KES key loading tests ────────────────────────────────────────────────

    /// Helper: load credentials from a raw KES key slice.
    ///
    /// Returns the loaded `BlockProducerCredentials` so callers can inspect
    /// the full credential state (not just vrf_skey as in the VRF helpers above).
    fn load_creds_with_kes(raw_kes: &[u8]) -> anyhow::Result<BlockProducerCredentials> {
        let vrf_kp = dugite_crypto::vrf::generate_vrf_keypair();
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key().to_bytes();

        // The opcert must name the KES key it is loaded with (cardano-node's
        // `MismatchedKesKey` check), so derive the hot key from `raw_kes`
        // as the loader will see it: 608 bytes get a zero period counter.
        let mut kes_sk_612 = raw_kes.to_vec();
        if kes_sk_612.len() == dugite_crypto::kes::KES_SECRET_KEY_SIZE {
            kes_sk_612.extend_from_slice(&[0u8; 4]);
        }
        let kes_vkey: [u8; 32] =
            dugite_crypto::kes::kes_sk_to_pk(&kes_sk_612).unwrap_or([0x11u8; 32]);

        let (vrf_file, _) = make_vrf_skey_json(vrf_kp.secret_key());
        let kes_file = make_kes_skey_json(raw_kes);
        let opcert_file = make_opcert_json(&kes_vkey, &cold_vk);

        BlockProducerCredentials::load(vrf_file.path(), kes_file.path(), opcert_file.path(), None)
    }

    /// The loaded KES key signs what `key` (612 bytes) signs.
    fn assert_signs_as(creds: &BlockProducerCredentials, key: &[u8]) {
        let (expected, period) = dugite_crypto::kes::kes_sign_bytes(key, b"message").unwrap();
        assert_eq!(creds.kes_skey.sign(period, b"message").unwrap(), expected);
    }

    /// cardano-cli writes 608 bytes of raw KES key material to the text envelope.
    /// Loading such a file must succeed and produce a 612-byte internal buffer
    /// with the period counter initialised to zero.
    #[test]
    fn test_load_kes_skey_608_bytes_appends_period_counter() {
        let seed = [0x22u8; 32];
        let (kes_sk_612, _) = dugite_crypto::kes::kes_keygen(&seed).unwrap();
        assert_eq!(
            kes_sk_612.len(),
            dugite_crypto::kes::KES_SECRET_KEY_BUFFER_SIZE
        );

        // Simulate the text-envelope format: strip the 4-byte period counter.
        let kes_sk_608 = &kes_sk_612[..dugite_crypto::kes::KES_SECRET_KEY_SIZE];
        assert_eq!(kes_sk_608.len(), 608);

        let creds =
            load_creds_with_kes(kes_sk_608).expect("608-byte KES key must load successfully");

        // A period can only be read off a buffer of 612 bytes. The counter that the
        // loader appended must be zero (period 0).
        assert_eq!(
            creds.kes_skey.period(),
            Some(0),
            "initial KES period must be 0 after loading from text envelope"
        );
        assert_signs_as(&creds, &kes_sk_612);
    }

    /// A key file that already has 612 bytes (e.g. written by a prior Dugite
    /// session) must be accepted as-is without modification.
    #[test]
    fn test_load_kes_skey_612_bytes_accepted_as_is() {
        let seed = [0x33u8; 32];
        let (kes_sk_612, _) = dugite_crypto::kes::kes_keygen(&seed).unwrap();
        let (kes_sk_612, _) = dugite_crypto::kes::kes_update(&kes_sk_612).unwrap();

        let creds =
            load_creds_with_kes(&kes_sk_612).expect("612-byte KES key must load successfully");

        // The counter in the file counts: this one is at period 1.
        assert_eq!(creds.kes_skey.period(), Some(1));
        assert_signs_as(&creds, &kes_sk_612);
    }

    /// An invalid KES key size must return a descriptive error.
    #[test]
    fn test_load_kes_skey_invalid_size_errors() {
        let bad_sizes: &[usize] = &[0, 32, 100, 607, 609, 611, 613, 1024];
        for &sz in bad_sizes {
            let dummy = vec![0u8; sz];
            let result = load_creds_with_kes(&dummy);
            assert!(
                result.is_err(),
                "KES key of size {sz} bytes must be rejected"
            );
            // anyhow::Error is always Debug; extract via .err()
            let err = result.err().unwrap().to_string();
            assert!(
                err.contains(&sz.to_string()),
                "error for size {sz} must mention the actual size (got: {err})"
            );
        }
    }

    /// End-to-end: load a cardano-cli-style 608-byte KES key and successfully
    /// forge a block (the forge path must evolve the key to the correct period
    /// without "Invalid kes key size" failures).
    #[test]
    fn test_forge_block_with_608_byte_kes_key() {
        let vrf_kp = dugite_crypto::vrf::generate_vrf_keypair();
        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vkey = cold_sk.verification_key().to_bytes().to_vec();

        // Generate a fresh KES keypair and strip the period counter to simulate
        // the text-envelope format written by cardano-cli.
        let seed = [0x44u8; 32];
        let (kes_sk_612, kes_pk_bytes) = dugite_crypto::kes::kes_keygen(&seed).unwrap();
        let kes_sk_608 = kes_sk_612[..dugite_crypto::kes::KES_SECRET_KEY_SIZE].to_vec();

        let kes_vkey: [u8; 32] = kes_pk_bytes[..32].try_into().unwrap();

        // Build temp files
        let (vrf_file, _) = make_vrf_skey_json(vrf_kp.secret_key());
        let kes_file = make_kes_skey_json(&kes_sk_608);
        let opcert_file = make_opcert_json(&kes_vkey, cold_vkey.as_slice().try_into().unwrap());

        let creds = BlockProducerCredentials::load(
            vrf_file.path(),
            kes_file.path(),
            opcert_file.path(),
            None,
        )
        .expect("credentials must load from 608-byte KES key");

        let config = BlockProducerConfig::default();
        let epoch_nonce = Hash32::from_bytes([0x55u8; 32]);

        // This must NOT panic with "Invalid kes key size: expected 612, got 608"
        let result = forge_block(
            &creds,
            &config,
            SlotNo(500),
            BlockNo(1),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        );
        assert!(
            result.is_ok(),
            "forge_block must succeed with a 608-byte (cardano-cli) KES key file: {:?}",
            result.err()
        );
    }

    // ─── Issue #1054: forge-side KES bound must be genesis-configured ────────
    //
    // forge_block() previously bounded the KES period offset against a
    // hardcoded `MAX_KES_EVOLUTIONS: u64 = 62` (the Sum6Kes STRUCTURAL
    // ceiling), instead of `config.max_kes_evolutions` (the GENESIS policy
    // bound). Under any genesis with `maxKESEvolutions < 62` — e.g. a
    // short-KES devnet overlay with `maxKESEvolutions=10` — the forge path
    // would keep signing blocks for 52 periods past the point cardano-node
    // poisons its KES key and stops forging entirely.

    /// forge_block must reject once the offset reaches the CONFIGURED
    /// `max_kes_evolutions` (10), even though that offset (15) is
    /// comfortably below the old hardcoded structural ceiling of 62 — i.e.
    /// it must no longer "wait for 62".
    #[test]
    fn test_forge_block_rejects_past_configured_max_not_structural_62() {
        let creds = make_test_credentials(); // opcert_kes_period = 0
        let config = BlockProducerConfig {
            slots_per_kes_period: 100,
            max_kes_evolutions: 10,
            ..BlockProducerConfig::default()
        };
        let epoch_nonce = Hash32::from_bytes([0x07u8; 32]);

        // current_slot_kes_period = 1500 / 100 = 15: >= configured max (10)
        // and < the structural ceiling (62).
        let result = forge_block(
            &creds,
            &config,
            SlotNo(1500),
            BlockNo(1),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        );
        assert!(
            result.is_err(),
            "forge_block must bail at offset 15 once max_kes_evolutions=10 is \
             configured, even though 15 < the Sum6Kes structural ceiling of 62"
        );
        let err = result.err().unwrap().to_string();
        assert!(
            err.contains("KES key expired"),
            "error must be the KES-expired diagnostic (got: {err})"
        );
        assert!(
            err.contains("max 10"),
            "error must report the ACTUAL configured limit (10), not the old \
             hardcoded 62 (got: {err})"
        );
    }

    /// Boundary: offset == max-1 must still be forgeable; offset == max must
    /// bail. Same `>=` comparison as
    /// `dugite_consensus::praos::validate_kes_period` — the forge side and
    /// the receive side must reject at the identical boundary.
    #[test]
    fn test_forge_block_kes_evolution_boundary_at_configured_max() {
        let creds = make_test_credentials(); // opcert_kes_period = 0
        let config = BlockProducerConfig {
            slots_per_kes_period: 100,
            max_kes_evolutions: 10,
            ..BlockProducerConfig::default()
        };
        let epoch_nonce = Hash32::from_bytes([0x09u8; 32]);

        // offset = 9 (== max - 1) — must succeed.
        let ok_result = forge_block(
            &creds,
            &config,
            SlotNo(900),
            BlockNo(1),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        );
        assert!(
            ok_result.is_ok(),
            "offset 9 (max_kes_evolutions - 1) must still be forgeable: {:?}",
            ok_result.err()
        );

        // offset = 10 (== max) — must bail.
        let bail_result = forge_block(
            &creds,
            &config,
            SlotNo(1000),
            BlockNo(2),
            Hash32::ZERO,
            &epoch_nonce,
            vec![],
        );
        assert!(
            bail_result.is_err(),
            "offset 10 (== max_kes_evolutions) must be rejected as KES-expired"
        );
        let err = bail_result.err().unwrap().to_string();
        assert!(
            err.contains("KES key expired"),
            "error must be the KES-expired diagnostic (got: {err})"
        );
    }

    /// `BlockProducerConfig::default()` must keep `max_kes_evolutions = 62`
    /// so callers that don't care about a custom genesis policy bound (most
    /// existing tests) are unaffected by this field's addition.
    #[test]
    fn test_default_block_producer_config_max_kes_evolutions_is_62() {
        let config = BlockProducerConfig::default();
        assert_eq!(
            config.max_kes_evolutions, 62,
            "default max_kes_evolutions must match the checked-in devnet \
             genesis default and the Sum6Kes structural ceiling"
        );
    }
}
