//! How search compares text (SSoT: [Smart Albums], rule E3).
//!
//! [Smart Albums]: https://docs/design/organization/smart-albums/

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

/// `text` as it is compared: full case folding, with accents removed, in NFC.
///
/// Only marks that sit above, below or across a letter are accents. The vowel-killers, nuktas and
/// kana voicing marks of other scripts have their own combining classes (7 to 9) and tell words
/// apart, so they stay.
///
/// Two devices must agree, so what this gives for every code point is pinned by a digest
/// (`the_tables_are_pinned`): a dependency that moves to newer tables fails there and does not
/// change a saved search quietly.
#[must_use]
pub fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let plain = |text: &str| -> String {
        text.nfd()
            .filter(|c| matches!(canonical_combining_class(*c), 0 | 7..=9))
            .collect()
    };
    // Folding can compose a letter whose accent is still to go, so the accents go twice.
    plain(&caseless::default_case_fold_str(&plain(text)))
        .nfc()
        .collect()
}

#[cfg(test)]
mod tests;
