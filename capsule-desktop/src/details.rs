//! What the panel beside a photo says of it: the facts of [`AssetInfo`], in words.
//!
//! The rows that say nothing are left out, and so are those for who looks into the library itself,
//! such as the hash and the number of signed records. `capsule show` has all of them.

use capsule_core::sidecar::info::{AssetInfo, InfoContent, InfoField as Field, InfoRow, InfoValue};
use capsule_library::lifecycle::Workspace;
use capsule_library::places::Languages;
use jiff::civil::DateTime;
use uuid::Uuid;

use crate::strings::{Size, Strings};

/// What the library knows of a photo or video.
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    /// What its sidecar and the index say.
    pub info: AssetInfo,
    /// How large its original is, where that is on this computer.
    pub bytes: Option<u64>,
}

impl Facts {
    /// The facts of `photo`. `None` when the library does not have it. Reads the size of the original
    /// and nothing else of it.
    #[must_use]
    pub fn read(ws: &Workspace, photo: Uuid) -> Option<Self> {
        let languages = Languages::new::<&str>([]).ok();
        let place = languages.and_then(|languages| {
            let place = ws.place_of(&photo, &languages);
            place
                .inspect_err(|error| tracing::warn!(%photo, %error, "the place was not read"))
                .ok()?
        });
        let original = ws.original_path(&photo);
        Some(Self {
            info: ws.asset_info(&photo, place.map(|place| place.name.label))?,
            bytes: original
                .and_then(|path| path.metadata().ok())
                .map(|of| of.len()),
        })
    }
}

/// How the user's region writes a size and a time.
#[derive(Debug, Clone, Copy)]
pub struct Region {
    /// A number of bytes.
    pub size: Size,
    /// A day and a time.
    pub time: fn(DateTime) -> Option<String>,
}

/// Rows about one thing. Without rows, nobody recorded anything of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// What it is about.
    pub title: String,
    /// What each row is called, and what it says.
    pub rows: Vec<(String, String)>,
}

/// What there is to say of a photo.
#[must_use]
pub fn describe(strings: &Strings, region: Region, facts: &Facts) -> Vec<Group> {
    let say = Say {
        strings,
        region,
        info: &facts.info,
    };
    let group = |title: &str, rows: Vec<Option<(&str, String)>>| Group {
        title: strings.get(title),
        rows: rows
            .into_iter()
            .flatten()
            .map(|(key, value)| (strings.get(&format!("app.viewer.info.{key}")), value))
            .collect(),
    };
    let row = |key, value: Option<String>| value.map(|value| (key, value));
    vec![
        group(
            "app.viewer.info.capture",
            vec![
                row("date", say.time(Field::CapturedAt)),
                row("date_from", say.date_from()),
            ],
        ),
        group(
            "app.viewer.info.camera",
            vec![
                row("camera", say.made(Field::CameraMake, Field::CameraModel)),
                row("lens", say.made(Field::LensMake, Field::LensModel)),
                row("aperture", say.ratio(Field::Aperture, |f| format!("f/{f}"))),
                row("shutter", say.shutter()),
                row("iso", say.count(Field::Iso)),
                row(
                    "focal_length",
                    say.ratio(Field::FocalLength, |mm| format!("{mm} mm")),
                ),
                row(
                    "focal_length_35mm",
                    say.count(Field::FocalLength35mm)
                        .map(|mm| format!("{mm} mm")),
                ),
                row(
                    "exposure_bias",
                    say.ratio(Field::ExposureBias, |ev| format!("{ev} EV")),
                ),
                row("flash", say.flash()),
            ],
        ),
        group(
            "app.viewer.info.location",
            vec![
                row("place", say.text(Field::Place)),
                row("coordinates", say.coordinates()),
                row("altitude", say.altitude()),
            ],
        ),
        group(
            "app.viewer.info.file",
            vec![
                row("file_name", say.text(Field::FileName)),
                row("type", say.text(Field::ContentType)),
                row("dimensions", say.dimensions()),
                row("file_size", facts.bytes.map(region.size)),
                row("duration", say.duration()),
                row("codec", say.text(Field::VideoCodec)),
                row(
                    "frame_rate",
                    say.ratio(Field::FrameRate, |rate| format!("{rate} fps")),
                ),
                row("imported", say.time(Field::ImportedAt)),
            ],
        ),
        group(
            "app.sidebar.library",
            vec![
                row("album", say.albums()),
                row("caption", say.text(Field::Caption)),
                row("labels", say.text(Field::Labels)),
            ],
        ),
    ]
}

struct Say<'a> {
    strings: &'a Strings,
    region: Region,
    info: &'a AssetInfo,
}

impl Say<'_> {
    fn row(&self, field: Field) -> Option<&InfoRow> {
        self.info.row(field)
    }

    fn value(&self, field: Field) -> Option<&InfoValue> {
        match &self.row(field)?.content {
            InfoContent::Known(value) => Some(value),
            InfoContent::NotSet | InfoContent::NotRecorded => None,
        }
    }

    fn text(&self, field: Field) -> Option<String> {
        match self.value(field)? {
            InfoValue::Text { text } => Some(text.clone()),
            InfoValue::Texts { texts } => Some(texts.join(", ")),
            _ => None,
        }
    }

    fn count(&self, field: Field) -> Option<String> {
        match self.value(field)? {
            InfoValue::Count { count } => Some(count.to_string()),
            _ => None,
        }
    }

    fn rational(&self, field: Field) -> Option<(i64, i64)> {
        match self.value(field)? {
            InfoValue::Rational {
                numerator,
                denominator,
            } if *denominator != 0 => Some((*numerator, *denominator)),
            _ => None,
        }
    }

    fn ratio(&self, field: Field, say: impl Fn(&str) -> String) -> Option<String> {
        self.rational(field).map(|of| say(&decimal(of)))
    }

    /// Who made it and what it is called, without a maker that the name begins with already.
    fn made(&self, make: Field, model: Field) -> Option<String> {
        match (self.text(make), self.text(model)) {
            (Some(make), Some(model)) => {
                let (small, begins) = (model.to_lowercase(), make.to_lowercase());
                Some(if small.starts_with(&begins) {
                    model
                } else {
                    format!("{make} {model}")
                })
            }
            (make, model) => model.or(make),
        }
    }

    /// The time as the clock there showed it, with its distance from UTC where that is known.
    fn time(&self, field: Field) -> Option<String> {
        let (InfoValue::CaptureTime { time, .. } | InfoValue::Instant { time }) =
            self.value(field)?
        else {
            return None;
        };
        let (shown, offset) = clock(time)?;
        let shown = (self.region.time)(shown)?;
        Some(match offset {
            Some(offset) => format!("{shown} (UTC{offset})"),
            None => shown,
        })
    }

    /// Where the date is from. A date that the user gave needs no source.
    fn date_from(&self) -> Option<String> {
        if self.row(Field::CapturedAt)?.imported.is_some() {
            return None;
        }
        match self.value(Field::CaptureSource)? {
            InfoValue::Choice { choice } => Some(
                self.strings
                    .get(&format!("app.viewer.info.date_from.{choice}")),
            ),
            _ => None,
        }
    }

    fn shutter(&self) -> Option<String> {
        let (over, under) = self.rational(Field::ExposureTime)?;
        // Cameras write one second and more as a number, and less as a part of one.
        if over > 0 && over < under {
            return Some(format!("1/{} s", decimal((under, over))));
        }
        Some(format!("{} s", decimal((over, under))))
    }

    fn duration(&self) -> Option<String> {
        let (over, under) = self.rational(Field::Duration)?;
        let seconds = over.div_euclid(under);
        let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        Some(if hours > 0 {
            format!("{hours}:{minutes:02}:{seconds:02}")
        } else {
            format!("{minutes}:{seconds:02}")
        })
    }

    fn flash(&self) -> Option<String> {
        match self.value(Field::Flash)? {
            InfoValue::Flag { flag: true } => Some(self.strings.get("app.viewer.info.flash.fired")),
            InfoValue::Flag { flag: false } => Some(self.strings.get("app.viewer.info.flash.off")),
            _ => None,
        }
    }

    fn dimensions(&self) -> Option<String> {
        match self.value(Field::Dimensions)? {
            InfoValue::Dimensions { width, height } => Some(format!("{width} × {height}")),
            _ => None,
        }
    }

    fn coordinates(&self) -> Option<String> {
        match self.value(Field::Coordinates)? {
            InfoValue::Coordinates { lat, lon, .. } => Some(format!("{lat:.5}, {lon:.5}")),
            _ => None,
        }
    }

    fn altitude(&self) -> Option<String> {
        match self.value(Field::Altitude)? {
            InfoValue::Metres { metres, .. } => Some(format!("{metres:.0} m")),
            _ => None,
        }
    }

    fn albums(&self) -> Option<String> {
        let own = match self.value(Field::Album)? {
            InfoValue::Named { id, name } => name.clone().unwrap_or_else(|| id.to_string()),
            _ => return None,
        };
        let others = self.text(Field::OtherAlbums);
        Some(
            [Some(own), others]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

/// A fraction with two digits after the point at most, and none that say nothing.
fn decimal((over, under): (i64, i64)) -> String {
    // The rationals of EXIF have 32 bits.
    #[expect(clippy::cast_precision_loss, reason = "shown with two digits")]
    let value = over as f64 / under as f64;
    let shown = format!("{value:.2}");
    let shown = shown.trim_end_matches('0').trim_end_matches('.');
    if shown == "-0" { "0" } else { shown }.to_owned()
}

/// The day and time that a clock showed, and how far it was from UTC, out of an RFC 3339 time.
fn clock(time: &str) -> Option<(DateTime, Option<String>)> {
    let shown: DateTime = time.get(..19)?.parse().ok()?;
    let rest = time
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest {
        "" => None,
        "Z" | "z" => Some(String::new()),
        // The name of a zone may follow.
        rest => rest.get(..6).map(str::to_owned),
    };
    Some((shown, offset))
}

#[cfg(test)]
mod tests;
