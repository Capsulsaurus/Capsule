//! The segments of a JPEG, as its bytes go by.

use memchr::memchr;

use super::{Damage, Judgement, Note};

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const TEM: u8 = 0x01;

#[derive(Debug, Clone, Copy)]
enum State {
    /// Before the `0xFF` of a marker. A decoder passes over anything else here, and so does this.
    Between,
    /// After it.
    Code,
    /// Before the first byte of the length of a segment.
    Length { scan: bool },
    /// Before the second.
    LengthEnd { scan: bool, high: u8 },
    /// This many bytes before the end of a segment.
    Within { scan: bool, left: u64 },
    /// In the coded data of a picture.
    Coded,
    /// After an `0xFF` in it.
    CodedCode,
    /// After the picture, which ended here.
    Ended(u64),
    /// Its segments cannot be followed.
    Lost,
}

/// Follows the segments of a JPEG to the end of its picture.
#[derive(Debug, Clone)]
pub(super) struct Segments {
    state: State,
    at: u64,
    /// Whether coded data was seen.
    coded: bool,
    /// Whether bytes were passed over between segments, or a marker cannot stand where it is. What
    /// follows may be no segment at all.
    in_doubt: bool,
    /// The last two bytes.
    last: [u8; 2],
}

impl Default for Segments {
    fn default() -> Self {
        Self {
            state: State::Between,
            at: 0,
            coded: false,
            in_doubt: false,
            last: [0; 2],
        }
    }
}

impl Segments {
    pub(super) fn see(&mut self, bytes: &[u8]) {
        match bytes {
            [.., a, b] => self.last = [*a, *b],
            [a] => self.last = [self.last[1], *a],
            [] => {}
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            let passed = match self.state {
                State::Ended(_) | State::Lost => return,
                State::Coded => match memchr(0xFF, rest) {
                    Some(found) => {
                        self.state = State::CodedCode;
                        found + 1
                    }
                    None => rest.len(),
                },
                State::Within { scan, left } => {
                    let passed = usize::try_from(left).unwrap_or(usize::MAX).min(rest.len());
                    let left = left - passed as u64;
                    self.state = Self::within(scan, left);
                    passed
                }
                state => {
                    self.state = self.after(state, rest[0]);
                    1
                }
            };
            self.at += passed as u64;
            rest = &rest[passed..];
        }
    }

    fn within(scan: bool, left: u64) -> State {
        match (left, scan) {
            (0, true) => State::Coded,
            (0, false) => State::Between,
            _ => State::Within { scan, left },
        }
    }

    /// The state after `byte`, which is at `self.at`.
    fn after(&mut self, state: State, byte: u8) -> State {
        match (state, byte) {
            (State::Between | State::Code, 0xFF) => State::Code,
            (State::Between, _) | (State::Code, 0) => {
                self.in_doubt = true;
                State::Between
            }
            (State::Code, TEM | SOI | 0xD0..=0xD7) => State::Between,
            (State::CodedCode, 0xFF) => State::CodedCode,
            (State::CodedCode, 0 | 0xD0..=0xD7) => State::Coded,
            (State::Code | State::CodedCode, EOI) => State::Ended(self.at + 1),
            (State::Code | State::CodedCode, code) => {
                // Between two scans there are tables, applications' data and comments.
                self.in_doubt |= matches!(state, State::CodedCode)
                    && !matches!(code, 0xC4 | SOS..=0xDD | 0xE0..=0xEF | 0xFE);
                self.coded |= code == SOS;
                State::Length { scan: code == SOS }
            }
            (State::Length { scan }, high) => State::LengthEnd { scan, high },
            (State::LengthEnd { scan, high }, low) => {
                match u16::from_be_bytes([high, low]).checked_sub(2) {
                    Some(left) => Self::within(scan, u64::from(left)),
                    None => State::Lost,
                }
            }
            (state, _) => state,
        }
    }

    pub(super) fn judge(&self, len: u64) -> Judgement {
        match self.state {
            State::Ended(end) if end < len => Judgement::Noted(Note::BytesAfterEnd { end }),
            State::Ended(_) => Judgement::Sound,
            State::Lost => Judgement::NotChecked,
            // One that ends as a JPEG does lacks nothing at its end.
            _ if self.in_doubt || self.last == [0xFF, EOI] => Judgement::Noted(Note::OddMarker),
            State::Within { left, .. } => Judgement::Damaged(Damage::CutShort {
                missing: Some(left),
            }),
            // Its picture may be all there. A decoder has to say.
            _ if self.coded => Judgement::Noted(Note::NoEndMarker),
            _ => Judgement::Damaged(Damage::CutShort { missing: None }),
        }
    }
}
