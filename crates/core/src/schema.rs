//! JSON-shape metadata for OpenAPI component schemas.
//!
//! OpenAPI generation runs without runtime reflection. A DTO describes its
//! wire shape through [`WebxSchema`], usually via `#[derive(WebxSchema)]`:
//!
//! * `WebxSchema::definition` returns the type's structural [`SchemaNode`]
//!   (scalars, arrays, maps, objects, string enums).
//! * `WebxSchema::node` — the method fields and responses use — returns a
//!   named [`SchemaNode::Ref`] for component types and the inline definition
//!   for structural types (primitives, containers, generic DTOs). Nested DTOs
//!   therefore never recurse; the generator resolves them through
//!   [`SchemaEntry`] and breaks cycles by component key.
//! * Containers (`Option<T>`, `Vec<T>`, `HashMap<K, V>`, `Box<T>`, the
//!   rust-core envelopes `PagedResult<T>` / `OperationResult<T>` /
//!   `CursorPage<T>`) forward their element's [`WebxSchema::node`], so a
//!   container's bound mirrors serde: the element type must also derive
//!   `WebxSchema`. [`schema_node_of!`](crate::schema_node_of) resolves a route's declared response
//!   type at its call site, falling back to a named reference when the type
//!   has not opted in.
//!
//! Nothing here runs on the request path; metadata is only read when an
//! OpenAPI document is generated.

use std::any::{type_name, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::sync::Arc;

/// The JSON scalar type of a [`SchemaNode::Scalar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarType {
    /// JSON string (`"type": "string"`).
    String,
    /// JSON integer (`"type": "integer"`).
    Integer,
    /// JSON number (`"type": "number"`).
    Number,
    /// JSON boolean (`"type": "boolean"`).
    Boolean,
}

impl ScalarType {
    /// The OpenAPI `type` keyword for this scalar.
    pub const fn openapi_type(self) -> &'static str {
        match self {
            ScalarType::String => "string",
            ScalarType::Integer => "integer",
            ScalarType::Number => "number",
            ScalarType::Boolean => "boolean",
        }
    }
}

/// The wire shape of a response DTO.
///
/// Implemented by `#[derive(WebxSchema)]` and by the framework's built-in
/// types. A manual implementation only needs [`definition`](WebxSchema::definition);
/// override [`schema_name`](WebxSchema::schema_name) to become a named
/// component (its [`definition`](WebxSchema::definition) is then registered
/// with a [`SchemaEntry`]).
pub trait WebxSchema: 'static {
    /// The canonical component key when this type is referenced from a field
    /// or a response, or `None` when the type is always inlined.
    ///
    /// Derived non-generic DTOs return their type name (or
    /// `#[webx_schema(name = "...")]`); primitives, containers and generic DTOs
    /// return `None`.
    fn schema_name() -> Option<&'static str> {
        None
    }

    /// The structural node of this type (the body of its component schema).
    fn definition() -> SchemaNode;

    /// The node used where this type is referenced (field, container element,
    /// response type).
    fn node() -> SchemaNode {
        match Self::schema_name() {
            Some(name) => SchemaNode::Ref {
                type_id: TypeId::of::<Self>(),
                type_name: type_name::<Self>(),
                hint: name,
            },
            None => Self::definition(),
        }
    }
}

// ---------------------------------------------------------------------------
// Built-in implementations
// ---------------------------------------------------------------------------

macro_rules! scalar_schema {
    ($($ty:ty => $node:expr;)*) => {
        $(
            impl WebxSchema for $ty {
                fn definition() -> SchemaNode {
                    $node
                }
            }
        )*
    };
}

scalar_schema! {
    String => string();
    str => string();
    char => string();
    bool => boolean();
    i8 => integer();
    i16 => integer();
    i128 => integer();
    u8 => integer();
    u16 => integer();
    u128 => integer();
    isize => integer();
    usize => integer();
    i32 => int32();
    u32 => int32();
    i64 => int64();
    u64 => int64();
    f32 => float32();
    f64 => float64();
    () => any();
    serde_json::Value => any();
}

macro_rules! array_schema {
    ($($ty:ident),* $(,)?) => {
        $(
            impl<T: WebxSchema> WebxSchema for $ty<T> {
                fn definition() -> SchemaNode {
                    array(T::node())
                }
            }
        )*
    };
}

array_schema!(Vec, VecDeque, LinkedList, HashSet, BTreeSet);

impl<K: 'static, V: WebxSchema> WebxSchema for HashMap<K, V> {
    fn definition() -> SchemaNode {
        map(V::node())
    }
}

impl<K: 'static, V: WebxSchema> WebxSchema for BTreeMap<K, V> {
    fn definition() -> SchemaNode {
        map(V::node())
    }
}

impl<T: WebxSchema> WebxSchema for Option<T> {
    fn definition() -> SchemaNode {
        nullable(T::node())
    }
}

macro_rules! transparent_schema {
    ($($ty:ident),* $(,)?) => {
        $(
            impl<T: WebxSchema> WebxSchema for $ty<T> {
                fn definition() -> SchemaNode {
                    T::node()
                }
            }
        )*
    };
}

transparent_schema!(Box, Arc);

// rust-core response envelopes. Their shapes mirror `operation.rs`,
// `pagination.rs` and `keyset.rs`; `tests/openapi_schema_test.rs` checks the
// schema against live serde output.

impl<T: WebxSchema> WebxSchema for rust_core::OperationResult<T> {
    fn definition() -> SchemaNode {
        if TypeId::of::<T>() == TypeId::of::<()>() {
            operation_result(None)
        } else {
            operation_result(Some(T::node()))
        }
    }
}

impl<T: WebxSchema> WebxSchema for rust_core::PagedResult<T> {
    fn definition() -> SchemaNode {
        paged_result(T::node())
    }
}

impl<T: WebxSchema> WebxSchema for rust_core::CursorPage<T> {
    fn definition() -> SchemaNode {
        cursor_page(T::node())
    }
}

// ---------------------------------------------------------------------------
// Resolution of types that may or may not implement `WebxSchema`
// ---------------------------------------------------------------------------

/// Support module for [`schema_node_of!`](crate::schema_node_of) — not a public API.
#[doc(hidden)]
pub mod __probe {
    use super::{type_name, SchemaNode, TypeId, WebxSchema};
    use std::marker::PhantomData;

    /// Marker carrying `T` for method-resolution specialization.
    pub struct Probe<T: ?Sized>(pub PhantomData<fn() -> T>);

    impl<T: ?Sized> Copy for Probe<T> {}
    impl<T: ?Sized> Clone for Probe<T> {
        fn clone(&self) -> Self {
            *self
        }
    }

    /// Higher-priority candidate: applies when `T: WebxSchema`.
    pub trait ViaSchema {
        /// See [`schema_node_of!`](crate::schema_node_of).
        fn webx_node(self, hint: &'static str) -> SchemaNode;
    }

    impl<T: WebxSchema> ViaSchema for &Probe<T> {
        fn webx_node(self, _hint: &'static str) -> SchemaNode {
            T::node()
        }
    }

    /// Fallback candidate: a named reference for types without the trait.
    pub trait ViaFallback {
        /// See [`schema_node_of!`](crate::schema_node_of).
        fn webx_node(self, hint: &'static str) -> SchemaNode;
    }

    impl<T: 'static> ViaFallback for Probe<T> {
        fn webx_node(self, hint: &'static str) -> SchemaNode {
            SchemaNode::Ref {
                type_id: TypeId::of::<T>(),
                type_name: type_name::<T>(),
                hint,
            }
        }
    }
}

/// The schema node for a concrete type, resolved at the call site.
///
/// Expands to `T::node()` when `T` implements [`WebxSchema`] (primitives,
/// containers, derived DTOs, the rust-core envelopes) and to a named
/// [`SchemaNode::Ref`] otherwise (a type that has not opted in yet). This is
/// stable autoref specialization: the macro must expand where `T` is concrete,
/// which is why the route macros invoke it directly.
///
/// ```ignore
/// let node = webx_core::schema_node_of!(Vec<UserView>);
/// ```
#[macro_export]
macro_rules! schema_node_of {
    ($ty:ty $(,)?) => {{
        #[allow(unused_imports)]
        use $crate::schema::__probe::{ViaFallback as _, ViaSchema as _};
        let probe = $crate::schema::__probe::Probe::<$ty>(::core::marker::PhantomData);
        (&probe).webx_node(::core::stringify!($ty))
    }};
}

// ---------------------------------------------------------------------------
// Schema node model
// ---------------------------------------------------------------------------

/// One named field of an [`ObjectSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaField {
    /// JSON property name (after serde `rename` / `rename_all`).
    pub name: &'static str,
    /// The shape of the property's value.
    pub schema: SchemaNode,
    /// Whether the property is always present in the serialized object.
    ///
    /// A `#[serde(skip_serializing_if = "..")]` field is not required; an
    /// `Option<T>` without it is required but nullable (serde writes `null`).
    pub required: bool,
    /// Field doc comment, emitted as the property `description` (empty = none).
    pub description: &'static str,
}

/// The shape of a DTO object: its own fields plus any flattened parts.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ObjectSchema {
    /// Declared fields in declaration order.
    pub fields: Vec<SchemaField>,
    /// `#[serde(flatten)]` fields whose properties merge into this object
    /// (rendered as `allOf`).
    pub flattened: Vec<SchemaNode>,
}

/// The JSON shape of one value.
#[derive(Debug, Clone, PartialEq)]
pub enum SchemaNode {
    /// Any JSON value (no `type` keyword; renders as `{}`).
    Any,
    /// A JSON scalar, optionally with an OpenAPI `format` (e.g. `int64`).
    Scalar {
        /// The JSON scalar type.
        ty: ScalarType,
        /// Optional OpenAPI `format` keyword.
        format: Option<&'static str>,
    },
    /// A closed set of string values (unit enum).
    StringEnum(&'static [&'static str]),
    /// A JSON array; `items` is the element shape.
    Array(Box<SchemaNode>),
    /// A JSON object with arbitrary keys; the value shape is `values`.
    Map(Box<SchemaNode>),
    /// A nullable value (OpenAPI 3.0 `nullable: true`).
    Nullable(Box<SchemaNode>),
    /// An object schema with a doc description attached.
    Described {
        /// Container doc comment.
        description: &'static str,
        /// The described node.
        inner: Box<SchemaNode>,
    },
    /// A DTO object.
    Object(ObjectSchema),
    /// A reference to another type; the generator resolves it through
    /// [`SchemaEntry`] (or emits an explicitly marked placeholder).
    Ref {
        /// Compile-time identity of the referenced type.
        type_id: TypeId,
        /// Fully-qualified Rust type name (`std::any::type_name`), used when
        /// the type has no [`SchemaEntry`] and no spelling hint.
        type_name: &'static str,
        /// Preferred placeholder component name (the type's schema name or
        /// bare type name).
        hint: &'static str,
    },
}

/// One registered DTO schema, collected via `inventory` from
/// `#[derive(WebxSchema)]`.
pub struct SchemaEntry {
    /// Compile-time identity of the DTO type — the authoritative lookup key.
    pub type_id: TypeId,
    /// Canonical component key (the type's bare name, or
    /// `#[webx_schema(name = "..")]`).
    ///
    /// When two distinct types share a name, the generator falls back to the
    /// fully-qualified `type_name` so references never collide.
    pub name: &'static str,
    /// Fully-qualified type name (`concat!(module_path!(), "::", stringify!(Type))`).
    pub type_name: &'static str,
    /// The type's component body — `WebxSchema::definition`, never `node`
    /// (which would be a self-reference).
    pub schema: fn() -> SchemaNode,
}

inventory::collect!(SchemaEntry);

/// The schema node of one route's declared response type.
///
/// Emitted by the route macros next to
/// [`RouteEntry`](crate::route::scan::RouteEntry). Unlike [`SchemaEntry`]
/// (one per component type), this is per response type expression:
/// `Vec<Order>`, `Option<Order>` and `PagedResult<Order>` each resolve to
/// their concrete node through [`schema_node_of!`](crate::schema_node_of), so generic
/// wrappers stay accurate without serde reflection.
pub struct ResponseSchemaEntry {
    /// Compile-time identity of the declared response type
    /// (`RouteEntry::rsp_type_id`).
    pub rsp_type_id: TypeId,
    /// Builds the response schema node.
    pub schema: fn() -> SchemaNode,
}

inventory::collect!(ResponseSchemaEntry);

// ---------------------------------------------------------------------------
// Constructors (used by generated code and hand-written implementations)
// ---------------------------------------------------------------------------

/// Any JSON value (`{}`).
pub fn any() -> SchemaNode {
    SchemaNode::Any
}

/// A JSON string.
pub fn string() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::String,
        format: None,
    }
}

/// A JSON string with an OpenAPI `format` (e.g. `uuid`, `date-time`).
pub fn string_format(format: &'static str) -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::String,
        format: Some(format),
    }
}

/// A JSON integer without a fixed width format.
pub fn integer() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Integer,
        format: None,
    }
}

/// A 32-bit JSON integer (`format: int32`).
pub fn int32() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Integer,
        format: Some("int32"),
    }
}

/// A 64-bit JSON integer (`format: int64`).
pub fn int64() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Integer,
        format: Some("int64"),
    }
}

/// A JSON number without a fixed width format.
pub fn number() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Number,
        format: None,
    }
}

/// A single-precision JSON number (`format: float`).
pub fn float32() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Number,
        format: Some("float"),
    }
}

/// A double-precision JSON number (`format: double`).
pub fn float64() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Number,
        format: Some("double"),
    }
}

/// A JSON boolean.
pub fn boolean() -> SchemaNode {
    SchemaNode::Scalar {
        ty: ScalarType::Boolean,
        format: None,
    }
}

/// A closed set of string values (unit enum).
pub fn string_enum(values: &'static [&'static str]) -> SchemaNode {
    SchemaNode::StringEnum(values)
}

/// A JSON array of `items`.
pub fn array(items: SchemaNode) -> SchemaNode {
    SchemaNode::Array(Box::new(items))
}

/// A JSON object with arbitrary keys and `values` for each entry.
pub fn map(values: SchemaNode) -> SchemaNode {
    SchemaNode::Map(Box::new(values))
}

/// A nullable value (`nullable: true`).
pub fn nullable(inner: SchemaNode) -> SchemaNode {
    SchemaNode::Nullable(Box::new(inner))
}

/// Attach a doc description to a node (no-op for an empty description).
pub fn described(description: &'static str, inner: SchemaNode) -> SchemaNode {
    if description.is_empty() {
        inner
    } else {
        SchemaNode::Described {
            description,
            inner: Box::new(inner),
        }
    }
}

/// One field of an [`ObjectSchema`].
pub fn field(
    name: &'static str,
    schema: SchemaNode,
    required: bool,
    description: &'static str,
) -> SchemaField {
    SchemaField {
        name,
        schema,
        required,
        description,
    }
}

/// A DTO object with no flattened parts.
pub fn object(fields: Vec<SchemaField>) -> SchemaNode {
    SchemaNode::Object(ObjectSchema {
        fields,
        flattened: Vec::new(),
    })
}

/// A DTO object with `#[serde(flatten)]` parts merged in via `allOf`.
pub fn object_with_flatten(fields: Vec<SchemaField>, flattened: Vec<SchemaNode>) -> SchemaNode {
    SchemaNode::Object(ObjectSchema { fields, flattened })
}

/// The schema of `OperationResult<T>` (`rust-core`).
///
/// `payload` is `None` for the unit form `OperationResult` (no `result`
/// member is serialized); `Some(node)` adds an optional `result` property.
pub fn operation_result(payload: Option<SchemaNode>) -> SchemaNode {
    let mut fields = vec![
        field("success", boolean(), true, ""),
        field("status", int32(), true, ""),
        field("message", string(), true, ""),
    ];
    if let Some(payload) = payload {
        fields.push(field("result", nullable(payload), false, ""));
    }
    object(fields)
}

/// The schema of `PagedResult<T>` (`rust-core`).
pub fn paged_result(item: SchemaNode) -> SchemaNode {
    object(vec![
        field("success", boolean(), true, ""),
        field("status", int32(), true, ""),
        field("message", string(), true, ""),
        field("items", array(item), true, "Rows of this page"),
        field(
            "total",
            int64(),
            true,
            "Total number of rows matching the filter",
        ),
    ])
}

/// The schema of `CursorPage<T>` (`rust-core`).
///
/// `cursor` is omitted when there is no next page, so it is nullable and not
/// required.
pub fn cursor_page(item: SchemaNode) -> SchemaNode {
    object(vec![
        field("items", array(item), true, "Rows of this page"),
        field(
            "cursor",
            nullable(string()),
            false,
            "Cursor for the next page (absent = no more rows)",
        ),
        field("has_more", boolean(), true, "Whether another page exists"),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sample;

    impl WebxSchema for Sample {
        fn schema_name() -> Option<&'static str> {
            Some("Sample")
        }

        fn definition() -> SchemaNode {
            object(vec![field("id", int64(), true, "")])
        }
    }

    #[test]
    fn schema_node_of_dispatches_to_the_trait_when_implemented() {
        let node = schema_node_of!(Sample);
        assert!(
            matches!(node, SchemaNode::Ref { hint: "Sample", .. }),
            "{node:?}"
        );
        let inner = schema_node_of!(Vec<Sample>);
        let SchemaNode::Array(item) = inner else {
            panic!("Vec<T> must be an array node, got {inner:?}");
        };
        assert!(matches!(*item, SchemaNode::Ref { hint: "Sample", .. }));
        let optional = schema_node_of!(Option<i64>);
        assert!(matches!(optional, SchemaNode::Nullable(_)));
    }

    #[test]
    fn schema_node_of_falls_back_for_types_without_the_trait() {
        struct NotDescribed;
        let node = schema_node_of!(NotDescribed);
        let SchemaNode::Ref {
            type_name, hint, ..
        } = node
        else {
            panic!("unregistered types must become references");
        };
        assert!(type_name.ends_with("NotDescribed"));
        assert_eq!(hint, "NotDescribed");
    }

    #[test]
    fn containers_compose_registered_elements() {
        let node = schema_node_of!(Vec<Sample>);
        let SchemaNode::Array(item) = node else {
            panic!("Vec<Sample> must be an array node");
        };
        assert!(matches!(*item, SchemaNode::Ref { hint: "Sample", .. }));

        let page = schema_node_of!(rust_core::PagedResult<Sample>);
        let SchemaNode::Object(object) = page else {
            panic!("PagedResult<T> must be an object node");
        };
        let names: Vec<&str> = object.fields.iter().map(|f| f.name).collect();
        assert_eq!(
            names,
            vec!["success", "status", "message", "items", "total"]
        );
        assert!(matches!(
            &object.fields[3].schema,
            SchemaNode::Array(items) if matches!(**items, SchemaNode::Ref { .. })
        ));
    }

    #[test]
    fn unregistered_container_falls_back_as_a_whole() {
        // Containers require `T: WebxSchema` (serde-style bounds propagate), so
        // an unregistered element makes the whole response an unnamed reference;
        // the generator keeps the legacy placeholder shape for it.
        struct Plain;
        let node = schema_node_of!(Vec<Plain>);
        assert!(matches!(node, SchemaNode::Ref { .. }), "{node:?}");
    }

    #[test]
    fn unit_operation_result_has_no_result_member() {
        let SchemaNode::Object(unit) = rust_core::OperationResult::<()>::definition() else {
            panic!("OperationResult must be an object node");
        };
        assert!(unit.fields.iter().all(|f| f.name != "result"));

        let SchemaNode::Object(with_payload) = rust_core::OperationResult::<i64>::definition()
        else {
            panic!("OperationResult must be an object node");
        };
        let result = with_payload
            .fields
            .iter()
            .find(|f| f.name == "result")
            .expect("result field");
        assert!(!result.required);
        assert!(matches!(result.schema, SchemaNode::Nullable(_)));
    }

    #[test]
    fn scalar_formats_map_to_openapi_keywords() {
        assert_eq!(ScalarType::String.openapi_type(), "string");
        assert_eq!(ScalarType::Integer.openapi_type(), "integer");
        assert_eq!(ScalarType::Number.openapi_type(), "number");
        assert_eq!(ScalarType::Boolean.openapi_type(), "boolean");
        assert_eq!(i64::definition(), int64());
        assert_eq!(f64::definition(), float64());
    }
}
