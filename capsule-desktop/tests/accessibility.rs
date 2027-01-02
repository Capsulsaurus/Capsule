//! What a screen reader is told of the culling surface: the role, the name and the state of every
//! control, read back with the assertions of GTK's own tests, and what is announced.
//!
//! GTK keeps that only with `GTK_A11Y=test`, so `mise run test-desktop` runs these by themselves.
//! Each table below is compared as a whole. A control that is added is in none, and fails it.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int};
use std::sync::Arc;
use std::time::{Duration, Instant};

use capsule_app::pass::{StepFlag, Verb};
use capsule_app::recent::{Place, Recent};
use capsule_app::remember::testing::MockKeyStore;
use capsule_app::remember::{KeyStore, Notes};
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::CullFlag;
use capsule_desktop::browse::Kind;
use capsule_desktop::library::Intent;
use capsule_desktop::pictures::Unreadable;
use capsule_desktop::remember::Keys;
use capsule_i18n::Value;
use gtk4::gdk::{Key, ModifierType};
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{AccessibleProperty, AccessibleRelation, AccessibleRole, AccessibleState, ffi, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use tempfile::TempDir;
use uuid::Uuid;

use self::common::{App, CONTROL, filled, with_a_stack, with_many, write_photo};

mod common;

/// How often a wait looks again.
const TICK: Duration = Duration::from_millis(20);

thread_local! {
    static ANNOUNCED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Stands in for GTK's own in this program, for the app and for libadwaita, which announces its
/// toasts: the test backend has no function for an announcement, and GTK would call address 0.
///
/// # Safety
///
/// `message` is a string of C, as GTK's own function asks.
#[unsafe(no_mangle)]
unsafe extern "C" fn gtk_accessible_announce(
    _from: *mut ffi::GtkAccessible,
    message: *const c_char,
    _priority: ffi::GtkAccessibleAnnouncementPriority,
) {
    // SAFETY: the caller's promise.
    let message = unsafe { CStr::from_ptr(message) };
    let message = message.to_string_lossy().into_owned();
    ANNOUNCED.with_borrow_mut(|all| all.push(message));
}

/// What was announced since this was asked last.
fn announced() -> Vec<String> {
    ANNOUNCED.take()
}

// ── GTK's assertions ─────────────────────────────────────────────────────────

fn accessible(widget: &gtk4::Widget) -> *mut ffi::GtkAccessible {
    widget.upcast_ref::<gtk4::Accessible>().as_ptr()
}

/// What an assertion of GTK found in place of what it was asked for. `None` when it holds.
///
/// # Safety
///
/// `found` is null or a string that GTK gives away.
unsafe fn instead(found: *mut c_char) -> Option<String> {
    // SAFETY: the caller's promise.
    unsafe { glib::translate::from_glib_full(found) }
}

/// The text that GTK was given as `property`, a property that is a text.
fn text(widget: &gtk4::Widget, property: AccessibleProperty) -> Option<String> {
    if !gtk4::test_accessible_has_property(widget, property) {
        return None;
    }
    let check = |text: &CStr| {
        let property = property.into_glib();
        // SAFETY: the property takes one string, which is copied.
        unsafe {
            instead(ffi::gtk_test_accessible_check_property(
                accessible(widget),
                property,
                text.as_ptr(),
            ))
        }
    };
    // Nothing has this text, so GTK says what there is.
    let found = check(c"\x01")?;
    let same = CString::new(found.as_str()).expect("no zero in it");
    assert_eq!(check(&same), None, "GTK says what it was given");
    Some(found)
}

fn is(widget: &gtk4::Widget, state: AccessibleState) -> bool {
    let yes: c_int = 1;
    gtk4::test_accessible_has_state(widget, state)
        // SAFETY: the states that are asked for here take one integer.
        && unsafe {
            instead(ffi::gtk_test_accessible_check_state(
                accessible(widget),
                state.into_glib(),
                yes,
            ))
        }
        .is_none()
}

/// What the label inside `widget` that `relation` leads to says.
fn related(widget: &gtk4::Widget, relation: AccessibleRelation) -> Option<String> {
    if !gtk4::test_accessible_has_relation(widget, relation) {
        return None;
    }
    let mut labels = labels_in(widget).into_iter();
    let label = labels.find(|label| {
        let end: *mut ffi::GtkAccessible = std::ptr::null_mut();
        // SAFETY: the relation takes widgets, and a null after the last.
        let other = unsafe {
            instead(ffi::gtk_test_accessible_check_relation(
                accessible(widget),
                relation.into_glib(),
                accessible(label),
                end,
            ))
        };
        other.is_none()
    });
    text(&label?, AccessibleProperty::Label)
}

// ── The controls ─────────────────────────────────────────────────────────────

fn children(widget: &gtk4::Widget) -> impl Iterator<Item = gtk4::Widget> {
    std::iter::successors(widget.first_child(), WidgetExt::next_sibling)
        .filter(|child| child.is_visible() && child.is_child_visible())
}

fn labels_in(widget: &gtk4::Widget) -> Vec<gtk4::Widget> {
    let mut labels = Vec::new();
    for child in children(widget) {
        if child.is::<gtk4::Label>() {
            labels.push(child);
        } else {
            labels.extend(labels_in(&child));
        }
    }
    labels
}

/// The name of `widget`, by the first of the ways that GTK names it.
fn name(widget: &gtk4::Widget) -> String {
    let given = related(widget, AccessibleRelation::LabelledBy)
        .or_else(|| text(widget, AccessibleProperty::Label));
    given.unwrap_or_else(|| {
        // A row and a message are named by what is in them.
        assert!(
            [AccessibleRole::ListItem, AccessibleRole::Alert].contains(&widget.accessible_role()),
            "{widget:?}, a {:?} in {:?}, has no name",
            widget.accessible_role(),
            widget.parent()
        );
        let labels = labels_in(widget);
        let texts = labels
            .iter()
            .filter_map(|l| text(l, AccessibleProperty::Label));
        texts.collect::<Vec<_>>().join(" ")
    })
}

/// Whether the user can do something with `widget`, or has to know that it is there.
fn is_control(widget: &gtk4::Widget) -> bool {
    match widget.accessible_role() {
        // An older libadwaita calls the sheet of a question a dialog, inside the question itself.
        AccessibleRole::Dialog if widget.type_().name() == "AdwGizmo" => false,
        AccessibleRole::Generic | AccessibleRole::None => {
            // These hand the keys on: a view and the sheet of a question to what is in them, and the
            // text of a field has them for the field.
            let hands_on = ["GtkScrolledWindow", "AdwGizmo", "GtkText"];
            assert!(
                !widget.is_focusable() || hands_on.contains(&widget.type_().name()),
                "{widget:?} takes the keys and has no role"
            );
            false
        }
        // What is around controls or beside them, and a scroll bar, which is for the pointer alone:
        // the keys scroll the view itself.
        AccessibleRole::Group
        | AccessibleRole::Caption
        | AccessibleRole::Label
        | AccessibleRole::Presentation
        | AccessibleRole::Scrollbar
        | AccessibleRole::Search
        | AccessibleRole::Separator
        | AccessibleRole::Window => widget.is_focusable(),
        _ => true,
    }
}

/// One control as a line: its role, its name, what more is said of it, and its state.
fn line(role: AccessibleRole, name: &str, description: &str, states: &str) -> String {
    let mut line = format!("{role:?} {name:?}");
    for more in [description, states] {
        if !more.is_empty() {
            line = format!("{line} {more}");
        }
    }
    line
}

/// Every control in `widget`, in the order that they are on the window.
fn controls(widget: &gtk4::Widget) -> Vec<String> {
    let mut found = Vec::new();
    // The buttons of the window itself are GTK's, and which there are is the desktop's choice.
    let is_ours = !widget.is::<gtk4::WindowControls>();
    if is_control(widget) {
        let role = widget.accessible_role();
        assert!(gtk4::test_accessible_has_role(widget, role), "{widget:?}");
        let name = name(widget);
        assert!(!name.is_empty(), "{widget:?} has an empty name");
        let description = related(widget, AccessibleRelation::DescribedBy)
            .or_else(|| text(widget, AccessibleProperty::Description));
        let states = [
            (AccessibleState::Checked, "checked"),
            (AccessibleState::Disabled, "disabled"),
            (AccessibleState::Expanded, "expanded"),
            (AccessibleState::Pressed, "pressed"),
            (AccessibleState::Selected, "selected"),
        ];
        let states = states.into_iter().filter(|(state, _)| is(widget, *state));
        let states: Vec<_> = states.map(|(_, name)| name).collect();
        found.push(line(
            role,
            &name,
            &description.unwrap_or_default(),
            &states.join(" "),
        ));
    }
    let inside: Vec<_> = children(widget)
        .flat_map(|child| controls(&child))
        .collect();
    if is_ours {
        found.extend(inside);
    }
    found
}

/// A control of which there is no more to say.
fn plain(role: AccessibleRole, name: &str) -> String {
    line(role, name, "", "")
}

fn button(name: &str) -> String {
    plain(AccessibleRole::Button, name)
}

/// A button that is there and cannot be pressed now, unless `can`.
fn button_if(can: bool, name: &str) -> String {
    let state = if can { "" } else { "disabled" };
    line(AccessibleRole::Button, name, "", state)
}

/// A button that opens a list, with the part of it that takes the keys.
fn menu(name: &str, is_open: bool) -> [String; 2] {
    let state = |name| if is_open { name } else { "" };
    [
        line(AccessibleRole::Button, name, "", state("expanded")),
        line(AccessibleRole::ToggleButton, name, "", state("pressed")),
    ]
}

impl App {
    fn get(&self, key: &str) -> String {
        self.strings.get(key)
    }

    /// The name of the photo at `at` of `count`, which was taken `days` before the first.
    fn name_of(&self, kind: &str, days: i64, at: usize, count: usize) -> String {
        let taken = glib::DateTime::from_unix_utc(1_700_000_000 - days * 86_400).expect("a day");
        let date = taken.format("%x").expect("a text");
        let args = [
            ("kind", Value::Str(&self.get(kind))),
            ("date", Value::Str(&date)),
            ("position", Value::Str(&(at + 1).to_string())),
            ("total", Value::Str(&count.to_string())),
        ];
        self.strings.with("app.viewer.grid.cell", &args)
    }

    /// The culling bar while `can` are the verbs that would do something, beside the flags and stars.
    /// `sweep` is what the last button says, where there is one.
    fn bar(&self, can: &[Verb], sweep: Option<&str>) -> Vec<String> {
        let mut bar: Vec<_> = [Verb::Pick, Verb::Neutral, Verb::Reject]
            .map(|verb| button(&self.strings.verb(verb)))
            .into();
        bar.extend(menu(&self.get("app.culling.stars.give"), false));
        if can.contains(&Verb::ExpandStack) {
            bar.push(button(&self.strings.show_versions(2)));
        }
        if can.contains(&Verb::CollapseStack) {
            bar.push(button(&self.strings.verb(Verb::CollapseStack)));
        }
        let undo = self.strings.verb(Verb::Undo);
        bar.push(button_if(can.contains(&Verb::Undo), &undo));
        bar.extend(sweep.map(button));
        bar
    }

    /// The button that opens a list, by the name at `key`.
    fn menu_button(&self, key: &str) -> gtk4::MenuButton {
        let name = self.get(key);
        let mut buttons = self.shown::<gtk4::MenuButton>().into_iter();
        let button =
            buttons.find(|b| text(b.upcast_ref(), AccessibleProperty::Label) == Some(name.clone()));
        button.expect("the button")
    }

    /// Open the list of that button, and read the button and the list.
    fn opened(&self, key: &str) -> Vec<String> {
        let button = self.menu_button(key);
        button.popup();
        let found = controls(button.upcast_ref());
        button.popdown();
        found
    }

    /// Let the app work until the controls in `widget` are `expected`, or say which there are.
    fn wait_for_controls(&self, widget: &impl IsA<gtk4::Widget>, expected: &[String]) {
        let widget = widget.upcast_ref();
        let started = Instant::now();
        let tick = glib::timeout_add_local(TICK, || glib::ControlFlow::Continue);
        while controls(widget) != expected && started.elapsed() < Duration::from_secs(20) {
            glib::MainContext::default().iteration(true);
        }
        tick.remove();

        assert_eq!(controls(widget), expected);
    }

    fn back(&self) -> String {
        self.get("common.back")
    }

    fn question(&self) -> adw::Dialog {
        self.window.visible_dialog().expect("a question")
    }

    /// A question with its two answers.
    fn asked(&self, question: &str, message: &str, confirm: &str) -> Vec<String> {
        let message = self.get(&format!("app.culling.{message}"));
        vec![
            line(AccessibleRole::AlertDialog, question, &message, ""),
            button(&self.get("common.cancel")),
            button(confirm),
        ]
    }

    /// The page that is on top.
    fn page(&self) -> adw::NavigationPage {
        self.shown::<adw::NavigationPage>().pop().expect("a page")
    }
}

/// Every entry of the list of the keys in `widget`, in order: its name, and the key told with it.
fn entries(widget: &gtk4::Widget) -> Vec<(String, Option<String>)> {
    if widget.is::<gtk4::ShortcutsShortcut>() {
        let key = text(widget, AccessibleProperty::KeyShortcuts);
        return vec![(name(widget), key)];
    }
    children(widget).flat_map(|child| entries(&child)).collect()
}

// ── The surface ──────────────────────────────────────────────────────────────

#[gtk4::test]
fn every_control_of_the_grid_and_its_bar_has_a_role_a_name_and_a_state() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    let none = app.strings.flag(CullFlag::Neutral);
    let stack = |state| {
        let flag = StepFlag::Stack { state, members: 2 };
        app.strings.graded(flag, 0)
    };
    let video = app.strings.unreadable(&Unreadable::Video);
    // The cells, by what each was given, with the one at `selected`.
    let grid = |given: [&str; 3], selected: usize, bar: Vec<String>| {
        let last = format!("{none}. {video}");
        let given = given.into_iter().chain([last.as_str()]);
        let mut all = vec![plain(
            AccessibleRole::Grid,
            &app.get("app.timeline.level.all"),
        )];
        // The fourth photo is in the stack of the third.
        for ((at, given), days) in given.enumerate().zip([0, 1, 2, 4]) {
            let kind = if days == 4 {
                "app.media.video"
            } else {
                "app.media.photo"
            };
            let name = app.name_of(kind, days, at, 4);
            let state = if at == selected { "selected" } else { "" };
            all.push(line(AccessibleRole::GridCell, &name, given, state));
        }
        let sidebar = app.get("app.viewer.sidebar");
        all.push(line(AccessibleRole::ToggleButton, &sidebar, "", "pressed"));
        all.extend(menu(&app.get("app.culling.filter.title"), false));
        let close = app.get("app.open_library.close");
        let hint = app.get("app.open_library.close.hint");
        all.push(line(AccessibleRole::Button, &close, &hint, ""));
        all.extend(menu(&app.get("app.main_menu"), false));
        all.extend(bar);
        all
    };
    let review = app.get("app.culling.action.review");
    let review = Some(review.as_str());
    let page = app.shown::<adw::ToolbarView>().remove(0);
    let undecided = stack(GroupCullState::Mixed);
    let expected = grid([&none, &none, &undecided], 0, app.bar(&[], review));
    app.wait_for_controls(&page, &expected);

    // A flag, stars and a verdict on the stack are said of the cells, and the bar follows.
    app.key(Key::p);
    app.key(Key::_2);
    app.wait_for(&undecided);
    let picked = app.strings.flag(CullFlag::Pick);
    let starred = app.strings.graded(StepFlag::Photo(CullFlag::Neutral), 2);
    let can = [Verb::Undo, Verb::ExpandStack];
    let expected = grid([&picked, &starred, &undecided], 2, app.bar(&can, review));
    app.wait_for_controls(&page, &expected);
    app.key(Key::x);
    let rejected = stack(GroupCullState::AllRejected);
    let expected = grid(
        [&picked, &starred, &rejected],
        3,
        app.bar(&[Verb::Undo], review),
    );
    app.wait_for_controls(&page, &expected);
    // What was given is said. Where the user is then is the cell that has the keys.
    let said = [
        picked,
        app.strings.stars(2),
        app.strings.flag(CullFlag::Reject),
    ];
    assert_eq!(announced(), said);

    // The lists beside the grid.
    let side = app.shown::<adw::ToolbarView>().pop().expect("the lists");
    let month = glib::DateTime::from_utc(2023, 11, 1, 0, 0, 0.0).expect("a day");
    let month = month.format("%OB %Y").expect("a text");
    let row = |name: &str| plain(AccessibleRole::ListItem, name);
    let imports = app.shown::<gtk4::ListBoxRow>()[2].clone();
    let imports = labels_in(imports.upcast_ref()).remove(0);
    let imports = text(&imports, AccessibleProperty::Label).expect("the album's name");
    let expected = [
        plain(AccessibleRole::SearchBox, &app.get("app.sidebar.search")),
        plain(AccessibleRole::List, &app.get("app.sidebar.library")),
        line(
            AccessibleRole::ListItem,
            &format!("{} 4", app.get("app.timeline.level.all")),
            "",
            "selected",
        ),
        row(&app.get("app.albums.title")),
        row(&format!("{imports} 4")),
        row(&app.get("app.timeline.level.months")),
        row(&format!("{month} 4")),
        button(&app.get("app.import_folders.open")),
        button(&app.get("app.edit_folder.open")),
    ];
    app.wait_for_controls(&side, &expected);
}

#[gtk4::test]
fn every_choice_of_stars_and_of_the_filter_is_told_with_what_is_chosen() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));

    let stars = "app.culling.stars.give";
    let mut expected: Vec<_> = menu(&app.get(stars), true).into();
    let choices = (0..=5).rev().map(|stars| button(&app.strings.stars(stars)));
    expected.extend(choices);
    assert_eq!(app.opened(stars), expected);

    let title = "app.culling.filter.title";
    let filter = |flag: &str| {
        let mut all: Vec<_> = menu(&app.get(title), true).into();
        all.push(plain(AccessibleRole::List, &app.get(title)));
        let any = app.get("app.culling.filter.any");
        for (key, chosen) in [("flag", flag), ("stars", &any), ("type", &any)] {
            let name = app.get(&format!("app.culling.filter.{key}"));
            all.push(line(AccessibleRole::ComboBox, &name, chosen, ""));
        }
        all
    };
    assert_eq!(
        app.opened(title),
        filter(&app.get("app.culling.filter.any"))
    );
    // The rejects are chosen, and there are none.
    let button = app.menu_button(title);
    button.popup();
    app.shown::<adw::ComboRow>()[0].set_selected(3);
    button.popdown();
    app.wait_for(&app.get("app.culling.empty.title"));
    assert_eq!(
        app.opened(title),
        filter(&app.strings.flag(CullFlag::Reject))
    );

    // The choices of one row, once they are open.
    let button = app.menu_button(title);
    button.popup();
    let row = app.shown::<adw::ComboRow>().remove(2);
    adw::prelude::ActionRowExt::activate(&row);
    let kind = app.get("app.culling.filter.type");
    let any = app.get("app.culling.filter.any");
    let choice = |kind| app.strings.kind(kind);
    let expected = [
        line(AccessibleRole::ComboBox, &kind, &any, ""),
        plain(AccessibleRole::List, &kind),
        line(AccessibleRole::ListItem, &any, "", "selected"),
        plain(AccessibleRole::ListItem, &choice(Kind::Photo)),
        plain(AccessibleRole::ListItem, &choice(Kind::Video)),
    ];
    app.wait_for_controls(&row, &expected);
}

#[gtk4::test]
fn every_control_of_one_photo_is_told_and_where_the_user_came_to_is_announced() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "clip.mp4"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_until("the page", || app.shown::<gtk4::GridView>().is_empty());
    let page = app.page();

    let photo = app.name_of("app.media.photo", 0, 0, 2);
    let clip = app.name_of("app.media.video", 1, 1, 2);
    let review = app.get("app.culling.action.review");
    let review = Some(review.as_str());
    // The buttons below the photo, of which those in `can` can be pressed.
    let below = |bar: Vec<String>, can: &[&str]| {
        let keys = [
            "previous_photo",
            "next_photo",
            "player.open",
            "zoom_out",
            "zoom_fit",
            "zoom_actual",
            "zoom_in",
        ];
        // Only a video is for a player.
        let keys = keys
            .into_iter()
            .filter(|key| *key != "player.open" || can.contains(key));
        let buttons =
            keys.map(|key| button_if(can.contains(&key), &app.get(&format!("app.viewer.{key}"))));
        let head = [
            button(&app.get("app.viewer.back")),
            plain(AccessibleRole::ToggleButton, &app.get("app.viewer.details")),
        ];
        let all = bar.into_iter().chain(buttons).chain(head);
        all.collect::<Vec<_>>()
    };
    let shown = |given: &str, bar: Vec<String>, can: &[&str]| {
        let mut all = vec![line(AccessibleRole::Img, &photo, given, "")];
        all.extend(below(bar, can));
        all
    };
    let none = app.strings.flag(CullFlag::Neutral);
    let whole = ["next_photo", "zoom_actual", "zoom_in"];
    app.wait_for_controls(&page, &shown(&none, app.bar(&[], review), &whole));
    let arrival = |given: &str, name: &str| app.strings.announcement(given, name);
    assert_eq!(announced(), [arrival(&none, &photo)]);

    app.key_with(Key::_1, CONTROL);
    let larger = ["next_photo", "zoom_out", "zoom_fit", "zoom_in"];
    app.wait_for_controls(&page, &shown(&none, app.bar(&[], review), &larger));

    // A verdict is said, and then the photo that it led to, with why that is not shown.
    app.key(Key::p);
    let video = app.strings.unreadable(&Unreadable::Video);
    app.wait_for(&video);
    let picked = app.strings.flag(CullFlag::Pick);
    // The clip has the keys, and why it is not shown is said as it comes.
    let mut expected = vec![line(AccessibleRole::Img, &clip, &none, "")];
    expected.extend(below(
        app.bar(&[Verb::Undo], review),
        &["previous_photo", "player.open"],
    ));
    app.wait_for_controls(&page, &expected);
    assert_eq!(announced(), [picked.clone(), arrival(&none, &clip), video]);

    // Back at the first, what it was given is said of it, and it is shown whole again.
    app.key(Key::Left);
    let expected = shown(&picked, app.bar(&[Verb::Undo], review), &whole);
    app.wait_for_controls(&page, &expected);
    assert_eq!(announced(), [arrival(&picked, &photo)]);
}

#[gtk4::test]
fn a_stack_that_is_opened_or_closed_on_its_page_is_counted_in_the_name() {
    let scratch = TempDir::new().unwrap();
    let path = with_a_stack(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(4));
    app.grid().emit_by_name::<()>("activate", &[&2u32]);
    app.wait_until("the page", || app.shown::<gtk4::GridView>().is_empty());
    let page = app.page();
    let check = |flag: StepFlag, count: usize| {
        app.wait_for(&app.strings.position(2, count));
        let name = app.name_of("app.media.photo", 2, 2, count);
        let photo = line(AccessibleRole::Img, &name, &app.strings.graded(flag, 0), "");
        // While its picture is on the way, a spinner stands in its place.
        let image = format!("{:?} ", AccessibleRole::Img);
        let shown = || {
            let mut found = controls(page.upcast_ref()).into_iter();
            found.find(|line| line.starts_with(&image))
        };
        app.wait_until("the picture", || shown().is_some());
        assert_eq!(shown(), Some(photo));
    };
    let whole = StepFlag::Stack {
        state: GroupCullState::Mixed,
        members: 2,
    };
    check(whole, 4);
    // The cover is the first of the open stack, so the photo is the same one each time.
    app.key(Key::e);
    check(StepFlag::Photo(CullFlag::Neutral), 5);
    app.key(Key::c);
    check(whole, 4);
}

#[gtk4::test]
fn the_question_before_a_sweep_and_the_word_after_it_are_told() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png", "two.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(2));
    app.key(Key::x);
    app.key_with(Key::BackSpace, CONTROL);
    let title = app.get("app.culling.review.title");
    app.wait_for(&title);
    // The page of the rejects has a way back and its own button for the sweep, and no filter.
    let photo = app.name_of("app.media.photo", 0, 0, 1);
    let rejected = app.strings.flag(CullFlag::Reject);
    let hint = app.get("app.open_library.close.hint");
    let mut expected = vec![
        plain(AccessibleRole::Grid, &title),
        line(AccessibleRole::GridCell, &photo, &rejected, "selected"),
        line(
            AccessibleRole::ToggleButton,
            &app.get("app.viewer.sidebar"),
            "",
            "pressed",
        ),
        button(&app.get("app.viewer.back")),
        line(
            AccessibleRole::Button,
            &app.get("app.open_library.close"),
            &hint,
            "",
        ),
    ];
    expected.extend(menu(&app.get("app.main_menu"), false));
    expected.push(button(&app.strings.sweep_these(1)));
    expected.extend(app.bar(&[Verb::Undo], None));
    app.wait_for_controls(&app.shown::<adw::ToolbarView>()[0], &expected);

    app.key_with(Key::BackSpace, CONTROL);
    let question = app.strings.sweep(1);
    app.wait_for(&question);
    let confirm = app.get("app.culling.sweep.confirm");
    app.wait_for_controls(
        &app.question(),
        &app.asked(&question, "sweep.command", &confirm),
    );

    announced();
    app.press(&confirm);
    let swept = app.strings.swept(1);
    app.wait_for(&swept);
    // An alert tells of itself. A newer libadwaita announces it as well, with words before it.
    let said = announced();
    assert!(said.iter().all(|said| said.contains(&swept)), "{said:?}");
    let toast = app.shown::<gtk4::Widget>().into_iter();
    let mut toast = toast.filter(|widget| widget.type_().name() == "AdwToastWidget");
    let toast = toast.next().expect("the toast");
    let expected = [
        plain(AccessibleRole::Alert, &swept),
        button(&app.get("common.close")),
    ];
    assert_eq!(controls(&toast), expected);
}

#[gtk4::test]
fn the_question_before_many_photos_change_is_told() {
    let scratch = TempDir::new().unwrap();
    let path = with_many(scratch.path());
    let app = App::open(&path);
    app.wait_for(&app.photos(201));
    app.selection().select_all();
    app.key(Key::p);
    let question = app.strings.change_many(201);
    app.wait_for(&question);
    let confirm = app.get("app.culling.many.confirm");
    app.wait_for_controls(
        &app.question(),
        &app.asked(&question, "many.message", &confirm),
    );
}

#[gtk4::test]
fn the_list_of_the_keys_names_each_with_its_key() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    app.key_with(Key::question, CONTROL);
    let mut windows = gtk4::Window::list_toplevels().into_iter();
    let list = windows.find_map(|window| window.downcast::<gtk4::ShortcutsWindow>().ok());
    let list = list.expect("the list of the keys");
    app.wait_until("the list", || !controls(list.upcast_ref()).is_empty());
    // All of its controls have a name, or that would not have returned.
    let bare = ModifierType::empty();
    let verb = |verb| app.strings.verb(verb);
    let expected = [
        (verb(Verb::Next), Key::Right, bare),
        (verb(Verb::Previous), Key::Left, bare),
        (verb(Verb::Pick), Key::p, bare),
        (verb(Verb::Neutral), Key::u, bare),
        (verb(Verb::Reject), Key::x, bare),
        (verb(Verb::Stars(1)), Key::_1, bare),
        (verb(Verb::Stars(2)), Key::_2, bare),
        (verb(Verb::Stars(3)), Key::_3, bare),
        (verb(Verb::Stars(4)), Key::_4, bare),
        (verb(Verb::Stars(5)), Key::_5, bare),
        (verb(Verb::Stars(0)), Key::_0, bare),
        (verb(Verb::ExpandStack), Key::e, bare),
        (verb(Verb::CollapseStack), Key::c, bare),
        (verb(Verb::Undo), Key::z, CONTROL),
        (verb(Verb::Sweep), Key::BackSpace, CONTROL),
        (app.get("app.viewer.details"), Key::i, bare),
        (app.get("app.viewer.player.open"), Key::o, bare),
        (app.get("app.viewer.zoom_actual"), Key::_1, CONTROL),
        (app.get("app.viewer.zoom_fit"), Key::_0, CONTROL),
        (app.get("app.viewer.zoom_in"), Key::plus, bare),
        (app.get("app.viewer.zoom_out"), Key::minus, bare),
        (app.get("common.back"), Key::Escape, bare),
        (app.get("app.open_library.close"), Key::w, CONTROL),
        (app.get("app.culling.shortcuts"), Key::question, CONTROL),
    ];
    let expected = expected.map(|(name, key, held)| {
        let key = gtk4::accelerator_get_label(key, held);
        (name, Some(key.to_string()))
    });
    // What the fingers do has no keys.
    let gestures = ["zoom_in", "zoom_out", "next_photo", "previous_photo"];
    let gestures = gestures.map(|key| (app.get(&format!("app.viewer.{key}")), None));
    let expected: Vec<_> = expected.into_iter().chain(gestures).collect();
    assert_eq!(entries(list.upcast_ref()), expected);
    list.close();
}

/// The panel beside a photo: each fact is a row with a name, and what it says.
#[gtk4::test]
fn the_details_of_a_photo_are_told_by_name() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    app.grid().emit_by_name::<()>("activate", &[&0u32]);
    app.wait_until("the page", || app.shown::<gtk4::GridView>().is_empty());
    app.key(Key::i);
    app.wait_for("one.png");
    let found = controls(app.page().upcast_ref());
    for (key, value) in [
        ("file_name", "one.png"),
        ("type", "image/png"),
        ("dimensions", "2000 × 1000"),
    ] {
        let name = app.get(&format!("app.viewer.info.{key}"));
        let row = found.iter().find(|line| line.contains(&name));
        let row = row.unwrap_or_else(|| panic!("no {name:?} in {found:#?}"));
        assert!(row.contains(value), "{row}");
    }
    let toggle = app.get("app.viewer.details");
    let pressed = line(AccessibleRole::ToggleButton, &toggle, "", "pressed");
    assert!(found.contains(&pressed), "{found:#?}");
}

#[gtk4::test]
fn what_is_offered_beside_the_passphrase_is_told_with_its_cost() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let app = App::start("en");
    let notes = Notes::new(scratch.path().join("notes"));
    app.window
        .remember_with(Some(Keys::new(Arc::new(MockKeyStore::new()), notes)));
    app.window.choose(path, Intent::Open);
    let (offer, cost) = (app.get("app.remember.offer"), app.get("app.remember.cost"));
    app.wait_for(&offer);
    let told = controls(app.page().upcast_ref());
    // The row, and the switch in it.
    for more in [cost.as_str(), ""] {
        let switch = line(AccessibleRole::Switch, &offer, more, "");
        assert!(told.contains(&switch), "{told:#?}");
    }
    let passphrase = app.get("app.open_library.passphrase.field");
    let text = plain(AccessibleRole::TextBox, &passphrase);
    assert!(told.contains(&text), "{told:#?}");
}

/// What waits for the key store, and for the library once that has answered with a key.
#[gtk4::test]
fn every_control_of_the_page_that_waits_has_a_role_and_a_name() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let app = App::start("en");
    let notes = Notes::new(scratch.path().join("notes"));
    let store = Arc::new(MockKeyStore::new());
    let keys = Keys::new(Arc::clone(&store) as Arc<dyn KeyStore>, notes);
    app.window.link_with(None);
    app.window.remember_with(Some(keys));
    let held = store.state();
    app.window.choose(path.clone(), Intent::Open);
    app.wait_for(&app.get("app.remember.asking"));
    let name = path.file_name().unwrap().to_str().unwrap();
    let title = [("name", Value::Str(name))];
    let title = app.strings.with("app.open_library.wait.title", &title);
    assert_eq!(app.page().title(), title);
    let expected = [
        button(&app.get("app.remember.instead")),
        button(&app.back()),
    ];
    let told = controls(app.page().upcast_ref());
    let told: Vec<_> = told
        .into_iter()
        .filter(|one| !one.starts_with("ProgressBar"))
        .collect();
    assert_eq!(told, expected);
    drop(held);
}

#[gtk4::test]
fn every_control_of_the_first_page_has_a_role_and_a_name() {
    let scratch = TempDir::new().unwrap();
    let app = App::start("en");
    let recent = Recent::new(scratch.path().join("recent.json"));
    let path = scratch.path().canonicalize().unwrap().join("Photos");
    recent.note(Uuid::now_v7(), &path);
    app.window.list_libraries_in(Some(recent));
    app.wait_for(&app.get("app.recent.title"));
    let say = |key: &str| app.get(&format!("app.recent.{key}"));
    let switch = |key: &str, state: &str| {
        let title = say(&format!("{key}.title"));
        let more = say(&format!("{key}.description"));
        [
            line(AccessibleRole::Switch, &title, &more, state),
            line(AccessibleRole::Switch, &title, "", state),
        ]
    };
    let gone = app.strings.opened_before(&path, Place::NotHere);
    let remove = [("name", Value::Str("Photos"))];
    let mut expected = vec![
        button(&app.get("app.open_library.open")),
        button(&app.get("app.open_library.create")),
        plain(AccessibleRole::Heading, &say("title")),
        plain(AccessibleRole::List, &say("title")),
        line(AccessibleRole::ListItem, "Photos", &gone, ""),
        button(&app.strings.with("app.recent.remove", &remove)),
        button(&say("clear")),
        plain(AccessibleRole::List, &say("choices")),
    ];
    expected.extend(switch("keep", "checked"));
    expected.extend(switch("open_last", ""));
    app.wait_for_controls(&app.page(), &expected);
}

/// The import's page, with the folder it was given and one pattern, before and after a check.
#[gtk4::test]
fn every_control_of_the_import_has_a_role_and_a_name() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let new = scratch.path().join("new");
    std::fs::create_dir(&new).unwrap();
    write_photo(&new.join("two.png"));
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    app.window.import([new.clone()]);
    app.wait_for(&app.get("app.import_folders.description"));
    let named = |key: &str, name: &str| {
        let name = [("name", Value::Str(name))];
        app.strings
            .with(&format!("app.import_folders.{key}"), &name)
    };
    let say = |key: &str| app.get(&format!("app.import_folders.{key}"));
    let list = |name: &str| plain(AccessibleRole::List, name);
    let row = |name: &str, more: &str| line(AccessibleRole::ListItem, name, more, "");
    let folder = new.display().to_string();
    let pattern = say("exclude.field");
    let form = |checked: &str| {
        let switch = |key: &str, state: &str| {
            let (title, more) = (
                say(&format!("{key}.title")),
                say(&format!("{key}.description")),
            );
            [
                line(AccessibleRole::Switch, &title, &more, state),
                line(AccessibleRole::Switch, &title, "", state),
            ]
        };
        let mut all = vec![
            list(&say("title")),
            row(&folder, ""),
            button(&named("remove", &folder)),
            button(&say("folders.add")),
            list(&say("title")),
            // The title of an empty field is there twice, large and small.
            row(&format!("{pattern} {pattern}"), ""),
            plain(AccessibleRole::TextBox, &pattern),
        ];
        all.extend(switch("albums", checked));
        let none = app.strings.flag(CullFlag::Neutral);
        all.push(line(AccessibleRole::ComboBox, &say("flag"), &none, ""));
        all.extend(switch("unchanged", ""));
        all.extend(switch("damaged", ""));
        all.push(button(&say("check.action")));
        all.push(button(&say("start")));
        all
    };
    let mut expected = form("");
    expected.push(button(&app.back()));
    app.wait_for_controls(&app.page(), &expected);

    // With what a check found: a list of each kind, and a button for all that can be left out.
    app.shown::<adw::SwitchRow>()[0].set_active(true);
    app.press(&say("check.action"));
    app.wait_for(&say("by_type"));
    let mut expected = form("checked");
    let size = std::fs::metadata(new.join("two.png")).unwrap().len();
    let one = app.strings.tally(1, &glib::format_size(size));
    let mut group = |key: &str, rows: Vec<String>| {
        let title = say(key);
        expected.push(plain(AccessibleRole::Heading, &title));
        expected.push(list(&title));
        expected.extend(rows);
    };
    group(
        "by_album",
        vec![row(&say("loose"), &named("album.held", "Imports"))],
    );
    for (key, title) in [("by_type", "png"), ("by_folder", &folder)] {
        let leave_out = button(&named("exclude.name", title));
        group(key, vec![row(title, &one), leave_out]);
    }
    expected.push(button(&app.back()));
    app.wait_for_controls(&app.page(), &expected);
}

#[gtk4::test]
fn every_control_of_the_edit_folder_has_a_role_and_a_name() {
    let scratch = TempDir::new().unwrap();
    let path = filled(scratch.path(), &["one.png"], write_photo);
    let edits = scratch.path().join("edits");
    let app = App::open(&path);
    app.wait_for(&app.photos(1));
    let say = |key: &str| app.get(&format!("app.edit_folder.{key}"));
    let count = |key: &str| {
        let key = format!("app.edit_folder.{key}");
        app.strings.with(&key, &[("count", Value::Int(1))])
    };
    app.press(&say("open"));
    app.wait_for(&say("folder.none"));
    let page = |folder: &str, can: bool| {
        vec![
            plain(AccessibleRole::List, &say("title")),
            line(AccessibleRole::ListItem, &say("folder"), folder, ""),
            button(&say("choose")),
            button_if(can, &count("send.selected")),
            button_if(can, &count("send.shown")),
            button_if(can, &say("check")),
            button_if(can, &say("collect")),
            button_if(can, &say("out.show")),
        ]
    };
    let mut expected = page(&say("folder.none"), false);
    expected.push(button(&app.back()));
    app.wait_for_controls(&app.page(), &expected);

    app.window.edit_in(edits.clone());
    app.press(&count("send.shown"));
    app.wait_for(
        &app.strings
            .with("app.edit_folder.count.sent", &[("count", Value::Int(2))]),
    );
    write_photo(&edits.join("holiday.png"));
    app.press(&say("check"));
    let left = say("left.not_collected");
    app.wait_for(&left);
    let mut expected = page(&edits.display().to_string(), true);
    expected.push(plain(AccessibleRole::Heading, &left));
    expected.push(plain(AccessibleRole::List, &left));
    expected.push(line(
        AccessibleRole::ListItem,
        "holiday.png",
        &say("why.no_photo"),
        "",
    ));
    expected.push(button(&app.back()));
    app.wait_for_controls(&app.page(), &expected);
}
