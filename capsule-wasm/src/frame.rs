//! A still, decoded for the tools that measure one (SSoT: [Inspection Tools]).
//!
//! In the module only with the `decode` feature: it is `capsule_core::media`, the decoder every
//! other client uses, and several times the size of everything else here. The web app loads that
//! build in a worker of its own and never in the page.
//!
//! [Inspection Tools]: https://docs/design/apps/shared/inspection-tools/

use capsule_core::media::{DecodedFrame, MediaError, decode_frame};
use wasm_bindgen::prelude::*;

/// A decoded still: upright, opaque, interleaved RGB of 16 bits a channel.
#[wasm_bindgen]
pub struct WasmFrame {
    frame: DecodedFrame,
}

#[wasm_bindgen]
impl WasmFrame {
    /// Width in pixels.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn width(&self) -> u32 {
        self.frame.width
    }

    /// Height in pixels.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn height(&self) -> u32 {
        self.frame.height
    }

    /// Bits a channel in the file, where its header says.
    #[wasm_bindgen(getter, js_name = sourceDepth)]
    #[must_use]
    pub fn source_depth(&self) -> Option<u8> {
        self.frame.source_depth
    }

    /// Whether the samples are only taken to be sRGB, because no colour profile is applied.
    #[wasm_bindgen(getter, js_name = srgbAssumed)]
    #[must_use]
    pub fn srgb_assumed(&self) -> bool {
        self.frame.srgb_assumed
    }

    /// Whether the frame is a rendering of a RAW file and not its sensor data.
    #[wasm_bindgen(getter)]
    #[must_use]
    pub fn rendered(&self) -> bool {
        self.frame.format.is_raw()
    }

    /// The `width * height * 3` samples. Takes the frame: it can be hundreds of megabytes, and is
    /// not copied twice.
    #[wasm_bindgen(js_name = takeRgb)]
    #[must_use]
    pub fn take_rgb(self) -> Vec<u16> {
        self.frame.rgb
    }
}

/// Decode a still, within the bounds every input of the core is held to. `ext` is its file
/// extension, for the RAW families a header does not tell apart.
///
/// # Errors
///
/// `not_an_image`, `unsupported` when no codec here reads the format, `too_large`, or
/// `undecodable`.
#[wasm_bindgen(js_name = decodeFrame)]
pub fn decode_frame_wasm(bytes: &[u8], ext: &str) -> Result<WasmFrame, JsError> {
    decode_frame(bytes, ext)
        .map(|frame| WasmFrame { frame })
        .map_err(|error| {
            JsError::new(match error {
                MediaError::NotAStillImage => "not_an_image",
                MediaError::UnsupportedFormat { .. } => "unsupported",
                MediaError::PixelBudgetExceeded { .. } => "too_large",
                _ => "undecodable",
            })
        })
}
