//! A whole screen with pictures is shown at once in black and white, its
//! pictures dithered; the grays follow by themselves once nothing happens for
//! [`GRAY_REST_MS`] (Decision 196). Without this the pictures rule drew the screen
//! twice before it showed (once to count the pictures, once in grays).
//!
//! The wait belongs to the screen that asked for it: it is dropped when that
//! screen is gone and held while another is on top (a dialog). A key or a
//! touch begins the calm again. A screen that has had its grays and draws
//! itself again with no key since (Home each minute) keeps them: grays at
//! once, as before.
//!
//! A book page waits [`GRAY_REST_PAGE_MS`] (#511, Decision 340): its pictures
//! come in the frame after its text (the reader's follow-up), are counted
//! there, and the page shows them in grays once it stayed that long; a turn
//! begins the wait again for the next page.

use core::mem;

use paperpaw_platform::Instant;

use crate::Kernel;

/// How long the device must rest before the gray pass: no key and no touch for
/// this long (each one begins it again), no other frame. The pass ends in a
/// clean to white of 1.7 s on the X4, which the next move after it pays, so it
/// is left until the device lies still (Decision 216, #308; 3 s before).
pub const GRAY_REST_MS: u64 = 30_000;
/// The rest before the gray pass of a book page: a page is read for longer
/// than this, and the next turn pays the clean after grays (#511).
pub const GRAY_REST_PAGE_MS: u64 = 5_000;
/// Where the pass is due but a frame waits: when the kernel is called again.
const RETRY_MS: u64 = 250;

/// Whether the interface's text (menus, lists, Home; not a book page, whose
/// smooth text is its own setting) gets its gray edges after a rest too, on a
/// panel of black and white: every screen drawn whole is then shown in grays
/// once the device has rested, as a screen with pictures is.
pub(crate) const UI_TEXT_IN_GRAYS: &str = "core.ui-text-in-grays";

/// Where a screen's gray pass stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    /// None is due.
    #[default]
    Nothing,
    /// A frame of the pictures rule is on its way, in black and white.
    Asked,
    /// It was drawn and has pictures: the calm begins when it is shown (and
    /// its screen is on top).
    Pictured,
    /// The gray pass is due at this time if nothing has happened.
    At(Instant),
    /// The gray pass is the frame of this call.
    Pass,
    /// The pass was shown: the screen has its grays.
    Done,
}

/// The wait, and the serial of the screen it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct GrayLater {
    pub(crate) phase: Phase,
    pub(crate) screen: u32,
    /// A part frame of a screen that has its grays is drawn and not counted
    /// yet: if it has pictures, grays are due again.
    pub(crate) part: bool,
}

/// What a frame that was made says to the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frame {
    /// The gray pass.
    Pass,
    /// A frame in black and white for the pictures rule: grays follow.
    Later,
    /// The screen that has its grays drew itself again, in grays: it keeps them.
    Kept,
    /// Most of the screen with no pictures to show in grays (or shown in
    /// grays by the screen itself, or at once before sleep): no pass.
    Whole,
    /// A part of a screen with pictures, drawn by a call with no key (a cover
    /// that came after the first frame): grays follow if it has none due.
    Part,
    /// Anything else (a part of the screen after a key, a refresh set exactly,
    /// a frame drawn again after grays): the wait is as it was.
    Other,
}

/// What decides how a frame is shown, as `finish_frame` knows it.
pub(crate) struct GrayRule {
    /// The screen on top is shown in grays by itself.
    pub(crate) grays: bool,
    /// The gray pass is this frame.
    pub(crate) pass: bool,
    /// The frame is drawn again after grays (the X4's shell asks for it).
    pub(crate) again: bool,
    /// The screen on top is the whole screen.
    pub(crate) whole: bool,
    /// The frame is most of the screen, shown as the screen asks (not set
    /// exactly).
    pub(crate) big: bool,
    /// The screen on top has pictures to show in grays.
    pub(crate) pictures: bool,
    /// The device goes to sleep (or off) on this frame.
    pub(crate) sleeping: bool,
    /// The frame is a follow-up of areas a screen asked for (a book page's
    /// pictures after its text).
    pub(crate) followup: bool,
}

impl Kernel {
    /// Whether the frame is shown in grays, and what it says to the wait.
    pub(crate) fn gray_decide(&mut self, rule: GrayRule) -> (bool, Frame) {
        if rule.pass {
            return (true, Frame::Pass);
        }
        let screen_grays = rule.whole && rule.grays;
        let big_whole = rule.whole && rule.big;
        let eligible = rule.pictures
            && self.shared.device.display.format.gray_levels() == Some(2)
            && (self
                .shared
                .settings
                .bool(paperpaw_sdk::builtin::settings::PICTURES_IN_GRAYS.as_str())
                || self.gray_text());
        if rule.again {
            // The whole screen after grays, in black and white: its pictures
            // are dithered again, so their grays are due again after the next
            // rest (Decision 216). Without this a move after the pass left
            // them dithered for good.
            let regray = rule.whole && eligible && !screen_grays && !rule.sleeping;
            return (
                screen_grays,
                if regray { Frame::Later } else { Frame::Other },
            );
        }
        if !big_whole {
            let keyed = self.last_user_input == Some(self.shared.now);
            let reading = self.gray_reading();
            // A book page that has its grays keeps them over a change with no
            // key (the clock): the shell leaves a small one for the next page.
            if reading && rule.whole && eligible && !keyed && self.gray_kept() {
                return (true, Frame::Other);
            }
            // A cover that came after the screen's first frame is a part of
            // it: its grays follow once, after the calm. Not after a key (a
            // focus moved over covers costs no pass); on a book page only the
            // follow-up of its pictures.
            let part = rule.whole
                && eligible
                && !screen_grays
                && !rule.sleeping
                && if reading { rule.followup } else { !keyed };
            return (screen_grays, if part { Frame::Part } else { Frame::Other });
        }
        if screen_grays || !eligible {
            return (screen_grays, Frame::Whole);
        }
        if self.gray_kept() {
            return (true, Frame::Kept);
        }
        // The screen a device goes to sleep on has no calm to wait for:
        // in grays at once, where it has the pictures.
        if rule.sleeping && self.pictures_drawn() {
            return (true, Frame::Whole);
        }
        (false, Frame::Later)
    }

    /// Whether the screen on top gets the gray pass for its text alone
    /// ([`UI_TEXT_IN_GRAYS`]): not a book page.
    fn gray_text(&self) -> bool {
        !self.gray_reading() && self.shared.settings.bool(UI_TEXT_IN_GRAYS)
    }

    /// Whether the screen on top is a book page (the reader's slot).
    fn gray_reading(&self) -> bool {
        self.stack
            .last()
            .and_then(|top| top.slot.as_ref())
            .is_some_and(|slot| *slot == paperpaw_sdk::builtin::slots::READER)
    }

    fn gray_screen(&self) -> Option<u32> {
        self.stack.last().map(|s| s.serial)
    }

    /// A key or a touch: the calm is counted from this call, and a screen
    /// that had its grays is asked for them again (a frame it draws is black
    /// and white first).
    pub(crate) fn gray_postpone(&mut self) {
        match self.frame.gray_later.phase {
            Phase::At(_) => self.frame.gray_later.phase = Phase::Pictured,
            Phase::Done => self.frame.gray_later.phase = Phase::Nothing,
            _ => {}
        }
    }

    /// Whether the screen on top had its grays, and draws itself again.
    pub(crate) fn gray_kept(&self) -> bool {
        let gray = self.frame.gray_later;
        gray.phase == Phase::Done && self.gray_screen() == Some(gray.screen)
    }

    /// At the start of a call's frame: the calm begins once the frame is
    /// shown (this call is after it) and the screen is on top; the pass is
    /// the frame when the calm is over, where no other frame waits.
    pub(crate) fn gray_step(&mut self) -> bool {
        let gray = self.frame.gray_later;
        if gray.phase == Phase::Nothing {
            return false;
        }
        if !self.stack.iter().any(|s| s.serial == gray.screen) {
            self.frame.gray_later = GrayLater::default();
            return false;
        }
        let on_top = self.gray_screen() == Some(gray.screen);
        match gray.phase {
            Phase::Pictured if on_top => {
                let rest = if self.gray_reading() {
                    GRAY_REST_PAGE_MS
                } else {
                    GRAY_REST_MS
                };
                self.frame.gray_later.phase = Phase::At(self.shared.now.add_millis(rest));
            }
            // Something came over it: the calm begins when it is on top again.
            Phase::At(_) if !on_top => self.frame.gray_later.phase = Phase::Pictured,
            Phase::At(at)
                if at <= self.shared.now
                    && self.frame.pending.is_none()
                    && self.frame.unrendered.is_none() =>
            {
                self.frame.gray_later.phase = Phase::Pass;
                self.invalidate(self.framebuffer.bounds());
            }
            _ => {}
        }
        self.frame.gray_later.phase == Phase::Pass
    }

    /// After a refresh was made.
    pub(crate) fn gray_frame(&mut self, frame: Frame) {
        let screen = self.gray_screen().unwrap_or(0);
        match frame {
            Frame::Pass => {
                self.frame.gray_later = GrayLater {
                    phase: Phase::Done,
                    screen,
                    part: false,
                }
            }
            Frame::Later => {
                self.frame.gray_later = GrayLater {
                    phase: Phase::Asked,
                    screen,
                    part: false,
                }
            }
            Frame::Whole => self.frame.gray_later = GrayLater::default(),
            // A part with pictures: grays follow where no wait is on; where the
            // screen has its grays, they are due again if this part has pictures.
            Frame::Part => match self.frame.gray_later.phase {
                Phase::Nothing => {
                    self.frame.gray_later = GrayLater {
                        phase: Phase::Asked,
                        screen,
                        part: false,
                    };
                }
                Phase::Done => self.frame.gray_later.part = true,
                _ => {}
            },
            Frame::Kept | Frame::Other => {
                if self.frame.gray_later.phase == Phase::Pass {
                    self.frame.gray_later = GrayLater::default();
                }
            }
        }
    }

    /// The frame is drawn, `pictured` pixels of it pictures: grays follow if
    /// there are enough of them ([`crate::PICTURES_GRAY_PERCENT`] of it).
    pub(crate) fn gray_seen(&mut self, pictured: u32, screen: u32) {
        let enough =
            pictured.saturating_mul(100) >= screen.saturating_mul(crate::PICTURES_GRAY_PERCENT);
        // A part of a screen that had its grays: with pictures of its own,
        // they are due again; without (the clock), the screen keeps what it had.
        if mem::take(&mut self.frame.gray_later.part)
            && self.frame.gray_later.phase == Phase::Done
            && enough
        {
            self.frame.gray_later.phase = Phase::Pictured;
        }
        if self.frame.gray_later.phase == Phase::Asked {
            // A page whose pictures come in the frame after it (a follow-up)
            // is counted in that one. Where the interface's text gets its
            // grays, a whole screen has enough without pictures (a part, as
            // the clock above, does not ask for them again).
            self.frame.gray_later.phase = if enough || self.gray_text() {
                Phase::Pictured
            } else if self.frame.followup.is_some() {
                Phase::Asked
            } else {
                Phase::Nothing
            };
        }
    }

    /// When the shell is to call next for it: at once after the frame (to
    /// begin the calm there), then when the calm is over; not while another
    /// screen is on top of it.
    pub(crate) fn gray_wake(&self, refreshing: bool) -> Option<Instant> {
        let gray = self.frame.gray_later;
        match gray.phase {
            Phase::Asked if refreshing => Some(self.shared.now),
            // Due but another frame waits (the step cannot start the pass
            // then): a short retry, not the time past (the shell would be
            // woken at once, again and again), and not nothing (no call
            // might come to bring the grays after a plain frame).
            Phase::At(at) if self.gray_screen() == Some(gray.screen) => {
                let blocked = self.frame.pending.is_some() || self.frame.unrendered.is_some();
                Some(if at <= self.shared.now && blocked {
                    self.shared.now.add_millis(RETRY_MS)
                } else {
                    at
                })
            }
            _ => None,
        }
    }
}
