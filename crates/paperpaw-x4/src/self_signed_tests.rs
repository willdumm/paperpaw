use super::*;

/// One TLV of `der` at its start: tag, content, rest.
fn read(der: &[u8]) -> (u8, &[u8], &[u8]) {
    let tag = der[0];
    let (len, at) = match der[1] {
        n if n < 0x80 => (n as usize, 2),
        0x81 => (der[2] as usize, 3),
        0x82 => ((der[2] as usize) << 8 | der[3] as usize, 4),
        n => panic!("length form {n:#x}"),
    };
    (tag, &der[at..at + len], &der[at + len..])
}

/// The TLVs of a constructed value's content, in order.
fn items(mut content: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while !content.is_empty() {
        let (tag, value, rest) = read(content);
        out.push((tag, value));
        content = rest;
    }
    out
}

fn point(fill: u8) -> [u8; POINT] {
    let mut p = [fill; POINT];
    p[0] = 4;
    p
}

#[test]
fn certificate_is_three_parts_with_the_signature_as_given() {
    let tbs = to_be_signed(&[0xff; 8], &point(7));
    // A 72-byte signature, as ECDSA's DER often is.
    let signature = [0x30u8; 72];
    let cert = certificate(&tbs, &signature);
    let (tag, content, rest) = read(&cert);
    assert_eq!(tag, SEQUENCE);
    assert!(rest.is_empty());
    let parts = items(content);
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].0, SEQUENCE);
    // The TBS is the very bytes signed.
    assert_eq!(read(&tbs).1, parts[0].1);
    assert_eq!(
        parts[1],
        (
            SEQUENCE,
            &[OID, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2][..]
        )
    );
    assert_eq!(parts[2].0, BIT_STRING);
    assert_eq!(parts[2].1[0], 0);
    assert_eq!(&parts[2].1[1..], &signature);
}

#[test]
fn to_be_signed_is_a_v3_certificate_of_the_key() {
    let p = point(9);
    let tbs = to_be_signed(&[0xff; 8], &p);
    let fields = items(read(&tbs).1);
    // version, serial, signature, issuer, validity, subject, key: no extensions.
    assert_eq!(fields.len(), 7);
    assert_eq!(fields[0], (VERSION_TAG, &[INTEGER, 1, 2][..]));
    // A serial with its high bit set is made positive, never negative.
    assert_eq!(fields[1].0, INTEGER);
    assert_eq!(
        fields[1].1,
        &[0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]
    );
    assert_eq!(fields[3], fields[5], "issuer is subject");
    let validity = items(fields[4].1);
    assert_eq!(validity[0], (UTC_TIME, NOT_BEFORE));
    assert_eq!(validity[1], (GENERALIZED_TIME, NOT_AFTER));
    let key = items(fields[6].1);
    assert_eq!(key[1].0, BIT_STRING);
    assert_eq!(key[1].1[0], 0);
    assert_eq!(&key[1].1[1..], &p);
    assert_eq!(fields[6].1.len() + 2, public_key_info(&p).len());
}

#[test]
fn positive_integers_are_minimal() {
    let mut out = Vec::new();
    positive_integer(&mut out, &[0, 0, 0x12]);
    assert_eq!(out, [INTEGER, 1, 0x12]);
    out.clear();
    positive_integer(&mut out, &[0, 0x80]);
    assert_eq!(out, [INTEGER, 2, 0, 0x80]);
    out.clear();
    positive_integer(&mut out, &[0, 0]);
    assert_eq!(out, [INTEGER, 1, 0]);
}

#[test]
fn long_lengths_take_one_or_two_bytes() {
    let mut out = Vec::new();
    tlv(&mut out, OID, &[1; 200]);
    assert_eq!(&out[..3], &[OID, 0x81, 200]);
    out.clear();
    tlv(&mut out, OID, &[1; 300]);
    assert_eq!(&out[..4], &[OID, 0x82, 1, 44]);
    assert_eq!(out.len(), 304);
}

#[test]
fn a_certificate_is_for_its_own_key_only() {
    let p = point(5);
    let cert = certificate(&to_be_signed(&[1; 8], &p), &[0x30, 0]);
    assert!(is_for(&cert, &p));
    assert!(!is_for(&cert, &point(6)));
    assert_ne!(fingerprint(&cert), fingerprint(&cert[1..]));
}
