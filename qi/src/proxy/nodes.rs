//! Values passed to and read from C++ libqi objects in place, as flat lists of [`Node`]s.
//!
//! A value crosses the C boundary of the in-process calls
//! ([`qi::module::naoqi::InProcess`](crate::module::naoqi::InProcess)) as its nodes in pre-order:
//! a list node is followed by its items, a map node by its keys and values, a dynamic node by its
//! content. Scalars are in the node; strings and raw buffers are pointers and lengths, borrowed
//! from the Rust argument, or from the C++ result while it lives: no value is encoded.
//! [`ToCppValue`] writes the nodes of an argument, [`FromCppValue`] reads a result: both are
//! implemented for qi's [`Value`] and for the plain Rust types.

#![allow(unsafe_code)]

use crate::{value::Value, Error, Result};
use std::{collections::BTreeMap, ffi::c_void, marker::PhantomData};

/// The kinds of [`Node`]s.
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Kind {
    Void = 0,
    Bool = 1,
    Int = 2,
    UInt = 3,
    Float = 4,
    String = 5,
    Raw = 6,
    List = 7,
    Map = 8,
    Tuple = 9,
    Dynamic = 10,
    Object = 11,
    Other = 12,
}

impl Kind {
    fn of(code: i32) -> Self {
        match code {
            0 => Self::Void,
            1 => Self::Bool,
            2 => Self::Int,
            3 => Self::UInt,
            4 => Self::Float,
            5 => Self::String,
            6 => Self::Raw,
            7 => Self::List,
            8 => Self::Map,
            9 => Self::Tuple,
            10 => Self::Dynamic,
            11 => Self::Object,
            _ => Self::Other,
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Void => "nothing",
            Self::Bool => "a bool",
            Self::Int | Self::UInt => "an int",
            Self::Float => "a float",
            Self::String => "a string",
            Self::Raw => "a raw buffer",
            Self::List => "a list",
            Self::Map => "a map",
            Self::Tuple => "a tuple",
            Self::Dynamic => "a dynamic value",
            Self::Object => "an object",
            Self::Other => "a value of another kind",
        })
    }
}

/// One node of a value crossing the C boundary (`QiRsNode` of `cpp/naoqi_in_process.cpp`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Node {
    kind: i32,
    /// ints: their size in bits; floats: 32 or 64
    bits: i32,
    /// bools and ints (unsigned ones as their bits)
    i: i64,
    f: f64,
    /// the bytes of a string or raw buffer
    data: *const c_void,
    /// bytes of a string or raw buffer; items of a list or tuple; pairs of a map
    len: usize,
}

impl Node {
    pub(crate) fn new(kind: Kind) -> Self {
        Self { kind: kind as i32, bits: 0, i: 0, f: 0.0, data: std::ptr::null(), len: 0 }
    }

    /// Its kind.
    pub fn kind(&self) -> Kind {
        Kind::of(self.kind)
    }
}

/// The nodes of arguments, borrowing their strings and buffers for `'a`.
pub struct Nodes<'a> {
    nodes: Vec<Node>,
    _borrow: PhantomData<&'a [u8]>,
}

#[cfg_attr(not(feature = "module"), allow(dead_code))]
#[allow(missing_docs)]
impl<'a> Nodes<'a> {
    pub(crate) fn new() -> Self {
        Self { nodes: Vec::new(), _borrow: PhantomData }
    }

    fn push(&mut self, node: Node) {
        self.nodes.push(node);
    }

    pub fn unit(&mut self) {
        self.push(Node::new(Kind::Void));
    }
    pub fn bool(&mut self, value: bool) {
        self.push(Node { i: value.into(), ..Node::new(Kind::Bool) });
    }
    pub fn int(&mut self, value: i64, bits: i32) {
        self.push(Node { i: value, bits, ..Node::new(Kind::Int) });
    }
    pub fn uint(&mut self, value: u64, bits: i32) {
        self.push(Node { i: value as i64, bits, ..Node::new(Kind::UInt) });
    }
    pub fn float(&mut self, value: f64, bits: i32) {
        self.push(Node { f: value, bits, ..Node::new(Kind::Float) });
    }
    pub fn string(&mut self, value: &'a [u8]) {
        self.push(Node { data: value.as_ptr().cast(), len: value.len(), ..Node::new(Kind::String) });
    }
    pub fn raw(&mut self, value: &'a [u8]) {
        self.push(Node { data: value.as_ptr().cast(), len: value.len(), ..Node::new(Kind::Raw) });
    }
    /// A list of `len` items, written next.
    pub fn list(&mut self, len: usize) {
        self.push(Node { len, ..Node::new(Kind::List) });
    }
    /// A map of `len` pairs, written next: key, value, key, value...
    pub fn map(&mut self, len: usize) {
        self.push(Node { len, ..Node::new(Kind::Map) });
    }
    /// A tuple of `len` items, written next.
    pub fn tuple(&mut self, len: usize) {
        self.push(Node { len, ..Node::new(Kind::Tuple) });
    }

    pub(crate) fn as_slice(&self) -> &[Node] {
        &self.nodes
    }

    /// The nodes with their strings and buffers copied, to cross threads.
    pub(crate) fn into_owned(self) -> OwnedNodes {
        let mut bytes = Vec::new();
        let mut nodes = self.nodes;
        let mut spans = Vec::new();
        for (i, node) in nodes.iter_mut().enumerate() {
            if matches!(node.kind(), Kind::String | Kind::Raw) && node.len > 0 {
                // SAFETY: borrowed from the arguments, alive for 'a.
                let slice = unsafe { std::slice::from_raw_parts(node.data.cast::<u8>(), node.len) };
                spans.push((i, bytes.len()));
                bytes.extend_from_slice(slice);
            }
            if matches!(node.kind(), Kind::String | Kind::Raw) {
                node.data = std::ptr::null();
            }
        }
        OwnedNodes { nodes, bytes, spans }
    }
}

#[cfg_attr(not(feature = "module"), allow(dead_code))]
/// [`Nodes`] owning their bytes.
pub(crate) struct OwnedNodes {
    nodes: Vec<Node>,
    bytes: Vec<u8>,
    spans: Vec<(usize, usize)>,
}

// SAFETY: the pointers of the nodes are null until `nodes` points them into `bytes`.
unsafe impl Send for OwnedNodes {}

#[cfg_attr(not(feature = "module"), allow(dead_code))]
impl OwnedNodes {
    pub(crate) fn nodes(&self) -> Vec<Node> {
        let mut nodes = self.nodes.clone();
        for &(i, offset) in &self.spans {
            nodes[i].data = self.bytes[offset..].as_ptr().cast();
        }
        nodes
    }
}

/// Reads the nodes of a result, in pre-order; the dynamic wrappers are seen only by readers
/// that ask for them ([`Reader::next_raw`]).
pub struct Reader<'a> {
    nodes: &'a [Node],
}

#[cfg_attr(not(feature = "module"), allow(dead_code))]
impl<'a> Reader<'a> {
    pub(crate) fn new(nodes: &'a [Node]) -> Self {
        Self { nodes }
    }

    /// The next node, dynamic wrappers included.
    pub fn next_raw(&mut self) -> Result<Node> {
        let (first, rest) =
            self.nodes.split_first().ok_or_else(|| Error::from("a value ends too early"))?;
        self.nodes = rest;
        Ok(*first)
    }

    /// The next node, past its dynamic wrappers.
    pub fn next(&mut self) -> Result<Node> {
        loop {
            let node = self.next_raw()?;
            if node.kind() != Kind::Dynamic {
                return Ok(node);
            }
        }
    }

    /// The kind of the next node, past its dynamic wrappers, without reading it.
    pub fn peek(&self) -> Result<Kind> {
        Reader { nodes: self.nodes }.next().map(|node| node.kind())
    }

    /// The bytes of a string or raw node.
    pub fn bytes(&self, node: &Node) -> &'a [u8] {
        if node.data.is_null() || node.len == 0 {
            &[]
        } else {
            // SAFETY: the bytes of the result, alive while it is ('a).
            unsafe { std::slice::from_raw_parts(node.data.cast(), node.len) }
        }
    }

    /// Skips the rest of a value whose head is `node`.
    pub fn skip_children(&mut self, node: &Node) -> Result<()> {
        let children = match node.kind() {
            Kind::List | Kind::Tuple => node.len,
            Kind::Map => node.len * 2,
            Kind::Dynamic => 1,
            _ => 0,
        };
        for _ in 0..children {
            let child = self.next_raw()?;
            self.skip_children(&child)?;
        }
        Ok(())
    }
}

/// A Rust value passed to a method in place: written as [`Node`]s.
pub trait ToCppValue {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()>;
}

/// A Rust value read from the result of a method in place.
pub trait FromCppValue: Sized {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self>;
}

fn unexpected<T>(expected: &str, found: Kind) -> Result<T> {
    Err(format!("{found} where {expected} was expected").into())
}

// --- ToCppValue ---

impl<T: ToCppValue + ?Sized> ToCppValue for &T {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        (**self).to_cpp(out)
    }
}

impl<T: ToCppValue + ?Sized> ToCppValue for Box<T> {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        (**self).to_cpp(out)
    }
}

impl ToCppValue for () {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.unit();
        Ok(())
    }
}

impl ToCppValue for bool {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.bool(*self);
        Ok(())
    }
}

macro_rules! cpp_ints {
    ($($t:ty => $write:ident, $bits:expr);* $(;)?) => {$(
        impl ToCppValue for $t {
            fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
                out.$write((*self) as _, $bits);
                Ok(())
            }
        }
        impl FromCppValue for $t {
            fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
                let node = input.next()?;
                let fits = |v: Option<$t>| v.ok_or_else(|| Error::from(format!(
                    "the int {} does not fit {}", node.i, stringify!($t))));
                match node.kind() {
                    Kind::Int | Kind::Bool => fits(<$t>::try_from(node.i).ok()),
                    Kind::UInt => fits(<$t>::try_from(node.i as u64).ok()),
                    other => unexpected("an int", other),
                }
            }
        }
    )*};
}
cpp_ints!(i8 => int, 8; u8 => uint, 8; i16 => int, 16; u16 => uint, 16; i32 => int, 32;
          u32 => uint, 32; i64 => int, 64; u64 => uint, 64);

impl ToCppValue for f32 {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.float((*self).into(), 32);
        Ok(())
    }
}

impl ToCppValue for f64 {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.float(*self, 64);
        Ok(())
    }
}

impl ToCppValue for str {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.string(self.as_bytes());
        Ok(())
    }
}

impl ToCppValue for String {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.string(self.as_bytes());
        Ok(())
    }
}

impl<T: ToCppValue> ToCppValue for [T] {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.list(self.len());
        self.iter().try_for_each(|item| item.to_cpp(out))
    }
}

impl<T: ToCppValue, const N: usize> ToCppValue for [T; N] {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        self.as_slice().to_cpp(out)
    }
}

impl<T: ToCppValue> ToCppValue for Vec<T> {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        self.as_slice().to_cpp(out)
    }
}

/// `None` is nothing: an invalid dynamic value where the method takes one.
impl<T: ToCppValue> ToCppValue for Option<T> {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        match self {
            Some(value) => value.to_cpp(out),
            None => {
                out.unit();
                Ok(())
            }
        }
    }
}

impl<K: ToCppValue, V: ToCppValue> ToCppValue for BTreeMap<K, V> {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        out.map(self.len());
        for (k, v) in self {
            k.to_cpp(out)?;
            v.to_cpp(out)?;
        }
        Ok(())
    }
}

macro_rules! cpp_tuples {
    ($(($($t:ident $i:tt),+)),*) => {$(
        impl<$($t: ToCppValue),+> ToCppValue for ($($t,)+) {
            fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
                out.tuple([$($i),+].len());
                $(self.$i.to_cpp(out)?;)+
                Ok(())
            }
        }
        impl<$($t: FromCppValue),+> FromCppValue for ($($t,)+) {
            fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
                const N: usize = [$($i),+].len();
                let node = input.next()?;
                match node.kind() {
                    Kind::Tuple | Kind::List if node.len == N => Ok(($($t::from_cpp(input)?,)+)),
                    Kind::Tuple | Kind::List => {
                        Err(format!("{} items where {N} were expected", node.len).into())
                    }
                    other => unexpected("a tuple", other),
                }
            }
        }
    )*};
}
cpp_tuples!((A 0), (A 0, B 1), (A 0, B 1, C 2), (A 0, B 1, C 2, D 3), (A 0, B 1, C 2, D 3, E 4));

/// qi's dynamic value: its kinds map onto the nodes one to one (an optional is its content or
/// nothing, a dynamic value its content).
impl ToCppValue for Value<'_> {
    fn to_cpp<'a>(&'a self, out: &mut Nodes<'a>) -> Result<()> {
        match self {
            Value::Unit | Value::Option(None) => out.unit(),
            Value::Option(Some(inner)) | Value::Dynamic(inner) => inner.to_cpp(out)?,
            Value::Bool(v) => out.bool(*v),
            Value::Int8(v) => out.int((*v).into(), 8),
            Value::UInt8(v) => out.uint((*v).into(), 8),
            Value::Int16(v) => out.int((*v).into(), 16),
            Value::UInt16(v) => out.uint((*v).into(), 16),
            Value::Int32(v) => out.int((*v).into(), 32),
            Value::UInt32(v) => out.uint((*v).into(), 32),
            Value::Int64(v) => out.int(*v, 64),
            Value::UInt64(v) => out.uint(*v, 64),
            Value::Float32(v) => out.float(v.0.into(), 32),
            Value::Float64(v) => out.float(v.0, 64),
            Value::String(s) => out.string(s.as_bytes()),
            Value::Raw(bytes) => out.raw(bytes),
            Value::List(items) => {
                out.list(items.len());
                items.iter().try_for_each(|item| item.to_cpp(out))?
            }
            Value::Tuple(items) => {
                out.tuple(items.len());
                items.iter().try_for_each(|item| item.to_cpp(out))?
            }
            Value::Map(map) => {
                out.map(map.len());
                for (k, v) in map.iter() {
                    k.to_cpp(out)?;
                    v.to_cpp(out)?;
                }
            }
            Value::Object(_) => return Err("an object cannot be passed in place".into()),
        }
        Ok(())
    }
}

// --- FromCppValue ---

/// Whatever the method returns, skipped.
impl FromCppValue for () {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        let node = input.next_raw()?;
        input.skip_children(&node)
    }
}

/// A bool, or an int.
impl FromCppValue for bool {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        let node = input.next()?;
        match node.kind() {
            Kind::Bool | Kind::Int | Kind::UInt => Ok(node.i != 0),
            other => unexpected("a bool", other),
        }
    }
}

/// A float, or an int.
impl FromCppValue for f64 {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        let node = input.next()?;
        match node.kind() {
            Kind::Float => Ok(node.f),
            Kind::Int => Ok(node.i as f64),
            Kind::UInt => Ok(node.i as u64 as f64),
            other => unexpected("a float", other),
        }
    }
}

impl FromCppValue for f32 {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        f64::from_cpp(input).map(|f| f as f32)
    }
}

impl FromCppValue for String {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        let node = input.next()?;
        match node.kind() {
            Kind::String => Ok(String::from_utf8_lossy(input.bytes(&node)).into_owned()),
            other => unexpected("a string", other),
        }
    }
}

/// A list or a tuple; nothing is an empty list (NAOqi returns some empty lists as an invalid
/// `ALValue`).
impl<T: FromCppValue> FromCppValue for Vec<T> {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        let node = input.next()?;
        match node.kind() {
            Kind::List | Kind::Tuple => (0..node.len).map(|_| T::from_cpp(input)).collect(),
            Kind::Void => Ok(Vec::new()),
            other => unexpected("a list", other),
        }
    }
}

/// Nothing is `None`.
impl<T: FromCppValue> FromCppValue for Option<T> {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        if input.peek()? == Kind::Void {
            input.next()?;
            return Ok(None);
        }
        T::from_cpp(input).map(Some)
    }
}

/// A map, or a list of `[key, value]` pairs (as NAOqi writes maps in an `ALValue`).
impl<K: FromCppValue + Ord, V: FromCppValue> FromCppValue for BTreeMap<K, V> {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        match input.peek()? {
            Kind::Map => {
                let node = input.next()?;
                (0..node.len).map(|_| Ok((K::from_cpp(input)?, V::from_cpp(input)?))).collect()
            }
            Kind::List | Kind::Tuple | Kind::Void => {
                Vec::<(K, V)>::from_cpp(input).map(|pairs| pairs.into_iter().collect())
            }
            other => unexpected("a map", other),
        }
    }
}

/// qi's dynamic value: a dynamic node is `Value::Dynamic`, a list `List`, a tuple `Tuple`, and
/// each int and float keeps its size.
impl FromCppValue for Value<'static> {
    fn from_cpp(input: &mut Reader<'_>) -> Result<Self> {
        use crate::value::{Map, String as QiString};
        let node = input.next_raw()?;
        let items = |input: &mut Reader<'_>, n: usize| -> Result<Vec<Value<'static>>> {
            (0..n).map(|_| Value::from_cpp(input)).collect()
        };
        Ok(match node.kind() {
            Kind::Void => Value::Unit,
            Kind::Bool => Value::Bool(node.i != 0),
            Kind::Int => match node.bits {
                8 => Value::Int8(node.i as i8),
                16 => Value::Int16(node.i as i16),
                64 => Value::Int64(node.i),
                _ => Value::Int32(node.i as i32),
            },
            Kind::UInt => match node.bits {
                8 => Value::UInt8(node.i as u8),
                16 => Value::UInt16(node.i as u16),
                64 => Value::UInt64(node.i as u64),
                _ => Value::UInt32(node.i as u32),
            },
            Kind::Float => match node.bits {
                64 => Value::Float64(node.f.into()),
                _ => Value::Float32((node.f as f32).into()),
            },
            Kind::String => {
                Value::String(QiString::from_maybe_utf8_owned(input.bytes(&node).to_vec()))
            }
            Kind::Raw => Value::Raw(input.bytes(&node).to_vec().into()),
            Kind::List => Value::List(items(input, node.len)?),
            Kind::Tuple => Value::Tuple(items(input, node.len)?),
            Kind::Map => {
                let mut map = Map::new();
                for _ in 0..node.len {
                    let k = Value::from_cpp(input)?;
                    let v = Value::from_cpp(input)?;
                    map.insert(k, v);
                }
                Value::Map(map)
            }
            Kind::Dynamic => Value::Dynamic(Box::new(Value::from_cpp(input)?)),
            other => return unexpected("a value", other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads nodes written by `to_cpp`, as the C++ side hands back nodes of the same form.
    fn round_trip<T: ToCppValue + ?Sized, R: FromCppValue>(value: &T) -> Result<R> {
        let mut nodes = Nodes::new();
        value.to_cpp(&mut nodes)?;
        let owned = nodes.into_owned();
        let nodes = owned.nodes();
        let mut reader = Reader::new(&nodes);
        let r = R::from_cpp(&mut reader)?;
        assert!(reader.nodes.is_empty(), "nodes left");
        Ok(r)
    }

    #[test]
    fn typed_values_round_trip() {
        assert_eq!(round_trip::<_, i32>(&-7).unwrap(), -7);
        assert_eq!(round_trip::<_, u64>(&u64::MAX).unwrap(), u64::MAX);
        assert!(round_trip::<_, u8>(&300).is_err());
        assert_eq!(round_trip::<_, f32>(&1.5f32).unwrap(), 1.5);
        assert_eq!(round_trip::<_, f64>(&3).unwrap(), 3.0);
        assert_eq!(round_trip::<_, String>("héllo").unwrap(), "héllo");
        let words = vec!["abra".to_owned(), "cadabra".to_owned()];
        assert_eq!(round_trip::<_, Vec<String>>(&words).unwrap(), words);
        let map: BTreeMap<String, Vec<f32>> = [("a".to_owned(), vec![1.0, 2.0])].into();
        assert_eq!(round_trip::<_, BTreeMap<String, Vec<f32>>>(&map).unwrap(), map);
        let t = ("x".to_owned(), 1i32, true);
        assert_eq!(round_trip::<_, (String, i32, bool)>(&t).unwrap(), t);
        assert_eq!(round_trip::<_, Option<i32>>(&None::<i32>).unwrap(), None);
        assert_eq!(round_trip::<_, Option<i32>>(&Some(4)).unwrap(), Some(4));
        round_trip::<_, ()>(&words).unwrap();
        let err = round_trip::<_, String>(&42).unwrap_err().to_string();
        assert!(err.contains("an int where a string was expected"), "{err}");
    }

    #[test]
    fn dynamic_values_round_trip() {
        let value = Value::List(vec![
            Value::new("a".to_owned()),
            Value::Int16(-3),
            Value::Float64(2.5.into()),
            Value::Tuple(vec![Value::Bool(true), Value::UInt8(7)]),
            Value::Raw(vec![0u8, 255].into()),
            Value::Unit,
        ]);
        assert_eq!(round_trip::<_, Value<'static>>(&value).unwrap(), value);
    }

    #[test]
    fn dynamic_wrappers_are_transparent_to_typed_readers() {
        let nodes = [
            Node { len: 1, ..Node::new(Kind::Dynamic) },
            Node { len: 2, ..Node::new(Kind::List) },
            Node { len: 1, ..Node::new(Kind::Dynamic) },
            Node { i: 1, bits: 32, ..Node::new(Kind::Int) },
            Node { len: 1, ..Node::new(Kind::Dynamic) },
            Node { i: 2, bits: 32, ..Node::new(Kind::Int) },
        ];
        let mut reader = Reader::new(&nodes);
        assert_eq!(Vec::<i32>::from_cpp(&mut reader).unwrap(), vec![1, 2]);
        let mut reader = Reader::new(&nodes);
        let value = Value::from_cpp(&mut reader).unwrap();
        assert!(matches!(value, Value::Dynamic(_)));
    }
}
