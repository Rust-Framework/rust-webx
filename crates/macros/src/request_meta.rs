use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote, ToTokens};
use syn::{
    parenthesized, parse_macro_input, spanned::Spanned, Attribute, Data, DeriveInput, Field,
    Fields, GenericArgument, Ident, LitStr, Meta, PathArguments, Token, Type,
};

/// `#[derive(WebxRequestMeta)]` — declares where each request field comes from.
///
/// The derive compiles one declaration into both the runtime binder
/// (`webx::RequestModel`) and the OpenAPI parameter metadata, so the two cannot
/// disagree.
///
/// # Field sources
///
/// | Attribute | Source |
/// |-----------|--------|
/// | `#[frompath("id")]` | the `{id}` route segment |
/// | `#[fromquery("q")]` | query string (repeatable, comma lists expand) |
/// | `#[fromquery(nested)]` | bind the field as its own `RequestModel` from the request |
/// | `#[frombody]` | the JSON body (key from `#[serde(rename)]`) |
/// | `#[fromform("title")]` | a `multipart/form-data` text part |
/// | `#[fromfile("avatar")]` | a `multipart/form-data` file part |
/// | `#[fromheader("X-Name")]` | an HTTP header (case-insensitive) |
/// | `#[fromclaim("tenant")]` | a claim of the authenticated principal |
/// | `#[fromclaim(optional)]` | an `Option<IdentityUser>` identity that may stay anonymous |
/// | `#[fromclient]` | trusted client information (`ClientInfo`) resolved by the host |
///
/// Every marker except `#[frombody]` takes an optional source key, defaulting to
/// the field name (with `_` → `-` for headers); `#[fromclaim]` additionally
/// accepts the bare keywords `optional` and `identity`.
///
/// `#[fromclaim(optional)]` is the explicit opt-in for anonymous access to an
/// `Option<IdentityUser>` field (**fail-closed**): declaring the field with a
/// bare `#[fromclaim]` is a compile error, and so is `optional` on a required
/// `IdentityUser` or on a plain claim. A request may carry at most one identity
/// field. `#[fromfile]` requires a `FormFile`-shaped field.
///
/// Unmarked fields follow the request method:
///
/// | Request | Order |
/// |---------|-------|
/// | `GET` / `HEAD` / `DELETE` / `OPTIONS` | query, then route |
/// | `POST` / `PUT` / `PATCH` | body, then form, then query |
/// | `multipart/form-data` | form, then query |
///
/// Header and claim values are never implicit.
///
/// # Body fields
///
/// Body fields bind one by one from the JSON object, so presence is exact:
/// `rename`, `rename_all`, `alias`, `default`, `flatten` and custom
/// deserializers all keep their serde meaning, and an absent key falls through
/// to the next source in the chain.
///
/// # Types
///
/// Known scalars (`String`, integers, floats, `bool`, `char`) bind from any
/// source. `Option<T>` and `Vec<T>` are optional. Any other type is a composite
/// (`ComponentModel`, `Vec<ComponentModel>`, `#[serde(flatten)]` fields) and
/// binds from the JSON body; a custom scalar (`Uuid`, an enum) binds from
/// query/path/header/claim only when marked explicitly.
///
/// `#[request(queryall)]` forces unmarked fields to the query string.
///
/// # Validation
///
/// `#[validate(<rules>)]` adds input-shape checks that run inside `bind`, after
/// the field is bound and before the handler: a failure is a `400` folded into
/// the same `errors` map as a binding failure. Every rule also has a bare
/// alias — `#[validate(email)]` and `#[email]` are the same rule, parsed by the
/// same code and reflected into the same OpenAPI constraint.
///
/// | Rule | Applies to |
/// |------|------------|
/// | `required` | `String`, collections, `Option<T>` |
/// | `length(min = N, max = N)` | `String` (characters), `Vec<T>` (items) |
/// | `range(min = N, max = N)` | numeric scalars |
/// | `multiple_of = N` | numeric scalars |
/// | `email`, `url`, `uuid`, `phone`, `id_card` | `String` |
/// | `pattern = "regex"` | `String` (syntax checked at compile time) |
/// | `one_of("a", "b")` | `String` |
/// | `starts_with` / `ends_with` / `contains = "text"` | `String` |
/// | `each(<rules>)` | `Vec<T>` (rules run per item) |
/// | `eq_field` / `ne_field` / `lt_field` / `le_field` / `gt_field` / `ge_field` | scalar fields of the same type |
/// | `custom = "path::to::fn"` | any field (`fn(&T) -> Result<(), String>`) |
pub fn derive_request_meta(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

// ---------------------------------------------------------------------------
// Source classification
// ---------------------------------------------------------------------------

/// Where a field's value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src {
    Path,
    Query,
    Form,
    File,
    Header,
    Claim,
    Body,
    /// The trusted client information resolved by the host (`ClientInfo`).
    Client,
    /// No marker: resolved from the request method.
    Auto,
}

impl Src {
    fn as_str(self) -> &'static str {
        match self {
            Src::Path => "path",
            Src::Query => "query",
            Src::Form | Src::File => "form",
            Src::Header => "header",
            Src::Claim => "claim",
            // Client info is not a request parameter; it is never advertised in
            // OpenAPI metadata (`param_meta` skips it).
            Src::Client => "client",
            Src::Body => "body",
            Src::Auto => "",
        }
    }
}

/// The shape of a field's type, which decides how values are collected.
#[derive(Clone)]
enum Shape {
    /// A single value parsed with `FromStr`.
    Scalar(Type),
    /// `Option<T>`.
    Optional(Type),
    /// `Vec<T>`.
    Many(Type),
    /// `Option<Vec<T>>`.
    OptionalMany(Type),
    /// `FormFile`.
    File,
    /// `Option<FormFile>`.
    OptionalFile,
    /// `Vec<FormFile>`.
    Files,
}

impl Shape {
    fn value_ty(&self) -> Option<&Type> {
        match self {
            Shape::Scalar(ty) | Shape::Optional(ty) | Shape::Many(ty) | Shape::OptionalMany(ty) => {
                Some(ty)
            }
            Shape::File | Shape::OptionalFile | Shape::Files => None,
        }
    }

    fn is_file(&self) -> bool {
        matches!(self, Shape::File | Shape::OptionalFile | Shape::Files)
    }

    /// The shape of one collection element (`Vec<T>` / `Option<Vec<T>>`).
    fn element_shape(&self) -> Option<Shape> {
        match self {
            Shape::Many(ty) | Shape::OptionalMany(ty) => Some(shape_of(ty)),
            _ => None,
        }
    }

    /// Whether an absent value is acceptable (and therefore not "required").
    fn is_optional(&self) -> bool {
        matches!(
            self,
            Shape::Optional(_)
                | Shape::Many(_)
                | Shape::OptionalMany(_)
                | Shape::OptionalFile
                | Shape::Files
        )
    }

    fn is_scalar(&self) -> bool {
        matches!(self, Shape::Scalar(_))
    }
}

/// Classify `ty` as scalar / optional / list / file.
fn shape_of(ty: &Type) -> Shape {
    let Type::Path(tp) = ty else {
        return Shape::Scalar(ty.clone());
    };
    let Some(last) = tp.path.segments.last() else {
        return Shape::Scalar(ty.clone());
    };

    match last.ident.to_string().as_str() {
        "FormFile" => Shape::File,
        "Option" => match first_generic(last) {
            Some(inner) => match shape_of(inner) {
                Shape::File => Shape::OptionalFile,
                Shape::Many(item) => Shape::OptionalMany(item),
                _ => Shape::Optional(inner.clone()),
            },
            None => Shape::Optional(ty.clone()),
        },
        "Vec" => match first_generic(last) {
            Some(inner) if matches!(shape_of(inner), Shape::File) => Shape::Files,
            Some(inner) => Shape::Many(inner.clone()),
            None => Shape::Many(ty.clone()),
        },
        _ => Shape::Scalar(ty.clone()),
    }
}

/// Whether `ty` is the framework's `IdentityUser` identity (or `Option` of it).
fn is_current_user(ty: &Type) -> bool {
    match shape_of(ty) {
        Shape::Scalar(inner) | Shape::Optional(inner) => path_ends_with(&inner, "IdentityUser"),
        _ => false,
    }
}

/// Whether `ty` is the framework's `ClientInfo` (only the non-optional form).
fn is_client_info(ty: &Type) -> bool {
    match shape_of(ty) {
        Shape::Scalar(inner) => path_ends_with(&inner, "ClientInfo"),
        _ => false,
    }
}

fn path_ends_with(ty: &Type, name: &str) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .map(|segment| segment.ident == name)
        .unwrap_or(false)
}

fn first_generic(segment: &syn::PathSegment) -> Option<&Type> {
    match &segment.arguments {
        PathArguments::AngleBracketed(args) => match args.args.first() {
            Some(GenericArgument::Type(ty)) => Some(ty),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a type can be parsed from a string.
fn is_known_scalar(ty: &Type) -> bool {
    let Type::Path(tp) = ty else {
        return false;
    };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    matches!(
        last.ident.to_string().as_str(),
        "String"
            | "str"
            | "char"
            | "bool"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
    )
}

/// A short OpenAPI / error-message type name.
fn type_hint(ty: &Type) -> &'static str {
    let Type::Path(tp) = ty else {
        return "string";
    };
    let Some(last) = tp.path.segments.last() else {
        return "string";
    };
    match last.ident.to_string().as_str() {
        "String" | "str" | "char" => "string",
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128"
        | "usize" => "integer",
        "f32" | "f64" => "number",
        "bool" => "boolean",
        "Option" | "Vec" => first_generic(last).map(type_hint).unwrap_or("string"),
        "FormFile" => "binary",
        _ => "string",
    }
}

// ---------------------------------------------------------------------------
// serde attributes
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum DefaultKind {
    Bare,
    Path(syn::Path),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameRule {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "lowercase" => RenameRule::Lower,
            "UPPERCASE" => RenameRule::Upper,
            "PascalCase" => RenameRule::Pascal,
            "camelCase" => RenameRule::Camel,
            "snake_case" => RenameRule::Snake,
            "SCREAMING_SNAKE_CASE" => RenameRule::ScreamingSnake,
            "kebab-case" => RenameRule::Kebab,
            "SCREAMING-KEBAB-CASE" => RenameRule::ScreamingKebab,
            _ => return None,
        })
    }

    fn apply(self, field: &str) -> String {
        let words: Vec<String> = field
            .split('_')
            .filter(|word| !word.is_empty())
            .map(|word| word.to_ascii_lowercase())
            .collect();
        let capitalize = |word: &str| -> String {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        };
        match self {
            RenameRule::Lower => words.concat(),
            RenameRule::Upper => words.concat().to_ascii_uppercase(),
            RenameRule::Snake => words.join("_"),
            RenameRule::ScreamingSnake => words.join("_").to_ascii_uppercase(),
            RenameRule::Kebab => words.join("-"),
            RenameRule::ScreamingKebab => words.join("-").to_ascii_uppercase(),
            RenameRule::Pascal => words.iter().map(|w| capitalize(w)).collect(),
            RenameRule::Camel => words
                .iter()
                .enumerate()
                .map(|(index, word)| {
                    if index == 0 {
                        word.clone()
                    } else {
                        capitalize(word)
                    }
                })
                .collect(),
        }
    }
}

/// Container-level `#[serde(...)]` facts.
#[derive(Default)]
struct ContainerSerde {
    rename_all: Option<RenameRule>,
    deny_unknown_fields: bool,
    default: Option<DefaultKind>,
    transparent: bool,
}

fn container_serde(attrs: &[Attribute]) -> syn::Result<ContainerSerde> {
    let mut flags = ContainerSerde::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                let lit: LitStr = meta.value()?.parse()?;
                flags.rename_all = RenameRule::parse(&lit.value());
                if flags.rename_all.is_none() {
                    return Err(syn::Error::new_spanned(
                        &lit,
                        "unsupported `rename_all` rule; expected lowercase, UPPERCASE, \
                         PascalCase, camelCase, snake_case, SCREAMING_SNAKE_CASE, kebab-case \
                         or SCREAMING-KEBAB-CASE",
                    ));
                }
                return Ok(());
            }
            if meta.path.is_ident("deny_unknown_fields") {
                flags.deny_unknown_fields = true;
                return Ok(());
            }
            if meta.path.is_ident("transparent") {
                flags.transparent = true;
                return Ok(());
            }
            if meta.path.is_ident("default") {
                flags.default = Some(default_kind(meta)?);
                return Ok(());
            }
            consume_meta_value(meta)
        })?;
    }
    Ok(flags)
}

fn default_kind(meta: syn::meta::ParseNestedMeta<'_>) -> syn::Result<DefaultKind> {
    if meta.input.peek(Token![=]) {
        let lit: LitStr = meta.value()?.parse()?;
        let path: syn::Path = lit.parse()?;
        Ok(DefaultKind::Path(path))
    } else {
        Ok(DefaultKind::Bare)
    }
}

/// Field-level `#[serde(...)]` facts that affect binding.
#[derive(Default)]
struct FieldSerde {
    skip: bool,
    flatten: bool,
    custom: Option<CustomKind>,
    default: Option<DefaultKind>,
    rename: Option<String>,
    aliases: Vec<String>,
}

enum CustomKind {
    With(LitStr),
    DeserializeWith(LitStr),
}

fn field_serde(attrs: &[Attribute]) -> syn::Result<FieldSerde> {
    let mut flags = FieldSerde::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                flags.skip = true;
                return Ok(());
            }
            if meta.path.is_ident("flatten") {
                flags.flatten = true;
                return Ok(());
            }
            if meta.path.is_ident("with") {
                flags.custom = Some(CustomKind::With(meta.value()?.parse()?));
                return Ok(());
            }
            if meta.path.is_ident("deserialize_with") {
                flags.custom = Some(CustomKind::DeserializeWith(meta.value()?.parse()?));
                return Ok(());
            }
            if meta.path.is_ident("default") {
                flags.default = Some(default_kind(meta)?);
                return Ok(());
            }
            if meta.path.is_ident("alias") {
                let lit: LitStr = meta.value()?.parse()?;
                flags.aliases.push(lit.value());
                return Ok(());
            }
            if meta.path.is_ident("rename") {
                // `rename = "x"` or `rename(serialize = "...", deserialize = "...")`.
                if meta.input.peek(Token![=]) {
                    let lit: LitStr = meta.value()?.parse()?;
                    flags.rename = Some(lit.value());
                } else if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|inner| {
                        let value: LitStr = inner.value()?.parse()?;
                        if inner.path.is_ident("deserialize") {
                            flags.rename = Some(value.value());
                        }
                        Ok(())
                    })?;
                }
                return Ok(());
            }
            consume_meta_value(meta)
        })?;
    }
    Ok(flags)
}

/// Consume an attribute argument we do not interpret.
fn consume_meta_value(meta: syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    if meta.input.peek(Token![=]) {
        let _: syn::Expr = meta.value()?.parse()?;
    } else if meta.input.peek(syn::token::Paren) {
        let content;
        parenthesized!(content in meta.input);
        let _: TokenStream2 = content.parse()?;
    }
    Ok(())
}

/// Read `#[request(queryall)]`; reject unknown options.
fn query_all_option(input: &DeriveInput) -> syn::Result<bool> {
    let mut query_all = false;
    for attr in &input.attrs {
        if !attr.path().is_ident("request") {
            continue;
        }
        match &attr.meta {
            Meta::List(_) => attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("queryall") {
                    query_all = true;
                    Ok(())
                } else {
                    Err(meta.error(
                        "unknown `#[request]` option; expected `queryall` \
                         (`#[request(queryall)]`)",
                    ))
                }
            })?,
            Meta::Path(_) => {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`#[request]` needs an argument; write `#[request(queryall)]`",
                ))
            }
            Meta::NameValue(meta) => {
                return Err(syn::Error::new_spanned(
                    meta,
                    "`#[request]` takes an option list, not `=`",
                ))
            }
        }
    }
    Ok(query_all)
}

/// A `#[from*]` declaration on a field.
#[derive(Clone)]
struct SourceDecl {
    /// Where the value comes from.
    src: Src,
    /// The explicit source key; `None` falls back to the field name.
    key: Option<String>,
    /// `#[fromclaim(optional)]`: anonymous callers are explicitly allowed.
    ///
    /// Only meaningful on an `Option<IdentityUser>` identity field, where it is
    /// the fail-closed opt-in for anonymous access.
    optional: bool,
    /// `#[fromclaim(identity)]`: reserved identity marker.
    ///
    /// An `IdentityUser` field already binds from the principal; the keyword is
    /// parsed now so the syntax stays stable, and it is rejected elsewhere.
    identity: bool,
    /// `#[fromquery(nested)]`: bind the field as its own `RequestModel`.
    nested: bool,
}

impl SourceDecl {
    fn new(src: Src) -> Self {
        Self {
            src,
            key: None,
            optional: false,
            identity: false,
            nested: false,
        }
    }
}

/// The parsed arguments of `#[fromclaim(...)]`.
///
/// A claim declaration accepts one optional string key plus the bare keywords
/// `optional` and `identity`, separated by commas:
/// `#[fromclaim("sub")]`, `#[fromclaim(optional)]`, `#[fromclaim(optional, identity)]`.
struct ClaimArgs {
    key: Option<String>,
    optional: bool,
    identity: bool,
}

impl syn::parse::Parse for ClaimArgs {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            key: None,
            optional: false,
            identity: false,
        };

        while !input.is_empty() {
            if input.peek(LitStr) {
                let lit: LitStr = input.parse()?;
                let value = lit.value();
                if value.is_empty() {
                    return Err(syn::Error::new_spanned(
                        &lit,
                        "a source key must not be empty",
                    ));
                }
                if args.key.is_some() {
                    return Err(syn::Error::new_spanned(
                        &lit,
                        "`#[fromclaim]` takes at most one claim key",
                    ));
                }
                args.key = Some(value);
            } else {
                let keyword: Ident = input.parse()?;
                match keyword.to_string().as_str() {
                    "optional" => args.optional = true,
                    "identity" => args.identity = true,
                    other => {
                        return Err(syn::Error::new_spanned(
                            &keyword,
                            format!(
                                "unknown `#[fromclaim]` option `{other}`; expected \
                                 `optional`, `identity`, or a string claim key"
                            ),
                        ))
                    }
                }
            }

            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }

        Ok(args)
    }
}

/// The source declared on `field`, if any.
fn declared_source(field: &Field) -> syn::Result<Option<SourceDecl>> {
    let mut found: Option<SourceDecl> = None;

    for attr in &field.attrs {
        let src = if attr.path().is_ident("frompath") {
            Src::Path
        } else if attr.path().is_ident("fromquery") {
            Src::Query
        } else if attr.path().is_ident("frombody") {
            Src::Body
        } else if attr.path().is_ident("fromform") {
            Src::Form
        } else if attr.path().is_ident("fromfile") {
            Src::File
        } else if attr.path().is_ident("fromheader") {
            Src::Header
        } else if attr.path().is_ident("fromclaim") {
            Src::Claim
        } else if attr.path().is_ident("fromclient") {
            Src::Client
        } else {
            continue;
        };

        if found.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "a field may declare only one source; remove the extra `#[from*]`",
            ));
        }

        let mut decl = SourceDecl::new(src);
        match &attr.meta {
            Meta::Path(_) => {}
            Meta::List(list) if src == Src::Body => {
                return Err(syn::Error::new_spanned(
                    list,
                    "`#[frombody]` takes no key; control the JSON key with `#[serde(rename)]`",
                ))
            }
            Meta::List(list) if src == Src::Claim => {
                let args: ClaimArgs = list.parse_args()?;
                decl.key = args.key;
                decl.optional = args.optional;
                decl.identity = args.identity;
            }
            Meta::List(list) if src == Src::Client => {
                return Err(syn::Error::new_spanned(
                    list,
                    "`#[fromclient]` takes no key; the whole ClientInfo is bound from the request",
                ))
            }
            Meta::List(list) if src == Src::Query => {
                let tokens: TokenStream2 = list.parse_args()?;
                if tokens.to_string() == "nested" {
                    decl.nested = true;
                } else {
                    let lit: LitStr = syn::parse2(tokens)?;
                    let value = lit.value();
                    if value.is_empty() {
                        return Err(syn::Error::new_spanned(
                            &lit,
                            "a source key must not be empty",
                        ));
                    }
                    decl.key = Some(value);
                }
            }
            Meta::List(list) => {
                if list.tokens.to_string() == "nested" {
                    return Err(syn::Error::new_spanned(
                        list,
                        "`nested` is only supported on `#[fromquery(nested)]`",
                    ));
                }
                let lit: LitStr = list.parse_args()?;
                let value = lit.value();
                if value.is_empty() {
                    return Err(syn::Error::new_spanned(
                        &lit,
                        "a source key must not be empty",
                    ));
                }
                decl.key = Some(value);
            }
            Meta::NameValue(_) => {
                return Err(syn::Error::new_spanned(
                    attr,
                    "pass the source key as an argument: `#[fromquery(\"q\")]`",
                ))
            }
        }

        found = Some(decl);
    }

    Ok(found)
}

// ---------------------------------------------------------------------------
// Field model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Normal,
    Flatten,
    Custom,
}

/// A per-rule message override.
///
/// The default message is generated from the rule (English, deterministic); an
/// override replaces it either with literal text or with a resource key the
/// host's `IStringLocalizer` resolves at request time.
#[derive(Clone)]
enum Message {
    /// Literal text. In `each(...)`, `{}` is replaced by the failing index.
    Literal(String),
    /// Resource key; falls back to the generated default when it is missing.
    Key(String),
}

/// One rule plus its optional message override.
#[derive(Clone)]
struct Rule {
    kind: ValidationRule,
    message: Option<Message>,
}

impl Rule {
    fn new(kind: ValidationRule) -> Self {
        Self {
            kind,
            message: None,
        }
    }
}

/// One `#[validate(...)]` rule compiled into the request binder.
#[derive(Clone)]
enum ValidationRule {
    /// `required`: the value is present and not empty.
    Required,
    /// `length(min = .., max = ..)` for strings (characters) / collections (items).
    Length { min: Option<u64>, max: Option<u64> },
    /// `range(min = .., max = ..)` for numeric scalars.
    Range {
        min: Option<NumberBound>,
        max: Option<NumberBound>,
    },
    /// `multiple_of = N` for numeric scalars.
    MultipleOf(NumberBound),
    /// `email` for strings.
    Email,
    /// `url` for strings.
    Url,
    /// `uuid` for strings.
    Uuid,
    /// `phone` for strings.
    Phone,
    /// `id_card` for strings.
    IdCard,
    /// `pattern = "..."` for strings; the syntax is checked at compile time.
    Pattern(String),
    /// `one_of("a", "b")` for strings.
    OneOf(Vec<String>),
    /// `starts_with = "..."` for strings.
    StartsWith(String),
    /// `ends_with = "..."` for strings.
    EndsWith(String),
    /// `contains = "..."` for strings.
    Contains(String),
    /// `each(...)`: every item of a collection must satisfy the nested rules.
    Each(Vec<Rule>),
    /// `nested`: run the field type's own rules on the value.
    ///
    /// The body path decodes nested objects with `serde`, so their `bind` never
    /// runs; this is the explicit opt-in that applies the nested model's rules
    /// anyway (errors are prefixed with the field name).
    Nested,
    /// Cross-field comparison against another field of the same request.
    FieldCmp { other: Ident, op: FieldOp },
    /// `custom = "path::to::fn"` (`fn(&T) -> Result<(), String>`).
    Custom(syn::Path),
}

/// The comparison a `eq_field` / `lt_field` family rule performs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl FieldOp {
    fn operator(self) -> TokenStream2 {
        match self {
            FieldOp::Eq => quote! { == },
            FieldOp::Ne => quote! { != },
            FieldOp::Lt => quote! { < },
            FieldOp::Le => quote! { <= },
            FieldOp::Gt => quote! { > },
            FieldOp::Ge => quote! { >= },
        }
    }

    fn word(self) -> &'static str {
        match self {
            FieldOp::Eq => "match",
            FieldOp::Ne => "differ from",
            FieldOp::Lt => "be less than",
            FieldOp::Le => "be at most",
            FieldOp::Gt => "be greater than",
            FieldOp::Ge => "be at least",
        }
    }
}

/// The rule names one `#[validate(...)]` (or bare attribute) accepts.
const RULE_NAMES: &str = "`required`, `length`, `range`, `multiple_of`, `email`, `url`, \
`uuid`, `phone`, `id_card`, `pattern`, `one_of`, `starts_with`, `ends_with`, `contains`, \
`each`, `nested`, `eq_field`, `ne_field`, `lt_field`, `le_field`, `gt_field`, `ge_field`, \
`custom` (every rule also accepts `message = \"...\"` / `message_key = \"...\"`)";

#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Required,
    Length,
    Range,
    MultipleOf,
    Email,
    Url,
    Uuid,
    Phone,
    IdCard,
    Pattern,
    OneOf,
    StartsWith,
    EndsWith,
    Contains,
    Each,
    Nested,
    Custom,
    EqField,
    NeField,
    LtField,
    LeField,
    GtField,
    GeField,
}

impl RuleKind {
    fn from_ident(ident: &Ident) -> Option<Self> {
        Some(match ident.to_string().as_str() {
            "required" => Self::Required,
            "length" => Self::Length,
            "range" => Self::Range,
            "multiple_of" => Self::MultipleOf,
            "email" => Self::Email,
            "url" => Self::Url,
            "uuid" => Self::Uuid,
            "phone" => Self::Phone,
            "id_card" => Self::IdCard,
            "pattern" => Self::Pattern,
            "one_of" => Self::OneOf,
            "starts_with" => Self::StartsWith,
            "ends_with" => Self::EndsWith,
            "contains" => Self::Contains,
            "each" => Self::Each,
            "nested" => Self::Nested,
            "custom" => Self::Custom,
            "eq_field" => Self::EqField,
            "ne_field" => Self::NeField,
            "lt_field" => Self::LtField,
            "le_field" => Self::LeField,
            "gt_field" => Self::GtField,
            "ge_field" => Self::GeField,
            _ => return None,
        })
    }

    /// The comparison of a cross-field rule.
    fn field_op(self) -> Option<FieldOp> {
        Some(match self {
            Self::EqField => FieldOp::Eq,
            Self::NeField => FieldOp::Ne,
            Self::LtField => FieldOp::Lt,
            Self::LeField => FieldOp::Le,
            Self::GtField => FieldOp::Gt,
            Self::GeField => FieldOp::Ge,
            _ => return None,
        })
    }

    /// The comparison rule's own name (for diagnostics).
    fn field_rule_name(self) -> &'static str {
        match self {
            Self::EqField => "eq_field",
            Self::NeField => "ne_field",
            Self::LtField => "lt_field",
            Self::LeField => "le_field",
            Self::GtField => "gt_field",
            Self::GeField => "ge_field",
            _ => unreachable!("not a cross-field rule"),
        }
    }
}

/// One numeric bound: the literal for the comparison and its value for OpenAPI.
#[derive(Clone)]
struct NumberBound {
    literal: TokenStream2,
    value: f64,
    /// Whether the literal was written as a float (`3.5` vs `3`).
    float: bool,
}

/// One rule invocation's arguments, normalized from either surface form.
///
/// `#[validate(length(min = 2))]` and the alias `#[length(min = 2)]` both reach
/// [`apply_rule`] as [`RuleArgs::Paren`]; `#[validate(pattern = "...")]` and
/// `#[pattern = "..."]` both arrive as [`RuleArgs::Expr`]. Keeping one parser for
/// both spellings is what makes the alias a *synonym* instead of a second
/// implementation that can drift.
enum RuleArgs<'a> {
    Bare,
    Expr(syn::Expr),
    Paren(syn::parse::ParseStream<'a>),
}

/// Parse every validation rule on `field`, in either spelling.
///
/// Rules are validated against the field's shape here (compile-time error instead
/// of a runtime surprise); repeated attributes and repeated rules compose in
/// declaration order.
fn parse_validation(field: &Field, shape: &Shape) -> syn::Result<Vec<Rule>> {
    let mut rules = Vec::new();
    for attr in &field.attrs {
        if attr.path().is_ident("validate") {
            match &attr.meta {
                Meta::List(_) => attr.parse_args_with(|input: syn::parse::ParseStream<'_>| {
                    parse_rule_list(input, shape, &mut rules)
                })?,
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "write the rules inside the attribute: `#[validate(length(min = 2))]`",
                    ))
                }
            }
            continue;
        }

        // A bare rule name is the alias for `#[validate(<rule>)]`.
        let Some(kind) = attr.path().get_ident().and_then(RuleKind::from_ident) else {
            continue;
        };
        let span = attr
            .path()
            .get_ident()
            .map_or_else(|| attr.path().span(), Ident::span);
        match &attr.meta {
            Meta::Path(_) => apply_rule(kind, RuleArgs::Bare, span, shape, &mut rules)?,
            Meta::NameValue(named) => {
                apply_rule(
                    kind,
                    RuleArgs::Expr(named.value.clone()),
                    span,
                    shape,
                    &mut rules,
                )?;
            }
            Meta::List(_) => attr.parse_args_with(|input: syn::parse::ParseStream<'_>| {
                apply_rule(kind, RuleArgs::Paren(input), span, shape, &mut rules)
            })?,
        }
    }
    Ok(rules)
}

fn parse_rule_list(
    input: syn::parse::ParseStream<'_>,
    shape: &Shape,
    rules: &mut Vec<Rule>,
) -> syn::Result<()> {
    while !input.is_empty() {
        // A list-level `message` overrides the rule right before it. Inside a
        // rule's parentheses it overrides that rule instead; both spellings
        // reach the same field.
        if take_list_message(input, rules)? {
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            } else if !input.is_empty() {
                return Err(input.error("expected `,` after `message`"));
            }
            continue;
        }
        let name: Ident = input.parse()?;
        let kind = RuleKind::from_ident(&name).ok_or_else(|| {
            syn::Error::new(
                name.span(),
                format!("unknown validation rule `{name}`; expected one of {RULE_NAMES}"),
            )
        })?;
        if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            let expr: syn::Expr = input.parse()?;
            apply_rule(kind, RuleArgs::Expr(expr), name.span(), shape, rules)?;
        } else if input.peek(syn::token::Paren) {
            let content;
            parenthesized!(content in input);
            apply_rule(kind, RuleArgs::Paren(&content), name.span(), shape, rules)?;
        } else {
            apply_rule(kind, RuleArgs::Bare, name.span(), shape, rules)?;
        }
        if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
        } else if !input.is_empty() {
            return Err(input.error("expected `,` between validation rules"));
        }
    }
    Ok(())
}

/// Read `message = "..."` / `message_key = "..."` at the rule-list level and
/// attach it to the rule that precedes it.
fn take_list_message(input: syn::parse::ParseStream<'_>, rules: &mut [Rule]) -> syn::Result<bool> {
    if input.is_empty() || !input.peek(Ident) {
        return Ok(false);
    }
    let Ok(next) = input.fork().parse::<Ident>() else {
        return Ok(false);
    };
    if next != "message" && next != "message_key" {
        return Ok(false);
    }
    let message = parse_message_pair(input)?;
    let Some(last) = rules.last_mut() else {
        return Err(syn::Error::new(
            next.span(),
            "`message` must follow the rule it overrides",
        ));
    };
    if last.message.is_some() {
        return Err(syn::Error::new(
            next.span(),
            "a rule takes one `message` / `message_key` override",
        ));
    }
    last.message = Some(message);
    Ok(true)
}

/// Parse `message = "..."` or `message_key = "..."`.
fn parse_message_pair(input: syn::parse::ParseStream<'_>) -> syn::Result<Message> {
    let key: Ident = input.parse()?;
    input.parse::<Token![=]>()?;
    let literal: LitStr = input.parse()?;
    if literal.value().is_empty() {
        return Err(syn::Error::new(
            literal.span(),
            "a validation message must not be empty",
        ));
    }
    Ok(match key.to_string().as_str() {
        "message" => Message::Literal(literal.value()),
        "message_key" => Message::Key(literal.value()),
        other => {
            return Err(syn::Error::new(
                key.span(),
                format!("expected `message` or `message_key`, found `{other}`"),
            ))
        }
    })
}

/// Apply one rule after checking it against the field shape it will run on.
fn apply_rule(
    kind: RuleKind,
    args: RuleArgs<'_>,
    span: proc_macro2::Span,
    shape: &Shape,
    rules: &mut Vec<Rule>,
) -> syn::Result<()> {
    match kind {
        RuleKind::Required => {
            let message = message_only(args, span, "required")?;
            if !(is_string_shape(shape) || is_collection_shape(shape)) {
                return Err(syn::Error::new(
                    span,
                    "`required` applies to a `String` or collection field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::Required,
                message,
            });
        }
        RuleKind::Nested => {
            let message = message_only(args, span, "nested")?;
            if message.is_some() {
                return Err(syn::Error::new(
                    span,
                    "`nested` has no message of its own; put `message` on the nested \
                     model's rules",
                ));
            }
            if is_string_shape(shape)
                || is_numeric_shape(shape)
                || is_collection_shape(shape)
                || shape.is_file()
            {
                return Err(syn::Error::new(
                    span,
                    "`nested` applies to a field whose type is a request model (a struct \
                     that also derives `WebxRequestMeta`)",
                ));
            }
            rules.push(Rule::new(ValidationRule::Nested));
        }
        RuleKind::Length => {
            let content = rule_paren(args, span, "`length(min = N, max = N)`")?;
            let (min, max, message) = parse_length_bounds(content)?;
            if min.is_none() && max.is_none() {
                return Err(syn::Error::new(span, "`length` needs `min` and/or `max`"));
            }
            if !(is_string_shape(shape) || is_collection_shape(shape)) {
                return Err(syn::Error::new(
                    span,
                    "`length` applies to a `String` or collection field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::Length { min, max },
                message,
            });
        }
        RuleKind::Range => {
            let content = rule_paren(args, span, "`range(min = N, max = N)`")?;
            let (min, max, message) = parse_range_bounds(content)?;
            if min.is_none() && max.is_none() {
                return Err(syn::Error::new(span, "`range` needs `min` and/or `max`"));
            }
            if !is_numeric_shape(shape) {
                return Err(syn::Error::new(span, "`range` applies to a numeric field"));
            }
            if is_unsigned_shape(shape)
                && (min.as_ref().is_some_and(|bound| bound.value < 0.0)
                    || max.as_ref().is_some_and(|bound| bound.value < 0.0))
            {
                return Err(syn::Error::new(
                    span,
                    "`range` bounds must be non-negative for an unsigned field",
                ));
            }
            if is_integer_shape(shape)
                && (min.as_ref().is_some_and(|bound| bound.float)
                    || max.as_ref().is_some_and(|bound| bound.float))
            {
                return Err(syn::Error::new(
                    span,
                    "`range` bounds must be integers for an integer field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::Range { min, max },
                message,
            });
        }
        RuleKind::MultipleOf => {
            let (expr, message) = rule_value_with_message(args, span, "`multiple_of = N`")?;
            let Some((literal, value, float)) = eval_number(&expr) else {
                return Err(syn::Error::new_spanned(
                    expr,
                    "`multiple_of` needs an integer or float literal",
                ));
            };
            if value == 0.0 {
                return Err(syn::Error::new(span, "`multiple_of` must not be zero"));
            }
            if !is_numeric_shape(shape) {
                return Err(syn::Error::new(
                    span,
                    "`multiple_of` applies to a numeric field",
                ));
            }
            if is_unsigned_shape(shape) && value < 0.0 {
                return Err(syn::Error::new(
                    span,
                    "`multiple_of` must be positive for an unsigned field",
                ));
            }
            if is_integer_shape(shape) && float {
                return Err(syn::Error::new(
                    span,
                    "`multiple_of` must be an integer for an integer field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::MultipleOf(NumberBound {
                    literal,
                    value,
                    float,
                }),
                message,
            });
        }
        RuleKind::Email | RuleKind::Url | RuleKind::Uuid | RuleKind::Phone | RuleKind::IdCard => {
            let name = match kind {
                RuleKind::Email => "email",
                RuleKind::Url => "url",
                RuleKind::Uuid => "uuid",
                RuleKind::Phone => "phone",
                _ => "id_card",
            };
            let message = message_only(args, span, name)?;
            if !is_string_shape(shape) {
                return Err(syn::Error::new(
                    span,
                    format!("`{name}` applies to a `String` field"),
                ));
            }
            let kind = match kind {
                RuleKind::Email => ValidationRule::Email,
                RuleKind::Url => ValidationRule::Url,
                RuleKind::Uuid => ValidationRule::Uuid,
                RuleKind::Phone => ValidationRule::Phone,
                _ => ValidationRule::IdCard,
            };
            rules.push(Rule { kind, message });
        }
        RuleKind::Pattern => {
            let (literal, message) =
                rule_string_with_message(args, span, "`pattern = \"^[a-z]+$\"`")?;
            // Compile with the same engine and the same limits as the generated
            // code, so a pattern accepted here can never fail on the request path.
            if let Err(error) = regex::Regex::new(&literal.value()) {
                return Err(syn::Error::new(
                    literal.span(),
                    format!("invalid regular expression: {error}"),
                ));
            }
            if !is_string_shape(shape) {
                return Err(syn::Error::new(
                    span,
                    "`pattern` applies to a `String` field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::Pattern(literal.value()),
                message,
            });
        }
        RuleKind::OneOf => {
            // `one_of("a", "b")` (the practical alias form) and
            // `validate(one_of = ["a", "b"])` both land here; an attribute's
            // `= value` must be a literal, so the alias uses the parenthesized
            // list and only the nested form can carry an array.
            let mut accepted = Vec::new();
            let mut message = None;
            match args {
                RuleArgs::Paren(content) => {
                    if content.peek(syn::token::Bracket) {
                        let expr: syn::Expr = content.parse()?;
                        message = message_after_value(content)?;
                        accepted = one_of_values(&expr)?;
                    } else {
                        while !content.is_empty() {
                            if content.peek(Ident) {
                                // `one_of("a", "b", message = "...")`
                                message = Some(parse_message_pair(content)?);
                                break;
                            }
                            let literal: LitStr = content.parse().map_err(|_| {
                                content.error("`one_of` values must be string literals")
                            })?;
                            accepted.push(literal.value());
                            if content.peek(Token![,]) {
                                content.parse::<Token![,]>()?;
                            } else if !content.is_empty() {
                                return Err(content.error("expected `,` between values"));
                            }
                        }
                        if !content.is_empty() {
                            return Err(content.error("`message` must be the last argument"));
                        }
                    }
                }
                RuleArgs::Expr(expr) => accepted = one_of_values(&expr)?,
                RuleArgs::Bare => {
                    return Err(syn::Error::new(span, "expected `one_of(\"a\", \"b\")`"))
                }
            }
            if accepted.is_empty() {
                return Err(syn::Error::new(span, "`one_of` needs at least one value"));
            }
            if !is_string_shape(shape) {
                return Err(syn::Error::new(
                    span,
                    "`one_of` applies to a `String` field",
                ));
            }
            rules.push(Rule {
                kind: ValidationRule::OneOf(accepted),
                message,
            });
        }
        RuleKind::StartsWith | RuleKind::EndsWith | RuleKind::Contains => {
            let name = match kind {
                RuleKind::StartsWith => "starts_with",
                RuleKind::EndsWith => "ends_with",
                _ => "contains",
            };
            let (literal, message) =
                rule_string_with_message(args, span, &format!("`{name} = \"text\"`"))?;
            if !is_string_shape(shape) {
                return Err(syn::Error::new(
                    span,
                    format!("`{name}` applies to a `String` field"),
                ));
            }
            let value = literal.value();
            let kind = match kind {
                RuleKind::StartsWith => ValidationRule::StartsWith(value),
                RuleKind::EndsWith => ValidationRule::EndsWith(value),
                _ => ValidationRule::Contains(value),
            };
            rules.push(Rule { kind, message });
        }
        RuleKind::Each => {
            let content = rule_paren(args, span, "`each(<rules>)`")?;
            let Some(element) = shape.element_shape() else {
                return Err(syn::Error::new(
                    span,
                    "`each` applies to a collection field",
                ));
            };
            let mut nested = Vec::new();
            parse_rule_list(content, &element, &mut nested)?;
            if nested.is_empty() {
                return Err(syn::Error::new(span, "`each` needs at least one rule"));
            }
            if nested
                .iter()
                .any(|rule| matches!(rule.kind, ValidationRule::Each(_)))
            {
                return Err(syn::Error::new(
                    span,
                    "`each` cannot be nested inside `each`",
                ));
            }
            if nested.iter().any(|rule| {
                matches!(
                    rule.kind,
                    ValidationRule::Required | ValidationRule::FieldCmp { .. }
                )
            }) {
                return Err(syn::Error::new(
                    span,
                    "`each` accepts value rules only; `required` and cross-field rules \
                     belong on the collection field",
                ));
            }
            rules.push(Rule::new(ValidationRule::Each(nested)));
        }
        RuleKind::Custom => {
            let (literal, message) =
                rule_string_with_message(args, span, "`custom = \"path::to::fn\"`")?;
            let path: syn::Path = literal
                .parse()
                .map_err(|_| syn::Error::new(literal.span(), "`custom` needs a function path"))?;
            rules.push(Rule {
                kind: ValidationRule::Custom(path),
                message,
            });
        }
        other => {
            let op = other
                .field_op()
                .expect("every remaining rule is a cross-field comparison");
            let (literal, message) = rule_string_with_message(
                args,
                span,
                &format!("`{} = \"other_field\"`", other.field_rule_name()),
            )?;
            let target: Ident = literal.parse().map_err(|_| {
                syn::Error::new(literal.span(), "a cross-field rule needs a field name")
            })?;
            rules.push(Rule {
                kind: ValidationRule::FieldCmp { other: target, op },
                message,
            });
        }
    }
    Ok(())
}

/// The string literals of a `one_of` array expression.
fn one_of_values(expr: &syn::Expr) -> syn::Result<Vec<String>> {
    let syn::Expr::Array(array) = expr else {
        return Err(syn::Error::new_spanned(
            expr,
            "`one_of` needs an array of string literals",
        ));
    };
    let mut values = Vec::new();
    for element in &array.elems {
        match element {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(literal),
                ..
            }) => values.push(literal.value()),
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "`one_of` values must be string literals",
                ))
            }
        }
    }
    Ok(values)
}

/// Accept no arguments, or exactly one `message` / `message_key`.
fn message_only(
    args: RuleArgs<'_>,
    span: proc_macro2::Span,
    name: &str,
) -> syn::Result<Option<Message>> {
    match args {
        RuleArgs::Bare => Ok(None),
        RuleArgs::Expr(_) => Err(syn::Error::new(
            span,
            format!("`{name}` takes no arguments (only `message` / `message_key`)"),
        )),
        RuleArgs::Paren(content) => {
            let message = parse_message_pair(content)?;
            if !content.is_empty() {
                return Err(content.error("expected a single `message` / `message_key`"));
            }
            Ok(Some(message))
        }
    }
}

fn rule_paren<'a>(
    args: RuleArgs<'a>,
    span: proc_macro2::Span,
    expected: &str,
) -> syn::Result<syn::parse::ParseStream<'a>> {
    match args {
        RuleArgs::Paren(content) => Ok(content),
        _ => Err(syn::Error::new(span, format!("expected {expected}"))),
    }
}

/// Parse a rule's single value plus an optional trailing `message`.
fn rule_value_with_message(
    args: RuleArgs<'_>,
    span: proc_macro2::Span,
    expected: &str,
) -> syn::Result<(syn::Expr, Option<Message>)> {
    match args {
        RuleArgs::Expr(expr) => Ok((expr, None)),
        RuleArgs::Paren(content) => {
            if content.is_empty() {
                return Err(syn::Error::new(span, format!("expected {expected}")));
            }
            let expr: syn::Expr = content.parse()?;
            let message = message_after_value(content)?;
            Ok((expr, message))
        }
        RuleArgs::Bare => Err(syn::Error::new(span, format!("expected {expected}"))),
    }
}

/// Read the `, message = "..."` tail of a rule's parentheses.
fn message_after_value(input: syn::parse::ParseStream<'_>) -> syn::Result<Option<Message>> {
    if input.is_empty() {
        return Ok(None);
    }
    input
        .parse::<Token![,]>()
        .map_err(|_| input.error("expected `,` then `message = \"...\"`"))?;
    let message = parse_message_pair(input)?;
    if !input.is_empty() {
        return Err(input.error("`message` must be the last argument"));
    }
    Ok(Some(message))
}

fn rule_string_with_message(
    args: RuleArgs<'_>,
    span: proc_macro2::Span,
    expected: &str,
) -> syn::Result<(LitStr, Option<Message>)> {
    let (expr, message) = rule_value_with_message(args, span, expected)?;
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(literal),
            ..
        }) => Ok((literal, message)),
        other => Err(syn::Error::new_spanned(
            other,
            format!("expected {expected}"),
        )),
    }
}

fn parse_length_bounds(
    content: syn::parse::ParseStream<'_>,
) -> syn::Result<(Option<u64>, Option<u64>, Option<Message>)> {
    let mut min = None;
    let mut max = None;
    let mut message = None;
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        content.parse::<Token![=]>().map_err(|_| {
            syn::Error::new(
                key.span(),
                "`length` takes `min = N`, `max = N` and optional `message = \"...\"`",
            )
        })?;
        match key.to_string().as_str() {
            "min" => {
                let literal: syn::LitInt = content.parse()?;
                min = Some(literal.base10_parse::<u64>()?);
            }
            "max" => {
                let literal: syn::LitInt = content.parse()?;
                max = Some(literal.base10_parse::<u64>()?);
            }
            "message" | "message_key" => {
                if message.is_some() {
                    return Err(syn::Error::new(
                        key.span(),
                        "a rule takes one `message` override",
                    ));
                }
                let literal: LitStr = content.parse()?;
                if literal.value().is_empty() {
                    return Err(syn::Error::new(
                        literal.span(),
                        "a validation message must not be empty",
                    ));
                }
                message = Some(if key == "message" {
                    Message::Literal(literal.value())
                } else {
                    Message::Key(literal.value())
                });
            }
            other => {
                return Err(syn::Error::new(
                    key.span(),
                    format!("`length` takes `min`, `max` and `message`; found `{other}`"),
                ))
            }
        }
        if content.peek(Token![,]) {
            content.parse::<Token![,]>()?;
        } else if !content.is_empty() {
            return Err(content.error("expected `,` between bounds"));
        }
    }
    Ok((min, max, message))
}

fn parse_range_bounds(
    content: syn::parse::ParseStream<'_>,
) -> syn::Result<(Option<NumberBound>, Option<NumberBound>, Option<Message>)> {
    let mut min = None;
    let mut max = None;
    let mut message = None;
    while !content.is_empty() {
        let key: Ident = content.parse()?;
        content.parse::<Token![=]>().map_err(|_| {
            syn::Error::new(
                key.span(),
                "`range` takes `min = N`, `max = N` and optional `message = \"...\"`",
            )
        })?;
        if key == "message" || key == "message_key" {
            if message.is_some() {
                return Err(syn::Error::new(
                    key.span(),
                    "a rule takes one `message` override",
                ));
            }
            let literal: LitStr = content.parse()?;
            if literal.value().is_empty() {
                return Err(syn::Error::new(
                    literal.span(),
                    "a validation message must not be empty",
                ));
            }
            message = Some(if key == "message" {
                Message::Literal(literal.value())
            } else {
                Message::Key(literal.value())
            });
            if content.peek(Token![,]) {
                content.parse::<Token![,]>()?;
            } else if !content.is_empty() {
                return Err(content.error("expected `,` between bounds"));
            }
            continue;
        }
        let expr: syn::Expr = content.parse()?;
        let Some((literal, number, float)) = eval_number(&expr) else {
            return Err(syn::Error::new_spanned(
                expr,
                "`range` bounds must be integer or float literals",
            ));
        };
        if key == "min" {
            min = Some(NumberBound {
                literal,
                value: number,
                float,
            });
        } else if key == "max" {
            max = Some(NumberBound {
                literal,
                value: number,
                float,
            });
        } else {
            return Err(syn::Error::new(
                key.span(),
                "`range` takes `min` and/or `max`",
            ));
        }
        if content.peek(Token![,]) {
            content.parse::<Token![,]>()?;
        } else if !content.is_empty() {
            return Err(content.error("expected `,` between bounds"));
        }
    }
    Ok((min, max, message))
}

/// Evaluate a numeric expression (`5`, `3.5`, `-1`) for a range bound.
///
/// Returns the comparison literal, the OpenAPI value and whether the literal is
/// a float.
fn eval_number(expr: &syn::Expr) -> Option<(TokenStream2, f64, bool)> {
    match expr {
        syn::Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Int(int) => Some((
                int.to_token_stream(),
                int.base10_parse::<f64>().ok()?,
                false,
            )),
            syn::Lit::Float(float) => Some((
                float.to_token_stream(),
                float.base10_parse::<f64>().ok()?,
                true,
            )),
            _ => None,
        },
        syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => {
            let (inner, value, float) = eval_number(&unary.expr)?;
            Some((quote! { - #inner }, -value, float))
        }
        _ => None,
    }
}

fn is_string_shape(shape: &Shape) -> bool {
    match shape {
        Shape::Scalar(ty) | Shape::Optional(ty) => {
            path_ends_with(ty, "String") || path_ends_with(ty, "str")
        }
        _ => false,
    }
}

fn is_collection_shape(shape: &Shape) -> bool {
    matches!(shape, Shape::Many(_) | Shape::OptionalMany(_))
}

fn is_numeric_shape(shape: &Shape) -> bool {
    let ty = match shape {
        Shape::Scalar(ty) | Shape::Optional(ty) => ty,
        _ => return false,
    };
    const NUMERIC: &[&str] = &[
        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
        "f32", "f64",
    ];
    NUMERIC.iter().any(|name| path_ends_with(ty, name))
}

fn is_unsigned_shape(shape: &Shape) -> bool {
    let ty = match shape {
        Shape::Scalar(ty) | Shape::Optional(ty) => ty,
        _ => return false,
    };
    const UNSIGNED: &[&str] = &["u8", "u16", "u32", "u64", "u128", "usize"];
    UNSIGNED.iter().any(|name| path_ends_with(ty, name))
}

fn is_float_shape(shape: &Shape) -> bool {
    let ty = match shape {
        Shape::Scalar(ty) | Shape::Optional(ty) => ty,
        _ => return false,
    };
    path_ends_with(ty, "f32") || path_ends_with(ty, "f64")
}

fn is_integer_shape(shape: &Shape) -> bool {
    is_numeric_shape(shape) && !is_float_shape(shape)
}

/// "1 character" vs "2 characters"; "1 item" vs "2 items".
fn unit_for(string: bool, count: u64) -> &'static str {
    match (string, count) {
        (true, 1) => "character",
        (true, _) => "characters",
        (false, 1) => "item",
        (false, _) => "items",
    }
}

struct FieldSpec {
    ident: Ident,
    ty: Type,
    name: String,
    shape: Shape,
    src: Src,
    /// Route segment / query key / form part / header name / claim key.
    source_key: String,
    /// JSON key resolved from `rename` / `rename_all`.
    json_key: String,
    aliases: Vec<String>,
    body_kind: BodyKind,
    /// Effective default (`#[serde(default)]`, field or container level).
    default: Option<DefaultKind>,
    /// Container-level default: the value comes from a shared default instance.
    container_default: bool,
    skipped: bool,
    flattened: bool,
    required: bool,
    hint: &'static str,
    custom: Option<CustomKind>,
    /// Declarative `#[validate(...)]` rules (checked after binding).
    validation: Vec<Rule>,
    /// Name of the hidden helper struct for flatten / custom deserializers.
    helper: Ident,
    /// `#[fromquery(nested)]`: the field binds as its own `RequestModel`.
    nested: bool,
}

impl FieldSpec {
    /// The documented source key (OpenAPI parameter name).
    fn public_name(&self) -> &str {
        &self.source_key
    }

    /// A composite field has no string form; it can only come from the body.
    fn body_only(&self) -> bool {
        if self.skipped {
            return false;
        }
        if self.flattened {
            return true;
        }
        if self.src != Src::Auto || self.shape.is_file() {
            return false;
        }
        match &self.shape {
            Shape::Scalar(ty) | Shape::Optional(ty) | Shape::Many(ty) | Shape::OptionalMany(ty) => {
                !is_known_scalar(ty)
            }
            Shape::File | Shape::OptionalFile | Shape::Files => false,
        }
    }
}

fn build_fields(
    type_ident: &Ident,
    input: &DeriveInput,
    query_all: bool,
    container: &ContainerSerde,
) -> syn::Result<Vec<FieldSpec>> {
    let fields = match &input.data {
        Data::Struct(data) => &data.fields,
        Data::Enum(_) | Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "WebxRequestMeta can only be derived for a struct",
            ))
        }
    };

    let named = match fields {
        Fields::Named(named) => &named.named,
        Fields::Unit => return Ok(Vec::new()),
        Fields::Unnamed(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "WebxRequestMeta requires named fields; tuple structs cannot be bound \
                 by field name",
            ))
        }
    };

    let mut specs = Vec::with_capacity(named.len());
    for field in named {
        let Some(ident) = field.ident.clone() else {
            continue;
        };
        // A raw identifier (`r#type`) is spelled `type` on the wire; every key
        // derived from the field name (source, JSON, header, rename_all) must
        // agree with serde, which unraws too. `ident` keeps the `r#` so the
        // generated struct literal still compiles.
        let name = ident.to_string().trim_start_matches("r#").to_string();
        let shape = shape_of(&field.ty);
        let serde = field_serde(&field.attrs)?;
        let declared = declared_source(field)?;
        let validation = parse_validation(field, &shape)?;

        let has_declared = declared.is_some();
        let (src, extra) = match &declared {
            Some(decl) => (decl.src, decl.key.clone()),
            None if query_all => (Src::Query, None),
            None if shape.is_file() => (Src::File, None),
            None => (Src::Auto, None),
        };

        let skipped = !has_declared && serde.skip;
        if is_current_user(&field.ty) {
            let Some(decl) = declared.as_ref().filter(|decl| decl.src == Src::Claim) else {
                return Err(syn::Error::new_spanned(
                    field,
                    "a `IdentityUser` field carries the authenticated identity; mark it \
                     `#[fromclaim]`",
                ));
            };
            if decl.key.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "`#[fromclaim]` on a `IdentityUser` field takes no key; the whole \
                     identity is bound from the principal",
                ));
            }
            // Fail-closed: an optional identity lets anonymous callers through,
            // so the endpoint must declare that explicitly.
            if matches!(&shape, Shape::Optional(_)) {
                if !decl.optional {
                    return Err(syn::Error::new_spanned(
                        field,
                        "`Option<IdentityUser>` allows anonymous access, so the declaration \
                         must be explicit: write `#[fromclaim(optional)]` — anonymous access \
                         must be declared explicitly (fail-closed)",
                    ));
                }
            } else if decl.optional {
                return Err(syn::Error::new_spanned(
                    field,
                    "`optional` applies only to `Option<IdentityUser>`; a required \
                     `IdentityUser` field rejects anonymous requests",
                ));
            }
        } else if let Some(decl) = declared.as_ref() {
            if decl.optional {
                return Err(syn::Error::new_spanned(
                    field,
                    "`Option<T>` claims are already optional; `optional` applies only to \
                     `Option<IdentityUser>`",
                ));
            }
            if decl.identity {
                return Err(syn::Error::new_spanned(
                    field,
                    "`identity` applies only to an `IdentityUser` field; bind a claim with \
                     `#[fromclaim(\"key\")]`",
                ));
            }
        }
        if src == Src::Body && serde.skip {
            return Err(syn::Error::new_spanned(
                field,
                "a `#[frombody]` field cannot be `#[serde(skip)]`; the body would never \
                 carry it",
            ));
        }

        if is_client_info(&field.ty) {
            let Some(decl) = declared.as_ref().filter(|decl| decl.src == Src::Client) else {
                return Err(syn::Error::new_spanned(
                    field,
                    "a `ClientInfo` field carries the request's client address; mark it \
                     `#[fromclient]`",
                ));
            };
            if decl.key.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "`#[fromclient]` on a `ClientInfo` field takes no key; the whole client \
                     information is bound from the request",
                ));
            }
            if matches!(&shape, Shape::Optional(_)) {
                return Err(syn::Error::new_spanned(
                    field,
                    "`ClientInfo` is always available; use `#[fromclient] client: ClientInfo` \
                     instead of an `Option`",
                ));
            }
        } else if src == Src::Client {
            return Err(syn::Error::new_spanned(
                field,
                "`#[fromclient]` requires a `ClientInfo` field",
            ));
        }

        if !validation.is_empty()
            && (skipped || is_current_user(&field.ty) || is_client_info(&field.ty))
        {
            return Err(syn::Error::new_spanned(
                field,
                "`#[validate]` applies to values supplied by the caller; it cannot be used on \
                 skipped fields, the identity or `ClientInfo`",
            ));
        }

        if serde.flatten && serde.custom.is_some() {
            return Err(syn::Error::new_spanned(
                field,
                "`#[serde(flatten)]` and `#[serde(with)]` cannot be combined",
            ));
        }
        if serde.flatten && !matches!(src, Src::Body | Src::Auto) {
            return Err(syn::Error::new_spanned(
                field,
                "a `#[serde(flatten)]` field is part of the JSON body; remove the \
                 `#[from*]` marker",
            ));
        }
        if src == Src::File && !shape.is_file() {
            return Err(syn::Error::new_spanned(
                field,
                "`#[fromfile]` requires a `FormFile`, `Option<FormFile>` or `Vec<FormFile>` \
                 field",
            ));
        }
        if shape.is_file() && matches!(src, Src::Header | Src::Claim | Src::Path | Src::Query) {
            return Err(syn::Error::new_spanned(
                field,
                "`FormFile` can only be bound from `multipart/form-data`; use \
                 `#[fromfile]` or leave the field unmarked",
            ));
        }

        let source_key = match src {
            Src::Path | Src::Query | Src::Form | Src::File => extra.unwrap_or_else(|| name.clone()),
            Src::Header => extra.unwrap_or_else(|| name.replace('_', "-")),
            Src::Claim => extra.unwrap_or_else(|| name.clone()),
            Src::Client => name.clone(),
            Src::Body | Src::Auto => name.clone(),
        };
        if matches!(src, Src::Header) && source_key.is_empty() {
            return Err(syn::Error::new_spanned(
                field,
                "`#[fromheader]` needs a non-empty header name",
            ));
        }

        let json_key = serde.rename.clone().unwrap_or_else(|| {
            container
                .rename_all
                .map(|rule| rule.apply(&name))
                .unwrap_or_else(|| name.clone())
        });

        let body_kind = if serde.flatten {
            BodyKind::Flatten
        } else if serde.custom.is_some() {
            BodyKind::Custom
        } else {
            BodyKind::Normal
        };

        let default = serde.default.clone().or_else(|| container.default.clone());
        let container_default = serde.default.is_none() && container.default.is_some();

        let hint = match &shape {
            Shape::File | Shape::OptionalFile => "binary",
            Shape::Files => "binary[]",
            Shape::Scalar(ty) | Shape::Optional(ty) | Shape::Many(ty) | Shape::OptionalMany(ty) => {
                type_hint(ty)
            }
        };

        let suffix = match body_kind {
            BodyKind::Flatten => "Flatten",
            BodyKind::Custom => "Custom",
            BodyKind::Normal => "Body",
        };
        let helper = Ident::new(
            &format!("__WebxBody_{}_{}_{}", type_ident, name, suffix),
            ident.span(),
        );

        let nested = declared.as_ref().is_some_and(|decl| decl.nested);
        if nested {
            if src != Src::Query {
                return Err(syn::Error::new_spanned(
                    field,
                    "`nested` applies only to `#[fromquery(nested)]`",
                ));
            }
            if !matches!(&shape, Shape::Scalar(_)) {
                return Err(syn::Error::new_spanned(
                    field,
                    "`#[fromquery(nested)]` requires a plain nested request model; \
                     `Option<...>` and collections are not supported",
                ));
            }
            if !validation.is_empty() {
                return Err(syn::Error::new_spanned(
                    field,
                    "declare validation on the nested request model itself, not on the \
                     `#[fromquery(nested)]` field",
                ));
            }
        }

        specs.push(FieldSpec {
            required: !skipped && !shape.is_optional() && default.is_none(),
            ident,
            ty: field.ty.clone(),
            name,
            shape,
            src,
            source_key,
            json_key,
            aliases: serde.aliases,
            body_kind,
            default,
            container_default,
            skipped,
            flattened: serde.flatten,
            hint,
            custom: serde.custom,
            validation,
            helper,
            nested,
        });
    }

    // `RequestUser` reads the one identity field; more than one would make the
    // generated `current_user()` ambiguous and the authorization story unclear.
    let identity_fields: Vec<&str> = specs
        .iter()
        .filter(|spec| is_current_user(&spec.ty))
        .map(|spec| spec.name.as_str())
        .collect();
    if identity_fields.len() > 1 {
        return Err(syn::Error::new_spanned(
            type_ident,
            format!(
                "a request can carry only one identity field; found `{}` and `{}`",
                identity_fields[0], identity_fields[1]
            ),
        ));
    }

    validate_cross_field_rules(&specs)?;

    Ok(specs)
}

/// Check every `eq_field` / `lt_field` / ... reference against the field list.
///
/// Both sides must be present, scalar-shaped and the same type: the generated
/// comparison is `&T op &T`, so a mismatch would otherwise surface as a Rust type
/// error inside macro output instead of a readable diagnostic.
fn validate_cross_field_rules(specs: &[FieldSpec]) -> syn::Result<()> {
    for field in specs {
        for rule in &field.validation {
            let ValidationRule::FieldCmp { other, .. } = &rule.kind else {
                continue;
            };
            if *other == field.ident {
                return Err(syn::Error::new_spanned(
                    other,
                    "a cross-field rule cannot compare a field with itself",
                ));
            }
            let Some(target) = specs
                .iter()
                .find(|candidate| candidate.ident == *other && !candidate.skipped)
            else {
                return Err(syn::Error::new_spanned(
                    other,
                    format!("`{other}` is not a field of this request"),
                ));
            };
            if !matches!(target.shape, Shape::Scalar(_) | Shape::Optional(_)) {
                return Err(syn::Error::new_spanned(
                    other,
                    "a cross-field rule compares scalar fields; collections and files \
                     cannot be compared",
                ));
            }
            if !matches!(field.shape, Shape::Scalar(_) | Shape::Optional(_)) {
                return Err(syn::Error::new_spanned(
                    &field.ident,
                    "a cross-field rule applies to a scalar field; use `each(...)` for \
                     collections",
                ));
            }
            if type_key(&target.ty) != type_key(&field.ty) {
                return Err(syn::Error::new_spanned(
                    other,
                    format!(
                        "`{}` and `{}` must have the same type to be compared",
                        field.name, target.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A comparable spelling of a type (whitespace-insensitive).
fn type_key(ty: &Type) -> String {
    quote!(#ty).to_string().replace(' ', "")
}

// ---------------------------------------------------------------------------
// Expansion
// ---------------------------------------------------------------------------

fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "WebxRequestMeta does not support generic request structs; use a concrete \
             request type (generics cannot be bound by field name)",
        ));
    }

    let type_ident = &input.ident;
    let is_unit = matches!(&input.data, Data::Struct(data) if matches!(data.fields, Fields::Unit));
    let query_all = query_all_option(input)?;
    let container = container_serde(&input.attrs)?;
    if container.transparent {
        return Err(syn::Error::new_spanned(
            type_ident,
            "`#[serde(transparent)]` request models are not supported; declare the \
             fields you want to bind",
        ));
    }

    let fields = build_fields(type_ident, input, query_all, &container)?;

    let has_explicit_form = fields
        .iter()
        .any(|f| !f.skipped && matches!(f.src, Src::Form | Src::File));
    let has_explicit_body = fields.iter().any(|f| !f.skipped && f.src == Src::Body);

    if has_explicit_form && has_explicit_body {
        return Err(syn::Error::new_spanned(
            type_ident,
            "a request cannot bind both `#[fromform]` and `#[frombody]`: a request \
             has one body",
        ));
    }

    let has_form = has_explicit_form
        || fields
            .iter()
            .any(|f| !f.skipped && f.src == Src::Auto && f.shape.is_file());
    let has_body = !has_form
        && fields
            .iter()
            .any(|f| !f.skipped && matches!(f.src, Src::Body | Src::Auto));

    let needs_claim = fields
        .iter()
        .any(|f| !f.skipped && f.src == Src::Claim && f.required);

    let has_flatten = fields.iter().any(|f| !f.skipped && f.flattened);
    let meta = param_meta(&fields, has_form);
    let nested_meta: Vec<TokenStream2> = fields
        .iter()
        .filter(|f| !f.skipped && f.nested)
        .map(|f| {
            let ty = &f.ty;
            quote! {
                __meta.extend_from_slice(
                    <#ty as ::webx::RequestModel>::param_meta(),
                );
            }
        })
        .collect();

    let plan = BindingPlan {
        has_form,
        has_body,
        has_explicit_body,
        needs_claim,
        is_unit,
        deny_unknown_fields: container.deny_unknown_fields && !has_flatten,
        has_default_instance: fields.iter().any(|f| !f.skipped && f.container_default),
        default_instance: container.default.clone(),
    };

    let helpers = helper_structs(&fields);
    let binder = bind_fn(&fields, &plan);
    // `validate_bound` re-runs the same declarative rules against `self`, which
    // is what `#[validate(nested)]` needs for a serde-decoded body object.
    let ref_checks: Vec<TokenStream2> = fields
        .iter()
        .filter(|f| !f.skipped)
        .map(|f| validation_checks(f, ValueMode::Ref))
        .chain(std::iter::once(cross_field_checks(&fields, ValueMode::Ref)))
        .collect();

    let user_impl = fields
        .iter()
        .find(|f| !f.skipped && is_current_user(&f.ty))
        .map(|f| {
            let ident = &f.ident;
            let access = if f.shape.is_optional() {
                quote! { self.#ident.as_ref() }
            } else {
                quote! { ::core::option::Option::Some(&self.#ident) }
            };
            quote! {
                impl ::webx::RequestUser for #type_ident {
                    fn current_user(
                        &self,
                    ) -> ::core::option::Option<&::webx::IdentityUser> {
                        #access
                    }
                }
            }
        });

    Ok(quote! {
        #helpers

        impl ::webx::RequestModel for #type_ident {
            fn param_meta() -> &'static [::webx::ParamMeta] {
                static __META: ::std::sync::OnceLock<
                    ::std::vec::Vec<::webx::ParamMeta>,
                > = ::std::sync::OnceLock::new();
                __META.get_or_init(|| {
                    let mut __meta = ::std::vec![#(#meta),*];
                    #(#nested_meta)*
                    __meta
                })
            }

            #binder

            fn validate_bound(&self, __binder: &mut ::webx::binding::Binder) {
                #(#ref_checks)*
            }
        }

        #user_impl

        ::webx::inventory::submit! {
            ::webx::RequestParamEntry {
                request_type: ::core::stringify!(#type_ident),
                req_type_id: ::std::any::TypeId::of::<#type_ident>(),
                params: <#type_ident as ::webx::RequestModel>::param_meta,
            }
        }
    })
}

/// Helper structs for fields that need serde machinery we cannot inline.
fn helper_structs(fields: &[FieldSpec]) -> TokenStream2 {
    let helpers = fields.iter().filter(|f| !f.skipped).filter_map(|f| {
        let name = &f.helper;
        let ty = &f.ty;
        match f.body_kind {
            BodyKind::Flatten => Some(quote! {
                #[doc(hidden)]
                #[allow(non_camel_case_types, dead_code)]
                #[derive(::webx::serde::Deserialize)]
                struct #name {
                    #[serde(flatten)]
                    v: #ty,
                }
            }),
            BodyKind::Custom => {
                let attr = match &f.custom {
                    Some(CustomKind::With(lit)) => quote! { #[serde(with = #lit)] },
                    Some(CustomKind::DeserializeWith(lit)) => {
                        quote! { #[serde(deserialize_with = #lit)] }
                    }
                    None => quote! {},
                };
                Some(quote! {
                    #[doc(hidden)]
                    #[allow(non_camel_case_types, dead_code)]
                    #[derive(::webx::serde::Deserialize)]
                    struct #name {
                        #attr
                        v: #ty,
                    }
                })
            }
            BodyKind::Normal => None,
        }
    });
    quote! { #(#helpers)* }
}

/// The OpenAPI type of a body field's JSON value.
///
/// Body values are JSON, so a list is an `array` and a composite type is an
/// `object`, even though neither has a string form for query/path binding.
fn body_type_hint(field: &FieldSpec) -> &'static str {
    match &field.shape {
        Shape::Scalar(ty) | Shape::Optional(ty) => {
            if is_known_scalar(ty) {
                type_hint(ty)
            } else {
                "object"
            }
        }
        Shape::Many(_) | Shape::OptionalMany(_) | Shape::Files => "array",
        Shape::File | Shape::OptionalFile => "binary",
    }
}

/// Compile-time OpenAPI constraints for one field's `#[validate]` rules.
fn param_constraints(f: &FieldSpec) -> TokenStream2 {
    let items = constraint_tokens(&f.validation);
    quote! { &[#(#items),*] }
}

/// Whether the field is documented as required.
///
/// A non-optional field is required by its type; an `Option<T>` field becomes
/// required on the wire when it carries the `required` rule (which rejects
/// `None` at bind time), so the document follows the runtime.
fn documented_required(f: &FieldSpec) -> bool {
    f.required
        || f.validation
            .iter()
            .any(|rule| matches!(rule.kind, ValidationRule::Required))
}

/// Translate rules into `ParamConstraint`s (recursively for `each`).
///
/// Only rules with a declarative shape are advertised: `custom`, the
/// cross-field comparisons, `nested` and `required` (which becomes the
/// parameter's `required` flag) have no schema keyword.
fn constraint_tokens(rules: &[Rule]) -> Vec<TokenStream2> {
    let mut items = Vec::new();
    for rule in rules {
        match &rule.kind {
            ValidationRule::Length { min, max } => {
                if let Some(min) = min {
                    items.push(quote! { ::webx::ParamConstraint::MinLength(#min) });
                }
                if let Some(max) = max {
                    items.push(quote! { ::webx::ParamConstraint::MaxLength(#max) });
                }
            }
            ValidationRule::Range { min, max } => {
                if let Some(bound) = min {
                    let value = proc_macro2::Literal::f64_unsuffixed(bound.value);
                    items.push(quote! { ::webx::ParamConstraint::Minimum(#value) });
                }
                if let Some(bound) = max {
                    let value = proc_macro2::Literal::f64_unsuffixed(bound.value);
                    items.push(quote! { ::webx::ParamConstraint::Maximum(#value) });
                }
            }
            ValidationRule::MultipleOf(bound) => {
                let value = proc_macro2::Literal::f64_unsuffixed(bound.value);
                items.push(quote! { ::webx::ParamConstraint::MultipleOf(#value) });
            }
            ValidationRule::Email => {
                items.push(quote! { ::webx::ParamConstraint::Format("email") })
            }
            ValidationRule::Url => items.push(quote! { ::webx::ParamConstraint::Format("url") }),
            ValidationRule::Uuid => items.push(quote! { ::webx::ParamConstraint::Format("uuid") }),
            ValidationRule::Phone => {
                items.push(quote! { ::webx::ParamConstraint::Format("phone") })
            }
            ValidationRule::IdCard => {
                items.push(quote! { ::webx::ParamConstraint::Format("id-card") })
            }
            ValidationRule::Pattern(pattern) => {
                let literal = LitStr::new(pattern, proc_macro2::Span::call_site());
                items.push(quote! { ::webx::ParamConstraint::Pattern(#literal) });
            }
            ValidationRule::OneOf(values) => {
                let literals: Vec<LitStr> = values
                    .iter()
                    .map(|value| LitStr::new(value, proc_macro2::Span::call_site()))
                    .collect();
                items.push(quote! { ::webx::ParamConstraint::Enum(&[#(#literals),*]) });
            }
            // Prefix / suffix / substring checks are regex-shaped in JSON Schema
            // (`pattern` is unanchored, so `contains` maps to it directly).
            ValidationRule::StartsWith(prefix) => {
                let literal = LitStr::new(
                    &format!("^{}", escape_regex(prefix)),
                    proc_macro2::Span::call_site(),
                );
                items.push(quote! { ::webx::ParamConstraint::Pattern(#literal) });
            }
            ValidationRule::EndsWith(suffix) => {
                let literal = LitStr::new(
                    &format!("{}$", escape_regex(suffix)),
                    proc_macro2::Span::call_site(),
                );
                items.push(quote! { ::webx::ParamConstraint::Pattern(#literal) });
            }
            ValidationRule::Contains(needle) => {
                let literal = LitStr::new(&escape_regex(needle), proc_macro2::Span::call_site());
                items.push(quote! { ::webx::ParamConstraint::Pattern(#literal) });
            }
            ValidationRule::Each(inner) => {
                let nested = constraint_tokens(inner);
                items.push(quote! { ::webx::ParamConstraint::Items(&[#(#nested),*]) });
            }
            ValidationRule::Required
            | ValidationRule::FieldCmp { .. }
            | ValidationRule::Nested
            | ValidationRule::Custom(_) => {}
        }
    }
    items
}

/// Escape a literal for use inside a JSON Schema `pattern`.
fn escape_regex(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// OpenAPI parameter metadata.
///
/// Every bindable field becomes one `ParamMeta`. A body field carries its
/// resolved JSON key in `json_key` (serde `rename` / `rename_all` and `r#`
/// unraw included) so the spec generator can describe the request body
/// property by property. An unmarked field keeps `source: ""` — the route
/// method decides between body and query — but still advertises the JSON key
/// the write-method case needs.
fn param_meta(fields: &[FieldSpec], has_form: bool) -> Vec<TokenStream2> {
    let mut entries = Vec::new();

    for f in fields.iter().filter(|f| !f.skipped) {
        // A nested model contributes its own parameters through the lazy splice
        // in `param_meta()`, not as a parameter named after the field.
        if f.nested {
            continue;
        }
        if is_current_user(&f.ty) {
            continue;
        }
        // Client information is not a request parameter (it is resolved by the
        // host, not supplied by the caller).
        if f.src == Src::Client {
            continue;
        }

        // A field that can only bind from a body is documented by its JSON key
        // and requiredness. `#[serde(flatten)]` has no key of its own: its
        // inner properties are spread into the body object, so the entry is an
        // opaque body marker (`json_key: None`) instead of a property.
        if f.src == Src::Body || f.body_only() {
            let name = if f.flattened {
                f.name.as_str()
            } else {
                f.json_key.as_str()
            };
            let hint = body_type_hint(f);
            let required = documented_required(f);
            let constraints = param_constraints(f);
            let json_key = if f.flattened {
                quote! { ::core::option::Option::None }
            } else {
                let key = LitStr::new(&f.json_key, f.ident.span());
                quote! { ::core::option::Option::Some(#key) }
            };
            entries.push(quote! {
                ::webx::ParamMeta {
                    name: #name,
                    source: "body",
                    type_hint: #hint,
                    required: #required,
                    constraints: #constraints,
                    json_key: #json_key,
                }
            });
            continue;
        }

        let source = if f.src == Src::Auto && has_form {
            "form"
        } else {
            f.src.as_str()
        };
        let name = f.public_name();
        // An unmarked field on a write method binds from the JSON body first,
        // so its hint follows the JSON shape; a list is an `array`, not the
        // element's string form.
        let hint = if f.src == Src::Auto && !has_form {
            body_type_hint(f)
        } else {
            f.hint
        };
        let required = documented_required(f);
        let constraints = param_constraints(f);
        let json_key = if f.src == Src::Auto && !has_form {
            let key = LitStr::new(&f.json_key, f.ident.span());
            quote! { ::core::option::Option::Some(#key) }
        } else {
            quote! { ::core::option::Option::None }
        };
        entries.push(quote! {
            ::webx::ParamMeta {
                name: #name,
                source: #source,
                type_hint: #hint,
                required: #required,
                constraints: #constraints,
                json_key: #json_key,
            }
        });
    }

    entries
}

struct BindingPlan {
    has_form: bool,
    has_body: bool,
    has_explicit_body: bool,
    needs_claim: bool,
    is_unit: bool,
    deny_unknown_fields: bool,
    has_default_instance: bool,
    default_instance: Option<DefaultKind>,
}

fn bind_fn(fields: &[FieldSpec], plan: &BindingPlan) -> TokenStream2 {
    let has_fields = fields.iter().any(|f| !f.skipped);

    if !has_fields {
        let construct = construct_expr(fields, plan.is_unit);
        return quote! {
            fn bind_inline(
                _ctx: &mut dyn ::webx::IHttpContext,
            ) -> impl ::core::future::Future<Output = ::webx::Result<Self>>
            + ::core::marker::Send
            + '_ {
                async move { ::core::result::Result::Ok(#construct) }
            }
        };
    }

    let body_decl = if plan.has_body {
        quote! {
            let mut __body: ::core::option::Option<::webx::serde_json::Value> =
                ::core::option::Option::None;
            if __is_body_method && !__is_multipart {
                ::webx::binding::require_json_content_type(ctx.request())?;
                let __bytes = ctx.request_mut().body_bytes_shared().await?;
                let __slice: &[u8] = if __bytes.is_empty() { b"{}" } else { &__bytes };
                let __value: ::webx::serde_json::Value =
                    ::webx::serde_json::from_slice(__slice)
                        .map_err(::webx::binding::body_error)?;
                if !__value.is_object() {
                    return ::core::result::Result::Err(::webx::Error::bad_request(
                        "the request body must be a JSON object".to_string(),
                    ));
                }
                __body = ::core::option::Option::Some(__value);
            }
        }
    } else {
        quote! {}
    };

    let defaults_decl = if plan.has_default_instance {
        match &plan.default_instance {
            Some(DefaultKind::Bare) => quote! {
                let __defaults: Self = <Self as ::core::default::Default>::default();
            },
            Some(DefaultKind::Path(path)) => quote! { let __defaults: Self = #path(); },
            None => quote! {},
        }
    } else {
        quote! {}
    };

    let form_guard = if plan.has_form {
        quote! {
            if !__is_multipart {
                return ::core::result::Result::Err(::webx::Error::unsupported_media_type(
                    "this endpoint binds `multipart/form-data`; send the request as a form"
                        .to_string(),
                ));
            }
        }
    } else {
        quote! {}
    };

    let json_form_guard = if !plan.has_form && plan.has_body {
        let explicit_body = plan.has_explicit_body;
        quote! {
            if __is_multipart && (#explicit_body || __is_body_method) {
                return ::core::result::Result::Err(::webx::Error::unsupported_media_type(
                    "this endpoint binds a JSON body; `multipart/form-data` is not supported"
                        .to_string(),
                ));
            }
        }
    } else {
        quote! {}
    };

    let explicit_body_guard = if plan.has_explicit_body {
        quote! {
            if !__is_body_method && !__is_multipart {
                return ::core::result::Result::Err(::webx::Error::bad_request(
                    "`#[frombody]` fields require a POST, PUT or PATCH request".to_string(),
                ));
            }
        }
    } else {
        quote! {}
    };

    // Every field that can only come from a JSON body is guarded, including
    // optional ones: on a bodyless method `Option<NonScalar>` would otherwise
    // bind as `None` without telling the caller why it is always absent.
    let complex_fields: Vec<&str> = fields
        .iter()
        .filter(|f| f.body_only())
        .map(|f| f.name.as_str())
        .collect();
    let complex_guard = if complex_fields.is_empty() {
        quote! {}
    } else {
        let names = complex_fields.join(", ");
        quote! {
            if !__is_body_method && !__is_multipart {
                return ::core::result::Result::Err(::webx::Error::bad_request(format!(
                    "composite fields [{}] can only bind from a JSON body, and this \
                     request method has no body; use POST/PUT/PATCH, or mark them \
                     `#[fromquery]`/`#[frompath]` and implement `FromStr`",
                    #names
                )));
            }
        }
    };

    let form_decl = if plan.has_form {
        quote! {
            let mut __form: ::core::option::Option<
                ::std::sync::Arc<::webx::MultipartForm>,
            > = ::core::option::Option::None;
            if __is_multipart {
                __form = ::core::option::Option::Some(ctx.request_mut().multipart().await?);
            }
        }
    } else {
        quote! {
            let __form: ::core::option::Option<::std::sync::Arc<::webx::MultipartForm>> =
                ::core::option::Option::None;
        }
    };

    let claim_guard = if plan.needs_claim {
        quote! {
            if __in.claims.is_none() {
                return ::core::result::Result::Err(::webx::Error::unauthorized(
                    "this endpoint binds claims; authenticate the request".to_string(),
                ));
            }
        }
    } else {
        quote! {}
    };

    let statements: Vec<TokenStream2> = fields
        .iter()
        .filter(|f| !f.skipped)
        .map(|f| bind_field(f, plan))
        .collect();
    let nested_statements: Vec<TokenStream2> = fields
        .iter()
        .filter(|f| !f.skipped && f.nested)
        .map(bind_nested_field)
        .collect();
    // Cross-field rules run last: both sides have a bound local by then.
    let cross_checks = cross_field_checks(fields, ValueMode::Bound);

    let unknown_check = if plan.deny_unknown_fields {
        quote! {
            if let ::core::option::Option::Some(::webx::serde_json::Value::Object(__map)) =
                __body.as_ref()
            {
                if let ::core::option::Option::Some(__unknown) = __map.keys().next() {
                    __binder.unknown_field(__unknown);
                }
            }
        }
    } else {
        quote! {}
    };

    let construct = construct_expr(fields, plan.is_unit);

    quote! {
        fn bind_inline(
            ctx: &mut dyn ::webx::IHttpContext,
        ) -> impl ::core::future::Future<Output = ::webx::Result<Self>>
        + ::core::marker::Send
        + '_ {
            async move {
                let __is_multipart = ctx.request().is_multipart();
                let __is_body_method = ::webx::binding::is_body_method(ctx.request().method());
                #form_guard
                #json_form_guard
                #explicit_body_guard
                #complex_guard
                #form_decl
                #body_decl
                #defaults_decl
                let __req = ctx.request();
                let __in = ::webx::binding::BindInput {
                    path: __req.route_params(),
                    query: __req.query(),
                    query_multi: __req.query_all(),
                    claims: ctx.claims(),
                    form: __form.as_deref(),
                    is_body: __is_body_method,
                    is_multipart: __is_multipart,
                };

                #claim_guard

                let mut __binder = ::webx::binding::Binder::with_localizer(
                    // `message_key` overrides resolve through the host's
                    // localizer; without one the generated defaults are used.
                    ctx.dispatch_runtime()
                        .and_then(|__runtime| __runtime.localizer().cloned()),
                );
                #(#statements)*
                #(#nested_statements)*
                #cross_checks
                #unknown_check

                if __binder.has_errors() {
                    return ::core::result::Result::Err(__binder.into_error());
                }

                ::core::result::Result::Ok(#construct)
            }
        }
    }
}

fn construct_expr(fields: &[FieldSpec], is_unit: bool) -> TokenStream2 {
    if is_unit {
        return quote! { Self };
    }
    let inits = fields.iter().map(|f| {
        let ident = &f.ident;
        if f.skipped {
            quote! { #ident: ::core::default::Default::default() }
        } else {
            let local = format_ident!("__f_{}", ident);
            match f.shape {
                Shape::Scalar(_) | Shape::File => {
                    quote! { #ident: #local.expect("required field was bound") }
                }
                _ => quote! { #ident: #local },
            }
        }
    });
    quote! { Self { #(#inits),* } }
}

/// A value source in the fallback chain.
enum Read {
    Body,
    Query,
    Form,
    Path,
    Header(String),
    Claim(String),
}

/// Declarative `#[validate]` checks for one bound field.
///
/// Runs after the field's local value is bound, records failures into `__binder`
/// (same `400 errors` map as binding), and skips optional fields that are absent.
/// How the generated message names the value: the field itself, or one item of
/// a collection (`each`), where the message also carries the item index.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubjectStyle {
    Field,
    Item,
}

/// Build the message for one failed rule.
///
/// The item style keeps one `{}` for the runtime index; everything else in the
/// body is escaped so user-supplied text (a `one_of` value, a prefix) cannot
/// break the `format!` call the item style emits.
fn compose_message(style: SubjectStyle, field_name: &str, body: &str) -> String {
    match style {
        SubjectStyle::Field => format!("The `{field_name}` field{body}"),
        SubjectStyle::Item => format!(
            "The `{field_name}` item at index {{}}{}",
            escape_braces(body)
        ),
    }
}

/// Escape `{` / `}` so a literal can be embedded in a `format!` template.
fn escape_braces(value: &str) -> String {
    value.replace('{', "{{").replace('}', "}}")
}

/// One failing condition and its message body (without the subject).
///
/// Emitting `(fails_when, body)` instead of a final `if` keeps `each` and the
/// plain-field path on one rule table: only the `if` around it differs.
fn rule_conditions(
    rule: &ValidationRule,
    shape: &Shape,
    value: &TokenStream2,
) -> Vec<(TokenStream2, String)> {
    let mut out = Vec::new();
    match rule {
        ValidationRule::Length { min, max } => {
            let string = is_string_shape(shape);
            let len = if string {
                quote! { ::webx::char_len(::core::convert::AsRef::<str>::as_ref(#value)) }
            } else {
                quote! { (#value).len() }
            };
            if let Some(min) = min {
                out.push((
                    quote! { #len < (#min as usize) },
                    format!(" must be at least {min} {}.", unit_for(string, *min)),
                ));
            }
            if let Some(max) = max {
                out.push((
                    quote! { #len > (#max as usize) },
                    format!(" must be at most {max} {}.", unit_for(string, *max)),
                ));
            }
        }
        ValidationRule::Range { min, max } => {
            let value_ty = shape.value_ty().expect("numeric shape");
            // Float fields accept integer bounds (`18` means `18.0`); integer
            // fields compare against the literal directly so an out-of-range
            // bound is a compile-time error instead of a wrapping cast.
            let cast = if is_float_shape(shape) {
                quote! { as #value_ty }
            } else {
                quote! {}
            };
            if let Some(bound) = min {
                let literal = &bound.literal;
                out.push((
                    quote! { * #value < (#literal #cast) },
                    format!(" must be at least {}.", bound.value),
                ));
            }
            if let Some(bound) = max {
                let literal = &bound.literal;
                out.push((
                    quote! { * #value > (#literal #cast) },
                    format!(" must be at most {}.", bound.value),
                ));
            }
        }
        ValidationRule::MultipleOf(bound) => {
            let literal = &bound.literal;
            let fails = if bound.float {
                quote! { * #value % (#literal) != 0.0 }
            } else {
                quote! { * #value % (#literal) != 0 }
            };
            out.push((fails, format!(" must be a multiple of {}.", bound.value)));
        }
        ValidationRule::Email => out.push((
            quote! { !::webx::email_is_valid(::core::convert::AsRef::<str>::as_ref(#value)) },
            " must be a valid email address.".to_string(),
        )),
        ValidationRule::Url => out.push((
            quote! { !::webx::url_is_valid(::core::convert::AsRef::<str>::as_ref(#value)) },
            " must be a valid URL.".to_string(),
        )),
        ValidationRule::Uuid => out.push((
            quote! { !::webx::uuid_is_valid(::core::convert::AsRef::<str>::as_ref(#value)) },
            " must be a valid UUID.".to_string(),
        )),
        ValidationRule::Phone => out.push((
            quote! { !::webx::phone_is_valid(::core::convert::AsRef::<str>::as_ref(#value)) },
            " must be a valid phone number.".to_string(),
        )),
        ValidationRule::IdCard => out.push((
            quote! { !::webx::id_card_is_valid(::core::convert::AsRef::<str>::as_ref(#value)) },
            " must be a valid ID card number.".to_string(),
        )),
        ValidationRule::Pattern(pattern) => {
            let literal = LitStr::new(pattern, proc_macro2::Span::call_site());
            out.push((
                quote! {{
                    static __WEBX_PATTERN: ::std::sync::LazyLock<::webx::Pattern> =
                        ::std::sync::LazyLock::new(|| {
                            ::webx::Pattern::new(#literal)
                                .expect("the `pattern` syntax is checked at compile time")
                        });
                    !__WEBX_PATTERN.is_match(::core::convert::AsRef::<str>::as_ref(#value))
                }},
                " must match the required format.".to_string(),
            ));
        }
        ValidationRule::OneOf(values) => {
            let literals: Vec<LitStr> = values
                .iter()
                .map(|value| LitStr::new(value, proc_macro2::Span::call_site()))
                .collect();
            out.push((
                quote! {
                    !::core::matches!(
                        ::core::convert::AsRef::<str>::as_ref(#value),
                        #(#literals)|*
                    )
                },
                format!(" must be one of: {}.", values.join(", ")),
            ));
        }
        ValidationRule::StartsWith(prefix) => {
            let literal = LitStr::new(prefix, proc_macro2::Span::call_site());
            out.push((
                quote! {
                    !::core::convert::AsRef::<str>::as_ref(#value).starts_with(#literal)
                },
                format!(" must start with `{prefix}`."),
            ));
        }
        ValidationRule::EndsWith(suffix) => {
            let literal = LitStr::new(suffix, proc_macro2::Span::call_site());
            out.push((
                quote! {
                    !::core::convert::AsRef::<str>::as_ref(#value).ends_with(#literal)
                },
                format!(" must end with `{suffix}`."),
            ));
        }
        ValidationRule::Contains(needle) => {
            let literal = LitStr::new(needle, proc_macro2::Span::call_site());
            out.push((
                quote! {
                    !::core::convert::AsRef::<str>::as_ref(#value).contains(#literal)
                },
                format!(" must contain `{needle}`."),
            ));
        }
        ValidationRule::Required
        | ValidationRule::Each(_)
        | ValidationRule::Nested
        | ValidationRule::FieldCmp { .. }
        | ValidationRule::Custom(_) => {}
    }
    out
}

/// Where the check reads the field's value from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueMode {
    /// The bound local `__f_<field>` (a scalar is `Option<T>` there).
    Bound,
    /// `&self.<field>` — used by the generated `validate_bound`.
    Ref,
}

impl ValueMode {
    /// The expression that yields the field's raw value (an `Option<T>` for a
    /// scalar field, the value itself for collections).
    fn expr(self, ident: &Ident) -> TokenStream2 {
        match self {
            Self::Bound => {
                let local = format_ident!("__f_{}", ident);
                quote! { #local }
            }
            Self::Ref => quote! { self.#ident },
        }
    }
}

/// Emit one `__binder.validation(...)` statement for a failed rule.
///
/// The default message is composed from the rule; an override replaces it.
/// Inside `each(...)` the default carries `{}`, and an override may use `{}`
/// for the failing item index (`index` is `Some(__index)` there).
fn validation_statement(
    field: &LitStr,
    rule_message: Option<&Message>,
    default: &LitStr,
    index: Option<&TokenStream2>,
    span: proc_macro2::Span,
) -> TokenStream2 {
    let default_expr = match index {
        Some(index) => quote! { ::std::format!(#default, #index) },
        None => quote! { #default },
    };
    // `unwrap_or_else` needs the fallback as an owned `String`.
    let default_owned = match index {
        Some(index) => quote! { ::std::format!(#default, #index) },
        None => quote! { ::std::string::String::from(#default) },
    };
    match rule_message {
        None => quote! { __binder.validation(#field, #default_expr); },
        Some(Message::Literal(text)) => {
            let literal = LitStr::new(text, span);
            match index {
                // `replace` instead of `format!`: a message may contain zero to
                // many `{}`, and a `format!` with the wrong arity does not compile.
                Some(index) => quote! {
                    __binder.validation(
                        #field,
                        ::std::string::String::from(#literal)
                            .replace("{}", &::std::string::ToString::to_string(#index)),
                    );
                },
                None => quote! { __binder.validation(#field, #literal); },
            }
        }
        Some(Message::Key(key)) => {
            let key = LitStr::new(key, span);
            let resolved = match index {
                Some(index) => quote! {
                    __binder.localize(#key).map(|__text| {
                        __text.replace("{}", &::std::string::ToString::to_string(#index))
                    })
                },
                None => quote! { __binder.localize(#key) },
            };
            quote! {
                {
                    let __overridden = #resolved;
                    __binder.validation(#field, __overridden.unwrap_or_else(|| #default_owned));
                }
            }
        }
    }
}

/// Declarative `#[validate]` checks for one bound field.
///
/// Runs after the field's local value is bound, records failures into `__binder`
/// (same `400 errors` map as binding), and skips optional fields that are absent.
/// `required` is emitted before the "value is present" guard (it is what decides
/// presence); `custom` reports the function's own message.
fn validation_checks(f: &FieldSpec, mode: ValueMode) -> TokenStream2 {
    if f.validation.is_empty() {
        return quote! {};
    }
    let field = LitStr::new(&f.name, f.ident.span());
    let value = mode.expr(&f.ident);
    let mut presence = TokenStream2::new();
    let mut checks = TokenStream2::new();

    for rule in &f.validation {
        match &rule.kind {
            ValidationRule::Required => {
                presence.extend(required_checks(f, mode, rule.message.as_ref(), &field))
            }
            // Cross-field rules are emitted once, after every field is bound.
            ValidationRule::FieldCmp { .. } => {}
            ValidationRule::Each(items) => checks.extend(each_checks(f, items, &field)),
            ValidationRule::Nested => {}
            ValidationRule::Custom(path) => {
                let message = match rule.message.as_ref() {
                    Some(Message::Literal(text)) => {
                        let literal = LitStr::new(text, f.ident.span());
                        quote! { #literal.to_string() }
                    }
                    Some(Message::Key(key)) => {
                        let key = LitStr::new(key, f.ident.span());
                        quote! { __binder.localize(#key).unwrap_or_else(|| __message.clone()) }
                    }
                    None => quote! { __message.clone() },
                };
                checks.extend(quote! {
                    if let ::core::result::Result::Err(__message) = #path(__value) {
                        __binder.validation(#field, #message);
                    }
                });
            }
            kind => {
                for (fails, body) in rule_conditions(kind, &f.shape, &quote! { __value }) {
                    let default = LitStr::new(
                        &compose_message(SubjectStyle::Field, &f.name, &body),
                        f.ident.span(),
                    );
                    let emit = validation_statement(
                        &field,
                        rule.message.as_ref(),
                        &default,
                        None,
                        f.ident.span(),
                    );
                    checks.extend(quote! {
                        if #fails {
                            #emit
                        }
                    });
                }
            }
        }
    }

    let guarded = if checks.is_empty() {
        quote! {}
    } else {
        match (&f.shape, mode) {
            (Shape::Scalar(_), ValueMode::Bound)
            | (Shape::Optional(_), _)
            | (Shape::OptionalMany(_), _) => quote! {
                if let ::core::option::Option::Some(__value) = &#value {
                    #checks
                }
            },
            (Shape::Scalar(_), ValueMode::Ref) => quote! {
                {
                    let __value = &#value;
                    #checks
                }
            },
            (Shape::Many(_), _) => quote! {
                let __value = &#value;
                #checks
            },
            (Shape::File | Shape::OptionalFile | Shape::Files, _) => quote! {},
        }
    };

    let nested = nested_statements(f, mode);

    quote! {
        #presence
        #guarded
        #nested
    }
}

/// `nested`: validate the field's own request model and prefix its errors.
fn nested_statements(f: &FieldSpec, mode: ValueMode) -> TokenStream2 {
    let has_nested = f
        .validation
        .iter()
        .any(|rule| matches!(rule.kind, ValidationRule::Nested));
    if !has_nested {
        return quote! {};
    }
    let value = mode.expr(&f.ident);
    let prefix = LitStr::new(&f.name, f.ident.span());
    match (&f.shape, mode) {
        (Shape::Scalar(_), ValueMode::Bound) | (Shape::Optional(_), _) => quote! {
            if let ::core::option::Option::Some(__nested) = &#value {
                __binder.validate_nested(#prefix, __nested);
            }
        },
        (Shape::Scalar(_), ValueMode::Ref) => quote! {
            __binder.validate_nested(#prefix, &#value);
        },
        _ => quote! {},
    }
}

/// `required`: the value must be there and not empty.
///
/// Presence is checked before the "only when bound" guard: an `Option<T>` field
/// that is `None` never reaches the ordinary rule block, so it needs its own
/// statement.
fn required_checks(
    f: &FieldSpec,
    mode: ValueMode,
    message: Option<&Message>,
    field: &LitStr,
) -> TokenStream2 {
    let span = f.ident.span();
    let value = mode.expr(&f.ident);
    let required = LitStr::new(&format!("The `{}` field is required.", f.name), span);
    let empty = LitStr::new(&format!("The `{}` field must not be empty.", f.name), span);
    let string = is_string_shape(&f.shape);
    let len = |value: TokenStream2| {
        if string {
            quote! { ::webx::char_len(::core::convert::AsRef::<str>::as_ref(#value)) }
        } else {
            quote! { (#value).len() }
        }
    };
    // The override replaces whichever of the two default sentences fires.
    let emit = |default: &LitStr, index: Option<&TokenStream2>| {
        validation_statement(field, message, default, index, span)
    };

    match (&f.shape, mode) {
        (Shape::Scalar(_), ValueMode::Bound) => {
            let length = len(quote! { __value });
            let emit = emit(&empty, None);
            quote! {
                if let ::core::option::Option::Some(__value) = &#value {
                    if #length == 0 {
                        #emit
                    }
                }
            }
        }
        (Shape::Scalar(_), ValueMode::Ref) => {
            let length = len(quote! { __value });
            let emit = emit(&empty, None);
            quote! {
                {
                    let __value = &#value;
                    if #length == 0 {
                        #emit
                    }
                }
            }
        }
        (Shape::Optional(_), _) => {
            let length = len(quote! { __value });
            let missing = emit(&required, None);
            let blank = emit(&empty, None);
            quote! {
                if #value.is_none() {
                    #missing
                } else if let ::core::option::Option::Some(__value) = &#value {
                    if #length == 0 {
                        #blank
                    }
                }
            }
        }
        (Shape::Many(_), _) => {
            let blank = emit(&empty, None);
            quote! {
                if #value.is_empty() {
                    #blank
                }
            }
        }
        (Shape::OptionalMany(_), _) => {
            let missing = emit(&required, None);
            let blank = emit(&empty, None);
            quote! {
                match &#value {
                    ::core::option::Option::None => { #missing }
                    ::core::option::Option::Some(__value) if __value.is_empty() => { #blank }
                    _ => {}
                }
            }
        }
        (Shape::File | Shape::OptionalFile | Shape::Files, _) => quote! {},
    }
}

/// `each(...)`: run the nested rules over every item, reporting the first
/// failure with its index.
fn each_checks(f: &FieldSpec, rules: &[Rule], field: &LitStr) -> TokenStream2 {
    let Some(element) = f.shape.element_shape() else {
        return quote! {};
    };
    let span = f.ident.span();
    let mut checks = TokenStream2::new();
    for rule in rules {
        if let ValidationRule::Custom(path) = &rule.kind {
            // A custom failure's text is "The `tags` item at index 2: <reason>".
            // An override replaces the prefix; `{}` in it is the failing index.
            let default_prefix = LitStr::new(
                &format!("The `{}` item at index {{}}", escape_braces(&f.name)),
                span,
            );
            let prefix = match rule.message.as_ref() {
                Some(Message::Literal(text)) => {
                    let literal = LitStr::new(text, span);
                    quote! {
                        ::std::string::String::from(#literal)
                            .replace("{}", &::std::string::ToString::to_string(__index))
                    }
                }
                Some(Message::Key(key)) => {
                    let key = LitStr::new(key, span);
                    quote! {
                        __binder.localize(#key)
                            .map(|text| text.replace(
                                "{}",
                                &::std::string::ToString::to_string(__index),
                            ))
                            .unwrap_or_else(|| ::std::format!(#default_prefix, __index))
                    }
                }
                None => quote! { ::std::format!(#default_prefix, __index) },
            };
            checks.extend(quote! {
                if let ::core::result::Result::Err(__message) = #path(__item) {
                    let __prefix = #prefix;
                    __binder.validation(#field, ::std::format!("{}: {}", __prefix, __message));
                    break;
                }
            });
            continue;
        }
        for (fails, body) in rule_conditions(&rule.kind, &element, &quote! { __item }) {
            let default = LitStr::new(&compose_message(SubjectStyle::Item, &f.name, &body), span);
            let emit = validation_statement(
                field,
                rule.message.as_ref(),
                &default,
                Some(&quote! { __index }),
                span,
            );
            checks.extend(quote! {
                if #fails {
                    #emit
                    break;
                }
            });
        }
    }
    quote! {
        for (__index, __item) in __value.iter().enumerate() {
            #checks
        }
    }
}

/// Cross-field rules, emitted after every field is bound.
///
/// In [`ValueMode::Bound`] both sides are `Option<T>` (a scalar that failed to
/// bind is `None`), so the comparison only runs when both values are present.
/// In [`ValueMode::Ref`] the values live on `self`: a scalar pair is compared
/// directly, an optional pair only when both are `Some`.
fn cross_field_checks(fields: &[FieldSpec], mode: ValueMode) -> TokenStream2 {
    let mut checks = TokenStream2::new();
    for field in fields.iter().filter(|field| !field.skipped) {
        for rule in &field.validation {
            let ValidationRule::FieldCmp { other, op } = &rule.kind else {
                continue;
            };
            let left = mode.expr(&field.ident);
            let right = mode.expr(other);
            let operator = op.operator();
            let default = LitStr::new(
                &format!("The `{}` field must {} `{}`.", field.name, op.word(), other),
                field.ident.span(),
            );
            let name = LitStr::new(&field.name, field.ident.span());
            let emit = validation_statement(
                &name,
                rule.message.as_ref(),
                &default,
                None,
                field.ident.span(),
            );
            let comparison = match mode {
                ValueMode::Bound => quote! {
                    if let (
                        ::core::option::Option::Some(__left),
                        ::core::option::Option::Some(__right),
                    ) = (&#left, &#right)
                    {
                        if !(__left #operator __right) {
                            #emit
                        }
                    }
                },
                ValueMode::Ref => quote! {
                    if !(&#left #operator &#right) {
                        #emit
                    }
                },
            };
            // An optional pair only compares when both values are present.
            let comparison = if mode == ValueMode::Ref && matches!(field.shape, Shape::Optional(_))
            {
                quote! {
                    if let (
                        ::core::option::Option::Some(__left),
                        ::core::option::Option::Some(__right),
                    ) = (&#left, &#right)
                    {
                        if !(__left #operator __right) {
                            #emit
                        }
                    }
                }
            } else {
                comparison
            };
            checks.extend(comparison);
        }
    }
    checks
}

/// Bind one `#[fromquery(nested)]` field through its own `RequestModel`.
///
/// Runs after the ordinary fields, once the shared `BindInput` borrow has ended,
/// so the nested model can take `&mut ctx`. A nested `400` is folded into the
/// outer binder's `errors` map; a non-field/fatal failure is kept verbatim.
fn bind_nested_field(f: &FieldSpec) -> TokenStream2 {
    let ident = &f.ident;
    let local = format_ident!("__f_{}", ident);
    let ty = match &f.shape {
        Shape::Scalar(ty) => ty,
        _ => unreachable!("nested fields are validated as Shape::Scalar"),
    };
    quote! {
        let #local: ::core::option::Option<#ty> =
            match <#ty as ::webx::RequestModel>::bind_inline(ctx).await {
                ::core::result::Result::Ok(__value) => ::core::option::Option::Some(__value),
                ::core::result::Result::Err(__error) => {
                    __binder.nested(__error);
                    ::core::option::Option::None
                }
            };
    }
}

fn bind_field(f: &FieldSpec, plan: &BindingPlan) -> TokenStream2 {
    let ident = &f.ident;
    let local = format_ident!("__f_{}", ident);

    let local_ty = match &f.shape {
        Shape::Scalar(ty) => quote! { ::core::option::Option<#ty> },
        Shape::Optional(ty) => quote! { ::core::option::Option<#ty> },
        Shape::Many(ty) => quote! { ::std::vec::Vec<#ty> },
        Shape::OptionalMany(ty) => quote! { ::core::option::Option<::std::vec::Vec<#ty>> },
        Shape::File | Shape::OptionalFile => quote! { ::core::option::Option<::webx::FormFile> },
        Shape::Files => quote! { ::std::vec::Vec<::webx::FormFile> },
    };
    let checks = validation_checks(f, ValueMode::Bound);

    if f.nested {
        // The value is bound after the ordinary fields so the `BindInput` borrow
        // has ended and the nested model can take `&mut ctx`.
        return quote! { let #local: #local_ty = ::core::option::Option::None; };
    }

    if is_client_info(&f.ty) {
        // The host resolves the client address before the endpoint runs; the
        // binder snapshots it into the owned request field.
        return quote! {
            let #local: #local_ty = ::core::option::Option::Some(ctx.client_info());
        };
    }

    if is_current_user(&f.ty) {
        // The HTTP adapter has already built the request's `IdentityUser` and
        // put it in `RequestContext` (shared with audit). Reuse that Arc and
        // clone the owned request field instead of rebuilding the whole claim
        // snapshot a second time. The `__in.claims` fallback keeps direct
        // binder tests and non-HTTP callers working.
        let expr = if f.shape.is_optional() {
            quote! {
                ::webx::RequestContext::identity()
                    .map(|__identity| (*__identity).clone())
                    .or_else(|| __in.claims.map(::webx::IdentityUser::from_claims))
            }
        } else {
            quote! {
                if let ::core::option::Option::Some(__identity) =
                    ::webx::RequestContext::identity()
                {
                    ::core::option::Option::Some((*__identity).clone())
                } else {
                    match __in.claims {
                        ::core::option::Option::Some(__claims) => {
                            ::core::option::Option::Some(
                                ::webx::IdentityUser::from_claims(__claims),
                            )
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(::webx::Error::unauthorized(
                                "authentication required".to_string(),
                            ));
                        }
                    }
                }
            }
        };
        return quote! { let #local: #local_ty = #expr; };
    }

    let expr = match &f.shape {
        Shape::File => {
            let key = LitStr::new(&f.source_key, ident.span());
            let public = LitStr::new(&f.name, ident.span());
            quote! { __binder.required_file(__in.file(#key), #public) }
        }
        Shape::OptionalFile => {
            let key = LitStr::new(&f.source_key, ident.span());
            quote! { __binder.optional_file(__in.file(#key)) }
        }
        Shape::Files => {
            let key = LitStr::new(&f.source_key, ident.span());
            quote! { __binder.files(__in.files(#key)) }
        }
        _ => {
            let reads = match f.src {
                Src::Path => vec![Read::Path],
                Src::Query => vec![Read::Query],
                Src::Form | Src::File => vec![Read::Form],
                Src::Header => vec![Read::Header(f.source_key.to_ascii_lowercase())],
                Src::Claim => vec![Read::Claim(f.source_key.clone())],
                Src::Client => unreachable!("client info is bound before the source chain"),
                Src::Body => vec![Read::Body],
                Src::Auto if f.body_only() => vec![Read::Body],
                Src::Auto if plan.has_form => vec![Read::Form, Read::Query],
                Src::Auto => {
                    let body = chain(f, &[Read::Body, Read::Query]);
                    let safe = chain(f, &[Read::Query, Read::Path]);
                    return quote! {
                        let #local: #local_ty = if __is_body_method {
                            #body
                        } else {
                            #safe
                        };
                        #checks
                    };
                }
            };
            chain(f, &reads)
        }
    };

    quote! {
        let #local: #local_ty = #expr;
        #checks
    }
}

fn chain(f: &FieldSpec, reads: &[Read]) -> TokenStream2 {
    match &f.shape {
        Shape::Scalar(_) | Shape::Optional(_) => single_chain(f, reads),
        Shape::Many(_) | Shape::OptionalMany(_) => many_chain(f, reads),
        Shape::File | Shape::OptionalFile | Shape::Files => unreachable!("file shapes"),
    }
}

/// The value used when no source in the chain supplied anything.
fn terminal(f: &FieldSpec) -> TokenStream2 {
    let ident = &f.ident;
    let field = LitStr::new(&f.name, f.ident.span());

    // A default wins over "required": it always produces a value.
    if f.container_default {
        let defaults = quote! { __defaults.#ident };
        return match f.shape {
            Shape::Scalar(_) => quote! { ::core::option::Option::Some(#defaults) },
            _ => defaults,
        };
    }
    if let Some(default) = &f.default {
        let value = match default {
            DefaultKind::Bare => quote! { ::core::default::Default::default() },
            DefaultKind::Path(path) => quote! { #path() },
        };
        return match f.shape {
            Shape::Scalar(_) => quote! { ::core::option::Option::Some(#value) },
            _ => value,
        };
    }

    match f.shape {
        Shape::Scalar(_) => quote! {{
            __binder.missing(#field);
            ::core::option::Option::None
        }},
        Shape::Optional(_) | Shape::OptionalMany(_) => quote! { ::core::option::Option::None },
        Shape::Many(_) => quote! { ::std::vec::Vec::new() },
        Shape::File | Shape::OptionalFile | Shape::Files => unreachable!("file shapes"),
    }
}

/// The body key lookup, taking the value out of the object.
fn body_raw(f: &FieldSpec) -> TokenStream2 {
    let key = LitStr::new(&f.json_key, f.ident.span());
    let aliases: Vec<LitStr> = f
        .aliases
        .iter()
        .map(|alias| LitStr::new(alias, f.ident.span()))
        .collect();
    quote! {
        match __body.as_mut() {
            ::core::option::Option::Some(::webx::serde_json::Value::Object(__map)) => {
                ::webx::binding::take_body_field(__map, #key, &[#(#aliases),*])
            }
            _ => ::core::option::Option::None,
        }
    }
}

/// How a present body value becomes the field's local value.
fn body_present(f: &FieldSpec) -> TokenStream2 {
    let field = LitStr::new(&f.name, f.ident.span());
    let helper = &f.helper;
    let ty = &f.ty;

    match f.body_kind {
        BodyKind::Normal => {
            let parsed = quote! {
                ::webx::serde_json::from_value::<#ty>(__v)
                    .map_err(|__e| ::webx::binding::body_field_error(#field, __e))?
            };
            wrap_declared(f, parsed)
        }
        BodyKind::Custom => {
            let parsed = quote! {{
                let __wrapped = ::webx::serde_json::json!({ "v": __v });
                ::webx::serde_json::from_value::<#helper>(__wrapped)
                    .map_err(|__e| ::webx::binding::body_field_error(#field, __e))?.v
            }};
            wrap_declared(f, parsed)
        }
        BodyKind::Flatten => {
            let parsed = quote! {
                ::webx::serde_json::from_value::<#helper>(__v)
                    .map_err(|__e| ::webx::binding::body_field_error(#field, __e))?.v
            };
            wrap_declared(f, parsed)
        }
    }
}

fn wrap_declared(f: &FieldSpec, value: TokenStream2) -> TokenStream2 {
    if f.shape.is_scalar() {
        quote! { ::core::option::Option::Some(#value) }
    } else {
        value
    }
}

fn single_chain(f: &FieldSpec, reads: &[Read]) -> TokenStream2 {
    let field = LitStr::new(&f.name, f.ident.span());
    let kind = f.hint;
    let ty = f.shape.value_ty().expect("value shape");
    let optional = matches!(f.shape, Shape::Optional(_));

    let mut expr = terminal(f);

    for read in reads.iter().rev() {
        expr = match read {
            Read::Body => {
                let raw = if f.body_kind == BodyKind::Flatten {
                    quote! { __body.as_ref().cloned() }
                } else {
                    body_raw(f)
                };
                let present = body_present(f);
                let missing = expr;
                quote! { match #raw { Some(__v) => #present, None => #missing } }
            }
            other => {
                let fetch = single_fetch(f, other);
                let parse = if optional {
                    quote! { __binder.optional::<#ty>(Some(__v), #field, #kind) }
                } else {
                    quote! { __binder.required::<#ty>(Some(__v), #field, #kind) }
                };
                let missing = expr;
                quote! { match #fetch { Some(__v) => #parse, None => #missing } }
            }
        };
    }

    expr
}

fn many_chain(f: &FieldSpec, reads: &[Read]) -> TokenStream2 {
    let field = LitStr::new(&f.name, f.ident.span());
    let kind = f.hint;
    let ty = f.shape.value_ty().expect("value shape");
    let optional_many = matches!(f.shape, Shape::OptionalMany(_));

    let mut expr = terminal(f);

    for read in reads.iter().rev() {
        expr = match read {
            Read::Body => {
                let raw = if f.body_kind == BodyKind::Flatten {
                    quote! { __body.as_ref().cloned() }
                } else {
                    body_raw(f)
                };
                let present = body_present(f);
                let missing = expr;
                quote! { match #raw { Some(__v) => #present, None => #missing } }
            }
            other => {
                let fetch = list_fetch(f, other);
                let missing = expr;
                if optional_many {
                    // "Present but empty" (`?ids=`) binds as `Some(vec![])`;
                    // only a source without the key at all is "absent" (`None`).
                    let present = list_present(f, other);
                    quote! {{
                        let __values = #fetch;
                        if __values.is_empty() && !(#present) {
                            #missing
                        } else {
                            ::core::option::Option::Some(
                                __binder.list::<#ty>(&__values, #field, #kind),
                            )
                        }
                    }}
                } else {
                    quote! {{
                        let __values = #fetch;
                        if __values.is_empty() {
                            #missing
                        } else {
                            __binder.list::<#ty>(&__values, #field, #kind)
                        }
                    }}
                }
            }
        };
    }

    expr
}

fn single_fetch(f: &FieldSpec, read: &Read) -> TokenStream2 {
    let ident = &f.ident;
    let key = LitStr::new(&f.source_key, ident.span());
    match read {
        Read::Body => unreachable!("body values are not string sources"),
        Read::Query => quote! { __in.query_one(#key) },
        Read::Form => quote! { __in.form_one(#key) },
        Read::Path => quote! { __in.path_one(#key) },
        Read::Header(lower) => {
            let lower = LitStr::new(lower, ident.span());
            quote! { __req.header(#lower) }
        }
        Read::Claim(key) => {
            let key = LitStr::new(key, ident.span());
            quote! { __in.claim(#key) }
        }
    }
}

fn list_fetch(f: &FieldSpec, read: &Read) -> TokenStream2 {
    let ident = &f.ident;
    let key = LitStr::new(&f.source_key, ident.span());
    match read {
        Read::Body => unreachable!("body values are not string sources"),
        Read::Query => quote! { __in.query_list(#key) },
        Read::Form => quote! { __in.form_list(#key) },
        Read::Path => quote! { __in.path_list(#key) },
        Read::Header(lower) => {
            let lower = LitStr::new(lower, ident.span());
            quote! { ::webx::binding::split_csv(__req.header(#lower)) }
        }
        Read::Claim(key) => {
            let key = LitStr::new(key, ident.span());
            quote! { __in.claim_list(#key) }
        }
    }
}

/// Whether the source carries the key, even when its value is empty.
///
/// [`list_fetch`] yields no values for an empty source value, so the
/// `Option<Vec<T>>` path needs to tell "present but empty" from "absent".
fn list_present(f: &FieldSpec, read: &Read) -> TokenStream2 {
    let ident = &f.ident;
    let key = LitStr::new(&f.source_key, ident.span());
    match read {
        Read::Body => unreachable!("body values are not string sources"),
        Read::Query => quote! {
            __in.query_multi.map_or(false, |__multi| __multi.contains_key(#key))
                || __in.query.contains_key(#key)
        },
        Read::Form => quote! {
            __in.form.map_or(false, |__form| __form.text(#key).is_some())
        },
        Read::Path => quote! { __in.path.contains_key(#key) },
        Read::Header(lower) => {
            let lower = LitStr::new(lower, ident.span());
            quote! { __req.header(#lower).is_some() }
        }
        Read::Claim(key) => {
            let key = LitStr::new(key, ident.span());
            quote! { __in.claim(#key).is_some() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).expect("parse");
        match expand(&input) {
            Ok(_) => panic!("expected an error for {source}"),
            Err(error) => error.to_string(),
        }
    }

    fn ok(source: &str) {
        let input: DeriveInput = syn::parse_str(source).expect("parse");
        if let Err(error) = expand(&input) {
            panic!("unexpected error for {source}: {error}");
        }
    }

    #[test]
    fn accepts_the_documented_markers() {
        ok(r#"
            struct Req {
                #[frompath("id")] id: String,
                #[fromquery("q")] q: Option<String>,
                #[frombody] name: String,
                #[fromheader("X-A")] a: String,
                #[fromclaim("sub")] sub: String,
            }
        "#);
        ok(r#"
            struct Upload {
                #[fromfile("avatar")] avatar: FormFile,
                #[fromform("title")] title: String,
            }
        "#);
    }

    #[test]
    fn rejects_a_field_with_two_sources() {
        let message = err(r#"
            struct Req {
                #[fromquery]
                #[frompath]
                id: String,
            }
        "#);
        assert!(message.contains("only one source"), "{message}");
    }

    #[test]
    fn rejects_tuple_structs() {
        let message = err("struct Req(String);");
        assert!(message.contains("named fields"), "{message}");
    }

    #[test]
    fn rejects_generic_models() {
        let message = err("struct Req<T> { value: T }");
        assert!(message.contains("generic"), "{message}");
    }

    #[test]
    fn rejects_a_body_key_argument() {
        let message = err(r#"
            struct Req {
                #[frombody("x")] name: String,
            }
        "#);
        assert!(message.contains("takes no key"), "{message}");
    }

    #[test]
    fn rejects_fromfile_on_a_scalar() {
        let message = err(r#"
            struct Req {
                #[fromfile] name: String,
            }
        "#);
        assert!(message.contains("FormFile"), "{message}");
    }

    #[test]
    fn rejects_mixing_form_and_body() {
        let message = err(r#"
            struct Req {
                #[fromform] title: String,
                #[frombody] name: String,
            }
        "#);
        assert!(message.contains("cannot bind both"), "{message}");
    }

    #[test]
    fn rejects_unknown_request_options() {
        let message = err(r#"
            #[request(bogus)]
            struct Req { id: String }
        "#);
        assert!(message.contains("unknown"), "{message}");
    }

    #[test]
    fn rejects_transparent_models() {
        let message = err(r#"
            #[serde(transparent)]
            struct Req { id: String }
        "#);
        assert!(message.contains("transparent"), "{message}");
    }

    #[test]
    fn accepts_a_required_identity_field() {
        ok(r#"
            struct Req {
                #[fromclaim] user: IdentityUser,
            }
        "#);
    }

    #[test]
    fn accepts_an_optional_identity_field() {
        ok(r#"
            struct Req {
                #[fromclaim(optional)] user: Option<IdentityUser>,
            }
        "#);
        // The reserved `identity` keyword parses too, and can be combined.
        ok(r#"
            struct Req {
                #[fromclaim(optional, identity)] viewer: Option<IdentityUser>,
            }
        "#);
        ok(r#"
            struct Req {
                #[fromclaim(identity)] user: IdentityUser,
            }
        "#);
    }

    #[test]
    fn rejects_two_identity_fields() {
        // The previous `accepts_the_standard_identity_field` case: one required
        // and one optional identity are no longer allowed.
        let message = err(r#"
            struct Req {
                #[fromclaim] user: IdentityUser,
                #[fromclaim(optional)] viewer: Option<IdentityUser>,
            }
        "#);
        assert!(
            message.contains("a request can carry only one identity field"),
            "{message}"
        );
        assert!(
            message.contains("user") && message.contains("viewer"),
            "{message}"
        );

        // Two required identities are rejected by the same rule.
        let message = err(r#"
            struct Req {
                #[fromclaim] user: IdentityUser,
                #[fromclaim] other: IdentityUser,
            }
        "#);
        assert!(
            message.contains("a request can carry only one identity field"),
            "{message}"
        );
    }

    #[test]
    fn rejects_an_undeclared_optional_identity() {
        // Fail-closed: anonymous access must be visible in the declaration.
        let message = err(r#"
            struct Req {
                #[fromclaim] user: Option<IdentityUser>,
            }
        "#);
        assert!(message.contains("#[fromclaim(optional)]"), "{message}");
        assert!(
            message.contains("anonymous access must be declared explicitly"),
            "{message}"
        );
    }

    #[test]
    fn rejects_optional_on_a_required_identity() {
        let message = err(r#"
            struct Req {
                #[fromclaim(optional)] user: IdentityUser,
            }
        "#);
        assert!(
            message.contains("`optional` applies only to `Option<IdentityUser>`"),
            "{message}"
        );
    }

    #[test]
    fn rejects_optional_on_a_plain_claim() {
        let message = err(r#"
            struct Req {
                #[fromclaim(optional)] sub: String,
            }
        "#);
        assert!(message.contains("already optional"), "{message}");
        assert!(message.contains("Option<IdentityUser>"), "{message}");
    }

    #[test]
    fn rejects_identity_on_a_plain_claim() {
        let message = err(r#"
            struct Req {
                #[fromclaim(identity)] sub: String,
            }
        "#);
        assert!(
            message.contains("`identity` applies only to an `IdentityUser` field"),
            "{message}"
        );
    }

    #[test]
    fn rejects_unknown_fromclaim_options() {
        let message = err(r#"
            struct Req {
                #[fromclaim(bogus)] user: IdentityUser,
            }
        "#);
        assert!(
            message.contains("unknown `#[fromclaim]` option"),
            "{message}"
        );
        assert!(message.contains("optional"), "{message}");
    }

    #[test]
    fn rejects_current_user_without_a_source() {
        let message = err(r#"
            struct Req {
                user: IdentityUser,
            }
        "#);
        assert!(message.contains("IdentityUser"), "{message}");
    }

    #[test]
    fn rejects_a_key_on_the_standard_identity() {
        let message = err(r#"
            struct Req {
                #[fromclaim("sub")] user: IdentityUser,
            }
        "#);
        assert!(message.contains("takes no key"), "{message}");
    }

    #[test]
    fn rejects_a_header_on_a_file_field() {
        let message = err(r#"
            struct Req {
                #[fromheader("X-File")] file: FormFile,
            }
        "#);
        assert!(message.contains("multipart"), "{message}");
    }

    fn code(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).expect("parse");
        let generated = expand(&input).expect("expand");
        generated.to_string()
    }

    #[test]
    fn a_field_named_claims_is_an_ordinary_field() {
        // `#[claims]` no longer exists, so the name alone means nothing: an
        // explicitly marked `claims` field must participate in binding.
        let marked = code(r#"struct Req { #[frombody] claims: Vec<String> }"#);
        assert!(marked.contains("__f_claims"), "{marked}");

        // An unmarked `claims` field is inferred from the request method like
        // any other field instead of being silently defaulted.
        let inferred = code(r#"struct Req { claims: String }"#);
        assert!(inferred.contains("__f_claims"), "{inferred}");
        assert!(inferred.contains("__is_body_method"), "{inferred}");
    }

    #[test]
    fn raw_identifiers_use_their_unraw_name() {
        let body = code(r#"struct Req { #[frombody] r#type: String }"#);
        assert!(body.contains("\"type\""), "{body}");
        assert!(!body.contains("\"r#type\""), "{body}");

        let header = code(r#"struct Req { #[fromheader] r#accept: String }"#);
        assert!(header.contains("\"accept\""), "{header}");
        assert!(!header.contains("\"r#accept\""), "{header}");
    }

    #[test]
    fn optional_composite_fields_are_guarded_without_a_body() {
        let generated = code(r#"struct Req { payload: Option<Payload> }"#);
        let guard = generated
            .split("composite fields")
            .nth(1)
            .expect("expected a composite-field guard");
        assert!(guard.contains("\"payload\""), "{guard}");
    }

    // -----------------------------------------------------------------------
    // OpenAPI parameter metadata
    // -----------------------------------------------------------------------

    /// The generated `param_meta` entries, rendered one string per entry.
    fn param_entries(source: &str) -> Vec<String> {
        let generated = code(source);
        let section = generated
            .split("fn param_meta")
            .nth(1)
            .expect("generated param_meta");
        let section = section.split("fn bind").next().expect("param_meta body");
        section
            .split(":: webx :: ParamMeta {")
            .skip(1)
            .map(str::to_string)
            .collect()
    }

    fn entry_with<'a>(entries: &'a [String], text: &str) -> &'a String {
        entries
            .iter()
            .find(|entry| entry.contains(text))
            .unwrap_or_else(|| panic!("no param entry containing {text}: {entries:?}"))
    }

    #[test]
    fn body_fields_document_json_keys_types_and_requiredness() {
        let entries = param_entries(
            r#"struct Req {
                #[frompath] id: String,
                #[frombody] title: String,
                #[frombody] published: Option<bool>,
                #[frombody] tags: Vec<String>,
                #[serde(rename = "displayName")] #[frombody] display: String,
                #[frombody] r#type: String,
                #[frombody] address: Address,
            }"#,
        );
        assert_eq!(entries.len(), 7, "{entries:?}");

        // Path parameters carry no JSON key.
        let path = entry_with(&entries, "\"id\"");
        assert!(path.contains("source : \"path\""), "{path}");
        assert!(
            path.contains("json_key : :: core :: option :: Option :: None"),
            "{path}"
        );

        let title = entry_with(&entries, "\"title\"");
        assert!(title.contains("source : \"body\""), "{title}");
        assert!(title.contains("type_hint : \"string\""), "{title}");
        assert!(title.contains("required : true"), "{title}");
        assert!(
            title.contains("json_key : :: core :: option :: Option :: Some (\"title\")"),
            "{title}"
        );

        let published = entry_with(&entries, "\"published\"");
        assert!(published.contains("type_hint : \"boolean\""), "{published}");
        assert!(published.contains("required : false"), "{published}");

        // A JSON list is an `array`, not the element's string form.
        let tags = entry_with(&entries, "\"tags\"");
        assert!(tags.contains("type_hint : \"array\""), "{tags}");

        // `#[serde(rename)]` decides the documented key.
        let renamed = entry_with(&entries, "\"displayName\"");
        assert!(renamed.contains("required : true"), "{renamed}");

        // A raw identifier is documented without its `r#`.
        let raw = entry_with(&entries, "\"type\"");
        assert!(
            raw.contains("json_key : :: core :: option :: Option :: Some (\"type\")"),
            "{raw}"
        );

        // A composite type is a JSON object.
        let composite = entry_with(&entries, "\"address\"");
        assert!(composite.contains("type_hint : \"object\""), "{composite}");
    }

    #[test]
    fn unmarked_fields_advertise_the_json_key_the_route_method_needs() {
        let entries = param_entries(r#"struct Req { name: String, tags: Vec<String> }"#);
        assert_eq!(entries.len(), 2, "{entries:?}");

        let name = entry_with(&entries, "\"name\"");
        // The route method decides between body and query, so the source stays
        // empty —
        assert!(name.contains("source : \"\""), "{name}");
        // — but the JSON key is there for the write-method case.
        assert!(
            name.contains("json_key : :: core :: option :: Option :: Some (\"name\")"),
            "{name}"
        );

        let tags = entry_with(&entries, "\"tags\"");
        assert!(tags.contains("type_hint : \"array\""), "{tags}");
        assert!(tags.contains("required : false"), "{tags}");
    }

    #[test]
    fn rename_all_reaches_the_documented_json_key() {
        let entries = param_entries(
            r#"#[serde(rename_all = "camelCase")]
               struct Req { #[frombody] display_name: String }"#,
        );
        let entry = entry_with(&entries, "\"displayName\"");
        assert!(
            entry.contains("json_key : :: core :: option :: Option :: Some (\"displayName\")"),
            "{entry}"
        );
    }

    #[test]
    fn flattened_body_fields_are_opaque_body_markers() {
        let entries = param_entries(
            r#"struct Req {
                #[serde(flatten)] paging: Paging,
                key: String,
            }"#,
        );
        let paging = entry_with(&entries, "\"paging\"");
        assert!(paging.contains("source : \"body\""), "{paging}");
        assert!(paging.contains("type_hint : \"object\""), "{paging}");
        // No single JSON key: the inner properties are spread into the object.
        assert!(
            paging.contains("json_key : :: core :: option :: Option :: None"),
            "{paging}"
        );
        // A non-optional flattened field is a required body field.
        assert!(paging.contains("required : true"), "{paging}");
    }

    #[test]
    fn form_fields_have_no_json_key() {
        let entries = param_entries(r#"struct Req { avatar: FormFile, title: String }"#);
        let title = entry_with(&entries, "\"title\"");
        assert!(title.contains("source : \"form\""), "{title}");
        assert!(
            title.contains("json_key : :: core :: option :: Option :: None"),
            "{title}"
        );
    }

    #[test]
    fn validation_rules_generate_post_bind_checks() {
        let generated = code(
            r#"struct Req {
                #[validate(length(min = 3, max = 8))]
                name: String,
                #[validate(email)]
                email: String,
                #[validate(range(min = 18, max = 120))]
                age: u8,
                #[validate(range(min = -1, max = 5.5))]
                score: f32,
                #[validate(custom = "validate_code")]
                code: String,
            }"#,
        );

        assert!(generated.contains("char_len"), "{generated}");
        assert!(generated.contains("email_is_valid"), "{generated}");
        assert!(generated.contains("validation"), "{generated}");
        assert!(generated.contains("validate_code"), "{generated}");
        // Length compares against `usize` (char count / collection len); range
        // literals are cast to the field type so a float field accepts `-1`.
        assert!(
            generated.contains("3u64 as usize") || generated.contains("3 u64 as usize"),
            "{generated}"
        );
        assert!(generated.contains("as f32"), "{generated}");
    }

    #[test]
    fn negative_bounds_are_rejected_for_unsigned_fields() {
        let input: DeriveInput =
            syn::parse_str(r#"struct Req { #[validate(range(min = -1))] age: u8 }"#)
                .expect("parse");
        let error = expand(&input).expect_err("unsigned range bound must be rejected");
        assert!(error.to_string().contains("non-negative"), "{error}");
    }

    #[test]
    fn validation_rules_are_reflected_in_param_meta() {
        let entries = param_entries(
            r#"struct Req {
                #[frombody] #[validate(length(min = 3, max = 8))]
                name: String,
                #[frombody] #[validate(email)]
                email: String,
                #[frombody] #[validate(range(min = 18, max = 120))]
                age: u8,
            }"#,
        );

        let name = entry_with(&entries, "\"name\"");
        assert!(name.contains("ParamConstraint :: MinLength"), "{name}");
        assert!(name.contains("ParamConstraint :: MaxLength"), "{name}");

        let email = entry_with(&entries, "\"email\"");
        assert!(email.contains("ParamConstraint :: Format"), "{email}");
        assert!(email.contains("\"email\""), "{email}");

        let age = entry_with(&entries, "\"age\"");
        assert!(age.contains("ParamConstraint :: Minimum"), "{age}");
        assert!(age.contains("ParamConstraint :: Maximum"), "{age}");

        // A field without rules advertises no constraints.
        let entries = param_entries(r#"struct Req { #[frombody] plain: String }"#);
        let plain = entry_with(&entries, "\"plain\"");
        assert!(plain.contains("constraints : & []"), "{plain}");
    }

    #[test]
    fn a_bare_rule_name_is_the_same_declaration_as_validate() {
        // The alias must be a *synonym*: same parser, same generated checks.
        let alias = code(r#"struct Req { #[email] email: String }"#);
        let nested = code(r#"struct Req { #[validate(email)] email: String }"#);
        assert_eq!(
            alias, nested,
            "the alias must not be a second implementation"
        );

        let alias = code(r#"struct Req { #[length(min = 2, max = 4)] name: String }"#);
        let nested = code(r#"struct Req { #[validate(length(min = 2, max = 4))] name: String }"#);
        assert_eq!(alias, nested);
    }

    #[test]
    fn several_rules_fit_in_one_attribute() {
        let generated = code(
            r#"struct Req {
                #[validate(email, length(min = 3, max = 64))]
                email: String,
            }"#,
        );
        assert!(generated.contains("email_is_valid"), "{generated}");
        assert!(generated.contains("char_len"), "{generated}");
    }

    #[test]
    fn every_new_rule_reaches_the_generated_checks() {
        let generated = code(
            r#"struct Req {
                #[required] name: Option<String>,
                #[multiple_of = 5] count: u32,
                #[url] site: String,
                #[uuid] id: String,
                #[phone] mobile: String,
                #[id_card] card: String,
                #[pattern = "^[a-z]+$"] slug: String,
                #[one_of("draft", "published")] state: String,
                #[starts_with = "ord_"] code: String,
                #[ends_with = ".pdf"] file: String,
                #[contains = "@"] handle: String,
                #[each(length(min = 1, max = 8))] tags: Vec<String>,
                #[validate(eq_field = "code")] confirm: String,
            }"#,
        );
        for helper in [
            "url_is_valid",
            "uuid_is_valid",
            "phone_is_valid",
            "id_card_is_valid",
            "Pattern :: new",
            "is_match",
            "starts_with",
            "ends_with",
            "contains",
            "must not be empty",
            "__index",
            "__left",
        ] {
            assert!(
                generated.contains(helper),
                "missing `{helper}` in {generated}"
            );
        }
        assert!(generated.contains("multiple of"), "{generated}");
        assert!(generated.contains("must be one of"), "{generated}");
        assert!(generated.contains("is required"), "{generated}");
    }

    #[test]
    fn the_new_rules_are_reflected_in_param_meta() {
        let entries = param_entries(
            r#"struct Req {
                #[frombody] #[multiple_of = 5] count: u32,
                #[frombody] #[pattern = "^[a-z]+$"] slug: String,
                #[frombody] #[one_of("a", "b")] state: String,
                #[frombody] #[starts_with = "x."] code: String,
                #[frombody] #[each(length(min = 1, max = 8))] tags: Vec<String>,
                #[frombody] #[required] name: Option<String>,
            }"#,
        );
        assert!(
            entry_with(&entries, "\"count\"").contains("ParamConstraint :: MultipleOf"),
            "{}",
            entry_with(&entries, "\"count\"")
        );
        let slug = entry_with(&entries, "\"slug\"");
        assert!(slug.contains("ParamConstraint :: Pattern"), "{slug}");
        assert!(slug.contains("\"^[a-z]+$\""), "{slug}");
        let state = entry_with(&entries, "\"state\"");
        assert!(state.contains("ParamConstraint :: Enum"), "{state}");
        let code = entry_with(&entries, "\"code\"");
        assert!(code.contains("Pattern"), "{code}");
        assert!(code.contains("\"^x\\\\.\""), "{code}");
        let tags = entry_with(&entries, "\"tags\"");
        assert!(tags.contains("ParamConstraint :: Items"), "{tags}");
        // `required` on an `Option<T>` becomes a required parameter.
        assert!(
            entry_with(&entries, "\"name\"").contains("required : true"),
            "{}",
            entry_with(&entries, "\"name\"")
        );
    }

    #[test]
    fn new_rules_are_checked_against_the_field_shape() {
        assert!(err(r#"struct Req { #[required] count: u32 }"#).contains("collection field"));
        assert!(err(r#"struct Req { #[email] count: u32 }"#).contains("String"));
        assert!(
            err(r#"struct Req { #[each(range(min = 1))] tags: Vec<String> }"#).contains("numeric")
        );
        assert!(err(r#"struct Req { #[each(length(min = 1))] count: u32 }"#).contains("collection"));
        assert!(
            err(r#"struct Req { #[validate(each(required))] tags: Vec<String> }"#)
                .contains("value rules only")
        );
        assert!(err(r#"struct Req { #[pattern = "[a-z"] slug: String }"#)
            .contains("invalid regular expression"));
        // The compile-time check uses the same engine as the request path, so a
        // pattern that would exceed `Regex`' size limit is rejected here instead
        // of panicking on the first request.
        assert!(
            err(r#"struct Req { #[pattern = "a{1000000}"] slug: String }"#).contains("size limit")
        );
        assert!(err(r#"struct Req { #[multiple_of = 0] count: u8 }"#).contains("zero"));
        assert!(err(r#"struct Req { #[url = "x"] site: String }"#).contains("takes no arguments"));
    }

    #[test]
    fn cross_field_rules_are_checked_at_compile_time() {
        assert!(
            err(r#"struct Req { #[validate(eq_field = "missing")] a: String, b: String }"#)
                .contains("not a field")
        );
        assert!(err(r#"struct Req { #[validate(eq_field = "a")] a: String }"#).contains("itself"));
        assert!(
            err(r#"struct Req { #[validate(eq_field = "b")] a: String, b: u32 }"#)
                .contains("same type")
        );
        assert!(
            err(r#"struct Req { #[validate(lt_field = "b")] a: String, b: Vec<String> }"#)
                .contains("collections")
        );
        assert!(err(
            r#"struct Req { #[validate(eq_field = "b")] a: Vec<String>, b: Vec<String> }"#
        )
        .contains("collections"));
    }

    #[test]
    fn a_message_override_replaces_the_generated_default() {
        // Literal override, alias form.
        let generated =
            code(r#"struct Req { #[email(message = "邮箱格式不正确")] email: String }"#);
        assert!(generated.contains("邮箱格式不正确"), "{generated}");
        assert!(
            !generated.contains("must be a valid email address"),
            "{generated}"
        );

        // Literal override after a list-level rule.
        let generated =
            code(r#"struct Req { #[validate(pattern = "^x$", message = "nope")] slug: String }"#);
        assert!(generated.contains("nope"), "{generated}");

        // Resource key: resolved through the binder, default kept as fallback.
        let generated = code(
            r#"struct Req { #[length(min = 3, message_key = "validation.username")] name: String }"#,
        );
        assert!(generated.contains("localize"), "{generated}");
        assert!(generated.contains("validation.username"), "{generated}");
        assert!(generated.contains("at least 3"), "{generated}");

        // `one_of` accepts the override after its value list.
        let generated =
            code(r#"struct Req { #[one_of("a", "b", message = "pick one")] state: String }"#);
        assert!(generated.contains("pick one"), "{generated}");
    }

    #[test]
    fn message_misuse_is_a_compile_error() {
        assert!(
            err(r#"struct Req { #[length(min = 1, message = "")] name: String }"#)
                .contains("must not be empty")
        );
        assert!(err(
            r#"struct Req { #[validate(email, message = "x", message_key = "y")] a: String }"#
        )
        .contains("one `message`"));
        assert!(
            err(r#"struct Req { #[validate(message = "x", email)] a: String }"#)
                .contains("must follow the rule")
        );
        assert!(
            err(r#"struct Req { #[validate(nested, message = "x")] a: String }"#)
                .contains("`nested` applies")
        );
    }

    #[test]
    fn nested_validation_is_generated_and_shape_checked() {
        let generated = code(r#"struct Req { #[frombody] #[validate(nested)] address: Address }"#);
        assert!(generated.contains("validate_nested"), "{generated}");
        assert!(generated.contains("fn validate_bound"), "{generated}");

        // The bare alias is the same rule.
        let aliased = code(r#"struct Req { #[frombody] #[nested] address: Address }"#);
        assert!(aliased.contains("validate_nested"), "{aliased}");

        // A scalar cannot be `nested`.
        assert!(err(r#"struct Req { #[validate(nested)] name: String }"#).contains("request model"));
        assert!(
            err(r#"struct Req { #[validate(nested)] tags: Vec<String> }"#)
                .contains("request model")
        );
    }

    #[test]
    fn validate_bound_repeats_the_same_rules_against_self() {
        let generated = code(
            r#"struct Req {
                #[email] email: String,
                #[validate(eq_field = "email")] confirm: String,
            }"#,
        );
        let bound = generated
            .split("fn validate_bound")
            .nth(1)
            .expect("validate_bound generated");
        assert!(bound.contains("email_is_valid"), "{bound}");
        assert!(bound.contains("self . confirm"), "{bound}");
        assert!(bound.contains("self . email"), "{bound}");
    }
}
