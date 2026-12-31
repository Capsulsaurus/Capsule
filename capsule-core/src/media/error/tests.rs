use super::*;

const MESSAGE: &str = "header probe: invalid input [origin: codec]";

/// Each reason that carries a codec's message is told without it, and the log still has it.
#[test]
fn a_reason_is_told_without_the_decoders_message() {
    let format = StillFormat::Jpeg;
    let detail = MESSAGE.to_owned();
    let torn = MediaError::Decode {
        format,
        detail: detail.clone(),
    };
    let silent = MediaError::NoAnswer {
        format,
        detail: detail.clone(),
    };
    let encode = MediaError::Encode {
        format: DerivativeFormat::Avif,
        detail,
    };
    for (error, told) in [
        (&torn, "may be damaged, or of a kind"),
        (&silent, "does not say that the file is damaged"),
        (&encode, "no smaller picture could be made"),
    ] {
        let words = error.in_plain_words();
        assert!(words.contains(told), "{words}");
        assert!(!words.contains(MESSAGE), "{words}");
        assert!(error.to_string().contains(MESSAGE), "{error}");
    }
}

/// A picture over the limit is not called damaged.
#[test]
fn a_picture_over_the_limit_keeps_its_own_words() {
    let over = MediaError::PixelBudgetExceeded {
        pixels: 257_000_000,
        limit: 256_000_000,
    };
    let words = over.in_plain_words();
    assert!(
        words.starts_with("the picture has 257 megapixels"),
        "{words}"
    );
}
