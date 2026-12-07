//! The real plugin on the scripted host: it registers what it declares, and
//! its sleep screen, opened as the device falls asleep, fetches the picture
//! to its data folder and asks to be shown again online (soon, as the fetch
//! may wait for a network); the fetch's end asks for the schedule's time.
#![cfg(feature = "linked")]
#![allow(clippy::unwrap_used, reason = "test assertions")]
use paperpaw_core::native_host::commands::{WireCommand, commands_decode};
use paperpaw_core::native_host::environment::SettingValueRef;
use paperpaw_core::native_host::registrations::{
    EventHttpDone, EventScreenOpened, Record, ServiceNetStarted, record_encode_one, records_decode,
};
use paperpaw_plugin_sleepdash::{
    NATIVE_ENTRY,
    declarations::{HTTP_TOKEN, SLEEP},
};
use paperpaw_scripted_host::{Callback, ScriptedHost, event_batch};
use std::cell::RefCell;
use std::rc::Rc;

type Requests = Rc<RefCell<Vec<String>>>;

fn world(host: &ScriptedHost) -> Requests {
    host.add_catalogs_in("i18n").unwrap();
    let requests = Requests::default();
    let seen = requests.clone();
    host.service("core.net", 1, 0, move |op, input| {
        let batch = records_decode(input).map_err(|_| -1)?;
        match (op, batch.iter().next()) {
            (1, Some(Record::ServiceNetRequest(request))) => {
                seen.borrow_mut().push(request.url.to_string());
                let id = u32::try_from(seen.borrow().len()).unwrap();
                let mut out = vec![0; 64];
                let used = record_encode_one(
                    &Record::ServiceNetStarted(ServiceNetStarted { id }),
                    &mut out,
                )
                .unwrap();
                out.truncate(used);
                Ok(out)
            }
            (2, _) => Ok(Vec::new()),
            _ => Err(-1),
        }
    });
    requests
}

/// The `after_ms` of every `command.show_again` the callback sent online.
fn wakes(callback: &Callback) -> Vec<u32> {
    let mut out = Vec::new();
    for batch in &callback.batches {
        for command in commands_decode(batch).unwrap().iter() {
            if let WireCommand::ShowAgain {
                after_ms, flags, ..
            } = command
                && flags & 1 == 1
            {
                out.push(after_ms);
            }
        }
    }
    out
}

fn opened(p: &paperpaw_scripted_host::Plugin<'_>) -> Callback {
    p.event(
        SLEEP,
        &event_batch(&Record::EventScreenOpened(EventScreenOpened {
            now_ms: 1_000,
            screen: "sleepdash.sleep",
            instance: 2,
            slot: "core.sleep",
            flags: 0,
            handover: 0,
            params: 0,
            text_bytes: 0,
        }))
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn the_plugin_registers_what_it_declares() {
    let host = ScriptedHost::new();
    host.add_catalogs_in("i18n").unwrap();
    let _p = host.load(NATIVE_ENTRY.entry()).unwrap();
    // Settings, screens, navigation, and the events in two batches.
    assert_eq!(host.registrations().len(), 5);
}

#[test]
fn the_sleep_screen_fetches_and_asks_to_be_woken() {
    let host = ScriptedHost::new();
    let requests = world(&host);
    host.set_setting(
        "sleepdash.url",
        SettingValueRef::Text("https://dash.example.dev/"),
    );
    host.set_setting("sleepdash.token", SettingValueRef::Text("t"));
    host.set_setting("sleepdash.every", SettingValueRef::Text("4h"));
    let p = host.load(NATIVE_ENTRY.entry()).unwrap();
    let open = opened(&p);
    assert_eq!(open.status, 0, "{open:?}");
    assert_eq!(
        *requests.borrow(),
        ["https://dash.example.dev/sleep.png?token=t&units=us"]
    );
    assert_eq!(
        wakes(&open),
        [60_000],
        "soon: the fetch may wait for a network"
    );
    let done = p
        .event(
            HTTP_TOKEN,
            &event_batch(&Record::EventHttpDone(EventHttpDone {
                now_ms: 5_000,
                id: 1,
                token: HTTP_TOKEN,
                status: 200,
                reason: 0,
                flags: 4,
                body_len: 0,
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(done.status, 0, "{done:?}");
    assert_eq!(wakes(&done), [4 * 3600 * 1000], "the schedule's time");
    // Open again within a quarter of an hour: no fetch, the schedule's time.
    let again = opened(&p);
    assert_eq!(requests.borrow().len(), 1);
    assert_eq!(wakes(&again), [4 * 3600 * 1000]);
}

#[test]
fn without_a_server_nothing_is_fetched_or_woken_for() {
    let host = ScriptedHost::new();
    let requests = world(&host);
    let p = host.load(NATIVE_ENTRY.entry()).unwrap();
    let open = opened(&p);
    assert_eq!(open.status, 0, "{open:?}");
    assert!(requests.borrow().is_empty());
    assert!(wakes(&open).is_empty());
}
