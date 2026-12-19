//! A parser of qilang (`.idl.qi`, github.com/aldebaran/qilang), the interface language of libqi:
//! the subset that describes services (interfaces of methods, signals and properties), as
//! `qic` writes them from a live service and as `naoqi-rs` writes NAOqi's from its headers. The
//! `qi::proxies!` macro makes typed proxies of them.
//!
//! ```text
//! package naoqi
//!
//! interface ALTextToSpeech
//!   // Says a text.
//!   fn say(stringToSay: str)
//!   fn say(stringToSay: str, language: str)
//!   fn getVolume() -> float32
//!   sig textDone(id: int32)
//!   prop volume(value: float32)
//! end
//! ```
//!
//! Comments (`//`) right before a member are its documentation. Types: `bool`, `int8` to `int64`,
//! `uint8` to `uint64`, `float32`, `float64`, `str`, `any` (a dynamic value: NAOqi's `ALValue`),
//! `obj`, `Vec<T>`, `Map<K,V>`, `Tuple<A,B,...>`, `Opt<T>`. A member may appear several times with
//! other parameters: an overload, as NAOqi registers them.

use std::fmt;

/// A type of qilang.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Unit,
    Bool,
    Int { bits: u8, signed: bool },
    Float32,
    Float64,
    Str,
    Any,
    Obj,
    Vec(Box<Type>),
    Map(Box<Type>, Box<Type>),
    Tuple(Vec<Type>),
    Opt(Box<Type>),
}

impl Type {
    /// The qi signature of the type (`s`, `[f]`, `{sm}`, `(si)`, `m`...).
    pub fn signature(&self) -> String {
        match self {
            Type::Unit => "v".into(),
            Type::Bool => "b".into(),
            Type::Int { bits, signed } => {
                let c = match bits {
                    8 => 'c',
                    16 => 'w',
                    32 => 'i',
                    _ => 'l',
                };
                if *signed { c.to_string() } else { c.to_ascii_uppercase().to_string() }
            }
            Type::Float32 => "f".into(),
            Type::Float64 => "d".into(),
            Type::Str => "s".into(),
            Type::Any => "m".into(),
            Type::Obj => "o".into(),
            Type::Vec(t) => format!("[{}]", t.signature()),
            Type::Map(k, v) => format!("{{{}{}}}", k.signature(), v.signature()),
            Type::Tuple(ts) => format!("({})", ts.iter().map(Type::signature).collect::<String>()),
            Type::Opt(t) => format!("+{}", t.signature()),
        }
    }

    /// A short name of the type, for naming overloads (`str`, `int`, `float`, `strs`...).
    pub fn short_name(&self) -> String {
        match self {
            Type::Unit => "unit".into(),
            Type::Bool => "bool".into(),
            Type::Int { .. } => "int".into(),
            Type::Float32 | Type::Float64 => "float".into(),
            Type::Str => "str".into(),
            Type::Any => "any".into(),
            Type::Obj => "obj".into(),
            Type::Vec(t) => format!("{}s", t.short_name()),
            Type::Map(..) => "map".into(),
            Type::Tuple(_) => "tuple".into(),
            Type::Opt(t) => format!("opt_{}", t.short_name()),
        }
    }
}

/// A parameter of a method, signal or property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: Type,
}

/// What a member of an interface is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberKind {
    /// `fn name(params) -> ret`.
    Method { ret: Type },
    /// `sig name(params)`.
    Signal,
    /// `prop name(param)`.
    Property,
}

/// A member of an interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub doc: String,
    pub params: Vec<Param>,
    pub kind: MemberKind,
    /// The line of the member in its file, from 1.
    pub line: usize,
}

impl Member {
    /// The qi signature of the parameters: `(ss)`.
    pub fn params_signature(&self) -> String {
        format!("({})", self.params.iter().map(|p| p.ty.signature()).collect::<String>())
    }

    /// The return type of a method; `Unit` for the other members.
    pub fn ret(&self) -> &Type {
        match &self.kind {
            MemberKind::Method { ret } => ret,
            _ => &Type::Unit,
        }
    }
}

/// An interface: `interface Name ... end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub doc: String,
    pub members: Vec<Member>,
}

/// A file: its package and interfaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub package: Option<String>,
    pub interfaces: Vec<Interface>,
}

/// An error of parsing, at a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for Error {}

/// Parses a qilang file.
pub fn parse(text: &str) -> Result<File, Error> {
    let mut file = File { package: None, interfaces: Vec::new() };
    let mut current: Option<Interface> = None;
    let mut doc: Vec<String> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let err = |message: String| Error { line, message };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            doc.clear();
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix("//") {
            let comment = comment.trim();
            if comment.starts_with("local only") {
                // tools/naoqi-idl's marker of a method callable only in NAOqi's process: not a doc.
                doc.clear();
            } else {
                doc.push(comment.to_owned());
            }
            continue;
        }
        let code = trimmed.split("//").next().unwrap_or("").trim();
        let (keyword, rest) = code.split_once(char::is_whitespace).unwrap_or((code, ""));
        let rest = rest.trim();
        match (keyword, &mut current) {
            ("package", None) => file.package = Some(rest.to_owned()),
            ("import", _) => {}
            ("interface", None) => {
                current = Some(Interface {
                    name: ident(rest).map_err(err)?.to_owned(),
                    doc: doc.join("\n"),
                    members: Vec::new(),
                })
            }
            ("end", Some(_)) => file.interfaces.push(current.take().expect("in an interface")),
            ("fn" | "sig" | "prop", Some(interface)) => {
                let member = member(keyword, rest, doc.join("\n"), line).map_err(err)?;
                interface.members.push(member);
            }
            ("interface", Some(_)) => return Err(err("`interface` inside an interface".into())),
            ("end", None) => return Err(err("`end` outside an interface".into())),
            (other, _) => return Err(err(format!("unexpected `{other}`"))),
        }
        doc.clear();
    }
    if let Some(interface) = current {
        return Err(Error {
            line: text.lines().count(),
            message: format!("interface {} has no `end`", interface.name),
        });
    }
    Ok(file)
}

fn ident(text: &str) -> Result<&str, String> {
    let text = text.trim();
    if !text.is_empty()
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !text.starts_with(|c: char| c.is_ascii_digit())
    {
        Ok(text)
    } else {
        Err(format!("`{text}` is not an identifier"))
    }
}

fn member(keyword: &str, rest: &str, doc: String, line: usize) -> Result<Member, String> {
    let open = rest.find('(').ok_or("expected `(`")?;
    let close = rest.rfind(')').ok_or("expected `)`")?;
    let name = ident(&rest[..open])?.to_owned();
    let params = split_top(&rest[open + 1..close])
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let (name, ty) = p.split_once(':').ok_or_else(|| format!("parameter `{p}` has no type"))?;
            Ok(Param { name: ident(name)?.to_owned(), ty: parse_type(ty)? })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let tail = rest[close + 1..].trim();
    let kind = match keyword {
        "fn" => MemberKind::Method {
            ret: match tail.strip_prefix("->") {
                Some(ty) => parse_type(ty)?,
                None if tail.is_empty() => Type::Unit,
                None => return Err(format!("unexpected `{tail}` after the parameters")),
            },
        },
        "sig" => MemberKind::Signal,
        _ => {
            if params.len() != 1 {
                return Err("a property has one parameter: its value".into());
            }
            MemberKind::Property
        }
    };
    Ok(Member { name, doc, params, kind, line })
}

/// Splits at the commas outside `<...>`.
fn split_top(text: &str) -> Vec<&str> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0i32, 0);
    for (i, c) in text.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

/// Parses a type: `str`, `Vec<float32>`, `Map<str,any>`...
pub fn parse_type(text: &str) -> Result<Type, String> {
    let text = text.trim();
    if let Some(open) = text.find('<') {
        let inner = text[open + 1..]
            .strip_suffix('>')
            .ok_or_else(|| format!("`{text}`: expected `>`"))?;
        let args = split_top(inner).into_iter().map(parse_type).collect::<Result<Vec<_>, _>>()?;
        let one = |args: Vec<Type>| -> Result<Box<Type>, String> {
            match <[Type; 1]>::try_from(args) {
                Ok([t]) => Ok(Box::new(t)),
                Err(_) => Err(format!("`{text}` takes one type")),
            }
        };
        return match &text[..open] {
            "Vec" | "List" => Ok(Type::Vec(one(args)?)),
            "Opt" => Ok(Type::Opt(one(args)?)),
            "Map" => match <[Type; 2]>::try_from(args) {
                Ok([k, v]) => Ok(Type::Map(Box::new(k), Box::new(v))),
                Err(_) => Err(format!("`{text}` takes two types")),
            },
            "Tuple" => Ok(Type::Tuple(args)),
            other => Err(format!("unknown generic type `{other}`")),
        };
    }
    Ok(match text {
        "bool" => Type::Bool,
        "int8" => Type::Int { bits: 8, signed: true },
        "int16" => Type::Int { bits: 16, signed: true },
        "int32" | "int" => Type::Int { bits: 32, signed: true },
        "int64" => Type::Int { bits: 64, signed: true },
        "uint8" => Type::Int { bits: 8, signed: false },
        "uint16" => Type::Int { bits: 16, signed: false },
        "uint32" => Type::Int { bits: 32, signed: false },
        "uint64" => Type::Int { bits: 64, signed: false },
        "float32" | "float" => Type::Float32,
        "float64" => Type::Float64,
        "str" => Type::Str,
        "any" => Type::Any,
        "obj" => Type::Obj,
        other => return Err(format!("unknown type `{other}`")),
    })
}

/// Converts `getVolume` / `ALMemory` / `pName` to `get_volume` / `al_memory` / `p_name`.
pub fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev = i.checked_sub(1).map(|j| chars[j]);
            let next = chars.get(i + 1);
            let boundary = match prev {
                Some(p) if p.is_ascii_lowercase() || p.is_ascii_digit() => true,
                Some(p) if p.is_ascii_uppercase() => next.is_some_and(|n| n.is_ascii_lowercase()),
                _ => false,
            };
            if boundary && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The Rust names of the methods of an interface, in member order (`None` for the other members):
/// the snake case of their name, and for each overload after the first (fewest parameters, then
/// signature order) a suffix: `_with_<the parameters the first lacks>` when the overload extends
/// it with named parameters (`say_with_language`), else `_<the types of its parameters>`
/// (`insert_data_str_int`). Unique within the interface.
pub fn method_names(interface: &Interface) -> Vec<Option<String>> {
    use std::collections::{BTreeMap, HashSet};
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, m) in interface.members.iter().enumerate() {
        if matches!(m.kind, MemberKind::Method { .. }) {
            groups.entry(&m.name).or_default().push(i);
        }
    }
    let mut names = vec![None; interface.members.len()];
    let mut taken = HashSet::new();
    let unnamed = |p: &Param| p.name.starts_with("arg") && p.name[3..].chars().all(|c| c.is_ascii_digit());
    for (name, mut indices) in groups {
        let base = snake_case(name);
        let m = &interface.members;
        indices.sort_by_key(|&i| (m[i].params.len(), m[i].params_signature()));
        let first = &m[indices[0]];
        for (k, &i) in indices.iter().enumerate() {
            let member = &m[i];
            let mut candidate = if k == 0 {
                base.clone()
            } else {
                let prefix_matches = member.params.len() > first.params.len()
                    && first.params.iter().zip(&member.params).all(|(a, b)| a.ty == b.ty);
                let extra = &member.params[first.params.len()..];
                if prefix_matches && !extra.iter().any(unnamed) {
                    let extra: Vec<String> = extra.iter().map(|p| snake_case(&p.name)).collect();
                    format!("{base}_with_{}", extra.join("_"))
                } else {
                    let types: Vec<String> = member.params.iter().map(|p| p.ty.short_name()).collect();
                    format!("{base}_{}", if types.is_empty() { "none".into() } else { types.join("_") })
                }
            };
            let stem = candidate.clone();
            let mut n = 2;
            while !taken.insert(candidate.clone()) {
                candidate = format!("{stem}_{n}");
                n += 1;
            }
            names[i] = Some(candidate);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTS: &str = "// generated\npackage naoqi\n\ninterface ALTextToSpeech\n  // Says a text.\n  // In the current language.\n  fn say(stringToSay: str)\n  fn say(stringToSay: str, language: str)\n  fn getVolume() -> float32\n  fn getAvailableVoices() -> Vec<str>\n  fn loadVoicePreference(arg1: str, arg2: Map<str,Map<str,int32>>) -> any\n  // local only (not callable over qi: void *): getDataPtr(key: str)\n  sig textDone(id: int32)\n  prop volume(value: float32)\nend\n";

    #[test]
    fn parses_an_interface() {
        let file = parse(TTS).unwrap();
        assert_eq!(file.package.as_deref(), Some("naoqi"));
        let tts = &file.interfaces[0];
        assert_eq!(tts.name, "ALTextToSpeech");
        assert_eq!(tts.members.len(), 7);
        let say = &tts.members[0];
        assert_eq!(say.doc, "Says a text.\nIn the current language.");
        assert_eq!(say.params_signature(), "(s)");
        assert_eq!(tts.members[1].params_signature(), "(ss)");
        assert_eq!(tts.members[2].ret(), &Type::Float32);
        assert_eq!(tts.members[3].ret().signature(), "[s]");
        assert_eq!(tts.members[4].params_signature(), "(s{s{si}})");
        assert_eq!(tts.members[5].kind, MemberKind::Signal);
        assert_eq!(tts.members[6].kind, MemberKind::Property);
        assert_eq!(tts.members[5].doc, "", "a comment followed by another line is not a doc");
    }

    #[test]
    fn names_overloads() {
        let mut iface = parse(TTS).unwrap().interfaces.remove(0);
        let insert = |sig: &str| parse(&format!("interface X\n fn insertData({sig})\nend")).unwrap().interfaces[0].members[0].clone();
        iface.members.push(insert("key: str, value: str"));
        iface.members.push(insert("key: str, value: int32"));
        iface.members.push(insert("key: str, value: any"));
        let names = method_names(&iface);
        assert_eq!(names[0].as_deref(), Some("say"));
        assert_eq!(names[1].as_deref(), Some("say_with_language"));
        assert_eq!(names[2].as_deref(), Some("get_volume"));
        assert_eq!(names[4].as_deref(), Some("load_voice_preference"));
        assert_eq!(names[5], None);
        // sorted by signature: (sm) < (ss)?  'i' < 'm' < 's': (si) first.
        assert_eq!(names[7..], [Some("insert_data_str_str".into()), Some("insert_data".into()), Some("insert_data_str_any".into())]);
    }

    #[test]
    fn snake_cases() {
        assert_eq!(snake_case("getVolume"), "get_volume");
        assert_eq!(snake_case("ALMemory"), "al_memory");
        assert_eq!(snake_case("setALSoundOn"), "set_al_sound_on");
        assert_eq!(snake_case("getDataPtr"), "get_data_ptr");
        assert_eq!(snake_case("get3DPosition"), "get3_d_position");
    }

    #[test]
    fn reports_errors_with_lines() {
        let e = parse("interface X\n  fn f(a: nope)\nend").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.message.contains("unknown type"), "{e}");
        assert!(parse("interface X\n").unwrap_err().message.contains("no `end`"));
    }

}
