//! The real plugin on the scripted host: it registers what it declares.
//! (The scripted host has no storage, so the receiving itself is tried in
//! the protocol's tests and on the device.)
#![cfg(feature = "linked")]
#![allow(clippy::unwrap_used, reason = "test assertions")]
use paperpaw_plugin_localsend::NATIVE_ENTRY;
use paperpaw_scripted_host::ScriptedHost;

#[test]
fn the_plugin_registers_what_it_declares() {
    let host = ScriptedHost::new();
    host.add_catalogs_in("i18n").unwrap();
    let _p = host.load(NATIVE_ENTRY.entry()).unwrap();
    // The screen, the navigation and the events.
    assert_eq!(host.registrations().len(), 3);
}
