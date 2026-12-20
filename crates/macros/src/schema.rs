//! `#[derive(WebxSchema)]` — describe a response DTO's JSON shape for OpenAPI.
//!
//! The derive implements [`webx_core::schema::WebxSchema`] for the type and,
//! for non-generic types, registers a [`webx_core::schema::SchemaEntry`] so
//! the OpenAPI generator can emit a real `components.schemas` entry. Fields
//! are described through the trait itself (`<FieldTy as WebxSchema>::node()`),
//! so the macro contains no type-name table: the mapping from Rust types to
//! schema nodes lives once, in `webx-core`.
//!
//! Supported shapes:
//!
//! * structs with named fields (serde `rename`, `rename_all`, `skip`,
//!   `skip_serializing`, `skip_serializing_if`, `flatten`; doc comments become
//!   descriptions);
//! * single-field tuple structs and `#[serde(transparent)]` structs;
//! * unit enums (string enum; serde `rename`, `rename_all`, `skip`,
//!   `skip_serializing` on variants);
//! * generic DTOs: parameters get a `WebxSchema` bound and the type is inlined
//!   at each use site (Rust cannot register a component per monomorphization).
//!
//! Unsupported wire shapes (data-carrying enums, tagged enums, multi-field
//! tuples, borrowed lifetimes) are rejected with a compile error rather than
//! documented incorrectly.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    parenthesized, parse_macro_input, Attribute, Data, DeriveInput, Expr, Fields, GenericParam,
    Lit, LitStr, Meta, Token, Type,
};

/// Entry point for `#[derive(WebxSchema)]`.
pub fn derive_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

// ---------------------------------------------------------------------------
// Serde `rename_all` rules (serialize side)
// ---------------------------------------------------------------------------

/// The `#[serde(rename_all = "...")]` rules, implemented with serde's own
/// algorithm so documented JSON keys match what `serde` actually writes.
///
/// Fields and variants follow different rules in serde (fields are expected to
/// be `snake_case`, variants `PascalCase`), hence the two `apply_to_*` methods.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RenameAll {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameAll {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "lowercase" => RenameAll::Lower,
            "UPPERCASE" => RenameAll::Upper,
            "PascalCase" => RenameAll::Pascal,
            "camelCase" => RenameAll::Camel,
            "snake_case" => RenameAll::Snake,
            "SCREAMING_SNAKE_CASE" => RenameAll::ScreamingSnake,
            "kebab-case" => RenameAll::Kebab,
            "SCREAMING-KEBAB-CASE" => RenameAll::ScreamingKebab,
            _ => return None,
        })
    }

    /// Apply the rule to a struct field name, exactly as serde does.
    fn apply_to_field(self, field: &str) -> String {
        match self {
            RenameAll::Lower | RenameAll::Snake => field.to_string(),
            RenameAll::Upper => field.to_ascii_uppercase(),
            RenameAll::Pascal => pascal_case(field),
            RenameAll::Camel => {
                let pascal = pascal_case(field);
                let mut chars = pascal.chars();
                match chars.next() {
                    Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                    None => pascal,
                }
            }
            RenameAll::ScreamingSnake => field.to_ascii_uppercase(),
            RenameAll::Kebab => field.replace('_', "-"),
            RenameAll::ScreamingKebab => field.to_ascii_uppercase().replace('_', "-"),
        }
    }

    /// Apply the rule to an enum variant name, exactly as serde does.
    fn apply_to_variant(self, variant: &str) -> String {
        match self {
            RenameAll::Pascal => variant.to_string(),
            RenameAll::Lower => variant.to_ascii_lowercase(),
            RenameAll::Upper => variant.to_ascii_uppercase(),
            RenameAll::Camel => {
                let mut chars = variant.chars();
                match chars.next() {
                    Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                    None => String::new(),
                }
            }
            RenameAll::Snake => snake_case(variant),
            RenameAll::ScreamingSnake => snake_case(variant).to_ascii_uppercase(),
            RenameAll::Kebab => snake_case(variant).replace('_', "-"),
            RenameAll::ScreamingKebab => snake_case(variant).to_ascii_uppercase().replace('_', "-"),
        }
    }
}

/// `first_name` → `FirstName`; one leading underscore is dropped (`_private` →
/// `Private`), matching serde's field rule.
fn pascal_case(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut capitalize = true;
    for ch in field.chars() {
        if ch == '_' {
            capitalize = true;
        } else if capitalize {
            out.push(ch.to_ascii_uppercase());
            capitalize = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// `OnHold` → `on_hold`, matching serde's variant rule.
fn snake_case(variant: &str) -> String {
    let mut out = String::with_capacity(variant.len() + 2);
    for (index, ch) in variant.char_indices() {
        if index > 0 && ch.is_uppercase() {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

// ---------------------------------------------------------------------------
// Attribute parsing
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ContainerAttrs {
    /// Serialize-side `rename_all` rule.
    rename_all: Option<RenameAll>,
    /// `#[webx_schema(name = "...")]` component key override.
    name_override: Option<String>,
    /// Container doc comment.
    description: String,
    /// `#[serde(tag = ..)]` / `content` / `untagged` — unsupported on enums.
    enum_tagging: Option<&'static str>,
    /// `#[serde(transparent)]` — single-field struct serialized as its field.
    transparent: bool,
}

fn container_attrs(attrs: &[Attribute]) -> syn::Result<ContainerAttrs> {
    let mut out = ContainerAttrs {
        description: doc_string(attrs),
        ..ContainerAttrs::default()
    };
    for attr in attrs {
        if attr.path().is_ident("webx_schema") {
            let Meta::List(_) = &attr.meta else {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`#[webx_schema]` needs an option list: `#[webx_schema(name = \"...\")]`",
                ));
            };
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("name") {
                    let lit: LitStr = meta.value()?.parse()?;
                    if lit.value().is_empty() {
                        return Err(syn::Error::new_spanned(
                            &lit,
                            "`#[webx_schema(name = \"...\")]` must not be empty",
                        ));
                    }
                    out.name_override = Some(lit.value());
                    Ok(())
                } else {
                    Err(meta.error("unknown `#[webx_schema]` option; expected `name = \"...\"`"))
                }
            })?;
            continue;
        }
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                if let Some(rule) = parse_rename_all(&meta)? {
                    out.rename_all = Some(rule);
                }
                return Ok(());
            }
            if meta.path.is_ident("transparent") {
                out.transparent = true;
                return Ok(());
            }
            if meta.path.is_ident("tag") || meta.path.is_ident("content") {
                let tagging = if meta.path.is_ident("tag") {
                    "tag"
                } else {
                    "content"
                };
                consume_value(meta)?;
                out.enum_tagging = Some(tagging);
                return Ok(());
            }
            if meta.path.is_ident("untagged") {
                out.enum_tagging = Some("untagged");
                return Ok(());
            }
            consume_value(meta)
        })?;
    }
    Ok(out)
}

/// Parse `rename_all = "..."` or `rename_all(serialize = "...", deserialize = "...")`.
///
/// Only the serialize-side rule matters for a response schema.
fn parse_rename_all(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<Option<RenameAll>> {
    let rule_from = |lit: &LitStr| -> syn::Result<RenameAll> {
        RenameAll::parse(&lit.value()).ok_or_else(|| {
            syn::Error::new_spanned(
                lit,
                "unsupported `rename_all` rule; expected lowercase, UPPERCASE, PascalCase, \
                 camelCase, snake_case, SCREAMING_SNAKE_CASE, kebab-case or SCREAMING-KEBAB-CASE",
            )
        })
    };
    if meta.input.peek(Token![=]) {
        let lit: LitStr = meta.value()?.parse()?;
        return rule_from(&lit).map(Some);
    }
    if meta.input.peek(syn::token::Paren) {
        let mut rule = None;
        meta.parse_nested_meta(|inner| {
            if inner.path.is_ident("serialize") {
                let lit: LitStr = inner.value()?.parse()?;
                rule = Some(rule_from(&lit)?);
                Ok(())
            } else if inner.path.is_ident("deserialize") {
                let _: LitStr = inner.value()?.parse()?;
                Ok(())
            } else {
                Err(inner.error("unknown `rename_all` option; expected serialize / deserialize"))
            }
        })?;
        return Ok(rule);
    }
    Err(meta.error("`rename_all` expects a rule string: `rename_all = \"camelCase\"`"))
}

#[derive(Default)]
struct FieldAttrs {
    rename: Option<String>,
    /// `skip` / `skip_serializing`: never serialized (omitted from the schema).
    skip: bool,
    /// `skip_serializing_if`: may be absent from the serialized object.
    skip_if: bool,
    flatten: bool,
}

fn field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") || meta.path.is_ident("skip_serializing") {
                out.skip = true;
                return Ok(());
            }
            if meta.path.is_ident("skip_serializing_if") {
                consume_value(meta)?;
                out.skip_if = true;
                return Ok(());
            }
            if meta.path.is_ident("flatten") {
                out.flatten = true;
                return Ok(());
            }
            if meta.path.is_ident("rename") {
                if meta.input.peek(Token![=]) {
                    let lit: LitStr = meta.value()?.parse()?;
                    out.rename = Some(lit.value());
                } else if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|inner| {
                        let lit: LitStr = inner.value()?.parse()?;
                        if inner.path.is_ident("serialize") {
                            out.rename = Some(lit.value());
                        }
                        Ok(())
                    })?;
                }
                return Ok(());
            }
            consume_value(meta)
        })?;
    }
    Ok(out)
}

/// Consume an attribute argument we do not interpret (`= expr` or `(args)`).
fn consume_value(meta: syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    if meta.input.peek(Token![=]) {
        let _: Expr = meta.value()?.parse()?;
    } else if meta.input.peek(syn::token::Paren) {
        let content;
        parenthesized!(content in meta.input);
        let _: TokenStream2 = content.parse()?;
    }
    Ok(())
}

/// Join the `///` doc comment of an item or field into one description string.
fn doc_string(attrs: &[Attribute]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta {
            if let Expr::Lit(el) = &nv.value {
                if let Lit::Str(text) = &el.lit {
                    lines.push(text.value().trim().to_string());
                }
            }
        }
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Expansion
// ---------------------------------------------------------------------------

/// The node of a field's type: `<Ty as WebxSchema>::node()`.
fn value_node(ty: &Type) -> TokenStream2 {
    quote! { <#ty as ::webx::schema::WebxSchema>::node() }
}

fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let ident = &input.ident;
    let generics = &input.generics;
    if generics.lifetimes().next().is_some() {
        return Err(syn::Error::new_spanned(
            generics,
            "WebxSchema requires an owned response DTO; a borrowed lifetime cannot satisfy \
             `WebxSchema: 'static`. Store an owned value (String, Vec, ...) instead",
        ));
    }

    let container = container_attrs(&input.attrs)?;
    let definition = match &input.data {
        Data::Struct(data) => struct_definition(ident, &data.fields, &container)?,
        Data::Enum(data) => enum_definition(ident, data, &container)?,
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                ident,
                "WebxSchema cannot be derived for unions",
            ))
        }
    };
    let definition = if container.description.is_empty() {
        definition
    } else {
        let description = LitStr::new(&container.description, ident.span());
        quote! { ::webx::schema::described(#description, #definition) }
    };

    let component_name = container
        .name_override
        .unwrap_or_else(|| ident.to_string().trim_start_matches("r#").to_string());
    let name_lit = LitStr::new(&component_name, ident.span());
    let is_generic = !generics.params.is_empty();
    // A generic DTO has no single component key (one per monomorphization is
    // not registrable), so it is inlined at every use site instead.
    let schema_name = if is_generic {
        quote! { ::core::option::Option::None }
    } else {
        quote! { ::core::option::Option::Some(#name_lit) }
    };

    let mut bounded = generics.clone();
    for param in &mut bounded.params {
        if let GenericParam::Type(param) = param {
            param
                .bounds
                .push(syn::parse_quote!(::webx::schema::WebxSchema));
        }
    }
    let (impl_generics, ty_generics, where_clause) = bounded.split_for_impl();

    let trait_impl = quote! {
        impl #impl_generics ::webx::schema::WebxSchema for #ident #ty_generics #where_clause {
            fn schema_name() -> ::core::option::Option<&'static str> {
                #schema_name
            }

            fn definition() -> ::webx::schema::SchemaNode {
                #definition
            }
        }
    };

    let registration = if is_generic {
        TokenStream2::new()
    } else {
        quote! {
            ::webx::inventory::submit! {
                ::webx::schema::SchemaEntry {
                    type_id: ::std::any::TypeId::of::<#ident>(),
                    name: #name_lit,
                    type_name: ::core::concat!(
                        ::core::module_path!(),
                        "::",
                        ::core::stringify!(#ident)
                    ),
                    schema: <#ident as ::webx::schema::WebxSchema>::definition,
                }
            }
        }
    };

    Ok(quote! {
        #trait_impl
        #registration
    })
}

fn struct_definition(
    ident: &syn::Ident,
    fields: &Fields,
    container: &ContainerAttrs,
) -> syn::Result<TokenStream2> {
    match fields {
        Fields::Named(named) => {
            if container.transparent {
                let mut fields = named.named.iter();
                let (Some(field), None) = (fields.next(), fields.next()) else {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "`#[serde(transparent)]` requires exactly one field",
                    ));
                };
                return Ok(value_node(&field.ty));
            }
            named_fields_node(named, container)
        }
        Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => {
            Ok(value_node(&unnamed.unnamed[0].ty))
        }
        Fields::Unnamed(_) => Err(syn::Error::new_spanned(
            ident,
            "WebxSchema supports single-field tuple structs (transparent newtypes) only; \
             a multi-field tuple serializes positionally and has no property names",
        )),
        Fields::Unit => Ok(quote! { ::webx::schema::object(::std::vec::Vec::new()) }),
    }
}

fn named_fields_node(
    fields: &syn::FieldsNamed,
    container: &ContainerAttrs,
) -> syn::Result<TokenStream2> {
    let mut own_fields = Vec::new();
    let mut flattened = Vec::new();

    for field in &fields.named {
        let Some(ident) = &field.ident else {
            continue;
        };
        let attrs = field_attrs(&field.attrs)?;
        if attrs.skip {
            continue;
        }
        let node = value_node(&field.ty);
        if attrs.flatten {
            flattened.push(node);
            continue;
        }
        let raw_name = ident.to_string().trim_start_matches("r#").to_string();
        let json_name = attrs.rename.unwrap_or_else(|| {
            container
                .rename_all
                .map(|rule| rule.apply_to_field(&raw_name))
                .unwrap_or(raw_name)
        });
        // Serialization semantics: every non-skipped field is written unless
        // `skip_serializing_if` can drop it. `Option<T>` without that attribute
        // writes `null`, so it is required *and* nullable.
        let required = !attrs.skip_if;
        let description = doc_string(&field.attrs);
        let name_lit = LitStr::new(&json_name, ident.span());
        let description_lit = LitStr::new(&description, ident.span());
        own_fields.push(quote! {
            ::webx::schema::field(#name_lit, #node, #required, #description_lit)
        });
    }

    if flattened.is_empty() {
        Ok(quote! {
            ::webx::schema::object(::std::vec![#(#own_fields),*])
        })
    } else {
        Ok(quote! {
            ::webx::schema::object_with_flatten(
                ::std::vec![#(#own_fields),*],
                ::std::vec![#(#flattened),*],
            )
        })
    }
}

fn enum_definition(
    ident: &syn::Ident,
    data: &syn::DataEnum,
    container: &ContainerAttrs,
) -> syn::Result<TokenStream2> {
    if let Some(tagging) = container.enum_tagging {
        return Err(syn::Error::new_spanned(
            ident,
            format!(
                "WebxSchema supports externally tagged unit enums only; `#[serde({tagging} ..)]` \
                 changes the JSON shape and is not described"
            ),
        ));
    }

    let mut values = Vec::new();
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                variant,
                "WebxSchema supports unit enums only; a variant carrying data would need an \
                 explicit schema",
            ));
        }
        let attrs = field_attrs(&variant.attrs)?;
        if attrs.skip {
            continue;
        }
        let raw_name = variant
            .ident
            .to_string()
            .trim_start_matches("r#")
            .to_string();
        let json_name = attrs.rename.unwrap_or_else(|| {
            container
                .rename_all
                .map(|rule| rule.apply_to_variant(&raw_name))
                .unwrap_or(raw_name)
        });
        values.push(LitStr::new(&json_name, variant.ident.span()));
    }

    Ok(quote! {
        ::webx::schema::string_enum(&[#(#values),*])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::DeriveInput;

    fn code(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).expect("parse");
        expand(&input).expect("expand").to_string()
    }

    fn error(source: &str) -> String {
        let input: DeriveInput = syn::parse_str(source).expect("parse");
        expand(&input)
            .expect_err("expected a compile error")
            .to_string()
    }

    #[test]
    fn struct_fields_delegate_to_the_trait_and_register_a_component() {
        let generated = code(
            r#"
            /// A blog post.
            struct PostView {
                /// Primary key.
                id: u64,
                title: String,
                author: Option<UserView>,
                tags: Vec<String>,
                #[serde(rename = "createdAt")]
                created_at: String,
                #[serde(skip_serializing_if = "Option::is_none")]
                deleted_at: Option<String>,
                #[serde(skip)]
                internal: bool,
            }
            "#,
        );
        assert!(
            generated.contains("impl :: webx :: schema :: WebxSchema for PostView"),
            "{generated}"
        );
        assert!(
            generated.contains(":: core :: option :: Option :: Some (\"PostView\")"),
            "{generated}"
        );
        assert!(
            generated.contains(
                "schema :: field (\"id\" , < u64 as :: webx :: schema :: WebxSchema > :: node () , true , \"Primary key.\")"
            ),
            "{generated}"
        );
        assert!(
            generated.contains(
                "schema :: field (\"author\" , < Option < UserView > as :: webx :: schema :: WebxSchema > :: node () , true , \"\")"
            ),
            "{generated}"
        );
        assert!(generated.contains("\"createdAt\""), "{generated}");
        assert!(
            generated.contains(
                "schema :: field (\"deleted_at\" , < Option < String > as :: webx :: schema :: WebxSchema > :: node () , false , \"\")"
            ),
            "{generated}"
        );
        assert!(!generated.contains("internal"), "{generated}");
        assert!(
            generated
                .contains("schema :: described (\"A blog post.\" , :: webx :: schema :: object"),
            "{generated}"
        );
        assert!(
            generated.contains(":: webx :: inventory :: submit !"),
            "{generated}"
        );
        assert!(
            generated
                .contains("schema : < PostView as :: webx :: schema :: WebxSchema > :: definition"),
            "{generated}"
        );
    }

    #[test]
    fn rename_all_applies_serde_field_rules() {
        let generated = code(
            r#"
            #[serde(rename_all = "camelCase")]
            struct Profile { display_name: String, #[serde(rename = "e-mail")] email: String }
            "#,
        );
        assert!(generated.contains("\"displayName\""), "{generated}");
        assert!(generated.contains("\"e-mail\""), "{generated}");

        let upper = code(
            r#"
            #[serde(rename_all = "UPPERCASE")]
            struct Flags { feature_enabled: bool }
            "#,
        );
        assert!(upper.contains("\"FEATURE_ENABLED\""), "{upper}");
    }

    #[test]
    fn flatten_fields_are_merged_through_all_of() {
        let generated = code(
            r#"
            struct Envelope { id: String, #[serde(flatten)] meta: AuditMeta }
            "#,
        );
        assert!(generated.contains("object_with_flatten"), "{generated}");
        assert!(
            generated.contains("< AuditMeta as :: webx :: schema :: WebxSchema > :: node ()"),
            "{generated}"
        );
    }

    #[test]
    fn unit_enums_become_string_enums_with_serde_variant_rules() {
        let generated = code(
            r#"
            #[serde(rename_all = "snake_case")]
            enum Status { Active, OnHold, #[serde(rename = "gone")] Removed, #[serde(skip)] Internal }
            "#,
        );
        assert!(generated.contains("string_enum"), "{generated}");
        assert!(generated.contains("\"active\""), "{generated}");
        assert!(generated.contains("\"on_hold\""), "{generated}");
        assert!(generated.contains("\"gone\""), "{generated}");
        assert!(!generated.contains("internal"), "{generated}");
    }

    #[test]
    fn newtypes_and_transparent_structs_reuse_the_inner_node() {
        let newtype = code(r#"struct TenantId(String);"#);
        assert!(
            newtype.contains(
                "fn definition () -> :: webx :: schema :: SchemaNode { < String as :: webx :: schema :: WebxSchema > :: node () }"
            ),
            "{newtype}"
        );

        let transparent = code(r#"#[serde(transparent)] struct TenantId { raw: String }"#);
        assert!(
            transparent.contains(
                "fn definition () -> :: webx :: schema :: SchemaNode { < String as :: webx :: schema :: WebxSchema > :: node () }"
            ),
            "{transparent}"
        );
    }

    #[test]
    fn generic_dtos_get_a_webxserde_bound_and_inline_instead_of_registering() {
        let generated = code(r#"struct Page<T> { items: Vec<T> , total: u64 }"#);
        assert!(
            generated.contains(
                "impl < T : :: webx :: schema :: WebxSchema > :: webx :: schema :: WebxSchema for Page < T >"
            ),
            "{generated}"
        );
        assert!(
            generated.contains("fn schema_name () -> :: core :: option :: Option < & 'static str > { :: core :: option :: Option :: None }"),
            "{generated}"
        );
        assert!(
            !generated.contains("inventory :: submit"),
            "generic DTOs must not submit a SchemaEntry: {generated}"
        );
        assert!(
            generated.contains("< Vec < T > as :: webx :: schema :: WebxSchema > :: node ()"),
            "{generated}"
        );
    }

    #[test]
    fn schema_name_override_wins() {
        let generated = code(r#"#[webx_schema(name = "UserView")] struct UserDto { id: String }"#);
        assert!(generated.contains("\"UserView\""), "{generated}");
    }

    #[test]
    fn borrowed_lifetimes_are_rejected() {
        let message = error(r#"struct View<'a> { name: &'a str }"#);
        assert!(message.contains("owned response DTO"), "{message}");
    }

    #[test]
    fn data_carrying_enums_are_rejected() {
        let message = error(r#"enum Shape { Point, Circle(f64) }"#);
        assert!(message.contains("unit enums only"), "{message}");
    }

    #[test]
    fn tagged_enums_are_rejected() {
        let message = error(r#"#[serde(tag = "kind")] enum Kind { A, B }"#);
        assert!(
            message.contains("externally tagged unit enums only"),
            "{message}"
        );
    }

    #[test]
    fn multi_field_tuple_structs_are_rejected() {
        let message = error(r#"struct Pair(String, String);"#);
        assert!(message.contains("single-field tuple structs"), "{message}");
    }
}
