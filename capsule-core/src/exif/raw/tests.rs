use std::io::Cursor;

use exif::In;
use jiff::civil::{DateTime, date};

use super::fixtures::{boxed, ciff_block, cr3, cr3_of, crw, crw_of, raf, raf_of, segment};
use super::*;
use crate::domain::GpsDatum;
use crate::exif::{ExifExtract, LeftOut, extract_exif_from_bytes};

fn taken() -> DateTime {
    date(2021, 6, 5).at(14, 3, 2, 0)
}

fn model(extract: &ExifExtract) -> Option<&str> {
    extract
        .camera_id
        .as_ref()
        .map(|camera| camera.model.as_str())
}

/// Everything the record of a CR3 and of a RAF states, but for the size of the picture.
fn assert_whole(extract: &ExifExtract, make: &str) {
    assert_eq!(extract.date_time_original, Some(taken()));
    assert_eq!(extract.offset_time_original.as_deref(), Some("+02:00"));
    let settings = extract.capture_settings.as_ref().unwrap();
    assert_eq!(settings.camera_make.as_deref(), Some(make));
    assert_eq!(settings.lens_model.as_deref(), Some("35mm F2"));
    assert_eq!(settings.f_number, Some([28, 10]));
    assert_eq!(settings.iso, Some(400));
    assert_eq!(extract.embedded.caption.as_deref(), Some("A lake"));
    let gps = extract.gps.as_ref().unwrap();
    assert_eq!((gps.lat, gps.lon, gps.datum), (48.5, 2.25, GpsDatum::Wgs84));
}

#[test]
fn a_cr3_gives_the_fields_of_its_three_records() {
    let extract = extract_exif_from_bytes(&cr3(taken()));
    assert_whole(&extract, "Canon");
    assert_eq!(model(&extract), Some("Canon EOS R6"));
    assert_eq!((extract.width, extract.height), (Some(1920), Some(1280)));
}

#[test]
fn a_raf_gives_the_fields_of_its_preview_but_not_the_size_of_it() {
    let extract = extract_exif_from_bytes(&raf(taken()));
    assert_whole(&extract, "FUJIFILM");
    assert_eq!(model(&extract), Some("X-T4"));
    assert_eq!((extract.width, extract.height), (None, None));
}

#[test]
fn a_crw_gives_the_time_its_clock_showed_and_its_camera() {
    let extract = extract_exif_from_bytes(&crw(taken()));
    assert_eq!(extract.date_time_original, Some(taken()));
    assert_eq!(extract.offset_time_original, None);
    assert_eq!(model(&extract), Some("Canon EOS 10D"));
    let settings = extract.capture_settings.unwrap();
    assert_eq!(settings.camera_make.as_deref(), Some("Canon"));
}

#[test]
fn a_crw_whose_clock_was_never_set_has_no_date() {
    let extract = extract_exif_from_bytes(&crw(date(1970, 1, 1).at(0, 0, 0, 0)));
    assert_eq!(extract.date_time_original, None);
    assert_eq!(model(&extract), Some("Canon EOS 10D"));
}

#[test]
fn a_damaged_record_of_a_cr3_costs_no_other() {
    let whole = cr3(taken());
    let at = whole.windows(4).position(|kind| kind == b"CMT4").unwrap();
    let mut damaged = whole;
    damaged[at + 4..at + 8].fill(0xff);
    let extract = extract_exif_from_bytes(&damaged);
    assert_eq!(extract.gps, None);
    assert_eq!(extract.date_time_original, Some(taken()));
    assert_eq!(model(&extract), Some("Canon EOS R6"));
}

#[test]
fn an_xmp_packet_in_one_of_the_three_is_named() {
    for file in [cr3(taken()), crw(taken()), raf(taken())] {
        assert_eq!(extract_exif_from_bytes(&file).embedded.left_out, []);
        // A program may write the packet anywhere, and none is looked for in its place.
        let mut tagged = [&file[..], b"<x:xmpmeta/>"].concat();
        if file.starts_with(b"II") {
            // A CIFF file is read from its end, so that stays.
            tagged.extend(&file[file.len() - 4..]);
        }
        let left_out = extract_exif_from_bytes(&tagged).embedded.left_out;
        assert_eq!(left_out, [LeftOut::Xmp]);
    }
}

/// A file cut anywhere, and one with any byte changed, is read to an end without a panic.
#[test]
fn a_damaged_file_is_read_without_a_panic() {
    for file in [cr3(taken()), crw(taken()), raf(taken())] {
        for end in 0..file.len() {
            let _ = extract_exif_from_bytes(&file[..end]);
        }
        for at in 0..file.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut damaged = file.clone();
                damaged[at] = value;
                let _ = extract_exif_from_bytes(&damaged);
            }
        }
    }
}

/// A TIFF with one field, `Model`.
const R6: &[u8] = b"II*\0\x08\0\0\0\x01\0\x10\x01\x02\0\x03\0\0\0R6\0\0\0\0\0\0";

#[test]
fn a_record_over_the_bound_is_left_out() {
    let main = |padding: usize| {
        // Nothing points at the bytes that are added.
        let mut stream = R6.to_vec();
        stream.resize(padding, 0);
        extract_exif_from_bytes(&cr3_of(&boxed(b"CMT1", &stream)))
    };
    let bound = usize::try_from(MAX_RECORD_BYTES).unwrap();
    assert_eq!(model(&main(bound)), Some("R6"));
    assert_eq!(model(&main(bound + 1)), None);
}

#[test]
fn a_box_past_the_bound_is_not_looked_for() {
    let after = |fillers: usize| {
        // The fixture puts one box of its own before these.
        let mut boxes = boxed(b"free", &[]).repeat(fillers - 1);
        boxes.extend(boxed(b"CMT1", R6));
        extract_exif_from_bytes(&cr3_of(&boxes))
    };
    assert_eq!(model(&after(255)), Some("R6"));
    assert_eq!(model(&after(256)), None);
}

#[test]
fn a_preview_is_read_only_up_to_the_bound() {
    let exif = segment(0xe1, &[b"Exif\0\0", R6].concat());
    let ending_at = |end: usize| {
        // Segments of 32 KiB, and one for the rest, put the end of the EXIF at `end`.
        let mut padding = end - 2 - exif.len();
        let mut segments = Vec::new();
        while padding > 0 {
            let size = if padding > 40_000 { 32_768 } else { padding };
            segments.extend(segment(0xe2, &vec![0; size - 4]));
            padding -= size;
        }
        segments.extend(&exif);
        extract_exif_from_bytes(&raf_of(&segments))
    };
    assert_eq!(model(&ending_at(256 << 10)), Some("R6"));
    assert_eq!(model(&ending_at((256 << 10) + 1)), None);
}

#[test]
fn the_names_in_a_crw_are_read_only_up_to_the_bound() {
    // The model follows a make of `len` bytes and its NUL.
    let after = |len: usize| {
        let names = [&vec![b'C'; len][..], b"\0R6\0"].concat();
        let root = ciff_block(&[(crw::MAKE_AND_MODEL, names)]);
        extract_exif_from_bytes(&crw_of(&root))
    };
    assert_eq!(model(&after(253)), Some("R6"));
    assert_eq!(model(&after(254)), Some("R"));
}

/// Blocks that all hold each other's bytes would be walked for a time that has no end in practice.
#[test]
fn a_crw_is_walked_only_so_far() {
    let names = b"Canon\0Canon EOS 10D\0".to_vec();
    let empty = (0x2805, Vec::new());
    let of = |fillers: usize| {
        let mut entries = vec![empty.clone(); fillers];
        entries.push((crw::MAKE_AND_MODEL, names.clone()));
        extract_exif_from_bytes(&crw_of(&ciff_block(&entries)))
    };
    assert_eq!(model(&of(4095)), Some("Canon EOS 10D"));
    assert_eq!(model(&of(4096)), None);
}

#[test]
fn the_record_of_a_jpeg_is_read_as_before() {
    let raf = raf(taken());
    let preview = &raf[160..];
    let Some(Record::Whole(exif)) = Record::read(&mut Cursor::new(preview)) else {
        panic!("a JPEG has one record");
    };
    assert!(exif.get_field(Tag::PixelXDimension, In::PRIMARY).is_some());
    assert_eq!(extract_exif_from_bytes(preview).width, Some(1920));
}
