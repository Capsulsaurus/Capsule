//! What a person wrote in a file with another program: its caption, keywords and rating
//! (SSoT: [Metadata — Embedded Text]).
//!
//! The bytes are the file's, so nothing of them is trusted: a packet that is too large, nested too
//! deep or malformed is left out whole, and what is left out is named and never an error.
//!
//! [Metadata — Embedded Text]: https://docs/design/metadata/#embedded-text

use exif::{Context, Exif, In, Tag, Value};
use gamut_xmp::{WellKnownNs, XmpArray, XmpItem, XmpMeta, XmpPacket, XmpValue};
use quick_xml::events::{BytesStart, Event};
use rawshift_image::formats::{StandardFormat, read_standard_image_metadata};

use crate::media::guarded;
use crate::sidecar::{MAX_CAPTION_BYTES, normalize_label};

/// The largest XMP packet that is parsed. One in a JPEG segment is below 64 KiB.
const MAX_PACKET_BYTES: usize = 1 << 20;

/// How deep the elements of a packet may nest. The fields read here are six deep, and the parser
/// recurses once for each level.
const MAX_PACKET_DEPTH: usize = 64;

/// The most attributes an element of a packet may have. The parser compares each with all before
/// it. A photo editor writes its settings as a few hundred.
const MAX_ATTRIBUTES: usize = 1024;

/// The tag of a TIFF, and of the RAW formats made of one, that holds the XMP packet.
const XMP_TAG: Tag = Tag(Context::Tiff, 700);

/// What every XMP packet has near its start, in whatever container it is.
const PACKET_MARKS: [&[u8]; 2] = [b"W5M0MpCehiHzreSzNTczkc9d", b"<x:xmpmeta"];

/// The caption, keywords and rating a file carries, as the sidecar can hold them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddedText {
    /// The caption: the XMP description, else the EXIF `ImageDescription`.
    pub caption: Option<String>,
    /// The keywords, each a valid label and there once.
    pub keywords: Vec<String>,
    /// The rating, 0 to 5.
    pub rating: Option<u8>,
    /// What the file has of these and the sidecar will not.
    pub left_out: Vec<LeftOut>,
}

/// Something a file carries that was not taken from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOut {
    /// The end of a caption that is longer than the sidecar holds.
    CaptionEnd,
    /// A caption that is not text.
    Caption,
    /// A keyword that is longer than a label.
    Keyword,
    /// A rating that is not one of 0 to 5, such as the -1 that marks a reject.
    Rating,
    /// An XMP packet that could not be read, or that is in a format it is not read from.
    Xmp,
}

impl LeftOut {
    /// The name it is reported under.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CaptionEnd => "caption_end",
            Self::Caption => "caption",
            Self::Keyword => "keyword",
            Self::Rating => "rating",
            Self::Xmp => "xmp",
        }
    }
}

/// Read the text of the file `bytes`, whose EXIF is `exif`.
pub(super) fn embedded_text(bytes: &[u8], exif: Option<&Exif>) -> EmbeddedText {
    let mut found = EmbeddedText::default();
    match packet(bytes, exif) {
        Packet::Of(packet) => match parse(&packet) {
            Some(meta) => read_xmp(&meta, &mut found),
            None => found.left_out.push(LeftOut::Xmp),
        },
        Packet::Unread => found.left_out.push(LeftOut::Xmp),
        Packet::None => {}
    }
    if found.caption.is_none()
        && let Some(raw) = exif.and_then(image_description)
    {
        match std::str::from_utf8(raw) {
            Ok(text) => take_caption(text, &mut found),
            Err(_) => found.left_out.push(LeftOut::Caption),
        }
    }
    if found != EmbeddedText::default() {
        // Sizes and counts only: the text is the user's.
        tracing::debug!(
            caption_bytes = found.caption.as_ref().map_or(0, String::len),
            keywords = found.keywords.len(),
            rating = ?found.rating,
            left_out = ?found.left_out,
            "exif: text of the file read"
        );
    }
    found
}

/// The XMP packet of a file.
enum Packet {
    None,
    /// There is one, in a format it is not read from.
    Unread,
    Of(Vec<u8>),
}

fn packet(bytes: &[u8], exif: Option<&Exif>) -> Packet {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        let read = guarded("jpeg metadata", || {
            Ok(read_standard_image_metadata(bytes, StandardFormat::Jpeg).xmp)
        });
        return match read {
            Ok(Some(packet)) => Packet::Of(packet),
            Ok(None) => Packet::None,
            Err(_) => Packet::Unread,
        };
    }
    let tagged = exif.and_then(|exif| exif.get_field(XMP_TAG, In::PRIMARY));
    match tagged.map(|field| &field.value) {
        Some(Value::Byte(packet) | Value::Undefined(packet, _)) => Packet::Of(packet.clone()),
        Some(_) => Packet::Unread,
        None if PACKET_MARKS.iter().any(|mark| holds(bytes, mark)) => Packet::Unread,
        None => Packet::None,
    }
}

fn holds(bytes: &[u8], wanted: &[u8]) -> bool {
    bytes.windows(wanted.len()).any(|at| at == wanted)
}

/// The properties of `packet`, or `None` when it is refused.
fn parse(packet: &[u8]) -> Option<XmpMeta> {
    if packet.len() > MAX_PACKET_BYTES {
        tracing::debug!(size = packet.len(), "exif: XMP packet too large; left out");
        return None;
    }
    let read = XmpPacket::scan(packet).map(|packet| {
        // Asked before the parser runs, which a hostile packet would hold up or crash.
        is_bounded(&packet.body).then(|| packet.parse())
    });
    match read {
        Ok(Some(Ok(meta))) => Some(meta),
        Ok(None) => {
            tracing::debug!("exif: XMP packet malformed or over a bound; left out");
            None
        }
        Ok(Some(Err(error))) | Err(error) => {
            tracing::debug!(%error, "exif: XMP packet does not parse; left out");
            None
        }
    }
}

/// Whether no element of `xml` is nested deeper than [`MAX_PACKET_DEPTH`] or has more than
/// [`MAX_ATTRIBUTES`]. It is read by the tokenizer the parser itself uses, so the two cannot differ
/// on what an element is.
fn is_bounded(xml: &str) -> bool {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut depth = 0_usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                depth += 1;
                if has_too_many(&element) {
                    return false;
                }
            }
            Ok(Event::Empty(element)) if has_too_many(&element) => return false,
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Eof) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        if depth > MAX_PACKET_DEPTH {
            return false;
        }
    }
}

fn has_too_many(element: &BytesStart<'_>) -> bool {
    let mut attributes = element.attributes();
    let attributes = attributes.with_checks(false);
    attributes.take(MAX_ATTRIBUTES + 1).count() > MAX_ATTRIBUTES
}

fn read_xmp(meta: &XmpMeta, found: &mut EmbeddedText) {
    let dublin_core = WellKnownNs::DublinCore.uri();
    if let Some(text) = meta.get(dublin_core, "description").and_then(|property| {
        let XmpValue::Array(texts) = &property.value else {
            return property.text();
        };
        let default = texts.items().iter().find(|item| {
            let lang = item.lang();
            lang.is_some_and(|lang| lang.eq_ignore_ascii_case("x-default"))
        });
        default.and_then(XmpItem::text).or(texts.texts().next())
    }) {
        take_caption(text, found);
    }
    if let Some(property) = meta.get(dublin_core, "subject") {
        match &property.value {
            XmpValue::Array(keywords) => take_keywords(keywords, found),
            _ => property
                .text()
                .into_iter()
                .for_each(|keyword| take_keyword(keyword, found)),
        }
    }
    if let Some(property) = meta.get(WellKnownNs::Xmp.uri(), "Rating") {
        let text = property.text().unwrap_or_default().trim();
        match text.parse::<f32>() {
            Ok(stars) if [0.0, 1.0, 2.0, 3.0, 4.0, 5.0].contains(&stars) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "one of the six values above"
                )]
                let stars = stars as u8;
                found.rating = Some(stars);
            }
            _ if text.is_empty() => {}
            _ => found.left_out.push(LeftOut::Rating),
        }
    }
}

fn take_keywords(keywords: &XmpArray, found: &mut EmbeddedText) {
    for item in keywords.items() {
        match item.text() {
            Some(keyword) => take_keyword(keyword, found),
            None => found.left_out.push(LeftOut::Keyword),
        }
    }
}

fn take_keyword(keyword: &str, found: &mut EmbeddedText) {
    match normalize_label(keyword) {
        Ok(label) if !found.keywords.contains(&label) => found.keywords.push(label),
        Ok(_) => {}
        // Nothing is lost with a blank one.
        Err(_) if keyword.trim().is_empty() => {}
        Err(_) => found.left_out.push(LeftOut::Keyword),
    }
}

/// Take `text` as the caption, unless it is blank, up to the bound.
fn take_caption(text: &str, found: &mut EmbeddedText) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let kept = &text[..text.floor_char_boundary(MAX_CAPTION_BYTES)];
    if kept.len() < text.len() {
        found.left_out.push(LeftOut::CaptionEnd);
    }
    found.caption = Some(kept.to_owned());
}

/// The bytes of the EXIF `ImageDescription`, up to the first NUL.
fn image_description(exif: &Exif) -> Option<&[u8]> {
    match &exif.get_field(Tag::ImageDescription, In::PRIMARY)?.value {
        Value::Ascii(parts) => parts.first()?.split(|byte| *byte == 0).next(),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
