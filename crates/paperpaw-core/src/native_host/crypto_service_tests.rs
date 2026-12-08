//! `core.crypto`: the shapes the host checks, and what reaches the shell's
//! primitives. The arithmetic is the shell's (mbedTLS on the X4), so a fake
//! host stands in here: AES "encrypts" by XOR with the key and IV, RSA
//! returns its inputs tagged.
#![allow(clippy::unwrap_used, reason = "fixture errors fail the test")]
extern crate std;
use super::*;
use crate::abi7::services_wire;
use crate::native_host::admitted_features::AdmittedFeatures;
use crate::native_host::host_services::HostServices;
use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;
use paperpaw_native::host_glue::ERR_STATE;

/// A call the fake saw: its op, the key and the data.
type Seen = (&'static str, Vec<u8>, Vec<u8>);

#[derive(Default)]
struct Fake {
    seen: RefCell<Vec<Seen>>,
}

impl CryptoHost for Fake {
    fn aes_cbc(
        &self,
        decrypt: bool,
        key: &[u8],
        iv: &[u8; 16],
        data: &mut [u8],
    ) -> Result<(), i32> {
        self.seen.borrow_mut().push((
            if decrypt { "aes-dec" } else { "aes-enc" },
            key.to_vec(),
            data.to_vec(),
        ));
        for (i, byte) in data.iter_mut().enumerate() {
            *byte ^= key[i % key.len()] ^ iv[i % 16];
        }
        Ok(())
    }

    fn rsa_private(
        &self,
        op: RsaPrivate,
        key: &[u8],
        data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, i32> {
        if key == b"bad" {
            return Err(ERR_INVALID);
        }
        let name = match op {
            RsaPrivate::Decrypt => "rsa-dec",
            RsaPrivate::SignRaw => "rsa-sign",
        };
        self.seen
            .borrow_mut()
            .push((name, key.to_vec(), data.to_vec()));
        out[0] = u8::from(op == RsaPrivate::SignRaw);
        out[1..=data.len()].copy_from_slice(data);
        Ok(data.len() + 1)
    }

    fn rsa_public(&self, key: &[u8], data: &[u8], out: &mut [u8]) -> Result<usize, i32> {
        if key == b"weak" {
            return Err(ERR_STATE);
        }
        self.seen
            .borrow_mut()
            .push(("rsa-pub", key.to_vec(), data.to_vec()));
        out[..128].fill(0x5a);
        Ok(128)
    }
}

struct View {
    hosts: HostServices,
    fake: Rc<Fake>,
}

impl Frame for View {
    fn settings(&self) -> &paperpaw_sdk::Settings {
        unreachable!("core.crypto reads no settings")
    }
    fn translator(&self) -> &paperpaw_i18n::Translator {
        unreachable!("core.crypto translates nothing")
    }
}

impl View {
    fn new(wired: bool) -> Self {
        let fake = Rc::new(Fake::default());
        let hosts = HostServices::new();
        if wired {
            hosts.wire_crypto(fake.clone()).unwrap();
        }
        Self { hosts, fake }
    }

    fn call(&self, op: u32, record: Record<'_>) -> Result<Vec<u8>, i32> {
        let schema = services_wire::service_schema("core.crypto", 1).unwrap();
        let op = schema.op(op).unwrap();
        let mut input = std::vec![0; 4096];
        let used = wire::records_encode_counted(&[record], 1, op.max_input, &mut input)?;
        let caller = Caller {
            owner: 1,
            plugin: "crypto-user",
            features: AdmittedFeatures::default(),
            hosts: &self.hosts,
        };
        let mut out = std::vec![0; op.max_reply];
        let len = backend(self, &caller, op, &input[..used], &mut out)?;
        let (reply, _): (wire::ServiceCryBytes<'_>, usize) = codec::prefix(&out[..len]).unwrap();
        Ok(reply.data.to_vec())
    }
}

fn aes(flags: u32, key: &[u8], iv: &[u8], data: &[u8]) -> Record<'static> {
    // The records borrow; tests leak their few bytes for a 'static record.
    Record::ServiceCryAes(wire::ServiceCryAes {
        flags,
        key: Vec::leak(key.to_vec()),
        iv: Vec::leak(iv.to_vec()),
        data: Vec::leak(data.to_vec()),
    })
}

#[test]
fn an_unwired_family_is_unsupported() {
    let view = View::new(false);
    let call = view.call(1, aes(0, &[1; 16], &[0; 16], &[0; 16]));
    assert_eq!(call, Err(ERR_UNSUPPORTED));
}

#[test]
fn aes_runs_whole_blocks_in_both_directions_with_the_callers_key() {
    let view = View::new(true);
    let plain = [7_u8; 32];
    let sealed = view.call(1, aes(0, &[3; 16], &[1; 16], &plain)).unwrap();
    assert_eq!(sealed, std::vec![7 ^ 3 ^ 1; 32]);
    let opened = view
        .call(1, aes(AES_DECRYPT, &[3; 16], &[1; 16], &sealed))
        .unwrap();
    assert_eq!(opened, plain);
    let seen = view.fake.seen.borrow();
    assert_eq!(seen[0].0, "aes-enc");
    assert_eq!(seen[1].0, "aes-dec");
    assert_eq!(seen[1].1, std::vec![3; 16]);
    // The largest chunk fits the reply, and 128 and 256-bit keys pass.
    drop(seen);
    let big = std::vec![0_u8; AES_DATA_MAX];
    assert_eq!(
        view.call(1, aes(0, &[1; 32], &[0; 16], &big))
            .unwrap()
            .len(),
        AES_DATA_MAX
    );
    assert!(view.call(1, aes(0, &[1; 24], &[0; 16], &[0; 16])).is_ok());
}

#[test]
fn aes_refuses_odd_shapes_and_unknown_flags() {
    let view = View::new(true);
    for (key, iv, data) in [
        (&[1_u8; 15][..], &[0_u8; 16][..], &[0_u8; 16][..]),
        (&[1; 16], &[0; 15], &[0; 16]),
        (&[1; 16], &[0; 16], &[0; 17]),
        (&[1; 16], &[0; 16], &[]),
    ] {
        assert_eq!(view.call(1, aes(0, key, iv, data)), Err(ERR_INVALID));
    }
    assert_eq!(
        view.call(1, aes(2, &[1; 16], &[0; 16], &[0; 16])),
        Err(ERR_UNSUPPORTED)
    );
    assert!(view.fake.seen.borrow().is_empty());
}

#[test]
fn rsa_private_decrypts_or_signs_the_bytes_as_given() {
    let view = View::new(true);
    let ask = |op, key: &'static [u8], data: &'static [u8]| {
        Record::ServiceCryRsaPrivate(wire::ServiceCryRsaPrivate { op, key, data })
    };
    assert_eq!(
        view.call(2, ask(RSA_DECRYPT, b"key", b"abc")).unwrap(),
        b"\x00abc"
    );
    assert_eq!(
        view.call(2, ask(RSA_SIGN_RAW, b"key", b"hash")).unwrap(),
        b"\x01hash"
    );
    assert_eq!(view.call(2, ask(3, b"key", b"x")), Err(ERR_UNSUPPORTED));
    assert_eq!(view.call(2, ask(RSA_DECRYPT, b"", b"x")), Err(ERR_INVALID));
    assert_eq!(
        view.call(2, ask(RSA_DECRYPT, b"key", b"")),
        Err(ERR_INVALID)
    );
    assert_eq!(
        view.call(2, ask(RSA_DECRYPT, b"bad", b"x")),
        Err(ERR_INVALID)
    );
    assert_eq!(view.fake.seen.borrow().len(), 2);
}

#[test]
fn rsa_public_encrypts_to_the_key_and_passes_a_weak_source_on() {
    let view = View::new(true);
    let ask = |key: &'static [u8], data: &'static [u8]| {
        Record::ServiceCryRsaPublic(wire::ServiceCryRsaPublic { key, data })
    };
    assert_eq!(
        view.call(3, ask(b"cert", b"salt")).unwrap(),
        std::vec![0x5a; 128]
    );
    assert_eq!(view.call(3, ask(b"weak", b"salt")), Err(ERR_STATE));
    assert_eq!(view.call(3, ask(b"", b"salt")), Err(ERR_INVALID));
    let seen = view.fake.seen.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].1.as_slice(), seen[0].2.as_slice()),
        (&b"cert"[..], &b"salt"[..])
    );
}
