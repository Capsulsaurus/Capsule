//! Videos as far as their containers go: the headers and index of a real one, with no picture in the
//! frames.

/// How many frames each fixture has.
const FRAMES: u32 = 90;

fn len_u32(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.len()).expect("a fixture is small")
}

fn boxed(kind: &[u8; 4], payload: &[&[u8]]) -> Vec<u8> {
    let payload = payload.concat();
    let size = len_u32(&payload) + 8;
    [&size.to_be_bytes()[..], kind, &payload].concat()
}

/// Big-endian numbers, one after another.
fn numbers(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

/// The matrix of a header that neither turns nor scales.
const UPRIGHT: [u32; 9] = [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];

/// A QuickTime file with one video track of 90 frames, whose sample entry is `codec`. Every frame
/// lasts `frame_ticks` of the track's `timescale`, and the movie `duration_ms`.
///
/// Its `moov` stands after its media data, as a camera writes it.
#[must_use]
pub fn mov(codec: [u8; 4], timescale: u32, frame_ticks: u32, duration_ms: u32) -> Vec<u8> {
    movie(codec, timescale, frame_ticks, duration_ms, 0, None)
}

/// A [`mov`] whose header says it was made `made` seconds after 1904, and whose metadata has `local`
/// for Apple's local time of recording.
#[must_use]
pub fn mov_recorded(made: u32, local: Option<&str>) -> Vec<u8> {
    movie(*b"hvc1", 30_000, 1001, 3_003, made, local)
}

/// QuickTime metadata with one text, under Apple's key for the local time of recording.
fn creation_date(text: &str) -> Vec<u8> {
    let key = b"com.apple.quicktime.creationdate";
    let keys = [&numbers(&[0, 1, len_u32(key) + 8])[..], b"mdta", key].concat();
    // The item is named by the number of its key. The first number of its value says UTF-8.
    let value = boxed(b"data", &[&numbers(&[1, 0]), text.as_bytes()]);
    let handler = [&[0; 8][..], b"mdta", &[0; 13]].concat();
    boxed(
        b"meta",
        &[
            &boxed(b"hdlr", &[&handler]),
            &boxed(b"keys", &[&keys]),
            &boxed(b"ilst", &[&boxed(&[0, 0, 0, 1], &[&value])]),
        ],
    )
}

fn movie(
    codec: [u8; 4],
    timescale: u32,
    frame_ticks: u32,
    duration_ms: u32,
    made: u32,
    local: Option<&str>,
) -> Vec<u8> {
    let file_type = boxed(b"ftyp", &[b"qt  \0\0\0\0qt  "]);
    let media = boxed(b"mdat", &[&[0; FRAMES as usize]]);
    let first_frame = len_u32(&file_type) + 8;

    let movie_header = [
        numbers(&[0, made, 0, 1000, duration_ms, 0x1_0000, 0x0100_0000, 0, 0]),
        numbers(&UPRIGHT),
        numbers(&[0, 0, 0, 0, 0, 0, 2]),
    ]
    .concat();
    let track_header = [
        numbers(&[7, 0, 0, 1, 0, duration_ms, 0, 0, 0, 0]),
        numbers(&UPRIGHT),
        numbers(&[1920 << 16, 1080 << 16]),
    ]
    .concat();
    // 78 bytes of fields: the size of the picture is at 24, and the pixels' depth at 74.
    let mut entry = [0; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0x07, 0x80, 0x04, 0x38]);
    entry[74..78].copy_from_slice(&[0, 24, 0xff, 0xff]);

    // What a decoder needs, without parameter sets: these two entries are nothing without it.
    let decoder = match &codec {
        b"avc1" => boxed(b"avcC", &[&[1, 0x4d, 0, 0x28, 0xff, 0xe0, 0]]),
        b"hvc1" => {
            let mut fields = [0; 23];
            (fields[0], fields[21]) = (1, 0x0f);
            boxed(b"hvcC", &[&fields])
        }
        _ => Vec::new(),
    };

    let table = boxed(
        b"stbl",
        &[
            &boxed(
                b"stsd",
                &[&numbers(&[0, 1]), &boxed(&codec, &[&entry, &decoder])],
            ),
            &boxed(b"stts", &[&numbers(&[0, 1, FRAMES, frame_ticks])]),
            &boxed(b"stsc", &[&numbers(&[0, 1, 1, FRAMES, 1])]),
            &boxed(b"stsz", &[&numbers(&[0, 1, FRAMES])]),
            &boxed(b"stco", &[&numbers(&[0, 1, first_frame])]),
        ],
    );
    let references = boxed(
        b"dinf",
        &[&boxed(
            b"dref",
            &[&numbers(&[0, 1]), &boxed(b"url ", &[&numbers(&[1])])],
        )],
    );
    let information = boxed(
        b"minf",
        &[
            &boxed(b"vmhd", &[&numbers(&[1, 0, 0])]),
            &references,
            &table,
        ],
    );
    let track = boxed(
        b"trak",
        &[
            &boxed(b"tkhd", &[&track_header]),
            &boxed(
                b"mdia",
                &[
                    // The language is `und`.
                    &boxed(
                        b"mdhd",
                        &[&numbers(&[
                            0,
                            0,
                            0,
                            timescale,
                            FRAMES * frame_ticks,
                            0x55c4_0000,
                        ])],
                    ),
                    &boxed(b"hdlr", &[&[0; 8], b"vide", &[0; 13]]),
                    &information,
                ],
            ),
        ],
    );
    let metadata = local.map_or_else(Vec::new, creation_date);
    let movie = boxed(
        b"moov",
        &[&boxed(b"mvhd", &[&movie_header]), &track, &metadata],
    );
    [file_type, media, movie].concat()
}

/// An EBML element. Its size takes four bytes.
fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let size = len_u32(body) | 0x1000_0000;
    [id, &size.to_be_bytes(), body].concat()
}

/// A Matroska file with one video track of `codec_id`. Every frame lasts `frame_nanos`, unless the
/// file does not tell, and the whole `duration_ms`.
#[must_use]
pub fn mkv(codec_id: &str, frame_nanos: Option<u32>, duration_ms: f64) -> Vec<u8> {
    let header = element(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[
            element(&[0x42, 0x86], &[1]),
            element(&[0x42, 0xf7], &[1]),
            element(&[0x42, 0xf2], &[4]),
            element(&[0x42, 0xf3], &[8]),
            element(&[0x42, 0x82], b"matroska"),
            element(&[0x42, 0x87], &[4]),
            element(&[0x42, 0x85], &[2]),
        ]
        .concat(),
    );
    let info = element(
        &[0x15, 0x49, 0xa9, 0x66],
        &[
            // A tick is a millisecond.
            element(&[0x2a, 0xd7, 0xb1], &1_000_000_u32.to_be_bytes()),
            element(&[0x44, 0x89], &duration_ms.to_be_bytes()),
            element(&[0x4d, 0x80], b"fixture"),
            element(&[0x57, 0x41], b"fixture"),
        ]
        .concat(),
    );
    let picture = [
        element(&[0xb0], &1920_u16.to_be_bytes()),
        element(&[0xba], &1080_u16.to_be_bytes()),
    ]
    .concat();
    let track = [
        element(&[0xd7], &[1]),
        element(&[0x73, 0xc5], &[1]),
        element(&[0x83], &[1]),
        element(&[0x86], codec_id.as_bytes()),
        frame_nanos.map_or_else(Vec::new, |nanos| {
            element(&[0x23, 0xe3, 0x83], &nanos.to_be_bytes())
        }),
        element(&[0xe0], &picture),
    ]
    .concat();
    let tracks = element(&[0x16, 0x54, 0xae, 0x6b], &element(&[0xae], &track));
    // One keyframe of track 1 at the start.
    let cluster = element(
        &[0x1f, 0x43, 0xb6, 0x75],
        &[
            element(&[0xe7], &[0]),
            element(&[0xa3], &[0x81, 0, 0, 0x80, 0]),
        ]
        .concat(),
    );
    let segment = [info, tracks, cluster].concat();
    [header, element(&[0x18, 0x53, 0x80, 0x67], &segment)].concat()
}

/// A RIFF chunk, padded to an even size.
fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut chunk = [&id[..], &len_u32(body).to_le_bytes(), body].concat();
    chunk.resize(chunk.len().next_multiple_of(2), 0);
    chunk
}

fn list(kind: &[u8; 4], id: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    chunk(id, &[&kind[..], &children.concat()].concat())
}

fn little_endian(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// An AVI file with one video stream of 90 frames in `codec`, `rate` / `scale` of them per second.
#[must_use]
pub fn avi(codec: [u8; 4], rate: u32, scale: u32) -> Vec<u8> {
    riff(codec, rate, scale, None)
}

/// An [`avi`] with `recorded` for when it was, as a camera writes it beside the headers.
#[must_use]
pub fn avi_recorded(recorded: &str) -> Vec<u8> {
    riff(*b"MJPG", 25, 1, Some(recorded))
}

fn riff(codec: [u8; 4], rate: u32, scale: u32, recorded: Option<&str>) -> Vec<u8> {
    let micros = u64::from(scale) * 1_000_000 / u64::from(rate);
    let micros = u32::try_from(micros).expect("a frame is short");
    let main = little_endian(&[micros, 0, 0, 0x10, FRAMES, 0, 1, 0, 1920, 1080, 0, 0, 0, 0]);
    let stream = [
        &b"vids"[..],
        &codec,
        &little_endian(&[0, 0, 0, scale, rate, 0, FRAMES, 0, 0, 0, 0, 0]),
    ]
    .concat();
    let format = [
        little_endian(&[40, 1920, 1080, 0x18_0001]),
        codec.to_vec(),
        little_endian(&[0, 0, 0, 0, 0]),
    ]
    .concat();
    let mut headers = vec![
        chunk(b"avih", &main),
        list(
            b"strl",
            b"LIST",
            &[chunk(b"strh", &stream), chunk(b"strf", &format)],
        ),
    ];
    headers.extend(recorded.map(|text| chunk(b"IDIT", text.as_bytes())));
    let headers = list(b"hdrl", b"LIST", &headers);
    let frames: Vec<_> = (0..FRAMES).map(|_| chunk(b"00dc", &[0; 2])).collect();
    let index: Vec<_> = (0..FRAMES)
        .flat_map(|frame| {
            let place = little_endian(&[0x10, 4 + frame * 10, 2]);
            [&b"00dc"[..], &place].concat()
        })
        .collect();
    let movie = list(b"movi", b"LIST", &frames);
    list(b"AVI ", b"RIFF", &[headers, movie, chunk(b"idx1", &index)])
}
