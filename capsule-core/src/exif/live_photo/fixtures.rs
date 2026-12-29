//! The files of an iPhone's Live Photo, as far as their metadata goes. They hold no picture, and
//! the clip has no track.

fn len_u32(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.len()).expect("a fixture is small")
}

fn boxed(kind: &[u8; 4], payload: &[&[u8]]) -> Vec<u8> {
    let payload = payload.concat();
    let size = len_u32(&payload) + 8;
    [&size.to_be_bytes()[..], kind, &payload].concat()
}

/// The EXIF data of an iPhone photo: the identifier is the entry `0x0011` of Apple's `MakerNote`.
fn apple_exif(identifier: &str) -> Vec<u8> {
    let note = [
        &b"Apple iOS\0\0\x01MM\0\x01\0\x11\0\x02"[..],
        &(len_u32(identifier.as_bytes()) + 1).to_be_bytes(),
        b"\0\0\0\x20\0\0\0\0",
        identifier.as_bytes(),
        b"\0",
    ]
    .concat();
    [
        &b"MM\0\x2a\0\0\0\x08"[..],
        // One entry, the pointer to the Exif directory that follows.
        b"\0\x01\x87\x69\0\x04\0\0\0\x01\0\0\0\x1a\0\0\0\0",
        // One entry, the `MakerNote`, whose bytes follow.
        b"\0\x01\x92\x7c\0\x07",
        &len_u32(&note).to_be_bytes(),
        b"\0\0\0\x2c\0\0\0\0",
        &note,
    ]
    .concat()
}

/// An iPhone's JPEG with `identifier`.
#[must_use]
pub fn iphone_jpeg(identifier: &str) -> Vec<u8> {
    let segment = [b"Exif\0\0", &apple_exif(identifier)[..]].concat();
    let len = u16::try_from(segment.len() + 2).expect("a fixture is small");
    [
        &b"\xff\xd8\xff\xe1"[..],
        &len.to_be_bytes(),
        &segment,
        b"\xff\xd9",
    ]
    .concat()
}

/// An iPhone's HEIC with `identifier`: its `Exif` item stands in the media data.
#[must_use]
pub fn iphone_heic(identifier: &str) -> Vec<u8> {
    let file_type = boxed(b"ftyp", &[b"heic\0\0\0\0mif1heic"]);
    let exif = [b"\0\0\0\x06Exif\0\0", &apple_exif(identifier)[..]].concat();
    let meta = |exif_at: u32| {
        let entry = boxed(b"infe", &[b"\x02\0\0\0\0\x01\0\0Exif\0"]);
        boxed(
            b"meta",
            &[
                &[0; 4],
                &boxed(b"hdlr", &[&[0; 8], b"pict", &[0; 13]]),
                &boxed(b"iinf", &[b"\0\0\0\0\0\x01", &entry]),
                &boxed(
                    b"iloc",
                    &[
                        b"\x01\0\0\0\x44\0\0\x01\0\x01\0\0\0\0\0\x01",
                        &exif_at.to_be_bytes(),
                        &len_u32(&exif).to_be_bytes(),
                    ],
                ),
            ],
        )
    };
    let exif_at = len_u32(&file_type) + len_u32(&meta(0)) + 8;
    [file_type, meta(exif_at), boxed(b"mdat", &[&exif])].concat()
}

/// The `moov` of an iPhone's clip: `keys` names the entries, and `ilst` holds their values.
fn iphone_moov(identifier: &str) -> Vec<u8> {
    let pairs = [
        ("com.apple.quicktime.make", "Apple"),
        ("com.apple.quicktime.content.identifier", identifier),
        (
            "com.apple.quicktime.creationdate",
            "2023-07-14T21:03:11+0200",
        ),
    ];
    let (mut keys, mut items) = (Vec::new(), Vec::new());
    for (number, (key, value)) in (1_u32..).zip(pairs) {
        keys.extend(boxed(b"mdta", &[key.as_bytes()]));
        let data = boxed(b"data", &[b"\0\0\0\x01\0\0\0\0", value.as_bytes()]);
        items.extend(boxed(&number.to_be_bytes(), &[&data]));
    }
    let mut header = vec![0; 100];
    header[14..16].copy_from_slice(&600_u16.to_be_bytes());
    boxed(
        b"moov",
        &[
            &boxed(b"mvhd", &[&header]),
            &boxed(
                b"meta",
                &[
                    &boxed(b"hdlr", &[&[0; 8], b"mdta", &[0; 13]]),
                    &boxed(b"keys", &[b"\0\0\0\0\0\0\0\x03", &keys]),
                    &boxed(b"ilst", &[&items]),
                ],
            ),
        ],
    )
}

/// An iPhone's clip with `identifier`. Its metadata stands after its media data.
#[must_use]
pub fn iphone_mov(identifier: &str) -> Vec<u8> {
    [
        boxed(b"ftyp", &[b"qt  \0\0\0\0qt  "]),
        boxed(b"mdat", &[&[0; 64]]),
        iphone_moov(identifier),
    ]
    .concat()
}
