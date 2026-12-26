use std::io::Cursor;

use exif::Field;
use exif::experimental::Writer;

use super::*;
use crate::exif::extract_exif_from_bytes;

/// A packet whose description has `attributes` and `properties`.
fn xmp(attributes: &str, properties: &str) -> Vec<u8> {
    format!(
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" {attributes}>{properties}</rdf:Description>
</rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#
    )
    .into_bytes()
}

fn description(text: &str) -> String {
    format!(
        r#"<dc:description><rdf:Alt><rdf:li xml:lang="x-default">{text}</rdf:li></rdf:Alt></dc:description>"#
    )
}

fn subject(keywords: &[&str]) -> String {
    let items: String = keywords
        .iter()
        .map(|keyword| format!("<rdf:li>{keyword}</rdf:li>"))
        .collect();
    format!("<dc:subject><rdf:Bag>{items}</rdf:Bag></dc:subject>")
}

/// A TIFF stream with these fields, which is a file and what a JPEG's EXIF segment holds.
fn tiff(fields: Vec<(Tag, Value)>) -> Vec<u8> {
    let fields: Vec<Field> = fields
        .into_iter()
        .map(|(tag, value)| Field {
            tag,
            ifd_num: In::PRIMARY,
            value,
        })
        .collect();
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out, false).unwrap();
    out.into_inner()
}

fn image_description(text: &[u8]) -> (Tag, Value) {
    (Tag::ImageDescription, Value::Ascii(vec![text.to_vec()]))
}

/// A JPEG of these APP1 segments and nothing else.
fn jpeg(segments: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    for segment in segments {
        out.extend([0xFF, 0xE1]);
        out.extend(u16::try_from(segment.len() + 2).unwrap().to_be_bytes());
        out.extend(segment);
    }
    out.extend([0xFF, 0xD9]);
    out
}

fn xmp_segment(packet: &[u8]) -> Vec<u8> {
    [b"http://ns.adobe.com/xap/1.0/\0", packet].concat()
}

fn exif_segment(tiff: &[u8]) -> Vec<u8> {
    [b"Exif\0\0", tiff].concat()
}

fn of_packet(packet: &[u8]) -> EmbeddedText {
    extract_exif_from_bytes(&jpeg(&[xmp_segment(packet)])).embedded
}

#[test]
fn each_field_is_read_from_a_jpeg_that_has_no_exif() {
    let properties = description("A lake") + &subject(&["water", " Alps ", "water", " "]);
    let found = of_packet(&xmp(r#"xmp:Rating="4""#, &properties));
    assert_eq!(
        found,
        EmbeddedText {
            caption: Some("A lake".into()),
            keywords: vec!["water".into(), "Alps".into()],
            rating: Some(4),
            left_out: vec![],
        }
    );
}

/// The XMP description is the caption, and the EXIF one only where there is no other.
#[test]
fn the_exif_description_stands_in_for_a_missing_one() {
    let exif = exif_segment(&tiff(vec![image_description(b"By EXIF\0")]));
    for (packet, caption) in [
        (Some(xmp("", &description("By XMP"))), "By XMP"),
        (Some(xmp("", &description("  "))), "By EXIF"),
        (None, "By EXIF"),
    ] {
        let mut segments = vec![exif.clone()];
        segments.extend(packet.map(|packet| xmp_segment(&packet)));
        let found = extract_exif_from_bytes(&jpeg(&segments)).embedded;
        assert_eq!(found.caption.as_deref(), Some(caption));
        assert_eq!(found.left_out, []);
    }
}

#[test]
fn the_default_language_is_the_caption_and_else_the_first() {
    let of = |items: &str| {
        let property = format!("<dc:description><rdf:Alt>{items}</rdf:Alt></dc:description>");
        of_packet(&xmp("", &property)).caption
    };
    let french = r#"<rdf:li xml:lang="fr">Un lac</rdf:li>"#;
    let default = r#"<rdf:li xml:lang="x-default">A lake</rdf:li>"#;
    assert_eq!(of(&format!("{french}{default}")).as_deref(), Some("A lake"));
    assert_eq!(of(french).as_deref(), Some("Un lac"));
}

#[test]
fn a_tiff_gives_the_packet_in_its_own_tag() {
    let packet = xmp("", &subject(&["film"]));
    let file = tiff(vec![(XMP_TAG, Value::Byte(packet))]);
    let found = extract_exif_from_bytes(&file).embedded;
    assert_eq!(found.keywords, ["film"]);
}

#[test]
fn a_rating_outside_the_scale_is_left_out_and_named() {
    for (text, rating) in [("0", Some(0)), ("5", Some(5)), ("3.0", Some(3)), ("", None)] {
        let found = of_packet(&xmp(&format!(r#"xmp:Rating="{text}""#), ""));
        assert_eq!((found.rating, found.left_out), (rating, vec![]), "{text}");
    }
    for text in ["-1", "6", "3.5", "NaN", "good"] {
        let found = of_packet(&xmp(&format!(r#"xmp:Rating="{text}""#), ""));
        assert_eq!(found.rating, None, "{text}");
        assert_eq!(found.left_out, [LeftOut::Rating], "{text}");
    }
}

#[test]
fn what_is_too_long_is_cut_or_left_out_and_named() {
    let long = "é".repeat(MAX_CAPTION_BYTES);
    let packet = xmp("", &(description(&long) + &subject(&[&long, "kept"])));
    let found = of_packet(&packet);
    assert_eq!(found.caption.unwrap(), "é".repeat(MAX_CAPTION_BYTES / 2));
    assert_eq!(found.keywords, ["kept"]);
    assert_eq!(found.left_out, [LeftOut::CaptionEnd, LeftOut::Keyword]);

    let exif = exif_segment(&tiff(vec![image_description(b"\xFF\xFE broken\0")]));
    let found = extract_exif_from_bytes(&jpeg(&[exif])).embedded;
    assert_eq!(
        (found.caption, found.left_out),
        (None, vec![LeftOut::Caption])
    );
}

/// Nesting that would exhaust the parser's stack, attributes that would hold it up, and a packet
/// that is no XML are refused. The rest of the file still counts.
#[test]
fn a_hostile_packet_is_left_out_and_named() {
    let deep = 9_000;
    let nested = format!("{}{}", "<a>".repeat(deep), "</a>".repeat(deep));
    let hidden = format!("<!-- <?xpacket ?>{nested}<?xpacket --><a/>");
    let wide: String = (0..=MAX_ATTRIBUTES).map(|n| format!(" a{n}=''")).collect();
    let exif = exif_segment(&tiff(vec![image_description(b"By EXIF\0")]));
    for packet in [
        nested,
        hidden,
        format!("<a{wide}/>"),
        "no packet".to_owned(),
        "<a><b></a>".to_owned(),
    ] {
        let file = jpeg(&[exif.clone(), xmp_segment(packet.as_bytes())]);
        let found = extract_exif_from_bytes(&file).embedded;
        assert_eq!(found.left_out, [LeftOut::Xmp]);
        assert_eq!(found.caption.as_deref(), Some("By EXIF"));
    }
    let large = tiff(vec![(
        XMP_TAG,
        Value::Byte(vec![b' '; MAX_PACKET_BYTES + 1]),
    )]);
    let found = extract_exif_from_bytes(&large).embedded;
    assert_eq!(found.left_out, [LeftOut::Xmp]);
}

/// The fields of the rule's closed list are neither taken nor named: here a title, a keyword
/// hierarchy, and the EXIF rating.
#[test]
fn fields_outside_the_mapping_are_neither_taken_nor_named() {
    let properties = r#"<dc:title><rdf:Alt><rdf:li xml:lang="x-default">Title</rdf:li></rdf:Alt></dc:title>
        <lr:hierarchicalSubject xmlns:lr="http://ns.adobe.com/lightroom/1.0/"><rdf:Bag><rdf:li>A|B</rdf:li></rdf:Bag></lr:hierarchicalSubject>"#;
    let rating = (Tag(Context::Tiff, 0x4746), Value::Short(vec![5]));
    let file = jpeg(&[
        exif_segment(&tiff(vec![rating])),
        xmp_segment(&xmp("", properties)),
    ]);
    let found = extract_exif_from_bytes(&file).embedded;
    assert_eq!(found, EmbeddedText::default());
}

/// A format the packet is not read from says so, and one without a packet says nothing.
#[test]
fn a_packet_in_another_format_is_named() {
    let png = b"\x89PNG\r\n\x1a\n".to_vec();
    let with = [png.clone(), xmp("", &subject(&["lost"]))].concat();
    let found = extract_exif_from_bytes(&with).embedded;
    assert_eq!(found.left_out, [LeftOut::Xmp]);
    assert_eq!(found.keywords, [""; 0]);
    assert_eq!(
        extract_exif_from_bytes(&png).embedded,
        EmbeddedText::default()
    );
}
