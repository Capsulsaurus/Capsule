use std::io::Cursor;

use super::*;

const IDENTIFIER: &str = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";

fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = u32::try_from(payload.len() + 8).unwrap();
    [&size.to_be_bytes()[..], kind, payload].concat()
}

/// The key, and the identifier right after it.
fn metadata() -> Vec<u8> {
    [MARKER, b"\0", IDENTIFIER.as_bytes(), b"\0"].concat()
}

fn search(bytes: &[u8]) -> Search {
    read_content_identifier(&mut Cursor::new(bytes)).unwrap()
}

fn read(bytes: &[u8]) -> Option<String> {
    match search(bytes) {
        Search::Found(identifier) => Some(identifier),
        Search::Absent | Search::GaveUp => None,
    }
}

/// A file of `len` zero bytes with `parts` laid over them, which counts what is read of it.
struct Sparse {
    len: u64,
    parts: Vec<(u64, Vec<u8>)>,
    position: u64,
    bytes_read: u64,
}

impl Sparse {
    fn new(len: u64, parts: Vec<(u64, Vec<u8>)>) -> Self {
        Self {
            len,
            parts,
            position: 0,
            bytes_read: 0,
        }
    }
}

impl Read for Sparse {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = (buffer.len() as u64).min(self.len.saturating_sub(self.position)) as usize;
        for (offset, byte) in buffer[..len].iter_mut().enumerate() {
            let at = self.position + offset as u64;
            *byte = self
                .parts
                .iter()
                .find_map(|(start, part)| part.get(usize::try_from(at.checked_sub(*start)?).ok()?))
                .copied()
                .unwrap_or(0);
        }
        self.position += len as u64;
        self.bytes_read += len as u64;
        Ok(len)
    }
}

impl Seek for Sparse {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.position = match to {
            SeekFrom::Start(position) => position,
            SeekFrom::End(offset) => self.len.checked_add_signed(offset).unwrap(),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset).unwrap(),
        };
        Ok(self.position)
    }
}

#[test]
fn the_identifier_is_found_in_each_metadata_box_at_both_levels() {
    for kind in [b"meta", b"udta", b"uuid"] {
        let found = boxed(kind, &metadata());
        assert_eq!(read(&found).as_deref(), Some(IDENTIFIER));
        assert_eq!(read(&boxed(b"moov", &found)).as_deref(), Some(IDENTIFIER));
    }
}

/// Media data is skipped, not read, on both sides of `moov` and whatever `moov` holds first.
#[test]
fn metadata_after_terabytes_of_media_data_costs_a_few_hundred_bytes() {
    const MEDIA_LEN: u64 = 4 << 40;
    let media = [&1_u32.to_be_bytes()[..], b"mdat", &MEDIA_LEN.to_be_bytes()].concat();
    let track = boxed(b"trak", &[0; 10_000]);
    let moov = boxed(b"moov", &[track, boxed(b"meta", &metadata())].concat());
    let len = MEDIA_LEN + moov.len() as u64;
    let mut file = Sparse::new(len, vec![(0, media), (MEDIA_LEN, moov)]);

    let found = read_content_identifier(&mut file).unwrap();

    assert_eq!(found, Search::Found(IDENTIFIER.to_owned()));
    assert!(file.bytes_read < 300, "read {} bytes", file.bytes_read);
}

/// A metadata box that claims gigabytes is read up to the limit, and the walk goes on after it.
#[test]
fn an_oversized_metadata_box_is_read_up_to_the_limit() {
    const CLAIMED: u32 = 3 << 30;
    let oversized = [&CLAIMED.to_be_bytes()[..], b"meta"].concat();
    let next = boxed(b"meta", &metadata());
    let len = u64::from(CLAIMED) + next.len() as u64;
    let mut file = Sparse::new(len, vec![(0, oversized), (u64::from(CLAIMED), next)]);

    let found = read_content_identifier(&mut file).unwrap();

    assert_eq!(found, Search::Found(IDENTIFIER.to_owned()));
    assert!(
        file.bytes_read < METADATA_LIMIT + 300,
        "read {} bytes",
        file.bytes_read
    );
}

/// Half an identifier could match another file's half, so one the limit cuts is not taken.
#[test]
fn an_identifier_cut_by_the_limit_is_not_taken() {
    let limit = usize::try_from(METADATA_LIMIT).unwrap();
    let with_padding = |padding: usize| {
        let payload = [vec![0; padding], metadata(), vec![0; limit]].concat();
        read(&boxed(b"meta", &payload))
    };
    // The byte that ends the identifier is the last one read.
    let fits = limit - metadata().len();

    assert_eq!(with_padding(fits).as_deref(), Some(IDENTIFIER));
    assert_eq!(with_padding(fits + 10), None);
}

#[test]
fn a_box_that_runs_to_the_end_of_the_file_is_read() {
    let open_ended = [&0_u32.to_be_bytes()[..], b"meta", &metadata()].concat();
    assert_eq!(read(&open_ended).as_deref(), Some(IDENTIFIER));
}

/// QuickTime may end a container with four zero bytes, which are no box.
#[test]
fn the_walk_goes_on_after_a_moov_that_ends_in_no_box() {
    let moov = boxed(b"moov", &[0; 4]);
    let file = [moov, boxed(b"meta", &metadata())].concat();
    assert_eq!(read(&file).as_deref(), Some(IDENTIFIER));
}

#[test]
fn the_key_in_media_data_or_outside_a_container_is_not_read() {
    assert_eq!(read(&boxed(b"mdat", &metadata())), None);
    assert_eq!(read(&metadata()), None);
}

#[test]
fn malformed_headers_end_the_walk() {
    let short = [&7_u32.to_be_bytes()[..], b"free", &metadata()].concat();
    let short_64 = [&1_u32.to_be_bytes()[..], b"free", &15_u64.to_be_bytes()].concat();
    let no_64 = [&1_u32.to_be_bytes()[..], b"free"].concat();
    let past_u64 = [
        &boxed(b"free", b"")[..],
        &1_u32.to_be_bytes(),
        b"free",
        &u64::MAX.to_be_bytes(),
    ]
    .concat();
    for file in [&b""[..], b"\0\0\0", &short, &short_64, &no_64, &past_u64] {
        assert_eq!(search(file), Search::Absent, "{file:?}");
    }
}

#[test]
fn the_walk_stops_at_the_box_limit() {
    let with_boxes = |count: usize| {
        let mut file = boxed(b"free", b"").repeat(count);
        file.extend(boxed(b"meta", &metadata()));
        search(&file)
    };
    assert_eq!(
        with_boxes(BOX_LIMIT - 1),
        Search::Found(IDENTIFIER.to_owned())
    );
    assert_eq!(with_boxes(BOX_LIMIT), Search::GaveUp);
}

#[test]
fn a_file_that_cannot_be_opened_has_no_identifier() {
    let tmp = tempfile::TempDir::new().unwrap();
    assert_eq!(
        extract_content_identifier(&tmp.path().join("gone.mov")),
        None
    );
}
