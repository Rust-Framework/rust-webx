//! End-to-end OpenAPI component schemas: `#[derive(WebxSchema)]` + route macros
//! + the generator, plus a contract check against live serde output.

#![allow(non_snake_case)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use webx::*;

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// A post returned by the API.
#[derive(Debug, Clone, Default, Serialize, Deserialize, WebxSchema)]
#[serde(rename_all = "camelCase")]
struct PostView {
    /// Primary key.
    id: u64,
    /// Display title.
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(rename = "e-mail")]
    email: String,
    status: PostStatus,
    tags: Vec<String>,
    author: AuthorView,
    #[serde(skip)]
    #[allow(dead_code)]
    internal_note: String,
}

/// Publication state of a post.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, WebxSchema)]
#[serde(rename_all = "snake_case")]
enum PostStatus {
    #[default]
    Draft,
    Published,
    OnHold,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, WebxSchema)]
struct AuthorView {
    /// Author id.
    id: String,
    name: String,
}

/// A response DTO that has not adopted `WebxSchema` yet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LegacyView {
    id: String,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct GetPostRequest;

#[get("/api/schema-e2e/posts/{id}")]
impl IRequest<PostView> for GetPostRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct ListPostsRequest;

#[get("/api/schema-e2e/posts")]
impl IRequest<PagedResult<PostView>> for ListPostsRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct ListPostsVecRequest;

#[get("/api/schema-e2e/posts/vec")]
impl IRequest<Vec<PostView>> for ListPostsVecRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct SavePostRequest;

#[get("/api/schema-e2e/posts/saved")]
impl IRequest<OperationResult<PostView>> for SavePostRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct CursorPostsRequest;

#[get("/api/schema-e2e/posts/cursor")]
impl IRequest<CursorPage<PostView>> for CursorPostsRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct GetLegacyRequest;

#[get("/api/schema-e2e/legacy/{id}")]
impl IRequest<LegacyView> for GetLegacyRequest {}

#[derive(Default, Serialize, Deserialize, WebxRequestMeta)]
struct ListLegacyRequest;

#[get("/api/schema-e2e/legacy-vec")]
impl IRequest<Vec<LegacyView>> for ListLegacyRequest {}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn spec() -> Value {
    let options = LocalizationOptions::none();
    let localizer = StringLocalizer::new("en-US", &options).unwrap();
    generate_openapi_spec("Schema E2E", "1.0.0", &localizer)
}

fn response_schema<'a>(spec: &'a Value, path: &str) -> &'a Value {
    &spec["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn derived_dto_becomes_a_real_component_and_response_ref() {
    let spec = spec();
    assert_eq!(
        response_schema(&spec, "/api/schema-e2e/posts/{id}"),
        &serde_json::json!({ "$ref": "#/components/schemas/PostView" })
    );

    let post = &spec["components"]["schemas"]["PostView"];
    assert_eq!(post["type"], "object");
    assert_eq!(post["description"], "A post returned by the API.");
    let properties = &post["properties"];

    assert_eq!(
        properties["id"],
        serde_json::json!({
            "type": "integer",
            "format": "int64",
            "description": "Primary key.",
        })
    );
    // `#[serde(rename_all = "camelCase")]` reaches the documented key.
    assert_eq!(properties["summary"]["nullable"], true);
    assert_eq!(properties["summary"]["type"], "string");
    // Field-level `rename` wins over `rename_all`.
    assert!(properties["e-mail"].is_object());
    assert!(properties["email"].is_null());
    assert_eq!(
        properties["status"],
        serde_json::json!({ "$ref": "#/components/schemas/PostStatus" })
    );
    assert_eq!(
        properties["tags"],
        serde_json::json!({ "type": "array", "items": { "type": "string" } })
    );
    assert_eq!(
        properties["author"],
        serde_json::json!({ "$ref": "#/components/schemas/AuthorView" })
    );
    // `#[serde(skip)]` fields are not part of the wire shape.
    assert!(properties["internal_note"].is_null());
    assert!(properties["internalNote"].is_null());

    assert_eq!(
        post["required"],
        serde_json::json!(["id", "title", "e-mail", "status", "tags", "author"])
    );

    let status = &spec["components"]["schemas"]["PostStatus"];
    assert_eq!(status["description"], "Publication state of a post.");
    assert_eq!(
        status["enum"],
        serde_json::json!(["draft", "published", "on_hold"])
    );

    let author = &spec["components"]["schemas"]["AuthorView"];
    assert_eq!(author["properties"]["id"]["description"], "Author id.");
}

#[test]
fn framework_wrappers_use_the_resolved_response_node() {
    let spec = spec();

    let paged = response_schema(&spec, "/api/schema-e2e/posts");
    assert_eq!(paged["type"], "object");
    assert_eq!(
        paged["properties"]["items"]["items"],
        serde_json::json!({ "$ref": "#/components/schemas/PostView" })
    );
    assert_eq!(paged["properties"]["total"]["format"], "int64");

    let vec_response = response_schema(&spec, "/api/schema-e2e/posts/vec");
    assert_eq!(vec_response["type"], "array");
    assert_eq!(
        vec_response["items"],
        serde_json::json!({ "$ref": "#/components/schemas/PostView" })
    );

    let saved = response_schema(&spec, "/api/schema-e2e/posts/saved");
    assert_eq!(saved["type"], "object");
    assert!(saved["properties"].get("result").is_some());
    assert_eq!(saved["properties"]["result"]["nullable"], true);
    assert_eq!(
        saved["properties"]["result"]["allOf"],
        serde_json::json!([{ "$ref": "#/components/schemas/PostView" }])
    );

    let cursor = response_schema(&spec, "/api/schema-e2e/posts/cursor");
    assert_eq!(cursor["type"], "object");
    assert_eq!(cursor["properties"]["cursor"]["nullable"], true);
    let required = cursor["required"].as_array().unwrap();
    assert!(!required.contains(&serde_json::json!("cursor")));
    assert!(required.contains(&serde_json::json!("has_more")));
}

#[test]
fn unregistered_response_keeps_legacy_placeholder_shape() {
    let spec = spec();

    assert_eq!(
        response_schema(&spec, "/api/schema-e2e/legacy/{id}"),
        &serde_json::json!({ "$ref": "#/components/schemas/LegacyView" })
    );
    assert_eq!(
        response_schema(&spec, "/api/schema-e2e/legacy-vec"),
        &serde_json::json!({
            "type": "array",
            "items": { "$ref": "#/components/schemas/LegacyView" },
        })
    );

    let placeholder = &spec["components"]["schemas"]["LegacyView"];
    assert_eq!(placeholder["x-webx-placeholder"], true);
    assert_eq!(placeholder["type"], "object");
}

#[test]
fn component_schema_matches_live_serde_output() {
    let spec = spec();
    let post = PostView {
        id: 7,
        title: "Hello".into(),
        summary: None,
        email: "a@b.example".into(),
        status: PostStatus::OnHold,
        tags: vec!["rust".into()],
        author: AuthorView {
            id: "u-1".into(),
            name: "Ada".into(),
        },
        internal_note: "hidden".into(),
    };

    let properties = spec["components"]["schemas"]["PostView"]["properties"]
        .as_object()
        .unwrap();
    let required: Vec<&str> = spec["components"]["schemas"]["PostView"]["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();

    // Every serialized key is documented, and every documented required key is
    // present in the real output.
    let value = serde_json::to_value(&post).unwrap();
    let keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for key in &keys {
        assert!(properties.contains_key(*key), "undocumented key `{key}`");
    }
    for key in &required {
        assert!(
            keys.contains(key),
            "required key `{key}` is absent at runtime"
        );
    }

    // The enum's serialized value is one of the documented values.
    let enum_values: Vec<&str> = spec["components"]["schemas"]["PostStatus"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(enum_values.contains(&value["status"].as_str().unwrap()));

    // Summary omitted by skip_serializing_if; with a value it is nullable.
    let with_summary = PostView {
        summary: Some("s".into()),
        ..post
    };
    let value = serde_json::to_value(&with_summary).unwrap();
    assert_eq!(value["summary"], "s");
    assert_eq!(properties["summary"]["nullable"], true);
}
