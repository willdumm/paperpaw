//! Sleepdash: a picture of the weather and the tides, made by the user's own
//! server, as the sleep screen. The device fetches it as it goes to sleep and
//! asks to be woken on a schedule to fetch it again (`schedule`): where the
//! device can (`WAKE_ONLINE`, the X4 Classic), a timer ends its deep sleep,
//! the sleep screen opens anew with the network there for it, fetches, draws
//! and asks again.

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
mod native_entry;
/// The interface-7 plugin.
pub mod native_plugin;
pub mod schedule;
pub mod url;

#[cfg(feature = "linked")]
pub use native_entry::NATIVE_ENTRY;
