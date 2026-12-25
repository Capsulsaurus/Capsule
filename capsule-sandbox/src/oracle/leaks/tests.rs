use std::io::Write as _;

use super::*;

const SECRET: &str = "zqplantedcaptionwords";

fn found_in(content: &[u8]) -> Vec<Leak> {
    let search = Search::new(&[("a caption".to_owned(), SECRET.as_bytes().to_vec())]).unwrap();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(content).unwrap();
    let mut found = BTreeSet::new();
    let read = search.file(file.path(), "a disk", &mut found).unwrap();
    assert!(read <= content.len() as u64 + 4096);
    found.into_iter().collect()
}

#[test]
fn nothing_is_found_where_nothing_was_planted() {
    assert_eq!(found_in(&vec![b'z'; 9 << 20]), []);
}

#[test]
fn a_secret_is_found_in_every_encoding_and_at_every_offset() {
    let standard = base64::engine::general_purpose::STANDARD;
    let url = base64::engine::general_purpose::URL_SAFE;
    for shift in 0..6 {
        let text = [&vec![b'#'; shift][..], SECRET.as_bytes(), b"###"].concat();
        let forms = [
            text.clone(),
            hex::encode(&text).into_bytes(),
            hex::encode_upper(&text).into_bytes(),
            standard.encode(&text).into_bytes(),
            url.encode(&text).into_bytes(),
        ];
        for form in forms {
            assert!(!found_in(&form).is_empty(), "shift {shift}: {form:?}");
        }
    }
    let wide: Vec<u8> = SECRET.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(!found_in(&wide).is_empty());
}

#[test]
fn a_secret_across_two_reads_is_found_once_at_its_place() {
    for before in [(4 << 20) - 5, (8 << 20) - 1] {
        let mut content = vec![b'.'; before];
        content.extend_from_slice(SECRET.as_bytes());
        content.extend_from_slice(&[b'.'; 100]);
        let found = found_in(&content);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].at, before as u64);
    }
}

#[test]
fn a_report_names_the_secret_and_never_quotes_it() {
    let found = found_in(SECRET.as_bytes());
    assert!(!format!("{found:?}").contains(SECRET));
}

#[test]
fn a_piece_is_never_a_run_of_one_byte() {
    assert!(pieces(&vec![0; 10_000]).is_empty());
    let varied: Vec<u8> = (0..10_000u32).map(|n| (n * 7 % 251) as u8).collect();
    assert_eq!(pieces(&varied).len(), 3);
}
