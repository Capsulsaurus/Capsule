//! The step from a photo's own RGB colours to sRGB.
//!
//! A decoder hands out the numbers of the file, and a derivative has no colour profile, so the
//! numbers of a wider space would be shown as sRGB's and look dull. What is converted is an RGB
//! profile of a matrix and three tone curves, as cameras, phones and editors write, and a file without
//! a profile that names Display P3 or Adobe RGB in another way. Any other profile, and a damaged one,
//! leaves the numbers as they are.
//!
//! What sRGB cannot show is cut off at its edge, channel by channel (relative colorimetric), as
//! Little CMS does for such profiles.
//!
//! The pixels are computed in integers from tables, so a frame converts alike on every target that
//! rounds the tables alike.

use std::sync::OnceLock;

use gamut_icc::{BuiltinProfile, ColorSpace, IccProfile, KnownTag, TagData};
use rawshift_image::core::ColorDescription;
use rawshift_image::core::metadata::{ImageMetadata, MetadataNamespace, MetadataValue};

use super::decode::guarded;
use super::rendition::icc;
use crate::lqip::RgbaImage;

/// The white a profile's colorants add up to: D50.
const WHITE: [f64; 3] = [0.9642, 1.0, 0.8249];

/// How far from it a profile may be. A sum further away is a damaged matrix.
const WHITE_TOLERANCE: f64 = 0.02;

/// What a tone curve may give at half. It holds every gamma from 1 to 3. Below it are the curves of
/// HDR, whose white is far above that of a photo, so that a plain conversion would come out dark.
const MIDDLE: std::ops::RangeInclusive<f64> = 0.12..=0.51;

/// How far a tone curve's ends may be from 0 and 1.
const END_TOLERANCE: f64 = 0.02;

/// Fraction bits of the matrix.
const MATRIX_BITS: u32 = 16;

/// What turns the 8-bit samples of one photo into sRGB's.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ToSrgb {
    /// The light each sample of each channel stands for, of 65535.
    light: [[u16; 256]; 3],
    /// From the photo's red, green and blue light to sRGB's.
    matrix: [[i64; 3]; 3],
}

impl ToSrgb {
    /// The conversion for the still `metadata` was read from, whose header names `color`. `None` where the samples are sRGB, or
    /// where nothing readable says what else they are.
    pub(super) fn of(metadata: &ImageMetadata, color: ColorDescription) -> Option<Box<Self>> {
        let Some(profile) = metadata.icc_profile.as_deref() else {
            let named = if color == ColorDescription::DISPLAY_P3 {
                BuiltinProfile::DisplayP3
            } else if is_dcf_adobe_rgb(metadata) {
                BuiltinProfile::AdobeRgb
            } else {
                return None;
            };
            return Self::from_profile(&IccProfile::builtin(named)?);
        };
        if icc::is_srgb(profile) {
            return None;
        }
        // Behind its own guard: a profile that makes the reader panic costs the colours only.
        let made = guarded("colour profile", || {
            Ok(IccProfile::parse(profile)
                .ok()
                .and_then(|profile| Self::from_profile(&profile)))
        })
        .ok()
        .flatten();
        if made.is_none() {
            tracing::debug!(
                profile_bytes = profile.len(),
                "media: a colour profile that is not converted, its numbers are taken as sRGB"
            );
        }
        made
    }

    fn from_profile(profile: &IccProfile) -> Option<Box<Self>> {
        // A profile with a lookup table means that one, and its matrix is only an approximation.
        if profile.header.data_color_space != ColorSpace::Rgb
            || profile.header.pcs != ColorSpace::Xyz
            || [KnownTag::AToB0, KnownTag::AToB1, KnownTag::AToB2]
                .into_iter()
                .any(|table| profile.get(table).is_some())
        {
            return None;
        }
        let light = [
            tones(profile, KnownTag::RedTrc)?,
            tones(profile, KnownTag::GreenTrc)?,
            tones(profile, KnownTag::BlueTrc)?,
        ];
        let srgb = IccProfile::builtin(BuiltinProfile::Srgb)?;
        let matrix = product(&inverse(&colorants(&srgb)?)?, &colorants(profile)?);
        Some(Box::new(Self {
            light,
            matrix: fixed(&matrix)?,
        }))
    }

    /// Convert `image` in place. Its alpha is left alone.
    pub(super) fn apply(&self, image: &mut RgbaImage) {
        let encoded = srgb_tones();
        for pixel in image.rgba.as_chunks_mut::<4>().0 {
            let light: [i64; 3] =
                std::array::from_fn(|c| i64::from(self.light[c][usize::from(pixel[c])]));
            for (sample, row) in pixel.iter_mut().zip(&self.matrix) {
                let sum = row[0] * light[0] + row[1] * light[1] + row[2] * light[2];
                let rounded = (sum + (1 << (MATRIX_BITS - 1))) >> MATRIX_BITS;
                *sample = encoded[rounded.clamp(0, 65_535) as usize];
            }
        }
    }
}

impl std::fmt::Debug for ToSrgb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToSrgb")
            .field("matrix", &self.matrix)
            .finish_non_exhaustive()
    }
}

/// Whether a file without a profile says that it is Adobe RGB in the way of a camera: DCF has no
/// name for it in `ColorSpace`, which says "uncalibrated", and marks it by the interoperability
/// index `R03`.
fn is_dcf_adobe_rgb(metadata: &ImageMetadata) -> bool {
    const COLOR_SPACE: &str = "0xa001";
    const INTEROPERABILITY_INDEX: &str = "0x0001";
    let tag = |name| metadata.get(MetadataNamespace::Exif, name);
    matches!(tag(COLOR_SPACE), Some(MetadataValue::U64(0xFFFF)))
        && matches!(
            tag(INTEROPERABILITY_INDEX),
            Some(MetadataValue::Text(index)) if index.trim_end_matches('\0') == "R03"
        )
}

/// The light of each 8-bit sample under the curve `tag`, if it is a curve a photo can have.
fn tones(profile: &IccProfile, tag: KnownTag) -> Option<[u16; 256]> {
    let eval = |x: f64| match profile.get(tag) {
        Some(TagData::Curve(curve)) => Some(curve.eval(x)),
        Some(TagData::ParametricCurve(curve)) => Some(curve.eval(x)),
        _ => None,
    };
    let sane = eval(0.0)?.abs() <= END_TOLERANCE
        && (eval(1.0)? - 1.0).abs() <= END_TOLERANCE
        && MIDDLE.contains(&eval(0.5)?);
    if !sane {
        return None;
    }
    let mut light = [0; 256];
    for (sample, light) in light.iter_mut().enumerate() {
        *light = (eval(sample as f64 / 255.0)?.clamp(0.0, 1.0) * 65_535.0).round() as u16;
    }
    light.is_sorted().then_some(light)
}

/// The XYZ of the profile's red, green and blue, as columns.
fn colorants(profile: &IccProfile) -> Option<[[f64; 3]; 3]> {
    let column = |tag| match profile.get(tag) {
        Some(TagData::Xyz(values)) => values.first().map(|xyz| xyz.to_f64()),
        _ => None,
    };
    let columns = [
        column(KnownTag::RedColorant)?,
        column(KnownTag::GreenColorant)?,
        column(KnownTag::BlueColorant)?,
    ];
    let rows: [[f64; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| columns[c][r]));
    rows.iter()
        .zip(WHITE)
        .all(|(row, white)| (row.iter().sum::<f64>() - white).abs() <= WHITE_TOLERANCE)
        .then_some(rows)
}

/// The matrix in fixed point, each row made to add up to one, so that the photo's white and greys
/// stay white and grey whatever the profile's maker rounded.
fn fixed(matrix: &[[f64; 3]; 3]) -> Option<[[i64; 3]; 3]> {
    let one = f64::from(1_u32 << MATRIX_BITS);
    let mut out = [[0; 3]; 3];
    for (row, out) in matrix.iter().zip(&mut out) {
        let sum: f64 = row.iter().sum();
        // The whites agree within the tolerance, so this holds but for a matrix out of all measure.
        if !(0.9..=1.1).contains(&sum) || row.iter().any(|value| value.abs() > 8.0) {
            return None;
        }
        *out = row.map(|value| (value / sum * one).round() as i64);
    }
    Some(out)
}

fn product(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn inverse(m: &[[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    // The cofactor of (r, c), whose sign the cyclic order carries.
    let cofactor = |r: usize, c: usize| {
        let (r1, r2, c1, c2) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1]
    };
    let determinant: f64 = (0..3).map(|c| m[0][c] * cofactor(0, c)).sum();
    (determinant.abs() > 1e-6)
        .then(|| std::array::from_fn(|r| std::array::from_fn(|c| cofactor(c, r) / determinant)))
}

/// sRGB's sample for each light of 65535.
fn srgb_tones() -> &'static [u8] {
    static TONES: OnceLock<Vec<u8>> = OnceLock::new();
    TONES.get_or_init(|| {
        (0..=u16::MAX)
            .map(|light| {
                let light = f64::from(light) / 65_535.0;
                let sample = if light <= 0.003_130_8 {
                    light * 12.92
                } else {
                    1.055 * light.powf(1.0 / 2.4) - 0.055
                };
                (sample * 255.0).round() as u8
            })
            .collect()
    })
}

#[cfg(test)]
mod tests;
