//! The identity of the device's secure servers (`docs/abi/network.md` 5.4): a
//! P-256 key and a self-signed certificate for it
//! ([`paperpaw_x4::self_signed`]), made the first time a plugin serves
//! securely and kept on the card, so the certificate (and LocalSend's
//! fingerprint of the device, its SHA-256) stays the same from start to start.
//!
//! - The key is kept **sealed** with the device key (`crate::secrets`), as a
//!   plugin's secrets are: it opens on this device only. Where nothing can be
//!   sealed (a Classic still on CrossPoint's partition table, decision 141),
//!   a new key is made at each start and nothing is written.
//! - The certificate is public and kept as it is, beside the key; one that
//!   is not for the key (a key made again) is made again.
//! - A new key needs strong random numbers (a radio on: a server has one).
//!
//! Memory: the key's and the certificate's mbedTLS contexts, about 1.5 KB,
//! from the first secure server to the end of the start.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::c_int;

use mbedtls_rs::sys::{
    MBEDTLS_ECP_PF_UNCOMPRESSED, mbedtls_ecp_gen_key,
    mbedtls_ecp_group_id_MBEDTLS_ECP_DP_SECP256R1, mbedtls_ecp_keypair,
    mbedtls_ecp_keypair_calc_public, mbedtls_ecp_read_key, mbedtls_ecp_write_key_ext,
    mbedtls_ecp_write_public_key, mbedtls_md_type_t_MBEDTLS_MD_SHA256, mbedtls_pk_context,
    mbedtls_pk_free, mbedtls_pk_info_from_type, mbedtls_pk_init, mbedtls_pk_setup, mbedtls_pk_sign,
    mbedtls_pk_type_t_MBEDTLS_PK_ECKEY, mbedtls_x509_crt, mbedtls_x509_crt_free,
    mbedtls_x509_crt_init, mbedtls_x509_crt_parse_der,
};
use paperpaw_core::native_host::shell_wiring::Sealer;
use paperpaw_native::host_glue::{ERR_INVALID, ERR_NO_MEMORY, ERR_STATE};
use paperpaw_platform::Storage;
use paperpaw_x4::key_sealer::wipe;
use paperpaw_x4::self_signed::{self, POINT};

/// The key, sealed.
const KEY_FILE: &str = ".paperpaw/core/tls-server.key";
/// The certificate, DER.
const CERT_FILE: &str = ".paperpaw/core/tls-server.crt";
/// What the sealed key is bound to: another sealed value does not open as it.
const AAD: &[u8] = b"core\0tls-server";
/// A P-256 private key's bytes.
const SCALAR: usize = 32;
/// Longer kept files are not ours: a sealed key is 60 bytes, the
/// certificate about 330.
const FILE_MAX: usize = 1024;
/// An ECDSA P-256 signature as DER is at most 72 bytes.
const SIGNATURE_MAX: usize = 80;

/// mbedTLS's key and certificate, set up in place and never moved.
struct Parts {
    pk: mbedtls_pk_context,
    crt: mbedtls_x509_crt,
}

/// The key and certificate of the secure servers.
pub struct Identity {
    /// mbedTLS takes them as `*mut`; a handshake signs with the key.
    parts: Box<UnsafeCell<Parts>>,
    fingerprint: [u8; 32],
}

impl Identity {
    /// The SHA-256 of the certificate.
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// The key and certificate for `mbedtls_ssl_conf_own_cert`; they live as
    /// long as `self`.
    pub fn own(&self) -> (*mut mbedtls_x509_crt, *mut mbedtls_pk_context) {
        let parts = self.parts.get();
        // SAFETY: pointers into the box, not references; used by mbedTLS on
        // the main loop only.
        unsafe {
            (
                core::ptr::addr_of_mut!((*parts).crt),
                core::ptr::addr_of_mut!((*parts).pk),
            )
        }
    }

    /// The kept identity, or a new one (kept where `sealer` can seal).
    /// `ERR_STATE` where a key is to be made and the random numbers are not
    /// strong; `ERR_NO_MEMORY`; mbedTLS's code otherwise.
    pub fn load_or_make(storage: &dyn Storage, sealer: Option<&dyn Sealer>) -> Result<Self, i32> {
        let mut identity = Self {
            parts: zeroed().ok_or(ERR_NO_MEMORY)?,
            fingerprint: [0; 32],
        };
        let parts = identity.parts.get();
        // SAFETY: the zeroed contexts' `init` first, so that `Drop` frees them
        // after any failure; the key's type is set up before it is used.
        let keypair = unsafe {
            mbedtls_pk_init(core::ptr::addr_of_mut!((*parts).pk));
            mbedtls_x509_crt_init(core::ptr::addr_of_mut!((*parts).crt));
            check(mbedtls_pk_setup(
                core::ptr::addr_of_mut!((*parts).pk),
                mbedtls_pk_info_from_type(mbedtls_pk_type_t_MBEDTLS_PK_ECKEY),
            ))?;
            // An EC key's context is its key pair (`mbedtls_pk_ec`).
            (*parts).pk.private_pk_ctx.cast::<mbedtls_ecp_keypair>()
        };
        let kept = kept_key(storage, sealer, keypair);
        if !kept {
            make_key(storage, sealer, keypair)?;
        }
        let mut point = [0u8; POINT];
        let mut len = 0usize;
        // SAFETY: the key pair set up above; `point` has room for its length.
        check(unsafe {
            mbedtls_ecp_write_public_key(
                keypair,
                MBEDTLS_ECP_PF_UNCOMPRESSED as c_int,
                &mut len,
                point.as_mut_ptr(),
                point.len(),
            )
        })?;
        if len != POINT {
            return Err(ERR_INVALID);
        }
        let certificate = match read(storage, CERT_FILE) {
            Some(der) if kept && self_signed::is_for(&der, &point) => der,
            _ => {
                let der = identity.sign(&point)?;
                if storage.write(CERT_FILE, &der).is_err() {
                    log::warn!("tls-server: certificate not kept");
                }
                der
            }
        };
        // SAFETY: the certificate context set up above; mbedTLS copies the DER.
        check(unsafe {
            mbedtls_x509_crt_parse_der(
                core::ptr::addr_of_mut!((*parts).crt),
                certificate.as_ptr(),
                certificate.len(),
            )
        })?;
        let fingerprint = self_signed::fingerprint(&certificate);
        log::info!(
            "tls-server: identity {} ({})",
            hex8(&fingerprint),
            if kept { "kept" } else { "new" }
        );
        identity.fingerprint = fingerprint;
        Ok(identity)
    }

    /// A certificate for `point`, signed with the key.
    fn sign(&self, point: &[u8; POINT]) -> Result<Vec<u8>, i32> {
        let mut serial = [0u8; 8];
        esp_hal::rng::Rng::new().read(&mut serial);
        let tbs = self_signed::to_be_signed(&serial, point);
        let hash = paperpaw_digest::sha256::digest(&tbs);
        let mut signature = [0u8; SIGNATURE_MAX];
        let mut len = 0usize;
        let (_, pk) = self.own();
        // SAFETY: the key set up in `load_or_make`; the buffers are as long as
        // given.
        check(unsafe {
            mbedtls_pk_sign(
                pk,
                mbedtls_md_type_t_MBEDTLS_MD_SHA256,
                hash.as_ptr(),
                hash.len(),
                signature.as_mut_ptr(),
                signature.len(),
                &mut len,
                Some(crate::tls::random),
                core::ptr::null_mut(),
            )
        })?;
        let signature = signature.get(..len).ok_or(ERR_INVALID)?;
        Ok(self_signed::certificate(&tbs, signature))
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        let parts = self.parts.get();
        // SAFETY: the contexts set up in `load_or_make` (their `init` ran
        // before anything could fail), freed once; freeing wipes the key.
        unsafe {
            mbedtls_pk_free(core::ptr::addr_of_mut!((*parts).pk));
            mbedtls_x509_crt_free(core::ptr::addr_of_mut!((*parts).crt));
        }
    }
}

/// Reads the kept key into `keypair`; `false` where there is none that opens.
fn kept_key(
    storage: &dyn Storage,
    sealer: Option<&dyn Sealer>,
    keypair: *mut mbedtls_ecp_keypair,
) -> bool {
    let (Some(sealer), Some(sealed)) = (sealer, read(storage, KEY_FILE)) else {
        return false;
    };
    let mut scalar = [0u8; SCALAR];
    let opened = sealer.open(AAD, &sealed, &mut scalar) == Ok(SCALAR);
    // SAFETY: the key pair of the caller's key context; `scalar` is 32 bytes.
    let read = opened
        && unsafe {
            mbedtls_ecp_read_key(
                mbedtls_ecp_group_id_MBEDTLS_ECP_DP_SECP256R1,
                keypair,
                scalar.as_ptr(),
                SCALAR,
            ) == 0
                && mbedtls_ecp_keypair_calc_public(
                    keypair,
                    Some(crate::tls::random),
                    core::ptr::null_mut(),
                ) == 0
        };
    wipe(&mut scalar);
    if !read {
        log::warn!("tls-server: kept key does not open; a new one is made");
    }
    read
}

/// Makes a new key in `keypair` and keeps it sealed where it can.
fn make_key(
    storage: &dyn Storage,
    sealer: Option<&dyn Sealer>,
    keypair: *mut mbedtls_ecp_keypair,
) -> Result<(), i32> {
    if !crate::entropy::strong() {
        return Err(ERR_STATE);
    }
    // SAFETY: the key pair of the caller's key context.
    check(unsafe {
        mbedtls_ecp_gen_key(
            mbedtls_ecp_group_id_MBEDTLS_ECP_DP_SECP256R1,
            keypair,
            Some(crate::tls::random),
            core::ptr::null_mut(),
        )
    })?;
    let Some(sealer) = sealer else {
        log::warn!("tls-server: nothing seals here; the key lasts this start");
        return Ok(());
    };
    let mut scalar = [0u8; SCALAR];
    let mut len = 0usize;
    // SAFETY: the key pair made above; `scalar` is 32 bytes.
    let written =
        unsafe { mbedtls_ecp_write_key_ext(keypair, &mut len, scalar.as_mut_ptr(), SCALAR) };
    let mut sealed = [0u8; FILE_MAX];
    let kept = (written == 0 && len == SCALAR)
        .then(|| sealer.seal(AAD, &scalar, &mut sealed))
        .and_then(Result::ok)
        .is_some_and(|n| storage.write(KEY_FILE, &sealed[..n]).is_ok());
    wipe(&mut scalar);
    if !kept {
        log::warn!("tls-server: key not kept; it lasts this start");
    }
    Ok(())
}

/// A kept file of at most [`FILE_MAX`] bytes.
fn read(storage: &dyn Storage, path: &str) -> Option<Vec<u8>> {
    let size = usize::try_from(storage.size(path).ok()?).ok()?;
    if size == 0 || size > FILE_MAX {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    (storage.read_at(path, 0, &mut bytes).ok()? == size).then_some(bytes)
}

/// The contexts, zeroed in place, or `None` without the memory.
fn zeroed() -> Option<Box<UnsafeCell<Parts>>> {
    let layout = core::alloc::Layout::new::<UnsafeCell<Parts>>();
    // SAFETY: a zeroed allocation of the layout of `Parts`, plain C structs
    // for which zero is their state before their `init`; owned by the box.
    unsafe {
        let ptr = alloc::alloc::alloc_zeroed(layout).cast::<UnsafeCell<Parts>>();
        (!ptr.is_null()).then(|| Box::from_raw(ptr))
    }
}

fn check(code: c_int) -> Result<(), i32> {
    if code == 0 { Ok(()) } else { Err(code) }
}

/// The first bytes of a hash, for the log.
fn hex8(hash: &[u8; 32]) -> alloc::string::String {
    hash[..4]
        .iter()
        .map(|b| alloc::format!("{b:02x}"))
        .collect()
}

/// A server session in `slot` with `identity`.
pub fn session(
    identity: alloc::rc::Rc<Identity>,
    slot: crate::tls_slots::Slot,
) -> Result<crate::tls::Session, crate::tls::Error> {
    crate::tls::Session::server(identity, slot)
}
