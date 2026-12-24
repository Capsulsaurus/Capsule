use ciborium::value::Value;
use serde::Serialize;

use super::*;
use crate::cbor::{from_slice, to_canonical_vec};

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Inner {
    n: u8,
    #[serde(flatten)]
    unknown: Unknown,
}

open_record!(Inner { required n, });

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Outer {
    #[serde(skip_serializing_if = "Option::is_none")]
    inner: Option<Inner>,
    #[serde(flatten)]
    unknown: Unknown,
}

open_record!(Outer { optional inner, });

fn text(key: &str) -> Value {
    Value::Text(key.into())
}

fn encoded(entries: Vec<(Value, Value)>) -> Vec<u8> {
    value_to_canonical_vec(&Value::Map(entries))
}

fn keys(entries: &[(&str, Value)]) -> Unknown {
    let map: BTreeMap<_, _> = entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    Unknown::try_from(map).expect("shallow")
}

fn nested(levels: usize) -> Value {
    (0..levels).fold(Value::Null, |value, _| Value::Array(vec![value]))
}

/// A tag, an integer wider than 64 bits and a NaN are what a decoder that buffers loses.
#[test]
fn a_record_gives_back_every_key_at_every_depth_byte_for_byte() {
    let wide = Value::Tag(2, Box::new(Value::Bytes([0xff; 12].to_vec())));
    let bytes = encoded(vec![
        (
            text("inner"),
            Value::Map(vec![
                (text("n"), Value::from(4)),
                (text("wide"), wide),
                (text("nan"), Value::Float(f64::NAN)),
            ]),
        ),
        (text("when"), Value::Tag(1, Box::new(Value::from(7)))),
        (text("nothing"), Value::Null),
    ]);
    let read: Outer = from_slice(&bytes).unwrap();
    assert_eq!(read.unknown.iter().count(), 2);
    assert_eq!(read.inner.as_ref().unwrap().unknown.iter().count(), 2);
    assert_eq!(to_canonical_vec(&read).unwrap(), bytes);
    assert_eq!(read, read.clone(), "a NaN is itself");
}

#[test]
fn a_map_with_a_key_twice_or_one_that_is_no_text_is_refused() {
    let twice = encoded(vec![(text("n"), 1.into()), (text("n"), 2.into())]);
    assert!(from_slice::<Inner>(&twice).is_err());
    let unknown_twice = encoded(vec![
        (text("n"), 1.into()),
        (text("x"), 1.into()),
        (text("x"), 2.into()),
    ]);
    assert!(from_slice::<Inner>(&unknown_twice).is_err());
    let number = encoded(vec![(text("n"), 1.into()), (9.into(), 2.into())]);
    assert!(from_slice::<Inner>(&number).is_err());
}

/// One at the limit of what a reader takes would be written, one level down, where none does.
#[test]
fn a_value_that_nests_too_deep_to_be_written_back_is_refused() {
    let with = |levels| encoded(vec![(text("n"), 1.into()), (text("x"), nested(levels))]);
    assert!(from_slice::<Inner>(&with(MAX_DEPTH)).is_ok());
    let error = from_slice::<Inner>(&with(MAX_DEPTH + 1)).unwrap_err();
    assert!(error.to_string().contains("nests too deep"), "{error}");
}

#[test]
fn carrying_keeps_what_is_there_and_merging_takes_the_greater() {
    let (one, two) = (
        keys(&[("a", 1.into())]),
        keys(&[("a", 2.into()), ("b", 3.into())]),
    );
    let mut carried = one.clone();
    carried.carry(&two);
    assert_eq!(carried, keys(&[("a", 1.into()), ("b", 3.into())]));

    let (mut left, mut right) = (one.clone(), two.clone());
    left.merge(&two);
    right.merge(&one);
    assert_eq!(left, right);
    assert_eq!(left, two);
}

#[test]
fn forgetting_reaches_every_depth() {
    let mut outer = Outer {
        inner: Some(Inner {
            n: 1,
            unknown: keys(&[("a", 1.into())]),
        }),
        unknown: keys(&[("b", 1.into()), ("c", 1.into())]),
    };
    assert_eq!(outer.forget_unknown(), 3);
    assert_eq!(outer.forget_unknown(), 0);
}
