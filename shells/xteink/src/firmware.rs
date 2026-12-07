//! The main loop: the kernel and the X4's parts, one step at a time. Each
//! step feeds the watchdogs, moves the network on, carries out what the
//! kernel asked of the firmware (an update, a restart), passes on the
//! battery and the time, the presses that came, what came over USB
//! (`remote`), wakes the kernel when it asked to be, and rests until there
//! is something to do. Whatever the kernel gives back is shown
//! ([`Firmware::apply`]); when it says so, the X4 sleeps.

use esp_hal::delay::Delay;
use esp_hal::gpio::Output;
use log::{info, warn};
use paperpaw_core::{
    Effects, FirmwareCommand, FirmwareState, InstallFailure, Io, Kernel, SpeechCall,
};
use paperpaw_platform::{
    Battery, ButtonState, InputEvent, Instant, Point, PointerEvent, PointerPhase, PointerTool,
    Rect, RefreshMode, SystemStatus,
};
use paperpaw_x4::display::{Planes, Refresh};
#[cfg(feature = "remote")]
use paperpaw_x4::sent::Check;
use paperpaw_x4::sent::Sent;

use crate::board::Panel;
use crate::network::{Network, NetworkIo};
use crate::ota::Ota;
use crate::usb_power::Sense;
use crate::{clock, device, input, now, power, stack};

mod cable;
mod card_swap;
mod clean;
mod dozing;
mod low_memory;
mod paced;
#[cfg(feature = "remote")]
mod remote_commands;
mod sleep;
#[cfg(feature = "asleep-light")]
mod sleeping_board;
mod start_screens;
mod turn_lab;
#[cfg(feature = "usb-drive")]
mod usb_drive;
mod waveform;

/// How long the main loop rests when there is nothing to do.
const POLL_MS: u64 = 10;
/// How often the battery is read.
const STATUS_MS: u64 = 60_000;
/// On battery, the longest the processor sleeps between readings of the
/// buttons (a press lasts 80 ms and more); less with the button response
/// *Faster*, more with *Saving* (a tap of under that may be missed).
const IDLE_MS: u64 = 30;
const IDLE_FAST_MS: u64 = 10;
const IDLE_SAVING_MS: u64 = 50;
/// How often the buttons are read while awake (`input`'s timer): the
/// rest while a press settles.
const SAMPLE_MS: u64 = 5;
/// How long the kernel's time waits at most for a press or release that
/// settles (`buttons::DEBOUNCE_MS` and a reading more).
const SETTLE_MS: u64 = 25;
/// How long after the last refresh the panel's power goes off: soon
/// where powering up again costs nothing; where it makes the next
/// refresh slower, once refreshes do not follow each other (menus,
/// sliders) and reading goes on.
const PANEL_IDLE_MS: u64 = 1_000;
const PANEL_IDLE_SLOW_MS: u64 = 60_000;
/// How long going to sleep waits for work under way (a position pushed).
const SLEEP_WAIT_MS: u64 = 15_000;
/// How long after the last work what was written is written back to the
/// card (not at once: a download writes in many pieces).
const SYNC_MS: u64 = 2_000;

/// The X4's firmware: the kernel, the parts it drives, and where the main
/// loop is.
pub struct Firmware {
    pub kernel: Kernel,
    pub panel: Panel,
    pub network: Network,
    /// Updates, where the flash has room for them.
    pub ota: Option<Ota>,
    /// Holds the battery's power on (the X4 and the X4 Pro); the X3's
    /// card power (see its board): low before deep sleep. The X4
    /// Classic's parts' power, kept on through it.
    pub power_latch: Output<'static>,
    /// High while on USB power.
    pub usb_power: crate::board::UsbPower,
    pub delay: Delay,
    /// Lines from a computer on USB.
    pub usb: crate::usb_lines::UsbLines,
    #[cfg(feature = "remote")]
    pub remote: crate::remote::Remote,
    /// The X4 Pro's front light.
    #[cfg(feature = "x4-pro")]
    pub light: Option<crate::light::Light>,
    /// The card taken out and put back while running (#145).
    pub card_swap: Option<alloc::boxed::Box<dyn crate::volume::Swap>>,
    /// The device behind `core.device`, told of what the kernel keeps.
    #[cfg(feature = "ppn5")]
    pub device: alloc::rc::Rc<paperpaw_x4::device_host::X4Device>,
    /// `core.secrets` past the loader (Beta 3's veiled values sealed once
    /// the random numbers are strong).
    #[cfg(feature = "ppn5")]
    pub secrets: crate::secrets::Secrets,
    /// The loader's table of handles, for the linked plugins' hosting
    /// (`native-on`): one table for the device.
    #[cfg(feature = "native-on")]
    pub device_table: crate::native::DeviceTable,
    /// Code of the card loads at this start (not on an update's trial, not
    /// in safe mode): only then are plugin jobs taken.
    #[cfg(feature = "native-on")]
    pub card_code: bool,
    pub state: State,
}

/// Where the main loop is.
#[derive(Debug, Default)]
pub struct State {
    /// What the card's watch said last, where it was not `No` (logged as
    /// it changes).
    card_said: Option<paperpaw_fat::Swapped>,
    /// Power was held 8 s and the main loop took the request (G12): the
    /// switch-off is decided, and what the key does from now on (let go,
    /// pressed again) does not change it. Set only in `step`; it ends in the
    /// power-off or a reset, so nothing clears it.
    escape: bool,
    /// The one-time low-memory notice (`low_memory`).
    low_memory: paperpaw_x4::low_memory::Notice,
    /// The kernel asked to sleep.
    sleep: bool,
    /// The kernel asked to switch the device off (`Effect::PowerOff`).
    power_off: bool,
    /// The kernel asked to show the card to a computer (`Effect::UsbDrive`).
    #[cfg(feature = "usb-drive")]
    usb_drive: bool,
    /// Staying awake on USB, the developer's choice (`dozing`).
    stay: paperpaw_x4::stay_awake::StayAwake,
    /// When the kernel wants to be woken.
    wake_at: Option<Instant>,
    /// When the battery was read last.
    status_read: Option<Instant>,
    /// Whether the device was on outer power at that reading.
    status_on_usb: bool,
    /// The latest time the kernel was given: presses that waited in the
    /// queue keep their own time, but never one before it.
    kernel_time: u64,
    /// A button pressed over USB, and when to let it go.
    #[cfg(feature = "remote")]
    held: paperpaw_x4::remote::Hold,
    /// When a line of the cable transfer came last: while they come, the
    /// main loop reads on without resting, so the transfer is quick.
    cable_at: Option<u64>,
    /// Light sleeps on USB too until then (`idle sleep` over USB), for
    /// trying them.
    #[cfg(feature = "remote")]
    sleep_on_usb_until: Option<Instant>,
    /// The panel shows grays (a frame whose pictures are best so, or the
    /// gray test over USB): the next change is shown with the whole screen
    /// drawn again.
    gray_shown: bool,
    /// When the kernel first worked since the card was last written back,
    /// if what it wrote may not be on the card yet: written back
    /// [`SYNC_MS`] after, so nothing is lost when the X4 is cut off
    /// (reset, flashed, an empty battery).
    unsynced: Option<u64>,
    /// When the panel's power goes off, after the last refresh.
    panel_idle_at: Option<u64>,
    /// When the X4 Pro's front light goes off for want of input.
    #[cfg(feature = "x4-pro")]
    light_timer: paperpaw_x4::light_timer::LightTimer,
    /// How long fast, half and full refreshes take, in milliseconds (the
    /// shortest seen, see [`Firmware::refresh`]): the processor sleeps
    /// about that long while the next one goes (on battery).
    refresh_ms: [u64; 3],
    /// An update was kept after its trial, which started without code
    /// plugins, and there are some to load: a start at a calm moment.
    restart_for_code: bool,
    /// The linked plugins of interface 7 were hosted at this start.
    #[cfg(feature = "native-on")]
    linked_hosted: bool,
    /// The pace the screen on top runs at (`Effects::pace`): its frames
    /// are shown without waiting for the panel ([`paced`]).
    pace: Option<core::time::Duration>,
    /// A paced frame on its way to the panel, and what changed since,
    /// waiting for it.
    in_flight: Option<paced::InFlight>,
    frames: paperpaw_x4::paced::Frames,
    /// The panel's memories may differ after startup or a paced frame:
    /// the next one drives every pixel.
    frame_stale: bool,
    /// The panel showed grays until the frame being drawn: its refresh drives
    /// every pixel ([`clean`]).
    after_gray: bool,
    #[cfg(feature = "turn-lab")]
    turn_lab: turn_lab::Lab,
}

/// The place of `refresh` in [`State::refresh_ms`].
fn kind(refresh: Refresh) -> usize {
    match refresh {
        Refresh::Fast => 0,
        Refresh::Half => 1,
        Refresh::Full => 2,
    }
}

impl Firmware {
    /// Starts the kernel, then runs the main loop.
    pub fn run(&mut self) -> ! {
        let ran = crate::micros();
        // The starting picture's waveform (1.7 s) may still be running: it
        // is waited for only where the first frame goes to the panel (below),
        // so that hosting the linked plugins and the kernel's start run
        // meanwhile (neither touches the panel).
        // Startup released its bands before loading the kernel. Drive the
        // first frame whole instead of comparing its old panel memories.
        self.state.frame_stale = true;
        // The linked plugins of interface 7, hosted only where the stack's band
        // is armed (`abi/heap-word.md` section 6); else none runs and the log
        // says so. Here, on the kernel in its place: a local in `kernel()` or
        // `start()` would copy it (+4 KB on the frame).
        #[cfg(feature = "native-on")]
        if paperpaw_x4::stack_band::host_native_at_start(crate::stack::band_armed()) {
            self.state.linked_hosted =
                crate::native::register_linked(&mut self.kernel, &self.device_table);
            // Plugin jobs (a store's install, update and removal, a
            // plugin check), which the loader's own lists and the families
            // wired by now decide (`paperpaw_x4::host_jobs`). Not where no
            // code of the card loads (an update on trial, safe mode): refused then.
            let wired = crate::device_host::wired_families(false, false);
            // With what this firmware's loader reads (`native::reads`).
            if self.card_code
                && let Some(loader) = crate::native::reads()
                && !paperpaw_x4::host_jobs::offer_plugin_jobs(
                    &mut self.kernel,
                    loader,
                    crate::native::FAMILY,
                    wired,
                )
            {
                warn!("native: plugin jobs are not taken: the kernel has no firmware host");
            }
        } else {
            warn!("native: the stack's band is not armed: no plugin of interface 7 is hosted");
        }
        // Interface 6's passwords through the same sealer, before the start.
        #[cfg(feature = "ppn5")]
        self.secrets.started(&mut self.kernel);
        // What building the kernel warned of, once the linked plugins have
        // declared their settings: a value the configuration has for one of
        // theirs is no longer an "unknown setting" (#509).
        for warning in self.kernel.take_warnings() {
            warn!("{warning}");
        }
        // Woken by the timer of the deep sleep: the sleep screen online, then
        // asleep again; no frame of the start, no main loop.
        if crate::power::woken_by_timer() {
            self.show_again_online();
        }
        let began = crate::micros();
        let effects = self.kernel.start(now());
        let started = crate::micros();
        crate::startup::finish(&mut self.panel);
        let waited = crate::micros();
        self.apply(effects);
        // Where the time from reset to the first frame goes (#389, #393): the
        // hosting up to here, the kernel's start (the plugins' start events
        // included), what was left of the starting picture's waveform to wait
        // for, and the first frame.
        info!(
            "startup: first frame shown {} ms after the run began (hosting and jobs {} ms, kernel start {} ms, starting picture {} ms more, first frame {} ms)",
            (crate::micros() - ran) / 1000,
            (began - ran) / 1000,
            (started - began) / 1000,
            (waited - started) / 1000,
            (crate::micros() - waited) / 1000,
        );
        // The kernel's start in its parts (#403).
        let times = self.kernel.native_times();
        info!(
            "startup: kernel start {} ms before the start event, {} ms the start event and its commands, {} ms settling",
            times.start_prepare / 1000,
            times.start_events / 1000,
            times.start_settle / 1000,
        );
        self.finishing_update();
        // Its first frame is shown: its code plugins started cleanly.
        crate::safe_mode::started();
        loop {
            self.step();
        }
    }

    /// A start is due once the update on trial is kept: code plugins to load,
    /// or the linked plugins of interface 7 where its start did not host them
    /// (`paperpaw_x4::host_jobs::restart_once_kept`).
    fn restart_once_kept(&self) -> bool {
        #[cfg(feature = "native-on")]
        let (hosted, linked) = (self.state.linked_hosted, true);
        #[cfg(not(feature = "native-on"))]
        let (hosted, linked) = (true, false);
        paperpaw_x4::host_jobs::restart_once_kept(
            crate::native::code_to_load(self.kernel.storage()),
            hosted,
            linked,
        )
    }

    /// An update on trial with code plugins to load once it is kept: it
    /// starts again then, and says so meanwhile, on a screen that takes no
    /// input (nothing begun is cut off).
    fn finishing_update(&mut self) {
        let start = now();
        let Some(left) = self.ota.as_ref().and_then(|ota| ota.trial_left(start.0)) else {
            return;
        };
        if !self.restart_once_kept() {
            return;
        }
        let params = paperpaw_sdk::Params::new()
            .with("from", alloc::format!("{}", start.0))
            .with("until", alloc::format!("{}", start.0 + left));
        let effects = self.kernel.open_screen(
            start,
            paperpaw_sdk::builtin::screens::FINISHING_UPDATE,
            params,
        );
        self.apply(effects);
    }

    /// The X4 ends cleanly (sleeps or restarts): an update on trial goes
    /// on with its trial at the next start (see `ota`).
    fn pause_trial(&mut self) {
        if let Some(ota) = &mut self.ota {
            ota.pause_trial(now().0);
        }
    }

    /// Whether an update is being written: it goes on to its end, the X4
    /// awake.
    fn installing(&self) -> bool {
        self.ota.as_ref().is_some_and(Ota::installing)
    }

    /// Takes the escape's request (Power held 8 s, G12), if there is one:
    /// `true` then, and the caller switches off. Latched: letting go of the
    /// key from now on does not turn this into the normal suspend decision.
    fn take_escape(&mut self) -> bool {
        if !input::escape_requested() {
            return false;
        }
        input::escape_take();
        self.state.escape = true;
        info!("Power held: switching off");
        true
    }

    /// Waits for the panel's busy line to fall, at the slow clock where
    /// that may be ([`Self::wait_clock`]). The radio's frames are taken out
    /// of its queue meanwhile: five fit in it, and a refresh takes up to
    /// 3.5 s.
    fn panel_wait(&mut self) -> Result<(), paperpaw_x4::display::Error> {
        self.wait_clock();
        let network = &mut self.network;
        let waited = self.panel.wait_with(|| network.keep_served());
        crate::cpu_clock::work();
        // The newer X3's UC8279d is driven by a mode of its own, not tried
        // on every module: an update on trial whose first refresh times out
        // shows nothing on this X3, and goes back to the firmware before it.
        #[cfg(feature = "x3")]
        if waited == Err(paperpaw_x4::display::Error::Timeout)
            && self.panel.uc8279d_unshown()
            && let Some(ota) = &mut self.ota
        {
            ota.give_up("the display's first refresh timed out");
        }
        waited
    }

    /// One turn of the main loop. Its frame lies under every plugin's work,
    /// so what it calls aside from the kernel (the USB lines, updates,
    /// sleeping) keeps frames of its own (`#[inline(never)]`).
    fn step(&mut self) {
        // Work: the full clock, whatever the wait before left (#452).
        crate::cpu_clock::work();
        crate::cpu_clock::set_policy(paperpaw_x4::controls::clock_policy(self.kernel.power()));
        // Power held 8 s (G12): out, whatever else is going on. The timer's
        // readings reset the processor if this is not reached in time.
        if self.take_escape() {
            return self.sleep(false);
        }
        // Beta 3's veiled values, sealed the first time a radio is on.
        #[cfg(feature = "ppn5")]
        self.secrets.poll();
        // Kept only where the mark was written: a flash that fails to write
        // leaves the update on trial (it may still go back), and the hold
        // on code plugins with it (`Kernel::trial_kept`).
        let end = self.ota.as_mut().map(|ota| ota.check_trial(now().0));
        if end == Some(paperpaw_x4::updates::TrialEnd::Kept) {
            // An update on trial starts without code plugins: those
            // installed before (an update that keeps the fingerprint
            // fetches none) and those fetched for it wait for a start once
            // it is kept, which installs and loads them (ADR 0024).
            Ota::trial_over(self.kernel.storage());
            self.kernel.trial_kept();
            self.state.restart_for_code = self.restart_once_kept();
        }
        // At a calm moment: at once, unless a book is open, then once it
        // is left. A sleep on battery before is a start too.
        // A firmware job installed an image and asked for its start
        // (`FirmwareHost::restart`): the way every restart goes, at the next
        // turn of this loop, not inside the kernel's call.
        if crate::ota::restart_asked() {
            info!("OTA: an installed update asked to start: restarting");
            self.restart();
        }
        if self.state.restart_for_code && !self.reading() {
            info!("native: the update is kept; restarting to load the code plugins");
            self.restart();
        }
        self.watch_stay_awake();
        let installing = self.installing();
        match paperpaw_x4::sleeping::wanted(self.state.sleep, self.state.power_off, installing) {
            Some(paperpaw_x4::sleeping::Wanted::SwitchOff) => return self.sleep(false),
            // A doze only where the kernel itself holds the sleep: not at a
            // nearly empty battery that does not charge, which sleeps for
            // real, the timer's or the reader's.
            Some(paperpaw_x4::sleeping::Wanted::Sleep)
                if self.state.stay.is_on() && self.kernel.awake_on_usb() =>
            {
                return self.doze();
            }
            Some(paperpaw_x4::sleeping::Wanted::Sleep) => return self.sleep(true),
            None => {}
        }
        // The card goes to the computer: nothing else runs until it is back.
        #[cfg(feature = "usb-drive")]
        if self.state.usb_drive {
            return self.usb_drive();
        }
        if self.state.stay.is_dozing() {
            return self.dozing_step();
        }
        power::feed();
        power::mark(power::at::LOOP);
        stack::check();
        // The test image's high-water log: a comparison of the clock, a sample
        // only every 30 s.
        #[cfg(feature = "test-image")]
        crate::high_water::step(now().0);
        self.io();
        self.watch_card();
        for effects in self.network.step(&mut self.kernel, now()) {
            self.apply(effects);
        }
        self.firmware_step();
        let light = self.light();
        self.panel_idle();
        // Not while the radio is on: its tasks run in between. Nor while
        // the X4 Pro's light is on: its PWM stops in a light sleep (the
        // Picco's driver makes its own, `paperpaw_x4::picco`).
        let battery = !self.network.radio_on()
            && !installing
            && !(light && cfg!(not(feature = "picco")))
            && ((!self.usb_power.cable() && self.kernel.settings().read(&device::LIGHT_SLEEP))
                || self.trying_sleep());
        power::allow(battery);
        self.status();
        self.buttons();
        self.poll_frame();
        self.usb();
        self.tick();
        self.poll_frame();
        self.rest(battery, installing);
    }

    /// A wait starts: the slow clock of the power mode, unless a radio is
    /// on (its tasks need the full clock and the APB's 80 MHz). The next
    /// [`crate::cpu_clock::work`] ends it.
    fn wait_clock(&self) {
        if !self.network.radio_on() {
            crate::cpu_clock::wait();
        }
    }

    /// Whether the button response is *Faster* (see `device`).
    fn faster(&self) -> bool {
        self.kernel.settings().read(&device::BUTTON_RESPONSE) == device::RESPONSE_FASTER
    }

    /// The longest the processor sleeps between readings of the buttons, by
    /// the button response, and by the power level (ADR 0025: the buttons
    /// are read every 50 ms in Saving and Offline, unless the response is *Faster*).
    fn idle_ms(&self) -> u64 {
        use paperpaw_sdk::power::PowerLevel;
        let response = self.kernel.settings().read(&device::BUTTON_RESPONSE);
        let faster = response == device::RESPONSE_FASTER;
        let response_ms = if faster {
            IDLE_FAST_MS
        } else if response == device::RESPONSE_SAVING {
            IDLE_SAVING_MS
        } else {
            IDLE_MS
        };
        // Only the levels that save: a level added later is not slowed.
        let saving = matches!(
            self.kernel.power().level,
            PowerLevel::Saving | PowerLevel::Offline
        );
        paperpaw_x4::buttons::read_interval_ms(response_ms, faster, saving)
    }

    /// How long after a refresh the panel's power goes off: never where
    /// that slows the next refresh and the response is *Faster*.
    fn panel_idle_ms(&self) -> u64 {
        match self.panel.power_up_ms() {
            0 => PANEL_IDLE_MS,
            _ if self.faster() => u64::MAX / 2,
            _ => PANEL_IDLE_SLOW_MS,
        }
    }

    /// The panel's power off once no refresh followed for a while.
    fn panel_idle(&mut self) {
        if self.state.panel_idle_at.is_some_and(|at| now().0 >= at) {
            self.state.panel_idle_at = None;
            #[cfg(feature = "fade-lab")]
            if self.panel.powered() {
                // LAB ONLY (#168): the variant from the card, a digit.
                let mut digit = *b"0";
                let _ = self.kernel.storage().read_at("fade-lab.txt", 0, &mut digit);
                let variant = digit[0].saturating_sub(b'0').min(4);
                info!("fade-lab: variant {variant}");
                self.panel.set_fade_variant(variant);
            }
            if self.panel.powered()
                && let Err(e) = self.panel.power_down()
            {
                warn!("display: {e:?}");
            }
        }
    }

    /// Shows the front light as its settings say, off once no input came
    /// for the time chosen (`paperpaw_x4::light_timer`); whether it is on.
    #[cfg(feature = "x4-pro")]
    fn light(&mut self) -> bool {
        let settings = self.kernel.settings();
        let level = settings.read(&device::FRONTLIGHT);
        let warmth = settings.read(&device::WARMTH);
        let after = paperpaw_x4::light_timer::delay_ms(settings.read(&device::LIGHT_OFF_AFTER));
        let lit = level > 0 && self.light.is_some();
        let dark = self.state.light_timer.dark(now().0, after, lit);
        #[cfg(feature = "ppn5")]
        self.device.set_value(
            "frontlight-percent",
            Some(if lit && !dark { level } else { 0 }),
        );
        if let Some(light) = self.light.as_mut() {
            if dark {
                light.off();
            } else {
                light.show(level, warmth);
            }
        }
        lit && !dark
    }

    /// Whether the kernel hears `event`: not the press (and touch) that
    /// brought the front light back from its timer.
    #[cfg(feature = "x4-pro")]
    fn light_passes(&mut self, event: &InputEvent) -> bool {
        self.state.light_timer.pass(now().0, event)
    }

    #[cfg(not(feature = "x4-pro"))]
    fn light_passes(&mut self, _: &InputEvent) -> bool {
        true
    }

    /// The X4 and the X4 Classic have no light.
    #[cfg(not(feature = "x4-pro"))]
    fn light(&mut self) -> bool {
        false
    }

    /// The time for the kernel now, never before one it was given.
    fn kernel_now(&mut self) -> Instant {
        self.state.kernel_time = now().0.max(self.state.kernel_time);
        Instant(self.state.kernel_time)
    }

    /// What the kernel asks of the X4: the network's work goes to
    /// `network`, the firmware's is done here; speech and a system
    /// clipboard it does not have.
    fn io(&mut self) {
        for io in self.kernel.take_io() {
            match io {
                Io::Wifi(command) => {
                    // Joining: named for the router as the reader named it.
                    if matches!(command, paperpaw_sdk::wifi::WifiCommand::Join { .. }) {
                        let name = self.kernel.device_name();
                        let host = paperpaw_sdk::device_name::host_name(&name);
                        self.network.set_host_name(&host);
                    }
                    self.network.ask(NetworkIo::Wifi(command));
                }
                Io::Http(call) => self.network.ask(NetworkIo::Http(call)),
                Io::Server(call) => self.network.ask(NetworkIo::Server(call)),
                Io::Socket(call) => self.network.ask(NetworkIo::Socket(call)),
                Io::Firmware(command) => self.firmware(command),
                Io::Speech(SpeechCall::Say { id, .. }) => {
                    let effects = self.kernel.speech_done(now(), id, false);
                    self.apply(effects);
                }
                #[cfg(feature = "bluetooth")]
                Io::Bluetooth(call) => self.network.bluetooth(call),
                // Without the X4 Pro's `bluetooth` feature (ADR 0027) no
                // radio is offered, so none is asked for.
                #[cfg(not(feature = "bluetooth"))]
                Io::Bluetooth(_) => {}
                Io::Speech(SpeechCall::Stop) | Io::Copy(_) => {}
                Io::ReadClipboard => {
                    let effects = self.kernel.clipboard_text(now(), None);
                    self.apply(effects);
                }
            }
        }
    }

    /// An update or a restart the kernel asked for.
    #[inline(never)]
    fn firmware(&mut self, command: FirmwareCommand) {
        match command {
            FirmwareCommand::Install {
                path, key, older, ..
            } => {
                let state = match &mut self.ota {
                    Some(ota) => ota.begin(self.kernel.storage(), &path, key.as_ref(), older),
                    None => FirmwareState::Failed(InstallFailure::Write),
                };
                let effects = self.kernel.firmware_state(now(), state);
                self.apply(effects);
            }
            FirmwareCommand::InstallForeign { path, .. } => {
                let state = match &mut self.ota {
                    Some(ota) => ota.begin_foreign(self.kernel.storage(), &path),
                    None => FirmwareState::Failed(InstallFailure::Write),
                };
                let effects = self.kernel.firmware_state(now(), state);
                self.apply(effects);
            }
            FirmwareCommand::Restart => self.restart(),
            // A command this firmware does not know: nothing done.
            _ => {}
        }
    }

    /// Whether a book is open in the reader, shown now.
    fn reading(&self) -> bool {
        // The reader plugin's screen (`paperpaw_plugin_reader::SCREEN`).
        self.kernel
            .active_screen()
            .is_some_and(|screen| screen.as_str() == "reader.screen")
    }

    /// Restarts the X4 once what plugins keep is saved and all written
    /// is on the card (the kernel's stop writes it back): no sleep.
    fn restart(&mut self) -> ! {
        info!("restarting");
        crate::safe_mode::clean_exit();
        self.settle_frame();
        self.restart_screen();
        self.pause_trial();
        let _ = self.kernel.stop(now());
        // The stop route's depth is kept for the next start (test image).
        #[cfg(feature = "test-image")]
        crate::high_water::before_sleep();
        self.network.leave();
        esp_hal::system::software_reset();
    }

    /// How an update goes.
    #[inline(never)]
    fn firmware_step(&mut self) {
        if let Some(ota) = &mut self.ota
            && let Some(state) = ota.step(self.kernel.storage())
        {
            let effects = self.kernel.firmware_state(now(), state);
            self.apply(effects);
        }
    }

    /// The battery and the time, every [`STATUS_MS`], once the clock was
    /// set and as soon as the device goes on or off outer power (looked at
    /// in every round anyway, for the light sleeps): charging shows the
    /// moment the cable goes in or out, without reading more often.
    fn status(&mut self) {
        let at = now();
        let due = self
            .state
            .status_read
            .is_none_or(|read| at.since(read) >= STATUS_MS);
        // What the cable does (#209): charging is what the bolt, the kernel's
        // low-battery rules and the install check take for it, and only a
        // change of it makes a status at once. The pin and the frames by
        // themselves go to the diagnostics page with the regular readings: a
        // frames reading that flickers must not send a status (and a line
        // to the battery log) every second.
        let on_usb = self.usb_power.charging();
        if !paperpaw_x4::usb_link::status_due(
            clock::take_changed(),
            due,
            self.state.status_on_usb,
            on_usb,
        ) {
            return;
        }
        let readings = self.usb_power.readings();
        power::mark(power::at::STATUS);
        self.state.status_read = Some(at);
        self.state.status_on_usb = on_usb;
        let millivolts = input::millivolts();
        let mut status = SystemStatus::new(
            clock::wall(at),
            Some(Battery::new(input::percent(), on_usb, Some(millivolts))),
        );
        if let Some(high) = readings.pin_high {
            status = status.with_value("usb-pin-high", i64::from(high));
        }
        if let Some(frames) = readings.frames {
            status = status.with_value("usb-frames", i64::from(frames));
        }
        #[cfg(feature = "ppn5")]
        crate::device_host::tell_usb(&self.device, readings.pin_high, readings.frames);
        let effects = self.kernel.set_status(at, status);
        self.apply(effects);
    }

    /// The presses and releases that came, before any work in the
    /// background. All that waits is handled before a frame shows: what
    /// came while the last one refreshed (taps on *+*, presses of a
    /// button) shows in one frame, not a frame each after the other.
    fn buttons(&mut self) {
        let mut waiting: Option<Effects> = None;
        while let Some(change) = input::next() {
            let (event, at) = match change {
                input::Change::Button(name, down, at) => {
                    let state = if down {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    (InputEvent::Button { name, state }, at)
                }
                input::Change::Touch(input::Touch::Home(down), at) => {
                    let state = if down {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    let name = paperpaw_platform::buttons::HOME;
                    (InputEvent::Button { name, state }, at)
                }
                input::Change::Touch(touch, at) => (self.pointer(touch), at),
            };
            // A doze ends at the first press; the power button's only wakes.
            if self.wake_dozing()
                && matches!(
                    event,
                    InputEvent::Button {
                        name: paperpaw_platform::buttons::POWER,
                        ..
                    }
                )
            {
                continue;
            }
            // The press that brings the front light back only does that.
            if !self.light_passes(&event) {
                continue;
            }
            self.state.kernel_time = at.max(self.state.kernel_time);
            let started = now();
            power::mark(power::at::INPUT);
            let effects = self.kernel.handle(Instant(self.state.kernel_time), event);
            if let InputEvent::Button { name, .. } = event {
                info!("{name}: {} ms", now().since(started));
            }
            let effects = match waiting.take() {
                Some(before) => before.and(effects),
                None => effects,
            };
            // What cannot wait for the next input: a restart, sleep, the
            // busy mark's work, a frame in grays.
            if effects.restart()
                || effects.sleep()
                || effects.power_off()
                || effects.proceed()
                || effects.grays()
            {
                self.apply(effects);
            } else {
                waiting = Some(effects);
            }
        }
        if let Some(effects) = waiting {
            self.apply(effects);
        }
    }

    /// A touch on the upright screen, on the screen PaperPaw draws (it may
    /// be turned).
    fn pointer(&self, touch: input::Touch) -> InputEvent {
        let (phase, x, y) = match touch {
            input::Touch::Down(x, y, raw) => {
                info!("touch at {x},{y} (controller {},{})", raw.0, raw.1);
                (PointerPhase::Down, x, y)
            }
            input::Touch::Move(x, y) => (PointerPhase::Move, x, y),
            input::Touch::Up(x, y) => (PointerPhase::Up, x, y),
            // A button, taken apart before.
            input::Touch::Home(_) => (PointerPhase::Cancel, 0, 0),
        };
        let (x, y) = paperpaw_x4::uc8179::turned(self.panel.rotation(), x, y);
        InputEvent::Pointer(PointerEvent::new(
            0,
            phase,
            Point::new(i32::from(x), i32::from(y)),
            PointerTool::Finger,
            1000,
        ))
    }

    /// Wakes the kernel when it asked to be.
    fn tick(&mut self) {
        if !self.state.wake_at.is_some_and(|due| due <= now()) {
            return;
        }
        // The presses and releases that came meanwhile (while a frame
        // refreshed) first, also those that come while their frames
        // refresh, and one settling (a little while at most): a release
        // still waiting would leave its button held at this time, a click
        // taken for a long press.
        let settled_by = now().0 + SETTLE_MS;
        loop {
            if input::waiting() {
                self.buttons();
            } else if input::settling() && now().0 < settled_by {
                self.delay.delay_millis(SAMPLE_MS as u32);
            } else {
                break;
            }
        }
        power::mark(power::at::TICK);
        let started = now();
        self.state.kernel_time = started.0;
        let effects = self.kernel.tick(started);
        let took = now().since(started);
        if took > 50 {
            info!("tick: {took} ms");
        }
        self.apply(effects);
    }

    /// Carries out what the kernel asks: shows what changed, notes when to
    /// wake it, restarts, notes whether to sleep.
    pub fn apply(&mut self, mut effects: Effects) {
        // From the first work not written back: work coming again and
        // again does not put it off.
        self.state.unsynced.get_or_insert(now().0);
        // The light as set (or shown while a slider moves) at once, not
        // after the frame that shows the setting.
        self.light();
        self.state.pace = effects.pace();
        loop {
            // A redraw or deferred work can replace these effects. Keep
            // the one-shot sleep request before taking either path.
            self.state.sleep |= effects.sleep();
            self.state.power_off |= effects.power_off();
            #[cfg(feature = "usb-drive")]
            {
                self.state.usb_drive |= effects.usb_drive();
            }
            // Anything but a paced frame waits for the one on its way.
            let paced = effects.refresh().is_some_and(|(_, mode)| self.paced(mode))
                && !effects.restart()
                && !effects.proceed()
                && !effects.grays()
                && self.kernel.rotation() == self.panel.rotation();
            if !paced {
                self.settle_frame();
            }
            if effects.restart() {
                self.restart();
            }
            // Turned (the setting): the same screens, made anew for the
            // turned size and drawn whole, instead of what was asked.
            let rotation = self.kernel.rotation();
            if rotation != self.panel.rotation() {
                self.panel.set_rotation(rotation);
                let (width, height) = self.panel.size();
                info!("turned {rotation:?}: {width}x{height}");
                effects = self.kernel.resize(now(), width, height);
                continue;
            }
            // Slow work ahead: its mark is shown first, the panel
            // refreshing it while the kernel works on, then the frame the
            // work drew. After grays a refresh drives the whole screen
            // and takes long: the work is done without a mark then.
            if effects.proceed()
                && let Some((area, _)) = effects.refresh()
            {
                effects = if self.state.gray_shown || self.state.frame_stale {
                    self.kernel.proceed(now())
                } else {
                    self.show_busy(area)
                };
                continue;
            }
            // Pictures in grays: the whole screen, with the gray waveform;
            // small changes over them (the time, the battery) wait for the
            // next page rather than refresh it all.
            if effects.grays()
                && let Some((area, mode)) = effects.refresh()
            {
                let screen = self.kernel.device().display;
                let small = u32::from(area.width) * u32::from(area.height) * 4
                    < u32::from(screen.width) * u32::from(screen.height);
                if !(self.state.gray_shown && small) {
                    self.show_gray(area, mode.cleans() && self.on_sleep_screen());
                    self.state.frame_stale = false;
                }
            } else if self.state.gray_shown && effects.refresh().is_some() {
                // After grays, the whole screen, not only what changed.
                self.state.gray_shown = false;
                self.state.after_gray = true;
                effects = self.kernel.draw_again(now());
                continue;
            } else if let Some((area, mode)) = effects.refresh() {
                if paced {
                    self.queue_frame(area, mode);
                } else {
                    self.show(area, mode);
                }
            }
            for warning in self.kernel.take_warnings() {
                warn!("{warning}");
            }
            self.state.wake_at = effects.wake_at();
            // The cable transfer's answers, as soon as they are there.
            while let Some(line) = self.kernel.next_cable_line() {
                esp_println::println!("{line}");
            }
            if let Some(next) = self.low_memory_notice(
                effects.grays() || effects.sleep() || effects.power_off() || effects.restart(),
            ) {
                effects = next;
                continue;
            }
            return;
        }
    }

    /// Refreshes the panel: on battery the processor sleeps lightly for
    /// as long as the last refresh of the kind took, instead of watching
    /// the panel's busy line all along; then waits for the rest. The
    /// panel's power goes off a while after.
    fn refresh(&mut self, refresh: Refresh) -> Result<(), paperpaw_x4::display::Error> {
        let kind = kind(refresh);
        let started = now();
        self.panel.take_busy_ms();
        self.panel.start_refresh(refresh, false)?;
        let start_busy = self.panel.take_busy_ms();
        // What the start took: the setup and the new frame sent (the rest
        // of the time is the waveform and the old frame sent after it).
        let start_ms = now().since(started);
        // A little early: the rest is watched. In naps no longer than the
        // idle ones, the buttons read after each: the readings stop in a
        // light sleep, and a click within a refresh would be missed, a
        // release seen only after it (a press that looks long). None
        // while a press or a release settles.
        let expected = self.state.refresh_ms[kind].saturating_sub(20);
        let idle = self.idle_ms();
        let until = started.0 + expected;
        while expected > 0 && !input::settling() && power::nap_until(until.min(now().0 + idle)) {}
        let woke = now();
        let waited = self.panel_wait();
        let took = now().since(started);
        let busy = self.panel.take_busy_ms();
        info!(
            "refresh {refresh:?}: started in {start_ms} ms (waited {start_busy}), took {took} ms in all (waited {busy} more)"
        );
        let slot = &mut self.state.refresh_ms[kind];
        if now().since(woke) > 1 || expected == 0 {
            // Still busy after the nap: what it took is its time. The
            // shortest one counts (one after the panel's power was off,
            // or the first after a start, takes longer).
            *slot = if *slot == 0 { took } else { (*slot).min(took) };
        } else {
            // Done before the nap ended: it took less, by how much is not
            // known; sleep less next time.
            *slot = slot.saturating_sub(50);
        }
        self.state.panel_idle_at = Some(now().0 + self.panel_idle_ms());
        waited
    }

    /// Shows the busy mark in `area` and lets the kernel work while the
    /// panel refreshes; what the work brought.
    fn show_busy(&mut self, area: Rect) -> Effects {
        power::mark(power::at::SHOWING);
        let send_again = !self.panel.keeps_frame();
        let mut sent = Sent::new(heap_free);
        let panel = &mut self.panel;
        self.kernel.render(&mut |top, rows| {
            if let Err(e) = panel.write_rows(top, rows, Planes::NEW) {
                warn!("display: {e:?}");
            }
            if send_again {
                sent.keep(top, &rows);
            }
        });
        let started = now();
        let refreshing = self.panel.start_refresh(Refresh::Fast, false).is_ok();
        let next = self.kernel.proceed(now());
        let worked = now();
        if refreshing && let Err(e) = self.panel_wait() {
            warn!("display: {e:?}");
        }
        self.state.panel_idle_at = Some(now().0 + self.panel_idle_ms());
        // As after every refresh, both memories hold what is shown.
        let panel = &mut self.panel;
        let kept = !send_again
            || sent.replay_or_stale(
                &mut |top, rows| {
                    if let Err(e) = panel.write_rows(top, rows, Planes::BOTH) {
                        warn!("display: {e:?}");
                    }
                },
                &mut self.state.frame_stale,
            );
        if !kept {
            // The kernel went on meanwhile, so it cannot draw the mark's frame
            // again: the next frame is shown whole instead of leaving the mark.
            warn!("busy mark not kept: the next frame is shown whole");
        }
        info!(
            "mark {},{} {}x{}: work took {} ms, waited {} ms more",
            area.x,
            area.y,
            area.width,
            area.height,
            worked.since(started),
            now().since(worked)
        );
        next
    }

    /// Shows the whole screen in four grays, its pictures best so (see
    /// `Effects::grays`); the next change draws it whole again. Where
    /// there is no memory for it, as a full refresh of `area`.
    /// Whether the sleep screen is on top: the one picture screen that is
    /// shown to be cleaned (a page of a book with pictures is not: its
    /// periodic full refresh keeps the quicker first stage).
    fn on_sleep_screen(&self) -> bool {
        self.kernel
            .active_screen()
            .is_some_and(|id| id.as_str() == "sleep.screen")
    }

    fn show_gray(&mut self, area: Rect, clean: bool) {
        /// Whether a press waits for the main loop (or is being counted).
        fn key_waits() -> bool {
            input::waiting() || input::settling()
        }

        power::mark(power::at::SHOWING);
        let started = now();
        let panel = &mut self.panel;
        let mut failed = None;
        // A key that comes while the grays are drawn ends the pass: its
        // 1.3 s of drawing and 1.1 s of refresh are not waited for.
        let drawn = self.kernel.render_gray_until(
            &mut |top, rows| {
                if let Err(e) = panel.write_gray_rows(top, rows) {
                    failed = Some(e);
                }
            },
            Some(key_waits),
        );
        if !drawn {
            warn!("no memory for grays");
            return self.show(area, RefreshMode::Full);
        }
        if self.kernel.gray_stopped() {
            // The panel still shows the screen before; its memories hold a
            // part of the grays: the next frame is the whole screen drawn
            // again, with every pixel driven (as after grays).
            info!(
                "gray pass stopped by a key after {} ms",
                now().since(started)
            );
            self.state.gray_shown = true;
            self.state.frame_stale = true;
            return;
        }
        let written = now();
        self.kernel.showing(written);
        // The sleep screen gets every pixel driven first, where the panel
        // needs it (the X4 Pro); else a fast refresh.
        let refreshed = if clean {
            self.panel.refresh_gray_clean()
        } else {
            self.panel.refresh_gray()
        };
        if let Err(e) = refreshed {
            failed = Some(e);
        }
        self.state.panel_idle_at = Some(now().0 + self.panel_idle_ms());
        let shown = now();
        self.kernel.panel_busy(shown.since(written));
        self.kernel.shown(shown);
        let ms = core::time::Duration::from_millis;
        self.kernel.frame_shown(
            area,
            RefreshMode::Gray,
            ms(written.since(started)),
            ms(shown.since(written)),
            shown,
        );
        self.state.gray_shown = true;
        if let Some(e) = failed {
            warn!("display: {e:?}");
        }
        info!(
            "frame in grays: drawn in {} ms, shown in {} ms",
            written.since(started),
            shown.since(written)
        );
    }

    /// Shows the frame changed in `area`.
    fn show(&mut self, area: Rect, mode: RefreshMode) {
        power::mark(power::at::SHOWING);
        let stale = core::mem::take(&mut self.state.frame_stale);
        let after_gray = core::mem::take(&mut self.state.after_gray);
        let mut refresh = match mode {
            _ if stale => Refresh::Half,
            // Every pixel driven with a warm panel's waveform (1.6 s), as
            // the stock firmware cleans the panel every few pages.
            RefreshMode::Full | RefreshMode::Clear => Refresh::Half,
            // Partial and fast, and modes to come.
            _ => Refresh::Fast,
        };
        let turn = self.turn_lab(mode, &mut refresh);
        // After grays, home is drawn while the panel is cleaned to white
        // and then shown with a fast refresh (see `clean`).
        let mut cleaning = self.cleans_while_drawing(after_gray, refresh == Refresh::Half);
        if cleaning && !self.start_clean() {
            cleaning = false;
        }
        if cleaning {
            refresh = Refresh::Fast;
        }
        let planes = if refresh == Refresh::Fast {
            Planes::NEW
        } else {
            Planes::BOTH
        };
        let mut failed = None;
        let started = now();
        // What is sent is kept for sending again after the refresh, unless
        // the panel's driver keeps the frame itself.
        let send_again = !self.panel.keeps_frame();
        let mut sent = Sent::new(heap_free);
        // What went into each memory of the controller, to check that the
        // frame shown is the frame sent (test builds).
        #[cfg(feature = "remote")]
        let (mut written, mut again_written) = (Check::default(), Check::default());
        let panel = &mut self.panel;
        // How much of drawing is the bands going into the panel (the rest
        // is the screens drawing).
        let mut writing = 0;
        self.kernel.render(&mut |top, rows| {
            let before = now();
            // The panel is busy with the clean: the bands are kept to be sent after.
            if !cleaning && let Err(e) = panel.write_rows(top, rows, planes) {
                failed = Some(e);
            }
            writing += now().since(before);
            if send_again {
                #[cfg(feature = "remote")]
                written.add(top, &rows);
                sent.keep(top, &rows);
            }
        });
        if cleaning {
            // The clean is over; the panel then shows white, which both memories
            // hold, and the frame goes into the new one.
            if let Err(e) = self.panel_wait() {
                failed = Some(e);
            }
            let before = now();
            if self.write_white(Planes::BOTH).is_err() {
                // Not white in both: the next frame drives every pixel.
                self.state.frame_stale = true;
            }
            let panel = &mut self.panel;
            let mut again = |top: u16, rows: paperpaw_platform::FrameView<'_>| {
                if let Err(e) = panel.write_rows(top, rows, Planes::NEW) {
                    failed = Some(e);
                }
            };
            if !sent.replay(&mut again) {
                // Not kept: drawn once more (the panel is free now).
                self.kernel.rerender(&mut again);
            }
            info!("frame sent after the clean in {} ms", now().since(before));
        }
        let drawn = now();
        self.kernel.showing(drawn);
        self.set_waveform(refresh, mode);
        self.turn_lab_waveform(turn, refresh);
        if let Err(e) = self.refresh(refresh) {
            failed = Some(e);
        }
        let shown = now();
        turn_lab::log(turn, refresh, shown.since(drawn));
        self.kernel.panel_busy(shown.since(drawn));
        self.kernel.shown(shown);
        let ms = core::time::Duration::from_millis;
        self.kernel.frame_shown(
            area,
            mode,
            ms(drawn.since(started)),
            ms(shown.since(drawn)),
            shown,
        );
        // After every refresh, both memories again hold the frame now
        // shown, as the stock firmware does: the refresh may leave the
        // memory of the new frame changed, and the next fast refresh
        // compares the two (sent again as kept, or drawn anew). A driver
        // that keeps the frame sends it again by itself.
        if send_again {
            let panel = &mut self.panel;
            let mut again = |top: u16, rows: paperpaw_platform::FrameView<'_>| {
                if let Err(e) = panel.write_rows(top, rows, Planes::BOTH) {
                    failed = Some(e);
                }
                #[cfg(feature = "remote")]
                again_written.add(top, &rows);
            };
            let kept = sent.replay(&mut again);
            if !kept {
                self.kernel.rerender(&mut again);
            }
            #[cfg(feature = "remote")]
            if again_written != written {
                warn!(
                    "frame shown differs from frame sent ({}): {written:?} then {again_written:?}",
                    if kept { "kept" } else { "drawn anew" }
                );
            }
        }
        if let Some(e) = failed {
            warn!("display: {e:?}");
        }
        info!(
            "frame {mode:?} {},{} {}x{}: drawn in {} ms (writing {writing} of them), shown in {} ms, sent again in {} ms",
            area.x,
            area.y,
            area.width,
            area.height,
            drawn.since(started),
            shown.since(drawn),
            now().since(shown)
        );
        // Where the heap stands, for finding what takes it (test builds).
        #[cfg(feature = "remote")]
        info!(
            "heap {} used, peak {}",
            esp_alloc::HEAP.used(),
            crate::peak::peak()
        );
    }
}

/// The heap's free bytes, for keeping what was sent.
fn heap_free() -> usize {
    esp_alloc::HEAP.free()
}
