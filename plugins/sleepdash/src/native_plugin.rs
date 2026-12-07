//! The interface-7 Sleepdash. The sleep screen (offered to the slot
//! `core.sleep`, chosen in the sleep settings) shows `sleep.png` from the
//! plugin's data folder, which the host decodes and draws (`image_prepare`,
//! `draw_image`); nothing of the picture is in this plugin's memory.
//!
//! When the sleep screen opens it fetches the picture anew where the last
//! one is older than [`FRESH_MS`] (or there is none), and asks to be shown
//! again *online* (`wake_online`) when the schedule says. Where the network
//! is not up as the device falls asleep (a press of the power button with
//! Wi-Fi off), the request waits for it and the device sleeps; so with a
//! picture due it asks to be shown again online in a minute, and the quiet
//! start of that wake brings Wi-Fi up, fetches, draws and asks for the
//! schedule's time. A picture that cannot be fetched leaves the last one.
use alloc::string::String;
use alloc::vec::Vec;

use paperpaw_sdk::{
    Color, Rect,
    native::{
        Error, Host, Plugin,
        callbacks::{DrawFrame, DrawPurpose, Input},
        commands::{CommandSender, RedrawMode},
        events::{Event, Incoming, kinds},
        image::{ImageId, ImageReady, ImageStatus, ImageStyle, PrepareImage, PrepareRoot},
        net::{FileRoot, HttpDone, Net, REPLY, REQUEST_INPUT, Request},
        registrations,
        reply::Reply,
        settings::{self, SettingValue},
        snapshot::capture_snapshot,
    },
};
use paperpaw_ui_kit::{
    geometry,
    mem::buffer,
    paint, read_event,
    widget::{Align, Cx, text::Wrapped},
};

use crate::declarations::{EVENTS_TOKEN, GROUP, HTTP_TOKEN, SLEEP, UNITS};
use crate::schedule;
use crate::url::{Query, picture_url};

mod image {
    include!(concat!(env!("OUT_DIR"), "/sleepdash_declarations.rs"));
}

/// The picture in the plugin's data folder (the host stages a download
/// beside it and renames it: a failed fetch leaves the last one).
const PICTURE: &str = "sleep.png";
/// A picture fetched this recently is not fetched again at a sleep.
const FRESH_MS: u64 = 15 * 60 * 1000;
/// With a picture due that could not be fetched as the device fell asleep:
/// shown again online this soon (the least the host takes).
const SOON_MS: u32 = paperpaw_sdk::native::commands::SHOW_AGAIN_MIN_MS;
/// How long the request may take. Within the wait of a quiet start, so that
/// its end (and the schedule's time asked then) comes before the power goes.
const REQUEST_MS: u32 = 30_000;

const URL: &str = "sleepdash.url";
const TOKEN: &str = "sleepdash.token";
const LATITUDE: &str = "sleepdash.latitude";
const LONGITUDE: &str = "sleepdash.longitude";
const UNITS_KEY: &str = "sleepdash.units";
const EVERY: &str = "sleepdash.every";
const AT: &str = "sleepdash.at";

/// The interface-7 Sleepdash.
#[derive(Debug, Default)]
pub struct NativeSleepdash {
    net: Option<Net>,
    /// A request for the picture is under way.
    fetching: bool,
    /// When the last picture came (the host's clock), this run.
    fetched_at: Option<u64>,
    /// The picture decoded, with the cookie it was asked for.
    held: Option<ImageId>,
    /// The cookie of the picture asked for and not yet answered.
    asked: Option<u32>,
    cookie: u32,
    sleep_open: bool,
}

impl Plugin for NativeSleepdash {
    fn make(host: &Host<'_>) -> Result<Self, Error> {
        for batch in image::SETTINGS
            .iter()
            .chain(image::SCREENS)
            .chain(image::NAVIGATION)
            .chain(image::EVENTS)
        {
            registrations::submit(host, batch)?;
        }
        Ok(Self::default())
    }

    fn event(
        &mut self,
        host: &Host<'_>,
        token: u32,
        incoming: Incoming<'_>,
        _reply: &mut Reply<'_>,
    ) -> Result<(), Error> {
        let Some(event) = read_event!(incoming; kinds::HttpDone, kinds::Started, kinds::ImageReady, kinds::ScreenOpened, kinds::ScreenClosed)
        else {
            return Ok(());
        };
        match event {
            Event::HttpDone(done) if token == HTTP_TOKEN => self.request_done(host, &done),
            // The last picture is decoded while the device is awake, so the
            // first frame of a sleep has it.
            Event::Started { .. } if token == EVENTS_TOKEN => {
                self.ask(host);
                Ok(())
            }
            Event::ImageReady(ready) => self.image_ready(host, &ready),
            Event::ScreenOpened { now_ms, .. } if token == SLEEP => self.sleep_opened(host, now_ms),
            Event::ScreenClosed { .. } if token == SLEEP => {
                self.sleep_open = false;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn draw(&mut self, host: &Host<'_>, token: u32, mut frame: DrawFrame<'_>) -> Result<(), Error> {
        match (frame.purpose, token) {
            (DrawPurpose::Screen, SLEEP) => self.draw_sleep(host, &mut frame),
            _ => Err(Error::Unsupported),
        }
    }

    fn input(
        &mut self,
        _host: &Host<'_>,
        _token: u32,
        _input: Input<'_>,
    ) -> Result<paperpaw_sdk::Handled, Error> {
        Ok(paperpaw_sdk::Handled::No)
    }
}

fn text_setting(host: &Host<'_>, key: &str) -> String {
    let mut scratch = [0; 600];
    match settings::read_setting(host, key, &mut scratch) {
        Ok(SettingValue::Text(text)) => String::from(text),
        _ => String::new(),
    }
}

fn redraw(host: &Host<'_>) {
    let mut scratch = [0; 64];
    // A refusal leaves the frame drawn as it is.
    CommandSender::new(host, &mut scratch)
        .queue_redraw(RedrawMode::Full)
        .ok();
}

fn release_image(host: &Host<'_>, image: ImageId) {
    let mut scratch = [0; 64];
    // A refusal leaves it with the host, which ends it with the plugin.
    CommandSender::new(host, &mut scratch)
        .image_release(image)
        .ok();
}

impl NativeSleepdash {
    /// The sleep screen opened (the device falls asleep, or a timer woke it
    /// to show it again): fetch where due, and ask for the next wake.
    fn sleep_opened(&mut self, host: &Host<'_>, now_ms: u64) -> Result<(), Error> {
        self.sleep_open = true;
        if self.held.is_none() {
            self.ask(host);
        }
        let due = self
            .fetched_at
            .is_none_or(|at| now_ms.saturating_sub(at) >= FRESH_MS);
        if !due {
            Self::wake_by_schedule(host);
            return Ok(());
        }
        match self.fetch(host) {
            // Fetched now if the network is up; else the wake soon brings it.
            Ok(()) => Self::wake_in(host, SOON_MS),
            // No server set: nothing to wake for.
            Err(Error::NotFound) => {}
            Err(_) => Self::wake_by_schedule(host),
        }
        Ok(())
    }

    /// Starts the request for the picture, saved to [`PICTURE`].
    fn fetch(&mut self, host: &Host<'_>) -> Result<(), Error> {
        if self.fetching {
            return Ok(());
        }
        let (server, token, latitude, longitude, units) = (
            text_setting(host, URL),
            text_setting(host, TOKEN),
            text_setting(host, LATITUDE),
            text_setting(host, LONGITUDE),
            text_setting(host, UNITS_KEY),
        );
        let units = if units == UNITS[1] { "metric" } else { "us" };
        let url = picture_url(&Query {
            server: &server,
            token: &token,
            latitude: &latitude,
            longitude: &longitude,
            units,
        })
        .ok_or(Error::NotFound)?;
        if self.net.is_none() {
            self.net = Some(Net::open(host)?);
        }
        let net = self.net.as_ref().ok_or(Error::State)?;
        let request = Request::get(HTTP_TOKEN, &url)?
            .save_to(FileRoot::Data, PICTURE)?
            .timeout_ms(REQUEST_MS)?
            .max_file(1 << 20)?;
        let mut input = buffer(REQUEST_INPUT)?;
        let mut out = buffer(REPLY)?;
        net.request(host, &request, &mut input, &mut out)?;
        self.fetching = true;
        Ok(())
    }

    fn request_done(&mut self, host: &Host<'_>, done: &HttpDone) -> Result<(), Error> {
        self.fetching = false;
        if done.succeeded() && done.saved() {
            self.fetched_at = Some(done.now_ms());
            // The new picture replaces the one held once it is decoded.
            self.ask(host);
        }
        // Either way: the next fetch at the schedule's time, not a retry
        // each minute.
        if self.sleep_open {
            Self::wake_by_schedule(host);
        }
        Ok(())
    }

    /// Asks the host to decode the picture on the card.
    fn ask(&mut self, host: &Host<'_>) {
        self.cookie = self.cookie.wrapping_add(1);
        let request = PrepareImage::new(PrepareRoot::Data, PICTURE, self.cookie);
        let Ok(mut scratch) = buffer(1024) else {
            return;
        };
        // None yet (`NotFound` comes as the answer) or no room now: the
        // screen says so, and the next fetch asks again.
        if CommandSender::new(host, &mut scratch)
            .image_prepare(&request)
            .is_ok()
        {
            self.asked = Some(self.cookie);
        }
    }

    fn image_ready(&mut self, host: &Host<'_>, ready: &ImageReady) -> Result<(), Error> {
        if self.asked != Some(ready.cookie()) {
            if let Some(image) = ready.image() {
                release_image(host, image);
            }
            return Ok(());
        }
        self.asked = None;
        match (ready.status(), ready.image()) {
            (ImageStatus::Ready, Some(image)) => {
                if let Some(old) = self.held.replace(image) {
                    release_image(host, old);
                }
                if self.sleep_open {
                    redraw(host);
                }
            }
            // None on the card yet, or a damaged one: the screen says so.
            (_, image) => {
                if let Some(image) = image {
                    release_image(host, image);
                }
            }
        }
        Ok(())
    }

    /// Asks to be shown again online `after_ms` from now. A device that
    /// cannot (`Unsupported`) shows the picture of the last sleep.
    fn wake_in(host: &Host<'_>, after_ms: u32) {
        let mut scratch = [0; 64];
        CommandSender::new(host, &mut scratch)
            .wake_online(after_ms)
            .ok();
    }

    /// Asks for the schedule's next time; none where it is off.
    fn wake_by_schedule(host: &Host<'_>) {
        let (every, at) = (text_setting(host, EVERY), text_setting(host, AT));
        let snapshot = capture_snapshot(host).ok();
        let now = snapshot.as_ref().and_then(|s| s.unix_seconds());
        let offset = snapshot.as_ref().and_then(|s| s.utc_offset_minutes());
        if let Some(seconds) = schedule::next_wake(&every, &at, now, offset) {
            Self::wake_in(host, seconds.saturating_mul(1000));
        }
    }

    /// The picture over white; or a few words where there is none yet.
    fn draw_sleep(&mut self, host: &Host<'_>, frame: &mut DrawFrame<'_>) -> Result<(), Error> {
        let area = frame.rect;
        frame.draw_canvas()?.fill_rectangle(area, Color::WHITE)?;
        if let Some(image) = self.held {
            // A picture the host refuses (an id it ended, no memory) leaves
            // the white.
            frame
                .draw_canvas()?
                .draw_image(image, area, ImageStyle::new().grays())
                .ok();
            return Ok(());
        }
        let rect = Rect::new(
            geometry::clamp_u16(i64::from(area.x)),
            geometry::clamp_u16(i64::from(area.y)),
            geometry::clamp_u16(i64::from(area.width)),
            geometry::clamp_u16(i64::from(area.height)),
        );
        let key = if self.fetching || self.asked.is_some() {
            "sleepdash.loading"
        } else {
            "sleepdash.none"
        };
        // Words that cannot be drawn leave the white.
        say(host, frame, rect, key).ok();
        Ok(())
    }
}

/// A few words in the middle of `rect`.
fn say(host: &Host<'_>, frame: &mut DrawFrame<'_>, rect: Rect, key: &str) -> Result<(), Error> {
    let mut cx = Cx::open(host, GROUP)?;
    let text = cx.tr(key)?;
    let style = cx.style();
    let (ink, size, margin) = (style.ink, style.text, style.margin);
    let width = rect.width.saturating_sub(margin.saturating_mul(2));
    let line = geometry::line_px(&cx.font, size)?;
    let wrapped = Wrapped::new(
        &cx.font,
        &text,
        size,
        (width, line.saturating_mul(6)),
        false,
    )?;
    let height = wrapped.height(&cx.font)?;
    let top = rect
        .y
        .saturating_add(rect.height.saturating_sub(height) / 2);
    let mut out = Vec::new();
    wrapped.draw(
        &mut out,
        &cx.font,
        Rect::new(rect.x.saturating_add(margin), top, width, height),
        Align::Center,
        ink,
    )?;
    paint::replay(frame, &cx.font, out.iter())
}
