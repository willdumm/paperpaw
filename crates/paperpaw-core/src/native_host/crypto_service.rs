//! Host side of the service `core.crypto`: general cryptographic primitives
//! that are slow or large in plugin code (`docs/abi/crypto.md`).
//!
//! Three ops, all stateless queries: `aes_cbc` (one chunk of AES-CBC, no
//! padding: the caller chains chunks by passing the last ciphertext block as
//! the next IV, and strips padding itself), `rsa_private` (PKCS#1 v1.5
//! decryption, or a PKCS#1 v1.5 signature over the caller's bytes as given,
//! with a key the caller passes) and `rsa_public` (PKCS#1 v1.5 encryption to
//! a certificate or public key). Hashes are not here: a call carries at most
//! 4 KiB, and a hash is small code in a plugin.
//!
//! The service keeps nothing: keys come with each call and the buffers that
//! held a key or plain text are wiped. The shell does the arithmetic
//! ([`CryptoHost`]); this module checks the shapes and encodes the reply.
use super::{
    host_services::Caller,
    registrations::{self as wire, Record},
};
use crate::abi7::{context::Frame, services_wire::ServiceOp};
use crate::native_host::codec;
use paperpaw_native::host_glue::{ERR_INVALID, ERR_NO_MEMORY, ERR_UNSUPPORTED};

/// `decrypt`, in the flags of `cry_aes`.
pub const AES_DECRYPT: u32 = 1;
/// The largest AES chunk: whole 16-byte blocks.
pub const AES_DATA_MAX: usize = 3584;
/// The largest RSA modulus, in bytes (4096 bits).
pub const RSA_MAX: usize = 512;
/// `cry_rsa_private.op`: PKCS#1 v1.5 decryption (type 2 padding).
pub const RSA_DECRYPT: u32 = 1;
/// `cry_rsa_private.op`: PKCS#1 v1.5 signature (type 1 padding) over the
/// data exactly as given (no `DigestInfo` is added).
pub const RSA_SIGN_RAW: u32 = 2;

/// What the RSA private operation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaPrivate {
    /// PKCS#1 v1.5 decryption.
    Decrypt,
    /// PKCS#1 v1.5 signature over the bytes as given.
    SignRaw,
}

/// The shell's primitives under `core.crypto`.
///
/// Duties: every buffer that held a key or plain text is wiped before the
/// call returns; a key that does not parse, or a padding that does not
/// check, is `ERR_INVALID`; nothing is logged of the inputs.
pub trait CryptoHost {
    /// AES-CBC over `data` (whole blocks) in place, with a 16, 24 or
    /// 32-byte key.
    ///
    /// # Errors
    /// `ERR_INVALID`, `ERR_NO_MEMORY`.
    fn aes_cbc(&self, decrypt: bool, key: &[u8], iv: &[u8; 16], data: &mut [u8])
    -> Result<(), i32>;

    /// The RSA private operation with `key`, a DER private key (PKCS#8 or
    /// PKCS#1). Writes the result to `out` (at least [`RSA_MAX`] bytes) and
    /// says how long it is.
    ///
    /// # Errors
    /// `ERR_INVALID` (key, length or padding), `ERR_NO_MEMORY`.
    fn rsa_private(
        &self,
        op: RsaPrivate,
        key: &[u8],
        data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, i32>;

    /// PKCS#1 v1.5 encryption of `data` to `key`, a DER X.509 certificate or
    /// a DER public key (SubjectPublicKeyInfo), with padding from a strong
    /// random source. Writes to `out` (at least [`RSA_MAX`] bytes).
    ///
    /// # Errors
    /// `ERR_INVALID`, `ERR_NO_MEMORY`, `ERR_STATE` (no strong randomness now).
    fn rsa_public(&self, key: &[u8], data: &[u8], out: &mut [u8]) -> Result<usize, i32>;
}

/// Zeroes `bytes` in a way the optimizer keeps.
fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusive reference.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn backend(
    _frame: &dyn Frame,
    who: &Caller<'_>,
    op: &ServiceOp,
    input: &[u8],
    out: &mut [u8],
) -> Result<usize, i32> {
    let host = who.hosts.crypto().ok_or(ERR_UNSUPPORTED)?;
    match op.id {
        1 => aes_cbc(host, input, out),
        2 => rsa_private(host, input, out),
        3 => rsa_public(host, input, out),
        _ => Err(ERR_UNSUPPORTED),
    }
}

fn aes_cbc(host: &dyn CryptoHost, input: &[u8], out: &mut [u8]) -> Result<usize, i32> {
    let ask: wire::ServiceCryAes<'_> = codec::single(input)?;
    if ask.flags & !AES_DECRYPT != 0 {
        return Err(ERR_UNSUPPORTED);
    }
    if !matches!(ask.key.len(), 16 | 24 | 32) {
        return Err(ERR_INVALID);
    }
    let iv: &[u8; 16] = ask.iv.try_into().map_err(|_| ERR_INVALID)?;
    let len = ask.data.len();
    if len == 0 || !len.is_multiple_of(16) || len > AES_DATA_MAX {
        return Err(ERR_INVALID);
    }
    let mut data = alloc::vec::Vec::new();
    data.try_reserve_exact(len).map_err(|_| ERR_NO_MEMORY)?;
    data.extend_from_slice(ask.data);
    let result = host
        .aes_cbc(ask.flags & AES_DECRYPT != 0, ask.key, iv, &mut data)
        .and_then(|()| bytes_reply(&data, out));
    wipe(&mut data);
    result
}

fn rsa_private(host: &dyn CryptoHost, input: &[u8], out: &mut [u8]) -> Result<usize, i32> {
    let ask: wire::ServiceCryRsaPrivate<'_> = codec::single(input)?;
    let op = match ask.op {
        RSA_DECRYPT => RsaPrivate::Decrypt,
        RSA_SIGN_RAW => RsaPrivate::SignRaw,
        _ => return Err(ERR_UNSUPPORTED),
    };
    if ask.key.is_empty() || ask.data.is_empty() || ask.data.len() > RSA_MAX {
        return Err(ERR_INVALID);
    }
    let mut result = [0_u8; RSA_MAX];
    let done = host
        .rsa_private(op, ask.key, ask.data, &mut result)
        .and_then(|len| {
            let bytes = result.get(..len).ok_or(ERR_INVALID)?;
            bytes_reply(bytes, out)
        });
    wipe(&mut result);
    done
}

fn rsa_public(host: &dyn CryptoHost, input: &[u8], out: &mut [u8]) -> Result<usize, i32> {
    let ask: wire::ServiceCryRsaPublic<'_> = codec::single(input)?;
    if ask.key.is_empty() || ask.data.len() > RSA_MAX {
        return Err(ERR_INVALID);
    }
    // The result is cipher text: nothing to wipe.
    let mut result = [0_u8; RSA_MAX];
    let len = host.rsa_public(ask.key, ask.data, &mut result)?;
    bytes_reply(result.get(..len).ok_or(ERR_INVALID)?, out)
}

fn bytes_reply(data: &[u8], out: &mut [u8]) -> Result<usize, i32> {
    codec::encode_one(
        &Record::ServiceCryBytes(wire::ServiceCryBytes { data }),
        out,
    )
}

#[cfg(test)]
#[path = "crypto_service_tests.rs"]
mod tests;
