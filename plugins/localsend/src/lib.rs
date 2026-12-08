//! LocalSend: receive books and files from the LocalSend apps on a phone or
//! a computer. While its screen is open the reader is a LocalSend receiver
//! (protocol v2, plain HTTP); each offer is shown with Accept and Decline.
//! Books go into the library, other files to `Received/` on the card.

// What goes wrong with the user's data is told, never dropped unseen:
// a result left unread says why (see CONTRIBUTING.md).
#![deny(clippy::let_underscore_must_use)]
#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

#[path = "../declarations.rs"]
#[allow(
    dead_code,
    reason = "the build script and the declaration test also use the builders"
)]
pub mod declarations;
pub mod formats;
mod native_entry;
/// The interface-7 plugin.
pub mod native_plugin;
pub mod protocol;

#[cfg(feature = "linked")]
pub use native_entry::NATIVE_ENTRY;
