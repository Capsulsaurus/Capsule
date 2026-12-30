//! What an ICC profile says of itself, as far as a rendition has to know: its colour space, and
//! whether its colours are sRGB's. Read from the numbers and never from the name, since a wide
//! profile may mention sRGB and an sRGB one need not.

/// sRGB's red, green and blue, adapted to D50 as a profile states them.
const SRGB_COLORANTS: [(&[u8; 4], [f64; 3]); 3] = [
    (b"rXYZ", [0.4361, 0.2225, 0.0139]),
    (b"gXYZ", [0.3851, 0.7169, 0.0971]),
    (b"bXYZ", [0.1431, 0.0606, 0.7142]),
];

/// What the makers of sRGB profiles round by, and far less than what tells Display P3 apart.
const COLORANT_TOLERANCE: f64 = 0.003;

/// Where a tone curve is compared, and what sRGB gives there.
const SRGB_TONES: [(f64, f64); 3] = [(0.25, 0.0509), (0.5, 0.2140), (0.75, 0.5225)];

/// A plain 2.2 gamma is within it, a 1.8 or a linear curve is not.
const TONE_TOLERANCE: f64 = 0.012;

/// Whether `profile` describes RGB samples.
pub(super) fn is_rgb(profile: &[u8]) -> bool {
    space(profile) == Some(b"RGB ")
}

/// Whether `profile` describes RGB samples as sRGB does.
pub(in crate::media) fn is_srgb(profile: &[u8]) -> bool {
    is_rgb(profile)
        && SRGB_COLORANTS.iter().all(|(name, expected)| {
            colorant(profile, name).is_some_and(|found| {
                found
                    .iter()
                    .zip(expected)
                    .all(|(found, expected)| (found - expected).abs() <= COLORANT_TOLERANCE)
            })
        })
        && [b"rTRC", b"gTRC", b"bTRC"]
            .iter()
            .all(|name| has_srgb_tones(profile, name))
}

/// Whether `profile` describes grey samples with sRGB's tones.
pub(super) fn is_srgb_grey(profile: &[u8]) -> bool {
    space(profile) == Some(b"GRAY") && has_srgb_tones(profile, b"kTRC")
}

fn space(profile: &[u8]) -> Option<&[u8; 4]> {
    profile.get(16..20)?.try_into().ok()
}

fn has_srgb_tones(profile: &[u8], name: &[u8; 4]) -> bool {
    SRGB_TONES.iter().all(|(at, expected)| {
        tag(profile, name)
            .and_then(|curve| tone(curve, *at))
            .is_some_and(|found| (found - expected).abs() <= TONE_TOLERANCE)
    })
}

/// The data of the tag `name`, from the table after the 128 bytes of header.
fn tag<'a>(profile: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    let count = usize::try_from(u32_at(profile, 128)?).ok()?;
    let entries = profile.get(132..)?.as_chunks::<12>().0;
    let entry = entries
        .iter()
        .take(count)
        .find(|entry| entry[..4] == name[..])?;
    let start = usize::try_from(u32_at(entry, 4)?).ok()?;
    let length = usize::try_from(u32_at(entry, 8)?).ok()?;
    profile.get(start..start.checked_add(length)?)
}

fn colorant(profile: &[u8], name: &[u8; 4]) -> Option<[f64; 3]> {
    let data = tag(profile, name)?;
    if data.get(..4)? != b"XYZ " {
        return None;
    }
    Some([fixed_at(data, 8)?, fixed_at(data, 12)?, fixed_at(data, 16)?])
}

/// What the curve in `data` makes of `x`, both in `0..=1`.
fn tone(data: &[u8], x: f64) -> Option<f64> {
    match data.get(..4)? {
        b"curv" => {
            let count = usize::try_from(u32_at(data, 8)?).ok()?;
            match count {
                0 => Some(x),
                1 => Some(x.powf(f64::from(u16_at(data, 12)?) / 256.0)),
                _ => {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        clippy::cast_precision_loss,
                        reason = "a place in a table of at most a profile's length"
                    )]
                    let nearest = (x * (count - 1) as f64).round() as usize;
                    let at = nearest.checked_mul(2)?.checked_add(12)?;
                    Some(f64::from(u16_at(data, at)?) / 65_535.0)
                }
            }
        }
        // (scale x + offset)^power + above from `start` on, and slope x + below before it.
        b"para" => {
            let kind = u16_at(data, 8)?;
            let parameter = |index: usize| fixed_at(data, 12 + 4 * index);
            let power = parameter(0)?;
            match kind {
                0 => Some(x.powf(power)),
                3 | 4 => {
                    let (scale, offset) = (parameter(1)?, parameter(2)?);
                    let (slope, start) = (parameter(3)?, parameter(4)?);
                    let (above, below) = if kind == 4 {
                        (parameter(5)?, parameter(6)?)
                    } else {
                        (0.0, 0.0)
                    };
                    Some(if x >= start {
                        (scale * x + offset).powf(power) + above
                    } else {
                        slope * x + below
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

/// An `s15Fixed16Number`.
fn fixed_at(data: &[u8], at: usize) -> Option<f64> {
    Some(f64::from(u32_at(data, at)?.cast_signed()) / 65_536.0)
}
