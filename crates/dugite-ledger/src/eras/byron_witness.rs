//! Byron-era transaction witness verification.
//!
//! cardano-ledger `cardano-ledger-byron-1.3.0.0` (rev
//! `30a3e666b84f9d056f464b3a00c56ab0c5bccacd`, the revision the CHaP package
//! that cardano-node 11.2.x resolves to), `eras/byron/ledger/impl/src/Cardano/Chain/`:
//!
//! * `UTxO/Validation.hs` L379-L394 `updateUTxOTxWitness`:
//!
//!   ```haskell
//!   whenTxValidation $ do
//!     addresses <- mapM (`UTxO.lookupAddress` utxo) (NE.toList $ txInputs tx)
//!       `wrapError` UTxOValidationUTxOError
//!     mapM_ (uncurry $ validateWitness pmi sigData) (zip addresses (V.toList witness))
//!       `wrapError` UTxOValidationTxValidationError
//!     validateTxAux env utxo ta `wrapError` UTxOValidationTxValidationError
//!   ```
//!
//! * `UTxO/Validation.hs` L297-L323 `validateWitness`: a `VKWitness vk sig`
//!   needs `verifySignatureDecoded pmi SignTx vk sigData sig`
//!   (`TxValidationWitnessWrongSignature`) and then
//!   `checkVerKeyAddress vk addr` (`TxValidationWitnessWrongKey`); a
//!   `RedeemWitness vk sig` the same with `SignRedeemTx` and
//!   `checkRedeemAddress`.
//! * `UTxO/TxWitness.hs` L136-L140 `recoverSigData`: the signed datum is the
//!   CBOR encoding of the tx hash, a 32-byte bytestring (`58 20 <hash>`), with
//!   the hash taken over the ORIGINAL tx bytes:
//!
//!   ```haskell
//!   recoverSigData :: ATxAux ByteString -> Annotated TxSigData ByteString
//!   recoverSigData atx = Annotated sigData (serialize' sigData)
//!    where
//!     sigData = TxSigData . hashDecoded . aTaTx $ atx
//!   ```
//!
//!   `hashDecoded` hashes the annotation of `aTaTx`, the bytes of the `Tx`
//!   (`[inputs, outputs, attributes]`) alone, not the `TxAux` and not the
//!   witnesses. That is `Transaction::raw_body_cbor`, which the Byron decoder
//!   fills with exactly that range. `Transaction::hash` is NOT used: it is the
//!   transaction id (`UTxO/UTxO.hs` L176-L188 `txId = serializeCborHash` of the
//!   decoded `Tx`), which is the hash of a re-encoding and can differ from the
//!   hash of the original bytes when an output address is not canonical.
//! * `Crypto/Signing/Tag.hs` L71-L75 (cardano-ledger `eras/byron/crypto`):
//!   `SignTx -> "\x01" <> network`, `SignRedeemTx -> "\x02" <> network`, where
//!   `network` is the CBOR encoding of the protocol magic id.
//! * `Common/Address.hs` L305-L321 `checkAddrSpendingData`: the address root
//!   must equal `blake2b_224(sha3_256(cbor (addrType, spendingData,
//!   attributes)))` AND the address type must be the witness's type.
//!
//! The witness is checked ONLY by the `zip` above: the witness vector is
//! paired with the inputs positionally, and `zip` truncates, so a witness
//! vector shorter than the input list leaves the trailing inputs unchecked and
//! extra witnesses are ignored. There is no length check anywhere in
//! `ATxAux`'s decoder (`UTxO/TxAux.hs` L108-L115) or in `validateTxAux`. This
//! module reproduces that exactly; being stricter than cardano-node would
//! reject real chain history.

use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
use dugite_primitives::address::Address;
use dugite_primitives::hash::blake2b_224;
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};
use sha3::{Digest, Sha3_256};

use super::byron::{network_magic_cbor, ByronError};

/// One decoded `TxInWitness` (`UTxO/TxWitness.hs` L63-L68).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByronInWitness {
    /// `VKWitness`: a 64-byte extended public key (32-byte Ed25519 key plus a
    /// 32-byte chain code) and a 64-byte signature.
    Vk { xpub: [u8; 64], sig: [u8; 64] },
    /// `RedeemWitness`: a 32-byte Ed25519 key and a 64-byte signature.
    Redeem { key: [u8; 32], sig: [u8; 64] },
}

fn dec_err(msg: impl Into<String>) -> ByronError {
    ByronError::WitnessDecode(msg.into())
}

/// Decode the witness vector of one `TxAux`, from its original bytes.
///
/// `UTxO/TxWitness.hs` L118-L128: each witness is `array(2)`
/// `[tag, #6.24(bytes(cbor [key, sig]))]` with tag 0 (VK) or 2 (redeem), read
/// by `decodeKnownCborDataItem`; any other tag, arity or key/signature length
/// is a decode failure, which makes the whole block undecodable upstream. The
/// vector is a `Vector TxInWitness` (`TxWitness.hs` L60), decoded by
/// `decodeVector` = `decodeContainerSkelWithReplicate decodeListLen ..`
/// (`cardano-ledger-binary` `Decoding/Decoder.hs` L1084-L1090), which reads a
/// DEFINITE-length list only: an indefinite one is a decode failure.
pub fn decode_byron_witnesses(raw: &[u8]) -> Result<Vec<ByronInWitness>, ByronError> {
    let mut d = minicbor::Decoder::new(raw);
    let len = d.array().map_err(|e| dec_err(format!("vector: {e}")))?;
    let Some(n) = len else {
        return Err(dec_err("indefinite-length witness vector"));
    };
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(decode_one(&mut d)?);
    }
    if d.position() != raw.len() {
        return Err(dec_err("trailing bytes after the witness vector"));
    }
    Ok(out)
}

fn decode_one(d: &mut minicbor::Decoder<'_>) -> Result<ByronInWitness, ByronError> {
    let n = d.array().map_err(|e| dec_err(format!("witness: {e}")))?;
    let tag = d.u8().map_err(|e| dec_err(format!("witness tag: {e}")))?;
    if n != Some(2) {
        return Err(dec_err("witness: expected array(2)"));
    }
    let t = d.tag().map_err(|e| dec_err(format!("witness body: {e}")))?;
    if t.as_u64() != 24 {
        return Err(dec_err("witness body: expected tag 24"));
    }
    let inner = d
        .bytes()
        .map_err(|e| dec_err(format!("witness body: {e}")))?;
    let mut i = minicbor::Decoder::new(inner);
    if i.array().map_err(|e| dec_err(format!("pair: {e}")))? != Some(2) {
        return Err(dec_err("witness pair: expected array(2)"));
    }
    // A verification key is read by `decodeBytesCanonical`
    // (`Signing/VerificationKey.hs` L96-L97): a 64-byte string must carry the
    // minimal `58 40` head.
    if tag == 0 && inner.get(i.position()..i.position() + 2) != Some(&[0x58, 0x40][..]) {
        return Err(dec_err("verification key: non-canonical bytestring head"));
    }
    let key = i.bytes().map_err(|e| dec_err(format!("key: {e}")))?;
    let sig = i.bytes().map_err(|e| dec_err(format!("sig: {e}")))?;
    if i.position() != inner.len() {
        return Err(dec_err("witness pair: trailing bytes"));
    }
    let sig: [u8; 64] = sig
        .try_into()
        .map_err(|_| dec_err("signature is not 64 bytes"))?;
    match tag {
        0 => Ok(ByronInWitness::Vk {
            xpub: key
                .try_into()
                .map_err(|_| dec_err("verification key is not 64 bytes"))?,
            sig,
        }),
        2 => Ok(ByronInWitness::Redeem {
            key: key
                .try_into()
                .map_err(|_| dec_err("redeem key is not 32 bytes"))?,
            sig,
        }),
        other => Err(dec_err(format!("unknown witness tag {other}"))),
    }
}

/// Minimal CBOR head for `major` (0-7) and argument `n`.
fn cbor_head(major: u8, n: u64) -> Vec<u8> {
    let m = major << 5;
    match n {
        0..=23 => vec![m | n as u8],
        24..=0xff => vec![m | 24, n as u8],
        0x100..=0xffff => [&[m | 25][..], &(n as u16).to_be_bytes()].concat(),
        0x1_0000..=0xffff_ffff => [&[m | 26][..], &(n as u32).to_be_bytes()].concat(),
        _ => [&[m | 27][..], &n.to_be_bytes()].concat(),
    }
}

/// The attributes as upstream HASHES them: the re-encoding of the decoded
/// `Attributes AddrAttributes`, not the wire bytes.
///
/// `Common/Address.hs` L255-L265 hashes `Address' (addrType, spendingData,
/// attributes)`, i.e. `encCBOR` of the attributes value held in the decoded
/// `Address` (`Common/AddrAttributes.hs` L89-L119, `Common/Attributes.hs`
/// L192-L211 `encCBORAttributes`): `encCBOR` of a `Map Word8 LBS.ByteString`
/// holding key 1 (the HD derivation path, `serialize` of its bytes) when
/// present, key 2 (the testnet magic, `serialize` of the `Word32`) when not
/// main/stage, and every other key as it was read. A `Map` encodes as a
/// definite map, minimal heads, ascending keys; every value is a byte string
/// with a minimal head. The decoder is laxer (`decodeMapLen`, `decodeWord8`,
/// `decodeBytes` accept wide heads; the nested values of keys 1 and 2 are
/// decoded canonically, so their bytes are already what `serialize` yields),
/// so an address whose wire attributes use a wide head hashes as its minimal
/// form. `None` for attributes that do not decode as such a map (upstream: the
/// address, hence the block, does not decode).
fn canonical_attributes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut d = minicbor::Decoder::new(raw);
    let n = d.map().ok()??;
    let mut out = cbor_head(5, n);
    let mut prev: Option<u8> = None;
    for _ in 0..n {
        let k = d.u8().ok()?;
        if prev.is_some_and(|p| p >= k) {
            return None;
        }
        prev = Some(k);
        let v = d.bytes().ok()?;
        out.extend(cbor_head(0, k as u64));
        out.extend(cbor_head(2, v.len() as u64));
        out.extend_from_slice(v);
    }
    (d.position() == raw.len()).then_some(out)
}

/// `blake2b_224(sha3_256(cbor (addrType, spendingData, attributes)))`
/// (`Common/Address.hs` L255-L265, `makeAddress`).
///
/// `spending_data` and `attributes` are already CBOR (the attributes in the
/// form [`canonical_attributes`] returns); the address type is a
/// canonical `Word8`.
fn address_root(addr_type: u8, spending_data: &[u8], attributes: &[u8]) -> [u8; 28] {
    let mut spec = Vec::with_capacity(2 + spending_data.len() + attributes.len());
    spec.push(0x83);
    spec.push(addr_type);
    spec.extend_from_slice(spending_data);
    spec.extend_from_slice(attributes);
    let sha: [u8; 32] = Sha3_256::digest(&spec).into();
    *blake2b_224(&sha).as_bytes()
}

/// `checkAddrSpendingData` for a verification key (`Common/Address.hs` L316-L317).
fn vk_matches_address(xpub: &[u8; 64], addr: &ByronAddressPayload) -> bool {
    // AddrSpendingData VerKeyASD: array(2) [0, bytes(64)]
    let mut asd = Vec::with_capacity(4 + 64);
    asd.extend_from_slice(&[0x82, 0x00, 0x58, 0x40]);
    asd.extend_from_slice(xpub);
    addr.addr_type == ByronAddrType::PubKey
        && canonical_attributes(&addr.attributes)
            .is_some_and(|attrs| addr.root == address_root(0, &asd, &attrs))
}

/// `checkAddrSpendingData` for a redeem key (`Common/Address.hs` L320-L321).
fn redeem_matches_address(key: &[u8; 32], addr: &ByronAddressPayload) -> bool {
    // AddrSpendingData RedeemASD: array(2) [2, bytes(32)]
    let mut asd = Vec::with_capacity(4 + 32);
    asd.extend_from_slice(&[0x82, 0x02, 0x58, 0x20]);
    asd.extend_from_slice(key);
    addr.addr_type == ByronAddrType::Redeem
        && canonical_attributes(&addr.attributes)
            .is_some_and(|attrs| addr.root == address_root(2, &asd, &attrs))
}

/// The bytes a witness signs: `signTag <> serialize' txHash`
/// (`Tag.hs` L71-L75 and `TxWitness.hs` L136-L140).
fn signed_message(tag: u8, magic_cbor: &[u8], tx_hash: &[u8; 32]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(1 + magic_cbor.len() + 2 + 32);
    msg.push(tag);
    msg.extend_from_slice(magic_cbor);
    msg.extend_from_slice(&[0x58, 0x20]);
    msg.extend_from_slice(tx_hash);
    msg
}

/// Verify the witnesses of one Byron transaction, as `updateUTxOTxWitness`
/// does (`validate all`, not `apply only`).
///
/// `lookup_utxo` resolves each input to its output: an unresolvable input is
/// `ByronError::InputNotFound` before any witness is looked at, as upstream's
/// `mapM lookupAddress` runs over ALL inputs first. A transaction without
/// captured witness bytes (`raw_witness_cbor == None`: only an in-memory
/// transaction, never one decoded from a block) has no witnesses, exactly an
/// empty vector upstream.
pub fn verify_byron_tx_witnesses<F>(
    tx: &Transaction,
    mut lookup_utxo: F,
    protocol_magic: u64,
) -> Result<(), ByronError>
where
    F: FnMut(&TransactionInput) -> Option<TransactionOutput>,
{
    let witnesses = match tx.raw_witness_cbor.as_deref() {
        Some(raw) => decode_byron_witnesses(raw)?,
        None => Vec::new(),
    };

    let mut outputs = Vec::with_capacity(tx.body.inputs.len());
    for input in &tx.body.inputs {
        let out = lookup_utxo(input).ok_or_else(|| {
            ByronError::InputNotFound(format!("{}#{}", input.transaction_id.to_hex(), input.index))
        })?;
        outputs.push(out);
    }

    // The hash of the ORIGINAL `Tx` bytes (`hashDecoded atx`), never
    // `tx.hash` (the tx id). Witnesses without the bytes they sign cannot be
    // checked: refuse rather than fall back to the id.
    let sig_hash: [u8; 32] = if outputs.is_empty() || witnesses.is_empty() {
        [0u8; 32]
    } else {
        match tx.raw_body_cbor.as_deref() {
            Some(raw) => *dugite_primitives::hash::blake2b_256(raw).as_bytes(),
            None => {
                return Err(dec_err(
                    "a Byron transaction with witnesses carries no original tx bytes",
                ))
            }
        }
    };

    let magic_cbor = network_magic_cbor(protocol_magic);
    // `zip`: truncates to the shorter of the two, as upstream.
    for (index, (out, witness)) in outputs.iter().zip(witnesses.iter()).enumerate() {
        let (tag, signature_ok) = match witness {
            ByronInWitness::Vk { xpub, sig } => (
                0x01u8,
                dugite_crypto::byron::verify_xsig(
                    xpub,
                    &signed_message(0x01, &magic_cbor, &sig_hash),
                    sig,
                ),
            ),
            ByronInWitness::Redeem { key, sig } => {
                // `verifyRedeemSigDecoded` is plain Ed25519 over the same
                // donna code as `CC.verify`; `verify_xsig` reads only the
                // first 32 bytes of its key argument.
                let mut padded = [0u8; 64];
                padded[..32].copy_from_slice(key);
                (
                    0x02u8,
                    dugite_crypto::byron::verify_xsig(
                        &padded,
                        &signed_message(0x02, &magic_cbor, &sig_hash),
                        sig,
                    ),
                )
            }
        };
        if !signature_ok {
            return Err(ByronError::WitnessWrongSignature {
                input_index: index,
                sign_tag: tag,
            });
        }
        let key_ok = match &out.address {
            Address::Byron(b) => match ByronAddressPayload::from_wire_bytes(&b.payload) {
                Ok(addr) => match witness {
                    ByronInWitness::Vk { xpub, .. } => vk_matches_address(xpub, &addr),
                    ByronInWitness::Redeem { key, .. } => redeem_matches_address(key, &addr),
                },
                Err(_) => false,
            },
            _ => false,
        };
        if !key_ok {
            return Err(ByronError::WitnessWrongKey { input_index: index });
        }
    }
    Ok(())
}
