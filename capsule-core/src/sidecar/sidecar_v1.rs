//! The CBOR sidecar schema v1 — the canonical, plaintext-local-only, **signed** metadata
//! record for an asset (SSoT: [Metadata — Sidecar Schema v1]).
//!
//! It is self-describing: `sidecar_schema` is **CBOR field 0** (an integer map key, which
//! sorts before every text key in canonical order), so a reader detects a schema it does
//! not implement before parsing the rest. The signature covers every byte including the
//! preserved `_unknown` map, so stripping unknown fields invalidates it.
//!
//! [Metadata — Sidecar Schema v1]: https://docs/design/metadata/#sidecar-schema-v1

use std::collections::{BTreeMap, BTreeSet};

use ciborium::value::Value;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::capture_facts::{
    CaptureSettings, CaptureSource, CaptureTz, MediaSubtype, SourceTimes, VideoInfo,
};
use super::entry::CopiedFrom;
use super::gps_capture::GpsCapture;
use super::region::Regions;
use crate::cbor::{self, OpenValue, Unknown, closed_value, open_record};
use crate::crypto::CryptoError;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{Author, DeviceDirectory, HybridSignature, Signer};
use crate::crypto::provenance::ManifestCore;
use crate::crypto::signed_kind::SignedKind;
use crate::domain::{CaptureTime, GpsDatum, StackType};
use crate::metadata::crdt::{Lww, LwwLatest, OrSet};

/// The current sidecar schema version.
pub const SIDECAR_SCHEMA_V1: u16 = 1;

/// Pixel dimensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Dimensions {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Dimensions { required width, required height, });

/// Low-quality image placeholder, computed from the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Lqip {
    /// Chromahash bytes.
    #[serde(with = "serde_bytes")]
    #[cfg_attr(feature = "schema", schemars(with = "super::schema::Bytes"))]
    pub chromahash: Vec<u8>,
    /// LQIP format version.
    pub format_version: u16,
    /// Dominant color (RGB).
    pub dominant_color: [u8; 3],
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Lqip { bytes chromahash, required format_version, required dominant_color, });

/// The camera body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CameraId {
    /// Camera model.
    pub model: String,
    /// Per-device serial number, empty when the original records none.
    pub serial: String,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(CameraId { required model, required serial, });

/// The source of a GPS fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum GpsSource {
    /// From the file's EXIF.
    Exif,
    /// User-entered.
    Manual,
    /// Computed from other evidence, such as a GPS track or a nearby asset (E4).
    Derived,
}

/// A position, stored **verbatim in the datum the source supplied**, never converted at rest
/// (E5).
///
/// SSoT: [Metadata — Geolocation].
///
/// [Metadata — Geolocation]: https://docs/design/metadata/#geolocation
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Gps {
    /// Latitude, in `datum`.
    pub lat: f64,
    /// Longitude, in `datum`.
    pub lon: f64,
    /// Provenance of the fix.
    pub source: GpsSource,
    /// The datum `lat` and `lon` are in. Absent means `wgs84` (E5, E6).
    ///
    /// **Wire-absent when [`Wgs84`](GpsDatum::Wgs84)** (the default): a `Wgs84` fix omits this key so every
    /// pre-`datum` sidecar and known-answer vector stays byte-identical, and a `gps` value
    /// with no `datum` key decodes back to `Wgs84`. Additive optional key within sidecar
    /// schema v1 — no `sidecar_schema` bump. `datum` travels with `lat`/`lon` in one
    /// atomic `gps` write, so no CRDT merge rule changes.
    #[serde(skip_serializing_if = "GpsDatum::is_wgs84")]
    pub datum: GpsDatum,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Gps { required lat, required lon, required source, default datum, });

/// An AI-suggested tag (kept in a structurally separate OR-set from user tags).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AiTag {
    /// The tag text.
    pub tag: String,
    /// The model that produced it.
    pub model_id: String,
    /// The model version.
    pub model_version: String,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(AiTag { required tag, required model_id, required model_version, });

/// Role of an asset within a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum StackRole {
    /// The stack's representative ("best photo").
    Primary,
    /// An ordinary member.
    Member,
    /// A proxy/optimized variant.
    Proxy,
}

/// Stack grouping for this asset. Metadata only; it never touches asset bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StackMembership {
    /// The stack id.
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "UUIDv7")))]
    pub stack_id: Uuid,
    /// What the stack groups.
    pub stack_type: StackType,
    /// This asset's role in the stack.
    pub role: StackRole,
    /// Ordering within the stack (burst sequence, chapter index).
    pub member_index: Option<u32>,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(StackMembership { required stack_id, required stack_type, required role, optional member_index, });

/// The photo a file is attached to. The file is kept as it is and is not read.
///
/// A record and not a bare id, so that a later version can say more about the file (what wrote it,
/// what it asks for) without a new key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Attachment {
    /// The asset of the photo, in the same album.
    #[cfg_attr(feature = "schema", schemars(extend("x-type" = "UUIDv7")))]
    pub asset_id: Uuid,
    /// Keys inside this value that this build does not know.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub unknown: Unknown,
}

open_record!(Attachment { required asset_id, });

impl Attachment {
    /// The attachment to the photo `asset_id`.
    #[must_use]
    pub fn to(asset_id: Uuid) -> Self {
        Self {
            asset_id,
            unknown: Unknown::default(),
        }
    }
}

/// Trinary culling flag ([Culling](/design/organization/#culling)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum CullFlag {
    /// Marked as a keeper.
    Pick,
    /// Not yet culled either way (default).
    #[default]
    Neutral,
    /// Marked for rejection (filtered out, candidate for batch delete).
    Reject,
}

closed_value!(CullFlag, GpsDatum, GpsSource, StackRole, StackType);

/// Declares the sidecar's keys once: the struct, its encoder, its decoder and, under `schema`,
/// the description the docs are generated from all expand from the same rows, so a key cannot
/// exist in one and not another. A row is
/// `presence key: Type [as "wire scalar"]`, where presence is
///
/// - `required`: always written; a sidecar without it does not decode;
/// - `optional`: an `Option`, absent from the wire when `None`;
/// - `register`: absent from the wire when equal to its default, so a sidecar that never wrote
///   it encodes byte-identically to before the key existed.
///
/// The first paragraph of a row's doc comment is published in the docs; later paragraphs are
/// rustdoc only. `sidecar_schema`, `unknown` and `signature` have their own wire rules and are
/// written out in the macro.
macro_rules! sidecar_fields {
    ($( group $group:literal { $(
        $(#[doc = $doc:literal])+
        $presence:ident $name:ident: $ty:ty $(as $scalar:literal)?,
    )+ } )+) => {
        /// The signed CBOR sidecar v1.
        #[derive(Debug, Clone, PartialEq)]
        pub struct SidecarV1 {
            /// Schema version — serialized as integer **field 0** (sorts first canonically).
            pub sidecar_schema: u16,
            $($( $(#[doc = $doc])+ pub $name: $ty, )+)+
            /// Unknown CBOR keys preserved verbatim (re-sorted canonically; covered by signature).
            pub unknown: BTreeMap<String, Value>,
            /// Hybrid signature over every byte above (the canonical map minus this field).
            pub signature: Option<HybridSignature>,
        }

        impl SidecarV1 {
            /// Build the CBOR map (as ordered entries) with `sidecar_schema` at integer key 0 and
            /// every other field under a text key. If `include_signature`, the `signature` entry is
            /// appended (used for the full record; excluded for signing bytes).
            fn to_entries(&self, include_signature: bool) -> Vec<(Value, Value)> {
                // Field 0: schema version (integer key — sorts before all text keys).
                let mut m: Vec<(Value, Value)> = vec![(
                    Value::Integer(0u8.into()),
                    Value::Integer(self.sidecar_schema.into()),
                )];
                $($( sidecar_fields!(@put $presence, m, self.$name, stringify!($name)); )+)+
                // Merge preserved unknown fields (canonical encode re-sorts everything).
                for (k, v) in &self.unknown {
                    m.push((Value::Text(k.clone()), v.clone()));
                }
                if include_signature && let Some(sig) = &self.signature {
                    m.push((Value::Text("signature".to_string()), to_value(sig)));
                }
                m
            }

            /// Drop every key this build does not know, at every depth, and count them.
            pub(super) fn forget_unknown(&mut self) -> usize {
                let known = 0 $($( + OpenValue::forget_unknown(&mut self.$name) )+)+;
                known + std::mem::take(&mut self.unknown).len()
            }

            /// Build a sidecar from its schema version and text-keyed entries. Whatever no row
            /// claims is unknown, and is preserved verbatim.
            fn from_entries(
                sidecar_schema: u16,
                mut text: BTreeMap<String, Value>,
            ) -> Result<Self, String> {
                $($( let $name: $ty =
                    sidecar_fields!(@take $presence, text, stringify!($name)); )+)+
                let signature = take_optional(&mut text, "signature")?;
                Ok(SidecarV1 {
                    sidecar_schema,
                    $($( $name, )+)+
                    unknown: text,
                    signature,
                })
            }
        }

        /// The sidecar's text keys, in declaration order.
        #[cfg(feature = "schema")]
        pub(super) fn field_rows(
            generator: &mut schemars::SchemaGenerator,
        ) -> Vec<super::schema::FieldRow> {
            vec![$($( super::schema::FieldRow {
                group: $group,
                key: stringify!($name),
                presence: stringify!($presence),
                doc: concat!($($doc, "\n"),+),
                scalar: sidecar_fields!(@scalar $($scalar)?),
                schema: generator.subschema_for::<$ty>(),
            }, )+)+]
        }
    };
    (@put required, $m:ident, $v:expr, $k:expr) => {
        $m.push((Value::Text($k.to_string()), to_value(&$v)))
    };
    (@put optional, $m:ident, $v:expr, $k:expr) => {
        if let Some(inner) = &$v {
            $m.push((Value::Text($k.to_string()), to_value(inner)));
        }
    };
    (@put register, $m:ident, $v:expr, $k:expr) => {
        if $v != Default::default() {
            $m.push((Value::Text($k.to_string()), to_value(&$v)));
        }
    };
    (@take required, $text:ident, $k:expr) => { take_required(&mut $text, $k)? };
    (@take optional, $text:ident, $k:expr) => { take_optional(&mut $text, $k)? };
    (@take register, $text:ident, $k:expr) => {
        take_optional(&mut $text, $k)?.unwrap_or_default()
    };
    (@scalar) => { None };
    (@scalar $scalar:literal) => { Some($scalar) };
}

sidecar_fields! {
    group "Identity and import" {
        /// The asset's cryptographic suite; matches its manifest.
        required crypto_suite_id: u16,
        /// Asset id, minted once at import.
        required uuid: Uuid as "UUIDv7",
        /// Canonical plaintext digest; algorithm and length are fixed by `crypto_suite_id`.
        required hash: Hash32,
        /// Capture time **as imported** (A1), without an offset when nobody recorded one (A8). A
        /// user's correction never overwrites it.
        ///
        /// A [`CaptureTime`] **as imported**: what [`capture_source`](Self::capture_source) said
        /// when the asset entered the library. A
        /// user's correction never overwrites it; it lands in
        /// [`capture_timestamp_user`](Self::capture_timestamp_user), and
        /// [`effective_capture_timestamp`](Self::effective_capture_timestamp) is the instant the
        /// asset is dated by.
        required capture_timestamp: String as "RFC3339",
        /// How the as-imported capture time got its offset (A9). Absent when the time is not the
        /// original's own.
        optional capture_tz: Option<CaptureTz>,
        /// What the as-imported capture time was taken from (A11). Absent when nobody recorded it.
        optional capture_source: Option<CaptureSource>,
        /// The user's capture-time correction (A2). Absent until first written.
        ///
        /// The user's capture-time correction: an LWW register over an RFC3339 instant, written by
        /// `Workspace::set_capture_timestamp`. Wire-absent when never written, so every sidecar
        /// without a correction encodes byte-identically to before the field existed; an older
        /// reader keeps it verbatim as an unknown key.
        register capture_timestamp_user: Lww<String> as "RFC3339",
        /// Import time.
        required import_timestamp: String as "RFC3339",
        /// Canonical media type, from a closed set (E1, E2).
        required content_type: String,
        /// The kind of capture, as imported (E3). Absent for an ordinary capture.
        optional media_subtype: Option<MediaSubtype>,
        /// The name the original had when it entered the library (N1–N5). Absent when unknown.
        /// Stripped on export.
        optional original_filename: Option<String>,
        /// The dates the file had when it entered the library, which are not when it was taken
        /// (M1–M5). Absent when nothing gave one that can be true. Stripped on export.
        optional source_times: Option<SourceTimes>,
        /// Pixel dimensions. Absent when unknown.
        optional dimensions: Option<Dimensions>,
        /// What a video's container says about its main video track, as imported (I1–I4). Absent for
        /// a still, and when the container says nothing.
        optional video: Option<VideoInfo>,
    }
    group "Display placeholder" {
        /// Display placeholder ([LQIP](/design/thumbnails/#lqip)).
        optional lqip: Option<Lqip>,
    }
    group "Collaborative metadata" {
        /// User tags: the asset's labels (S1).
        required tags_user: OrSet<String>,
        /// AI tags, a separate set that can never overwrite a user tag (W1).
        required tags_ai: OrSet<AiTag>,
        /// Caption, at most 4096 bytes. Displaced values stay in the register's `superseded` log
        /// (L6).
        required caption: Lww<String>,
        /// Rating. Keeps no displaced values.
        required rating: LwwLatest<u8>,
    }
    group "Organization" {
        /// Stack this asset belongs to; leaving is a stamped `None` (L5). Absent until first
        /// written.
        ///
        /// Stack membership: an LWW register over `Option<StackMembership>` so stack
        /// edits (join, move, leave = `None`) converge order-independently under the
        /// same `(ts, device_id)` rule as caption/rating — grouping is convergent by
        /// construction, not convention. Wire-absent default = the never-written
        /// register (distinct from an explicit removal, which is a stamped `None`).
        register stack_membership: Lww<Option<StackMembership>>,
        /// The photo this file is a sidecar of
        /// ([Attached files](/design/organization/#attached-files)). Absent on anything that is not
        /// attached.
        ///
        /// Attached file: an LWW register over `Option<Attachment>`, so a file imported before its
        /// photo can be attached later. Wire-absent default = never attached.
        register attached_to: Lww<Option<Attachment>>,
        /// Labelled image regions by region id. Deleting one is a stamped `None`, and is final.
        /// Merged as a semilattice, not as plain LWW (F1). Absent when empty.
        ///
        /// Labelled image regions: region id (UUIDv7) to its register, a stamped `None` being a
        /// deleted region (owner: [Organization — Labels]). Merged by
        /// [`merge_regions`](super::merge_regions), not as plain LWW. Wire-absent when empty, so
        /// every sidecar without regions encodes byte-identically to before the field existed; an
        /// older reader keeps it verbatim as an unknown key.
        ///
        /// [Organization — Labels]: https://docs/design/organization/#labels
        register regions: Regions,
        /// Culling flag. Absent means never flagged (`neutral`).
        ///
        /// Culling flag: LWW register over the trinary [`CullFlag`]. Wire-absent
        /// default = never flagged (`Neutral`).
        register cull: Lww<CullFlag>,
        /// Whether the asset is hidden from default views. Absent means visible.
        ///
        /// Hidden flag: LWW register; hidden assets are excluded from default views
        /// (owner: Asset Organization — Hidden Assets). Wire-absent default = visible.
        register hidden: Lww<bool>,
        /// What an entry in a further album keeps of the entry it was made from
        /// ([Albums](/design/organization/#albums)). Absent on an asset that was imported. Stripped
        /// on export.
        optional copied_from: Option<CopiedFrom>,
        /// The attached files that this photo was given a copy of, because the file itself is left in
        /// the trash ([Attached files](/design/organization/#attached-files)). Each is a UUIDv5 of the
        /// photo's id under the file's. Merged as a union. Absent when empty. Stripped on export.
        ///
        /// A mark outlives its copy, so a copy that the user deleted is not made again. It names the
        /// file only to who holds both, as [`link`](super::link) does.
        register copied_files: BTreeSet<Uuid> as "UUIDv5",
    }
    group "Identifiers" {
        /// Camera body (EXIF `Model` and `BodySerialNumber`). Serial emptied on export.
        optional camera_id: Option<CameraId>,
        /// The lens and the exposure, as imported (K1–K6). Absent when the original records none.
        optional capture_settings: Option<CaptureSettings>,
        /// Importing device. Nil on export.
        required device_id: Uuid as "UUIDv4",
        /// Authenticated import session. Nil on export.
        required session_id: Uuid as "UUIDv7",
    }
    group "Geolocation" {
        /// Location **as imported** (A1). A user's edit never overwrites it. Coarsened on export.
        ///
        /// Geolocation **as imported** (export-rounded). A user's location edit never overwrites
        /// it; it lands in [`gps_user`](Self::gps_user), and
        /// [`effective_gps`](Self::effective_gps) is the location the asset is placed at.
        optional gps: Option<Gps>,
        /// What the original recorded about the `gps` fix beyond its position (A7). Absent when it
        /// recorded nothing. Stripped on export.
        ///
        /// What the camera recorded about the as-imported [`gps`](Self::gps) fix beyond its
        /// position — altitude, accuracy, GPS time, direction, datum ambiguity. Written once at
        /// import; a top-level key (not inside `gps`) so a reader that predates it keeps it as an
        /// unknown key and re-signs it intact. Wire-absent when `None` (stripped on export unless
        /// full GPS is retained).
        optional gps_capture: Option<GpsCapture>,
        /// The user's location edit, always `manual`. A stamped `None` means "no location" and
        /// hides the imported fix without erasing it (A2, A3). Absent until first written.
        /// Coarsened on export.
        ///
        /// The user's location edit: an LWW register over `Option<Gps>`, written by
        /// `Workspace::set_location` with [`GpsSource::Manual`]. A stamped `None` is an explicit
        /// "no location", which hides an as-imported fix without erasing it. Wire-absent when never
        /// written (export-rounded like `gps`).
        register gps_user: Lww<Option<Gps>>,
    }
    group "Provenance" {
        /// The **prior** provenance chain head (P1, P2). Absent exactly on the initial `create`.
        ///
        /// The **prior** provenance head — the record *preceding* the write that seals this sidecar,
        /// always equal to that write's manifest `prior_provenance_hash` (SSoT:
        /// [Metadata — Provenance Binding and Sealing Order]). Referencing the prior head (not the
        /// sealing write's own record) keeps the binding well-founded — the manifest commits to this
        /// sidecar's `metadata_blob_hash`, so a sidecar referencing that manifest would be a cycle.
        /// Wire-absent (`None`) exactly on the initial `create`.
        ///
        /// [Metadata — Provenance Binding and Sealing Order]: https://docs/design/metadata/#provenance-binding-and-sealing-order
        optional provenance_chain_hash: Option<Hash32>,
        /// Account of the device that signed this sidecar. Absent on an unsigned export.
        optional signed_by_user: Option<Uuid> as "UUIDv7",
        /// Device that signed this sidecar, with the key its account's directory lists for it.
        /// Unlike `device_id`, it changes with every edit. Absent on an unsigned export.
        optional signed_by_device: Option<Uuid> as "UUIDv4",
    }
}

fn to_value<T: Serialize>(v: &T) -> Value {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(v, &mut buf).expect("sidecar field serializes");
    ciborium::de::from_reader(buf.as_slice()).expect("sidecar field re-reads")
}

fn from_value<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, String> {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(&v, &mut buf).map_err(|e| e.to_string())?;
    ciborium::de::from_reader(buf.as_slice()).map_err(|e| e.to_string())
}

/// Remove and decode `key`, absent or null being `None`.
fn take_optional<T: for<'de> Deserialize<'de>>(
    text: &mut BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<T>, String> {
    match text.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => from_value(v).map(Some),
    }
}

/// Remove and decode `key`, which must be present.
fn take_required<T: for<'de> Deserialize<'de>>(
    text: &mut BTreeMap<String, Value>,
    key: &str,
) -> Result<T, String> {
    from_value(
        text.remove(key)
            .ok_or_else(|| format!("missing field: {key}"))?,
    )
}

impl SidecarV1 {
    /// The capture time the asset is dated by, `None` when its text is none.
    pub fn effective_capture_time(&self) -> Option<CaptureTime> {
        self.effective_capture_timestamp().parse().ok()
    }

    /// The capture time the asset is dated by, as written: the user's correction when one was ever
    /// written, else the as-imported [`capture_timestamp`](Self::capture_timestamp).
    pub fn effective_capture_timestamp(&self) -> &str {
        self.capture_timestamp_user
            .get()
            .map_or(self.capture_timestamp.as_str(), String::as_str)
    }

    /// What stands in for the capture time of an asset that nothing dates, the user included.
    /// `None` for one that something does, and where nobody recorded it.
    #[must_use]
    pub fn stand_in_date(&self) -> Option<CaptureSource> {
        self.capture_source
            .filter(|source| source.is_stand_in() && self.capture_timestamp_user.get().is_none())
    }

    /// The asset of the photo this file is attached to, if it is a sidecar file of one.
    #[must_use]
    pub fn photo(&self) -> Option<Uuid> {
        let attachment = self.attached_to.get()?.as_ref()?;
        Some(attachment.asset_id)
    }

    /// The location the asset is placed at: the user's edit when one was ever written (a
    /// stamped `None` meaning "no location"), else the as-imported [`gps`](Self::gps).
    pub fn effective_gps(&self) -> Option<&Gps> {
        match self.gps_user.get() {
            Some(user) => user.as_ref(),
            None => self.gps.as_ref(),
        }
    }

    /// The canonical bytes the signature covers (everything except `signature`).
    pub fn signing_bytes(&self) -> Vec<u8> {
        cbor::value_to_canonical_vec(&Value::Map(self.to_entries(false)))
    }

    /// The full canonical CBOR encoding (including the signature, if present).
    pub fn to_canonical_vec(&self) -> Vec<u8> {
        cbor::value_to_canonical_vec(&Value::Map(self.to_entries(true)))
    }

    /// Who the sidecar says signed it: a claim until [`verify`](Self::verify) resolves it.
    #[must_use]
    pub fn author(&self) -> Option<Author> {
        Some(Author {
            user_id: self.signed_by_user?,
            device_id: self.signed_by_device?,
        })
    }

    /// Sign as `by`, whose device key `key` is.
    ///
    /// # Errors
    ///
    /// [`CryptoError`] when a hardware key refuses. The sidecar is then unsigned.
    pub fn sign(&mut self, by: Author, key: &dyn Signer) -> Result<(), CryptoError> {
        self.signed_by_user = Some(by.user_id);
        self.signed_by_device = Some(by.device_id);
        self.signature = None;
        match key.sign(SignedKind::Sidecar, &self.signing_bytes()) {
            Ok(signature) => self.signature = Some(signature),
            Err(e) => {
                self.unsign();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Drop the signature and the author it names.
    pub fn unsign(&mut self) {
        self.signed_by_user = None;
        self.signed_by_device = None;
        self.signature = None;
    }

    /// Verify under the device `directory` lists for the author the sidecar names. An unsigned
    /// sidecar never verifies.
    #[must_use]
    pub fn verify(&self, directory: &DeviceDirectory) -> bool {
        directory.verify_authored(
            self.author().as_ref(),
            SignedKind::Sidecar,
            &self.signing_bytes(),
            self.signature.as_ref(),
        )
    }

    /// Whether the write that made this sidecar is the one `manifest` records: both name the same
    /// prior record, or neither names one (P2). A sidecar that names another is an older or a
    /// newer version of the metadata than the one `manifest` seals.
    #[must_use]
    pub fn is_sealed_by(&self, manifest: &ManifestCore) -> bool {
        self.provenance_chain_hash == manifest.prior_provenance_hash
    }

    /// The highest `add_id.counter` `device` has written into any `AddId`-bearing OR-set of this
    /// sidecar — user tags, AI tags, and every region's labels, live or deleted — or `None` if it
    /// wrote none. The floor a restarting device reseeds its counter from.
    pub fn max_add_counter_for(&self, device: &Uuid) -> Option<u64> {
        let regions = self.regions.values().flat_map(|register| {
            register
                .writes()
                .filter_map(|stamped| stamped.value.as_ref())
                .filter_map(|region| region.labels.max_add_counter_for(device))
        });
        [
            self.tags_user.max_add_counter_for(device),
            self.tags_ai.max_add_counter_for(device),
        ]
        .into_iter()
        .flatten()
        .chain(regions)
        .max()
    }

    /// Decode a sidecar from canonical CBOR bytes, refusing a schema newer than `max_known`
    /// ([Schema Versioning Rules]: an old client must not strip-and-resign a newer sidecar).
    ///
    /// [Schema Versioning Rules]: https://docs/design/metadata/#schema-versioning-rules
    pub fn from_canonical_slice(bytes: &[u8], max_known: u16) -> Result<Self, String> {
        let value = cbor::read_value(bytes).map_err(|e| format!("cbor decode: {e}"))?;
        let Value::Map(entries) = value else {
            return Err("sidecar must be a CBOR map".into());
        };

        let mut schema: Option<u16> = None;
        let mut text: BTreeMap<String, Value> = BTreeMap::new();
        for (k, v) in entries {
            match k {
                Value::Integer(i) if i128::from(i) == 0 => {
                    schema = Some(from_value::<u16>(v)?);
                }
                Value::Text(key) => {
                    text.insert(key, v);
                }
                _ => return Err("unexpected sidecar map key".into()),
            }
        }
        let sidecar_schema = schema.ok_or("missing sidecar_schema (field 0)")?;
        if sidecar_schema > max_known {
            return Err(format!(
                "sidecar_schema {sidecar_schema} newer than max known {max_known}; refusing"
            ));
        }

        Self::from_entries(sidecar_schema, text)
    }
}

#[cfg(test)]
pub(super) mod tests;
