use super::*;

const TEXT: &str = r#"{"title":"Zoë 🏔","photoTakenTime" : {}}"#;

fn utf16(text: &str, bytes: fn(u16) -> [u8; 2], mark: bool) -> Vec<u8> {
    let mark = mark.then_some(0xFEFF);
    let units = mark.into_iter().chain(text.encode_utf16());
    units.flat_map(bytes).collect()
}

/// Every way another program writes [`TEXT`].
fn writings() -> [Vec<u8>; 6] {
    [
        TEXT.as_bytes().to_vec(),
        [b"\xEF\xBB\xBF", TEXT.as_bytes()].concat(),
        utf16(TEXT, u16::to_le_bytes, true),
        utf16(TEXT, u16::to_be_bytes, true),
        utf16(TEXT, u16::to_le_bytes, false),
        utf16(TEXT, u16::to_be_bytes, false),
    ]
}

#[test]
fn a_text_is_the_same_however_it_is_written() {
    for written in writings() {
        assert!(has_key(written.as_slice(), "photoTakenTime").unwrap());
        assert_eq!(as_utf8(written), TEXT.as_bytes());
    }
    for short in [&b""[..], b"{", b"\xFF", b"\0\0\0\0"] {
        assert_eq!(as_utf8(short.to_vec()), short);
    }
}

/// Gives one byte at a time, so that every key is cut.
struct Slowly<'a>(&'a [u8]);

impl Read for Slowly<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(&mut buf[..1])
    }
}

#[test]
fn a_key_is_found_across_reads_and_a_text_about_it_is_none() {
    let is_there = |text: &str| has_key(Slowly(text.as_bytes()), "photoTakenTime").unwrap();
    assert!(is_there(r#"{"a":"","photoTakenTime":{}"#));
    assert!(is_there(r#"["photoTaken",{"photoTakenTime"  :1}]"#));
    for other in [
        r#"{"tags":["photoTakenTime"]}"#,
        r#"{"a":"\"photoTakenTime\": 1"}"#,
        r#"{"photoTakenTimes":1}"#,
        "photoTakenTime: 1",
        r#"{"photoTakenTime""#,
    ] {
        assert!(!is_there(other), "{other}");
    }
}
