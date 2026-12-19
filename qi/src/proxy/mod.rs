//! Typed proxies to services, generated from their qilang interfaces by [`proxies!`].
//!
//! ```ignore
//! qi::proxies!("idl", ALTextToSpeech, ALMemory);
//!
//! // From anywhere, over the network:
//! let tts = ALTextToSpeech::connect(&node).await?;
//! tts.say_with_language("Bonjour !", "French").await?;
//!
//! // In NAOqi's process (a library NAOqi loads), with no serialization:
//! let tts = ALTextToSpeech::in_process()?;
//! let volume: f32 = tts.get_volume().await?;
//! ```
//!
//! [`proxies!`] reads the interfaces (`<dir>/<Service>.idl.qi`, see `qi_idl`) and makes, for each
//! service, a struct `Service<T = Remote>` with one `async fn` per method (snake case; overloads
//! named apart), each typed as the interface declares it: `&str` and `&[f32]` parameters,
//! `Vec<String>` results, [`Value`] for dynamic values.
//!
//! # Versions
//!
//! A service's interface may change between the versions of its implementation (NAOqi 2.1.4.1
//! and 2.1.4.13 differ): [`proxies!`] takes one directory of interfaces per version, each under a
//! Cargo feature of the calling crate, and builds the methods of the versions the crate selects:
//!
//! ```ignore
//! qi::proxies! {
//!     versions {
//!         "naoqi-2.1.4.1" => "idl/naoqi-2.1.4.1",
//!         "naoqi-2.1.4.13" => "idl/naoqi-2.1.4.13",
//!     }
//!     services { ALMemory, ALTextToSpeech }
//! }
//! ```
//!
//! A method (a name, its parameters and its return type) is built when every selected version has
//! it; with no version feature, when every listed version has it: the common trunk. Code that
//! calls a method one of its versions lacks does not build. A method whose return type changed
//! between versions keeps one name, with the type of the selected versions.
//!
//! # Where a service is, in the type
//!
//! A proxy is generic over its [`Transport`], so where the calls go is part of its type:
//!
//! - [`Remote`]: the messaging protocol, through a [`Node`](crate::Node). Each method of the
//!   interface is resolved once, at connection, to the member of the service with the same name
//!   and parameter signature: an overload is called by its identifier, never by its name alone,
//!   and [`Remote::missing`] lists what the service lacks before the first call.
//! - [`InProcess`]: NAOqi's process, from a library NAOqi loads (feature `naoqi-in-process`).
//!   The module is called through its own libqi object, on its C++ types, with no serialization
//!   ([`qi::module::naoqi::InProcess`](crate::module::naoqi::InProcess)). Each method is resolved
//!   the first time it is called, and its signatures checked: a mismatch panics, as it means the
//!   proxy was built for another version of the service.
//! - [`Auto`]: either, chosen when the proxy is made: in place when the service is a module of
//!   this process, remotely otherwise.
//!
//! The arguments and results are plain Rust types whatever the transport: [`Arg`] writes an
//! argument as a [`Value`] or as the nodes of a C++ value, [`Return`] reads a result from either.

pub mod nodes;

use crate::{
    object::{ActionId, ActionNameOrId},
    service_directory::ServiceDirectory,
    value::{FromValue, Reflect, Value},
    AnyObject, Object,
};
use nodes::{FromCppValue, ToCppValue};
use std::{collections::BTreeMap, future::Future, sync::Arc};

pub use qi_macros::proxies;

/// What a generated proxy knows of a method: its name and qi signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    /// The name, as the service registers it (`say`).
    pub name: &'static str,
    /// The signature of the parameters (`(ss)`).
    pub params: &'static str,
    /// The signature of the return value (`v`).
    pub ret: &'static str,
    /// Whether the versions the crate selected have it (see [Versions](self#versions)).
    pub enabled: bool,
}

/// The arguments of a call, as the generated methods pass them.
pub type Args<'a> = &'a [&'a (dyn Arg + Sync)];

/// Where the calls of a proxy go.
pub trait Transport: Clone + Send + Sync + 'static {
    /// Calls the method `members[index]` of the proxy's service with its arguments, its result
    /// read as an `R`.
    fn call<R: Return>(
        &self,
        index: usize,
        member: &'static Member,
        args: Args<'_>,
    ) -> impl Future<Output = crate::Result<R>> + Send;
}

/// The messaging protocol: a service of a space, its methods resolved at connection.
#[derive(Clone)]
pub struct Remote {
    service: &'static str,
    object: AnyObject,
    /// The member identifier of each method of the interface; `None` when the service lacks it.
    ids: Arc<[Option<ActionId>]>,
}

impl Remote {
    /// Takes `service` from the node's space and resolves the interface's methods against it.
    pub async fn connect<SD: ServiceDirectory>(
        node: &crate::Node<SD>,
        service: &'static str,
        members: &'static [Member],
    ) -> crate::Result<Self> {
        Ok(Self::resolve(node.service(service).await?, service, members))
    }

    /// Resolves the interface's methods against an object: by name and parameter signature, or,
    /// when the service declares other parameter types (a dynamic value it registered as `m`),
    /// by name and number of parameters if that is unambiguous.
    pub fn resolve(object: AnyObject, service: &'static str, members: &'static [Member]) -> Self {
        let meta = object.meta();
        let ids = members
            .iter()
            .map(|member| {
                let by_name: Vec<_> =
                    meta.methods.values().filter(|m| m.name == member.name).collect();
                if let Some(exact) =
                    by_name.iter().find(|m| m.parameters_signature.to_string() == member.params)
                {
                    return Some(exact.uid);
                }
                let arity = signature_arity(member.params);
                let same_arity: Vec<_> = by_name
                    .iter()
                    .filter(|m| signature_arity(&m.parameters_signature.to_string()) == arity)
                    .collect();
                match same_arity.as_slice() {
                    [only] => {
                        tracing::debug!(
                            service, method = member.name, expected = member.params,
                            found = %only.parameters_signature, "resolved by arity"
                        );
                        Some(only.uid)
                    }
                    _ => None,
                }
            })
            .collect();
        Self { service, object, ids }
    }

    /// The methods of the interface the service does not have (`name::(params)`), among those
    /// the selected versions have.
    pub fn missing(&self, members: &'static [Member]) -> Vec<String> {
        members
            .iter()
            .zip(self.ids.iter())
            .filter(|(m, id)| m.enabled && id.is_none())
            .map(|(m, _)| format!("{}::{}", m.name, m.params))
            .collect()
    }

    /// The service's object.
    pub fn object(&self) -> &AnyObject {
        &self.object
    }
}

impl Transport for Remote {
    async fn call<R: Return>(
        &self,
        index: usize,
        member: &'static Member,
        args: Args<'_>,
    ) -> crate::Result<R> {
        let args: Vec<Value<'static>> = args.iter().map(|a| a.to_arg()).collect();
        let id = self.ids.get(index).copied().flatten().ok_or_else(|| {
            crate::Error::from(format!(
                "{}.{}::{} is not a method of the service",
                self.service, member.name, member.params
            ))
        })?;
        let value = self.object.meta_call(ActionNameOrId::Id(id), Value::Tuple(args)).await?;
        R::from_value(value)
    }
}

/// NAOqi's process: the module is called in place, through its own libqi object.
///
/// Each method is resolved the first time it is called, and its signatures checked against the
/// interface: a module without the method, or with other signatures, makes that call **panic**,
/// as the proxy was built for another version of NAOqi (see [Versions](self#versions)).
#[derive(Clone)]
pub struct InProcess {
    inner: Arc<InProcessInner>,
}

struct InProcessInner {
    service: &'static str,
    #[cfg(feature = "module")]
    object: crate::module::naoqi::LocalObject,
    #[cfg(feature = "module")]
    methods: Box<[std::sync::OnceLock<crate::module::naoqi::LocalMethod>]>,
    inline: bool,
    #[cfg(not(feature = "module"))]
    never: std::convert::Infallible,
}

impl InProcess {
    /// The module `service` of the NAOqi process this library was loaded in; an error outside
    /// NAOqi, or without the feature `naoqi-in-process`, or when the module lives elsewhere.
    ///
    /// The calls run on the blocking threads of the Tokio runtime: their futures do not block.
    pub fn new(service: &'static str, members: &'static [Member]) -> crate::Result<Self> {
        Self::with(service, members, false)
    }

    /// As [`new`](Self::new), but the calls run on the thread that polls their futures, which
    /// waits for them: no thread is crossed at all. For a caller on a thread of its own, or
    /// calls known to be short (a key of `ALMemory`).
    pub fn inline(service: &'static str, members: &'static [Member]) -> crate::Result<Self> {
        Self::with(service, members, true)
    }

    #[cfg(feature = "module")]
    fn with(service: &'static str, members: &'static [Member], inline: bool) -> crate::Result<Self> {
        let naoqi = crate::module::naoqi::InProcess::get().ok_or_else(|| {
            crate::Error::from(format!(
                "{service}: not in the process of NAOqi (a library NAOqi loads, built with the \
                 feature `naoqi-in-process`)"
            ))
        })?;
        let object = naoqi.object(service)?;
        let methods = members.iter().map(|_| std::sync::OnceLock::new()).collect();
        Ok(Self { inner: Arc::new(InProcessInner { service, object, methods, inline }) })
    }

    #[cfg(not(feature = "module"))]
    fn with(service: &'static str, _: &'static [Member], _: bool) -> crate::Result<Self> {
        Err(format!("{service}: calls in place need the feature `naoqi-in-process`").into())
    }

    /// The name of the module.
    pub fn service(&self) -> &'static str {
        self.inner.service
    }

    /// Whether the calls run on the polling thread ([`inline`](Self::inline)).
    pub fn is_inline(&self) -> bool {
        self.inner.inline
    }

    /// The method `index`, resolved and checked once. Panics on a mismatch.
    #[cfg(feature = "module")]
    fn method(&self, index: usize, member: &'static Member) -> &crate::module::naoqi::LocalMethod {
        self.inner.methods[index].get_or_init(|| {
            self.inner
                .object
                .method(member.name, member.params, member.ret)
                .unwrap_or_else(|err| {
                    panic!(
                        "{}.{}::{} -> {}: {err}. The proxy was built for another version of the \
                         service than the one in this process: select its version (Cargo \
                         feature) to build against its interface.",
                        self.inner.service, member.name, member.params, member.ret
                    )
                })
        })
    }
}

impl Transport for InProcess {
    #[cfg(feature = "module")]
    async fn call<R: Return>(
        &self,
        index: usize,
        member: &'static Member,
        args: Args<'_>,
    ) -> crate::Result<R> {
        let method = self.method(index, member);
        let args: Vec<&(dyn ToCppValue + Sync)> =
            args.iter().map(|a| *a as &(dyn ToCppValue + Sync)).collect();
        if self.inner.inline {
            self.inner.object.call_blocking(method, &args)
        } else {
            self.inner.object.call(method, &args).await
        }
    }

    #[cfg(not(feature = "module"))]
    async fn call<R: Return>(&self, _: usize, _: &'static Member, _: Args<'_>) -> crate::Result<R> {
        match self.inner.never {}
    }
}

/// In place when possible, remotely otherwise: chosen once, when the proxy is made.
#[derive(Clone)]
pub enum Auto {
    InProcess(InProcess),
    Remote(Remote),
}

impl Auto {
    /// In place when this library is loaded by NAOqi and the service is one of its modules in
    /// this process; else through the node.
    pub async fn new<SD: ServiceDirectory>(
        node: &crate::Node<SD>,
        service: &'static str,
        members: &'static [Member],
    ) -> crate::Result<Self> {
        if let Ok(local) = InProcess::new(service, members) {
            return Ok(Self::InProcess(local));
        }
        Ok(Self::Remote(Remote::connect(node, service, members).await?))
    }

    /// Whether the calls stay in the process.
    pub fn is_in_process(&self) -> bool {
        matches!(self, Self::InProcess(_))
    }
}

impl Transport for Auto {
    async fn call<R: Return>(
        &self,
        index: usize,
        member: &'static Member,
        args: Args<'_>,
    ) -> crate::Result<R> {
        match self {
            Self::InProcess(t) => t.call(index, member, args).await,
            Self::Remote(t) => t.call(index, member, args).await,
        }
    }
}

/// The number of parameters of a signature `(...)`.
fn signature_arity(signature: &str) -> usize {
    let inner = signature.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(signature);
    let (mut depth, mut n) = (0i32, 0);
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '[' | '{' | '(' => {
                if depth == 0 {
                    n += 1;
                }
                depth += 1
            }
            ']' | '}' | ')' => depth -= 1,
            '<' => {
                // an annotation `<Name,field...>` after a tuple
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            }
            '+' if depth == 0 => {} // an optional: counted with its type
            _ if depth == 0 => n += 1,
            _ => {}
        }
    }
    n
}

/// An argument of a generated method: a [`Value`] for the network, nodes in place.
pub trait Arg: ToCppValue {
    fn to_arg(&self) -> Value<'static>;
}

macro_rules! arg_copy {
    ($($t:ty => $v:ident),* $(,)?) => {$(
        impl Arg for $t {
            fn to_arg(&self) -> Value<'static> {
                Value::$v((*self).into())
            }
        }
    )*};
}
arg_copy!(bool => Bool, i8 => Int8, u8 => UInt8, i16 => Int16, u16 => UInt16, i32 => Int32,
          u32 => UInt32, i64 => Int64, u64 => UInt64, f32 => Float32, f64 => Float64);

impl Arg for str {
    fn to_arg(&self) -> Value<'static> {
        Value::new(self.to_owned())
    }
}
impl Arg for String {
    fn to_arg(&self) -> Value<'static> {
        Value::new(self.clone())
    }
}
impl Arg for Value<'_> {
    fn to_arg(&self) -> Value<'static> {
        self.clone().into_owned()
    }
}
impl<T: Arg + ?Sized> Arg for &T {
    fn to_arg(&self) -> Value<'static> {
        (**self).to_arg()
    }
}
impl<T: Arg> Arg for [T] {
    fn to_arg(&self) -> Value<'static> {
        Value::List(self.iter().map(Arg::to_arg).collect())
    }
}
impl<T: Arg> Arg for Vec<T> {
    fn to_arg(&self) -> Value<'static> {
        self.as_slice().to_arg()
    }
}
impl<T: Arg> Arg for Option<T> {
    fn to_arg(&self) -> Value<'static> {
        Value::Option(self.as_ref().map(|v| Box::new(v.to_arg())))
    }
}
impl<K: Arg, V: Arg> Arg for BTreeMap<K, V> {
    fn to_arg(&self) -> Value<'static> {
        let mut map = crate::value::Map::new();
        for (k, v) in self {
            map.insert(k.to_arg(), v.to_arg());
        }
        Value::Map(map)
    }
}

/// The result of a generated method, read from the [`Value`] of a remote call or from the nodes
/// of a call in place.
pub trait Return: FromCppValue + Send + 'static {
    fn from_value(value: Value<'static>) -> crate::Result<Self>;
}

/// Without its dynamic wrappers (a result received as `m`).
fn plain(value: Value<'static>) -> Value<'static> {
    match value {
        Value::Dynamic(inner) => plain(*inner),
        other => other,
    }
}

fn unexpected<T>(expected: &str, value: &Value<'_>) -> crate::Result<T> {
    Err(format!("unexpected return value: {value:?} where {expected} was expected").into())
}

impl Return for () {
    fn from_value(_: Value<'static>) -> crate::Result<Self> {
        Ok(())
    }
}

impl Return for Value<'static> {
    fn from_value(value: Value<'static>) -> crate::Result<Self> {
        Ok(value)
    }
}

/// A dynamic result (`any`), as generated methods ask for it: a type with no lifetime, which keeps
/// the futures of the calls `Send` in generic code (rustc cannot always prove it with
/// `Value<'static>` as a type parameter).
#[doc(hidden)]
pub struct DynamicReturn(pub Value<'static>);

impl FromCppValue for DynamicReturn {
    fn from_cpp(input: &mut nodes::Reader<'_>) -> crate::Result<Self> {
        Value::from_cpp(input).map(Self)
    }
}

impl Return for DynamicReturn {
    fn from_value(value: Value<'static>) -> crate::Result<Self> {
        Ok(Self(value))
    }
}

macro_rules! return_reflect {
    ($($t:ty),*) => {$(
        impl Return for $t {
            fn from_value(value: Value<'static>) -> crate::Result<Self> {
                from_return(plain(value))
            }
        }
    )*};
}
return_reflect!(bool, i8, u8, i16, u16, i32, u32, i64, u64, f32, f64, String);

impl<T: Return> Return for Vec<T> {
    fn from_value(value: Value<'static>) -> crate::Result<Self> {
        match plain(value) {
            Value::List(items) | Value::Tuple(items) => items.into_iter().map(T::from_value).collect(),
            Value::Unit => Ok(Vec::new()),
            other => unexpected("a list", &other),
        }
    }
}

impl<T: Return> Return for Option<T> {
    fn from_value(value: Value<'static>) -> crate::Result<Self> {
        match plain(value) {
            Value::Option(None) | Value::Unit => Ok(None),
            Value::Option(Some(inner)) => T::from_value(*inner).map(Some),
            other => T::from_value(other).map(Some),
        }
    }
}

impl<K: Return + Ord, V: Return> Return for BTreeMap<K, V> {
    fn from_value(value: Value<'static>) -> crate::Result<Self> {
        match plain(value) {
            Value::Map(map) => map
                .into_iter()
                .map(|(k, v)| Ok((K::from_value(k)?, V::from_value(v)?)))
                .collect(),
            other => unexpected("a map", &other),
        }
    }
}

/// Converts the result of a call to the declared return type (an int where a float is declared,
/// a list where a tuple is), as the typed calls of `qi` do.
pub fn from_return<R>(value: Value<'static>) -> crate::Result<R>
where
    R: FromValue<'static> + Reflect,
{
    let value = value
        .convert_to(R::ty().as_ref())
        .map_err(|err| crate::Error::from(format!("unexpected return value: {err}")))?;
    R::from_value(value)
        .map_err(|err| crate::Error::from(format!("unexpected return value: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arities() {
        assert_eq!(signature_arity("()"), 0);
        assert_eq!(signature_arity("(s)"), 1);
        assert_eq!(signature_arity("(ss)"), 2);
        assert_eq!(signature_arity("(s[f]{s[i]}m)"), 4);
        assert_eq!(signature_arity("((si)<Pair,a,b>f)"), 2);
    }

    #[test]
    fn arguments() {
        assert_eq!("a".to_arg(), Value::new("a".to_owned()));
        assert_eq!(
            vec!["a", "b"].to_arg(),
            Value::List(vec![Value::new("a".to_owned()), Value::new("b".to_owned())])
        );
        assert_eq!(1.5f32.to_arg(), Value::Float32(1.5.into()));
        let m: BTreeMap<String, i32> = [("x".to_owned(), 1)].into();
        assert!(matches!(m.to_arg(), Value::Map(_)));
    }
}
