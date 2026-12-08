//! General cryptographic primitives the host runs (`core.crypto`,
//! `docs/abi/crypto.md`): AES-CBC in chunks and RSA with keys the plugin
//! passes. The host keeps nothing between calls. Hashes are not here: hash in
//! plugin code.
//!
//! Every call writes its result into the caller's `out` and returns the part
//! that holds it. Call [`wipe`] on buffers that held keys or plain text.
pub use super::secrets::wipe;
use super::wire::services_wire::core_crypto_v1 as schema;
use super::{Error, Host, declare::records_wire as wire, services::Service};

/// The largest AES chunk, in bytes: whole 16-byte blocks.
pub const AES_CHUNK_MAX: usize = wire::SERVICE_CRY_AES_DATA_MAX_BYTES;
/// The largest RSA input, in bytes (a 4096-bit modulus).
pub const RSA_MAX: usize = wire::SERVICE_CRY_RSA_PRIVATE_DATA_MAX_BYTES;
/// The input and output room every call needs.
pub const BUFFER: usize = 4096;

const OP_AES_CBC: u32 = 1;
const OP_RSA_PRIVATE: u32 = 2;
const OP_RSA_PUBLIC: u32 = 3;
const AES_DECRYPT: u32 = 1;
const RSA_DECRYPT: u32 = 1;
const RSA_SIGN_RAW: u32 = 2;

/// A service handle retaining no callback binding. Release it explicitly.
#[derive(Debug)]
#[must_use = "release the crypto service when finished"]
pub struct Crypto {
    service: Service,
}

impl Crypto {
    /// Open the metadata-declared crypto service.
    ///
    /// # Errors
    /// Returns schema, permission, availability or allocation refusals.
    pub fn open(host: &Host<'_>) -> Result<Self, Error> {
        Service::open(host, schema::KEY, schema::MAJOR, 0).map(|service| Self { service })
    }

    /// Release this handle using the current callback's host.
    ///
    /// # Errors
    /// Returns the host's stale-handle or resource refusal.
    pub fn release(self, host: &Host<'_>) -> Result<(), Error> {
        self.service.release(host)
    }

    /// AES-CBC over `data` (whole blocks, at most [`AES_CHUNK_MAX`]) with a
    /// 16, 24 or 32-byte key. No padding is added or removed. To run a longer
    /// text, pass the last cipher-text block of one chunk as the next IV.
    /// `input` and `out` are the call's buffers ([`BUFFER`] bytes each); the
    /// result borrows `out`.
    ///
    /// # Errors
    /// `Invalid` for odd shapes; otherwise the host's refusal.
    #[allow(
        clippy::too_many_arguments,
        reason = "the call's buffers are the caller's"
    )]
    pub fn aes_cbc<'a>(
        &self,
        host: &Host<'_>,
        decrypt: bool,
        key: &[u8],
        iv: &[u8; 16],
        data: &[u8],
        input: &mut [u8],
        out: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let row = wire::ServiceCryAes {
            flags: if decrypt { AES_DECRYPT } else { 0 },
            key,
            iv,
            data,
        };
        self.call(host, OP_AES_CBC, &row, input, out)
    }

    /// PKCS#1 v1.5 decryption of `data` with `key`, a DER private key (PKCS#8
    /// or PKCS#1).
    ///
    /// # Errors
    /// `Invalid` for a key that does not parse or a padding that does not
    /// check; otherwise the host's refusal.
    pub fn rsa_decrypt<'a>(
        &self,
        host: &Host<'_>,
        key: &[u8],
        data: &[u8],
        input: &mut [u8],
        out: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let row = wire::ServiceCryRsaPrivate {
            op: RSA_DECRYPT,
            key,
            data,
        };
        self.call(host, OP_RSA_PRIVATE, &row, input, out)
    }

    /// A PKCS#1 v1.5 signature with `key` over `data` exactly as given: no
    /// `DigestInfo` is added, so pass one yourself where a protocol wants it.
    ///
    /// # Errors
    /// As [`Self::rsa_decrypt`].
    pub fn rsa_sign_raw<'a>(
        &self,
        host: &Host<'_>,
        key: &[u8],
        data: &[u8],
        input: &mut [u8],
        out: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let row = wire::ServiceCryRsaPrivate {
            op: RSA_SIGN_RAW,
            key,
            data,
        };
        self.call(host, OP_RSA_PRIVATE, &row, input, out)
    }

    /// PKCS#1 v1.5 encryption of `data` to `key`, a DER X.509 certificate or
    /// a DER SubjectPublicKeyInfo.
    ///
    /// # Errors
    /// `Invalid` for a key that does not parse; `State` while the device has
    /// no strong random source; otherwise the host's refusal.
    pub fn rsa_encrypt<'a>(
        &self,
        host: &Host<'_>,
        key: &[u8],
        data: &[u8],
        input: &mut [u8],
        out: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let row = wire::ServiceCryRsaPublic { key, data };
        self.call(host, OP_RSA_PUBLIC, &row, input, out)
    }

    fn call<'a>(
        &self,
        host: &Host<'_>,
        op: u32,
        record: &dyn wire::WireEncode,
        input: &mut [u8],
        out: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let cap = self.service.max_reply(op).ok_or(Error::Unsupported)?;
        let encoded = wire::records_encode_of(&[record], input).map_err(Error::from_status)?;
        let result = self.service.call(host, op, &input[..encoded], out);
        // The input held the key and the data.
        wipe(&mut input[..encoded]);
        let n = match result {
            Ok(n) if n <= cap && n <= out.len() => n,
            Ok(_) => {
                wipe(out);
                return Err(Error::Invalid);
            }
            Err(error) => {
                wipe(out);
                return Err(error);
            }
        };
        let out: &'a [u8] = out;
        let raw = wire::RawRecord::one(&out[..n]).map_err(Error::from_status)?;
        if raw.tag() != wire::SERVICE_CRY_BYTES_TAG {
            return Err(Error::Invalid);
        }
        let reply: wire::ServiceCryBytes<'a> = raw.decode().map_err(Error::from_status)?;
        Ok(reply.data)
    }
}
