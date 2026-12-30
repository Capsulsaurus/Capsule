//! Where the picture of a JPEG ends. A phone writes a video after it, which no decoder needs.

use std::io::{self, BufRead, Read};

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const TEM: u8 = 0x01;

fn is_restart(code: u8) -> bool {
    (0xD0..=0xD7).contains(&code)
}

/// The number of bytes up to the end of the picture of the JPEG `reader` is at the start of, its end
/// marker included. A decoder stops there too. `None` for a file whose segments do not lead there.
///
/// The picture is read through and not held.
///
/// # Errors
///
/// The file could not be read.
pub fn jpeg_picture_end(reader: &mut impl BufRead) -> io::Result<Option<u64>> {
    match end_of(&mut Counted { reader, at: 0 }) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        end => end,
    }
}

struct Counted<'a, R> {
    reader: &'a mut R,
    at: u64,
}

impl<R: BufRead> Counted<'_, R> {
    fn bytes<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        self.reader.read_exact(&mut bytes)?;
        self.at += N as u64;
        Ok(bytes)
    }

    fn byte(&mut self) -> io::Result<u8> {
        self.bytes().map(|[byte]| byte)
    }

    /// The code after the `0xFF` that was read, past any that fill.
    fn code(&mut self) -> io::Result<u8> {
        loop {
            let code = self.byte()?;
            if code != 0xFF {
                return Ok(code);
            }
        }
    }

    fn skip(&mut self, len: u64) -> io::Result<()> {
        let skipped = io::copy(&mut self.reader.by_ref().take(len), &mut io::sink())?;
        self.at += skipped;
        if skipped == len {
            Ok(())
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }

    /// The code of the marker that ends the coded data the reader is in.
    fn end_of_scan(&mut self) -> io::Result<u8> {
        loop {
            let held = self.reader.fill_buf()?;
            if held.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let found = held.iter().position(|byte| *byte == 0xFF);
            let passed = found.map_or(held.len(), |at| at + 1);
            self.reader.consume(passed);
            self.at += passed as u64;
            if found.is_some() {
                let code = self.code()?;
                // A zero says that the 0xFF was data.
                if code != 0 && !is_restart(code) {
                    return Ok(code);
                }
            }
        }
    }
}

fn end_of<R: BufRead>(file: &mut Counted<'_, R>) -> io::Result<Option<u64>> {
    if file.bytes()? != [0xFF, SOI] {
        return Ok(None);
    }
    let mut ended_scan = None;
    loop {
        let code = match ended_scan.take() {
            Some(code) => code,
            None if file.byte()? == 0xFF => file.code()?,
            None => return Ok(None),
        };
        match code {
            EOI => return Ok(Some(file.at)),
            0 | SOI => return Ok(None),
            code if code == TEM || is_restart(code) => {}
            _ => {
                let Some(len) = u16::from_be_bytes(file.bytes()?).checked_sub(2) else {
                    return Ok(None);
                };
                file.skip(u64::from(len))?;
                if code == SOS {
                    ended_scan = Some(file.end_of_scan()?);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
