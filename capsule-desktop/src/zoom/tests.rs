//! The steps of the zoom, and the sizes they give.

use super::*;

#[test]
fn the_steps_go_from_the_window_to_four_screen_pixels_and_back() {
    let mut zoom = Zoom::Fit;
    let mut closer = vec![zoom];
    for _ in 0..4 {
        zoom = zoom.closer();
        closer.push(zoom);
    }
    let all = [
        Zoom::Fit,
        Zoom::Pixels(1),
        Zoom::Pixels(2),
        Zoom::Pixels(4),
        Zoom::Pixels(4),
    ];
    assert_eq!(closer, all);
    for expected in [Zoom::Pixels(2), Zoom::Pixels(1), Zoom::Fit, Zoom::Fit] {
        zoom = zoom.farther();
        assert_eq!(zoom, expected);
    }
}

#[test]
fn a_pixel_of_the_original_is_one_of_the_screen_whatever_its_scale() {
    assert_eq!(Zoom::Fit.size(6000, 4000, 1.0), None);
    assert_eq!(Zoom::Pixels(1).size(6000, 4000, 1.0), Some((6000, 4000)));
    assert_eq!(Zoom::Pixels(1).size(6000, 4000, 2.0), Some((3000, 2000)));
    assert_eq!(Zoom::Pixels(4).size(6000, 4000, 1.5), Some((16000, 10667)));
    // Nothing is drawn with no size at all.
    assert_eq!(Zoom::Pixels(1).size(1, 1, 3.0), Some((1, 1)));
}
