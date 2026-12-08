//! Screens with pictures shown in grays on panels of black and white:
//! when, and when not (a screen without pictures, a refresh set exactly).

use super::*;
use crate::Staging;
use crate::gray_later::{GRAY_REST_MS, GRAY_REST_PAGE_MS};
use core::cell::Cell;

/// A home screen with a picture over most of it, or none (`in_grays`).
struct CoverPlugin {
    in_grays: bool,
}

struct CoverScreen {
    /// It draws its picture.
    in_grays: bool,
}

impl crate::testing::Fake for CoverScreen {
    fn draw(&mut self, canvas: &mut Canvas<'_>, env: &Place<'_>) {
        let image = paperpaw_sdk::document::ImageRef {
            path: "p.gray".into(),
            width: 8,
            height: 8,
        };
        if self.in_grays {
            crate::kit::ui::draw_image(canvas, env.storage(), &image, Rect::new(10, 10, 60, 60));
        }
    }

    fn on_action(&mut self, _: &Id, _: &mut Turn<'_, '_>) -> Handled {
        Handled::No
    }
}

/// A half screen over the page, as a dialog is.
struct OverScreen;

impl crate::testing::Fake for OverScreen {
    fn region(&self, _: &Place<'_>) -> Option<Rect> {
        Some(Rect::new(0, 45, 90, 45))
    }

    fn draw(&mut self, canvas: &mut Canvas<'_>, _: &Place<'_>) {
        canvas.fill_rect(0, 45, 90, 45, Color::BLACK);
    }

    fn on_action(&mut self, _: &Id, _: &mut Turn<'_, '_>) -> Handled {
        Handled::No
    }
}

fn cover_plugin(kept: CoverPlugin) -> impl Fn(&mut Staging) -> Result<(), RegisterError> {
    move |r| {
        let in_grays = kept.in_grays;
        r.add_fake(crate::testing::FakeSpec::new(
            Id::new_static("cover.page"),
            "page",
            Box::new(move |_, _| Box::new(CoverScreen { in_grays })),
        ))?;
        // Another full screen with no pictures to show in grays, and a half
        // screen over it (a dialog).
        r.add_fake(crate::testing::FakeSpec::new(
            Id::new_static("cover.plain"),
            "plain",
            Box::new(|_, _| Box::new(CoverScreen { in_grays: false })),
        ))?;
        r.add_fake(crate::testing::FakeSpec::new(
            Id::new_static("cover.over"),
            "over",
            Box::new(|_, _| Box::new(OverScreen)),
        ))?;
        r.add_fake(crate::testing::FakeSpec::new(
            Id::new_static("cover.book"),
            "book",
            Box::new(move |_, _| Box::new(CoverScreen { in_grays })),
        ))?;
        r.bind_slot(
            slots::READER,
            Id::new_static("cover.book"),
            Priority::DEFAULT,
        )?;
        r.bind_slot(slots::HOME, Id::new_static("cover.page"), Priority::DEFAULT)
    }
}

/// What [`cover_plugin`] registers under.
fn cover_plugin_manifest() -> Manifest {
    Manifest::new(Id::new_static("cover"), "Cover", Version::new(1, 0, 0))
        .uses(paperpaw_sdk::Uses::NOTHING)
}

/// A kernel showing [`CoverScreen`] on `format`, with `config`; whether
/// it came up in grays.
fn comes_up_in_grays(format: PixelFormat, in_grays: bool, config: &str) -> (Kernel, bool) {
    use paperpaw_sdk::image::{GrayWriter, ImageSink};
    let storage = paperpaw_sdk::MemoryStorage::new().with("paperpaw.ini", config);
    let mut writer = GrayWriter::new(&storage, "p.gray");
    writer.start(8, 8).unwrap();
    for _ in 0..8 {
        writer.row(&[90; 8]).unwrap();
    }
    writer.finish().unwrap();
    let device = DEVICE.with_display(DEVICE.display.with_format(format));
    let mut kernel = Kernel::builder(device)
        .storage(storage)
        .items(
            cover_plugin_manifest(),
            cover_plugin(CoverPlugin { in_grays }),
        )
        .build()
        .unwrap();
    let effects = kernel.start(Instant(0));
    assert!(effects.refresh().is_some());
    (kernel, effects.grays())
}

/// The screen's frame is drawn and shown, then the calm passes: the effects
/// of the call after the calm.
fn after_the_calm(kernel: &mut Kernel) -> crate::Effects {
    render(kernel);
    // The call after the frame is shown begins the calm.
    let effects = kernel.tick(Instant(100));
    assert!(!effects.grays() && effects.refresh().is_none());
    assert_eq!(effects.wake_at(), Some(Instant(100 + GRAY_REST_MS)));
    kernel.tick(Instant(100 + GRAY_REST_MS))
}

#[test]
fn screens_with_pictures_come_up_in_black_and_white_and_get_grays_when_calm() {
    // Shown at once in black and white, the covers dithered.
    let (mut kernel, grays) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    assert!(!grays);
    // The grays follow by themselves after a calm.
    let effects = after_the_calm(&mut kernel);
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    // And once only: nothing is due after the pass.
    let effects = kernel.tick(Instant(9_000));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    // Drawn again after grays: in black and white.
    let effects = kernel.draw_again(Instant(10_000));
    assert!(effects.refresh().is_some() && !effects.grays());
}

#[test]
fn the_grays_wait_for_calm_and_a_key_begins_the_wait_again() {
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    assert_eq!(
        kernel.tick(Instant(100)).wake_at(),
        Some(Instant(100 + GRAY_REST_MS))
    );
    // Not yet.
    let effects = kernel.tick(Instant(2_000));
    assert!(effects.refresh().is_none());
    // A key: the calm is counted from it, the pass is not lost.
    press(&mut kernel, 2_500, "down");
    let effects = kernel.tick(Instant(4_000));
    assert!(!effects.grays() && effects.refresh().is_none());
    // Not after the old three seconds of calm, nor just short of the rest:
    // the pass is for a device that lies still (Decision 216, #308).
    for at in [5_600, 2_600 + GRAY_REST_MS - 1_000] {
        let effects = kernel.tick(Instant(at));
        assert!(!effects.grays() && effects.refresh().is_none(), "at {at}");
    }
    let effects = kernel.tick(Instant(2_600 + GRAY_REST_MS));
    assert!(effects.refresh().is_some() && effects.grays());
}

#[test]
fn no_pass_where_the_setting_is_off_the_screen_says_no_or_the_panel_has_grays() {
    for (format, in_grays, config) in [
        (
            PixelFormat::Mono1,
            true,
            "[core]\npictures-in-grays = false\n",
        ),
        (PixelFormat::Mono1, false, ""),
        (PixelFormat::Gray4, true, ""),
    ] {
        let (mut kernel, grays) = comes_up_in_grays(format, in_grays, config);
        assert!(!grays);
        render(&mut kernel);
        let effects = kernel.tick(Instant(100));
        assert!(effects.wake_at().is_none());
        let effects = kernel.tick(Instant(9_000));
        assert!(effects.refresh().is_none());
    }
}

#[test]
fn a_refresh_set_exactly_is_not_turned_into_grays_and_keeps_the_pass() {
    use crate::gray_later::Phase;
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    assert_eq!(
        kernel.tick(Instant(100)).wake_at(),
        Some(Instant(100 + GRAY_REST_MS))
    );
    let whole = kernel.framebuffer.bounds();
    // A focus step: the screen set its refresh exactly. Not grays, and the
    // pass is not lost.
    kernel.invalidate(whole);
    kernel.output.refresh_set = Some(RefreshMode::Fast);
    let effects = kernel.finish();
    assert!(!effects.grays());
    assert_eq!(
        effects.refresh().map(|(_, mode)| mode),
        Some(RefreshMode::Fast)
    );
    assert_eq!(
        kernel.frame.gray_later.phase,
        Phase::At(Instant(100 + GRAY_REST_MS))
    );
    render(&mut kernel);
    let effects = kernel.tick(Instant(100 + GRAY_REST_MS));
    assert!(effects.refresh().is_some() && effects.grays());
}

#[test]
fn a_dialog_over_the_screen_holds_the_pass_and_another_screen_drops_it() {
    // A dialog: the pass waits, and is counted from when it is gone.
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    kernel.tick(Instant(100));
    kernel.open_screen(
        Instant(500),
        Id::new_static("cover.over"),
        paperpaw_sdk::Params::new(),
    );
    render(&mut kernel);
    let effects = kernel.tick(Instant(3_500));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    press(&mut kernel, 4_000, "back");
    // Not while it waits to be counted from its closing: the pass comes the
    // rest after the last thing that happened.
    kernel.tick(Instant(5_000));
    let effects = kernel.tick(Instant(5_000 + GRAY_REST_MS));
    assert!(effects.refresh().is_some() && effects.grays());
    // Another full screen without pictures for grays: no pass for the first.
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    kernel.tick(Instant(100));
    kernel.open_screen(
        Instant(500),
        Id::new_static("cover.plain"),
        paperpaw_sdk::Params::new(),
    );
    render(&mut kernel);
    let effects = kernel.tick(Instant(3_500));
    assert!(effects.refresh().is_none() && !effects.grays());
    assert!(effects.wake_at().is_none());
}

#[test]
fn a_screen_that_had_its_grays_keeps_them_until_a_key_and_a_frame_after_grays_loses_nothing() {
    use crate::gray_later::Phase;
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    assert!(after_the_calm(&mut kernel).grays());
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Done);
    let whole = kernel.framebuffer.bounds();
    // It draws itself again (Home each minute): in grays at once.
    kernel.invalidate(whole);
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    // A key, then it draws itself: black and white first, grays after.
    press(&mut kernel, 9_000, "down");
    kernel.invalidate(whole);
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && !effects.grays());
    assert_eq!(kernel.frame.gray_later.phase, Phase::Asked);
    // The X4's shell shows the next frame after grays drawn again: that
    // frame does not end the wait.
    let effects = kernel.draw_again(Instant(9_200));
    assert!(effects.refresh().is_some() && !effects.grays());
    assert_eq!(kernel.frame.gray_later.phase, Phase::Asked);
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Pictured);
}

#[test]
fn the_screen_a_device_sleeps_on_is_in_grays_at_once_and_a_page_with_a_follow_up_is_counted_in_it()
{
    use crate::gray_later::Phase;
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    kernel.sleep = true;
    let whole = kernel.framebuffer.bounds();
    kernel.invalidate(whole);
    let effects = kernel.finish();
    assert!(effects.sleep() && effects.grays());
    assert_eq!(kernel.frame.gray_later.phase, Phase::Nothing);
    // The pictures of a page may come in the frame after it: the wait stays
    // while that follow-up waits, and ends when it has none to show.
    kernel.frame.gray_later.phase = Phase::Asked;
    kernel.frame.followup = Some(crate::native_host::commands::Followup {
        screen: paperpaw_sdk::ScreenKey::new(1),
        mode: None,
        areas: Vec::new(),
    });
    kernel.gray_seen(0, 8_100);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Asked);
    kernel.frame.followup = None;
    kernel.gray_seen(0, 8_100);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Nothing);
    kernel.frame.gray_later.phase = Phase::Asked;
    kernel.gray_seen(3_600, 8_100);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Pictured);
}

#[test]
fn the_picture_pass_in_grays_covers_every_row() {
    let (mut kernel, grays) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    assert!(!grays);
    assert!(after_the_calm(&mut kernel).grays());
    let mut next_row = 0;
    assert!(kernel.render_gray(&mut |top, rows| {
        assert_eq!(top, next_row);
        assert_eq!(rows.format, PixelFormat::Gray2);
        next_row += rows.height;
    }));
    assert_eq!(next_row, DEVICE.display.height);
}

#[test]
fn a_book_page_with_pictures_gets_its_grays_after_a_short_rest_and_a_turn_waits_again() {
    // #511: a page of a book (the reader's slot) is shown at once in black and
    // white, its pictures dithered, and in grays once it stayed a few seconds.
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    let effects = kernel.open_slot(Instant(500), slots::READER, paperpaw_sdk::Params::new());
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    let calm = kernel.tick(Instant(600)).wake_at();
    assert_eq!(calm, Some(Instant(600 + GRAY_REST_PAGE_MS)));
    // A turn before then: the next page is black and white, its wait begins
    // again, and no pass comes for the page before.
    press(&mut kernel, 3_000, "down");
    let whole = kernel.framebuffer.bounds();
    kernel.invalidate(whole);
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    let effects = kernel.tick(Instant(600 + GRAY_REST_PAGE_MS));
    assert!(effects.refresh().is_none() && !effects.grays());
    assert_eq!(
        effects.wake_at(),
        Some(Instant(600 + 2 * GRAY_REST_PAGE_MS))
    );
    // The page stays: one pass in grays, and nothing after it.
    let effects = kernel.tick(Instant(600 + 2 * GRAY_REST_PAGE_MS));
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    let effects = kernel.tick(Instant(600 + 2 * GRAY_REST_MS));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    // A small change with no key (the clock) leaves the page in grays: the
    // shell keeps it for the next page.
    kernel.invalidate(Rect::new(0, 0, 8, 8));
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && effects.grays());
}

#[test]
fn a_pass_due_in_a_call_that_makes_a_frame_comes_within_the_retry_with_no_event() {
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    render(&mut kernel);
    assert_eq!(
        kernel.tick(Instant(100)).wake_at(),
        Some(Instant(100 + GRAY_REST_MS))
    );
    // The calm is over in a call that itself draws a part of the screen.
    kernel.invalidate(Rect::new(0, 0, 8, 8));
    let effects = kernel.tick(Instant(100 + GRAY_REST_MS));
    assert!(!effects.grays() && effects.refresh().is_some());
    render(&mut kernel);
    let wake = effects.wake_at().expect("a call is asked for");
    assert!(
        wake.0 > 100 + GRAY_REST_MS && wake.0 <= 100 + GRAY_REST_MS + 250,
        "{wake:?}"
    );
    let effects = kernel.tick(wake);
    assert!(effects.refresh().is_some() && effects.grays());
}

/// A home screen with no picture in its first frame; one cell comes later (a cover).
struct LateScreen(Rc<Cell<bool>>);

impl crate::testing::Fake for LateScreen {
    fn draw(&mut self, canvas: &mut Canvas<'_>, env: &Place<'_>) {
        if self.0.get() {
            let image = paperpaw_sdk::document::ImageRef {
                path: "p.gray".into(),
                width: 8,
                height: 8,
            };
            for x in [10, 40] {
                crate::kit::ui::draw_image(canvas, env.storage(), &image, Rect::new(x, 10, 20, 20));
            }
        }
    }

    fn on_action(&mut self, _: &Id, _: &mut Turn<'_, '_>) -> Handled {
        Handled::No
    }
}

/// What registers [`LateScreen`] as the home screen, under "late".
fn late_plugin(late: Rc<Cell<bool>>) -> impl Fn(&mut Staging) -> Result<(), RegisterError> {
    move |r| {
        let late = late.clone();
        r.add_fake(crate::testing::FakeSpec::new(
            Id::new_static("late.home"),
            "home",
            Box::new(move |_, _| Box::new(LateScreen(late.clone()))),
        ))?;
        r.bind_slot(slots::HOME, Id::new_static("late.home"), Priority::DEFAULT)
    }
}

/// [`LateScreen`] on a panel of black and white, its first frame shown.
fn late_kernel() -> (Kernel, Rc<Cell<bool>>) {
    use paperpaw_sdk::image::{GrayWriter, ImageSink};
    let late = Rc::new(Cell::new(false));
    let storage = paperpaw_sdk::MemoryStorage::new();
    let mut writer = GrayWriter::new(&storage, "p.gray");
    writer.start(8, 8).unwrap();
    for _ in 0..8 {
        writer.row(&[90; 8]).unwrap();
    }
    writer.finish().unwrap();
    let device = DEVICE.with_display(DEVICE.display.with_format(PixelFormat::Mono1));
    let mut kernel = Kernel::builder(device)
        .storage(storage)
        .items(
            Manifest::new(Id::new_static("late"), "Late", Version::new(1, 0, 0))
                .uses(paperpaw_sdk::Uses::NOTHING),
            late_plugin(late.clone()),
        )
        .build()
        .unwrap();
    assert!(kernel.start(Instant(0)).refresh().is_some());
    render(&mut kernel);
    kernel.tick(Instant(100));
    (kernel, late)
}

/// A cover comes: its cell is drawn in a call of its own (no key).
fn a_cover_comes(kernel: &mut Kernel, late: &Cell<bool>) -> crate::Effects {
    late.set(true);
    kernel.invalidate(Rect::new(10, 10, 20, 20));
    kernel.finish()
}

#[test]
fn a_cover_that_comes_after_the_first_frame_gets_one_pass_after_the_calm() {
    use crate::gray_later::Phase;
    let (mut kernel, late) = late_kernel();
    assert_eq!(kernel.frame.gray_later.phase, Phase::Nothing);
    // The cell is shown dithered, and grays are due once the calm is over.
    let effects = a_cover_comes(&mut kernel, &late);
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    let calm = kernel.tick(Instant(200)).wake_at();
    assert_eq!(calm, Some(Instant(200 + GRAY_REST_MS)));
    let effects = kernel.tick(Instant(200 + GRAY_REST_MS));
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    // On the X4 a frame while grays are shown is drawn again whole (the
    // shell's `draw_again`, the part itself is never rendered), and a part is
    // never marked in grays. A second cover after the pass has pictures: that
    // frame counts them, and grays are due again, exactly once.
    late.set(true);
    kernel.invalidate(Rect::new(40, 10, 20, 20));
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && !effects.grays());
    let effects = kernel.draw_again(Instant(1_000 + GRAY_REST_MS));
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Pictured);
    kernel.tick(Instant(1_100 + GRAY_REST_MS));
    let effects = kernel.tick(Instant(1_100 + 2 * GRAY_REST_MS));
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    let effects = kernel.tick(Instant(1_100 + 4 * GRAY_REST_MS));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
}

#[test]
fn a_part_without_pictures_leaves_the_grays_of_the_screen_as_they_are() {
    use crate::gray_later::Phase;
    let (mut kernel, late) = late_kernel();
    a_cover_comes(&mut kernel, &late);
    render(&mut kernel);
    kernel.tick(Instant(200));
    assert!(kernel.tick(Instant(200 + GRAY_REST_MS)).grays());
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Done);
    // The clock: a small part with no picture, not in grays, no pass after.
    late.set(false);
    kernel.invalidate(Rect::new(40, 40, 10, 10));
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Done);
    let effects = kernel.tick(Instant(200 + 4 * GRAY_REST_MS));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
}

#[test]
fn a_focus_moved_over_a_cover_costs_no_pass() {
    use crate::gray_later::Phase;
    let (mut kernel, late) = late_kernel();
    late.set(true);
    // A key, and its frame is a part of the screen: no wait begins.
    press(&mut kernel, 500, "down");
    kernel.invalidate(Rect::new(10, 10, 20, 20));
    let effects = kernel.finish();
    assert!(effects.refresh().is_some() && !effects.grays());
    assert_eq!(kernel.frame.gray_later.phase, Phase::Nothing);
    render(&mut kernel);
    let effects = kernel.tick(Instant(9_000));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
}

#[test]
fn the_grays_come_back_after_every_rest_where_a_move_dithered_the_pictures_again() {
    use crate::gray_later::Phase;
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, true, "");
    assert!(after_the_calm(&mut kernel).grays());
    render(&mut kernel);
    assert_eq!(kernel.frame.gray_later.phase, Phase::Done);
    // Already gray and nothing changed: no pass again, however long it rests.
    for at in [2 * GRAY_REST_MS, 4 * GRAY_REST_MS] {
        let effects = kernel.tick(Instant(at));
        assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    }
    // Twice: a move (a part of the screen, as the focus moves), the shell draws
    // the screen again whole in black and white, and after the next rest the
    // grays come again, and once.
    let mut last = 4 * GRAY_REST_MS;
    for _ in 0..2 {
        last += 1_000;
        press(&mut kernel, last, "down");
        kernel.invalidate(Rect::new(0, 0, 8, 8));
        let effects = kernel.finish();
        assert!(effects.refresh().is_some() && !effects.grays());
        let effects = kernel.draw_again(Instant(last + 200));
        assert!(effects.refresh().is_some() && !effects.grays());
        render(&mut kernel);
        assert_eq!(kernel.frame.gray_later.phase, Phase::Pictured);
        kernel.tick(Instant(last + 300));
        let early = kernel.tick(Instant(last + GRAY_REST_MS - 1_000));
        assert!(!early.grays() && early.refresh().is_none());
        last += 300 + GRAY_REST_MS;
        let effects = kernel.tick(Instant(last));
        assert!(effects.refresh().is_some() && effects.grays());
        render(&mut kernel);
        assert_eq!(kernel.frame.gray_later.phase, Phase::Done);
        last += 4 * GRAY_REST_MS;
        let effects = kernel.tick(Instant(last));
        assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    }
}

/// A page of text that counts its draws.
struct CountedPage(Rc<Cell<u32>>);

impl crate::testing::Fake for CountedPage {
    fn draw(&mut self, canvas: &mut Canvas<'_>, _: &Place<'_>) {
        self.0.set(self.0.get() + 1);
        canvas.fill_rect(10, 10, 20, 4, Color::BLACK);
    }

    fn on_action(&mut self, _: &Id, _: &mut Turn<'_, '_>) -> Handled {
        Handled::No
    }
}

/// How often a book page with no pictures is drawn as it opens, where its
/// plugin `runs` (an instance with no image of its own) or is the kernel's.
fn page_draws(runs: bool) -> u32 {
    let draws = Rc::new(Cell::new(0));
    let counted = draws.clone();
    let device = DEVICE.with_display(DEVICE.display.with_format(PixelFormat::Mono1));
    let mut kernel = Kernel::builder(device)
        .items(
            Manifest::new(Id::new_static("text"), "Text", Version::new(1, 0, 0))
                .uses(paperpaw_sdk::Uses::NOTHING),
            move |r: &mut Staging| {
                let counted = counted.clone();
                r.add_fake(crate::testing::FakeSpec::new(
                    Id::new_static("text.book"),
                    "book",
                    Box::new(move |_, _| Box::new(CountedPage(counted.clone()))),
                ))?;
                r.bind_slot(
                    slots::READER,
                    Id::new_static("text.book"),
                    Priority::DEFAULT,
                )
            },
        )
        .build()
        .unwrap();
    if runs {
        kernel
            .shared
            .native_instances
            .test_insert(Id::new_static("text"), None, true)
            .unwrap();
    }
    kernel.start(Instant(0));
    render(&mut kernel);
    draws.set(0);
    let effects = kernel.open_slot(Instant(500), slots::READER, paperpaw_sdk::Params::new());
    assert!(effects.refresh().is_some() && !effects.grays());
    render(&mut kernel);
    draws.get()
}

#[test]
fn a_book_page_is_drawn_once_not_counted_first() {
    // #267: a count of pictures before the frame is one more draw of the
    // whole screen; a book page counts them in its own frame (#511), whether
    // its plugin holds a picture or it is no plugin's.
    assert_eq!(page_draws(true), 1);
    assert_eq!(page_draws(false), 1);
}

#[test]
fn menu_text_gets_its_grays_after_a_rest_where_asked_and_not_on_a_book_page() {
    // A screen with no pictures, the interface's text in grays.
    let on = "[core]\nui-text-in-grays = true\n";
    let (mut kernel, grays) = comes_up_in_grays(PixelFormat::Mono1, false, on);
    assert!(!grays);
    let effects = after_the_calm(&mut kernel);
    assert!(effects.refresh().is_some() && effects.grays());
    render(&mut kernel);
    // Once only.
    let effects = kernel.tick(Instant(9_000));
    assert!(effects.refresh().is_none() && effects.wake_at().is_none());
    // Also with pictures in grays off.
    let both = "[core]\nui-text-in-grays = true\npictures-in-grays = false\n";
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, false, both);
    assert!(after_the_calm(&mut kernel).grays());
    // Not on a panel that shows grays at once.
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Gray4, false, on);
    render(&mut kernel);
    assert!(kernel.tick(Instant(100)).wake_at().is_none());
    // Not on a book page: its smooth text is its own setting.
    let (mut kernel, _) = comes_up_in_grays(PixelFormat::Mono1, false, on);
    render(&mut kernel);
    kernel.tick(Instant(100));
    kernel.open_slot(Instant(200), slots::READER, paperpaw_sdk::Params::new());
    render(&mut kernel);
    let effects = kernel.tick(Instant(300));
    assert!(effects.wake_at().is_none(), "{:?}", effects.wake_at());
    let effects = kernel.tick(Instant(300 + GRAY_REST_MS));
    assert!(!effects.grays());
}
