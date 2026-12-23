//! Sidecar keys and documents that are designed but not implemented.
//!
//! Compiled only under the `schema` feature, so the docs can describe them from one place:
//! nothing reads or writes these types, and a sidecar carrying one of the keys keeps it as an
//! unknown key. To implement one, move its row into `sidecar_fields!` and its type out of here.
//!
//! The first paragraph of every doc comment is published.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::schema::FieldRow;
use crate::metadata::crdt::Lww;

macro_rules! planned_fields {
    ($( $(#[doc = $doc:literal])+ $presence:ident $name:ident: $ty:ty, )+) => {
        pub(super) fn field_rows(generator: &mut schemars::SchemaGenerator) -> Vec<FieldRow> {
            vec![$( FieldRow {
                group: "Planned",
                key: stringify!($name),
                presence: stringify!($presence),
                doc: concat!($($doc, "\n"),+),
                scalar: None,
                schema: generator.subschema_for::<$ty>(),
            }, )+]
        }
    };
}

planned_fields! {
    /// What a video's container says about its main video track (I1–I4).
    optional video: Option<VideoInfo>,
    /// The recipe a client applies when it renders (R1–R5). Reset is a stamped `None`. Absent
    /// until first written.
    register edits: Lww<Option<EditRecipe>>,
    /// The sensitive-content flag (S3). Written by the AI only; a user can dismiss it. Absent
    /// until first written.
    register sensitivity_ai: Lww<Option<Sensitivity>>,
}

macro_rules! record {
    ($( $(#[$meta:meta])* $name:ident { $( $(#[$fmeta:meta])* $field:ident: $ty:ty, )+ } )+) => { $(
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
        pub struct $name { $( $(#[$fmeta])* pub $field: $ty, )+ }
    )+ };
}

record! {
    /// What a video's container says about its main video track.
    VideoInfo {
        /// The container's codec identifier: an ISO BMFF sample entry (`hvc1`) or a Matroska
        /// CodecID (`V_VP9`).
        #[serde(skip_serializing_if = "Option::is_none")]
        codec: Option<String>,
        /// Frames per second, the rational as the container records it (30000/1001).
        #[serde(skip_serializing_if = "Option::is_none")]
        frame_rate: Option<[u32; 2]>,
        /// The presentation duration in milliseconds, rounded down.
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    }

    /// A recipe the client applies when it renders. Unknown keys are preserved.
    EditRecipe {
        /// **Field 0.** Currently 1.
        recipe_version: u16,
        /// The crop, in `[0, 1]` of the original's display-oriented frame.
        #[serde(skip_serializing_if = "Option::is_none")]
        crop: Option<CropRect>,
        /// Clockwise quarter turns, 0 to 3, applied after the original's own orientation.
        rotate_quarter_turns: u8,
        /// Mirrored horizontally, applied last.
        mirror: bool,
    }

    /// A rectangle in normalized coordinates.
    CropRect {
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Width.
        w: f32,
        /// Height.
        h: f32,
    }

    /// The sensitive-content flag ([Sensitive content](/design/ai/#sensitive-content)).
    Sensitivity {
        /// Whether the model flagged the asset, or `false` once a user dismissed it.
        flagged: bool,
        /// The model that flagged it.
        model_id: String,
        /// The model's version.
        model_version: String,
    }

    /// The per-owner library-settings document, deferred until after v1. Unknown keys are
    /// preserved.
    LibrarySettingsV1 {
        /// **Field 0.** Currently 1.
        settings_schema: u16,
        /// Smart albums by id.
        smart_albums: BTreeMap<Uuid, Lww<Option<SmartAlbumDefinition>>>,
        /// Destination album by scope id.
        #[schemars(extend("x-key" = "scope_id"))]
        scope_overrides: BTreeMap<String, Lww<Option<AlbumId>>>,
        /// Destination album by source kind.
        #[schemars(extend("x-key" = "SourceKind"))]
        source_kind_defaults: BTreeMap<String, Lww<Option<AlbumId>>>,
        /// This viewer's cover for each aggregated album, by group id. Absent or `None` falls
        /// back to the newest constituent asset.
        #[schemars(extend("x-key" = "group_id"))]
        aggregated_album_covers: BTreeMap<Uuid, Lww<Option<AssetId>>>,
        /// People corrections.
        people: PeopleSection,
        /// Memory state by memory id.
        #[schemars(extend("x-key" = "memory_id"))]
        memories: BTreeMap<String, Lww<Option<MemoryState>>>,
    }
}

/// Types another design page owns: named and linked here, never redefined.
macro_rules! external {
    ($( $name:ident => $page:literal, )+) => { $(
        #[doc = concat!("`", stringify!($name), "`, defined by `", $page, "`.")]
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        pub struct $name;

        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }
            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({ "type": "object", "x-external": stringify!($name), "x-page": $page })
            }
        }
    )+ };
}

external! {
    SmartAlbumDefinition => "/design/organization/#smart-album-definition-schema",
    AlbumId => "/design/organization/#container-albums",
    AssetId => "/design/metadata/#identifiers",
    PeopleSection => "/design/people/#corrections",
    MemoryState => "/design/memories/#synced-state",
}
