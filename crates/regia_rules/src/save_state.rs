// SPDX-License-Identifier: MPL-2.0
//! Match-save rules-state bytes (`docs/specs/123-match-saves.md` § 4.4).
//!
//! The match-save `rules` section is [`RULES_STATE_VERSION`] 1. The body is the postcard encoding of
//! the session's serde value tree: field names are kept, so a skipped empty field stays absent and an
//! internally tagged enum (a map with a tag field) round-trips. Stock postcard cannot do that. It
//! returns `WontImplement` from `deserialize_any`, and [`crate::session::MatchSession`] holds those
//! enums. The shape is separate from `MatchSession`'s own in-band version key: the section version is
//! the match-save container's contract for this section.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde::ser::{
    Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

use crate::session::MatchSession;

/// The `rules` section version this build writes.
pub const RULES_STATE_VERSION: u32 = 1;

/// A rules section could not be encoded or decoded.
#[derive(Debug)]
pub struct RulesSaveError {
    message: String,
}

impl RulesSaveError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for RulesSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RulesSaveError {}

impl From<postcard::Error> for RulesSaveError {
    fn from(err: postcard::Error) -> Self {
        Self::new(err.to_string())
    }
}

/// Encodes `session` for a match save's `rules` section.
pub fn encode_match_session(session: &MatchSession) -> Result<Vec<u8>, RulesSaveError> {
    let node = session.serialize(NodeSer)?;
    Ok(postcard::to_stdvec(&node)?)
}

/// Decodes a match save's `rules` section as a [`MatchSession`]. A section that nests more than 128
/// values is refused.
pub fn decode_match_session(bytes: &[u8]) -> Result<MatchSession, RulesSaveError> {
    let node: Node = postcard::from_bytes(bytes)?;
    MatchSession::deserialize(NodeDe { node })
}

#[cfg(test)]
/// Captures a struct's serde field names and stops before a value is built.
///
/// The names are the wire names from the derive's `FIELDS` array, including fields hidden
/// by `skip_serializing_if`. `#[serde(skip)]` fields are absent. Nested structs are listed
/// by the caller; this capture is one type at a time.
struct FieldCapture {
    fields: Vec<String>,
    captured: bool,
}

#[cfg(test)]
impl<'de> serde::Deserializer<'de> for &mut FieldCapture {
    type Error = de::value::Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.fields = fields.iter().map(|field| (*field).to_owned()).collect();
        self.captured = true;
        Err(de::Error::custom("field capture complete"))
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(de::Error::custom("expected a struct at the top level"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

#[cfg(test)]
fn append_wire_fields<T: Deserialize<'static>>(lines: &mut Vec<String>) {
    let mut capture = FieldCapture {
        fields: Vec::new(),
        captured: false,
    };
    let _ = T::deserialize(&mut capture);
    if capture.captured {
        lines.extend(capture.fields);
    }
}

/// Schema fingerprint of the `rules` section body for `cargo xtask check-formats`.
///
/// One wire name per line, from a walk of every serde type a [`MatchSession`] reaches (ADR-10613):
/// struct fields, enum variants, struct-variant fields, and the tag, variants and variant fields of
/// internally tagged enums (for example `ZoneMode::Hardpoint`'s `rotate_ticks`). `@struct`,
/// `@enum`, `@variant` and `@tagged` lines give the wire path where the walk first met the type, so
/// moving a field between types moves the hash too. A rename anywhere below the session therefore
/// changes the string `match_save_schema_fingerprint` embeds; no hand list of types can fall behind.
/// The container version stays 1: the bytes of an existing rules section do not change.
#[must_use]
pub fn rules_state_schema_fingerprint() -> String {
    schema_walk::walk::<MatchSession>().join("\n")
}

/// Postcard payload of one serde value. Variant order is the rules-section wire format: do not
/// reorder it without bumping [`RULES_STATE_VERSION`].
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
enum Node {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),
    Bytes(Vec<u8>),
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

/// The most values a rules section nests, the outermost one counted. A session nests about a dozen;
/// the decoder recurses once per level, so without a bound a file could run it out of stack.
const MAX_NODE_DEPTH: usize = 128;

/// The [`Node`] variant names in wire order.
const NODE_VARIANTS: [&str; 11] = [
    "Null", "Bool", "U64", "I64", "F32", "F64", "Char", "String", "Bytes", "Seq", "Map",
];

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        NodeSeed {
            levels: MAX_NODE_DEPTH,
        }
        .deserialize(deserializer)
    }
}

/// Decodes a [`Node`] that nests at most `levels` values.
#[derive(Clone, Copy)]
struct NodeSeed {
    levels: usize,
}

/// Decodes the elements of a [`Node::Seq`], each under the seed.
struct NodeSeqSeed(NodeSeed);

/// Decodes the entries of a [`Node::Map`], key and value under the seed.
struct NodeMapSeed(NodeSeed);

/// Decodes one key and value of a [`Node::Map`].
struct NodePairSeed(NodeSeed);

impl<'de> DeserializeSeed<'de> for NodeSeed {
    type Value = Node;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
        let Some(levels) = self.levels.checked_sub(1) else {
            return Err(de::Error::custom(format_args!(
                "a rules section nests more than {MAX_NODE_DEPTH} values"
            )));
        };
        deserializer.deserialize_enum("Node", &NODE_VARIANTS, NodeSeed { levels })
    }
}

/// Visits the enum of one value; `levels` is what its children may still nest.
impl<'de> Visitor<'de> for NodeSeed {
    type Value = Node;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a rules section value")
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Node, A::Error> {
        let (variant, value) = data.variant::<u32>()?;
        Ok(match variant {
            0 => {
                value.unit_variant()?;
                Node::Null
            }
            1 => Node::Bool(value.newtype_variant()?),
            2 => Node::U64(value.newtype_variant()?),
            3 => Node::I64(value.newtype_variant()?),
            4 => Node::F32(value.newtype_variant()?),
            5 => Node::F64(value.newtype_variant()?),
            6 => Node::Char(value.newtype_variant()?),
            7 => Node::String(value.newtype_variant()?),
            8 => Node::Bytes(value.newtype_variant()?),
            9 => Node::Seq(value.newtype_variant_seed(NodeSeqSeed(self))?),
            10 => Node::Map(value.newtype_variant_seed(NodeMapSeed(self))?),
            other => {
                return Err(de::Error::invalid_value(
                    de::Unexpected::Unsigned(u64::from(other)),
                    &"a rules section value kind below 11",
                ));
            }
        })
    }
}

impl<'de> DeserializeSeed<'de> for NodeSeqSeed {
    type Value = Vec<Node>;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Vec<Node>, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for NodeSeqSeed {
    type Value = Vec<Node>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of rules section values")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Node>, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self.0)? {
            items.push(item);
        }
        Ok(items)
    }
}

impl<'de> DeserializeSeed<'de> for NodeMapSeed {
    type Value = Vec<(Node, Node)>;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for NodeMapSeed {
    type Value = Vec<(Node, Node)>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of rules section entries")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = seq.next_element_seed(NodePairSeed(self.0))? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

impl<'de> DeserializeSeed<'de> for NodePairSeed {
    type Value = (Node, Node);

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(2, self)
    }
}

impl<'de> Visitor<'de> for NodePairSeed {
    type Value = (Node, Node);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a key and a value")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let key = seq
            .next_element_seed(self.0)?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        let value = seq
            .next_element_seed(self.0)?
            .ok_or_else(|| de::Error::invalid_length(1, &self))?;
        Ok((key, value))
    }
}

fn node_kind(node: &Node) -> &'static str {
    match node {
        Node::Null => "null",
        Node::Bool(_) => "bool",
        Node::U64(_) => "u64",
        Node::I64(_) => "i64",
        Node::F32(_) => "f32",
        Node::F64(_) => "f64",
        Node::Char(_) => "char",
        Node::String(_) => "string",
        Node::Bytes(_) => "bytes",
        Node::Seq(_) => "seq",
        Node::Map(_) => "map",
    }
}

struct NodeSer;

impl Serializer for NodeSer {
    type Ok = Node;
    type Error = RulesSaveError;
    type SerializeSeq = SeqBuilder;
    type SerializeTuple = SeqBuilder;
    type SerializeTupleStruct = SeqBuilder;
    type SerializeTupleVariant = KeyedSeq;
    type SerializeMap = MapBuilder;
    type SerializeStruct = MapBuilder;
    type SerializeStructVariant = KeyedMap;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_bool(self, value: bool) -> Result<Node, Self::Error> {
        Ok(Node::Bool(value))
    }

    fn serialize_i8(self, value: i8) -> Result<Node, Self::Error> {
        Ok(Node::I64(i64::from(value)))
    }

    fn serialize_i16(self, value: i16) -> Result<Node, Self::Error> {
        Ok(Node::I64(i64::from(value)))
    }

    fn serialize_i32(self, value: i32) -> Result<Node, Self::Error> {
        Ok(Node::I64(i64::from(value)))
    }

    fn serialize_i64(self, value: i64) -> Result<Node, Self::Error> {
        Ok(Node::I64(value))
    }

    fn serialize_i128(self, _value: i128) -> Result<Node, Self::Error> {
        Err(RulesSaveError::new("a rules section cannot store an i128"))
    }

    fn serialize_u8(self, value: u8) -> Result<Node, Self::Error> {
        Ok(Node::U64(u64::from(value)))
    }

    fn serialize_u16(self, value: u16) -> Result<Node, Self::Error> {
        Ok(Node::U64(u64::from(value)))
    }

    fn serialize_u32(self, value: u32) -> Result<Node, Self::Error> {
        Ok(Node::U64(u64::from(value)))
    }

    fn serialize_u64(self, value: u64) -> Result<Node, Self::Error> {
        Ok(Node::U64(value))
    }

    fn serialize_u128(self, _value: u128) -> Result<Node, Self::Error> {
        Err(RulesSaveError::new("a rules section cannot store a u128"))
    }

    fn serialize_f32(self, value: f32) -> Result<Node, Self::Error> {
        Ok(Node::F32(value))
    }

    fn serialize_f64(self, value: f64) -> Result<Node, Self::Error> {
        Ok(Node::F64(value))
    }

    fn serialize_char(self, value: char) -> Result<Node, Self::Error> {
        Ok(Node::Char(value))
    }

    fn serialize_str(self, value: &str) -> Result<Node, Self::Error> {
        Ok(Node::String(value.to_string()))
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<Node, Self::Error> {
        Ok(Node::Bytes(value.to_vec()))
    }

    fn serialize_none(self) -> Result<Node, Self::Error> {
        Ok(Node::Null)
    }

    fn serialize_some<T>(self, value: &T) -> Result<Node, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(NodeSer)
    }

    fn serialize_unit(self) -> Result<Node, Self::Error> {
        Ok(Node::Null)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<Node, Self::Error> {
        Ok(Node::Null)
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<Node, Self::Error> {
        Ok(Node::String(variant.to_string()))
    }

    fn serialize_newtype_struct<T>(self, _name: &'static str, value: &T) -> Result<Node, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(NodeSer)
    }

    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Node, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let inner = value.serialize(NodeSer)?;
        Ok(Node::Map(vec![(Node::String(variant.to_string()), inner)]))
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(SeqBuilder {
            items: Vec::with_capacity(len.unwrap_or(0)),
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Ok(KeyedSeq {
            name: variant.to_string(),
            items: Vec::with_capacity(len),
        })
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(MapBuilder {
            entries: Vec::with_capacity(len.unwrap_or(0)),
            pending: None,
        })
    }

    fn serialize_struct(self, _name: &'static str, len: usize) -> Result<Self::SerializeStruct, Self::Error> {
        self.serialize_map(Some(len))
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Ok(KeyedMap {
            name: variant.to_string(),
            fields: Vec::with_capacity(len),
        })
    }
}

struct SeqBuilder {
    items: Vec<Node>,
}

impl SerializeSeq for SeqBuilder {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.items.push(value.serialize(NodeSer)?);
        Ok(())
    }

    fn end(self) -> Result<Node, Self::Error> {
        Ok(Node::Seq(self.items))
    }
}

impl SerializeTuple for SeqBuilder {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<Node, Self::Error> {
        SerializeSeq::end(self)
    }
}

impl SerializeTupleStruct for SeqBuilder {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<Node, Self::Error> {
        SerializeSeq::end(self)
    }
}

struct KeyedSeq {
    name: String,
    items: Vec<Node>,
}

impl SerializeTupleVariant for KeyedSeq {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.items.push(value.serialize(NodeSer)?);
        Ok(())
    }

    fn end(self) -> Result<Node, Self::Error> {
        Ok(Node::Map(vec![(Node::String(self.name), Node::Seq(self.items))]))
    }
}

struct MapBuilder {
    entries: Vec<(Node, Node)>,
    pending: Option<Node>,
}

impl MapBuilder {
    fn push_entry(&mut self, value: Node) -> Result<(), RulesSaveError> {
        let key = self
            .pending
            .take()
            .ok_or_else(|| RulesSaveError::new("map value without a key"))?;
        self.entries.push((key, value));
        Ok(())
    }
}

impl SerializeMap for MapBuilder {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        if self.pending.is_some() {
            return Err(RulesSaveError::new("map key without a value"));
        }
        self.pending = Some(key.serialize(NodeSer)?);
        Ok(())
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.push_entry(value.serialize(NodeSer)?)
    }

    fn end(self) -> Result<Node, Self::Error> {
        if self.pending.is_some() {
            return Err(RulesSaveError::new("map key without a value"));
        }
        Ok(Node::Map(self.entries))
    }
}

impl SerializeStruct for MapBuilder {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeMap::serialize_entry(self, key, value)
    }

    fn end(self) -> Result<Node, Self::Error> {
        SerializeMap::end(self)
    }
}

struct KeyedMap {
    name: String,
    fields: Vec<(Node, Node)>,
}

impl SerializeStructVariant for KeyedMap {
    type Ok = Node;
    type Error = RulesSaveError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let inner = value.serialize(NodeSer)?;
        self.fields.push((Node::String(key.to_string()), inner));
        Ok(())
    }

    fn end(self) -> Result<Node, Self::Error> {
        Ok(Node::Map(vec![(Node::String(self.name), Node::Map(self.fields))]))
    }
}

impl serde::ser::Error for RulesSaveError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::new(message.to_string())
    }
}

struct NodeDe {
    node: Node,
}

fn expect_u64(node: Node) -> Result<u64, RulesSaveError> {
    match node {
        Node::U64(value) => Ok(value),
        other => Err(RulesSaveError::new(format!(
            "expected an unsigned integer, found {}",
            node_kind(&other)
        ))),
    }
}

fn expect_i64(node: Node) -> Result<i64, RulesSaveError> {
    match node {
        Node::I64(value) => Ok(value),
        other => Err(RulesSaveError::new(format!(
            "expected a signed integer, found {}",
            node_kind(&other)
        ))),
    }
}

fn narrow_u<T>(node: Node) -> Result<T, RulesSaveError>
where
    T: TryFrom<u64>,
{
    let value = expect_u64(node)?;
    T::try_from(value).map_err(|_| RulesSaveError::new(format!("unsigned integer {value} does not fit")))
}

fn narrow_i<T>(node: Node) -> Result<T, RulesSaveError>
where
    T: TryFrom<i64>,
{
    let value = expect_i64(node)?;
    T::try_from(value).map_err(|_| RulesSaveError::new(format!("signed integer {value} does not fit")))
}

impl<'de> de::Deserializer<'de> for NodeDe {
    type Error = RulesSaveError;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Null => visitor.visit_unit(),
            Node::Bool(value) => visitor.visit_bool(value),
            Node::U64(value) => visitor.visit_u64(value),
            Node::I64(value) => visitor.visit_i64(value),
            Node::F32(value) => visitor.visit_f32(value),
            Node::F64(value) => visitor.visit_f64(value),
            Node::Char(value) => visitor.visit_char(value),
            Node::String(value) => visitor.visit_string(value),
            Node::Bytes(value) => visitor.visit_byte_buf(value),
            Node::Seq(items) => visitor.visit_seq(SeqReader::new(items)),
            Node::Map(entries) => visitor.visit_map(MapReader::new(entries)),
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Bool(value) => visitor.visit_bool(value),
            other => Err(RulesSaveError::new(format!(
                "expected a bool, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_i8(narrow_i(self.node)?)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_i16(narrow_i(self.node)?)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_i32(narrow_i(self.node)?)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_i64(expect_i64(self.node)?)
    }

    fn deserialize_i128<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(RulesSaveError::new("a rules section cannot store an i128"))
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_u8(narrow_u(self.node)?)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_u16(narrow_u(self.node)?)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_u32(narrow_u(self.node)?)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_u64(expect_u64(self.node)?)
    }

    fn deserialize_u128<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(RulesSaveError::new("a rules section cannot store a u128"))
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::F32(value) => visitor.visit_f32(value),
            other => Err(RulesSaveError::new(format!(
                "expected an f32, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::F64(value) => visitor.visit_f64(value),
            other => Err(RulesSaveError::new(format!(
                "expected an f64, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Char(value) => visitor.visit_char(value),
            other => Err(RulesSaveError::new(format!(
                "expected a char, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_string(visitor)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::String(value) => visitor.visit_string(value),
            other => Err(RulesSaveError::new(format!(
                "expected a string, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Bytes(value) => visitor.visit_byte_buf(value),
            other => Err(RulesSaveError::new(format!(
                "expected bytes, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Null => visitor.visit_none(),
            other => visitor.visit_some(NodeDe { node: other }),
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Null => visitor.visit_unit(),
            other => Err(RulesSaveError::new(format!(
                "expected unit, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_unit_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Seq(items) => visitor.visit_seq(SeqReader::new(items)),
            other => Err(RulesSaveError::new(format!(
                "expected a sequence, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::Map(entries) => visitor.visit_map(MapReader::new(entries)),
            other => Err(RulesSaveError::new(format!(
                "expected a map, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.node {
            Node::String(name) => visitor.visit_enum(UnitVariant { name }),
            Node::Map(entries) => {
                let mut entries = entries;
                let Some((key, value)) = entries.pop() else {
                    return Err(RulesSaveError::new("an enum map is empty"));
                };
                if !entries.is_empty() {
                    return Err(RulesSaveError::new(
                        "an externally tagged enum has more than one key",
                    ));
                }
                let Node::String(name) = key else {
                    return Err(RulesSaveError::new("an enum variant name is not a string"));
                };
                visitor.visit_enum(PayloadVariant { name, value })
            }
            other => Err(RulesSaveError::new(format!(
                "expected an enum, found {}",
                node_kind(&other)
            ))),
        }
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_string(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

impl de::Error for RulesSaveError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::new(message.to_string())
    }
}

struct SeqReader {
    items: std::vec::IntoIter<Node>,
}

impl SeqReader {
    fn new(items: Vec<Node>) -> Self {
        Self {
            items: items.into_iter(),
        }
    }
}

impl<'de> SeqAccess<'de> for SeqReader {
    type Error = RulesSaveError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.items.next() {
            None => Ok(None),
            Some(node) => seed.deserialize(NodeDe { node }).map(Some),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

struct MapReader {
    entries: std::vec::IntoIter<(Node, Node)>,
    pending: Option<Node>,
}

impl MapReader {
    fn new(entries: Vec<(Node, Node)>) -> Self {
        Self {
            entries: entries.into_iter(),
            pending: None,
        }
    }
}

impl<'de> MapAccess<'de> for MapReader {
    type Error = RulesSaveError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        match self.entries.next() {
            None => Ok(None),
            Some((key, value)) => {
                self.pending = Some(value);
                seed.deserialize(NodeDe { node: key }).map(Some)
            }
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let value = self
            .pending
            .take()
            .ok_or_else(|| RulesSaveError::new("map value without a key"))?;
        seed.deserialize(NodeDe { node: value })
    }
}

struct UnitVariant {
    name: String,
}

impl<'de> EnumAccess<'de> for UnitVariant {
    type Error = RulesSaveError;
    type Variant = UnitOnly;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let name = seed.deserialize(NodeDe {
            node: Node::String(self.name),
        })?;
        Ok((name, UnitOnly))
    }
}

struct UnitOnly;

impl<'de> VariantAccess<'de> for UnitOnly {
    type Error = RulesSaveError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, _seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        Err(RulesSaveError::new("a unit enum variant has no payload"))
    }

    fn tuple_variant<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(RulesSaveError::new("a unit enum variant has no payload"))
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(RulesSaveError::new("a unit enum variant has no payload"))
    }
}

struct PayloadVariant {
    name: String,
    value: Node,
}

impl<'de> EnumAccess<'de> for PayloadVariant {
    type Error = RulesSaveError;
    type Variant = PayloadVariant;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let name = seed.deserialize(NodeDe {
            node: Node::String(self.name),
        })?;
        Ok((
            name,
            PayloadVariant {
                name: String::new(),
                value: self.value,
            },
        ))
    }
}

impl<'de> VariantAccess<'de> for PayloadVariant {
    type Error = RulesSaveError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        match self.value {
            Node::Null => Ok(()),
            Node::Seq(items) if items.is_empty() => Ok(()),
            Node::Map(entries) if entries.is_empty() => Ok(()),
            _ => Err(RulesSaveError::new("a unit enum variant has a payload")),
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        seed.deserialize(NodeDe { node: self.value })
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        de::Deserializer::deserialize_seq(NodeDe { node: self.value }, visitor)
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        de::Deserializer::deserialize_map(NodeDe { node: self.value }, visitor)
    }
}

/// A schema walk over every serde type a value of the root type reaches (RF-002, ADR-10613).
///
/// The walk drives `T::deserialize` many times with a deserializer that answers each struct, enum,
/// tuple and map with exactly one choice from a plan, and stops at the first decision past the
/// plan. A struct records its `FIELDS`, an enum its `VARIANTS` and a struct variant its fields; the
/// explorer then runs one plan per choice (a depth-first search). A struct, enum or variant is
/// expanded once, at its first wire path, so recursive and shared types end the search.
///
/// An internally tagged enum reaches `deserialize_any` instead. It is probed in place with the
/// same structured serde errors as `regia_core::schema` (ADR-8799): an empty map names the tag
/// (`missing_field`), an unknown tag value names the variants (`unknown_variant`), and a field index
/// sent twice beside a variant's tag names that field (`duplicate_field`), so `#[serde(default)]`
/// fields such as `WaveStart::AfterCleared`'s `delay_ticks` are named too. A field no simple value
/// fills is written `?`. No value of any session type is kept.
mod schema_walk {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt;
    use std::rc::Rc;

    use serde::Deserialize;
    use serde::de::{
        self, DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess, SeqAccess,
        VariantAccess, Visitor,
    };

    /// A tag value no enum uses, so the derive answers with `unknown_variant` and its `VARIANTS`.
    const UNKNOWN_TAG: &str = "\u{0}regia-rules-walk";
    /// Field indices probed per tagged variant (no derive struct is this wide).
    const MAX_FIELDS: u64 = 256;
    /// Longest sequence a probe value grows to while the derive asks for more elements.
    const MAX_SEQ: usize = 32;
    /// Runs before the walk gives up and marks the fingerprint incomplete.
    const MAX_RUNS: usize = 200_000;

    /// The serde error kinds the walk reads; `Stop` ends a run on purpose.
    #[derive(Debug, Clone, PartialEq)]
    enum WalkError {
        Stop,
        MissingField(&'static str),
        DuplicateField(&'static str),
        UnknownVariant(&'static [&'static str]),
        IndexPastEnd,
        Length,
        Other,
    }

    impl fmt::Display for WalkError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{self:?}")
        }
    }

    impl std::error::Error for WalkError {}

    impl de::Error for WalkError {
        fn custom<M: fmt::Display>(_msg: M) -> Self {
            Self::Other
        }
        fn missing_field(field: &'static str) -> Self {
            Self::MissingField(field)
        }
        fn duplicate_field(field: &'static str) -> Self {
            Self::DuplicateField(field)
        }
        fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Self {
            Self::UnknownVariant(expected)
        }
        fn invalid_value(unexp: de::Unexpected<'_>, _exp: &dyn de::Expected) -> Self {
            match unexp {
                de::Unexpected::Unsigned(_) => Self::IndexPastEnd,
                _ => Self::Other,
            }
        }
        fn invalid_length(_len: usize, _exp: &dyn de::Expected) -> Self {
            Self::Length
        }
    }

    type Outcome = Result<(), WalkError>;

    /// A simple value offered beside a tag for a variant field.
    #[derive(Debug, Clone, Copy)]
    enum Candidate {
        U64,
        Bool,
        Str,
        Seq(usize),
        Map,
        None,
        Unit,
        F64,
        I64,
    }

    const CANDIDATES: [Candidate; 9] = [
        Candidate::U64,
        Candidate::Bool,
        Candidate::Str,
        Candidate::Seq(0),
        Candidate::Map,
        Candidate::None,
        Candidate::Unit,
        Candidate::F64,
        Candidate::I64,
    ];

    /// Where an internally tagged enum's probe stands.
    #[derive(Debug, Clone)]
    enum Site {
        /// Send an empty map; the derive names the tag.
        Start {
            path: Rc<str>,
        },
        /// Send an unknown tag value; the derive names the variants.
        Tag {
            path: Rc<str>,
            tag: &'static str,
        },
        /// Name field `field` of variant `variant` with candidate `cand`.
        Fields {
            path: Rc<str>,
            tag: &'static str,
            variants: &'static [&'static str],
            variant: usize,
            field: u64,
            cand: usize,
            seq: usize,
            /// The string candidate: empty, then a nested unit enum's first variant name.
            text: &'static str,
        },
        Done,
    }

    #[derive(Default)]
    struct State {
        plan: Vec<usize>,
        pos: usize,
        stopped: bool,
        frontier: Option<usize>,
        expanded: BTreeSet<String>,
        lines: Vec<String>,
        sites: BTreeMap<String, Site>,
        probing: Option<String>,
        awaiting_body: bool,
        outcome: Option<Outcome>,
    }

    impl State {
        fn begin(&mut self, plan: &[usize]) {
            self.plan.clear();
            self.plan.extend_from_slice(plan);
            self.pos = 0;
            self.stopped = false;
            self.frontier = None;
            self.probing = None;
            self.awaiting_body = false;
            self.outcome = None;
        }

        /// The next choice of the plan, or `None` at the frontier (the run then stops).
        fn decide(
            &mut self,
            key: Option<String>,
            lines: impl FnOnce() -> Vec<String>,
            arity: usize,
        ) -> Option<usize> {
            if self.pos < self.plan.len() {
                self.pos += 1;
                return self.plan.get(self.pos - 1).copied();
            }
            let fresh = match key {
                Some(key) => self.expanded.insert(key),
                None => true,
            };
            if fresh {
                self.lines.extend(lines());
                self.frontier = Some(arity);
            } else {
                self.frontier = Some(0);
            }
            self.stopped = true;
            None
        }

        fn advance(&mut self, key: &str, outcome: Outcome) {
            let Some(site) = self.sites.get(key).cloned() else {
                return;
            };
            let next = match site {
                Site::Start { path } => match outcome {
                    Err(WalkError::MissingField(tag)) => Site::Tag { path, tag },
                    _ => Site::Done,
                },
                Site::Tag { path, tag } => match outcome {
                    Err(WalkError::UnknownVariant(variants)) => {
                        self.lines.push(format!("@tagged {path} tag={tag}"));
                        self.lines.extend(variants.iter().map(|name| (*name).to_owned()));
                        if variants.is_empty() {
                            Site::Done
                        } else {
                            Site::Fields {
                                path,
                                tag,
                                variants,
                                variant: 0,
                                field: 0,
                                cand: 0,
                                seq: 0,
                                text: "",
                            }
                        }
                    }
                    _ => Site::Done,
                },
                Site::Fields {
                    path,
                    tag,
                    variants,
                    variant,
                    field,
                    cand,
                    seq,
                    text,
                } => self.next_field(path, tag, variants, (variant, field, cand, seq, text), outcome),
                Site::Done => Site::Done,
            };
            self.sites.insert(key.to_owned(), next);
        }

        fn next_field(
            &mut self,
            path: Rc<str>,
            tag: &'static str,
            variants: &'static [&'static str],
            (variant, field, cand, seq, text): (usize, u64, usize, usize, &'static str),
            outcome: Outcome,
        ) -> Site {
            let header = |lines: &mut Vec<String>| {
                if field == 0 {
                    let name = variants.get(variant).copied().unwrap_or_default();
                    lines.push(format!("@variant {path}::{name}"));
                }
            };
            // (variant, field, cand, seq, text) of the next probe.
            let step = match outcome {
                Err(WalkError::DuplicateField(name)) => {
                    header(&mut self.lines);
                    self.lines.push(name.to_owned());
                    (variant, field + 1, 0, 0, "")
                }
                // The first candidate (a number) fits every numeric and optional field, and any
                // other field refuses it with a type error. Ignored, or refused as an index past
                // the end: the variant has no field here.
                Ok(()) | Err(WalkError::MissingField(_) | WalkError::IndexPastEnd) if cand == 0 => {
                    (variant + 1, 0, 0, 0, "")
                }
                Err(WalkError::Length)
                    if matches!(CANDIDATES.get(cand), Some(Candidate::Seq(_))) && seq < MAX_SEQ =>
                {
                    (variant, field, cand, seq + 1, "")
                }
                // A nested unit enum: offer its first variant name.
                Err(WalkError::UnknownVariant(names))
                    if matches!(CANDIDATES.get(cand), Some(Candidate::Str)) && text.is_empty() =>
                {
                    match names.first().copied() {
                        Some(first) if !first.is_empty() => (variant, field, cand, 0, first),
                        _ => (variant, field, cand + 1, 0, ""),
                    }
                }
                _ if cand + 1 < CANDIDATES.len() => (variant, field, cand + 1, 0, ""),
                _ => {
                    header(&mut self.lines);
                    self.lines.push("?".to_owned());
                    (variant, field + 1, 0, 0, "")
                }
            };
            let (variant, field, cand, seq, text) = if step.1 >= MAX_FIELDS {
                (step.0 + 1, 0, 0, 0, "")
            } else {
                step
            };
            if variant >= variants.len() {
                Site::Done
            } else {
                Site::Fields {
                    path,
                    tag,
                    variants,
                    variant,
                    field,
                    cand,
                    seq,
                    text,
                }
            }
        }
    }

    /// Runs the walk from `T` and returns the fingerprint lines.
    pub(super) fn walk<T: Deserialize<'static>>() -> Vec<String> {
        let state = RefCell::new(State::default());
        let mut stack: Vec<Vec<usize>> = vec![Vec::new()];
        let mut runs = 0usize;
        while let Some(plan) = stack.pop() {
            let frontier = loop {
                runs += 1;
                if runs > MAX_RUNS {
                    let mut state = state.into_inner();
                    state.lines.push("@incomplete".to_owned());
                    return state.lines;
                }
                state.borrow_mut().begin(&plan);
                let _ = T::deserialize(Tracer::root(&state));
                let mut st = state.borrow_mut();
                if let Some(key) = st.probing.take() {
                    let outcome = st.outcome.take().unwrap_or(Ok(()));
                    st.advance(&key, outcome);
                    continue;
                }
                break st.frontier.take();
            };
            if let Some(arity) = frontier {
                for choice in (0..arity).rev() {
                    let mut next = plan.clone();
                    next.push(choice);
                    stack.push(next);
                }
            }
        }
        state.into_inner().lines
    }

    /// One position in the walk: explore (follow the plan) or fill (answer with a plain value).
    #[derive(Clone)]
    struct Tracer<'s> {
        state: &'s RefCell<State>,
        fill: bool,
        path: Rc<str>,
    }

    impl<'s> Tracer<'s> {
        fn root(state: &'s RefCell<State>) -> Self {
            Self {
                state,
                fill: false,
                path: Rc::from("$"),
            }
        }

        fn at(&self, path: String) -> Self {
            Self {
                state: self.state,
                fill: self.fill,
                path: Rc::from(path),
            }
        }

        fn filling(&self) -> Self {
            Self {
                state: self.state,
                fill: true,
                path: Rc::clone(&self.path),
            }
        }

        fn stopped(&self) -> bool {
            self.state.borrow().stopped
        }

        /// Called with a child's result: a tagged probe's body ends here and the run stops.
        fn child<R>(&self, result: Result<R, WalkError>) -> Result<R, WalkError> {
            let mut st = self.state.borrow_mut();
            if st.awaiting_body {
                st.awaiting_body = false;
                st.outcome = Some(result.as_ref().map(|_| ()).map_err(Clone::clone));
                st.stopped = true;
                return Err(WalkError::Stop);
            }
            result
        }

        fn decide(
            &self,
            key: Option<String>,
            lines: impl FnOnce() -> Vec<String>,
            arity: usize,
        ) -> Option<usize> {
            self.state.borrow_mut().decide(key, lines, arity)
        }

        fn probe_any<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            let key = Expecting(&visitor).to_string();
            let site = {
                let mut st = self.state.borrow_mut();
                if st.pos < st.plan.len() {
                    None
                } else {
                    Some(
                        st.sites
                            .entry(key.clone())
                            .or_insert_with(|| Site::Start {
                                path: Rc::clone(&self.path),
                            })
                            .clone(),
                    )
                }
            };
            let entries = match site {
                None => return visitor.visit_unit(),
                Some(Site::Done) => {
                    let mut st = self.state.borrow_mut();
                    st.frontier = Some(0);
                    st.stopped = true;
                    return Err(WalkError::Stop);
                }
                Some(Site::Start { .. }) => Vec::new(),
                Some(Site::Tag { tag, .. }) => vec![(Probe::Str(tag), Probe::Str(UNKNOWN_TAG))],
                Some(Site::Fields {
                    tag,
                    variants,
                    variant,
                    field,
                    cand,
                    seq,
                    text,
                    ..
                }) => {
                    let name = variants.get(variant).copied().unwrap_or_default();
                    let value = match CANDIDATES.get(cand).copied() {
                        Some(Candidate::Seq(_)) => Probe::Cand(Candidate::Seq(seq)),
                        Some(Candidate::Str) => Probe::Str(text),
                        Some(other) => Probe::Cand(other),
                        None => Probe::Cand(Candidate::Unit),
                    };
                    vec![
                        (Probe::Str(tag), Probe::Str(name)),
                        (Probe::Index(field), value),
                        (Probe::Index(field), value),
                    ]
                }
            };
            self.state.borrow_mut().probing = Some(key);
            let result = visitor.visit_map(ProbeMap { entries, next: 0 });
            let mut st = self.state.borrow_mut();
            match result {
                Ok(value) => {
                    st.awaiting_body = true;
                    Ok(value)
                }
                Err(error) => {
                    st.outcome = Some(Err(error));
                    st.stopped = true;
                    Err(WalkError::Stop)
                }
            }
        }
    }

    struct Expecting<'v, V>(&'v V);

    impl<'de, V: Visitor<'de>> fmt::Display for Expecting<'_, V> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.expecting(f)
        }
    }

    macro_rules! leaf {
        ($($method:ident => $visit:ident($($value:expr)?);)*) => {
            $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
                if self.stopped() {
                    return Err(WalkError::Stop);
                }
                visitor.$visit($($value)?)
            })*
        };
    }

    impl<'de> Deserializer<'de> for Tracer<'_> {
        type Error = WalkError;

        fn is_human_readable(&self) -> bool {
            false
        }

        leaf! {
            deserialize_bool => visit_bool(false);
            deserialize_i8 => visit_i8(0);
            deserialize_i16 => visit_i16(0);
            deserialize_i32 => visit_i32(0);
            deserialize_i64 => visit_i64(0);
            deserialize_u8 => visit_u8(0);
            deserialize_u16 => visit_u16(0);
            deserialize_u32 => visit_u32(0);
            deserialize_u64 => visit_u64(0);
            deserialize_f32 => visit_f32(0.0);
            deserialize_f64 => visit_f64(0.0);
            deserialize_char => visit_char('a');
            deserialize_str => visit_str("");
            deserialize_string => visit_str("");
            deserialize_bytes => visit_bytes(&[]);
            deserialize_byte_buf => visit_bytes(&[]);
            deserialize_unit => visit_unit();
            deserialize_identifier => visit_str("");
            deserialize_ignored_any => visit_unit();
        }

        fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            visitor.visit_i128(0)
        }

        fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            visitor.visit_u128(0)
        }

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            if self.fill {
                return visitor.visit_unit();
            }
            self.probe_any(visitor)
        }

        fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            if self.fill {
                return visitor.visit_none();
            }
            let parent = self.clone();
            parent.child(visitor.visit_some(self))
        }

        fn deserialize_unit_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            visitor.visit_unit()
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            let parent = self.clone();
            parent.child(visitor.visit_newtype_struct(self))
        }

        fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            let len = usize::from(!self.fill);
            visitor.visit_seq(TupleSeq {
                tracer: self,
                len,
                next: 0,
                explore: Some(0),
            })
        }

        fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, WalkError> {
            self.tuple(None, len, visitor)
        }

        fn deserialize_tuple_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            self.tuple(Some(format!("tuple {name}/{len}")), len, visitor)
        }

        fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            if self.fill {
                return visitor.visit_map(EntryMap {
                    entry: None,
                    value: None,
                });
            }
            let Some(choice) = self.decide(None, Vec::new, 2) else {
                return Err(WalkError::Stop);
            };
            let key = self.at(format!("{}{{k}}", self.path));
            let value = self.at(format!("{}{{v}}", self.path));
            let (key, value) = if choice == 0 {
                (key, value.filling())
            } else {
                (key.filling(), value)
            };
            visitor.visit_map(EntryMap {
                entry: Some(key),
                value: Some(value),
            })
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            if self.fill {
                return visitor.visit_map(FieldMap {
                    tracer: self,
                    fields,
                    next: 0,
                    only: None,
                });
            }
            let path = Rc::clone(&self.path);
            let lines = || {
                let mut lines = vec![format!("@struct {path}")];
                lines.extend(fields.iter().map(|field| (*field).to_owned()));
                lines
            };
            let Some(choice) = self.decide(
                Some(format!("struct {name}:{}", fields.join(","))),
                lines,
                fields.len(),
            ) else {
                return Err(WalkError::Stop);
            };
            visitor.visit_map(FieldMap {
                tracer: self,
                fields,
                next: 0,
                only: Some(choice),
            })
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            name: &'static str,
            variants: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            let choice = if self.fill {
                0
            } else {
                let path = Rc::clone(&self.path);
                let lines = || {
                    let mut lines = vec![format!("@enum {path}")];
                    lines.extend(variants.iter().map(|variant| (*variant).to_owned()));
                    lines
                };
                match self.decide(
                    Some(format!("enum {name}:{}", variants.join(","))),
                    lines,
                    variants.len(),
                ) {
                    Some(choice) => choice,
                    None => return Err(WalkError::Stop),
                }
            };
            let Some(variant) = variants.get(choice).copied() else {
                return Err(WalkError::Other);
            };
            visitor.visit_enum(OneVariant {
                tracer: self,
                name,
                variant,
            })
        }
    }

    impl Tracer<'_> {
        fn tuple<'de, V: Visitor<'de>>(
            self,
            key: Option<String>,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            if self.stopped() {
                return Err(WalkError::Stop);
            }
            let explore = if self.fill || len == 0 {
                None
            } else {
                match self.decide(key, Vec::new, len) {
                    Some(choice) => Some(choice),
                    None => return Err(WalkError::Stop),
                }
            };
            visitor.visit_seq(TupleSeq {
                tracer: self,
                len,
                next: 0,
                explore,
            })
        }
    }

    /// A sequence of `len` elements; element `explore` follows the plan, the others fill.
    struct TupleSeq<'s> {
        tracer: Tracer<'s>,
        len: usize,
        next: usize,
        explore: Option<usize>,
    }

    impl<'de> SeqAccess<'de> for TupleSeq<'_> {
        type Error = WalkError;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, WalkError> {
            if self.next >= self.len {
                return Ok(None);
            }
            let index = self.next;
            self.next += 1;
            let element = if !self.tracer.fill && self.explore == Some(index) {
                self.tracer.clone()
            } else {
                self.tracer.filling()
            };
            self.tracer.child(seed.deserialize(element)).map(Some)
        }

        fn size_hint(&self) -> Option<usize> {
            Some(self.len - self.next)
        }
    }

    /// A struct's fields: all of them (fill) or the one the plan chose (explore).
    struct FieldMap<'s> {
        tracer: Tracer<'s>,
        fields: &'static [&'static str],
        next: usize,
        only: Option<usize>,
    }

    impl FieldMap<'_> {
        /// The field the next key names, if any.
        fn field_at(&self, step: usize) -> Option<&'static str> {
            match self.only {
                Some(only) if step == 0 => self.fields.get(only).copied(),
                Some(_) => None,
                None => self.fields.get(step).copied(),
            }
        }
    }

    impl<'de> MapAccess<'de> for FieldMap<'_> {
        type Error = WalkError;

        fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, WalkError> {
            let Some(field) = self.field_at(self.next) else {
                return Ok(None);
            };
            self.next += 1;
            seed.deserialize(IntoDeserializer::<WalkError>::into_deserializer(field))
                .map(Some)
        }

        fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, WalkError> {
            let field = self.field_at(self.next.saturating_sub(1)).unwrap_or_default();
            let child = self.tracer.at(format!("{}.{field}", self.tracer.path));
            self.tracer.child(seed.deserialize(child))
        }
    }

    /// One map entry (explore) or none (fill).
    struct EntryMap<'s> {
        entry: Option<Tracer<'s>>,
        value: Option<Tracer<'s>>,
    }

    impl<'de> MapAccess<'de> for EntryMap<'_> {
        type Error = WalkError;

        fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, WalkError> {
            match self.entry.take() {
                Some(key) => {
                    let parent = key.clone();
                    parent.child(seed.deserialize(key)).map(Some)
                }
                None => Ok(None),
            }
        }

        fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, WalkError> {
            match self.value.take() {
                Some(value) => {
                    let parent = value.clone();
                    parent.child(seed.deserialize(value))
                }
                None => Err(WalkError::Other),
            }
        }
    }

    /// The chosen variant of an externally tagged enum.
    struct OneVariant<'s> {
        tracer: Tracer<'s>,
        name: &'static str,
        variant: &'static str,
    }

    impl<'de> EnumAccess<'de> for OneVariant<'_> {
        type Error = WalkError;
        type Variant = Self;

        fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), WalkError> {
            let value = seed.deserialize(IntoDeserializer::<WalkError>::into_deserializer(self.variant))?;
            Ok((value, self))
        }
    }

    impl<'de> VariantAccess<'de> for OneVariant<'_> {
        type Error = WalkError;

        fn unit_variant(self) -> Result<(), WalkError> {
            Ok(())
        }

        fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, WalkError> {
            let child = self.tracer.at(format!("{}::{}", self.tracer.path, self.variant));
            self.tracer.child(seed.deserialize(child))
        }

        fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, WalkError> {
            let key = format!("tuplevariant {}::{}/{len}", self.name, self.variant);
            let child = self.tracer.at(format!("{}::{}", self.tracer.path, self.variant));
            child.tuple(Some(key), len, visitor)
        }

        fn struct_variant<V: Visitor<'de>>(
            self,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, WalkError> {
            let child = self.tracer.at(format!("{}::{}", self.tracer.path, self.variant));
            if child.fill {
                return visitor.visit_map(FieldMap {
                    tracer: child,
                    fields,
                    next: 0,
                    only: None,
                });
            }
            let path = Rc::clone(&child.path);
            let lines = || {
                let mut lines = vec![format!("@variant {path}")];
                lines.extend(fields.iter().map(|field| (*field).to_owned()));
                lines
            };
            let key = format!("variant {}::{}:{}", self.name, self.variant, fields.join(","));
            let Some(choice) = child.decide(Some(key), lines, fields.len()) else {
                return Err(WalkError::Stop);
            };
            visitor.visit_map(FieldMap {
                tracer: child,
                fields,
                next: 0,
                only: Some(choice),
            })
        }
    }

    /// A key or value in a tagged probe map.
    #[derive(Debug, Clone, Copy)]
    enum Probe {
        Str(&'static str),
        Index(u64),
        Cand(Candidate),
    }

    struct ProbeMap {
        entries: Vec<(Probe, Probe)>,
        next: usize,
    }

    impl<'de> MapAccess<'de> for ProbeMap {
        type Error = WalkError;

        fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, WalkError> {
            match self.entries.get(self.next) {
                Some((key, _)) => seed.deserialize(ProbeDe(*key)).map(Some),
                None => Ok(None),
            }
        }

        fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, WalkError> {
            let value = self.entries.get(self.next).map(|(_, value)| *value);
            self.next += 1;
            match value {
                Some(value) => seed.deserialize(ProbeDe(value)),
                None => Err(WalkError::Other),
            }
        }

        fn size_hint(&self) -> Option<usize> {
            Some(self.entries.len().saturating_sub(self.next))
        }
    }

    /// Answers every request with the probe's one value.
    struct ProbeDe(Probe);

    impl<'de> Deserializer<'de> for ProbeDe {
        type Error = WalkError;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WalkError> {
            match self.0 {
                Probe::Str(text) => visitor.visit_str(text),
                Probe::Index(index) => visitor.visit_u64(index),
                Probe::Cand(Candidate::U64) => visitor.visit_u64(0),
                Probe::Cand(Candidate::Bool) => visitor.visit_bool(false),
                Probe::Cand(Candidate::Str) => visitor.visit_str(""),
                Probe::Cand(Candidate::Seq(len)) => visitor.visit_seq(ZeroSeq { left: len }),
                Probe::Cand(Candidate::Map) => visitor.visit_map(ProbeMap {
                    entries: Vec::new(),
                    next: 0,
                }),
                Probe::Cand(Candidate::None) => visitor.visit_none(),
                Probe::Cand(Candidate::Unit) => visitor.visit_unit(),
                Probe::Cand(Candidate::F64) => visitor.visit_f64(0.0),
                Probe::Cand(Candidate::I64) => visitor.visit_i64(0),
            }
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    /// `left` zeros.
    struct ZeroSeq {
        left: usize,
    }

    impl<'de> SeqAccess<'de> for ZeroSeq {
        type Error = WalkError;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, WalkError> {
            if self.left == 0 {
                return Ok(None);
            }
            self.left -= 1;
            seed.deserialize(ProbeDe(Probe::Cand(Candidate::U64))).map(Some)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::match_flow::FlowSettings;
    use crate::mode::MatchMode;
    use crate::playlist::PlaylistEntry;
    use crate::session::{MatchSession, SessionSettings};
    use crate::teams::TeamSwitch;

    #[test]
    fn match_session_rules_state_round_trips() {
        let mut session = MatchSession::new(SessionSettings {
            flow: FlowSettings {
                start_delay_ticks: 2,
                ..FlowSettings::default()
            },
            ..SessionSettings::default()
        });
        session.playlist.set(vec![PlaylistEntry::new("harbor", "ctf")]);
        session.teams.switch = TeamSwitch::WhenUnbalancedBy(2);
        session.rule_modes.insert("ctf".into(), MatchMode::CaptureTheFlag);
        let bytes = encode_match_session(&session).expect("encode");
        let again = encode_match_session(&session).expect("encode again");
        assert_eq!(bytes, again, "the rules section is canonical");
        let back = decode_match_session(&bytes).expect("decode");
        assert_eq!(back, session);
        let mut damaged = bytes.clone();
        let last = damaged.last_mut().expect("the encoded session is not empty");
        *last ^= 0xff;
        assert!(
            decode_match_session(&damaged).is_err(),
            "a damaged postcard tree is refused"
        );
    }

    #[test]
    fn rules_state_fingerprint_names_nested_wire_fields() {
        // `cargo xtask check-formats` hashes this string. A field of `MatchFlow` is on the
        // rules-section wire, so a rename or a new field has to move the hash.
        let fp = rules_state_schema_fingerprint();
        assert!(
            fp.lines().any(|line| line == "flow"),
            "the root field list is missing:\n{fp}"
        );
        assert!(
            fp.lines().any(|line| line == "paused_for_ticks"),
            "MatchFlow::paused_for_ticks is on the wire and absent from the fingerprint:\n{fp}"
        );
    }

    #[test]
    fn rules_state_fingerprint_names_every_nested_wire_name() {
        // `cargo xtask check-formats` hashes this string. A rename inside a session struct
        // or an internally tagged variant has to move the hash. The hand list names
        // `MatchFlow` and misses these wire names:
        // - `ZoneRules::since_rotate` (the struct is not listed)
        // - `SpawnPolicy::Scored`'s `enemy_cap` (sits beside the tag)
        // - `ZoneMode::Hardpoint`'s `rotate_ticks`
        // - `WaveStart::AfterCleared`'s `delay_ticks`
        // - `MatchMode` / `ZoneMode` variant `domination`
        let fp = rules_state_schema_fingerprint();
        for name in [
            "since_rotate",
            "enemy_cap",
            "rotate_ticks",
            "delay_ticks",
            "domination",
        ] {
            assert!(
                wire_name_present(&fp, name),
                "{name} is on the rules-section wire and absent from the fingerprint:\n{fp}"
            );
        }
    }

    fn wire_name_present(fingerprint: &str, name: &str) -> bool {
        fingerprint
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|part| part == name)
    }

    /// The hand list the fingerprint used before the walk (RF-002). The walk must still name every
    /// field of every type on it.
    fn hand_listed_wire_fields() -> Vec<String> {
        let mut lines = Vec::new();
        append_wire_fields::<MatchSession>(&mut lines);
        append_wire_fields::<crate::match_flow::MatchFlow>(&mut lines);
        append_wire_fields::<crate::match_flow::FlowSettings>(&mut lines);
        append_wire_fields::<crate::match_flow::JoinAsk>(&mut lines);
        append_wire_fields::<crate::match_flow::SeatPauseUse>(&mut lines);
        append_wire_fields::<crate::match_flow::SeatId>(&mut lines);
        append_wire_fields::<crate::phases::PhaseSettings>(&mut lines);
        append_wire_fields::<crate::phases::RoundSettings>(&mut lines);
        append_wire_fields::<crate::phases::PhaseState>(&mut lines);
        append_wire_fields::<crate::phases::SideBase>(&mut lines);
        append_wire_fields::<crate::phases::TeamPresence>(&mut lines);
        append_wire_fields::<crate::phases::ReportedEnd>(&mut lines);
        append_wire_fields::<crate::playlist::Playlist>(&mut lines);
        append_wire_fields::<crate::playlist::PlaylistEntry>(&mut lines);
        append_wire_fields::<crate::objective::ObjectiveBoard>(&mut lines);
        append_wire_fields::<crate::objective::ObjectiveSettings>(&mut lines);
        append_wire_fields::<crate::objective::Objective>(&mut lines);
        append_wire_fields::<crate::objective::HillVolume>(&mut lines);
        append_wire_fields::<crate::zones::Zone>(&mut lines);
        append_wire_fields::<crate::zones::ZoneSettings>(&mut lines);
        append_wire_fields::<crate::series::SeriesState>(&mut lines);
        append_wire_fields::<crate::series::RoundResult>(&mut lines);
        append_wire_fields::<crate::map_vote::ServerMaps>(&mut lines);
        append_wire_fields::<crate::map_vote::MapVote>(&mut lines);
        append_wire_fields::<crate::end_stats::MatchEndLedger>(&mut lines);
        append_wire_fields::<crate::end_stats::TimelineEvent>(&mut lines);
        append_wire_fields::<crate::win_condition::WinRuleState>(&mut lines);
        append_wire_fields::<crate::teams::TeamRules>(&mut lines);
        append_wire_fields::<crate::teams::TeamDef>(&mut lines);
        append_wire_fields::<crate::teams::LedgerBook>(&mut lines);
        append_wire_fields::<crate::teams::PlayerLedger>(&mut lines);
        append_wire_fields::<crate::teams::Hit>(&mut lines);
        append_wire_fields::<crate::teams::ContributionList>(&mut lines);
        append_wire_fields::<crate::teams::SeatGeneration>(&mut lines);
        append_wire_fields::<crate::teams::SeatMove>(&mut lines);
        append_wire_fields::<crate::spawn::RespawnRules>(&mut lines);
        append_wire_fields::<crate::spawn::TeamRespawn>(&mut lines);
        append_wire_fields::<crate::spawn::RespawnBook>(&mut lines);
        append_wire_fields::<crate::spawn::PendingRespawn>(&mut lines);
        append_wire_fields::<crate::spawn::SeatLivesLeft>(&mut lines);
        append_wire_fields::<crate::spawn::SpawnState>(&mut lines);
        append_wire_fields::<crate::spawn::SpawnKey>(&mut lines);
        append_wire_fields::<crate::spawn::SpawnUse>(&mut lines);
        append_wire_fields::<crate::waves::CoopWaves>(&mut lines);
        append_wire_fields::<crate::waves::WaveSettings>(&mut lines);
        append_wire_fields::<crate::waves::WaveState>(&mut lines);
        append_wire_fields::<crate::waves::WaveProgress>(&mut lines);
        append_wire_fields::<crate::waves::WaveRow>(&mut lines);
        append_wire_fields::<crate::waves::WaveGroup>(&mut lines);
        append_wire_fields::<crate::waves::DifficultyRow>(&mut lines);
        append_wire_fields::<crate::waves::CoopEnd>(&mut lines);
        append_wire_fields::<crate::race::Race>(&mut lines);
        append_wire_fields::<crate::race::RaceSettings>(&mut lines);
        append_wire_fields::<crate::race::RaceState>(&mut lines);
        append_wire_fields::<crate::race::Checkpoint>(&mut lines);
        append_wire_fields::<crate::race::RacerProgress>(&mut lines);
        append_wire_fields::<crate::race::Standing>(&mut lines);
        append_wire_fields::<crate::race::Fraction>(&mut lines);
        append_wire_fields::<crate::zone::ZoneSchedule>(&mut lines);
        append_wire_fields::<crate::zone::ZonePhase>(&mut lines);
        append_wire_fields::<crate::zone::ZoneState>(&mut lines);
        append_wire_fields::<crate::zone::ZoneCircle>(&mut lines);
        append_wire_fields::<crate::elimination::EliminationRules>(&mut lines);
        append_wire_fields::<crate::elimination::Alliance>(&mut lines);
        append_wire_fields::<crate::elimination::EliminationBook>(&mut lines);
        append_wire_fields::<crate::elimination::TeamOut>(&mut lines);
        append_wire_fields::<crate::elimination::Placement>(&mut lines);
        append_wire_fields::<crate::victory::VictoryRules>(&mut lines);
        append_wire_fields::<crate::victory::SurrenderRules>(&mut lines);
        append_wire_fields::<crate::victory::VictoryState>(&mut lines);
        append_wire_fields::<crate::victory::TaggedCount>(&mut lines);
        append_wire_fields::<crate::victory::HoldRow>(&mut lines);
        append_wire_fields::<crate::victory::ScoreRow>(&mut lines);
        append_wire_fields::<crate::victory::SurrenderBallot>(&mut lines);
        append_wire_fields::<crate::victory::SurrenderCooldown>(&mut lines);
        append_wire_fields::<crate::session::CurrentRow>(&mut lines);
        append_wire_fields::<crate::session::MatchEnd>(&mut lines);
        append_wire_fields::<regia_detsim::rng::DetRng>(&mut lines);
        append_wire_fields::<regia_detsim::rng::DetRngParts>(&mut lines);
        lines
    }

    #[test]
    fn the_walk_names_every_field_the_old_hand_list_named() {
        let fp = rules_state_schema_fingerprint();
        let names: std::collections::BTreeSet<&str> = fp.lines().collect();
        let missing: Vec<String> = hand_listed_wire_fields()
            .into_iter()
            .filter(|name| !names.contains(name.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "the walk lost hand-listed wire names {missing:?}:\n{fp}"
        );
        assert!(
            !fp.lines().any(|line| line == "@incomplete"),
            "the walk hit its run cap:\n{fp}"
        );
    }

    #[test]
    fn the_walk_is_deterministic() {
        assert_eq!(rules_state_schema_fingerprint(), rules_state_schema_fingerprint());
    }

    fn assert_wire_name(name: &str) {
        let fp = rules_state_schema_fingerprint();
        assert!(
            fp.lines().any(|line| line == name),
            "{name} is on the rules-section wire and has no line of its own in the fingerprint:\n{fp}"
        );
    }

    #[test]
    fn rules_state_fingerprint_names_since_rotate() {
        // `ZoneRules` (on `ObjectiveBoard::zone_rules`) was not on the hand list.
        assert_wire_name("since_rotate");
    }

    #[test]
    fn rules_state_fingerprint_names_enemy_cap() {
        // `SpawnPolicy::Scored(SpawnWeights)` is internally tagged: the weights sit beside `kind`.
        assert_wire_name("enemy_cap");
    }

    #[test]
    fn rules_state_fingerprint_names_rotate_ticks() {
        // `ZoneMode::Hardpoint { rotate_ticks, .. }` is a struct variant of an internally tagged enum.
        assert_wire_name("rotate_ticks");
    }

    #[test]
    fn rules_state_fingerprint_names_delay_ticks() {
        // `WaveStart::AfterCleared { delay_ticks }` is `#[serde(default)]`: no `missing_field`
        // ever names it, so the probe has to.
        assert_wire_name("delay_ticks");
    }

    #[test]
    fn rules_state_fingerprint_names_domination() {
        // A variant name of the internally tagged `ZoneMode` (and of `MatchMode`).
        assert_wire_name("domination");
    }

    #[test]
    fn rules_state_fingerprint_names_internal_tags() {
        let fp = rules_state_schema_fingerprint();
        assert!(
            fp.lines()
                .any(|line| line.starts_with("@tagged ") && line.ends_with(" tag=kind")),
            "no internally tagged enum was walked:\n{fp}"
        );
    }

    /// A section nested deeper than any session is refused with an error instead of running out of
    /// stack, and the bound leaves a real session far below it.
    #[test]
    fn a_deeply_nested_section_is_refused() {
        let nested = |levels: usize| {
            let mut node = Node::Null;
            for _ in 0..levels {
                node = Node::Seq(vec![node]);
            }
            postcard::to_stdvec(&node).expect("encode")
        };
        for levels in [0, 1, MAX_NODE_DEPTH - 1] {
            assert!(postcard::from_bytes::<Node>(&nested(levels)).is_ok(), "{levels}");
        }
        assert!(postcard::from_bytes::<Node>(&nested(MAX_NODE_DEPTH)).is_err());

        // A sequence of one element per two bytes, too deep to build as a value first.
        let mut bytes = [9, 1].repeat(1_000_000);
        bytes.push(0);
        assert!(decode_match_session(&bytes).is_err());

        fn depth(node: &Node) -> usize {
            1 + match node {
                Node::Seq(items) => items.iter().map(depth).max().unwrap_or(0),
                Node::Map(entries) => entries
                    .iter()
                    .map(|(key, value)| depth(key).max(depth(value)))
                    .max()
                    .unwrap_or(0),
                _ => 0,
            }
        }
        let session = MatchSession::default().serialize(NodeSer).expect("nodes");
        assert!(depth(&session) * 4 < MAX_NODE_DEPTH, "{}", depth(&session));
    }
}
