//! OpenAPI component-schema tests (rust-webx 2.14.0).
//!
//! The fixtures below act like `#[derive(WebxSchema)]` output: they implement
//! `WebxSchema`, submit a `SchemaEntry`, and wire routes through
//! `ResponseSchemaEntry`. The derive itself is exercised end-to-end in
//! `crates/webx/tests/openapi_schema_test.rs`.

use std::any::TypeId;

use serde_json::{json, Value};
use webx_core::localization::{LocalizationOptions, StringLocalizer, TextRef};
use webx_core::route::scan::RouteEntry;
use webx_core::routing::HttpMethod;
use webx_core::schema::{self, ResponseSchemaEntry, SchemaEntry, SchemaNode, WebxSchema};
use webx_openapi::generate_openapi_spec;

// ---------------------------------------------------------------------------
// Fixtures — registered DTOs
// ---------------------------------------------------------------------------

struct OrderStatus;

impl WebxSchema for OrderStatus {
    fn schema_name() -> Option<&'static str> {
        Some("OrderStatus")
    }

    fn definition() -> SchemaNode {
        schema::string_enum(&["pending", "paid"])
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<OrderStatus>(),
        name: "OrderStatus",
        type_name: "schema_test::OrderStatus",
        schema: <OrderStatus as WebxSchema>::definition,
    }
}

struct LineItem;

impl WebxSchema for LineItem {
    fn schema_name() -> Option<&'static str> {
        Some("LineItem")
    }

    fn definition() -> SchemaNode {
        schema::described(
            "One order line.",
            schema::object(vec![
                schema::field(
                    "sku",
                    <String as WebxSchema>::node(),
                    true,
                    "Stock keeping unit",
                ),
                schema::field("quantity", <u32 as WebxSchema>::node(), true, ""),
            ]),
        )
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<LineItem>(),
        name: "LineItem",
        type_name: "schema_test::LineItem",
        schema: <LineItem as WebxSchema>::definition,
    }
}

struct OrderView;

impl WebxSchema for OrderView {
    fn schema_name() -> Option<&'static str> {
        Some("OrderView")
    }

    fn definition() -> SchemaNode {
        schema::described(
            "One order view.",
            schema::object(vec![
                schema::field("id", <u64 as WebxSchema>::node(), true, "Order id"),
                schema::field("status", <OrderStatus as WebxSchema>::node(), true, ""),
                schema::field("items", <Vec<LineItem> as WebxSchema>::node(), true, ""),
                // `skip_serializing_if = "Option::is_none"`: optional + nullable.
                schema::field("note", <Option<String> as WebxSchema>::node(), false, ""),
                // Plain `Option<T>`: serde writes `null`, so required + nullable.
                schema::field("coupon", <Option<String> as WebxSchema>::node(), true, ""),
                schema::field(
                    "primary_item",
                    <Option<LineItem> as WebxSchema>::node(),
                    true,
                    "Main line",
                ),
            ]),
        )
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<OrderView>(),
        name: "OrderView",
        type_name: "schema_test::OrderView",
        schema: <OrderView as WebxSchema>::definition,
    }
}

struct AuditMeta;

impl WebxSchema for AuditMeta {
    fn schema_name() -> Option<&'static str> {
        Some("AuditMeta")
    }

    fn definition() -> SchemaNode {
        schema::object(vec![schema::field(
            "created_at",
            <i64 as WebxSchema>::node(),
            true,
            "",
        )])
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<AuditMeta>(),
        name: "AuditMeta",
        type_name: "schema_test::AuditMeta",
        schema: <AuditMeta as WebxSchema>::definition,
    }
}

struct Audited;

impl WebxSchema for Audited {
    fn schema_name() -> Option<&'static str> {
        Some("Audited")
    }

    fn definition() -> SchemaNode {
        schema::object_with_flatten(
            vec![schema::field("id", <u64 as WebxSchema>::node(), true, "")],
            vec![<AuditMeta as WebxSchema>::node()],
        )
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<Audited>(),
        name: "Audited",
        type_name: "schema_test::Audited",
        schema: <Audited as WebxSchema>::definition,
    }
}

/// A self-referential tree node: `TreeNode` → `Vec<TreeNode>` / `Option<Box<TreeNode>>`.
struct TreeNode;

impl WebxSchema for TreeNode {
    fn schema_name() -> Option<&'static str> {
        Some("TreeNode")
    }

    fn definition() -> SchemaNode {
        schema::object(vec![
            schema::field("name", <String as WebxSchema>::node(), true, ""),
            schema::field("children", <Vec<TreeNode> as WebxSchema>::node(), true, ""),
            schema::field(
                "parent",
                <Option<Box<TreeNode>> as WebxSchema>::node(),
                false,
                "",
            ),
        ])
    }
}

inventory::submit! {
    SchemaEntry {
        type_id: TypeId::of::<TreeNode>(),
        name: "TreeNode",
        type_name: "schema_test::TreeNode",
        schema: <TreeNode as WebxSchema>::definition,
    }
}

// Two distinct types sharing the bare name `UserView`: component keys must
// not collide.
mod a {
    use super::*;
    pub struct UserView;

    impl WebxSchema for UserView {
        fn schema_name() -> Option<&'static str> {
            Some("UserView")
        }

        fn definition() -> SchemaNode {
            schema::object(vec![schema::field(
                "display_name",
                <String as WebxSchema>::node(),
                true,
                "",
            )])
        }
    }

    inventory::submit! {
        SchemaEntry {
            type_id: TypeId::of::<UserView>(),
            name: "UserView",
            type_name: "schema_test::a::UserView",
            schema: <UserView as WebxSchema>::definition,
        }
    }
}

mod b {
    use super::*;
    pub struct UserView;

    impl WebxSchema for UserView {
        fn schema_name() -> Option<&'static str> {
            Some("UserView")
        }

        fn definition() -> SchemaNode {
            schema::object(vec![schema::field(
                "tenant_code",
                <String as WebxSchema>::node(),
                true,
                "",
            )])
        }
    }

    inventory::submit! {
        SchemaEntry {
            type_id: TypeId::of::<UserView>(),
            name: "UserView",
            type_name: "schema_test::b::UserView",
            schema: <UserView as WebxSchema>::definition,
        }
    }
}

// ---------------------------------------------------------------------------
// Fixtures — routes
//
// `schema_fn` mimics what the route macro generates: the node of the declared
// response type at its call site (`schema_node_of!`).
// ---------------------------------------------------------------------------

/// A response DTO that has not opted into `WebxSchema`.
struct Unregistered;

macro_rules! route {
    ($path:literal, $req:literal, $rsp:ty, $build:expr) => {
        inventory::submit! {
            RouteEntry::new(
                HttpMethod::Get,
                $path,
                $req,
                stringify!($rsp),
                TextRef::text($req),
                TextRef::text(""),
                TextRef::text(""),
                &[],
                &[],
            )
            .with_response_type_id(TypeId::of::<$rsp>())
        }
        inventory::submit! {
            ResponseSchemaEntry {
                rsp_type_id: TypeId::of::<$rsp>(),
                schema: $build,
            }
        }
    };
}

fn order_view_node() -> SchemaNode {
    webx_core::schema_node_of!(OrderView)
}

fn paged_orders_node() -> SchemaNode {
    webx_core::schema_node_of!(webx_core::PagedResult<OrderView>)
}

fn vec_orders_node() -> SchemaNode {
    webx_core::schema_node_of!(Vec<OrderView>)
}

fn audited_node() -> SchemaNode {
    webx_core::schema_node_of!(Audited)
}

fn tree_node() -> SchemaNode {
    webx_core::schema_node_of!(TreeNode)
}

fn a_user_node() -> SchemaNode {
    webx_core::schema_node_of!(a::UserView)
}

fn b_user_node() -> SchemaNode {
    webx_core::schema_node_of!(b::UserView)
}

fn unregistered_node() -> SchemaNode {
    webx_core::schema_node_of!(Unregistered)
}

fn unregistered_vec_node() -> SchemaNode {
    webx_core::schema_node_of!(Vec<Unregistered>)
}

// `RouteEntry::new` takes the response type as `&'static str`; the macro
// above passes `stringify!`, which is `&'static str` for a concrete type.
route!(
    "/api/schema/orders/{id}",
    "GetOrderRequest",
    OrderView,
    order_view_node
);
route!(
    "/api/schema/orders",
    "ListOrdersRequest",
    webx_core::PagedResult<OrderView>,
    paged_orders_node
);
route!(
    "/api/schema/order-vec",
    "OrderVecRequest",
    Vec<OrderView>,
    vec_orders_node
);
route!(
    "/api/schema/audited",
    "AuditedRequest",
    Audited,
    audited_node
);
route!("/api/schema/tree", "TreeRequest", TreeNode, tree_node);
route!(
    "/api/schema/a-user",
    "AUserRequest",
    a::UserView,
    a_user_node
);
route!(
    "/api/schema/b-user",
    "BUserRequest",
    b::UserView,
    b_user_node
);
route!(
    "/api/schema/plain",
    "PlainRequest",
    Unregistered,
    unregistered_node
);
route!(
    "/api/schema/plain-vec",
    "PlainVecRequest",
    Vec<Unregistered>,
    unregistered_vec_node
);

fn spec() -> Value {
    let options = LocalizationOptions::none();
    let localizer = StringLocalizer::new("en-US", &options).unwrap();
    generate_openapi_spec("Schema Test", "1.0.0", &localizer)
}

fn response_schema<'a>(spec: &'a Value, path: &str) -> &'a Value {
    &spec["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
}

fn collect_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref") {
                out.push(reference.clone());
            }
            for child in map.values() {
                collect_refs(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn registered_dto_becomes_a_real_component_schema() {
    let spec = spec();
    assert_eq!(
        response_schema(&spec, "/api/schema/orders/{id}"),
        &json!({ "$ref": "#/components/schemas/OrderView" })
    );

    let order = &spec["components"]["schemas"]["OrderView"];
    assert_eq!(order["type"], "object");
    assert_eq!(order["description"], "One order view.");
    let properties = &order["properties"];

    assert_eq!(
        properties["id"],
        json!({ "type": "integer", "format": "int64", "description": "Order id" })
    );
    assert_eq!(
        properties["status"],
        json!({ "$ref": "#/components/schemas/OrderStatus" })
    );
    assert_eq!(
        properties["items"],
        json!({ "type": "array", "items": { "$ref": "#/components/schemas/LineItem" } })
    );
    // `Option<T>` serializes as `null`: required + nullable.
    assert_eq!(
        properties["coupon"],
        json!({ "type": "string", "nullable": true })
    );
    // `skip_serializing_if`: nullable but not required.
    assert_eq!(
        properties["note"],
        json!({ "type": "string", "nullable": true })
    );
    assert_eq!(
        properties["primary_item"],
        json!({
            "nullable": true,
            "allOf": [{ "$ref": "#/components/schemas/LineItem" }],
            "description": "Main line",
        })
    );
    assert_eq!(
        order["required"],
        json!(["id", "status", "items", "coupon", "primary_item"])
    );
    assert!(order.get("x-webx-placeholder").is_none());

    let line = &spec["components"]["schemas"]["LineItem"];
    assert_eq!(line["description"], "One order line.");
    assert_eq!(
        line["properties"]["sku"],
        json!({ "type": "string", "description": "Stock keeping unit" })
    );
    assert_eq!(
        line["properties"]["quantity"],
        json!({ "type": "integer", "format": "int32" })
    );
}

#[test]
fn unit_enum_becomes_a_string_enum_component() {
    let spec = spec();
    assert_eq!(
        spec["components"]["schemas"]["OrderStatus"],
        json!({ "type": "string", "enum": ["pending", "paid"] })
    );
}

#[test]
fn framework_envelopes_expand_with_generic_arguments() {
    let spec = spec();

    // `PagedResult<OrderView>`: inline object with the real page shape.
    let paged = response_schema(&spec, "/api/schema/orders");
    assert_eq!(paged["type"], "object");
    assert_eq!(
        paged["properties"]["items"],
        json!({
            "type": "array",
            "items": { "$ref": "#/components/schemas/OrderView" },
            "description": "Rows of this page",
        })
    );
    assert_eq!(paged["properties"]["total"]["format"], "int64");
    assert_eq!(
        paged["required"],
        json!(["success", "status", "message", "items", "total"])
    );

    // `Vec<OrderView>`: array of a reference to the component.
    assert_eq!(
        response_schema(&spec, "/api/schema/order-vec"),
        &json!({ "type": "array", "items": { "$ref": "#/components/schemas/OrderView" } })
    );
}

#[test]
fn flatten_fields_are_merged_with_all_of() {
    let spec = spec();
    let audited = &spec["components"]["schemas"]["Audited"];
    assert_eq!(
        audited["allOf"],
        json!([{ "$ref": "#/components/schemas/AuditMeta" }])
    );
    assert_eq!(audited["properties"]["id"]["format"], "int64");
}

#[test]
fn self_referential_dtos_terminate_and_reference_themselves() {
    let spec = spec();
    let node = &spec["components"]["schemas"]["TreeNode"];
    assert_eq!(
        node["properties"]["children"],
        json!({ "type": "array", "items": { "$ref": "#/components/schemas/TreeNode" } })
    );
    assert_eq!(
        node["properties"]["parent"],
        json!({ "nullable": true, "allOf": [{ "$ref": "#/components/schemas/TreeNode" }] })
    );
}

#[test]
fn same_named_types_get_distinct_qualified_components() {
    let spec = spec();
    let a_ref = response_schema(&spec, "/api/schema/a-user")["$ref"]
        .as_str()
        .unwrap()
        .to_string();
    let b_ref = response_schema(&spec, "/api/schema/b-user")["$ref"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        a_ref, b_ref,
        "two different types must not share a component"
    );

    let components = &spec["components"]["schemas"];
    let a_key = a_ref.rsplit('/').next().unwrap();
    let b_key = b_ref.rsplit('/').next().unwrap();
    assert!(a_key.ends_with("a_UserView"), "{a_key}");
    assert!(b_key.ends_with("b_UserView"), "{b_key}");
    assert!(components[a_key]["properties"]["display_name"].is_object());
    assert!(components[b_key]["properties"]["tenant_code"].is_object());
}

#[test]
fn unregistered_types_keep_the_legacy_placeholder_shape_and_are_marked() {
    let spec = spec();

    // Top-level unregistered DTO: a `$ref` to a marked placeholder component,
    // keyed by the bare type name.
    assert_eq!(
        response_schema(&spec, "/api/schema/plain"),
        &json!({ "$ref": "#/components/schemas/Unregistered" })
    );
    // `Vec<Unregistered>`: the legacy array-of-placeholder shape, not a
    // placeholder for `Vec_Unregistered`.
    assert_eq!(
        response_schema(&spec, "/api/schema/plain-vec"),
        &json!({ "type": "array", "items": { "$ref": "#/components/schemas/Unregistered" } })
    );

    let placeholder = &spec["components"]["schemas"]["Unregistered"];
    assert_eq!(placeholder["type"], "object");
    assert_eq!(placeholder["x-webx-placeholder"], true);
    assert!(placeholder["description"]
        .as_str()
        .unwrap()
        .contains("Placeholder for `Unregistered`"));
}

#[test]
fn every_schema_ref_resolves_to_a_component() {
    let spec = spec();
    let mut refs = Vec::new();
    collect_refs(&spec["paths"], &mut refs);
    collect_refs(&spec["components"], &mut refs);
    assert!(!refs.is_empty());
    for reference in refs {
        let key = reference
            .strip_prefix("#/components/schemas/")
            .unwrap_or_else(|| panic!("unexpected $ref target {reference}"));
        assert!(
            spec["components"]["schemas"][key].is_object(),
            "dangling $ref {reference}"
        );
    }
}
