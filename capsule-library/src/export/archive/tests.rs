use std::io::Cursor;

use super::*;

fn meta(path: &str, size: usize) -> Meta<'_> {
    Meta {
        path,
        size: size as u64,
        modified: Some("2024-06-01T10:00:01Z".parse().unwrap()),
        local: Some("2024-06-01T19:00:01".parse().unwrap()),
        is_text: false,
    }
}

fn written(mut archive: Archive<Vec<u8>>, files: &[(String, Vec<u8>)]) -> Vec<u8> {
    for (path, bytes) in files {
        archive
            .append(meta(path, bytes.len()), &mut bytes.as_slice())
            .unwrap();
    }
    archive.finish().unwrap()
}

#[test]
fn a_zip_streams_its_entries_and_keeps_both_times() {
    let files = [("Été/a.jpg".to_owned(), vec![7; 3000])];
    let bytes = written(Archive::zip(Vec::new()), &files);
    // Bit 3: the size and the checksum follow the bytes. Bit 11: the name is UTF-8.
    assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]) & 0x808, 0x808);
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut entry = zip.by_index(0).unwrap();
    assert_eq!(entry.name().unwrap(), "Été/a.jpg");
    assert_eq!(entry.compression(), CompressionMethod::Stored);
    assert_eq!(entry.unix_mode().map(|mode| mode & 0o7777), Some(0o644));
    let local = entry.last_modified().unwrap();
    assert_eq!((local.hour(), local.second()), (19, 0));
    let stamp = entry.extra_data_fields().find_map(|field| match field {
        zip::ExtraField::ExtendedTimestamp(times) => times.mod_time(),
        _ => None,
    });
    assert_eq!(stamp, Some(1_717_236_001));
    let mut back = Vec::new();
    entry.read_to_end(&mut back).unwrap();
    assert_eq!(back, files[0].1);
}

#[test]
fn a_zip_of_more_entries_than_the_old_field_holds_is_read_back() {
    let mut archive = Archive::zip(Vec::new());
    for n in 0..65_540 {
        let path = format!("{n}.txt");
        archive.append(meta(&path, 1), &mut &b"x"[..]).unwrap();
    }
    let zip = zip::ZipArchive::new(Cursor::new(archive.finish().unwrap())).unwrap();
    assert_eq!(zip.len(), 65_540);
}

/// Writes 8 GiB, reads it back and hands it to the tools on this machine.
#[test]
#[ignore = "writes 8 GiB"]
fn archives_past_four_gigabytes_open_in_other_tools() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("large.zip");
    let mut archive = Archive::zip(std::io::BufWriter::new(
        std::fs::File::create(&path).unwrap(),
    ));
    // The all-ones value itself, one that needs the larger field, and an offset past both.
    for (name, size) in [
        ("ones", u64::from(u32::MAX)),
        ("more", u64::from(u32::MAX) + 1),
        ("last", 3),
    ] {
        let meta = Meta {
            size,
            ..meta(name, 0)
        };
        archive.append(meta, &mut io::repeat(0).take(size)).unwrap();
    }
    archive.finish().unwrap().flush().unwrap();
    let run = |program: &str, args: &[&str]| {
        let done = std::process::Command::new(program)
            .args(args)
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .status();
        assert!(done.unwrap().success(), "{program}");
    };
    run("unzip", &["-tq"]);
    run("7z", &["t"]);
    run("python3", &["-I", "-m", "zipfile", "-t"]);
}

#[test]
fn a_tar_keeps_long_names_and_old_dates() {
    let long = format!("{}/日本.jpg", "a".repeat(220));
    let files = [
        ("b.jpg".to_owned(), vec![1; 512]),
        (long.clone(), vec![2; 513]),
        ("empty".to_owned(), Vec::new()),
    ];
    let mut archive = Archive::tar(Vec::new());
    for (path, bytes) in &files {
        let meta = Meta {
            modified: Some("1969-07-20T20:17:40Z".parse().unwrap()),
            ..meta(path, bytes.len())
        };
        archive.append(meta, &mut bytes.as_slice()).unwrap();
    }
    let bytes = archive.finish().unwrap();
    assert_eq!(bytes.len() % 512, 0);
    let mut read = tar::Archive::new(bytes.as_slice());
    let mut found = Vec::new();
    for entry in read.entries().unwrap() {
        let mut entry = entry.unwrap();
        let mtime = entry
            .pax_extensions()
            .unwrap()
            .unwrap()
            .map(Result::unwrap)
            .find(|field| field.key() == Ok("mtime"))
            .map(|field| field.value().unwrap().to_owned());
        assert_eq!(mtime.as_deref(), Some("-14182940"));
        assert_eq!(entry.header().mode().unwrap(), 0o644);
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        found.push((entry.path().unwrap().to_str().unwrap().to_owned(), bytes));
    }
    assert_eq!(found, files);
}

#[test]
fn a_tar_refuses_a_file_that_changed_size() {
    let mut archive = Archive::tar(Vec::new());
    assert!(archive.append(meta("a", 5), &mut &b"four"[..]).is_err());
}

#[test]
fn a_record_counts_its_own_digits() {
    for value in ["x", &"x".repeat(90), &"x".repeat(989), &"x".repeat(990)] {
        let record = record("k", value);
        let text = String::from_utf8(record.clone()).unwrap();
        let (length, _) = text.split_once(' ').unwrap();
        assert_eq!(length.parse::<usize>().unwrap(), record.len());
    }
}
