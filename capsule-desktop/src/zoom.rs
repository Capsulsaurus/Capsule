//! How large the single view draws a photo, and which part of it: the geometry, without a widget.
//!
//! All lengths are in the window's units. A screen can have several of its pixels to one.

/// How much closer one press of a button or a key goes.
const STEP: f64 = 1.5;

/// How many pixels of the screen one of the photo has, along a side, at the largest zoom.
const MOST: f64 = 8.0;

/// Two zooms that differ by less are one.
const SAME: f64 = 0.001;

/// Where a photo is drawn in a window. It is at least [whole](Self::is_whole) there, and a side that
/// is longer than the window leaves no gap at its edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    window: (f64, f64),
    /// The size at which the whole photo is in the window.
    whole: (f64, f64),
    /// How many times larger than that it is drawn.
    times: f64,
    most: f64,
    /// Its upper left corner in the window.
    corner: (f64, f64),
}

impl Default for View {
    fn default() -> Self {
        Self {
            window: (0.0, 0.0),
            whole: (0.0, 0.0),
            times: 1.0,
            most: 1.0,
            corner: (0.0, 0.0),
        }
    }
}

/// What is known of the size of a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pixels {
    /// Of the picture that is drawn, which can be a smaller one of the photo.
    pub drawn: (u32, u32),
    /// Of the photo itself, once that is known.
    pub own: Option<(u32, u32)>,
}

impl Pixels {
    /// The size at which the whole photo is in `window`, on a screen with `scale` pixels to a unit. A
    /// photo that is known to be small is not drawn larger than it is.
    fn whole(self, window: (f64, f64), scale: f64) -> (f64, f64) {
        let (width, height) = (f64::from(self.drawn.0), f64::from(self.drawn.1));
        if width <= 0.0 || height <= 0.0 {
            return (0.0, 0.0);
        }
        let mut by = (window.0 / width).min(window.1 / height);
        if let Some(own) = self.own {
            by = by.min(f64::from(own.0) / scale / width);
        }
        (width * by, height * by)
    }

    /// How many times larger than `whole` a photo of `width` pixels has one of the screen for each.
    fn times(width: u32, whole: f64, scale: f64) -> f64 {
        if whole > 0.0 {
            f64::from(width) / scale / whole
        } else {
            1.0
        }
    }
}

impl View {
    /// Fit it to a `window` on a screen with `scale` pixels to a unit. A whole photo stays whole. A
    /// larger one keeps its size, and what is in the middle.
    pub fn lay_out(&mut self, window: (f64, f64), pixels: Pixels, scale: f64) {
        let was = *self;
        let drawn = was.size();
        let middle = |corner: f64, window: f64, drawn: f64| {
            if drawn > 0.0 {
                (window / 2.0 - corner) / drawn
            } else {
                0.5
            }
        };
        let middle = (
            middle(was.corner.0, was.window.0, drawn.0),
            middle(was.corner.1, was.window.1, drawn.1),
        );
        self.window = window;
        self.whole = pixels.whole(window, scale);
        // The pixels of a smaller picture are larger ones, until the photo's own are known.
        let width = pixels.own.unwrap_or(pixels.drawn).0;
        self.most = (Pixels::times(width, self.whole.0, scale) * MOST).max(1.0);
        self.times = if was.is_whole() || self.whole.0 <= 0.0 {
            1.0
        } else {
            (drawn.0 / self.whole.0).clamp(1.0, self.most)
        };
        let drawn = self.size();
        self.corner = (
            window.0 / 2.0 - middle.0 * drawn.0,
            window.1 / 2.0 - middle.1 * drawn.1,
        );
        self.settle();
    }

    /// Draw it `times` as large as the whole photo, with the point of it that is `at` this place in
    /// the window there still.
    pub fn zoom_to(&mut self, times: f64, at: (f64, f64)) {
        let times = times.clamp(1.0, self.most);
        let by = times / self.times;
        self.corner = (
            at.0 - (at.0 - self.corner.0) * by,
            at.1 - (at.1 - self.corner.1) * by,
        );
        self.times = times;
        self.settle();
    }

    /// Move it, as far as its edges allow.
    pub fn pan(&mut self, x: f64, y: f64) {
        self.corner.0 += x;
        self.corner.1 += y;
        self.settle();
    }

    fn settle(&mut self) {
        let drawn = self.size();
        let side = |corner: f64, window: f64, drawn: f64| {
            if drawn <= window {
                (window - drawn) / 2.0
            } else {
                corner.clamp(window - drawn, 0.0)
            }
        };
        self.corner = (
            side(self.corner.0, self.window.0, drawn.0),
            side(self.corner.1, self.window.1, drawn.1),
        );
    }

    /// How large it is drawn.
    #[must_use]
    pub fn size(&self) -> (f64, f64) {
        (self.whole.0 * self.times, self.whole.1 * self.times)
    }

    /// Where its upper left corner is in the window.
    #[must_use]
    pub const fn corner(&self) -> (f64, f64) {
        self.corner
    }

    /// The middle of the window.
    #[must_use]
    pub fn middle(&self) -> (f64, f64) {
        (self.window.0 / 2.0, self.window.1 / 2.0)
    }

    /// How many times larger than the whole photo it is drawn.
    #[must_use]
    pub const fn times(&self) -> f64 {
        self.times
    }

    /// Whether all of it is shown, and not larger than the window lets it be.
    #[must_use]
    pub fn is_whole(&self) -> bool {
        self.times < 1.0 + SAME
    }

    /// Whether there is a larger zoom than `times`.
    #[must_use]
    pub fn can_be_closer(&self, times: f64) -> bool {
        times < self.most - SAME
    }

    /// The zoom at which each pixel of a photo that is `width` of them wide has one of the screen.
    #[must_use]
    pub fn actual(&self, width: u32, scale: f64) -> f64 {
        Pixels::times(width, self.whole.0, scale).clamp(1.0, self.most)
    }

    /// One step closer than `times`. It stops at `actual`, the zoom of the photo's own pixels, on its
    /// way past it.
    #[must_use]
    pub fn closer(&self, times: f64, actual: Option<f64>) -> f64 {
        let next = times * STEP;
        let passed = actual.filter(|it| times < it - SAME && next > *it);
        passed.unwrap_or(next).min(self.most)
    }

    /// One step back from `times`, in the same way.
    #[must_use]
    pub fn farther(&self, times: f64, actual: Option<f64>) -> f64 {
        let next = times / STEP;
        let passed = actual.filter(|it| times > it + SAME && next < *it);
        passed.unwrap_or(next).max(1.0)
    }
}

#[cfg(test)]
mod tests;
