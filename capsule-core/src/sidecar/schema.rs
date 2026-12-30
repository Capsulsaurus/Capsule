//! Describes the sidecar's types for the docs, from the types themselves.
//!
//! [`describe`] reduces what `schemars` reads off the structs, their serde attributes and their
//! doc comments to the [`Description`] that `xtask metadata-schema` writes to
//! `capsule-core/metadata-schema.json`. It refuses a construct it does not know, and any type,
//! field or enum value without a doc comment, so nothing is published half-described.

use std::borrow::Cow;
use std::collections::BTreeMap;

use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::{DeserializeOwned, Error as _, Visitor};
use serde::{Deserialize, Deserializer, Serialize, forward_to_deserialize_any};
use serde_json::{Map, Value};

use super::capture_facts::{CaptureSettings, CaptureTz, SourceTimes, VideoInfo};
use super::entry::CopiedFrom;
use super::gps_capture::{Altitude, Bearing, GpsAccuracy, GpsCapture};
use super::planned::{self, CropRect, EditRecipe, LibrarySettingsV1, Sensitivity};
use super::region::Region;
use super::sidecar_v1::{
    self, AiTag, Attachment, CameraId, Dimensions, Gps, Lqip, StackMembership,
};
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{HybridSignature, SigWire};
use crate::metadata::crdt::{AddId, Lww, LwwLatest, OrSet, Stamped};

/// One declared sidecar key.
pub(super) struct FieldRow {
    pub(super) group: &'static str,
    pub(super) key: &'static str,
    pub(super) presence: &'static str,
    pub(super) doc: &'static str,
    pub(super) scalar: Option<&'static str>,
    pub(super) schema: Schema,
}

/// Whether a type is on the wire today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Implemented.
    Live,
    /// Designed, with no implementation.
    Planned,
}

/// Everything the docs render.
#[derive(Debug, Serialize)]
pub struct Description {
    /// Every described type.
    pub types: Vec<TypeDoc>,
    /// The `content_type` closed set, by group.
    pub content_types: BTreeMap<&'static str, Vec<&'static str>>,
}

/// One described type.
#[derive(Debug, Serialize)]
pub struct TypeDoc {
    /// Its published name.
    pub name: String,
    /// Its comment.
    pub doc: String,
    /// Whether it is implemented.
    pub status: Status,
    /// The module that declares it, whose file the artifact is hashed against.
    #[serde(skip)]
    pub module: String,
    /// Its shape.
    #[serde(flatten)]
    pub shape: Shape,
}

/// The shape of a type.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Shape {
    /// A map with known keys.
    Record {
        /// Its keys, in declaration order.
        fields: Vec<FieldDoc>,
    },
    /// A closed set of strings.
    Enum {
        /// Its values, in declaration order.
        values: Vec<ValueDoc>,
    },
    /// One of several records, under its name as the only key.
    Union {
        /// Its variants, in declaration order.
        variants: Vec<VariantDoc>,
    },
}

/// One key of a record.
#[derive(Debug, Clone, Serialize)]
pub struct FieldDoc {
    /// The wire key.
    pub key: String,
    /// The heading it is listed under, in the sidecar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Its type, as a Rust-like expression.
    #[serde(rename = "type")]
    pub ty: String,
    /// `required`, `optional`, or `register` (absent until first written).
    pub presence: String,
    /// Its comment.
    pub doc: String,
    /// Whether it is implemented.
    pub status: Status,
}

/// One value of an enum.
#[derive(Debug, Serialize)]
pub struct ValueDoc {
    /// The wire value.
    pub value: String,
    /// Its comment.
    pub doc: String,
}

/// One variant of a union.
#[derive(Debug, Serialize)]
pub struct VariantDoc {
    /// The wire key.
    pub key: String,
    /// Its comment.
    pub doc: String,
    /// The record under that key.
    pub fields: Vec<FieldDoc>,
}

/// A CBOR byte string.
pub(crate) struct Bytes;

macro_rules! inline_schema {
    ($( $ty:ty => $name:literal, )+) => { $(
        impl JsonSchema for $ty {
            fn inline_schema() -> bool {
                true
            }
            fn schema_name() -> Cow<'static, str> {
                $name.into()
            }
            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                schemars::json_schema!({ "x-type": $name })
            }
        }
    )+ };
}

inline_schema! {
    Bytes => "bytes",
    Hash32 => "bytes[32]",
    Placeholder => "T",
}

impl JsonSchema for HybridSignature {
    fn schema_name() -> Cow<'static, str> {
        SigWire::schema_name()
    }
    fn schema_id() -> Cow<'static, str> {
        SigWire::schema_id()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        SigWire::json_schema(generator)
    }
}

/// The `T` the generic CRDT types are described over.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct Placeholder;

crate::cbor::closed_value!(Placeholder);

/// Reads the field list serde's derive passes to `deserialize_struct`, which is the only place
/// the declaration order survives (`schemars` sorts without `preserve_order`).
struct FieldOrder<'a>(&'a mut Vec<&'static str>);

impl<'de> Deserializer<'de> for FieldOrder<'_> {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(Self::Error::custom("not a struct"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.extend(fields);
        Err(Self::Error::custom("field order read"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
        ignored_any
    }
}

fn field_order<T: DeserializeOwned>() -> Vec<&'static str> {
    let mut fields = Vec::new();
    // Always an error: the deserializer stops once it has the list.
    drop(T::deserialize(FieldOrder(&mut fields)));
    fields
}

/// The declaration order of every described record. A record missing here fails [`describe`].
fn record_orders() -> BTreeMap<String, Vec<&'static str>> {
    macro_rules! orders {
        ($($ty:ty),+ $(,)?) => {
            BTreeMap::from([$( (<$ty>::schema_name().into_owned(), field_order::<$ty>()) ),+])
        };
    }
    orders![
        Dimensions,
        Lqip,
        AiTag,
        StackMembership,
        Attachment,
        Region,
        CopiedFrom,
        CameraId,
        Gps,
        GpsCapture,
        Altitude,
        GpsAccuracy,
        Bearing,
        SigWire,
        AddId,
        Stamped<Placeholder>,
        Lww<Placeholder>,
        LwwLatest<Placeholder>,
        OrSet<Placeholder>,
        CaptureSettings,
        CaptureTz,
        SourceTimes,
        VideoInfo,
        EditRecipe,
        CropRect,
        Sensitivity,
        LibrarySettingsV1,
    ]
}

/// The first paragraph of a doc comment, on one line.
fn first_paragraph(doc: &str, at: &str) -> Result<String, String> {
    let paragraph = doc
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if paragraph.is_empty() {
        return Err(format!("{at} has no doc comment to publish"));
    }
    Ok(paragraph)
}

fn doc_of(schema: &Value, at: &str) -> Result<String, String> {
    first_paragraph(schema["description"].as_str().unwrap_or_default(), at)
}

/// The published name of a generic's definition: `Lww_T` is `Lww<T>`.
fn display_name(name: &str) -> String {
    name.strip_suffix("_T")
        .map_or_else(|| name.to_string(), |base| format!("{base}<T>"))
}

struct Reducer {
    defs: Map<String, Value>,
    orders: BTreeMap<String, Vec<&'static str>>,
}

impl Reducer {
    /// The type expression of `schema`, with `scalar` in place of its leaf when given.
    fn expr(&self, schema: &Value, scalar: Option<&str>, at: &str) -> Result<String, String> {
        let text = |key: &str| schema[key].as_str();
        let map = |value: &Value| -> Result<String, String> {
            let key = text("x-key").unwrap_or("UUIDv7");
            Ok(format!("Map<{key}, {}>", self.expr(value, scalar, at)?))
        };
        if let Some(external) = text("x-external") {
            let page = text("x-page").ok_or_else(|| format!("{at}: external without a page"))?;
            let link = format!("[{external}]({page})");
            return Ok(if schema["type"].is_array() {
                format!("Option<{link}>")
            } else {
                link
            });
        }
        // `x-type` replaces the leaf, whatever wraps it.
        let scalar = scalar.or(text("x-type"));
        if let Some(reference) = text("$ref") {
            let name = reference.trim_start_matches("#/$defs/");
            let def = &self.defs[name];
            return match def["x-crdt"].as_str() {
                Some("lww") => Ok(format!("Lww<{}>", self.lww_value(def, scalar, at)?)),
                Some("lww_latest") => {
                    Ok(format!("LwwLatest<{}>", self.lww_value(def, scalar, at)?))
                }
                Some("or_set") if name != "OrSet_T" => {
                    let adds = &def["properties"]["adds"]["additionalProperties"];
                    Ok(format!("OrSet<{}>", self.expr(adds, scalar, at)?))
                }
                Some(other) => Err(format!("{at}: unknown x-crdt `{other}` on {name}")),
                None => Ok(display_name(name)),
            };
        }
        if let Some(any) = schema["anyOf"].as_array() {
            return match any.as_slice() {
                [value, null] if null["type"] == "null" => {
                    Ok(format!("Option<{}>", self.expr(value, scalar, at)?))
                }
                _ => Err(format!("{at}: unsupported anyOf")),
            };
        }
        let (kind, nullable) = match &schema["type"] {
            Value::String(kind) => (kind.as_str(), false),
            Value::Array(kinds) => match kinds.as_slice() {
                [Value::String(kind), Value::String(null)] if null == "null" => {
                    (kind.as_str(), true)
                }
                _ => return Err(format!("{at}: unsupported type union")),
            },
            _ => match scalar {
                Some(scalar) => return Ok(scalar.to_string()),
                None => return Err(format!("{at}: untyped schema {schema}")),
            },
        };
        let inner = match (kind, text("format")) {
            ("array", _) if schema["minItems"].is_u64() => {
                let item = self.expr(&schema["items"], scalar, at)?;
                format!("[{item}; {}]", schema["minItems"])
            }
            ("array", _) => format!("Vec<{}>", self.expr(&schema["items"], scalar, at)?),
            ("object", _) if schema["additionalProperties"].is_object() => {
                map(&schema["additionalProperties"])?
            }
            ("object", _) if schema["patternProperties"].is_object() => {
                let patterns = schema["patternProperties"].as_object();
                let value = patterns.and_then(|p| p.values().next());
                map(value.ok_or_else(|| format!("{at}: empty patternProperties"))?)?
            }
            (_, _) if scalar.is_some() => scalar.unwrap_or_default().to_string(),
            ("string", Some("uuid")) => return Err(format!("{at}: a UUID without its version")),
            ("string", None) => "String".into(),
            ("boolean", None) => "bool".into(),
            ("integer", Some(format)) => match format.strip_prefix("uint") {
                Some(bits) => format!("u{bits}"),
                None => format!("i{}", format.trim_start_matches("int")),
            },
            ("number", Some("double")) => "f64".into(),
            ("number", Some("float")) => "f32".into(),
            (kind, format) => return Err(format!("{at}: unsupported {kind} {format:?}")),
        };
        Ok(if nullable {
            format!("Option<{inner}>")
        } else {
            inner
        })
    }

    /// The value type of an `Lww` definition, read from the `Stamped` it holds.
    fn lww_value(&self, def: &Value, scalar: Option<&str>, at: &str) -> Result<String, String> {
        let stamped = def["properties"]["current"]["anyOf"][0]["$ref"]
            .as_str()
            .ok_or_else(|| format!("{at}: an LWW register without a stamped value"))?;
        let stamped = &self.defs[stamped.trim_start_matches("#/$defs/")];
        self.expr(&stamped["properties"]["value"], scalar, at)
    }

    fn fields(
        &self,
        schema: &Value,
        order: Option<&[&str]>,
        status: Status,
        at: &str,
    ) -> Result<Vec<FieldDoc>, String> {
        let properties = schema["properties"]
            .as_object()
            .ok_or_else(|| format!("{at} has no properties"))?;
        let keys: Vec<&str> = match order {
            Some(order) => order.to_vec(),
            None => properties.keys().map(String::as_str).collect(),
        };
        if keys.len() != properties.len() {
            return Err(format!("{at}: serde and schemars disagree on its fields"));
        }
        let required = schema["required"].as_array();
        keys.into_iter()
            .map(|key| {
                let at = format!("{at}.{key}");
                let property = properties
                    .get(key)
                    .ok_or_else(|| format!("{at} is not in the schema"))?;
                let required = required.is_some_and(|r| r.iter().any(|name| name == key));
                let ty = self.expr(property, None, &at)?;
                Ok(FieldDoc {
                    key: key.to_string(),
                    group: None,
                    ty: if required { ty } else { strip_option(&ty) },
                    presence: if required { "required" } else { "optional" }.into(),
                    doc: doc_of(property, &at)?,
                    status,
                })
            })
            .collect()
    }

    fn shape(&self, name: &str, schema: &Value, status: Status) -> Result<Shape, String> {
        let Some(variants) = schema["oneOf"].as_array() else {
            if schema["enum"].is_array() {
                return Err(format!("{name} has values with no doc comment"));
            }
            let order = self
                .orders
                .get(name)
                .ok_or_else(|| format!("{name} is missing from record_orders"))?;
            let fields = self.fields(schema, Some(order), status, name)?;
            return Ok(Shape::Record { fields });
        };
        if variants.iter().all(|v| v["const"].is_string()) {
            let values = variants.iter().map(|v| {
                let value = v["const"].as_str().unwrap_or_default().to_string();
                let doc = doc_of(v, &format!("{name}::{value}"))?;
                Ok(ValueDoc { value, doc })
            });
            return Ok(Shape::Enum {
                values: values.collect::<Result<_, String>>()?,
            });
        }
        let variants = variants.iter().map(|v| {
            let (key, inner) = v["properties"]
                .as_object()
                .filter(|p| p.len() == 1)
                .and_then(|p| p.iter().next())
                .ok_or_else(|| format!("{name}: unsupported variant {v}"))?;
            let at = format!("{name}::{key}");
            Ok(VariantDoc {
                key: key.clone(),
                doc: doc_of(v, &at)?,
                fields: self.fields(inner, None, status, &at)?,
            })
        });
        Ok(Shape::Union {
            variants: variants.collect::<Result<_, String>>()?,
        })
    }

    fn row(&self, row: &FieldRow, status: Status) -> Result<FieldDoc, String> {
        let at = format!("SidecarV1.{}", row.key);
        let ty = self.expr(row.schema.as_value(), row.scalar, &at)?;
        Ok(FieldDoc {
            key: row.key.into(),
            group: Some(row.group.into()),
            ty: if row.presence == "optional" {
                strip_option(&ty)
            } else {
                ty
            },
            presence: row.presence.into(),
            doc: first_paragraph(row.doc, &at)?,
            status,
        })
    }
}

/// An optional key's type: absence is its `None`.
fn strip_option(ty: &str) -> String {
    ty.strip_prefix("Option<")
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(ty)
        .to_string()
}

/// Describe every type the sidecar is made of.
///
/// # Errors
///
/// A message naming the type or field that cannot be published.
pub fn describe() -> Result<Description, String> {
    let mut generator = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator();
    let modules: BTreeMap<String, String> = modules();
    let live = sidecar_v1::field_rows(&mut generator);
    for schema in [
        generator.subschema_for::<HybridSignature>(),
        generator.subschema_for::<Lww<Placeholder>>(),
        generator.subschema_for::<LwwLatest<Placeholder>>(),
        generator.subschema_for::<OrSet<Placeholder>>(),
    ] {
        drop(schema);
    }
    // The generator inserts definitions as it meets them: everything so far is live.
    let live_names: Vec<String> = generator.definitions().keys().cloned().collect();
    let planned_rows = planned::field_rows(&mut generator);
    drop(generator.subschema_for::<LibrarySettingsV1>());
    let reducer = Reducer {
        defs: generator.take_definitions(false),
        orders: record_orders(),
    };

    let mut fields = vec![FieldDoc {
        key: "0".into(),
        group: Some("Schema".into()),
        ty: "u16".into(),
        presence: "required".into(),
        doc: "`sidecar_schema`: integer **key 0**, readable before parsing the rest (V1). \
              Currently 1."
            .into(),
        status: Status::Live,
    }];
    for row in &live {
        fields.push(reducer.row(row, Status::Live)?);
    }
    fields.push(FieldDoc {
        key: "signature".into(),
        group: Some("Signature".into()),
        ty: "HybridSignature".into(),
        presence: "optional".into(),
        doc: "Covers every other byte, unknown keys included (V3). Absent only on an unsigned \
              copy (X4)."
            .into(),
        status: Status::Live,
    });
    for row in &planned_rows {
        if fields.iter().any(|field| field.key == row.key) {
            return Err(format!("`{}` is both live and planned", row.key));
        }
        fields.push(reducer.row(row, Status::Planned)?);
    }
    let mut types = vec![TypeDoc {
        name: "SidecarV1".into(),
        doc: "The signed CBOR sidecar, schema version 1.".into(),
        status: Status::Live,
        module: "capsule_core::sidecar::sidecar_v1".into(),
        shape: Shape::Record { fields },
    }];
    for (name, schema) in &reducer.defs {
        // A concrete register or set is written `Lww<…>`; only the generic is described.
        let generic = ["Lww_", "LwwLatest_", "OrSet_", "Stamped_"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
        if generic && !name.ends_with("_T") {
            continue;
        }
        let status = if live_names.contains(name) {
            Status::Live
        } else {
            Status::Planned
        };
        types.push(TypeDoc {
            name: display_name(name),
            doc: doc_of(schema, name)?,
            status,
            module: modules
                .get(name)
                .ok_or_else(|| format!("{name} has no source file; add it to modules()"))?
                .clone(),
            shape: reducer.shape(name, schema, status)?,
        });
    }
    Ok(Description {
        types,
        content_types: BTreeMap::from([
            ("images", crate::content_type::IMAGE_TYPES.to_vec()),
            ("RAW", crate::content_type::RAW_TYPES.to_vec()),
            ("video", crate::content_type::VIDEO_TYPES.to_vec()),
        ]),
    })
}

/// Each described type's module, read from the type itself (`schema_id` is its module path and
/// name), so the files the artifact is hashed against follow the code.
fn modules() -> BTreeMap<String, String> {
    use super::capture_facts::{CaptureSource, MediaSubtype};
    use super::{CullFlag, GpsSource, RegionShape, StackRole};
    use crate::domain::{CaptureTzSource, GpsDatum, StackType};
    use crate::sidecar::gps_capture::{
        AccuracyKind, DatumAmbiguity, HeightReference, NorthReference,
    };
    macro_rules! modules {
        ($($ty:ty),+ $(,)?) => {
            BTreeMap::from([$( (
                <$ty>::schema_name().into_owned(),
                std::any::type_name::<$ty>()
                    .split('<')
                    .next()
                    .and_then(|path| path.rsplit_once("::"))
                    .map(|(module, _)| module.to_string())
                    .unwrap_or_default(),
            ) ),+])
        };
    }
    modules![
        Dimensions,
        Lqip,
        AiTag,
        StackMembership,
        Attachment,
        Region,
        CopiedFrom,
        CameraId,
        Gps,
        GpsCapture,
        Altitude,
        GpsAccuracy,
        Bearing,
        SigWire,
        AddId,
        Stamped<Placeholder>,
        Lww<Placeholder>,
        LwwLatest<Placeholder>,
        OrSet<Placeholder>,
        CaptureSettings,
        CaptureTz,
        SourceTimes,
        VideoInfo,
        EditRecipe,
        CropRect,
        Sensitivity,
        LibrarySettingsV1,
        MediaSubtype,
        CullFlag,
        GpsSource,
        RegionShape,
        StackRole,
        CaptureSource,
        CaptureTzSource,
        GpsDatum,
        StackType,
        AccuracyKind,
        DatumAmbiguity,
        HeightReference,
        NorthReference,
    ]
}

#[cfg(test)]
mod tests;
