//! Where a photo is drawn, whatever was done to it before.

use super::*;

const WINDOW: (f64, f64) = (1000.0, 800.0);

/// A photo of 4000 by 2000 pixels, of which a smaller picture is drawn.
const PHOTO: Pixels = Pixels {
    drawn: (1500, 750),
    own: Some((4000, 2000)),
};

fn whole(pixels: Pixels, scale: f64) -> View {
    let mut view = View::default();
    view.lay_out(WINDOW, pixels, scale);
    view
}

/// Whether two places are the same, but for what a sum of fractions loses.
fn is_at(is: (f64, f64), wanted: (f64, f64)) -> bool {
    (is.0 - wanted.0).abs() < 1e-6 && (is.1 - wanted.1).abs() < 1e-6
}

/// The point of the photo that is at `at`, as a part of its sides.
fn under(view: &View, at: (f64, f64)) -> (f64, f64) {
    let ((x, y), (width, height)) = (view.corner(), view.size());
    ((at.0 - x) / width, (at.1 - y) / height)
}

#[test]
fn a_whole_photo_fills_the_window_in_the_middle_and_a_small_one_is_no_larger_than_it_is() {
    let view = whole(PHOTO, 1.0);
    assert!(view.is_whole());
    assert!(is_at(view.size(), (1000.0, 500.0)));
    assert!(is_at(view.corner(), (0.0, 150.0)));
    // A small picture of a photo whose size is not known stands for a larger one.
    let mut small = Pixels {
        drawn: (300, 150),
        own: None,
    };
    assert!(is_at(whole(small, 1.0).size(), (1000.0, 500.0)));
    small.own = Some((300, 150));
    assert!(is_at(whole(small, 1.0).size(), (300.0, 150.0)));
    assert!(is_at(whole(small, 2.0).size(), (150.0, 75.0)));
}

#[test]
fn a_zoom_keeps_the_point_under_the_pointer() {
    let mut view = whole(PHOTO, 1.0);
    let at = (700.0, 420.0);
    let point = under(&view, at);
    for times in [2.0, 3.7, 9.1, 2.2] {
        view.zoom_to(times, at);
        assert!(is_at(under(&view, at), point), "{times}");
    }
    // Back at the whole photo it is in the middle, wherever the pointer is.
    view.zoom_to(0.2, at);
    assert_eq!(view, whole(PHOTO, 1.0));
}

#[test]
fn a_photo_is_moved_to_its_edges_and_no_further() {
    let mut view = whole(PHOTO, 1.0);
    view.pan(50.0, -50.0);
    assert!(is_at(view.corner(), (0.0, 150.0)), "a whole photo stays");
    view.zoom_to(2.0, view.middle());
    assert!(is_at(view.corner(), (-500.0, -100.0)));
    view.pan(100.0, 40.0);
    assert!(is_at(view.corner(), (-400.0, -60.0)));
    view.pan(9000.0, 9000.0);
    assert!(is_at(view.corner(), (0.0, 0.0)));
    view.pan(-9000.0, -9000.0);
    assert!(is_at(view.corner(), (-1000.0, -200.0)));
}

#[test]
fn a_window_of_another_size_keeps_a_zoomed_photo_and_its_middle() {
    let mut view = whole(PHOTO, 1.0);
    view.zoom_to(3.0, (200.0, 300.0));
    let (size, middle) = (view.size(), under(&view, view.middle()));
    view.lay_out((700.0, 700.0), PHOTO, 1.0);
    assert!(is_at(view.size(), size));
    assert!(is_at(under(&view, view.middle()), middle));
    // A sharper picture of the same photo changes nothing.
    let sharper = Pixels {
        drawn: (4000, 2000),
        ..PHOTO
    };
    let before = view;
    view.lay_out((700.0, 700.0), sharper, 1.0);
    assert!(is_at(view.size(), size) && is_at(view.corner(), before.corner()));
    // A window that is larger than the photo now shows it whole.
    view.lay_out((9000.0, 9000.0), PHOTO, 1.0);
    assert!(view.is_whole());
}

#[test]
fn the_photos_own_pixels_are_one_of_the_screen_each_whatever_its_scale() {
    for scale in [1.0, 1.5, 2.0] {
        let mut view = whole(PHOTO, scale);
        view.zoom_to(view.actual(4000, scale), view.middle());
        assert!(is_at(view.size(), (4000.0 / scale, 2000.0 / scale)));
        view.zoom_to(f64::INFINITY, view.middle());
        assert!(is_at(view.size(), (32000.0 / scale, 16000.0 / scale)));
        assert!(!view.can_be_closer(view.times()));
    }
}

#[test]
fn the_steps_stop_at_the_photos_own_pixels_and_at_both_ends() {
    let view = whole(PHOTO, 1.0);
    let actual = Some(view.actual(4000, 1.0));
    let mut times = 1.0;
    let mut steps = Vec::new();
    while view.can_be_closer(times) {
        times = view.closer(times, actual);
        steps.push(times);
    }
    assert_eq!(steps[..4], [1.5, 2.25, 3.375, 4.0]);
    assert_eq!(steps.last(), Some(&32.0));
    let mut back = Vec::new();
    while times > 1.0 {
        times = view.farther(times, actual);
        back.push(times);
    }
    assert!(back.contains(&4.0), "{back:?}");
    assert_eq!(back.last(), Some(&1.0));
}

#[test]
fn nothing_is_drawn_without_a_picture_or_a_window() {
    let none = Pixels {
        drawn: (0, 0),
        own: None,
    };
    let mut view = whole(none, 1.0);
    view.zoom_to(3.0, (5.0, 5.0));
    view.pan(4.0, 4.0);
    assert_eq!(view.size(), (0.0, 0.0));
    view.lay_out((0.0, 0.0), PHOTO, 1.0);
    assert_eq!(view.size(), (0.0, 0.0));
    view.lay_out(WINDOW, PHOTO, 1.0);
    assert_eq!(view, whole(PHOTO, 1.0));
}
