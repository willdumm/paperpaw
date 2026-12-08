//! `core.crypto` on this device (`docs/abi/crypto.md`): AES-CBC and RSA from
//! the mbedTLS the firmware links for TLS. Contexts live on the heap, taken
//! fallibly, and are freed (and so wiped) at the end of each call; the
//! service keeps nothing between calls.
//!
//! RSA's private operations blind with the chip's generator whatever its
//! strength (blinding is not key material); the public encryption pads with
//! it and is refused (`ERR_STATE`) while it is not fully random.

use alloc::vec::Vec;
use core::ffi::{c_int, c_uchar, c_void};
use core::mem::MaybeUninit;

use mbedtls_rs::sys::{
    MBEDTLS_AES_DECRYPT, MBEDTLS_AES_ENCRYPT, MBEDTLS_RSA_PKCS_V15, mbedtls_aes_context,
    mbedtls_aes_crypt_ecb, mbedtls_aes_free, mbedtls_aes_init, mbedtls_aes_setkey_dec,
    mbedtls_aes_setkey_enc, mbedtls_md_type_t_MBEDTLS_MD_NONE, mbedtls_pk_context,
    mbedtls_pk_free, mbedtls_pk_get_type, mbedtls_pk_init, mbedtls_pk_parse_key,
    mbedtls_pk_parse_public_key, mbedtls_pk_type_t_MBEDTLS_PK_RSA, mbedtls_rsa_context,
    mbedtls_rsa_get_len, mbedtls_rsa_pkcs1_decrypt, mbedtls_rsa_pkcs1_encrypt,
    mbedtls_rsa_pkcs1_sign, mbedtls_rsa_set_padding, mbedtls_x509_crt, mbedtls_x509_crt_free,
    mbedtls_x509_crt_init, mbedtls_x509_crt_parse_der,
};
use paperpaw_core::native_host::shell_wiring::{CryptoHost, RsaPrivate};
use paperpaw_native::host_glue::{ERR_INVALID, ERR_NO_MEMORY, ERR_STATE};

/// The device's primitives.
pub struct MbedCrypto;

/// One mbedTLS context on the heap: made zeroed, `init` run on it by the
/// caller, `free` run by [`Drop`].
struct Boxed<T> {
    cell: Vec<MaybeUninit<T>>,
    free: unsafe extern "C" fn(*mut T),
}

impl<T> Boxed<T> {
    fn new(init: unsafe extern "C" fn(*mut T), free: unsafe extern "C" fn(*mut T)) -> Result<Self, i32> {
        let mut cell = Vec::new();
        cell.try_reserve_exact(1).map_err(|_| ERR_NO_MEMORY)?;
        cell.push(MaybeUninit::zeroed());
        let mut boxed = Self { cell, free };
        // SAFETY: the context is zeroed memory of its size; `init` makes it one.
        unsafe { init(boxed.ptr()) };
        Ok(boxed)
    }

    fn ptr(&mut self) -> *mut T {
        self.cell[0].as_mut_ptr()
    }
}

impl<T> Drop for Boxed<T> {
    fn drop(&mut self) {
        // SAFETY: the context was made by `init` in `new`; `free` wipes it.
        unsafe { (self.free)(self.ptr()) };
    }
}

/// The chip's generator as mbedTLS's `f_rng`.
unsafe extern "C" fn chip_random(_: *mut c_void, out: *mut c_uchar, len: usize) -> c_int {
    // SAFETY: mbedTLS passes a writable buffer of `len` bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(out, len) };
    esp_hal::rng::Rng::new().read(out);
    0
}

/// The RSA context inside a parsed key, if the key is RSA.
fn rsa_of(pk: *mut mbedtls_pk_context) -> Result<*mut mbedtls_rsa_context, i32> {
    // SAFETY: `pk` is a context made by `mbedtls_pk_init` and parsed.
    let kind = unsafe { mbedtls_pk_get_type(pk) };
    if kind != mbedtls_pk_type_t_MBEDTLS_PK_RSA {
        return Err(ERR_INVALID);
    }
    // SAFETY: for an RSA key, `pk_ctx` is its `mbedtls_rsa_context`
    // (`mbedtls_pk_rsa`, an inline function bindgen does not give).
    let rsa = unsafe { (*pk).private_pk_ctx }.cast::<mbedtls_rsa_context>();
    // SAFETY: as above; PKCS#1 v1.5 with no hash bound.
    let set = unsafe {
        mbedtls_rsa_set_padding(rsa, MBEDTLS_RSA_PKCS_V15 as c_int, mbedtls_md_type_t_MBEDTLS_MD_NONE)
    };
    if set != 0 {
        return Err(ERR_INVALID);
    }
    Ok(rsa)
}

/// The modulus length, checked against `out`.
fn modulus(rsa: *mut mbedtls_rsa_context, out: &[u8]) -> Result<usize, i32> {
    // SAFETY: `rsa` is a parsed key's context.
    let len = unsafe { mbedtls_rsa_get_len(rsa) };
    if len == 0 || len > out.len() {
        return Err(ERR_INVALID);
    }
    Ok(len)
}

impl CryptoHost for MbedCrypto {
    fn aes_cbc(
        &self,
        decrypt: bool,
        key: &[u8],
        iv: &[u8; 16],
        data: &mut [u8],
    ) -> Result<(), i32> {
        if !matches!(key.len(), 16 | 24 | 32) || !data.len().is_multiple_of(16) {
            return Err(ERR_INVALID);
        }
        let mut aes = Boxed::<mbedtls_aes_context>::new(mbedtls_aes_init, mbedtls_aes_free)?;
        let bits = (key.len() * 8) as u32;
        // SAFETY: the key is `bits / 8` bytes; the context is made.
        let set = unsafe {
            if decrypt {
                mbedtls_aes_setkey_dec(aes.ptr(), key.as_ptr(), bits)
            } else {
                mbedtls_aes_setkey_enc(aes.ptr(), key.as_ptr(), bits)
            }
        };
        if set != 0 {
            return Err(ERR_INVALID);
        }
        let mut chain = *iv;
        let mode = (if decrypt { MBEDTLS_AES_DECRYPT } else { MBEDTLS_AES_ENCRYPT }) as c_int;
        // The firmware's mbedTLS is built without `CIPHER_MODE_CBC` (TLS does
        // not need it), so the chaining is done here over single blocks.
        for block in data.chunks_exact_mut(16) {
            let mut input = [0u8; 16];
            input.copy_from_slice(block);
            if !decrypt {
                for (b, c) in input.iter_mut().zip(chain) {
                    *b ^= c;
                }
            }
            // SAFETY: input and output are 16 bytes each; the context is set.
            let done = unsafe {
                mbedtls_aes_crypt_ecb(aes.ptr(), mode, input.as_ptr(), block.as_mut_ptr())
            };
            if done != 0 {
                return Err(ERR_INVALID);
            }
            if decrypt {
                for (b, c) in block.iter_mut().zip(chain) {
                    *b ^= c;
                }
                // The cipher text of this block chains the next.
                chain = input;
            } else {
                chain.copy_from_slice(block);
            }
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
        let mut pk = Boxed::<mbedtls_pk_context>::new(mbedtls_pk_init, mbedtls_pk_free)?;
        // SAFETY: `key` is DER of its length; no password; the generator is
        // a plain function.
        let parsed = unsafe {
            mbedtls_pk_parse_key(
                pk.ptr(),
                key.as_ptr(),
                key.len(),
                core::ptr::null(),
                0,
                Some(chip_random),
                core::ptr::null_mut(),
            )
        };
        if parsed != 0 {
            return Err(ERR_INVALID);
        }
        let rsa = rsa_of(pk.ptr())?;
        let len = modulus(rsa, out)?;
        match op {
            RsaPrivate::Decrypt => {
                if data.len() != len {
                    return Err(ERR_INVALID);
                }
                let mut olen = 0_usize;
                // SAFETY: `data` is one modulus long; `out` has room for it.
                let done = unsafe {
                    mbedtls_rsa_pkcs1_decrypt(
                        rsa,
                        Some(chip_random),
                        core::ptr::null_mut(),
                        &mut olen,
                        data.as_ptr(),
                        out.as_mut_ptr(),
                        out.len(),
                    )
                };
                if done == 0 { Ok(olen) } else { Err(ERR_INVALID) }
            }
            RsaPrivate::SignRaw => {
                // Type 1 padding takes at least 11 bytes.
                if data.len() + 11 > len {
                    return Err(ERR_INVALID);
                }
                // SAFETY: with no hash type the data is signed as given;
                // `out` has room for one modulus.
                let done = unsafe {
                    mbedtls_rsa_pkcs1_sign(
                        rsa,
                        Some(chip_random),
                        core::ptr::null_mut(),
                        mbedtls_md_type_t_MBEDTLS_MD_NONE,
                        data.len() as u32,
                        data.as_ptr(),
                        out.as_mut_ptr(),
                    )
                };
                if done == 0 { Ok(len) } else { Err(ERR_INVALID) }
            }
        }
    }

    fn rsa_public(&self, key: &[u8], data: &[u8], out: &mut [u8]) -> Result<usize, i32> {
        if !crate::entropy::strong() {
            return Err(ERR_STATE);
        }
        // A certificate first, then a bare public key.
        let mut crt = Boxed::<mbedtls_x509_crt>::new(mbedtls_x509_crt_init, mbedtls_x509_crt_free)?;
        // SAFETY: `key` is DER of its length.
        let pk = if unsafe { mbedtls_x509_crt_parse_der(crt.ptr(), key.as_ptr(), key.len()) } == 0 {
            // SAFETY: a parsed certificate holds its key.
            unsafe { &raw mut (*crt.ptr()).pk }
        } else {
            core::ptr::null_mut()
        };
        let mut bare = Boxed::<mbedtls_pk_context>::new(mbedtls_pk_init, mbedtls_pk_free)?;
        let pk = if pk.is_null() {
            // SAFETY: `key` is DER of its length.
            if unsafe { mbedtls_pk_parse_public_key(bare.ptr(), key.as_ptr(), key.len()) } != 0 {
                return Err(ERR_INVALID);
            }
            bare.ptr()
        } else {
            pk
        };
        let rsa = rsa_of(pk)?;
        let len = modulus(rsa, out)?;
        if data.len() + 11 > len {
            return Err(ERR_INVALID);
        }
        // SAFETY: `out` has room for one modulus; `data` fits the padding.
        let done = unsafe {
            mbedtls_rsa_pkcs1_encrypt(
                rsa,
                Some(chip_random),
                core::ptr::null_mut(),
                data.len(),
                data.as_ptr(),
                out.as_mut_ptr(),
            )
        };
        if done == 0 { Ok(len) } else { Err(ERR_INVALID) }
    }
}
