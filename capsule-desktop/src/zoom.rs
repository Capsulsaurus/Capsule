//! How large the single view draws a photo.

/// How large a photo is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Zoom {
    /// Whole, as large as the window lets it be, and no larger than it is.
    #[default]
    Fit,
    /// Each pixel of the original on this many of the screen, squared: 1, 2 or 4.
    Pixels(u8),
}

/// The largest zoom.
const MOST: u8 = 4;

impl Zoom {
    /// One step closer.
    #[must_use]
    pub fn closer(self) -> Self {
        match self {
            Self::Fit => Self::Pixels(1),
            Self::Pixels(by) => Self::Pixels(by.saturating_mul(2).min(MOST)),
        }
    }

    /// One step back.
    #[must_use]
    pub fn farther(self) -> Self {
        match self {
            Self::Fit | Self::Pixels(..=1) => Self::Fit,
            Self::Pixels(by) => Self::Pixels(by / 2),
        }
    }

    /// The size in the window's units of a picture of `width` by `height` pixels, on a screen that
    /// has `scale` of its own pixels to a unit. `None` where the window decides.
    #[must_use]
    pub fn size(self, width: u32, height: u32, scale: f64) -> Option<(i32, i32)> {
        let Self::Pixels(by) = self else {
            return None;
        };
        // At most four times the decoder's largest image, which fits.
        #[allow(clippy::cast_possible_truncation)]
        let units = |pixels: u32| {
            let units = f64::from(pixels) * f64::from(by) / scale.max(1.0);
            units.round().max(1.0) as i32
        };
        Some((units(width), units(height)))
    }
}

#[cfg(test)]
mod tests;
