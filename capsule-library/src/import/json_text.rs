//! JSON as other programs write it: with a byte order mark, or in UTF-16.

use std::io::{self, Read};

/// `bytes` as UTF-8 without a byte order mark. UTF-16 is known by its mark, or by the zero byte beside
/// the first sign, which is one of ASCII in every JSON text.
pub(crate) fn as_utf8(bytes: Vec<u8>) -> Vec<u8> {
    let (units, from): (fn([u8; 2]) -> u16, usize) = match bytes.as_slice() {
        [0xEF, 0xBB, 0xBF, rest @ ..] => return rest.to_vec(),
        [0xFF, 0xFE, ..] => (u16::from_le_bytes, 2),
        [0xFE, 0xFF, ..] => (u16::from_be_bytes, 2),
        [first, 0, ..] if *first != 0 => (u16::from_le_bytes, 0),
        [0, second, ..] if *second != 0 => (u16::from_be_bytes, 0),
        _ => return bytes,
    };
    let (pairs, _) = bytes[from..].as_chunks::<2>();
    let units = pairs.iter().map(|pair| units(*pair));
    let signs = char::decode_utf16(units).map(|sign| sign.unwrap_or(char::REPLACEMENT_CHARACTER));
    signs.collect::<String>().into_bytes()
}

/// Whether the JSON text from `reader` has the key `key`, which is ASCII, at any depth. It is read as a
/// stream, and need not be whole. Text inside a string is not taken for a key, because its quotes are
/// escaped. UTF-16 is read as well, since it only puts a zero byte beside each sign.
pub(crate) fn has_key(mut reader: impl Read, key: &str) -> io::Result<bool> {
    let quoted = format!("\"{key}\"").into_bytes();
    let mut buffer = vec![0; 64 * 1024];
    // How much of the quoted key was just read. All of it: only a colon is missing.
    let mut matched = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        for byte in buffer[..read].iter().copied().filter(|byte| *byte != 0) {
            if matched == quoted.len() {
                match byte {
                    b':' => return Ok(true),
                    b' ' | b'\t' | b'\r' | b'\n' => continue,
                    _ => matched = 0,
                }
            }
            // The quote is only at the ends of what is looked for, so nothing else can start it anew.
            matched = if quoted[matched] == byte {
                matched + 1
            } else {
                usize::from(byte == b'"')
            };
        }
    }
}

#[cfg(test)]
mod tests;
