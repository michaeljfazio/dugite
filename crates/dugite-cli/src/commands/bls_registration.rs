//! `dijkstra stake-pool bls-registration-certificate offline`.
//!
//! cardano-cli 11.7.0.0 `EraBased/StakePool/Run.hs`
//! `runStakePoolBlsRegistrationCertificateCmd` (L157-196): read the
//! certificate file as a Dijkstra `Certificate`, require a pool registration
//! (`L.getRegPoolTxCert`, else `StakePoolCmdNotRegistrationCertificateError`),
//! replace only `sppBlsKey` with `toLedgerBlsKey blsSkey`, print the pool id
//! and the old/new BLS keys to stderr (warning when the key is unchanged),
//! and write the result as a `"Certificate"` text envelope described
//! `"Stake Pool Registration Certificate"`.
//!
//! `toLedgerBlsKey` (cardano-api 11.12.0.0, `Cardano/Api/Key/Internal/
//! Leios.hs` L25-30) pairs the derived verification key with
//! `createPossessionProofDSIGN minSigPoPDST sk`. In cardano-crypto-class
//! 2.6.0.0 (`DSIGN/BLS12381/Internal.hs` L129-130, L543-546) that is a
//! minimal-signature-size BLS signature (G1, 48 bytes) over the compressed
//! verification key (G2, 96 bytes) under the DST
//! `BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_`, with no augmentation.
//!
//! The certificate is re-encoded with the Dijkstra (protocol version 12)
//! pool-parameter encoding: the BLS key follows the VRF key hash, and the
//! array grows to 11 elements (cardano-ledger 95b369053fd3,
//! `libs/cardano-ledger-core/src/Cardano/Ledger/State/StakePool.hs`
//! `withStakePoolParamsFlatEncoding`).

use anyhow::{anyhow, bail, Result};
use std::path::Path;

use super::cert_view::{
    decode_pool_registration, read_certificate_envelope, view_certificate, CertEra,
};

/// Text envelope type cardano-cli writes for a BLS signing key.
pub const BLS_SKEY_TYPE: &str = "BlsSigningKey_bls12-381-BLS-Signature-Mininimal-Signature-Size";

/// `minSigPoPDST`.
const POP_DST: &[u8] = b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";

/// `(compressed verification key, proof of possession)` for a 32-byte
/// big-endian BLS12-381 scalar.
pub fn bls_key_from_secret(sk_bytes: &[u8]) -> Result<([u8; 96], [u8; 48])> {
    let sk = blst::min_sig::SecretKey::from_bytes(sk_bytes)
        .map_err(|e| anyhow!("invalid BLS signing key: {e:?}"))?;
    let pk = sk.sk_to_pk().compress();
    let pop = sk.sign(&pk, POP_DST, &[]).compress();
    Ok((pk, pop))
}

fn read_bls_signing_key(path: &Path) -> Result<Vec<u8>> {
    let content = std::fs::read_to_string(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    let env: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| anyhow!("{}: not a text envelope: {e}", path.display()))?;
    let ty = env["type"].as_str().unwrap_or_default();
    if ty != BLS_SKEY_TYPE {
        bail!(
            "{}: TextEnvelope type error:  Expected: {BLS_SKEY_TYPE} Actual: {ty}",
            path.display()
        );
    }
    let cbor = hex::decode(env["cborHex"].as_str().unwrap_or_default())
        .map_err(|e| anyhow!("{}: invalid cborHex: {e}", path.display()))?;
    let mut d = minicbor::Decoder::new(&cbor);
    let raw = d.bytes().map_err(|e| anyhow!("{}: {e}", path.display()))?;
    if raw.len() != 32 || d.position() != cbor.len() {
        bail!("{}: a BLS signing key is 32 bytes", path.display());
    }
    Ok(raw.to_vec())
}

fn bls_vk_bech32(pk: &[u8]) -> Result<String> {
    Ok(bech32::encode::<bech32::Bech32>(
        bech32::Hrp::parse("bls_vk")?,
        pk,
    )?)
}

/// Run the command; `cert_display` is the path as given on the command line
/// (cardano-cli prints it verbatim in the not-a-registration error).
pub fn run(
    registration_certificate_file: &Path,
    bls_signing_key_file: &Path,
    out_file: &Path,
) -> Result<()> {
    let cbor = read_certificate_envelope(registration_certificate_file)?;
    // The file must read as a Dijkstra certificate at all...
    let (era, _, _) = view_certificate(&cbor)?;
    if era != CertEra::Dijkstra {
        bail!(
            "{}: the certificate does not decode as a Dijkstra-era certificate",
            registration_certificate_file.display()
        );
    }
    // ...and be a pool registration.
    let params = decode_pool_registration(&cbor, CertEra::Dijkstra)?.ok_or_else(|| {
        anyhow!(
            "{} is not a stake pool registration certificate",
            registration_certificate_file.display()
        )
    })?;

    let sk = read_bls_signing_key(bls_signing_key_file)?;
    let (pk, pop) = bls_key_from_secret(&sk)?;

    let pool_id = bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("pool")?, &params.operator)?;
    eprintln!("Pool ID: {pool_id}");
    match &params.bls {
        Some((old_pk, _)) => eprintln!("Old BLS key: {}", bls_vk_bech32(old_pk)?),
        None => eprintln!("Old BLS key: none (first registration)"),
    }
    eprintln!("New BLS key: {}", bls_vk_bech32(&pk)?);
    if params
        .bls
        .as_ref()
        .is_some_and(|(o_pk, o_pop)| o_pk[..] == pk[..] && o_pop[..] == pop[..])
    {
        // cardano-cli `printWarning`: yellow, then reset.
        eprint!("\x1b[93mWARNING: The new BLS key is the same as the registered one.\n\x1b[0m");
    }

    // The ledger decodes the certificate and re-encodes it; the margin,
    // relays and metadata are re-encoded with definite lengths and minimal
    // integer heads, the owners as a sorted tag-258 set.
    let out = super::sub_transaction::encode_pool_registration(&params, Some((&pk, &pop)))?;

    let text = format!(
        "{{\n    \"type\": \"Certificate\",\n    \"description\": \"Stake Pool Registration Certificate\",\n    \"cborHex\": \"{}\"\n}}\n",
        hex::encode(&out)
    );
    std::fs::write(out_file, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The derived verification key must be the one cardano-cli wrote next
    /// to the signing key (golden `keys/bls1.{skey,vkey}`).
    #[test]
    fn derives_cardano_cli_verification_key() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/cli-11.7/keys");
        let sk = read_bls_signing_key(&dir.join("bls1.skey")).unwrap();
        let vk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("bls1.vkey")).unwrap()).unwrap();
        let vk_cbor = hex::decode(vk_env["cborHex"].as_str().unwrap()).unwrap();
        let (pk, _) = bls_key_from_secret(&sk).unwrap();
        assert_eq!(&vk_cbor[2..], &pk[..]);
    }
}
