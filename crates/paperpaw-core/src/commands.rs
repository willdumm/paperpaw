//! The end of every call: commands carried out, what changed drawn and
//! how the panel refreshes.

#[allow(
    unused_imports,
    reason = "a part of the kernel, which sees all of it; not every part uses every name"
)]
use super::*;
use crate::gray_later::GrayRule;
use crate::native_host::speech as native_speech;

/// Runs a plugin's handler with a [`Asks`](crate::Asks) of
/// its own, then queues what it sent at the end of `out`.
pub(crate) fn handing<R>(out: &mut Vec<Ask>, handler: impl FnOnce(&mut crate::Asks) -> R) -> R {
    let mut commands = crate::Asks::new();
    let result = handler(&mut commands);
    out.append(&mut commands.take());
    result
}

impl Kernel {
    /// How often the panel is cleaned now: after page turns, as set, and
    /// after refreshes of the user interface where set (#255), except
    /// while reading, where a clock or a progress line neither counts nor
    /// flashes. Screens that clean themselves are never cleaned so.
    fn refresh_intervals(
        &self,
        mode: &paperpaw_sdk::realtime::ScreenMode,
    ) -> crate::refresh::Intervals {
        if mode.does_clean_itself() {
            return crate::refresh::Intervals::default();
        }
        let interval = |key: &str| {
            let settings = &self.shared.settings;
            settings.int(key).clamp(0, i64::from(u32::MAX)) as u32
        };
        let reading = self
            .stack
            .last()
            .and_then(|top| top.slot.as_ref())
            .is_some_and(|slot| *slot == slots::READER);
        crate::refresh::Intervals {
            pages: interval(core_settings::FULL_REFRESH_INTERVAL.as_str()),
            ui: match reading {
                true => 0,
                false => interval(crate::refresh::UI_FULL_REFRESH_INTERVAL),
            },
        }
    }

    pub(crate) fn finish(&mut self) -> Effects {
        // The events of the host services, between callbacks.
        self.native_service_pump();
        self.finish_commands();
        let effects = self.finish_frame();
        // None stays on the heap between rounds (#248).
        self.rest_settings();
        effects
    }

    /// Lets go of the specs made of settings their plugins describe (#248):
    /// at the end of a round, and of a plugin's publication (what its
    /// configured values made it read is not kept while the next registers).
    /// One left out for lack of room was taken as not there by who asked: said
    /// here, once the specs are gone (the warning's text needs room too).
    pub(crate) fn rest_settings(&mut self) {
        let short = self.shared.settings.went_short();
        self.shared.settings.rest();
        // What the settings ops kept of the declarations for the round (#422).
        self.shared.registry_generation.rest();
        if short {
            self.warn_runtime("no room to read a setting from its plugin; taken as not there");
        }
    }

    /// [`Self::finish`] for the start: the services' pass and the commands go
    /// on, up to `passes` times, while the services ask to run again now, and
    /// only then the frame, so what the start's events open (the book read
    /// last) is the first frame, not the home under it.
    pub(crate) fn finish_settled(&mut self, passes: u32) -> Effects {
        for _ in 0..passes.max(1) {
            self.native_service_pump();
            self.finish_commands();
            if self.service_due().is_none_or(|at| at > self.shared.now) {
                break;
            }
        }
        if self.offer_literata_notice() || self.offer_secrets_notice() {
            self.finish_commands();
        }
        self.finish_frame()
    }

    /// The commands, the work and the network of [`Self::finish`], after the
    /// services' pass. Its own frame: its locals are not on the stack while
    /// the services' pumps call the plugins (#250).
    #[inline(never)]
    fn finish_commands(&mut self) {
        self.run_commands();
        // The time since, to the screen on top.
        let top = self.stack.last().map_or(meter::CORE, |s| s.id.namespace());
        let shown = self.shared.now.since(self.shown_since);
        self.shared.meter.shown(top, shown);
        self.shown_since = self.shared.now;
        // A screen that set a scope may have closed.
        self.check_scope_owner();
        self.check_preview_owner();
        self.release_held_notice();
        // Work due now runs before the network is looked at, so that its
        // requests want it in this call; what it brings due runs too.
        for _ in 0..work::MAX_ROUNDS {
            if !self.run_work() {
                break;
            }
        }
        self.check_network();
        self.run_commands();
        // A plugin job a stop left to finish takes its bounded steps here,
        // before the effects (a USB drive, a sleep) reach the shell.
        self.firmware_finish_due();
        // Whatever this call decided is what the next callback goes by.
        self.sync_net_policy();
    }

    /// The rest of [`Self::finish`] once the commands ran: the hints, the
    /// areas to draw, the refresh and the effects for the shell. Its own
    /// frame: its locals are not on the stack while [`Self::finish`] runs
    /// the plugins' callbacks (a nested callback's route on the X4, #250).
    #[inline(never)]
    fn finish_frame(&mut self) -> Effects {
        let row = self.hint_row();
        if let Some(row) = row {
            // A screen that read much as it opened may have filled what is
            // read from a card catalog: the row's labels would fall back.
            self.forget_read_messages_if_full();
            let hints = self.current_hints();
            if hints != self.hint.shown {
                self.hint.shown = hints;
                self.invalidate(row);
            }
        } else {
            // No row now (a reading page hides it): the next row is drawn
            // whole, even with the labels of the last one (#448).
            self.hint.shown.clear();
        }
        // A row gone, or moved, leaves no labels behind on the panel.
        if let Some(drawn) = self.hint.drawn
            && Some(drawn) != row
        {
            self.invalidate(drawn);
        }
        self.hint.drawn = row;
        // Areas drawn after the frame before them (`command.redraw_area`).
        // The follow-up's frame stays marked until it is drawn, also while
        // a refresh filter holds it back.
        if self.frame.unrendered.is_none() {
            self.frame.followup_frame = None;
        }
        let followup = self.run_followup();
        let gray_pass = self.gray_step();
        if mem::take(&mut self.output.redraw)
            && let Some(top) = self.stack.len().checked_sub(1)
        {
            let region = self.region_of(top);
            self.invalidate(region);
        }
        if let Some(area) = self.output.redraw_area.take()
            && let Some(area) = area.intersection(&self.framebuffer.bounds())
        {
            self.invalidate(area);
        }
        // Set exactly, it wins over what was requested.
        let set = self.output.refresh_set.take();
        let requested = set.or(self.output.refresh.take());
        self.output.refresh.take();
        let (whole, grays, pictures) = self.top_shown();
        let grays = whole && grays;
        let again = mem::take(&mut self.frame.again);
        // How the screen on top runs (ADR 0030): its own refreshes, the
        // fastest, a pace.
        let mode = self.top_mode();
        let mut effects = Effects {
            restart: mem::take(&mut self.restart),
            sleep: mem::take(&mut self.sleep),
            power_off: mem::take(&mut self.power_off),
            usb_drive: mem::take(&mut self.usb_drive),
            pace: mode.frame_interval(),
            ..Effects::default()
        };
        let rule = GrayRule {
            grays,
            pass: gray_pass,
            again,
            whole,
            big: false,
            pictures,
            sleeping: effects.sleep || effects.power_off,
            followup,
        };
        self.refresh_dirty(&mode, set, requested, followup, rule, &mut effects);
        effects.wake_at = self.next_wake(effects.refresh.is_some());
        if self.lease.is_some() {
            self.note_room();
        }
        // A screen came or went: presses until it shows are dropped, and
        // those the one before took as raw keys are its no more.
        if mem::take(&mut self.screens_changed) {
            self.input.settling = true;
            self.forget_raw();
        }
        // What was read is kept for the frame the call drew, if any, then
        // forgotten (see `render`).
        if self.frame.unrendered.is_none() {
            self.shared.recall.clear();
        }
        self.timed();
        // What background work said in this call, kept as notes.
        self.keep_notes();
        // The next call is the reader's only if it says so.
        self.shared.reader = false;
        self.forget_read_messages();
        effects
    }

    /// Whether the screen on top is shown whole, best in grays, and
    /// whether its pictures may be. Whole means nothing is over it, or it
    /// covers all of the screen while what is below shows through.
    pub(crate) fn top_shown(&self) -> (bool, bool, bool) {
        let bounds = self.framebuffer.bounds();
        self.stack.last().map_or((false, false, false), |top| {
            let whole = match top.screen.region(&self.shared.place(self.shared.now)) {
                None => true,
                Some(region) => {
                    top.screen.shows_through() != ShowsThrough::Nothing
                        && region.intersection(&bounds) == Some(bounds)
                }
            };
            (whole, top.grays(), true)
        })
    }

    /// Decides how the area waiting to be drawn refreshes, if there is
    /// one, and puts the refresh into `effects`. `set` is the mode a
    /// screen set exactly, `requested` the one it asked for.
    fn refresh_dirty(
        &mut self,
        mode: &paperpaw_sdk::realtime::ScreenMode,
        set: Option<RefreshMode>,
        requested: Option<RefreshMode>,
        followup: bool,
        rule: GrayRule,
        effects: &mut Effects,
    ) {
        let Some(dirty) = self.frame.pending.take() else {
            return;
        };
        let area = |r: Rect| u32::from(r.width) * u32::from(r.height);
        let weight = mem::take(&mut self.frame.pending_weight);
        self.frame.unrendered = Some(self.frame.unrendered.map_or(dirty, |u| u.union(&dirty)));
        // Small areas far apart make a large region: weigh what changed.
        let weight = weight.min(area(dirty));
        let every = self.refresh_intervals(mode);
        let screen = self.framebuffer.bounds();
        let mut requested = match mode.wants_fastest() && set.is_none() {
            true => Self::fastest_mode(mode, requested),
            false => requested.unwrap_or(RefreshMode::Partial),
        };
        // Leaving large pictures: a fast refresh would keep their ghost
        // (not where the mode was set exactly).
        let left = self.stack.last().map(|s| s.serial) != self.frame.pictures_on;
        if (FULL_AFTER_LEAVING_PICTURES || !left)
            && set.is_none()
            && !mode.does_clean_itself()
            && self.frame.pictures_shown
            && weight * 2 >= area(screen)
        {
            requested = RefreshMode::Full;
        }
        // A screen with pictures drawn whole, or most of it, in black and
        // white first, its grays after a calm (`gray_later`, Decision
        // 196); not what changes on it after, and not where the screen
        // set its refresh exactly (a focus moved far: the parts apart).
        let big = set.is_none() && !mode.does_clean_itself() && weight * 2 >= area(screen);
        let (grays, gray_frame) = self.gray_decide(GrayRule { big, ..rule });
        // Pictures drawn after the text of their page are not a page turn,
        // however large. They are not counted, and they never become the
        // full refresh that is due. Leaving them refreshes in full.
        // Neither is the first frame of another screen (Home after Back, a
        // book opened) a page turn: it would flash Back→Home at every
        // third return (#355). Home's grays pass cleans it after a rest.
        let serial = self.stack.last().map(|s| s.serial);
        let changed = mem::replace(&mut self.frame.refreshed_on, serial) != serial;
        let counted = if followup || rule.pass || changed {
            0
        } else {
            weight
        };
        self.frame.refresh.weigh(Some(counted));
        let (mode, region) = self.frame.refresh.decide(requested, dirty, screen, every);
        if changed {
            self.frame.refresh.skip_next();
        }
        self.frame.refresh.done(mode, region, screen, every);
        self.frame.refresh.weigh(None);
        effects.refresh = Some((region, mode));
        effects.grays = grays;
        self.gray_frame(gray_frame);
        self.frame_asked();
        self.shared.usage.refreshed(mode, region);
        let top = self.stack.last().map_or(meter::CORE, |s| s.id.namespace());
        self.shared.meter.refreshed(top, mode, region);
    }

    /// The earliest time the shell must call again. `refreshed` says
    /// whether this frame refreshes the panel.
    fn next_wake(&mut self, refreshed: bool) -> Option<Instant> {
        let input = [
            self.input.recognizer.next_deadline(&self.thresholds()),
            self.input.pending.as_ref().map(|(_, until, _)| *until),
        ]
        .into_iter()
        .flatten()
        .min();
        let notice = self.notice.as_ref().map(|(_, until)| *until);
        let work = self.works.next_wake(&self.base_power(), self.last_activity);
        // After a screenshot is drawn, a message says where it went.
        let shot = self
            .frame
            .screenshot
            .is_some()
            .then(|| self.shared.now.add_millis(300));
        // Only the screen on top runs: a covered one's time waits.
        let timer = self.screen_timer();
        [
            self.hint.until,
            input,
            timer,
            notice,
            work,
            self.free_count.due(),
            self.sleep_due(),
            shot,
            self.network_deadline(),
            self.online_ends(),
            self.bluetooth_deadline(),
            self.escape_due(),
            self.native_unload_due(),
            self.service_due(),
            self.work_pump_due(),
            self.followup_due(refreshed),
            self.gray_wake(refreshed),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Forgets the messages read from catalogs on the card (ADR 0033),
    /// none lent out now: when the screen on top changed, and once they
    /// near the most that is read.
    fn forget_read_messages(&mut self) {
        let top = self.stack.last().map(|s| s.serial);
        if top != self.read_top {
            self.shared.translator.forget_read();
            self.read_top = top;
        }
        self.forget_read_messages_if_full();
    }

    /// Forgets the messages read from catalogs on the card once they near
    /// the most that is read, none lent out now.
    fn forget_read_messages_if_full(&mut self) {
        if self.shared.translator.read_bytes() > paperpaw_i18n::MAX_READ / 4 * 3 {
            self.shared.translator.forget_read();
        }
    }

    pub(crate) fn run_commands(&mut self) {
        self.drain_deferred_ui_closes();
        self.retry_native_unloads();
        // Parked plugins asked to start where they could not be made (#248).
        self.native_unpark_pending();
        for _ in 0..MAX_COMMAND_ROUNDS {
            // Callbacks from the previous round have returned their borrowed
            // messages. Make room before on_show or another command translates.
            self.forget_read_messages_if_full();
            if self.output.commands.is_empty() {
                // The actions native plugins ran in this call (a button's,
                // a menu row's, a rule's: `Ask::RunAction` runs them
                // above) reach their plugins; what they ask for is the next
                // round's.
                if self.native_actions_run() {
                    continue;
                }
                // The owners of widgets made and dropped meanwhile hear of
                // it (made first); what they stage is the next round's.
                if self.deliver_widget_made() || self.deliver_widget_drops() {
                    continue;
                }
                // All done: the screen on top now is told it shows, if it
                // changed; what that asks for runs too.
                if !mem::take(&mut self.show_pending) {
                    return;
                }
                self.show_top();
                continue;
            }
            self.apply_round();
            self.works.runs.round_done();
        }
        if !self.output.commands.is_empty() {
            self.output.commands.clear();
            self.warn_runtime("too many chained commands; the rest was dropped");
        }
    }

    /// The screen on top is told it shows, and plugins hear of it. Its own
    /// frame, gone before the commands it asks for are applied (#250).
    #[inline(never)]
    fn show_top(&mut self) {
        // Room made for it where it needs memory, given back where
        // the screen that had it is gone (ADR 0030).
        self.sync_room();
        self.hint_escape();
        self.with_top(|screen, cx| {
            screen.on_show(cx);
            Handled::Yes
        });
        if let Some(top) = self.stack.last() {
            let shown = events::ScreenShown::new(top.id.clone()).slot(top.slot.clone());
            self.output
                .commands
                .push(crate::Ask::emit(&events::SCREEN_SHOWN, shown));
        }
    }

    /// One round of [`Self::run_commands`]: the commands staged, each
    /// applied. Its own frame: the commands and their marks are not on the
    /// stack while the native plugins' actions run (#250).
    #[inline(never)]
    fn apply_round(&mut self) {
        let trusted = mem::take(&mut self.trusted);
        let own = mem::take(&mut self.own_trusted);
        for (i, command) in mem::take(&mut self.output.commands).into_iter().enumerate() {
            self.from_guard = trusted.contains(&i);
            self.from_guard_own = own.contains(&i);
            // One callback can fill the cache; the next command must still
            // be able to translate notices and dialog labels.
            self.forget_read_messages_if_full();
            self.apply(command);
        }
        self.from_guard = false;
        self.from_guard_own = false;
    }

    /// Opens a book in the reading slot's screen (`Ask::OpenBook`), with
    /// what the book's params say of it: its path, the page, the readers
    /// passed over.
    fn open_book_command(&mut self, params: Params) {
        let opened = crate::kit::readers::opened(&params);
        // The reading app chosen for the book, else the slot's own screen
        // (`reading_apps`).
        self.open_slot_command(slots::READER, None, opened);
    }

    /// Carries out a command, by its kind. Never inlined: the start's stack
    /// check (`tools/check-x4-start-stack.py`, `START_CUTS`) cuts the kernel's
    /// build at this symbol; inlined into its caller, the main loop's install
    /// chain would count as the start's.
    #[inline(never)]
    pub(crate) fn apply(&mut self, command: Ask) {
        // Network use the plugin's manifest does not declare: refused.
        let Some(command) = self.declared_network(command) else {
            return;
        };
        match command {
            // While a screen guards the device, nobody but it changes how
            // the device is set up: a setting could switch the lock off.
            command if self.held_by_guard() && changes_setup(&command) => {
                self.warn_runtime(format!(
                    "{} not while a screen guards the device",
                    command_name(&command)
                ));
            }
            Ask::OpenSlot(slot, params) => {
                if !self.ask_kernel(&slot, &params) {
                    self.open_slot_command(slot, None, params);
                }
            }
            Ask::OpenInSlot(slot, screen, params) => {
                self.open_slot_command(slot, Some(screen), params);
            }
            Ask::OpenBook(params) => self.open_book_command(params),
            Ask::PassOn(key, reason) => self.pass_book_on(key, reason),
            Ask::Close(key) => self.close_screen(key),
            Ask::Replace(screen, params) => self.replace(screen, &params),
            Ask::BackTo(id) => self.back_to(&id),
            Ask::BindSlot(slot, screen) => self.bind_slot(slot, screen),
            Ask::SwitchTask(task) => self.switch_task(task),
            // Not past a screen that guards the device, but from it: what
            // is typed into it is the reader's alone.
            Ask::Input(_) if self.held_by_guard() => {}
            Ask::Input(name) => match InputKey::parse(&name) {
                Some(key) => self.route_key(key),
                None => self.warn_runtime(format!("unknown input `{name}`")),
            },
            // Laid by the screen itself as it asks (see `with_screen`):
            // here it came from elsewhere.
            Ask::SetKeyLayer(..) => {
                self.warn_runtime("a key map layer is laid by its screen alone; not laid");
            }
            Ask::OpenScreen(screen, params) => self.open_once(screen, None, &params),
            // Not past a screen that guards the device, but from it: a
            // screen above it closes itself (the sleep screen on waking).
            Ask::Back
                if self.held_by_guard() && self.guard() == self.stack.len().checked_sub(1) => {}
            Ask::Back => self.close_top(paperpaw_sdk::CloseCause::Back),
            Ask::Notify(text) | Ask::Announce(text) => self.notify(text),
            Ask::Emit(event, params) => self.emit(&event, &params),
            Ask::RunAction(action, params) => self.dispatch_with(action, params),
            // No handler is in an action's place to run it from.
            Ask::RunOriginal(action, _) => {
                self.warn_runtime(format!(
                    "`{action}`'s own handler runs only from a handler in its place"
                ));
            }
            command @ (Ask::Work(_)
            | Ask::CancelWork(..)
            | Ask::CancelHttp(_)
            | Ask::Wear(_)
            | Ask::GoOnline
            | Ask::GoOnlineFor(_)) => self.apply_work(command),
            Ask::Restart => self.restart = true,
            Ask::LoadPlugin(folder) => self.load_plugin(&folder),
            Ask::RemovePlugin(id) => self.remove_plugin(&id),
            Ask::InstallPlugin(id, folder) => {
                // As for network work (`wants_heap`): installing wants the heap.
                self.shared.hyphenation.close_tables();
                self.install_plugin(&id, &folder);
            }
            Ask::RequestPlugins { by, plugins } => self.request_plugins(by, plugins),
            Ask::Sleep => self.sleep = self.shared.caps.sleep,
            Ask::ShowAgain {
                screen,
                after_ms,
                every_ms,
                online,
            } => self.plan_show_again(screen, (after_ms, every_ms), online),
            Ask::PowerOff => self.power_off = self.shared.caps.power_off,
            Ask::UsbDrive => {
                self.usb_drive = self.shared.caps.has(paperpaw_sdk::Capability::USB_DRIVE);
                if self.usb_drive {
                    self.free_count.pause_for_usb();
                    // The card goes to the computer: nothing reads it for a
                    // check or a write any more.
                    self.firmware_suspend();
                }
            }
            Ask::KeepAwake(hold) => self.keep_awake(hold),
            Ask::LetSleep(id) => self.let_sleep(&id),
            // Keys of later releases: left as they are.
            Ask::Extended { .. } => {}
            command @ (Ask::SetSetting(..)
            | Ask::ResetSetting(_)
            | Ask::PreviewSettings(_)
            | Ask::SetScope(_)
            | Ask::SetPluginEnabled(..)
            | Ask::SetSecret(_)
            | Ask::SetMenu(..)
            | Ask::Bind { .. }) => self.apply_setting(command),
            command @ (Ask::Redraw(_) | Ask::Screenshot(_) | Ask::ShowHints) => {
                self.apply_drawing(command);
            }
            command => self.apply_io(command),
        }
    }

    /// Opens the screen bound to `slot`, or shows it again where it is
    /// open for the same (closing what is above it).
    /// Opens the screen bound to `slot`, or `screen` for it
    /// ([`Ask::OpenInSlot`]), or shows it again where the slot is open
    /// with it and the same params (closing what is above it).
    pub(crate) fn open_slot_command(&mut self, slot: Id, screen: Option<Id>, params: Params) {
        // A book opens in the reading app chosen for it (`reading_apps`).
        let screen = if slot == slots::READER {
            self.reading_app_for_open(screen, &params)
        } else {
            screen
        };
        let in_slot = self
            .stack
            .iter()
            .position(|s| s.slot.as_ref() == Some(&slot));
        let open = in_slot.filter(|&index| {
            screen
                .as_ref()
                .is_none_or(|screen| self.stack[index].id == *screen)
        });
        // Below a screen that guards the device, it stays as it is; one
        // for something else waits below the guard too.
        let guard = if self.held_by_guard() {
            self.guard()
        } else {
            None
        };
        let below_guard = move |index: usize| guard > Some(index);
        // Another screen for the slot (another reading app): it goes, so
        // that the slot holds one (one book open, not two).
        if open.is_none()
            && let Some(index) = in_slot.filter(|&index| !below_guard(index))
        {
            if !self.require_screen_keys(1)
                || !self.may_close_from(index, paperpaw_sdk::CloseCause::Slot)
            {
                return;
            }
            let closed = (index..self.stack.len())
                .map(|i| self.changed_region(i))
                .reduce(|a, b| a.union(&b));
            self.close_from(index);
            self.stop_for_closed_screens();
            if let Some(region) = closed {
                self.invalidate(region);
            }
        }
        if let Some(index) = open.filter(|&index| below_guard(index)) {
            if self.slot_open_same(index, &params) {
                return;
            }
        } else if let Some(index) = open {
            if self.slot_open_same(index, &params) {
                if index + 1 < self.stack.len()
                    && self.may_close_above(index, paperpaw_sdk::CloseCause::Slot)
                {
                    self.close_above(index);
                }
                // A staged open passes the open native instance its new
                // hand-over (or none), also when the params are the same.
                if self.shared.native_instances.pending_handover().is_some()
                    && self.is_native_at(index)
                {
                    self.reopen(index, &params);
                }
                return;
            }
            if !self.require_screen_keys(1)
                || !self.may_close_from(index, paperpaw_sdk::CloseCause::Slot)
            {
                return;
            }
            // The slot for something else (e.g. another book): opened anew
            // in place of the old screen. What the closed ones covered is
            // drawn again, also where the new one does not cover it.
            let closed = (index..self.stack.len())
                .map(|i| self.changed_region(i))
                .reduce(|a, b| a.union(&b));
            self.close_from(index);
            self.stop_for_closed_screens();
            if let Some(region) = closed {
                self.invalidate(region);
            }
        }
        match screen.or_else(|| self.shared.registry.resolve_slot(slot.as_str()).cloned()) {
            Some(screen) => self.open_once(screen, Some(slot), &params),
            None => self.warn_runtime(format!("no screen for slot `{slot}`")),
        }
    }

    /// Binds `slot` to `screen` for the user, or back to the plugins'
    /// (see [`Ask::BindSlot`]): at once, and kept in `paperpaw.ini`.
    fn bind_slot(&mut self, slot: Id, screen: Option<Id>) {
        match &screen {
            Some(screen) if !self.shared.registry.screens.contains_key(screen) => {
                return self.warn_runtime(format!("unknown screen `{screen}` for slot `{slot}`"));
            }
            Some(screen) => self.shared.registry.bind_user(slot.clone(), screen.clone()),
            None => self.shared.registry.unbind_user(&slot),
        }
        self.shared.registry_generation.bump();
        self.update_config(&format_args!("slot `{slot}`"), |source| match &screen {
            Some(screen) => paperpaw_config::set(source, "slots", slot.as_str(), screen.as_str()),
            None => paperpaw_config::remove(source, "slots", slot.as_str()),
        });
        self.shared.slots = self.shared.registry.bound_slots();
    }

    /// An event to its subscribers, then to every open screen. One that a
    /// screen guarding the device gave, or one it opened (the password
    /// typed on the keyboard), goes to those screens and their plugins
    /// alone.
    pub(crate) fn emit(&mut self, event: &Id, params: &Params) {
        if *event == crate::native_host::literata_notice::ANSWERED {
            self.literata_notice_answer(params);
            return;
        }
        if *event == crate::secrets_i6::REMOVE {
            self.remove_unopened_secrets();
            return;
        }
        self.emit_to(event, params, None);
    }

    /// Emits `event` to the plugin `only` alone where one is named: its
    /// handlers and screens hear it, no other plugin's.
    pub(crate) fn emit_to(&mut self, event: &Id, params: &Params, only: Option<&str>) {
        self.emit_from(event, params, only, true);
    }

    /// [`Self::emit_to`]; the native plugins that subscribed hear it too only
    /// where `natives` (`false` for an event they have queued already: the
    /// reading session's, `native_host/reading_events.rs`).
    pub(crate) fn emit_from(
        &mut self,
        event: &Id,
        params: &Params,
        only: Option<&str>,
        natives: bool,
    ) {
        // The reader's answer to pairing is the kernel's alone.
        if self.bluetooth_answer(event, params) {
            return;
        }
        // What the radio tells the Bluetooth manager of native commands is
        // its alone (`native_host/bluetooth_events.rs`).
        if self.native_bluetooth_event(event, params) {
            return;
        }
        // (The firmware confirmation's answer is not an event anyone can
        // send: `with_screen` takes it from the confirmation screen alone.)
        // A page turned, also by itself, is use.
        if *event == events::PAGE_TURNED {
            self.last_activity = self.shared.now;
        }
        // A book closed: the hyphenation tables open for it give their heap
        // back (opened again at the next word).
        if *event == events::BOOK_CLOSED {
            self.shared.hyphenation.close_tables();
        }
        // A walk wanted sees every native format admitted by now.
        if *event == events::CATALOG_WANTED {
            self.native_book_formats_sync();
        }
        // Woken: the next native view of the library wants the catalog again.
        if *event == events::RESUME {
            self.native_library_woke();
        }
        // The catalog the walk made reaches the native views too.
        if *event == events::CATALOG_CHANGED {
            self.native_library_catalog_changed();
        }
        // So does the status the kernel notes of a book closed or finished.
        if *event == events::BOOK_CLOSED || *event == events::BOOK_FINISHED {
            self.native_library_status_noted();
        }
        self.tasks_follow_books(event, params);
        let guarded = self.guarded_screens();
        if let Some(screens) = guarded {
            return self.emit_to_guard(event, params, &screens, natives);
        }
        // Moments for declared work, and jobs waiting for this event.
        self.works.saw(event, params);
        // A setting of a plugin's network changed: the plugins that hear it
        // next are already answered by the new one.
        self.sync_net_policy();
        // A password typed (an answer to a question asked as one) reaches
        // the plugin that asked alone, the one its reply event is named
        // in: no other plugin, nor another's screen, hears it, whichever
        // keyboard took it.
        let secret = params.get(paperpaw_sdk::builtin::params::MODE) == Some("password");
        let asker = event.namespace();
        let hears = |plugin: &str| (!secret || plugin == asker) && only.is_none_or(|o| plugin == o);
        let refused_secret = self.emit_to_handlers(event, params, &hears);
        // The native plugins that subscribed to a kernel event (tick, the
        // lifecycle, the page turned), queued in their one order.
        if natives {
            self.native_core_event(event, params, &hears);
        }
        if refused_secret {
            self.warn_runtime("a plugin asked what only the settings editor may; not done");
        }
        self.emit_to_screens(event, params, &hears);
    }

    /// The rest of [`Self::emit_from`], after the native plugins: the bars,
    /// the rules and the screens that `hears` lets hear `event`. Not
    /// inlined: a screen's context is not on the stack while the native
    /// plugins hear the event (a nested callback's route on the X4, #250).
    #[inline(never)]
    fn emit_to_screens(&mut self, event: &Id, params: &Params, hears: &dyn Fn(&str) -> bool) {
        // A setting may change how input is recognized, and where a list and
        // its detail part the screen.
        if *event == events::SETTING_CHANGED {
            self.input.thresholds.set(None);
            self.lay_out_shown();
        }
        // Screens learn that they show from `on_show`.
        if *event == events::SCREEN_SHOWN {
            return;
        }
        for index in 0..self.stack.len() {
            if !hears(self.stack[index].id.namespace()) {
                continue;
            }
            self.with_screen(index, |screen, cx| {
                screen.on_event(event, params, cx);
                Handled::Yes
            });
        }
    }

    /// The handlers of [`Self::emit_from`] that `hears` lets hear `event`;
    /// `true` where one asked what only the settings editor may. Not inlined:
    /// the environment and the loop's locals are gone before the native
    /// plugins hear the event, a nested callback's route on the X4 (#250).
    #[inline(never)]
    fn emit_to_handlers(
        &mut self,
        event: &Id,
        params: &Params,
        hears: &dyn Fn(&str) -> bool,
    ) -> bool {
        let mut refused_secret = false;
        let mut at = 0;
        while let Some((plugin, run)) = self.subscriptions.next_of(&mut at, event) {
            if !hears(plugin.as_str()) {
                continue;
            }
            let meter = alloc::rc::Rc::clone(&self.shared.meter);
            let _running = meter.enter(plugin.as_str());
            let from = self.output.commands.len();
            run(self, params);
            let reserved = Reserved::of(&self.shared.settings, &self.shared.registry);
            let out = &mut self.output.commands;
            refused_secret |= vet_reserved(out, from, plugin.as_str(), &reserved);
            // Background work says nothing over reading.
            let top = self.stack.last().map(|s| s.id.namespace());
            work::quiet(
                self.shared.reader,
                top,
                self.shared.now,
                from,
                plugin.as_str(),
                &mut self.output.commands,
                &mut self.works,
            );
        }
        refused_secret
    }

    /// Tells the plugin whose secret setting `id` is that it changed, and
    /// no other: which secret changed is the owner's business too.
    pub(crate) fn secret_setting_changed(&mut self, id: &Id) {
        // Secret material never enters the settings value slot. The runtime
        // applies secret-scoped visibility before routing even this key.
        self.native_setting_typed(id.as_str(), None);
        let changed = crate::Ask::emit(
            &events::SETTING_CHANGED,
            events::SettingChanged::new(id.clone()),
        );
        if let Ask::Emit(event, params) = changed {
            self.emit_to(&event, &params, Some(id.namespace()));
        }
    }

    /// Where the event being given goes when a screen guarding the device
    /// or one it opened gave it: the places of the guard and of the
    /// screens it opened. `None` for any other event.
    fn guarded_screens(&self) -> Option<Vec<usize>> {
        let guard = self.guard().filter(|_| self.from_guard_own)?;
        Some(
            (guard..self.stack.len())
                .filter(|&i| i == guard || self.stack[i].by_guard)
                .collect(),
        )
    }

    /// [`Self::emit`] for an event of a screen guarding the device: to the
    /// plugins of `screens` that subscribed to it, then to `screens`. No
    /// other plugin, screen, bar or rule hears it.
    // Its own frame: not inlined into `emit_from` (#250).
    #[inline(never)]
    fn emit_to_guard(&mut self, event: &Id, params: &Params, screens: &[usize], natives: bool) {
        let owners: Vec<String> = screens
            .iter()
            .map(|&i| self.stack[i].id.namespace().to_string())
            .collect();
        self.guard_handlers(event, params, &owners);
        if natives {
            self.native_core_event(event, params, &|plugin| {
                owners.iter().any(|owner| owner == plugin)
            });
        }
        let keys: Vec<_> = screens.iter().map(|&i| self.stack[i].serial).collect();
        self.guard_screens_hear(event, params, &keys);
    }

    /// The handlers of `owners` in [`Self::emit_to_guard`]. Its own frame:
    /// a handler's environment is gone before the native plugins hear the
    /// event (#250).
    #[inline(never)]
    fn guard_handlers(&mut self, event: &Id, params: &Params, owners: &[String]) {
        let mut at = 0;
        while let Some((plugin, run)) = self.subscriptions.next_of(&mut at, event) {
            if !owners.iter().any(|o| *o == plugin.as_str()) {
                continue;
            }
            let meter = alloc::rc::Rc::clone(&self.shared.meter);
            let _running = meter.enter(plugin.as_str());
            let from = self.output.commands.len();
            run(self, params);
            let reserved = Reserved::of(&self.shared.settings, &self.shared.registry);
            vet_reserved(&mut self.output.commands, from, plugin.as_str(), &reserved);
        }
    }

    /// The guarded screens of [`Self::emit_to_guard`], by their `keys`,
    /// hear `event` after the native plugins. Its own frame: a screen's
    /// context is not on the stack while those hear it (#250).
    #[inline(never)]
    fn guard_screens_hear(&mut self, event: &Id, params: &Params, keys: &[u32]) {
        for &key in keys {
            // Each where it is now: one may have closed meanwhile.
            if let Some(index) = self.stack.iter().position(|s| s.serial == key) {
                self.with_screen(index, |screen, cx| {
                    screen.on_event(event, params, cx);
                    Handled::Yes
                });
            }
        }
    }

    /// Settings, a book's own, plugins switched or removed, secrets,
    /// menus, key bindings and slots changed.
    fn apply_setting(&mut self, command: Ask) {
        match command {
            // The developer link's row asks, on the device; it is never stored.
            Ask::SetSetting(id, value) if id.as_str() == crate::developer_link::SETTING => {
                self.developer_switch(&value);
            }
            // A secret setting's value goes to the secrets.
            Ask::SetSetting(id, paperpaw_sdk::SettingValue::Text(text))
                if self.shared.settings.defines_secret(id.as_str()) =>
            {
                let label = self
                    .shared
                    .settings
                    .spec(id.as_str())
                    .map(|spec| String::from(self.shared.translator.tr(&spec.title)))
                    .unwrap_or_default();
                let change = if text.is_empty() {
                    paperpaw_sdk::secrets::SecretChange::remove(id.as_str())
                } else {
                    paperpaw_sdk::secrets::SecretChange::keep(id.as_str(), &label, &text)
                };
                self.set_secret(change);
                self.secret_setting_changed(&id);
            }
            Ask::SetSetting(id, value) if self.shared.settings.goes_to_scope(id.as_str()) => {
                self.set_in_scope(&id, value);
            }
            Ask::SetSetting(id, value) => {
                let old = self.setting_text_if_heard(&id);
                let native_old = self.native_setting_before(id.as_str());
                match self.shared.settings.set(id.as_str(), value) {
                    Ok(()) => {
                        self.native_setting_after(id.as_str(), native_old.as_ref());
                        self.persist_setting(&id);
                        self.setting_changed(&id);
                        let changed = events::SettingChanged::new(id.clone()).old(old);
                        self.output
                            .commands
                            .push(crate::Ask::emit(&events::SETTING_CHANGED, changed));
                    }
                    // Its check says why: the reader is told.
                    Err(paperpaw_sdk::SettingError::Refused(why)) => {
                        let text = String::from(self.shared.translator.tr(why));
                        self.output.commands.push(Ask::Notify(text));
                    }
                    Err(error) => {
                        self.warn_runtime(format!("`{id}`: {error}"));
                    }
                }
            }
            Ask::ResetSetting(id) => self.reset_setting(&id),
            Ask::PreviewSettings(values) => self.preview_settings(values),
            Ask::SetScope(path) => self.set_scope(path),
            Ask::SetPluginEnabled(id, enabled) => self.set_plugin_enabled(&id, enabled),
            Ask::SetSecret(change) => self.set_secret(*change),
            Ask::SetMenu(menu, entries) => self.set_menu(menu, entries),
            Ask::Bind {
                layer,
                input,
                action,
                ..
            } => self.bind(&layer, &input, action),
            _ => {}
        }
    }

    /// What is drawn: again, as a screenshot, the row of hints.
    fn apply_drawing(&mut self, command: Ask) {
        match command {
            Ask::Redraw(mode) => {
                self.output.redraw = true;
                if mode == RefreshMode::Full {
                    // Everything, also beneath an overlay.
                    let bounds = self.framebuffer.bounds();
                    self.invalidate(bounds);
                }
                self.output.request_refresh(mode);
            }
            Ask::Screenshot(path) => {
                // The whole screen is drawn anew, and saved as it is.
                self.frame.screenshot = Some(path);
                let bounds = self.framebuffer.bounds();
                self.invalidate(bounds);
            }
            Ask::ShowHints => self.show_hints(),
            _ => {}
        }
    }

    /// What the shell does for the kernel: firmware, Wi-Fi, the clipboard,
    /// speech, servers, sockets and HTTP.
    /// Speaks `speech` with the system's voice.
    pub(crate) fn speak(&mut self, speech: paperpaw_sdk::Speech) {
        let screens = self.stack.len();
        let system = self.io.speech.system;
        self.io
            .speech
            .speak(speech, system, screens, &mut self.output.commands);
    }

    /// Stops speaking.
    pub(crate) fn stop_speaking(&mut self) {
        self.io.speech.stop();
    }

    /// A text to speak, or a native plugin's stop (`native_host::speech`): its
    /// own speech only; it reaches here from the command stage alone (an
    /// interface-6 plugin's is refused in `vet_reserved`).
    fn apply_speak(&mut self, speech: paperpaw_sdk::Speech) {
        if native_speech::is_stop(speech.reply()) {
            if let Some(owner) = speech.params().get(native_speech::OWNER) {
                self.io.speech.stop_owned(owner);
            }
            return;
        }
        self.speak(speech);
        self.io.focus_spoken = false;
    }

    fn apply_io(&mut self, command: Ask) {
        // Network, store and firmware work want the heap: the hyphenation
        // tables open give theirs back (opened again at the next word).
        if wants_heap(&command) {
            self.shared.hyphenation.close_tables();
        }
        let (network, screens) = (self.shared.caps.network, self.stack.len());
        let out = &mut self.output.commands;
        match command {
            Ask::Firmware(command) => {
                let install = matches!(
                    command,
                    FirmwareCommand::Install { .. } | FirmwareCommand::InstallForeign { .. }
                );
                // No plugin installs firmware on a battery near empty, the
                // device not charging: checked as the writing would begin.
                if let Some(firmware) = &mut self.shared.firmware
                    && install
                    && !paperpaw_sdk::firmware::battery_allows_install(&self.shared.status)
                {
                    firmware.state = FirmwareState::Failed(InstallFailure::LowBattery);
                    out.push(crate::Ask::emit(&events::FIRMWARE_CHANGED, ()));
                } else if self.shared.firmware.is_some() {
                    self.io.firmware_calls.push(command);
                } else {
                    self.warn_runtime(String::from("PaperPaw is not this device's firmware"));
                }
            }
            Ask::NoNetwork => {
                if self.network_work_waiting() {
                    self.fail_waiting_network();
                }
            }
            Ask::Bluetooth(request) => self.apply_bluetooth(*request),
            // Reserved (ADR 0031): no link in this release, said as such.
            Ask::Developer(request) => {
                if let paperpaw_sdk::developer::DevCommand::Open { link, events } =
                    request.command()
                {
                    let failed = paperpaw_sdk::developer::DevEvent::Failed {
                        link: link.clone(),
                        error: paperpaw_sdk::developer::DevError::NotAvailable,
                    };
                    self.output
                        .commands
                        .push(Ask::Emit(events.clone(), failed.into_params()));
                }
            }
            Ask::Wifi(command) => match &mut self.shared.wifi {
                Some(wifi) => {
                    if command == WifiCommand::Scan {
                        wifi.scanning = true;
                    }
                    self.io.wifi_calls.push(command);
                }
                None => self.warn_runtime(String::from(
                    "Wi-Fi is not managed by PaperPaw on this device",
                )),
            },
            Ask::SetClipboard(text) => {
                self.shared.clipboard.set(clipped(&text));
                self.io.clipboard.copy(self.shared.clipboard.get());
            }
            Ask::ReadClipboard(reply, params) if self.io.clipboard.system => {
                self.io.clipboard.read(reply, params);
            }
            Ask::ReadClipboard(reply, params) => self.reply_clipboard(reply, params),
            Ask::Speak(speech) => self.apply_speak(*speech),
            Ask::StopSpeaking => {
                self.stop_speaking();
                self.io.focus_spoken = false;
            }
            // No shell plays sound yet (reserved): not played, at once.
            Ask::PlaySound(sound) => {
                let (reply, params) = sound.answer(false);
                self.output.commands.push(Ask::Emit(reply, params));
            }
            Ask::StopSound => {}
            Ask::Serve {
                server,
                port,
                events,
                ..
            } => self
                .io
                .servers
                .serve(server, port, events, network, screens, out),
            Ask::StopServing(server) => self.io.servers.stop(&server, out),
            Ask::Respond(response) => {
                self.io.servers.respond(*response, &*self.shared.storage);
            }
            command @ (Ask::Connect { .. }
            | Ask::SocketSend { .. }
            | Ask::SocketRead { .. }
            | Ask::Disconnect(_)
            | Ask::Broadcast(_)
            | Ask::StartTls { .. }) => self.socket_command(command),
            Ask::Http(request) => {
                let reader = self.shared.reader;
                self.io
                    .http
                    .request(*request, network, reader, &*self.shared.storage, out)
            }
            _ => {}
        }
    }
}

/// Whether `command` starts work that wants much of the heap: the Wi-Fi
/// radio on or joining, a request, a connection or a server, or the
/// firmware's check, download or install.
fn wants_heap(command: &Ask) -> bool {
    match command {
        Ask::Wifi(wifi) => !matches!(wifi, WifiCommand::Off | WifiCommand::Leave),
        Ask::Firmware(_)
        | Ask::Http(_)
        | Ask::Connect { .. }
        | Ask::StartTls { .. }
        | Ask::Serve { .. } => true,
        _ => false,
    }
}

/// Whether `command` changes how the device is set up: settings, secrets,
/// plugins, menus, key bindings, slots.
fn changes_setup(command: &Ask) -> bool {
    matches!(
        command,
        Ask::SetSetting(..)
            | Ask::ResetSetting(_)
            | Ask::PreviewSettings(_)
            | Ask::SetScope(_)
            | Ask::SetPluginEnabled(..)
            | Ask::RemovePlugin(_)
            | Ask::SetSecret(_)
            | Ask::SetMenu(..)
            | Ask::Bind { .. }
            | Ask::BindSlot(..)
            | Ask::LoadPlugin(_)
            | Ask::InstallPlugin(..)
            // Leads to an install (the store asks, then installs).
            | Ask::RequestPlugins { .. }
    )
}

/// What `command` does, for a warning.
fn command_name(command: &Ask) -> &'static str {
    match command {
        Ask::SetSetting(..) | Ask::ResetSetting(_) | Ask::PreviewSettings(_) => "settings changed",
        Ask::SetScope(_) => "a book's settings",
        Ask::SetPluginEnabled(..)
        | Ask::RemovePlugin(_)
        | Ask::LoadPlugin(_)
        | Ask::InstallPlugin(..) => "plugins changed",
        Ask::RequestPlugins { .. } => "plugins asked for",
        Ask::SetSecret(_) => "secrets changed",
        Ask::SetMenu(..) => "menus changed",
        Ask::Bind { .. } => "keys bound",
        Ask::BindSlot(..) => "slots bound",
        _ => "this",
    }
}

/// What only some may change: other plugins' secrets, settings that keep
/// the device safe, the sleep slot (see [`vet_reserved`]).
pub(crate) struct Reserved<'a> {
    settings: &'a paperpaw_sdk::Settings,
    /// The plugin of the settings editor (the screen of the settings
    /// slot): the reader's own editor.
    editor: Option<&'a str>,
    /// The plugin of the keyboard (the screen of the keyboard slot),
    /// which answers what it was asked to, and sees what is typed anyway.
    keyboard: Option<&'a str>,
}

impl<'a> Reserved<'a> {
    /// The single authority rule for guarded settings and reserved commands.
    pub(crate) fn guarded_exempt(&self, owner: &str) -> bool {
        self.editor == Some(owner) || owner == crate::meter::CORE
    }

    pub(crate) fn of(
        settings: &'a paperpaw_sdk::Settings,
        registry: &'a crate::registry::Registry,
    ) -> Self {
        let editor = registry
            .resolve_slot(slots::SETTINGS.as_str())
            .map(Id::namespace);
        let keyboard = registry
            .resolve_slot(slots::KEYBOARD.as_str())
            .map(Id::namespace);
        Self {
            settings,
            editor,
            keyboard,
        }
    }
}

/// Whether `command` sends text typed for a setting, or asks for it
/// ([`events::SETTING_TYPED`] as the event it emits or is answered
/// with), with the parameters that name the setting; `Some(None)` where
/// what comes from outside could name any (a server's, a socket's).
fn typed_for(command: &Ask) -> Option<Option<&Params>> {
    let reply = |params: &Params| {
        params.get(paperpaw_sdk::builtin::params::REPLY) == Some(events::SETTING_TYPED.as_str())
    };
    let typed = |event: &Id| *event == events::SETTING_TYPED;
    match command {
        Ask::Emit(event, params) | Ask::ReadClipboard(event, params) if typed(event) => {
            Some(Some(params))
        }
        Ask::OpenSlot(_, params)
        | Ask::OpenScreen(_, params)
        | Ask::Replace(_, params)
        | Ask::OpenInSlot(_, _, params)
        | Ask::RunAction(_, params)
        | Ask::RunOriginal(_, params)
            if reply(params) =>
        {
            Some(Some(params))
        }
        Ask::Http(request) if typed(request.reply()) => Some(Some(request.params())),
        Ask::Speak(speech) if typed(speech.reply()) => Some(Some(speech.params())),
        Ask::PlaySound(sound) if typed(sound.reply()) => Some(Some(sound.params())),
        Ask::Serve { events, .. } | Ask::Connect { events, .. } if typed(events) => Some(None),
        Ask::Broadcast(broadcast) if typed(broadcast.events()) => Some(None),
        _ => None,
    }
}

/// Drops from `out[from..]` what `owner` may not ask, and tells whether
/// it did: another plugin's secret, another plugin's secret setting or
/// setting that keeps the device safe (`SettingSpec::guarded`) set, reset
/// or typed for (text sent for it, or asked for from the keyboard, the
/// clipboard or anywhere else, see [`typed_for`]), the sleep slot. The
/// settings editor may: it is how the reader changes them. So may the
/// kernel's own handlers, which set what was typed once it was vetted,
/// and the keyboard answer what it was asked.
pub(crate) fn vet_reserved(
    out: &mut Vec<Ask>,
    from: usize,
    owner: &str,
    reserved: &Reserved<'_>,
) -> bool {
    // Bluetooth commands say who sent them: what a plugin may do with a
    // device depends on it.
    for command in &mut out[from..] {
        if let Ask::Bluetooth(request) = command
            && let Ok(plugin) = Id::parse(owner)
        {
            request.set_from(plugin);
        }
    }
    let editor = reserved.guarded_exempt(owner);
    // Asked without the setting's spec: no lack of room for one lets a
    // guarded setting or a secret through (#248).
    let kept =
        |id: &str| reserved.settings.defines_guarded(id) || reserved.settings.defines_secret(id);
    let foreign = |id: &str| id.split('.').next() != Some(owner) && kept(id);
    let guarded = |id: &Id| foreign(id.as_str());
    let keyboard = reserved.keyboard == Some(owner);
    let before = out.len();
    let mut index = 0;
    out.retain(|command| {
        // The host's own speech replies and stop request: only a native
        // plugin's command stage makes them, or `event.spoken` could be
        // forged for another plugin; no plugin is exempt, the settings
        // editor included.
        let host_speech = matches!(command, Ask::Speak(speech)
            if native_speech::is_reply(speech.reply()) || native_speech::is_stop(speech.reply()));
        let refused = index >= from
            && (host_speech
                || !editor
                    && match command {
                        Ask::SetSecret(change) => change.id.split('.').next() != Some(owner),
                        Ask::SetSetting(id, _) | Ask::ResetSetting(id) => guarded(id),
                        // Text typed for another plugin's secret or guarded
                        // setting, or asked for: the kernel would set it.
                        command if !keyboard && typed_for(command).is_some() => {
                            typed_for(command).flatten().is_none_or(|params| {
                                params
                                    .get(paperpaw_sdk::builtin::params::ID)
                                    .is_some_and(foreign)
                            })
                        }
                        // The sleep screen shows over the lock; the settings
                        // editor has these rights.
                        Ask::BindSlot(slot, _) => [
                            slots::SLEEP,
                            slots::OFF,
                            slots::RESTART,
                            slots::START,
                            slots::SETTINGS,
                        ]
                        .contains(slot),
                        _ => false,
                    });
        index += 1;
        !refused
    });
    out.len() != before
}

/// `text` cut to what the clipboard holds, at a character boundary.
pub(crate) fn clipped(text: &str) -> String {
    let mut end = text.len().min(paperpaw_sdk::MAX_CLIPBOARD);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    String::from(&text[..end])
}

#[cfg(test)]
mod catalog_tests;
