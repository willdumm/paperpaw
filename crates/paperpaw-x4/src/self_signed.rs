//! The self-signed certificate of the device's own HTTPS servers (a plugin's
//! `serve` with the `tls` flag, `docs/abi/network.md` 5.1): an X.509 v3
//! certificate for a P-256 key, signed with that key (ECDSA with SHA-256),
//! named `CN=PaperPaw` as issuer and subject, valid from 2024 to 2099, with no
//! extensions. Built here as DER by hand, so the firmware needs none of
//! mbedTLS's certificate writing; the chip's part (the key, the signature) is
//! the firmware's.
//!
//! What it is for: LocalSend's "encryption" is HTTPS with such a certificate,
//! and its clients take any certificate (the protocol names the certificate's
//! SHA-256 as the device's fingerprint, [`fingerprint`]). It hides the
//! transfer from a listener on the network; it does not prove who the device
//! is.
//!
//! Nothing here panics or allocates more than the certificate's few hundred
//! bytes.

use alloc::vec::Vec;

/// An uncompressed P-256 point: `04`, X, Y.
pub const POINT: usize = 65;

/// ecdsa-with-SHA256 (1.2.840.10045.4.3.2).
const ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// id-ecPublicKey (1.2.840.10045.2.1).
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// prime256v1 (1.2.840.10045.3.1.7).
const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// commonName (2.5.4.3).
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0c;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
/// `[0]`, explicit: the version's wrapper.
const VERSION_TAG: u8 = 0xa0;

/// The issuer's and subject's common name.
const NAME: &[u8] = b"PaperPaw";
/// Valid from 2024-01-01 (any clock the device may have is later)...
const NOT_BEFORE: &[u8] = b"240101000000Z";
/// ... to 2099-12-31: the key lives as long as the device keeps it.
const NOT_AFTER: &[u8] = b"20991231235959Z";

/// `tag`, the DER length of `content` and `content`, appended to `out`.
fn tlv(out: &mut Vec<u8>, tag: u8, content: &[u8]) {
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.extend_from_slice(&[0x81, len as u8]);
    } else {
        // A certificate here is far below 64 KiB.
        out.extend_from_slice(&[0x82, (len >> 8) as u8, len as u8]);
    }
    out.extend_from_slice(content);
}

/// `tag` around what `fill` writes.
fn wrap(out: &mut Vec<u8>, tag: u8, fill: impl FnOnce(&mut Vec<u8>)) {
    let mut inner = Vec::new();
    fill(&mut inner);
    tlv(out, tag, &inner);
}

/// AlgorithmIdentifier of ecdsa-with-SHA256 (no parameters, RFC 5758).
fn signature_algorithm(out: &mut Vec<u8>) {
    wrap(out, SEQUENCE, |a| tlv(a, OID, ECDSA_SHA256));
}

/// Name: one RDN, `CN=PaperPaw`.
fn name(out: &mut Vec<u8>) {
    wrap(out, SEQUENCE, |n| {
        wrap(n, SET, |s| {
            wrap(s, SEQUENCE, |a| {
                tlv(a, OID, COMMON_NAME);
                tlv(a, UTF8_STRING, NAME);
            });
        });
    });
}

/// A positive INTEGER of `bytes` (big-endian): leading zeros dropped, a zero
/// put in front of a high first bit.
fn positive_integer(out: &mut Vec<u8>, bytes: &[u8]) {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let digits = &bytes[start..];
    let mut content = Vec::with_capacity(digits.len() + 1);
    if digits.first().is_none_or(|&b| b & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(digits);
    tlv(out, INTEGER, &content);
}

/// The SubjectPublicKeyInfo of the P-256 point `point` (uncompressed).
pub fn public_key_info(point: &[u8; POINT]) -> Vec<u8> {
    let mut out = Vec::new();
    wrap(&mut out, SEQUENCE, |k| {
        wrap(k, SEQUENCE, |a| {
            tlv(a, OID, EC_PUBLIC_KEY);
            tlv(a, OID, PRIME256V1);
        });
        wrap(k, BIT_STRING, |b| {
            b.push(0);
            b.extend_from_slice(point);
        });
    });
    out
}

/// The part of the certificate that is signed (TBSCertificate), for the key
/// `point` with the serial number `serial` (random bytes; made positive).
pub fn to_be_signed(serial: &[u8; 8], point: &[u8; POINT]) -> Vec<u8> {
    let mut out = Vec::new();
    wrap(&mut out, SEQUENCE, |t| {
        // v3.
        wrap(t, VERSION_TAG, |v| tlv(v, INTEGER, &[2]));
        let mut positive = *serial;
        positive[0] &= 0x7f;
        positive_integer(t, &positive);
        signature_algorithm(t);
        name(t);
        wrap(t, SEQUENCE, |v| {
            tlv(v, UTC_TIME, NOT_BEFORE);
            tlv(v, GENERALIZED_TIME, NOT_AFTER);
        });
        name(t);
        t.extend_from_slice(&public_key_info(point));
    });
    out
}

/// The certificate: `tbs` ([`to_be_signed`]) and `signature`, the ECDSA
/// signature of its SHA-256 as DER (`SEQUENCE { r, s }`, as mbedTLS writes
/// it).
pub fn certificate(tbs: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    wrap(&mut out, SEQUENCE, |c| {
        c.extend_from_slice(tbs);
        signature_algorithm(c);
        wrap(c, BIT_STRING, |b| {
            b.push(0);
            b.extend_from_slice(signature);
        });
    });
    out
}

/// The certificate's SHA-256: LocalSend's fingerprint of a device over HTTPS.
pub fn fingerprint(certificate: &[u8]) -> [u8; 32] {
    paperpaw_digest::sha256::digest(certificate)
}

/// Whether `certificate` (made by [`certificate`]) is for the key `point`:
/// a kept certificate is used again only with its own key.
pub fn is_for(certificate: &[u8], point: &[u8; POINT]) -> bool {
    let info = public_key_info(point);
    certificate
        .windows(info.len())
        .any(|w| w == info.as_slice())
}

#[cfg(test)]
#[path = "self_signed_tests.rs"]
mod tests;
