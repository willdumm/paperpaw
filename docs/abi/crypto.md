# Interface 7 family CRY: general cryptographic primitives

Records: `abi/services/core.crypto@1.def`, records `service.cry_*` (1184-1187).

## 0. Scope

- **One service, `core.crypto` (major 1)**: the primitives that are large or slow in plugin code,
  run by the host (mbedTLS on the X4 family, which the firmware links for TLS anyway). A plugin
  that speaks a protocol (a sync service, a content licence) does the protocol itself and calls
  these for the arithmetic.
- **Stateless.** Every call carries its key; the host keeps nothing between calls, logs nothing of
  the inputs, and wipes the buffers that held a key or plain text. Keeping a key is the plugin's
  business (`core.secrets`).
- **Not here:** hashes (one call carries at most 4 KiB, and SHA-1/SHA-2 are a few KiB of plugin
  code), random bytes (`core.secrets` op 5), key generation, TLS (`core.sockets`).
- No feature is needed: the service reaches nothing but its inputs.

## 1. Ops

| Op | Name | Input | Reply | Notes |
| --- | --- | --- | --- | --- |
| 1 | `aes_cbc` | `cry_aes` | `cry_bytes` | one chunk of AES-CBC, no padding |
| 2 | `rsa_private` | `cry_rsa_private` | `cry_bytes` | PKCS#1 v1.5 decrypt, or sign as given |
| 3 | `rsa_public` | `cry_rsa_public` | `cry_bytes` | PKCS#1 v1.5 encrypt |

All are queries with `bound: none`.

### 1.1 `aes_cbc`

`cry_aes`: `flags` (bit 0 `decrypt`; other bits `ERR_UNSUPPORTED`), `key` (16, 24 or 32 bytes),
`iv` (16 bytes), `data` (1 to 3,584 bytes, whole 16-byte blocks). Anything else is `ERR_INVALID`.
The reply's `data` has the same length. No padding is added or checked: the caller strips PKCS#7
itself. A longer text runs in chunks, the last cipher-text block of one chunk being the next IV.

### 1.2 `rsa_private`

`cry_rsa_private`: `op` (1 decrypt, 2 sign; others `ERR_UNSUPPORTED`), `key` (a DER private key,
PKCS#8 or PKCS#1, at most 1,600 bytes), `data` (1 to 512 bytes).

- **Decrypt:** PKCS#1 v1.5 (type 2). The reply is the message.
- **Sign:** a PKCS#1 v1.5 signature (type 1) over `data` exactly as given. No `DigestInfo` is
  added; a protocol that wants one passes it in `data`. The reply is the signature, as long as
  the modulus.

A key that does not parse, data too long for the modulus, or a padding that does not check is
`ERR_INVALID`.

### 1.3 `rsa_public`

`cry_rsa_public`: `key` (a DER X.509 certificate, or a DER SubjectPublicKeyInfo, at most 2,048
bytes), `data` (at most 512 bytes). PKCS#1 v1.5 encryption (type 2) with padding from the device's
random source; while that source is not fully random (`strong`, `secrets.md` 2.5) the call is
`ERR_STATE`. The reply is the cipher text, as long as the modulus.

## 2. SDK

`paperpaw_sdk::native::crypto::Crypto`: `open`, `aes_cbc`, `rsa_decrypt`, `rsa_sign_raw`,
`rsa_encrypt`, `release`. Each call takes the caller's input and output buffers (4 KiB each) and
returns the result borrowed from the output; the input buffer is wiped after the call.

## 3. Devices

| Device | Backend |
| --- | --- |
| X4, X3, X4 Pro, X4 Classic | mbedTLS (`shells/xteink/src/crypto.rs`) |
| desktop emulator, Android | not wired yet: `ERR_UNSUPPORTED` |
