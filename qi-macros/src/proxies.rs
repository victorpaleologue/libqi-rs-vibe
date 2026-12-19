//! `qi::proxies!`: typed proxies to services, generated from their qilang interfaces.
//!
//! Two forms:
//!
//! ```ignore
//! // One directory of interfaces, `<dir>/<Service>.idl.qi`:
//! qi::proxies!("idl", ALTextToSpeech, ALMemory);
//!
//! // One directory per version, each under a Cargo feature of the calling crate; the services
//! // (all of the directories' when `services` is left out):
//! qi::proxies! {
//!     versions {
//!         "naoqi-2.1.4.1" => "idl/naoqi-2.1.4.1",
//!         "naoqi-2.1.4.13" => "idl/naoqi-2.1.4.13",
//!     }
//!     services { ALMemory, ALTextToSpeech }
//! }
//! ```
//!
//! The directories are relative to the calling crate's `Cargo.toml`, and their files are tracked:
//! editing an interface rebuilds the crate. See `qi::proxy` for what is generated.

use proc_macro2::{Span, TokenStream};
use qi_idl::{Interface, Member, MemberKind, Type};
use quote::{format_ident, quote};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use syn::{
    braced,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    Ident, LitStr, Token,
};

/// A version: its Cargo feature and its directory of interfaces.
struct Version {
    feature: String,
    dir: LitStr,
}

pub(crate) struct Input {
    /// No feature for the single-directory form.
    versions: Vec<Version>,
    single: bool,
    /// `None`: every interface of the directories.
    services: Option<Vec<Ident>>,
}

impl Parse for Input {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            let dir: LitStr = input.parse()?;
            input.parse::<Token![,]>()?;
            let services = Punctuated::<Ident, Token![,]>::parse_terminated(input)?;
            return Ok(Self {
                versions: vec![Version { feature: String::new(), dir }],
                single: true,
                services: Some(services.into_iter().collect()),
            });
        }
        let mut versions = Vec::new();
        let mut services = None;
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            let content;
            braced!(content in input);
            match key.to_string().as_str() {
                "versions" => {
                    while !content.is_empty() {
                        let feature: LitStr = content.parse()?;
                        content.parse::<Token![=>]>()?;
                        let dir: LitStr = content.parse()?;
                        versions.push(Version { feature: feature.value(), dir });
                        if !content.is_empty() {
                            content.parse::<Token![,]>()?;
                        }
                    }
                }
                "services" => {
                    let list = Punctuated::<Ident, Token![,]>::parse_terminated(&content)?;
                    services = Some(list.into_iter().collect());
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown section `{other}`: `versions` or `services`"),
                    ))
                }
            }
        }
        if versions.is_empty() {
            return Err(input.error("no `versions { \"feature\" => \"dir\", ... }`"));
        }
        Ok(Self { versions, single: false, services })
    }
}

/// A member of a service in some of its versions.
struct Variant {
    member: Member,
    ret: Type,
    /// Indices into the versions that have it (with these parameters and this return type).
    versions: BTreeSet<usize>,
}

pub(crate) fn expand(input: Input) -> syn::Result<TokenStream> {
    let root = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(Span::call_site(), "CARGO_MANIFEST_DIR is not set (not built by cargo?)")
    })?;
    let root = PathBuf::from(root);
    // For each version, its interfaces by name.
    let mut tracked = Vec::new();
    let mut by_version: Vec<BTreeMap<String, (Interface, PathBuf)>> = Vec::new();
    for version in &input.versions {
        let dir = root.join(version.dir.value());
        let files: Vec<PathBuf> = match &input.services {
            Some(services) if input.single => {
                services.iter().map(|s| dir.join(format!("{s}.idl.qi"))).collect()
            }
            _ => {
                let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
                    .map_err(|err| {
                        syn::Error::new(
                            version.dir.span(),
                            format!("cannot read {}: {err}", dir.display()),
                        )
                    })?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.to_string_lossy().ends_with(".idl.qi"))
                    .collect();
                files.sort();
                files
            }
        };
        let mut interfaces = BTreeMap::new();
        for path in files {
            let text = std::fs::read_to_string(&path).map_err(|err| {
                syn::Error::new(version.dir.span(), format!("cannot read {}: {err}", path.display()))
            })?;
            let file = qi_idl::parse(&text).map_err(|err| {
                syn::Error::new(version.dir.span(), format!("{}: {err}", path.display()))
            })?;
            tracked.push(path.display().to_string());
            for interface in file.interfaces {
                interfaces.insert(interface.name.clone(), (interface, path.clone()));
            }
        }
        by_version.push(interfaces);
    }
    let services: Vec<(String, Span)> = match &input.services {
        Some(services) => services.iter().map(|s| (s.to_string(), s.span())).collect(),
        None => {
            let all: BTreeSet<&String> = by_version.iter().flat_map(|v| v.keys()).collect();
            all.into_iter().map(|s| (s.clone(), Span::call_site())).collect()
        }
    };
    let features: Vec<&str> = input.versions.iter().map(|v| v.feature.as_str()).collect();
    let mut out = TokenStream::new();
    for path in tracked {
        out.extend(quote! { const _: &str = include_str!(#path); });
    }
    for (name, span) in services {
        let present: Vec<(usize, &Interface)> = by_version
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.get(&name).map(|(interface, _)| (i, interface)))
            .collect();
        if present.is_empty() {
            let dirs: Vec<String> = input.versions.iter().map(|v| v.dir.value()).collect();
            return Err(syn::Error::new(
                span,
                format!("no interface {name} in {}", dirs.join(", ")),
            ));
        }
        out.extend(expand_service(&name, &present, &features, input.single)?);
    }
    Ok(out)
}

/// The `cfg` of something the versions `has` have, among `features` (none in the single form):
/// built when every selected version has it, or, none selected, when every version has it.
fn cfg(has: &BTreeSet<usize>, features: &[&str], single: bool) -> (TokenStream, TokenStream) {
    if single || has.len() == features.len() {
        return (TokenStream::new(), quote!(true));
    }
    let any = features.iter().map(|f| quote!(feature = #f));
    let lacking: Vec<_> = features
        .iter()
        .enumerate()
        .filter(|(i, _)| !has.contains(i))
        .map(|(_, f)| quote!(not(feature = #f)))
        .collect();
    let predicate = quote!(all(any(#(#any),*), #(#lacking),*));
    (quote!(#[cfg(#predicate)]), quote!(cfg!(#predicate)))
}

fn versions_doc(has: &BTreeSet<usize>, features: &[&str], single: bool) -> String {
    if single {
        return String::new();
    }
    let names: Vec<&str> = has.iter().map(|&i| features[i]).collect();
    format!("\n\nIn: {}.", names.join(", "))
}

fn expand_service(
    name: &str,
    present: &[(usize, &Interface)],
    features: &[&str],
    single: bool,
) -> syn::Result<TokenStream> {
    let ident = Ident::new(name, Span::call_site());
    // The union of the versions' methods, by (name, parameters, return type), in first order.
    let mut variants: Vec<Variant> = Vec::new();
    for &(version, interface) in present {
        for member in &interface.members {
            let MemberKind::Method { ret } = &member.kind else {
                continue; // signals and properties: NAOqi 2.1's modules have none
            };
            let params = member.params_signature();
            match variants.iter_mut().find(|v| {
                v.member.name == member.name
                    && v.member.params_signature() == params
                    && &v.ret == ret
            }) {
                Some(variant) => {
                    variant.versions.insert(version);
                }
                None => variants.push(Variant {
                    member: member.clone(),
                    ret: ret.clone(),
                    versions: [version].into(),
                }),
            }
        }
    }
    // The Rust names, over the members by (name, parameters): a method whose return type changed
    // keeps its name, its variants never built together.
    let mut keyed: Vec<Member> = Vec::new();
    for variant in &variants {
        if !keyed.iter().any(|m| {
            m.name == variant.member.name
                && m.params_signature() == variant.member.params_signature()
        }) {
            keyed.push(variant.member.clone());
        }
    }
    let merged = Interface {
        name: name.to_owned(),
        doc: present[0].1.doc.clone(),
        members: keyed.clone(),
    };
    let names = qi_idl::method_names(&merged);
    let rust_name = |member: &Member| -> String {
        let i = keyed
            .iter()
            .position(|m| m.name == member.name && m.params_signature() == member.params_signature())
            .expect("keyed");
        let name = names[i].clone().expect("a method");
        // A method named as an item of the proxy itself gets a trailing underscore (`connect_`).
        if RESERVED.contains(&name.as_str()) {
            format!("{name}_")
        } else {
            name
        }
    };

    let mut members = Vec::new();
    let mut methods = Vec::new();
    for (index, variant) in variants.iter().enumerate() {
        let member = &variant.member;
        let (m_name, m_params, m_ret) =
            (&member.name, member.params_signature(), variant.ret.signature());
        let (cfg_attr, enabled) = cfg(&variant.versions, features, single);
        members.push(quote! {
            ::qi::proxy::Member { name: #m_name, params: #m_params, ret: #m_ret, enabled: #enabled }
        });
        let fn_ident = rust_ident(&rust_name(member));
        let params: Vec<_> = member
            .params
            .iter()
            .map(|p| (rust_ident(&qi_idl::snake_case(&p.name)), param_type(&p.ty)))
            .collect();
        let decls = params.iter().map(|(n, t)| quote!(#n: #t));
        let arity = params.len();
        let args = params.iter().map(|(n, _)| quote!(&#n as &(dyn ::qi::proxy::Arg + Sync)));
        let mut doc = member.doc.clone();
        if !doc.is_empty() {
            doc.push_str("\n\n");
        }
        doc.push_str(&format!("`{name}.{m_name}::{m_params}` → `{m_ret}`."));
        doc.push_str(&versions_doc(&variant.versions, features, single));
        let ret_ty = owned_type(&variant.ret);
        let call = |r: TokenStream| {
            quote! {
                let __args: [&(dyn ::qi::proxy::Arg + Sync); #arity] = [#(#args),*];
                ::qi::proxy::Transport::call::<#r>(
                    &self.transport, #index, &Self::MEMBERS[#index], &__args,
                ).await
            }
        };
        let body = if is_dynamic(&variant.ret) {
            let call = call(quote!(::qi::proxy::DynamicReturn));
            quote! { #call.map(|r| r.0) }
        } else {
            call(ret_ty.clone())
        };
        methods.push(quote! {
            #cfg_attr
            #[doc = #doc]
            pub async fn #fn_ident(&self, #(#decls),*) -> ::qi::Result<#ret_ty> {
                #body
            }
        });
    }
    let service_versions: BTreeSet<usize> = present.iter().map(|(v, _)| *v).collect();
    let (service_cfg, _) = cfg(&service_versions, features, single);
    let interface_doc = &present[0].1.doc;
    let doc = format!(
        "A proxy to the service `{name}`, its calls going through the transport `T`: \
         [`qi::proxy::Remote`] (default), [`qi::proxy::InProcess`] or [`qi::proxy::Auto`].{}{}",
        if interface_doc.is_empty() { String::new() } else { format!("\n\n{interface_doc}") },
        versions_doc(&service_versions, features, single),
    );
    let count = members.len();
    Ok(quote! {
        #service_cfg
        #[doc = #doc]
        #[derive(Clone)]
        pub struct #ident<T = ::qi::proxy::Remote> {
            transport: T,
        }

        #service_cfg
        impl<T> #ident<T> {
            /// The name of the service.
            pub const NAME: &'static str = #name;
            /// Its methods, in every listed version (see `Member::enabled`).
            pub const MEMBERS: &'static [::qi::proxy::Member; #count] = &[#(#members),*];

            /// A proxy over a transport made elsewhere.
            pub fn from_transport(transport: T) -> Self {
                Self { transport }
            }

            /// The transport of the proxy.
            pub fn transport(&self) -> &T {
                &self.transport
            }
        }

        #service_cfg
        impl #ident<::qi::proxy::Remote> {
            /// The service of the node's space, its methods resolved against it.
            pub async fn connect<SD: ::qi::ServiceDirectory>(
                node: &::qi::Node<SD>,
            ) -> ::qi::Result<Self> {
                ::qi::proxy::Remote::connect(node, Self::NAME, Self::MEMBERS)
                    .await
                    .map(Self::from_transport)
            }

            /// The methods of the selected versions the service lacks.
            pub fn missing(&self) -> ::std::vec::Vec<::std::string::String> {
                self.transport.missing(Self::MEMBERS)
            }
        }

        #service_cfg
        impl #ident<::qi::proxy::InProcess> {
            /// The module of the NAOqi process this library is loaded in, called in place; the
            /// calls run on the blocking threads of the Tokio runtime.
            pub fn in_process() -> ::qi::Result<Self> {
                ::qi::proxy::InProcess::new(Self::NAME, Self::MEMBERS).map(Self::from_transport)
            }

            /// As [`in_process`](Self::in_process), the calls running on the thread that polls
            /// them: no thread crossed.
            pub fn in_process_inline() -> ::qi::Result<Self> {
                ::qi::proxy::InProcess::inline(Self::NAME, Self::MEMBERS).map(Self::from_transport)
            }
        }

        #service_cfg
        impl #ident<::qi::proxy::Auto> {
            /// In place when the module is in this process, else through the node.
            pub async fn auto<SD: ::qi::ServiceDirectory>(
                node: &::qi::Node<SD>,
            ) -> ::qi::Result<Self> {
                ::qi::proxy::Auto::new(node, Self::NAME, Self::MEMBERS)
                    .await
                    .map(Self::from_transport)
            }
        }

        #service_cfg
        impl<T: ::qi::proxy::Transport> #ident<T> {
            #(#methods)*
        }
    })
}

/// The items of a generated proxy, which its methods' names must not take.
const RESERVED: &[&str] = &[
    "connect", "missing", "in_process", "in_process_inline", "auto", "from_transport", "transport",
];

/// A type carried as a dynamic value: `any`, objects, and tuples (not typed here yet).
fn is_dynamic(t: &Type) -> bool {
    match t {
        Type::Any | Type::Obj | Type::Tuple(_) => true,
        Type::Vec(t) | Type::Opt(t) => is_dynamic(t),
        Type::Map(k, v) => is_dynamic(k) || is_dynamic(v),
        _ => false,
    }
}

fn value_type() -> TokenStream {
    quote!(::qi::value::Value<'static>)
}

/// The type of a parameter: borrowed where it can be (`&str`, `&[&str]`, `&[f32]`).
fn param_type(t: &Type) -> TokenStream {
    match t {
        Type::Str => quote!(&str),
        t if is_dynamic(t) => {
            let v = value_type();
            quote!(&#v)
        }
        Type::Vec(inner) => {
            let elem = match &**inner {
                Type::Str => quote!(&str),
                other => owned_type(other),
            };
            quote!(&[#elem])
        }
        Type::Map(..) => {
            let o = owned_type(t);
            quote!(&#o)
        }
        other => owned_type(other),
    }
}

/// The owned Rust type of a qilang type.
fn owned_type(t: &Type) -> TokenStream {
    if is_dynamic(t) {
        return value_type();
    }
    match t {
        Type::Unit => quote!(()),
        Type::Bool => quote!(bool),
        Type::Int { bits, signed } => {
            let i = format_ident!("{}{}", if *signed { "i" } else { "u" }, bits);
            quote!(#i)
        }
        Type::Float32 => quote!(f32),
        Type::Float64 => quote!(f64),
        Type::Str => quote!(::std::string::String),
        Type::Vec(t) => {
            let t = owned_type(t);
            quote!(::std::vec::Vec<#t>)
        }
        Type::Opt(t) => {
            let t = owned_type(t);
            quote!(::std::option::Option<#t>)
        }
        Type::Map(k, v) => {
            let (k, v) = (owned_type(k), owned_type(v));
            quote!(::std::collections::BTreeMap<#k, #v>)
        }
        Type::Any | Type::Obj | Type::Tuple(_) => value_type(),
    }
}

/// An identifier, raw when it is a Rust keyword (`r#move`, `r#type`).
fn rust_ident(name: &str) -> Ident {
    const KEYWORDS: &[&str] = &[
        "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else",
        "enum", "extern", "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "macro",
        "match", "mod", "move", "mut", "priv", "pub", "ref", "return", "static", "struct",
        "trait", "true", "try", "type", "typeof", "unsafe", "use", "virtual", "where", "while",
        "yield", "abstract", "become", "do", "final", "override", "unsized",
    ];
    if KEYWORDS.contains(&name) {
        Ident::new_raw(name, Span::call_site())
    } else if name == "self" || name == "Self" || name == "super" {
        format_ident!("{name}_")
    } else {
        Ident::new(name, Span::call_site())
    }
}

