//! The one deserializer config types are read with.
//!
//! Serde compiles every config type again for each deserializer it is read
//! with, and a full set is 2 to 3 MB of the release binary. Read config types
//! through [`from_toml_value`] instead of `toml::from_str`,
//! `toml::Value::try_into` or `serde_path_to_error`, which are three more.

use std::convert::Infallible;
use std::fmt;

use serde::de::value::StringDeserializer;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess,
    SeqAccess, Unexpected, VariantAccess, Visitor,
};
use serde::forward_to_deserialize_any;
use toml::Value;

/// Read `T` from parsed TOML. Accepts and refuses what
/// [`toml::Value::try_into`] does; the error also names the failing key.
pub(crate) fn from_toml_value<T: DeserializeOwned>(value: Value) -> Result<T, ReadError> {
    T::deserialize(Reader(value))
}

/// Why a value could not be read, and at which key.
// Boxed because every generated `deserialize` returns it by value.
#[derive(Debug)]
pub(crate) struct ReadError(Box<Failure>);

#[derive(Debug)]
struct Failure {
    message: String,
    /// Innermost segment first: each level adds its own on the way out.
    path: Vec<Segment>,
    /// Raised while reading the name of an enum variant.
    unknown_name: bool,
}

#[derive(Debug)]
enum Segment {
    Key(String),
    Variant(String),
    /// A key that was itself refused.
    RefusedKey(String),
    /// A key that is none of the names its enum has, shown as `?`: what stands
    /// there may be anything, a secret included.
    UnknownName,
    Index(usize),
}

impl ReadError {
    fn within(mut self, segment: Segment) -> Self {
        self.0.path.push(segment);
        self
    }

    fn at_unknown_name(mut self) -> Self {
        self.0.unknown_name = true;
        self
    }

    /// The failing key, such as `peers[0].name`, or `.` for the whole value.
    pub(crate) fn path(&self) -> String {
        let mut path = String::new();
        for segment in self.0.path.iter().rev() {
            let name = match segment {
                Segment::Index(index) => {
                    path.push_str(&format!("[{index}]"));
                    continue;
                }
                Segment::Key(name) | Segment::Variant(name) | Segment::RefusedKey(name) => name,
                Segment::UnknownName => "?",
            };
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(name);
        }
        if path.is_empty() {
            path.push('.');
        }
        path
    }

    /// The error `toml::Value::try_into` gives, which callers downcast to.
    pub(crate) fn into_toml_error(self) -> toml::de::Error {
        let keys: Vec<&str> = self
            .0
            .path
            .iter()
            .rev()
            .filter_map(|segment| match segment {
                Segment::Key(name) => Some(name.as_str()),
                Segment::Variant(_)
                | Segment::RefusedKey(_)
                | Segment::UnknownName
                | Segment::Index(_) => None,
            })
            .collect();
        let document = keys.iter().rev().fold(Value::Boolean(false), |value, key| {
            Value::Table(toml::Table::from_iter([((*key).to_string(), value)]))
        });
        let refusal = Refusal {
            message: &self.0.message,
            depth: keys.len(),
        };
        match refusal.deserialize(document) {
            Ok(never) => match never {},
            Err(error) => error,
        }
    }
}

/// Fails with `message` once `depth` tables down. `toml` records the keys of
/// an error only while it reads, and gives no way to add them afterwards.
struct Refusal<'a> {
    message: &'a str,
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Refusal<'_> {
    type Value = Infallible;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Infallible, D::Error> {
        if self.depth == 0 {
            return Err(de::Error::custom(self.message));
        }
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Refusal<'_> {
    type Value = Infallible;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Infallible, A::Error> {
        map.next_key::<de::IgnoredAny>()?;
        map.next_value_seed(Refusal {
            depth: self.depth - 1,
            ..self
        })
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.path.is_empty() {
            f.write_str(&self.0.message)
        } else {
            write!(f, "{}: {}", self.path(), self.0.message)
        }
    }
}

impl std::error::Error for ReadError {}

impl de::Error for ReadError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self(Box::new(Failure {
            message: message.to_string(),
            path: Vec::new(),
            unknown_name: false,
        }))
    }
}

struct Reader(Value);

impl<'de> Deserializer<'de> for Reader {
    type Error = ReadError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ReadError> {
        match self.0 {
            Value::Boolean(value) => visitor.visit_bool(value),
            Value::Integer(value) => visitor.visit_i64(value),
            Value::Float(value) => visitor.visit_f64(value),
            Value::String(value) => visitor.visit_string(value),
            Value::Datetime(value) => visitor.visit_string(value.to_string()),
            Value::Array(items) => read_array(items, visitor),
            Value::Table(table) => read_table(table, visitor),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, ReadError> {
        match self.0 {
            Value::String(name) => visitor.visit_enum(Variant { name, value: None }),
            Value::Table(table) => {
                let mut entries = table.into_iter();
                match (entries.next(), entries.next()) {
                    (Some((name, value)), None) => visitor.visit_enum(Variant {
                        name,
                        value: Some(value),
                    }),
                    (None, _) => Err(de::Error::custom(
                        "wanted exactly 1 element, found 0 elements",
                    )),
                    (Some(_), Some(_)) => Err(de::Error::custom(
                        "wanted exactly 1 element, more than 1 element",
                    )),
                }
            }
            _ => Err(de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"string only",
            )),
        }
    }

    // TOML has no null: a key that is there holds a value.
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ReadError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, ReadError> {
        visitor.visit_newtype_struct(self)
    }

    forward_to_deserialize_any! {
        bool u8 u16 u32 u64 i8 i16 i32 i64 f32 f64 char str string unit seq
        bytes byte_buf map unit_struct tuple_struct struct
        tuple ignored_any identifier
    }
}

// Both return the visitor's result as it is: a config type is large, and an
// unoptimized build would keep each copy of it on the stack.
fn read_array<'de, V: Visitor<'de>>(items: Vec<Value>, visitor: V) -> Result<V::Value, ReadError> {
    let len = items.len();
    let mut items = Items(items.into_iter().enumerate());
    let read = visitor.visit_seq(&mut items);
    if read.is_ok() && items.0.len() != 0 {
        return Err(de::Error::invalid_length(len, &"fewer elements in array"));
    }
    read
}

fn read_table<'de, V: Visitor<'de>>(table: toml::Table, visitor: V) -> Result<V::Value, ReadError> {
    let len = table.len();
    let mut entries = Entries {
        rest: table.into_iter(),
        next: None,
    };
    let read = visitor.visit_map(&mut entries);
    if read.is_ok() && entries.rest.len() != 0 {
        return Err(de::Error::invalid_length(len, &"fewer elements in map"));
    }
    read
}

struct Items(std::iter::Enumerate<std::vec::IntoIter<Value>>);

impl<'de> SeqAccess<'de> for Items {
    type Error = ReadError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, ReadError> {
        let Some((index, value)) = self.0.next() else {
            return Ok(None);
        };
        seed.deserialize(Reader(value))
            .map(Some)
            .map_err(|error| error.within(Segment::Index(index)))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.0.len())
    }
}

struct Entries {
    rest: toml::map::IntoIter<String, Value>,
    next: Option<(String, Value)>,
}

impl<'de> MapAccess<'de> for Entries {
    type Error = ReadError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, ReadError> {
        let Some((key, value)) = self.rest.next() else {
            return Ok(None);
        };
        self.next = Some((key.clone(), value));
        seed.deserialize(Reader(Value::String(key.clone())))
            .map(Some)
            .map_err(|error| {
                let segment = if error.0.unknown_name {
                    Segment::UnknownName
                } else {
                    Segment::RefusedKey(key)
                };
                error.within(segment)
            })
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, ReadError> {
        let Some((key, value)) = self.next.take() else {
            return Err(de::Error::custom("value is missing"));
        };
        seed.deserialize(Reader(value))
            .map_err(|error| error.within(Segment::Key(key)))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.rest.len())
    }
}

struct Variant {
    name: String,
    /// `None` when the variant is written as a plain string.
    value: Option<Value>,
}

impl Variant {
    /// Read the variant's value, and put the variant in the path of an error.
    fn read<T>(
        self,
        expected: &'static str,
        read: impl FnOnce(Value) -> Result<T, ReadError>,
    ) -> Result<T, ReadError> {
        match self.value {
            Some(value) => read(value),
            None => Err(de::Error::invalid_type(Unexpected::UnitVariant, &expected)),
        }
        .map_err(|error| error.within(Segment::Variant(self.name)))
    }
}

impl<'de> EnumAccess<'de> for Variant {
    type Error = ReadError;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), ReadError> {
        // The deserializer `toml::Value` reads a variant name with. Unlike
        // `Reader` it does not take a name for an optional value.
        let name: StringDeserializer<ReadError> = self.name.clone().into_deserializer();
        let variant = seed.deserialize(name).map_err(ReadError::at_unknown_name)?;
        Ok((variant, self))
    }
}

impl<'de> VariantAccess<'de> for Variant {
    type Error = ReadError;

    fn unit_variant(self) -> Result<(), ReadError> {
        if self.value.is_none() {
            return Ok(());
        }
        self.read("", |value| match value {
            Value::Array(items) if items.is_empty() => Ok(()),
            Value::Table(table) if table.is_empty() => Ok(()),
            Value::Array(_) => Err(de::Error::custom("expected empty array")),
            Value::Table(_) => Err(de::Error::custom("expected empty table")),
            other => Err(de::Error::custom(format_args!(
                "expected table, found {}",
                other.type_str()
            ))),
        })
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, ReadError> {
        self.read("newtype variant", |value| seed.deserialize(Reader(value)))
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, ReadError> {
        self.read("tuple variant", |value| {
            let items = tuple_items(value, len)?;
            Reader(Value::Array(items)).deserialize_seq(visitor)
        })
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, ReadError> {
        self.read("struct variant", |value| {
            Reader(value).deserialize_struct("", fields, visitor)
        })
    }
}

/// The items of a tuple variant, from an array or a table keyed `0`, `1`, ...
fn tuple_items(value: Value, len: usize) -> Result<Vec<Value>, ReadError> {
    let items = match value {
        Value::Array(items) => items,
        Value::Table(table) => {
            let mut items = Vec::with_capacity(table.len());
            for (index, (key, item)) in table.into_iter().enumerate() {
                if key.parse::<usize>() != Ok(index) {
                    return Err(de::Error::custom(format_args!(
                        "expected table key `{index}`, but was `{key}`"
                    )));
                }
                items.push(item);
            }
            items
        }
        other => {
            return Err(de::Error::custom(format_args!(
                "expected table, found {}",
                other.type_str()
            )));
        }
    };
    if items.len() == len {
        Ok(items)
    } else {
        Err(de::Error::custom(format_args!(
            "expected tuple with length {len}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::schema::Config;

    /// Read `value` both ways and require one outcome: the same value, or the
    /// same message at the same path.
    fn assert_reads_alike<T: DeserializeOwned + Serialize>(value: Value) -> Option<String> {
        let expected = serde_path_to_error::deserialize::<_, T>(value.clone());
        match (from_toml_value::<T>(value.clone()), expected) {
            (Ok(read), Ok(expected)) => {
                assert_eq!(
                    Value::try_from(read).unwrap(),
                    Value::try_from(expected).unwrap(),
                    "{value}"
                );
                None
            }
            (Err(error), Err(expected)) => {
                let path = error.path();
                assert_eq!(path, expected.path().to_string(), "{value}");
                assert_eq!(error.into_toml_error(), expected.into_inner(), "{value}");
                Some(path)
            }
            (read, expected) => panic!("{:?} against {:?} for {value}", read.err(), expected.err()),
        }
    }

    /// Each value under `value`, by the steps that lead to it.
    fn walk(value: &Value, at: &mut Vec<String>, found: &mut Vec<Vec<String>>) {
        found.push(at.clone());
        let children: Vec<(String, &Value)> = match value {
            Value::Table(table) => table.iter().map(|(k, v)| (k.clone(), v)).collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v))
                .collect(),
            _ => return,
        };
        for (step, child) in children {
            at.push(step);
            walk(child, at, found);
            at.pop();
        }
    }

    fn at_mut<'a>(value: &'a mut Value, steps: &[String]) -> &'a mut Value {
        steps.iter().fold(value, |value, step| match value {
            Value::Table(table) => &mut table[step.as_str()],
            Value::Array(items) => &mut items[step.parse::<usize>().unwrap()],
            other => panic!("{other} has no children"),
        })
    }

    // Reading a whole config takes more stack than a test thread has in a
    // debug build, through `serde_path_to_error` above all.
    #[test]
    fn config_reads_as_through_toml_with_any_one_value_replaced() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let fixture: Value = toml::from_str(include_str!("../fixtures/v4.toml")).unwrap();
                assert_eq!(assert_reads_alike::<Config>(fixture.clone()), None);

                let mut places = Vec::new();
                walk(&fixture, &mut Vec::new(), &mut places);
                let wrong = [
                    Value::Boolean(true),
                    Value::Integer(-1),
                    Value::Float(0.5),
                    Value::String("no such value".to_string()),
                    Value::Array(vec![Value::Integer(1)]),
                    Value::Table(toml::Table::from_iter([(
                        "no such key".to_string(),
                        Value::Integer(1),
                    )])),
                ];
                let mut refused = 0;
                for place in &places {
                    for wrong in &wrong {
                        let mut document = fixture.clone();
                        *at_mut(&mut document, place) = wrong.clone();
                        refused += usize::from(assert_reads_alike::<Config>(document).is_some());
                    }
                }
                assert!(refused > places.len(), "{refused} of {}", places.len());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[derive(Deserialize, Serialize)]
    enum Shape {
        Unit,
        Newtype(u8),
        Tuple(u8, String),
        Struct { side: u8 },
    }

    #[derive(Deserialize, Serialize)]
    struct Everything {
        shapes: Vec<Shape>,
        by_port: Option<HashMap<u8, bool>>,
        pair: Option<(u8, u8)>,
        when: Option<String>,
        #[serde(flatten)]
        rest: BTreeMap<String, u8>,
    }

    #[test]
    fn enums_keys_and_tuples_read_as_through_toml() {
        for (text, refused_at) in [
            ("shapes = ['Unit', { Unit = {} }, { Unit = [] }]", None),
            (
                "shapes = [{ Newtype = 1 }, { Struct = { side = 1 } }]",
                None,
            ),
            (
                "shapes = [{ Tuple = [1, 'a'] }, { Tuple = { 0 = 1, 1 = 'a' } }]",
                None,
            ),
            ("shapes = []\nwhen = 2026-12-29T00:00:00Z\nother = 7", None),
            ("shapes = []\npair = [1, 2]", None),
            ("shapes = [1]", Some("shapes[0]")),
            ("shapes = [{}]", Some("shapes[0]")),
            ("shapes = [{ Unit = {}, Newtype = 1 }]", Some("shapes[0]")),
            ("shapes = ['Newtype']", Some("shapes[0].Newtype")),
            ("shapes = ['Tuple']", Some("shapes[0].Tuple")),
            ("shapes = ['Struct']", Some("shapes[0].Struct")),
            ("shapes = ['Circle']", Some("shapes[0]")),
            ("shapes = [{ Circle = 1 }]", Some("shapes[0]")),
            ("shapes = ['Unit', { Unit = 1 }]", Some("shapes[1].Unit")),
            ("shapes = [{ Unit = [1] }]", Some("shapes[0].Unit")),
            ("shapes = [{ Unit = { a = 1 } }]", Some("shapes[0].Unit")),
            ("shapes = [{ Newtype = 'a' }]", Some("shapes[0].Newtype")),
            ("shapes = [{ Tuple = [1] }]", Some("shapes[0].Tuple")),
            (
                "shapes = [{ Tuple = ['a', 'a'] }]",
                Some("shapes[0].Tuple[0]"),
            ),
            ("shapes = [{ Tuple = { 1 = 1 } }]", Some("shapes[0].Tuple")),
            ("shapes = [{ Tuple = 1 }]", Some("shapes[0].Tuple")),
            (
                "shapes = [{ Struct = { side = 'a' } }]",
                Some("shapes[0].Struct.side"),
            ),
            ("shapes = []\nby_port = { 80 = 1 }", Some("by_port.80")),
            (
                "shapes = []\nby_port = { http = true }",
                Some("by_port.http"),
            ),
            ("shapes = []\npair = [1, 2, 3]", Some("pair")),
            ("shapes = []\nother = 'a'", Some(".")),
            ("other = 1", Some(".")),
        ] {
            assert_eq!(
                assert_reads_alike::<Everything>(toml::from_str(text).unwrap()).as_deref(),
                refused_at,
                "{text}"
            );
        }
    }

    #[test]
    fn a_key_that_names_no_known_variant_is_not_repeated_in_the_path() {
        for (text, refused_at) in [
            (
                "[permission_profiles.ops.grants]\n'secret-marker' = ['read']",
                "permission_profiles.ops.grants.?",
            ),
            // A mistyped setting is still named.
            ("[tools]\nsecret-marker = 1", "tools.secret-marker"),
        ] {
            assert_eq!(
                assert_reads_alike::<Config>(toml::from_str(text).unwrap()).as_deref(),
                Some(refused_at)
            );
        }
    }

    /// Asks for its variant as an optional name, which no derive does.
    #[derive(Debug, Serialize)]
    struct OptionalVariant;

    impl<'de> Deserialize<'de> for OptionalVariant {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct AsOption;

            impl<'de> Visitor<'de> for AsOption {
                type Value = OptionalVariant;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a variant")
                }

                fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                    let (_, variant) = data.variant::<Option<String>>()?;
                    variant.unit_variant()?;
                    Ok(OptionalVariant)
                }
            }

            deserializer.deserialize_enum("OptionalVariant", &["Unit"], AsOption)
        }
    }

    #[test]
    fn a_variant_name_is_not_an_optional_value() {
        for text in ["shape = 'Unit'", "shape = { Unit = {} }"] {
            let document: toml::Table = toml::from_str(text).unwrap();
            let refused_at = assert_reads_alike::<OptionalVariant>(document["shape"].clone());
            assert_eq!(refused_at.as_deref(), Some("."), "{text}");
        }
    }
}
