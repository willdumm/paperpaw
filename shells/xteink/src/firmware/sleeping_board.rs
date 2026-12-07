//! The firmware as the light sleep sees it ([`paperpaw_x4::sleeping::run`]).

use log::info;

use paperpaw_x4::sleeping::Ended;

use super::Firmware;
use crate::usb_power::Sense;
use crate::{input, now, power};

/// The board as [`paperpaw_x4::sleeping::run`] sees it: the firmware for
/// the length of one sleep.
pub(super) struct Light<'a> {
    pub(super) firmware: &'a mut Firmware,
}

impl paperpaw_x4::sleeping::Board for Light<'_> {
    fn now_ms(&mut self) -> u64 {
        now().0
    }

    fn look(&mut self) -> paperpaw_x4::sleeping::Look {
        // Read first: the X3's gauge and the Picco's charger say whether it
        // charges with the battery's reading, and a look must not take the
        // cable from the reading before (up to `CHECK_MS` old).
        let percent = input::percent_now();
        paperpaw_x4::sleeping::Look {
            now_ms: now().0,
            // Charging, not a computer talking: a reader on a cable with a full
            // cell is switched off after its time, as one on a battery.
            usb: self.firmware.usb_power.charging(),
            percent,
        }
    }

    fn panel_down(&mut self) {
        let _ = self.firmware.panel.power_down();
    }

    fn power_down(&mut self) -> bool {
        input::power_down()
    }

    fn take_escape(&mut self) -> bool {
        self.firmware.take_escape()
    }

    fn wait(&mut self, ms: u64) {
        power::feed();
        self.firmware.delay.delay_millis(ms as u32);
    }

    fn leave_radios(&mut self) {
        self.firmware.network.leave();
    }

    fn radios_off(&mut self) -> bool {
        !self.firmware.network.radio_on()
    }

    fn pause_inputs(&mut self) {
        input::pause();
    }

    fn resume_inputs(&mut self) {
        input::resume();
    }

    fn watchdog_for_sleep(&mut self) {
        power::watchdogs_for_sleep(paperpaw_x4::sleeping::SLEEP_WATCHDOG_MS);
        info!(
            "sleeping: RTC watchdog paused in sleep: {}",
            power::watchdog_pauses_in_sleep()
        );
    }

    fn watchdog_awake(&mut self) {
        power::watchdogs_awake();
    }

    fn feed(&mut self) {
        power::feed();
    }

    fn nap(&mut self, until_ms: u64) -> paperpaw_x4::sleeping::Napped {
        use paperpaw_x4::sleeping::Napped;
        if !power::sleep_asleep(until_ms) {
            return Napped::Ended;
        }
        // A press, not a glitch: still down after a moment.
        self.firmware.delay.delay_millis(20);
        if input::power_pin_low() {
            Napped::Pressed
        } else {
            Napped::Glitch
        }
    }

    fn say(&mut self, what: &str) {
        info!("sleeping: {what}");
    }

    fn wake_online_at(&mut self) -> Option<u64> {
        self.firmware.kernel.wake_online_at().map(|at| at.millis())
    }

    fn show_again_at(&mut self) -> Option<u64> {
        self.firmware.kernel.show_again_at().map(|at| at.millis())
    }

    fn show_again(&mut self) -> bool {
        self.firmware.draw_sleep_again()
    }
}

impl Firmware {
    /// The sleep screen drawn again while the device sleeps (`command.show_again`,
    /// asked for by the plugin that shows it): the kernel draws it whole, the
    /// panel refreshes what changed (a partial update) and the work this
    /// brought is finished, as for the off screen. The caller has the watchdogs
    /// awake and the readings going, and puts the sleep back. The radios are
    /// not touched: nothing here needs the network. `true` where the power
    /// button was pressed meanwhile: the reader is awake then.
    #[inline(never)]
    pub(super) fn draw_sleep_again(&mut self) -> bool {
        let Some(effects) = self.kernel.show_again_now(now()) else {
            return false;
        };
        info!("sleeping: the sleep screen again");
        self.apply(effects);
        self.finish_work();
        // Power held 8 s while it was drawn (G12): switched off now.
        if self.state.escape {
            self.power_off();
        }
        self.settle_frame();
        self.write_back();
        // What was pressed while it was drawn is not kept for after the
        // sleep, where it would reach the kernel: the power button wakes the
        // reader, the other buttons do nothing, as asleep.
        input::forget_presses()
    }

    /// The off screen (the slot `core.off`) of a reader about to be switched
    /// off by the time of its choice (`ended`; a low battery cuts the power
    /// without): drawn whole once, the pictures it asks for waited for, what
    /// the plugins wrote put on the card. The readings go on (the refresh
    /// watches the buttons). Nothing is drawn where no screen is bound to the
    /// slot.
    #[inline(never)]
    pub(super) fn draw_off_screen(&mut self, ended: Ended) {
        let Ended::SwitchOff(why) = ended else {
            return;
        };
        // The sleep screen stays where a timer is to show it again online.
        if self.kernel.wake_online_at().is_some() {
            return;
        }
        let Some(reason) = paperpaw_x4::sleeping::off_screen(why) else {
            return;
        };
        let Some(effects) = self.kernel.switch_off_screen(now(), reason) else {
            return;
        };
        info!("sleeping: the off screen ({reason})");
        input::resume();
        self.apply(effects);
        self.finish_work();
        self.settle_frame();
        self.write_back();
    }
}
