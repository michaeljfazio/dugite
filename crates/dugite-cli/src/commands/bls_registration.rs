//! `dijkstra stake-pool bls-registration-certificate offline`.
//!
//! cardano-cli 12.0.0.0 `EraBased/StakePool/Run.hs` `runStakePoolBlsRegistrationCertificateCmd`
//! (L170-206): read the certificate file as a Dijkstra `Certificate`, require a pool registration,
//! replace only `sppBlsKey` with `toLedgerBlsKey blsSkey`, print the pool id and the old and new
//! BLS key to stderr (with a warning when the key is unchanged), and write the result as a
//! `"Certificate"` text envelope described `"Stake Pool Registration Certificate"`.
//!
//! The certificate has the form of the Dijkstra ledger: the BLS key follows the VRF key hash, and
//! the array grows to 11 elements (cardano-ledger 12.0.1, `State/StakePool.hs`
//! `withStakePoolParamsFlatEncoding`).

use super::key_file;
use anyhow::{anyhow, bail, Result};
use std::path::Path;

use super::cert_view::{
    decode_pool_registration, read_certificate_envelope, view_certificate, CertEra,
};

fn read_bls_signing_key(path: &Path) -> Result<Vec<u8>> {
    Ok(key_file::read_key(path, key_file::BLS_SIGNING_TYPES)?.1)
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
    let (pk, pop) = dugite_crypto::leios::registration_key(&sk)
        .ok_or_else(|| anyhow!("invalid BLS signing key"))?;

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
    // each relay and the metadata are re-encoded with definite lengths and
    // minimal integer heads, the owners as a sorted tag-258 set. The lists of
    // owners and relays are indefinite above 23 entries.
    let out = super::sub_transaction::encode_pool_registration(&params, Some((&pk, &pop)))?;

    let text = format!(
        "{{\n    \"type\": \"Certificate\",\n    \"description\": \"Stake Pool Registration Certificate\",\n    \"cborHex\": \"{}\"\n}}\n",
        hex::encode(&out)
    );
    std::fs::write(out_file, text)?;
    Ok(())
}
