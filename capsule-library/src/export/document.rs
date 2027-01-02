//! The metadata that leaves: the stripped copy, and the sidecars and the manifest made of it
//! (rules S1 to S3 and M2).

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use capsule_core::domain::StackType;
use capsule_core::metadata::crdt::{Lww, LwwLatest, OrSet};
use capsule_core::sidecar::{
    ExportPrivacy, Region, RegionShape, SidecarV1, StackRole, sidecar_for_export,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::names::local_time;
use super::options::{ExportOptions, LocationDetail, Version};

/// The coarse grid's pitch, in metres (design/metadata/privacy, rule G1).
const COARSE_METRES: u32 = 1_000;

/// The `format` of a JSON sidecar.
pub(crate) const SIDECAR_FORMAT: &str = "capsule-export-sidecar/v1";
/// The `format` of the manifest.
pub(crate) const MANIFEST_FORMAT: &str = "capsule-export/v1";

/// What an export takes away, in the report's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stripped {
    /// The imported file name.
    FileName,
    /// The caption.
    Caption,
    /// The labels.
    Labels,
    /// The rating.
    Rating,
    /// The labelled regions.
    Regions,
    /// The whole place.
    Location,
    /// Its precision, to about a kilometre.
    LocationPrecision,
}

/// The copy of `sidecar` that leaves under `options`, and what it lacks.
pub(super) fn strip(sidecar: &SidecarV1, options: &ExportOptions) -> (SidecarV1, Vec<Stripped>) {
    let mut original = sidecar.clone();
    if options.version == Version::Original {
        original.capture_timestamp_user = Lww::default();
        original.gps_user = Lww::default();
    }
    let mut copy = sidecar_for_export(
        &original,
        ExportPrivacy {
            retain_regions: options.fields.regions,
            retain_full_gps: options.location == LocationDetail::Full,
            retain_original_filename: options.keep_file_names,
            ..ExportPrivacy::default()
        },
    );
    if options.location == LocationDetail::Strip {
        copy.gps = None;
        copy.gps_user = Lww::default();
    }
    if !options.fields.caption {
        copy.caption = Lww::default();
    }
    if !options.fields.labels {
        copy.tags_user = OrSet::default();
    }
    if !options.fields.rating {
        copy.rating = LwwLatest::default();
    }
    let place = |of: &SidecarV1| of.effective_gps().map(|gps| (gps.lat, gps.lon));
    let stripped = [
        (
            Stripped::FileName,
            original.original_filename != copy.original_filename,
        ),
        (Stripped::Caption, caption(&original) != caption(&copy)),
        (
            Stripped::Labels,
            original.tags_user.value() != copy.tags_user.value(),
        ),
        (Stripped::Rating, original.rating.get() != copy.rating.get()),
        (
            Stripped::Regions,
            regions(&original).count() != regions(&copy).count(),
        ),
        (
            Stripped::Location,
            place(&original).is_some() && place(&copy).is_none(),
        ),
        (
            Stripped::LocationPrecision,
            place(&copy).is_some() && place(&original) != place(&copy),
        ),
    ];
    let stripped = stripped
        .into_iter()
        .filter_map(|(what, gone)| gone.then_some(what))
        .collect();
    (copy, stripped)
}

fn caption(sidecar: &SidecarV1) -> Option<&str> {
    sidecar
        .caption
        .get()
        .map(String::as_str)
        .filter(|caption| !caption.is_empty())
}

fn regions(sidecar: &SidecarV1) -> impl Iterator<Item = &Region> {
    let live = sidecar
        .regions
        .values()
        .filter_map(|register| register.get());
    live.filter_map(Option::as_ref)
}

/// A place on the map every tool reads, which is WGS-84.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Place {
    pub(crate) latitude: f64,
    pub(crate) longitude: f64,
    /// `null` for the place as recorded.
    pub(crate) precision_metres: Option<u32>,
}

fn place(copy: &SidecarV1, detail: LocationDetail) -> Option<Place> {
    let at = copy.effective_gps()?.normalized()?;
    Some(Place {
        latitude: at.lat(),
        longitude: at.lon(),
        precision_metres: (detail == LocationDetail::Coarse).then_some(COARSE_METRES),
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Stack {
    pub(crate) id: Uuid,
    pub(crate) kind: StackType,
    pub(crate) role: StackRole,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NamedRegion {
    pub(crate) shape: RegionShape,
    pub(crate) labels: BTreeSet<String>,
}

/// `capsule-export-sidecar/v1`, as an export writes it and an import reads it back. `format` is the
/// first key, which is how an import tells the document from any other JSON file.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct JsonSidecar<'a> {
    pub(crate) format: Cow<'a, str>,
    pub(crate) asset_id: Uuid,
    /// As the camera or the source recorded it.
    pub(crate) capture_time_imported: Option<Cow<'a, str>>,
    /// What the imported time was taken from. Text, so that a value of a later version does not
    /// spoil the rest of the document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) capture_source: Option<Cow<'a, str>>,
    /// As the user corrected it, or else the same.
    pub(crate) capture_time: Cow<'a, str>,
    pub(crate) caption: Option<Cow<'a, str>>,
    pub(crate) labels: BTreeSet<String>,
    pub(crate) rating: Option<u8>,
    pub(crate) location: Option<Place>,
    pub(crate) albums: Vec<Cow<'a, str>>,
    pub(crate) stack: Option<Stack>,
    pub(crate) regions: Vec<NamedRegion>,
    /// Of the imported file.
    pub(crate) original_sha256: String,
}

/// The JSON sidecar of the photo `copy` describes.
pub(super) fn json(copy: &SidecarV1, albums: Vec<&str>, detail: LocationDetail) -> Vec<u8> {
    let stack = copy.stack_membership.get().and_then(Option::as_ref);
    let document = JsonSidecar {
        format: SIDECAR_FORMAT.into(),
        asset_id: copy.uuid,
        capture_time_imported: Some(copy.capture_timestamp.as_str().into()),
        capture_source: copy.capture_source.map(|source| source.as_str().into()),
        capture_time: copy.effective_capture_timestamp().into(),
        caption: caption(copy).map(Cow::from),
        labels: copy.tags_user.value(),
        rating: copy.rating.get().copied(),
        location: place(copy, detail),
        albums: albums.into_iter().map(Cow::from).collect(),
        stack: stack.map(|of| Stack {
            id: of.stack_id,
            kind: of.stack_type,
            role: of.role,
        }),
        regions: regions(copy)
            .map(|region| NamedRegion {
                shape: region.shape,
                labels: region.labels.value(),
            })
            .collect(),
        original_sha256: copy.hash.to_string(),
    };
    let mut bytes = serde_json::to_vec_pretty(&document).expect("the document has string keys");
    bytes.push(b'\n');
    bytes
}

/// `text` inside an XML element or attribute. XML 1.0 has no way to write most control characters,
/// so they are left out.
fn xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(c),
            '\u{FFFE}' | '\u{FFFF}' => {}
            c if c.is_control() && (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// A coordinate as XMP writes one: whole degrees, then minutes.
fn degrees(value: f64, positive: char, negative: char) -> String {
    let hemisphere = if value < 0.0 { negative } else { positive };
    // Rounded once, so that no minute reads 60.
    let total = (value.abs() * 60.0 * 1e6).round() / 1e6;
    let whole = (total / 60.0).floor();
    format!("{whole},{:.6}{hemisphere}", total - whole * 60.0)
}

/// What follows the whole name of a photo in the name of Capsule's own XMP where neither usual name is
/// left for it. An import attaches no file of such a name to a photo.
///
/// **A change here must leave the old name recognised**, or older exports import their XMP as files.
pub(crate) const XMP_ASIDE: &str = ".capsule.xmp";

/// What follows the whole name of a photo in the name of Capsule's own JSON where a file of the user
/// has the usual one. An import attaches no file of such a name to a photo.
///
/// **A change here must leave the old name recognised**, or older exports lose what this JSON says.
pub(crate) const JSON_ASIDE: &str = ".capsule.json";

/// [`JSON_ASIDE`] without the ending of a JSON sidecar. An export that may use that name gives no
/// file this one, because the JSON would be the usual sidecar of such a file.
pub(super) const JSON_ASIDE_PHOTO: &str = ".capsule";

/// How every XMP sidecar of an export begins. A program that rewrites one writes its own beginning, so
/// an import takes a file that has this one for the export's, and any other for the user's.
///
/// **A change here must leave the old text recognised**, or older exports import their XMP as files.
pub(crate) const XMP_HEAD: &str = "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">
 <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">
  <rdf:Description rdf:about=\"\"
    xmlns:dc=\"http://purl.org/dc/elements/1.1/\"
    xmlns:exif=\"http://ns.adobe.com/exif/1.0/\"
    xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"
    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"
    xmlns:mwg-rs=\"http://www.metadataworkinggroup.com/schemas/regions/\"
    xmlns:stArea=\"http://ns.adobe.com/xmp/sType/Area#\"
    xmlns:stDim=\"http://ns.adobe.com/xap/1.0/sType/Dimensions#\"";

/// The XMP sidecar of the photo `copy` describes, or as much of it as XMP has a word for.
pub(super) fn xmp(copy: &SidecarV1, detail: LocationDetail) -> Vec<u8> {
    let mut attributes = String::new();
    let mut elements = String::new();
    if let Some(local) = local_time(copy) {
        let taken = match copy.effective_capture_time() {
            Some(capsule_core::domain::CaptureTime::Instant {
                offset: Some(offset),
                ..
            }) => format!("{local}{}", offset_text(offset)),
            // No offset is known: a clock reading, which is what XMP takes it for.
            _ => local.to_string(),
        };
        for name in ["exif:DateTimeOriginal", "photoshop:DateCreated"] {
            let _ = write!(attributes, "\n    {name}=\"{taken}\"");
        }
    }
    if let Some(rating) = copy.rating.get() {
        let _ = write!(attributes, "\n    xmp:Rating=\"{rating}\"");
    }
    if let Some(at) = place(copy, detail) {
        let _ = write!(
            attributes,
            "\n    exif:GPSVersionID=\"2.3.0.0\"\n    exif:GPSMapDatum=\"WGS-84\"\
             \n    exif:GPSLatitude=\"{}\"\n    exif:GPSLongitude=\"{}\"",
            degrees(at.latitude, 'N', 'S'),
            degrees(at.longitude, 'E', 'W'),
        );
    }
    if let Some(caption) = caption(copy) {
        let title = caption.trim().lines().next().unwrap_or_default();
        for (name, text) in [("title", title), ("description", caption)] {
            let _ = write!(
                elements,
                "\n   <dc:{name}><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:{name}>",
                xml(text)
            );
        }
    }
    let labels = copy.tags_user.value();
    if !labels.is_empty() {
        elements.push_str("\n   <dc:subject><rdf:Bag>");
        for label in labels {
            let _ = write!(elements, "<rdf:li>{}</rdf:li>", xml(&label));
        }
        elements.push_str("</rdf:Bag></dc:subject>");
    }
    push_regions(&mut elements, copy);
    format!(
        "{XMP_HEAD}{attributes}>{elements}
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end=\"w\"?>
"
    )
    .into_bytes()
}

fn offset_text(offset: jiff::tz::Offset) -> String {
    let minutes = offset.seconds() / 60;
    let sign = if minutes < 0 { '-' } else { '+' };
    format!("{sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60)
}

/// The regions as the Metadata Working Group writes them: by their centre, in fractions of the
/// image.
fn push_regions(elements: &mut String, copy: &SidecarV1) {
    let mut listed = String::new();
    for region in regions(copy) {
        let area = match region.shape {
            RegionShape::Circle { cx, cy, r } => {
                format!(
                    "stArea:x=\"{cx}\" stArea:y=\"{cy}\" stArea:d=\"{}\"",
                    r * 2.0
                )
            }
            RegionShape::Rect { x, y, w, h } => format!(
                "stArea:x=\"{}\" stArea:y=\"{}\" stArea:w=\"{w}\" stArea:h=\"{h}\"",
                x + w / 2.0,
                y + h / 2.0
            ),
        };
        let labels: Vec<String> = region.labels.value().into_iter().collect();
        let _ = write!(
            listed,
            "\n     <rdf:li><rdf:Description mwg-rs:Name=\"{}\"><mwg-rs:Area {area} \
             stArea:unit=\"normalized\"/></rdf:Description></rdf:li>",
            xml(&labels.join(", "))
        );
    }
    if listed.is_empty() {
        return;
    }
    let applied = copy.dimensions.as_ref().map(|size| {
        format!(
            "\n    <mwg-rs:AppliedToDimensions stDim:w=\"{}\" stDim:h=\"{}\" stDim:unit=\"pixel\"/>",
            size.width, size.height
        )
    });
    let _ = write!(
        elements,
        "\n   <mwg-rs:Regions rdf:parseType=\"Resource\">{}\
         \n    <mwg-rs:RegionList><rdf:Bag>{listed}\n    </rdf:Bag></mwg-rs:RegionList>\
         \n   </mwg-rs:Regions>",
        applied.unwrap_or_default()
    );
}
