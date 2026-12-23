//! A certificate for `localhost` and its key, made anew for each test: a committed
//! key would be reported by secret scanners. Tests of `dugite-node` use this too.

use base64::Engine;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use std::path::{Path, PathBuf};

/// A DER value: tag, length, contents.
fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let contents = parts.concat();
    let length = contents.len();
    let mut value = match length {
        0..=0x7f => vec![tag, length as u8],
        0x80..=0xff => vec![tag, 0x81, length as u8],
        _ => vec![tag, 0x82, (length >> 8) as u8, length as u8],
    };
    value.extend(contents);
    value
}

const SEQUENCE: u8 = 0x30;
const OID: u8 = 0x06;
const BIT_STRING: u8 = 0x03;

/// Write a self-signed certificate and its key to `dir` as PEM files, and return
/// their paths. The certificate is also the root a client has to trust.
pub fn write_to(dir: &Path) -> (PathBuf, PathBuf) {
    let random = ring::rand::SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random).unwrap();
    let pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &random).unwrap();

    // ecdsa-with-SHA256
    let algorithm = der(
        SEQUENCE,
        &[&der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2]])],
    );
    // commonName
    let name = der(
        SEQUENCE,
        &[&der(OID, &[&[0x55, 4, 3]]), &der(0x0c, &[b"localhost"])],
    );
    let name = der(SEQUENCE, &[&der(0x31, &[&name])]);
    // Never expires: from 2000 to the end of 9999.
    let validity = der(
        SEQUENCE,
        &[
            &der(0x17, &[b"000101000000Z"]),
            &der(0x18, &[b"99991231235959Z"]),
        ],
    );
    // ecPublicKey, prime256v1
    let key_type = der(
        SEQUENCE,
        &[
            &der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1]]),
            &der(OID, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7]]),
        ],
    );
    let public_key = der(
        SEQUENCE,
        &[
            &key_type,
            &der(BIT_STRING, &[&[0], pair.public_key().as_ref()]),
        ],
    );
    // subjectAltName: the DNS name localhost
    let names = der(SEQUENCE, &[&der(0x82, &[b"localhost"])]);
    let extension = der(
        SEQUENCE,
        &[&der(OID, &[&[0x55, 0x1d, 0x11]]), &der(0x04, &[&names])],
    );
    let contents = der(
        SEQUENCE,
        &[
            // Version 3, serial number 1.
            &der(0xa0, &[&der(0x02, &[&[2]])]),
            &der(0x02, &[&[1]]),
            &algorithm,
            &name,
            &validity,
            &name,
            &public_key,
            &der(0xa3, &[&der(SEQUENCE, &[&extension])]),
        ],
    );
    let signature = pair.sign(&random, &contents).unwrap();
    let certificate = der(
        SEQUENCE,
        &[
            &contents,
            &algorithm,
            &der(BIT_STRING, &[&[0], signature.as_ref()]),
        ],
    );

    let write = |file: &str, label: &str, contents: &[u8]| {
        let text = base64::engine::general_purpose::STANDARD.encode(contents);
        let path = dir.join(file);
        std::fs::write(
            &path,
            format!("-----BEGIN {label}-----\n{text}\n-----END {label}-----\n"),
        )
        .unwrap();
        path
    };
    (
        write("cert.pem", "CERTIFICATE", &certificate),
        write("key.pem", "PRIVATE KEY", key.as_ref()),
    )
}
