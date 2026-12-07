//! The PaperPaw kernel.
//!
//! The kernel hosts plugins and connects them: it keeps the registries of
//! contributions, resolves slots to screens, turns raw input into gestures
//! and actions through layered key maps, applies plugin commands and decides
//! how the e-ink panel is refreshed. It contains no product UI: even its own
//! contributions are registered as the `core` plugin.
//!
//! The kernel is *sans-I/O*: shells feed it [`InputEvent`]s and time, and
//! execute the returned [`Effects`]. It never blocks, spawns threads or
//! talks to an operating system, so it runs unchanged on microcontrollers,
//! Linux, Android and in the browser.
//!
//! Drawing is separate from event handling: after a call whose effects
//! contain a refresh, the shell calls [`Kernel::render`], which draws what
//! changed and hands it over as rows of pixels: the whole region at once,
//! or band by band on devices that cannot hold a full frame in RAM
//! ([`KernelBuilder::frame_rows`]). The panel controller keeps the frame.
//!
//! ```ignore
//! let mut kernel = Kernel::builder(device).plugin(MyPlugin).build()?;
//! let mut effects = kernel.start(clock.now());
//! loop {
//!     if let Some((region, mode)) = effects.refresh() {
//!         kernel.render(&mut |top, rows| panel.write(top, rows));
//!         panel.refresh(region, mode);
//!     }
//!     arm_timer(effects.wake_at());
//!     effects = match wait_for_input_or_timer() {
//!         Input(event) => kernel.handle(clock.now(), event),
//!         Timer => kernel.tick(clock.now()),
//!     };
//! }
//! ```

#![no_std]

extern crate alloc;

mod abi7;
mod accessors;
mod areas;
pub mod ask;
mod awake;
#[cfg(feature = "bluetooth")]
mod bluetooth;
#[cfg(not(feature = "bluetooth"))]
#[path = "bluetooth_off.rs"]
mod bluetooth;
mod builder;
mod card;
mod card_wifi;
mod catalog_file;
mod code_plugin;
mod commands;
mod config;
mod core_plugin;
mod core_texts;
mod data_plugin;
mod developer_link;
mod developer_link_run;
mod drawing;
mod effects;
mod font_refresh;
mod free_count;
mod gestures;
mod gray_later;
pub mod hear;
mod hints;
mod host_screen;
/// LAB ONLY (#40): the page-turn lab's screen (feature `turn-lab`).
#[cfg(feature = "turn-lab")]
pub use host_screen::turn_lab;
mod hyphen_feed;
mod input;
mod input_filters;
mod io;
mod key_guard;
mod keymap;
pub mod kit;
mod language_seed;
mod library_walk;
mod lifecycle;
mod memory_notice;
mod meter;
pub mod native_host;
mod network;
mod notices;
mod place;
mod plugins;
mod reading_apps;
mod realtime;
mod recall;
mod refresh;
mod registry;
mod screen_look;
mod screen_names;
mod shell_asks;
mod show_again;
pub mod start_picture;
mod tap_layout;
pub use screen_names::ScreenNames;
mod room;
mod screen;
mod screens;
mod secrets_i6;
mod status_band;
mod turn;
pub use crate::place::Place;
pub use crate::turn::Turn;
mod tall_band;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(any(test, feature = "testing"))]
pub(crate) use testing::FakeSpec;
#[cfg(not(any(test, feature = "testing")))]
mod fake_spec_off;
#[cfg(not(any(test, feature = "testing")))]
pub(crate) use fake_spec_off::FakeSpec;
mod warning;
pub use hear::{Hear, Stepper};
pub use warning::{Warning, WarningSource};
#[cfg(test)]
mod tests;
mod timing;
mod work;

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use core::mem;

pub use crate::ask::{Ask, Asks};
use crate::kit::{action::Actions, menus::Menus, status::StatusItems};
pub use crate::turn::Output;
use paperpaw_graphics::{Framebuffer, GraphicsError};
use paperpaw_i18n::Translator;
use paperpaw_platform::{
    ButtonState, Color, DeviceInfo, FrameView, InputEvent, Instant, NoStorage, Point, PointerEvent,
    PointerPhase, Rect, RefreshMode, Storage, StorageError, SystemStatus,
};
use paperpaw_sdk::builtin::{
    CONFIG_FILE, GLOBAL_KEYMAP_LAYER, events, keymap_presets, params as builtin_params,
    settings as core_settings, slots,
};
use paperpaw_sdk::event::EventData;
use paperpaw_sdk::native::{Native, SafeMode};
use paperpaw_sdk::setting::{Setting, SettingType};
use paperpaw_sdk::{
    Capabilities, Direction, Fonts, Formats, Gesture, GestureKind, Handled, HintVisibility,
    Hyphenation, Id, Manifest, Metrics, Params, PluginInfo, PluginState, Plugins, RegisterError,
    RequiredFor, Settings, ShowsThrough,
};

pub use crate::builder::{KernelBuilder, KernelError, Staging};
pub use crate::card::CardTrouble;
pub use crate::code_plugin::{CodeFile, CodeLoader, NativeAdmission, code_to_load};
use crate::config::{mono_coverage, plugin_switches, read_config};
use crate::core_plugin::CORE;
pub use crate::data_plugin::hyphenation::{ManifestRefusal, hyphenation_tables};
pub use crate::developer_link::PREFIX as DEVELOPER_PREFIX;
pub use crate::effects::{Effect, Effects};
use crate::input::{Recognized, Recognizer, Thresholds};
pub use crate::io::cable::PREFIX as CABLE_PREFIX;
pub use crate::io::{
    Advert, Bond, BtCall, BtReport, Found, HttpCall, HttpResponse, Io, MAX_FILE, MAX_RESPONSE,
    PairQuestion, SOCKET_PART, ServedCharacteristic, ServedFile, ServedService, ServerCall,
    ServerEvent, SocketCall, SocketEvent, SpeechCall, TlsSetup, WifiEvent,
};
use crate::keymap::{InputKey, Keymap, Origin};
pub use crate::language_seed::{LanguageSeed, Sink};
pub use crate::library_walk::LibraryWalk;
use crate::refresh::RefreshPolicy;
use crate::registry::Registry;
use crate::screens::{ActiveScreen, uncovered};
#[doc(hidden)]
pub use crate::work::network_specs_of;
pub use crate::work::{NetworkSettings, WorkSpec};
pub use paperpaw_sdk::firmware::{Firmware, FirmwareCommand, FirmwareState, InstallFailure};
pub use paperpaw_sdk::wifi::{JoinFailure, WifiCommand, WifiNetwork, WifiState};

pub use paperpaw_sdk as sdk;

/// Asks may trigger further commands; this bounds runaway loops.
const MAX_COMMAND_ROUNDS: usize = 16;
/// A frame with pictures over this share of the screen (percent) is left
/// with a full refresh: e-paper keeps ghosts of large pictures where text
/// leaves none. Covers in a list stay below it.
const PICTURES_PERCENT: u32 = 15;
/// Whether leaving a screen that showed such pictures (Back from a cover page
/// to Home) is a full refresh (1.7 s on the X4, a flash) where the next frame
/// is most of the screen. `false` (Decision 212, #294): the next frame is
/// refreshed as it asked (fast, 0.5 s) and keeps some ghost of the pictures,
/// which the grays pass after it cleans. Turning pages on the same screen
/// still refreshes in full after pictures, whatever this says.
const FULL_AFTER_LEAVING_PICTURES: bool = false;
/// Of the screen, in percent, pictures cover at least for grays to follow a whole
/// screen ([`settings::PICTURES_IN_GRAYS`](paperpaw_sdk::builtin::settings::PICTURES_IN_GRAYS)): a cover or two.
const PICTURES_GRAY_PERCENT: u32 = 2;
/// How long the row of hints shows on a screen that has it on a press.
const HINTS_MS: u64 = 4000;
/// Largest file of passwords and keys read.
const MAX_SECRETS: usize = 64 * 1024;
/// Default memory for glyphs rasterized at runtime.
const DEFAULT_GLYPH_CACHE: usize = 32 * 1024;

/// An open screen kept while its task is not shown
/// ([`Ask::SwitchTask`]): its id, slot and params.
type KeptScreen = (Id, Option<Id>, Params);

/// A finger that came down at an edge (see [`Kernel::edge_lifted`]).
#[derive(Debug, Clone, Copy)]
struct EdgeTouch {
    id: u8,
    side: Direction,
    start: Point,
    tool: paperpaw_platform::PointerTool,
}

/// The PaperPaw kernel. See the [crate documentation](crate).
pub struct Kernel {
    shared: Shared,
    framebuffer: Framebuffer,
    subscriptions: crate::registry::Subscriptions,
    /// What the core plugin's handlers keep (the catalog's job, the reading
    /// recorded).
    core: crate::core_plugin::State,
    /// The steps of the data plugins' actions (`actions.ini`).
    data_actions: Vec<crate::registry::DataAction>,
    /// The lowest screen the last offer of input reached ([`Kernel::offer`]).
    offered_down_to: usize,
    /// The params of the action offered to the screens now, for their
    /// context ([`Turn::params`](crate::Turn::params)); none else.
    action_params: Params,
    /// The screen on top changed: it is told ([`Screen::on_show`]) once
    /// the commands of the call are done, so that one shown for a moment
    /// (e.g. below a menu that closes to open another screen) is not.
    show_pending: bool,
    /// Work plugins declared, timers among it (see [`work`]).
    works: work::Queue,
    /// The short message showing ([`Ask::Notify`]) and until when.
    notice: Option<(screen::Screen, Instant)>,
    stack: Vec<ActiveScreen>,
    output: Output,
    warnings: Vec<Warning>,
    /// A restart was requested (see [`Ask::Restart`]).
    restart: bool,
    /// Sleep was requested (see [`Ask::Sleep`]).
    sleep: bool,
    /// Switching off was requested (see [`Ask::PowerOff`]).
    power_off: bool,
    /// The card as a USB drive was requested (see [`Ask::UsbDrive`]).
    usb_drive: bool,
    /// The developer link over USB (`developer_link.rs`): RAM only, off at every start.
    developer: developer_link::Link,
    /// When the device went to sleep ([`Kernel::suspend`]): how long it
    /// slept is told on waking.
    suspended_at: Option<Instant>,
    /// The card's free space counted in ticks (see [`free_count`]).
    free_count: free_count::FreeCount,
    /// The row of hints over the buttons below the screen.
    hint: hints::HintRow,
    /// See [`KernelBuilder::busy_mark`].
    busy_mark: bool,
    /// The work held back while the mark is shown ([`Kernel::proceed`]).
    withheld: Vec<Ask>,
    /// Of `withheld`, the commands of a guarding screen (see `trusted`).
    withheld_trusted: Vec<usize>,
    /// Of `withheld`, those of the guard itself (see `own_trusted`).
    withheld_own: Vec<usize>,
    /// The commands in `output.commands` (by their place) that a guarding
    /// screen ([`Screen::guards`]) or a screen above it gave: those alone
    /// open screens above it.
    trusted: Vec<usize>,
    /// The command being carried out came from a guarding screen or one
    /// above it.
    from_guard: bool,
    /// The command carried out comes from a screen guarding the device
    /// itself, or one it opened (see `own_trusted`).
    from_guard_own: bool,
    /// Of the commands asked for, those of a screen guarding the device or
    /// one it opened: what they open above it is its own.
    own_trusted: Vec<usize>,
    /// Notices held back by a guarding screen (`notices`).
    waiting_notices: notices::Waiting,
    /// When the device was last used (input, a page turned), for sleeping
    /// by itself ([`settings::SLEEP_AFTER`](core_settings::SLEEP_AFTER)).
    last_activity: Instant,
    /// When native plugins last got `event.tick` (see `native_host::native_tick`).
    native_tick_at: Option<Instant>,
    /// When the user last pressed, touched or drew (`Kernel::handle`) and
    /// nothing else: not a page turned by itself, not an open asked from
    /// outside. The "no silent network change" window of the DEV commands
    /// (`docs/abi/device.md` section 3) counts from it.
    last_user_input: Option<Instant>,
    /// Wi-Fi join and host requests of native plugins, device-wide (DEV).
    /// Shared with the DEV command stages and their outputs, which give back
    /// reservations an unapplied batch leaves.
    radio_requests: alloc::rc::Rc<core::cell::RefCell<native_host::radio_requests::RadioRequests>>,
    /// Firmware jobs' table and pump, made while one needs them; none without a firmware host.
    firmware: Option<alloc::rc::Rc<native_host::firmware_cell::FirmwareCell>>,
    /// Since when the screen on top has been counted as shown.
    shown_since: Instant,
    /// The active settings scope: a book's own settings.
    scope: Option<config::Scope>,
    /// The screen that asked for the values shown without being kept
    /// ([`Ask::PreviewSettings`]), if any (its `serial`).
    preview_owner: Option<u32>,
    /// The task shown ([`Ask::SwitchTask`]); `None` the home slot's.
    task: Option<Id>,
    /// The screens of the tasks not shown, by their ids, slots and params.
    tasks: Vec<(Id, Vec<KeptScreen>)>,
    /// The `serial` of the screen opened next.
    next_serial: u32,
    /// The screen on top when the messages read from the card were last
    /// forgotten (`forget_read_messages`).
    read_top: Option<u32>,
    /// Unreadable `paperpaw.ini`, reported after the first screen shows.
    config_unreadable: bool,
    /// No usable card, reported at each start.
    card_trouble: Option<CardTrouble>,
    /// This start ends a sleep that restarted the device (see
    /// [`KernelBuilder::after_sleep`]): [`events::RESUME`] follows
    /// [`events::STARTED`].
    after_sleep: bool,
    /// This start is a quiet one ([`Kernel::start_asleep`]): going to sleep
    /// waits for the sleep screen to fetch and draw ([`Kernel::holds_sleep`]).
    started_asleep: bool,
    /// The wake told last was one the storage came through as it was left
    /// ([`Kernel::resume_storage_kept`]): the library is not walked again
    /// for it.
    storage_kept: bool,
    /// The file of passwords and keys is there but could not be read at
    /// start: it is not written over.
    secrets_unreadable: bool,
    /// The file was read again through the sealer of `core.secrets`
    /// (`secrets_i6.rs`).
    secrets_opened: bool,
    /// The hashes of the sealed lines the last read through the sealer could
    /// not open (`secrets_i6.rs`, #466).
    secrets_unopened: Vec<u64>,
    /// `secrets_unopened` changed since the notice looked at it.
    secrets_unopened_changed: bool,
    /// The `core.secrets` host the shell gave [`Kernel::wire_secrets`]: the
    /// kernel seals through it with or without a native plugin admitted.
    secrets_wired: Option<alloc::rc::Rc<dyn crate::native_host::secrets_service::SecretsHost>>,
    /// A secret setting's value is still in `paperpaw.ini`: not sealed yet.
    secrets_left: bool,
    /// The number a pairing question's answer must bring back.
    #[cfg(feature = "bluetooth")]
    pairing_nonce: Option<u64>,
    /// A screen was opened or closed since the last call ended; then the
    /// frame drawn for it is not shown yet (see [`Kernel::shown`]).
    screens_changed: bool,
    /// Raw keys taken, the way out, frames asked (see [`realtime`]).
    raw: realtime::RawKeys,
    /// Room made for the screen that needs memory (see [`room`]).
    lease: Option<room::Lease>,
    /// Plugins' holds on the device's sleep (see [`awake`]).
    holds: awake::Holds,
    /// Setting defaults from plugins, applied once all are registered:
    /// `(plugin, setting, value)`.
    plugin_defaults: Vec<(Id, Id, Cow<'static, str>)>,
    /// The device's defaults for settings no plugin had declared when they
    /// were applied (a native plugin declares its settings after the kernel
    /// is built): `(setting, value)`, applied as the declaring plugin is
    /// published (`native_install`).
    late_device_defaults: Vec<(String, String)>,
    /// The values the configuration gave for settings nobody had declared
    /// when it was read (the same native plugins' ones): `(setting, value,
    /// line)`, set as the declaring plugin is published (`native_install`),
    /// and dropped at the start.
    late_config: Vec<(String, String, Option<u32>)>,
    /// Values plugins offer among other plugins' choices `(plugin, setting, value)`.
    plugin_choices: Vec<(Id, Id, Cow<'static, str>)>,
    /// Choices for undeclared settings wait until `native_hosted` (from `start`) clears this.
    native_registering: bool,
    /// The linked plugins' built-in catalogs are added ([`Kernel::claim_native_catalogs`]).
    native_catalogs_added: bool,
    /// Open while the shell hosts its native plugins as one batch (`native_batch.rs`).
    native_batch: Option<crate::native_host::NativeBatch>,
    /// The clock hosting is timed with, and the times taken (`native_batch.rs`).
    native_clock: Option<fn() -> u32>,
    native_times: crate::native_host::NativeTimes,
    input: gestures::InputState,
    io: network::IoState,
    frame: drawing::FrameState,
    keys: plugins::KeySources,
    /// The plugin of each of `Shared::stylesheets`, to drop them with it.
    stylesheet_owners: Vec<Id>,
    timing: timing::Timing,
}

impl fmt::Debug for Kernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kernel")
            .field("device", &self.shared.device.id)
            .field("plugins", &self.shared.plugins.len())
            .field(
                "stack",
                &self.stack.iter().map(|s| &s.id).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl Kernel {
    /// How the screen should be turned, by the setting
    /// [`settings::ROTATION`](paperpaw_sdk::builtin::settings::ROTATION):
    /// quarter turns from upright. Shells that turn it (see
    /// [`KernelBuilder::rotation`]) check it after changes and build the
    /// kernel anew for the turned size.
    pub fn rotation(&self) -> paperpaw_platform::Rotation {
        use paperpaw_platform::Rotation;
        use paperpaw_sdk::builtin::settings;
        let value = self.shared.settings.read(&settings::ROTATION);
        match settings::ROTATIONS.iter().position(|r| *r == value) {
            Some(1) => Rotation::Deg90,
            Some(2) => Rotation::Deg180,
            Some(3) => Rotation::Deg270,
            _ => Rotation::Deg0,
        }
    }

    /// The colours black and white are shown in, by the settings
    /// [`settings::TEXT_COLOR`](paperpaw_sdk::builtin::settings::TEXT_COLOR)
    /// and [`settings::PAPER_COLOR`](paperpaw_sdk::builtin::settings::PAPER_COLOR),
    /// as red, green and blue; the grays between lie between them. Shells
    /// that tint the screen (see [`KernelBuilder::colors`]) show each gray
    /// of the frame so; the frame does not change when they do.
    pub fn colors(&self) -> [[u8; 3]; 2] {
        use paperpaw_sdk::builtin::settings;
        use paperpaw_sdk::setting::{Setting, Text};
        let text = |setting: &Setting<Text>| self.shared.settings.text(setting.as_str());
        // A preset, or one's own colour code; black and white otherwise.
        let rgb = |id: &Setting<Text>, own: &str, code: &Setting<Text>, fallback: [u8; 3]| {
            let value = text(id);
            if value == own {
                settings::parse_rgb(text(code))
            } else {
                settings::rgb(value)
            }
            .unwrap_or(fallback)
        };
        [
            rgb(
                &settings::TEXT_COLOR,
                settings::OWN_TEXT,
                &settings::TEXT_COLOR_OWN,
                [0, 0, 0],
            ),
            rgb(
                &settings::PAPER_COLOR,
                settings::OWN_PAPER,
                &settings::PAPER_COLOR_OWN,
                [255, 255, 255],
            ),
        ]
    }

    /// Opens the home slot and emits [`events::STARTED`]. Call once after
    /// building.
    pub fn start(&mut self, now: Instant) -> Effects {
        // The kernel's work, but for the plugins' it calls.
        let _running = self.shared.meter.enter(meter::CORE);
        self.prepare_start(now);
        // Replace what the shell showed before startup, also under a home overlay.
        self.invalidate(self.framebuffer.bounds());
        self.output.commands.push(Ask::open_slot(slots::HOME));
        self.output.emit(&events::STARTED, ());
        self.count_free_again(now);
        // The device slept and restarted: it wakes as it would elsewhere.
        if mem::take(&mut self.after_sleep) {
            self.output.emit(&events::RESUME, ());
        }
        #[cfg(feature = "bluetooth")]
        if let Some(radio) = &mut self.io.bluetooth {
            radio.start();
        }
        // The bonds read with the secrets, for every plugin to see.
        self.sync_bluetooth();
        if mem::take(&mut self.config_unreadable) {
            let text = self.config_notice();
            self.output.commands.push(Ask::Notify(text));
        }
        if let Some(trouble) = self.card_trouble {
            // An exFAT card is in use: told once, which the card keeps. A
            // card that cannot keep it is told again.
            let storage = self.shared.storage.as_ref();
            let told = trouble == CardTrouble::ExFat && storage.size(card::EXFAT_TOLD).is_ok();
            if trouble == CardTrouble::ExFat && !told {
                storage.write(card::EXFAT_TOLD, b"").ok();
            }
            if !told {
                let text = String::from(self.shared.translator.tr(trouble.key()));
                self.output.commands.push(Ask::Notify(text));
            }
        }
        self.finish_start()
    }

    /// The start of a device woken from its sleep only to show the sleep
    /// screen again online (`command.show_again` flag `online`, see
    /// [`Self::wake_online_at`]): plugins hear [`events::STARTED`], and no
    /// home opens, no book, no notice and no radio of the kernel's own. The
    /// shell then puts the device to sleep at once ([`Self::suspend`]): the
    /// sleep screen opens anew, hears `core.suspend` and draws, with the
    /// network there for it, and the shell shows nothing before that frame.
    /// Plugins do not hear [`events::RESUME`]: nobody woke the device, and
    /// the start after the next sleep tells them of the wake as ever. Call
    /// once after building, in place of [`Self::start`].
    pub fn start_asleep(&mut self, now: Instant) -> Effects {
        let _running = self.shared.meter.enter(meter::CORE);
        self.prepare_start(now);
        self.after_sleep = false;
        self.started_asleep = true;
        self.output.emit(&events::STARTED, ());
        self.count_free_again(now);
        // The bonds read with the secrets, for every plugin to see.
        self.sync_bluetooth();
        self.finish_start()
    }

    /// What every start does before plugins hear of it.
    fn prepare_start(&mut self, now: Instant) {
        let from = self.native_now();
        self.shared.now = now;
        self.last_activity = now;
        // The reading-app settings of the hosted apps, before the values no
        // plugin declared are let go: a format's choice in the file is one.
        self.offer_reading_apps();
        // The shell hosted its native plugins before this call: what their
        // admission kept in reserve is given back.
        self.native_hosted();
        // What the start makes of the sleeping plugins sleeps again once the
        // start's work is over (#393).
        self.shared.native_instances.repark_after_jobs();
        // Made while there is room: shown when a screen cannot open for a lack.
        self.reserve_memory_notice();
        // The passwords the sealer of `core.secrets` keeps are read before
        // any plugin runs, whether or not a native plugin was admitted since
        // the services were wired (`secrets_i6.rs`).
        self.open_sealed_secrets();
        // The reading apps kept for books and folders: read once.
        self.read_reading_apps();
        // `wifi.ini` at the top of the card, for the Wi-Fi plugin to read at
        // `STARTED` (`card_wifi.rs`).
        self.hand_card_wifi_over();
        self.native_took(from, |times| &mut times.start_prepare);
    }

    /// Handles an input event.
    pub fn handle(&mut self, now: Instant, event: InputEvent) -> Effects {
        let _running = self.shared.meter.enter(meter::CORE);
        if hovering(&event) {
            return self.finish();
        }
        // Work that comes due now runs in the next call, after the frame of
        // what the event does: a page turned at a button's release waited
        // for a whole step of the reader's count before it was drawn (#518).
        self.input.answering = true;
        let effects = self.answer(now, event);
        self.input.answering = false;
        effects
    }

    /// [`Self::handle`] for an event that is not a hover.
    fn answer(&mut self, now: Instant, event: InputEvent) -> Effects {
        self.shared.reader = true;
        if self.stale(now, &event) {
            return self.finish();
        }
        self.hint.pressed = None;
        self.shared.now = now;
        self.last_activity = now;
        self.last_user_input = Some(now);
        self.gray_postpone();
        // No cover work begins beside what the user does now.
        self.native_cover_input();
        // Not counted while a screen guards the device: it would tell a typed code's length.
        if self.guard().is_none() {
            self.shared.usage.inputs = self.shared.usage.inputs.saturating_add(1);
        }
        // A screen above a guard that the guard did not open (a sleep
        // screen) gets no input: what is typed into the guard is its own.
        // A press or a finger put down closes it, so that the guard is
        // reached again also where the shell never resumes
        // ([`Kernel::resume`]); the release of the press that opened it
        // does not.
        if self.top_shut_out() {
            let begins = matches!(
                event,
                InputEvent::Button {
                    state: ButtonState::Pressed,
                    ..
                } | InputEvent::Pointer(PointerEvent {
                    phase: PointerPhase::Down,
                    ..
                })
            );
            if begins {
                self.close_shut_out();
            }
            return self.finish();
        }
        let event = self.page_buttons_swapped(event);
        match event {
            InputEvent::Button { name, state } => self.note_held(name, state),
            InputEvent::Pointer(pointer) => self.note_corner(&pointer, now),
            _ => {}
        }
        // The native input filters first (while a screen guards the device or
        // a secret is typed, only its plugin's: `native_host::input_chain`).
        let event = match self.filtered(now, event) {
            Ok(event) => event,
            Err(effects) => return effects,
        };
        self.shared.last_input = match event {
            InputEvent::Button { .. } => paperpaw_sdk::keys::InputMode::Buttons,
            InputEvent::Pointer(p)
                if matches!(
                    p.tool,
                    paperpaw_platform::PointerTool::Pen | paperpaw_platform::PointerTool::Eraser
                ) =>
            {
                paperpaw_sdk::keys::InputMode::Pen
            }
            InputEvent::Pointer(_) => paperpaw_sdk::keys::InputMode::Touch,
            _ => self.shared.last_input,
        };
        match event {
            InputEvent::Button { name, state } if self.raw_key(name, state, now) => {}
            InputEvent::Button { name, state } => {
                if state == ButtonState::Pressed {
                    self.input.pressed_on = self.stack.last().map(|top| top.serial);
                }
                // Without a long press to tell apart, at once.
                let long = InputKey::LongButton(Cow::Borrowed(name));
                let at_once = self.resolve(&long).is_none();
                if let Some(recognized) = self.input.recognizer.button(name, state, now, at_once) {
                    self.recognized_filtered(recognized);
                }
            }
            InputEvent::Pointer(pointer) => self.pointer(pointer),
            _ => {}
        }
        if let Some(effects) = self.mark_if_slow() {
            return effects;
        }
        // The screens as the input left them, to say where the focus is.
        self.run_commands();
        self.speak_focus();
        self.finish()
    }

    /// `event` with the page buttons the other way round while reading,
    /// where the user asked for it ([`core_settings::SWAP_PAGE_BUTTONS`]):
    /// a button swapped when pressed stays swapped when let go, also if
    /// another screen came up meanwhile.
    fn page_buttons_swapped(&mut self, event: InputEvent) -> InputEvent {
        use paperpaw_platform::buttons::{PAGE_BACK, PAGE_FORWARD};
        let InputEvent::Button { name, state } = event else {
            return event;
        };
        if name != PAGE_FORWARD && name != PAGE_BACK {
            return event;
        }
        let swap = match state {
            ButtonState::Pressed => {
                let reading = self
                    .stack
                    .last()
                    .and_then(|top| top.slot.as_ref())
                    .is_some_and(|slot| *slot == slots::READER);
                let swap = reading && self.shared.settings.read(&core_settings::SWAP_PAGE_BUTTONS);
                self.input.swapped.retain(|b| *b != name);
                if swap {
                    self.input.swapped.push(name);
                }
                swap
            }
            _ => {
                let held = self.input.swapped.iter().position(|b| *b == name);
                held.map(|at| self.input.swapped.remove(at)).is_some()
            }
        };
        let name = match (swap, name) {
            (false, name) => name,
            (true, PAGE_FORWARD) => PAGE_BACK,
            (true, _) => PAGE_FORWARD,
        };
        InputEvent::Button { name, state }
    }

    /// Goes on with the work an input started, once the shell began showing
    /// the busy mark ([`Effects::proceed`]).
    pub fn proceed(&mut self, now: Instant) -> Effects {
        let _running = self.shared.meter.enter(meter::CORE);
        self.shared.now = now;
        if let Some((area, _)) = self.frame.mark.take() {
            self.invalidate(area);
        }
        let mut commands = mem::take(&mut self.withheld);
        let mut trusted = mem::take(&mut self.withheld_trusted);
        let shift = commands.len();
        trusted.extend(mem::take(&mut self.trusted).into_iter().map(|i| i + shift));
        let mut own = mem::take(&mut self.withheld_own);
        own.extend(
            mem::take(&mut self.own_trusted)
                .into_iter()
                .map(|i| i + shift),
        );
        self.own_trusted = own;
        commands.append(&mut self.output.commands);
        self.output.commands = commands;
        self.trusted = trusted;
        self.run_commands();
        self.speak_focus();
        self.finish()
    }

    /// What the commands of an input start that may be slow: a screen
    /// opened or closed, or an action run; the key its time is kept by.
    fn work_key(&self, command: &Ask) -> Option<String> {
        match command {
            Ask::OpenSlot(slot, _) => Some(format!("slot:{slot}")),
            Ask::OpenScreen(screen, _) => Some(format!("screen:{screen}")),
            Ask::Back => {
                let below = self.stack.len().checked_sub(2)?;
                Some(format!("back:{}", self.stack[below].id))
            }
            Ask::RunAction(action, _) | Ask::RunOriginal(action, _) => {
                Some(format!("run:{action}"))
            }
            _ => None,
        }
    }

    /// The frame last rendered is on the panel now, at `now` (on the
    /// clock the input's times are on): shells call it after each refresh.
    /// After a screen was opened or closed, presses made before it showed
    /// are dropped: pressing again while nothing seems to happen means
    /// "nothing happened", not "do it once more". On the same screen
    /// (turning pages, moving a focus quickly) a press made before the
    /// frame before the last showed, and more than a second before the
    /// last, is dropped: a click made while the device was busy counts,
    /// but pressing on while it is slow does not line up a long tail of
    /// steps. Shells that never call it keep every press.
    pub fn shown(&mut self, now: Instant) {
        self.input.shown_at = [self.input.shown_at[1], Some(now)];
        if mem::take(&mut self.input.settling) {
            self.input.stale_before = Some(now);
        }
    }

    /// The panel begins to show the frame last rendered, at `now`: shells
    /// that know call it as the refresh begins, before [`Kernel::shown`].
    /// A screen opened or closed is seen while the refresh goes on (a full
    /// one takes over a second), so presses made from here on count,
    /// those before it are dropped (see [`Kernel::shown`]).
    pub fn showing(&mut self, now: Instant) {
        if mem::take(&mut self.input.settling) {
            self.input.stale_before = Some(now);
        }
    }

    /// Whether what the screen shows is secret now: a PIN or a password being
    /// entered (a screen on the stack says so), or the device guarded. Those who show the
    /// screen elsewhere (a remote control, tools) leave out what it says then.
    pub fn is_secret(&self) -> bool {
        self.guard().is_some() || self.stack.iter().any(ActiveScreen::secret)
    }

    /// Says what has the focus now, if it changed and the user asked for
    /// it ([`core_settings::SPEAK_FOCUS`]): in place of what it said of
    /// the focus before, if that is still spoken; not while a plugin
    /// reads aloud.
    fn speak_focus(&mut self) {
        // Never while a PIN or password is entered or the device guarded: keys would be told.
        let secret = self.is_secret();
        let listened = !secret
            && self
                .subscriptions
                .iter()
                .any(|(event, ..)| *event == events::FOCUS_CHANGED);
        let spoken = self.shared.caps.speech
            && self
                .shared
                .settings
                .bool(core_settings::SPEAK_FOCUS.as_str())
            && !(self.io.speech.speaking() && !self.io.focus_spoken);
        if !listened && !spoken {
            return;
        }
        // At each input: described without a glyph made, the ink of text
        // taken from its line (exact enough to tell what has the focus).
        self.shared.fonts.set_describing(true);
        let parts = self.describe();
        self.shared.fonts.set_describing(false);
        // Plugins that listen are told where it went.
        let focus = paperpaw_sdk::semantics::focused(&parts).cloned();
        if listened && focus != self.io.focus_told {
            if let Some(part) = &focus {
                let mut told = events::FocusChanged::new(
                    String::from(paperpaw_sdk::semantics::role_name(part.role)),
                    part.label.clone(),
                    part.area.x,
                    part.area.y,
                    part.area.width,
                    part.area.height,
                );
                told.on = part.on;
                self.io.focus_told = focus;
                self.output.emit(&events::FOCUS_CHANGED, told);
                self.run_commands();
            } else {
                self.io.focus_told = None;
            }
        }
        if !spoken {
            return;
        }
        let said = paperpaw_sdk::semantics::focused(&parts).map(|part| {
            let state = match part.on {
                Some(true) => self.shared.translator.tr("core.state.on"),
                Some(false) => self.shared.translator.tr("core.state.off"),
                None => "",
            };
            if state.is_empty() {
                part.label.clone()
            } else {
                alloc::format!("{}, {state}", part.label)
            }
        });
        if said == self.io.speech.focus {
            return;
        }
        if let Some(text) = &said {
            let language = self.shared.translator.language().to_string();
            let speech =
                paperpaw_sdk::Speech::new(text.clone(), Id::new_static("core.focus-spoken"))
                    .in_language(language);
            self.speak(speech);
            self.io.focus_spoken = true;
        }
        self.io.speech.focus = said;
    }

    /// Tells the kernel the time of day and the battery's charge. Shells
    /// call it at start, when the clock is set or its time zone changes,
    /// and when the battery changes (checking about once a minute is
    /// plenty). Status lines redraw when what they show changed
    /// ([`events::STATUS_CHANGED`]).
    pub fn set_status(&mut self, now: Instant, status: SystemStatus) -> Effects {
        let _running = self.shared.meter.enter(meter::CORE);
        self.shared.now = now;
        let old = self.shared.status;
        self.shared.status = status;
        let offset = |s: &SystemStatus| s.clock.map(|c| c.utc_offset_minutes);
        // A new wall clock reading alone changes nothing visible. Compared
        // wide: readings that make no sense must not overflow.
        let jumped = match (old.clock, status.clock) {
            (Some(a), Some(b)) => {
                let base = |c: &paperpaw_platform::WallClock| {
                    i128::from(c.unix_millis) - i128::from(c.at.millis())
                };
                (base(&a) - base(&b)).abs() > 30_000
            }
            (a, b) => a.is_some() != b.is_some(),
        };
        // What status lines show: not the voltage, which moves a little at
        // every reading.
        let shown = |s: &SystemStatus| s.battery.map(|b| (b.percent, b.charging));
        if shown(&old) != shown(&status) || offset(&old) != offset(&status) || jumped {
            self.output.emit(&events::STATUS_CHANGED, ());
            self.native_hint(native_host::registrations::EVENT_STATUS_CHANGED_TAG);
            self.status_band_changed();
        }
        // Without a shell external-power fact, charging is the only known source.
        let charge = native_host::event_producers::ChargeState::from_status;
        if charge(&old, None) != charge(&status, None) {
            self.native_hint(native_host::registrations::EVENT_CHARGE_CHANGED_TAG);
        }
        if status.battery.is_some() {
            self.output.emit(&events::BATTERY_MEASURED, ());
        }
        // The shell's wake about once a minute is the tick's too, where
        // nothing else wakes the kernel (docs/abi/records.md, tick delivery).
        self.native_tick();
        self.finish()
    }

    /// When the device is to go to sleep by itself, where it does.
    fn sleep_due(&self) -> Option<Instant> {
        let minutes = self
            .shared
            .settings
            .int(core_settings::SLEEP_AFTER.as_str());
        let set = (minutes as u64).saturating_mul(60_000);
        // Longer while a screen played by watching asks for it.
        let asked = self.top_mode().awake().map_or(0, |idle| {
            u64::try_from(idle.as_millis()).unwrap_or(u64::MAX)
        });
        let due = self.last_activity.add_millis(set.max(asked));
        // Not before plugins' holds end (ADR 0030).
        let due = self.held_until().map_or(due, |held| held.max(due));
        (self.shared.caps.sleep && minutes > 0 && !self.awake_on_usb()).then_some(due)
    }

    /// Advances time, e.g. when a requested [`Effect::WakeAt`] is due.
    pub fn tick(&mut self, now: Instant) -> Effects {
        let _running = self.shared.meter.enter(meter::CORE);
        self.tick_due(now);
        self.finish()
    }

    /// What comes due at `now` in [`Self::tick`], before the commands run.
    /// Its own frame: its locals are not on the stack while `finish` calls
    /// the plugins (a nested callback's route on the X4, #250).
    #[inline(never)]
    fn tick_due(&mut self, now: Instant) {
        self.shared.now = now;
        self.hide_hints();
        self.escape(now);
        self.count_awake();
        if let Some(ui) = self.shared.native_instances.ui_services() {
            ui.minute_tick(now.millis()).ok(); // a refusal waits for the next tick
        }
        self.status_band_tick();
        if self.sleep_due().is_some_and(|at| at <= now) {
            // Busy: reading aloud, downloading, serving, the library being
            // walked. Else asleep.
            let busy = self.busy_at_sleep(now);
            self.last_activity = now;
            if !busy {
                self.output
                    .commands
                    .push(Ask::run(paperpaw_sdk::builtin::actions::SLEEP));
            }
        }
        if self.network_deadline().is_some_and(|at| at <= now) {
            self.fail_waiting_network();
        }
        if let Ok(mut table) = self.radio_requests.try_borrow_mut() {
            table.tick(now.millis());
        }
        if self.bluetooth_deadline().is_some_and(|at| at <= now) {
            self.bluetooth_tick();
        }
        let thresholds = self.thresholds();
        for recognized in self.input.recognizer.tick(now, &thresholds) {
            // A press held long enough: the reader's input too.
            self.shared.reader = true;
            self.recognized_filtered(recognized);
        }
        if self
            .input
            .pending
            .as_ref()
            .is_some_and(|(_, until, _)| *until <= now)
        {
            // No second press or tap came: the first is single.
            self.shared.reader = true;
            self.route_key_pending();
        }
        self.screen_timers_due();
        if self.notice.as_ref().is_some_and(|(_, until)| *until <= now) {
            self.end_notice();
        }
        self.count_free(now);
        // Times and deadlines come due here; jobs step only here, never
        // while input waits.
        self.works.ticking();
        self.native_tick();
    }

    fn warn(&mut self, source: WarningSource, line: Option<u32>, message: String) {
        self.warnings.push(Warning {
            source,
            line,
            message,
        });
    }

    /// A warning about something that went wrong while running, of no
    /// file or plugin in particular.
    fn warn_runtime(&mut self, message: impl Into<String>) {
        self.warn(WarningSource::Runtime, None, message.into());
    }
}

/// The kernel's state its screens, handlers and host calls read.
struct Shared {
    /// The time of what the kernel is handling.
    now: Instant,
    /// The native runtime's producer endpoint; absent before runtime installation.
    native_events: Option<Box<dyn native_host::event_producers::EventSink>>,
    native_instances: native_host::native_instances::NativeInstances,
    /// The captures of the native `core.input-filter` chain.
    native_input: native_host::ui_input::InputFilters,
    /// The native input filters read from the declarations, until they change.
    native_filters: Option<native_host::input_chain::FilterCache>,
    /// Whether the last input had a native filter refused (told once).
    native_input_refused: bool,
    /// Whether the row of hints was on screen when it was last drawn: the
    /// snapshot's `hints_shown` (#369 L).
    hints_shown: bool,
    /// The shells' device-wide callback depth, kept from the first native
    /// plugin: the host's own stage runs enter it at depth 0.
    native_depth: Option<native_host::flat::FlatDepth>,
    /// The screens and slots plugins added (in here so that a screen can
    /// make another to host it: [`Place::make_screen`]).
    registry: Registry,
    device: DeviceInfo,
    settings: native_host::host_memos::Watched<Settings>,
    translator: Translator,
    fonts: native_host::host_memos::Watched<Fonts>,
    stack_rows: alloc::rc::Rc<native_host::stack_rows::StackRows>,
    /// The refused bindings told of while a screen guarded ([`key_guard`]).
    key_guard_warned: key_guard::Warned,
    font_removals: alloc::rc::Rc<native_host::font_removals::FontRemovals>,
    /// The generation of `core.registry`, bumped when a list it reads changes.
    registry_generation: alloc::rc::Rc<native_host::registry_generation::RegistryGeneration>,
    device_log: native_host::device_log::DeviceLog,
    formats: Formats,
    hyphenation: Hyphenation,
    hyphen_feed: hyphen_feed::HyphenFeed,
    menus: Menus,
    actions: Actions,
    plugins: Plugins,
    status: SystemStatus,
    /// What the device did since start (see [`paperpaw_sdk::usage`]).
    usage: paperpaw_sdk::usage::Usage,
    status_items: StatusItems,
    widgets: crate::kit::widgets::Widgets,
    setup: crate::kit::setup::SetupSteps,
    services: paperpaw_sdk::services::Services,
    /// Marks on the words of book pages, from every plugin.
    decorators: crate::kit::decorations::Decorators,
    /// Plugins' stylesheets for books.
    stylesheets: Vec<Cow<'static, str>>,
    /// Folders of what plugins keep for each book.
    book_data: Vec<crate::kit::library::BookData>,
    /// What the device and its shell can do.
    caps: Capabilities,
    /// Wi-Fi, where PaperPaw manages it (see [`KernelBuilder::wifi`]).
    wifi: Option<paperpaw_sdk::wifi::Wifi>,
    /// Bluetooth, where the kernel uses a radio (see
    /// [`KernelBuilder::bluetooth`]).
    bluetooth: Option<paperpaw_sdk::bluetooth::Bluetooth>,
    /// Firmware updates, where PaperPaw is the firmware (see
    /// [`KernelBuilder::firmware`]).
    firmware: Option<Firmware>,
    /// How code plugins are loaded, where they are (see
    /// [`KernelBuilder::code_plugins`]).
    native: Option<paperpaw_sdk::native::Native>,
    /// This start went without code plugins ([`KernelBuilder::safe_mode`]),
    /// kept for the native plugins' on/off decision, which does not need the
    /// loader of code plugins (`Kernel::native_decide`).
    native_safe_mode: Option<SafeMode>,
    /// What the firmware takes, told to plugins once the update on trial is
    /// kept ([`KernelBuilder::native_after_trial`]).
    after_trial: Option<paperpaw_sdk::native::Native>,
    /// The power level and mode in use (see [`paperpaw_sdk::power`]).
    power: paperpaw_sdk::power::Power,
    /// Where declared work stands, and plugins' notes (see [`work`]).
    work_states: paperpaw_sdk::work::WorkStates,
    /// The call comes from the reader (input, what the shell opens or
    /// runs for them, the answer to a request made so): what plugins say
    /// shows, and they may act at once (`Place::reader`). Otherwise it is
    /// background work, whose notices become notes (see [`work`]).
    reader: bool,
    /// Text copied here.
    clipboard: alloc::rc::Rc<native_host::ui_clipboard::ClipboardCell>,
    /// The system's clipboard has text (see
    /// [`Kernel::set_clipboard_available`]).
    system_clipboard: bool,
    /// What the reader used last ([`Place::last_input`]).
    last_input: paperpaw_sdk::keys::InputMode,
    /// The open screens as plugins see them ([`Place::stack`]), kept in
    /// step with the kernel's stack.
    stack: Vec<paperpaw_sdk::StackEntry>,
    /// The part of the screen the screen on top has ([`Place::content`]).
    content: Rect,
    /// Slots some screen is bound to.
    slots: Vec<Id>,
    /// Folders fonts are read from.
    font_dirs: Vec<String>,
    /// The folders of data plugins, by plugin, for removing them.
    data_folders: Vec<(Id, String)>,
    /// The folders data plugins are found in.
    plugin_dirs: Vec<String>,
    /// The language pack the program carries (see [`LanguageSeed`]).
    language_seed: Option<&'static crate::language_seed::LanguageSeed>,
    /// What plugin libraries call this kind of device (see
    /// [`KernelBuilder::catalog_device`]).
    catalog_device: Option<&'static str>,
    /// Passwords and keys (see [`paperpaw_sdk::secrets`]).
    secrets: paperpaw_sdk::secrets::Secrets,
    /// Random bytes (see [`KernelBuilder::random`]).
    random: paperpaw_sdk::random::Random,
    /// What memory is free (see [`KernelBuilder::memory`]).
    memory: paperpaw_sdk::memory::Memory,
    /// How PaperPaw started (see [`KernelBuilder::started`]).
    started: paperpaw_sdk::power::Start,
    /// How long the device slept last (see [`KernelBuilder::slept_for`]
    /// and [`Kernel::resume`]).
    slept_for: Option<core::time::Duration>,
    /// The device is asleep: after [`Kernel::suspend`], until it wakes.
    asleep: bool,
    /// The device's preview of a setting is an input filter's (verdict
    /// `preview`): it ends with the capture that showed it.
    filter_preview: bool,
    /// The sleep screen to show again while asleep (`show_again.rs`).
    show_again: Option<show_again::Plan>,
    /// What the panel can do and how the last frame went (see
    /// [`KernelBuilder::panel`]).
    panel: paperpaw_sdk::realtime::PanelInfo,
    /// The buttons held down now, in the order they went down.
    keys_held: Vec<&'static str>,
    /// The room the screen on top asked for and got.
    room: paperpaw_sdk::realtime::Room,
    /// Shared with font packs read where they are (see `Fonts::load`).
    storage: alloc::rc::Rc<dyn Storage>,
    /// What the storage read during the call going on (see `recall`).
    recall: alloc::rc::Rc<recall::Recall>,
    keymap: Keymap,
    /// The look of the parts of screens a plugin set, and its priority
    /// (see `Staging::set_ui_look`).
    look: (crate::kit::ui::look::Look, Option<paperpaw_sdk::Priority>),
    /// What each plugin takes.
    meter: alloc::rc::Rc<meter::Meter>,
}

/// A pen above the screen (reserved): no screen hears it yet, and it is
/// not the reader's doing.
fn hovering(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Pointer(PointerEvent {
            phase: PointerPhase::Hover,
            ..
        })
    )
}

/// Whether this build renders OpenType/TrueType fonts.
fn paperpaw_text_outlines() -> bool {
    paperpaw_sdk::text::OUTLINES
}

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod native_battery_pixel_tests;

/// The host's own plugin id: no installed, linked or native plugin may take
/// it, so no plugin's action passes for a host `core.*` one (`ui.md` 4.3).
/// The same literal is refused by `paperpaw_native::bundle` (`Bundle::read`),
/// `crate::kit::install::is_plugin_name` and the hyphenation-packs check;
/// change them together.
pub(crate) const RESERVED_PLUGIN_ID: &str = "core";
