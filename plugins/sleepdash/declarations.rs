//! What Sleepdash declares: its settings (the server, the place, the units,
//! the schedule and the token), the sleep screen offered to the slot
//! `core.sleep`, and the events it reads.
use paperpaw_sdk::native::declare::{
    Declarations, DeclareError, EventKind, GroupDecl, Instances, Kind, ScreenDecl, SlotOfferDecl,
    SpecDecl,
};

/// The end of the request for the picture.
pub const HTTP_TOKEN: u32 = 1;
/// The start, and the host's answers to a picture asked for.
pub const EVENTS_TOKEN: u32 = 2;
/// The sleep screen.
pub const SLEEP: u32 = 10;

/// The sleep screen's full id (and the value of `sleep.show` that chooses it).
pub const SLEEP_SCREEN: &str = "sleepdash.sleep";
/// The settings' group.
pub const GROUP: &str = "sleepdash.group";
/// The units the server draws in (its `units` parameter).
pub const UNITS: [&str; 2] = ["sleepdash.units.us", "sleepdash.units.metric"];

/// The settings.
pub fn settings<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    let mut group = GroupDecl::new("group", "sleepdash.title");
    group.order = 64;
    d.group(group)?;
    for (name, default, advanced) in [
        ("url", "", false),
        ("latitude", "", false),
        ("longitude", "", false),
        ("every", "4h", false),
        ("at", "", false),
        ("token", "", true),
    ] {
        let mut spec = SpecDecl::new(
            name,
            Kind::Text(default),
            GROUP,
            match name {
                "url" => "sleepdash.setting.url",
                "latitude" => "sleepdash.setting.latitude",
                "longitude" => "sleepdash.setting.longitude",
                "every" => "sleepdash.setting.every",
                "at" => "sleepdash.setting.at",
                _ => "sleepdash.setting.token",
            },
        );
        spec.help = match name {
            "url" => "sleepdash.setting.url.help",
            "latitude" | "longitude" => "sleepdash.setting.place.help",
            "every" => "sleepdash.setting.every.help",
            "at" => "sleepdash.setting.at.help",
            _ => "sleepdash.setting.token.help",
        };
        spec.advanced = advanced;
        spec.kept_on_reset = true;
        d.spec(spec)?;
    }
    let mut units = SpecDecl::new(
        "units",
        Kind::Choice {
            default: UNITS[0],
            choices: &UNITS,
        },
        GROUP,
        "sleepdash.setting.units",
    );
    units.help = "sleepdash.setting.units.help";
    d.spec(units)?;
    d.submit()?;
    Ok(())
}

/// The sleep screen: the picture has the whole screen.
pub fn screens<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    d.screen(
        ScreenDecl::new("sleep", SLEEP_SCREEN, SLEEP)
            .instances(Instances::Single)
            .hints_hidden(),
    )?;
    d.submit()?;
    Ok(())
}

/// The sleep screen offered to the slot `core.sleep` below the sleep
/// plugin's own, with its place among the choices of `sleep.show`.
pub fn navigation<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    let mut offer = SlotOfferDecl::new("core.sleep", SLEEP_SCREEN);
    offer.priority = -1;
    d.slot_offer(offer)?;
    d.setting_choice("sleep.show", SLEEP_SCREEN, SLEEP_SCREEN)?;
    d.submit()?;
    Ok(())
}

/// The events: the end of a request (a request is refused without the
/// subscription), the start and the pictures asked for.
pub fn events<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    d.subscribe_event(EventKind::HttpDone, HTTP_TOKEN)?;
    d.submit()?;
    for kind in [EventKind::Started, EventKind::ImageReady] {
        d.subscribe_event(kind, EVENTS_TOKEN)?;
    }
    d.submit()?;
    Ok(())
}
