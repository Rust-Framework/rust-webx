//! OpenAPI 3.0.3 specification generator.
//!
//! Scans the inventory for all registered routes and builds
//! a rich OpenAPI JSON document with parameters, request bodies,
//! response schemas, names, and descriptions.
//!
//! Each operation carries the same endpoint identity the
//! [`IEndpointCatalog`](webx_core::route::catalog::IEndpointCatalog) exposes:
//! `x-webx-endpoint-id` (the module-qualified request identity) and
//! `x-webx-endpoint-guid` (the RFC 4122 v5 GUID derived from it with
//! [`EndpointGuid::from_request_id`](webx_core::route::catalog::EndpointGuid::from_request_id)).
//! `operationId` stays the human-facing camelCase name derived from the request
//! type; the extensions are the machine-readable join key.
//!
//! # `x-webx-authorize` (2.13.0)
//!
//! Non-public operations (those carrying `#[authorize]`, static or dynamic)
//! also emit `x-webx-authorize`, the same declaration the runtime gate and the
//! endpoint catalog enforce:
//!
//! ```json
//! "x-webx-authorize": {
//!   "requiresAuth": true,
//!   "dynamic": false,
//!   "tenant": false,
//!   "rules": [{ "roles": ["admin"], "permissions": ["blog.read"] }]
//! }
//! ```
//!
//! * `rules` keeps declaration order; every rule is ANDed with the others and
//!   each rule's `roles` / `permissions` are any-of. Empty arrays leave that
//!   dimension unconstrained (both empty = any authenticated principal).
//! * The framework's tenant gate is reported as `tenant: true` and is not
//!   emitted as a role name; the `"authenticated"` role sentinel is normalized
//!   away (an unconstrained rule is `roles: []`).
//! * Public operations omit the extension entirely.
//! * `dynamic: true` means the rules are the requirement handed to registered
//!   `IDynamicAuthorizer`s; the endpoint still requires authentication.
//!
//! # Component schemas (2.14.0)
//!
//! A response DTO that derives `WebxSchema` registers a
//! [`SchemaEntry`](webx_core::schema::SchemaEntry); the route macros also
//! register a [`ResponseSchemaEntry`](webx_core::schema::ResponseSchemaEntry)
//! for the declared response type (including generic wrappers such as
//! `Vec<T>` and `PagedResult<T>`). The generator walks those nodes into real
//! `components.schemas` objects (`properties`, `required`, `nullable`, `enum`,
//! nested `$ref`, `allOf` for `#[serde(flatten)]`). Referenced types without a
//! schema entry keep a placeholder component explicitly marked with
//! `x-webx-placeholder: true`.

use serde_json::{json, Value as JsonValue};
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use webx_core::localization::IStringLocalizer;
use webx_core::route::catalog::EndpointGuid;
use webx_core::route::scan::{ParamConstraint, ParamMeta, RequestParamEntry, RouteEntry};
use webx_core::routing::HttpMethod;
use webx_core::schema::{ObjectSchema, ResponseSchemaEntry, SchemaEntry, SchemaNode};

/// Build the `x-webx-authorize` extension for a non-public route.
///
/// Mirrors `EndpointDescriptor::{authorization, dynamic, requires_auth}`: the
/// route is non-public when it declares `#[authorize]` or `#[authorize(dynamic)]`.
/// Returns `None` for public routes so their operations stay unchanged.
fn authorize_extension(entry: &RouteEntry) -> Option<JsonValue> {
    let requires_auth = entry.authorization_dynamic || !entry.authorization.is_empty();
    if !requires_auth {
        return None;
    }

    let tenant = entry.authorization.iter().any(|rule| rule.is_tenant());
    let rules: Vec<JsonValue> = entry
        .authorization
        .iter()
        .filter(|rule| !rule.is_tenant())
        .map(|rule| {
            let roles: Vec<&str> = rule
                .roles
                .iter()
                .copied()
                .filter(|role| *role != "authenticated")
                .collect();
            json!({
                "roles": roles,
                "permissions": rule.permissions,
            })
        })
        .collect();

    Some(json!({
        "requiresAuth": true,
        "dynamic": entry.authorization_dynamic,
        "tenant": tenant,
        "rules": rules,
    }))
}

/// Generate an OpenAPI 3.0.3 specification from registered routes.
///
/// Endpoint names and descriptions are resolved through `localizer` using the
/// host's configured default culture; OpenAPI has no multi-language operation
/// text, so one document is produced per hosted language.
///
/// Returns a `serde_json::Value` that can be serialized to JSON.
pub fn generate_openapi_spec(
    title: &str,
    version: &str,
    localizer: &dyn IStringLocalizer,
) -> JsonValue {
    let request_index = RequestParams::collect();
    let registry = SchemaRegistry::collect();
    let mut components = Components::new(&registry);
    let mut paths = serde_json::Map::new();
    let mut tags_set = BTreeSet::new();

    for entry in inventory::iter::<RouteEntry> {
        let entry = entry.clone();
        let method = entry.method.as_str().to_lowercase();
        // `#[category]` is the explicit grouping; fall back to the path-derived
        // tag so uncategorized endpoints keep their documentation grouping.
        let category = localizer.resolve(entry.category).value;
        let tag = if category.is_empty() {
            extract_tag(entry.path)
        } else {
            category
        };
        tags_set.insert(tag.clone());

        let mut parameters = Vec::new();
        let mut body_params: Vec<ParamMeta> = Vec::new();
        let mut form_params: Vec<ParamMeta> = Vec::new();

        // An unmarked field (`source == ""`) is a body field on a method that
        // carries a body, and a query field everywhere else — the same rule the
        // runtime binder applies.
        let body_method = matches!(
            entry.method,
            HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch
        );

        let request_params = request_index.for_route(entry.req_type_id, entry.handler_type);
        for param in merge_params(entry.params, request_params) {
            let source = match param.source {
                "" if body_method => "body",
                "" => "query",
                other => other,
            };

            match source {
                // An upload endpoint describes its fields as multipart parts;
                // the generic JSON body is not applicable.
                "form" => form_params.push(param),
                "body" => body_params.push(param),
                // Claims come from the principal, not from the request.
                "claim" => {}
                _ => {
                    let required = param.required || source == "path";
                    let mut schema = json!({ "type": param.type_hint });
                    apply_constraints(&mut schema, param.constraints);
                    parameters.push(json!({
                        "name": param.name,
                        "in": source,
                        "required": required,
                        "schema": schema,
                    }));
                }
            }
        }

        let operation_id = to_operation_id(entry.handler_type);
        let summary = localizer.resolve(entry.name).value;

        // The endpoint identity, derived exactly like the runtime catalog:
        // same `request_id`, same RFC 4122 v5 GUID. `operationId` stays the
        // human-facing camelCase name; these two keys are the machine-readable
        // join to a permission table.
        let endpoint_guid = EndpointGuid::from_request_id(entry.request_id).to_string();

        let mut operation = json!({
            "operationId": operation_id,
            "summary": summary,
            "x-webx-endpoint-id": entry.request_id,
            "x-webx-endpoint-guid": endpoint_guid,
            "responses": build_responses(&entry, &mut components),
            "tags": [tag],
        });

        if let Some(authorize) = authorize_extension(&entry) {
            operation["x-webx-authorize"] = authorize;
        }

        let description = localizer.resolve(entry.description).value;
        if !description.is_empty() {
            operation["description"] = json!(description);
        }

        if !parameters.is_empty() {
            operation["parameters"] = json!(parameters);
        }

        if !form_params.is_empty() {
            operation["requestBody"] = json!({
                "required": true,
                "content": {
                    "multipart/form-data": {
                        "schema": form_schema(&form_params),
                    }
                }
            });
        } else if body_method && !body_params.is_empty() {
            // Only write methods carry a JSON body. A read method (GET/DELETE/…)
            // cannot bind these fields at runtime, so no request body is
            // advertised for it.
            operation["requestBody"] = json!({
                "required": body_params.iter().any(|param| param.required),
                "content": {
                    "application/json": {
                        "schema": body_schema(&body_params),
                    }
                }
            });
        }

        let path_entry = paths
            .entry(entry.path.to_string())
            .or_insert_with(|| json!({}));
        if let Some(obj) = path_entry.as_object_mut() {
            obj.insert(method, operation);
        }
    }

    let tags: Vec<JsonValue> = tags_set.iter().map(|t| json!({"name": t})).collect();

    // Every referenced type is emitted exactly once: a registered `WebxSchema`
    // type as its real object/enum schema, anything else as a placeholder that
    // stays valid (`$ref` never dangles) and is explicitly marked.
    let schemas = components.finish();

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": title,
            "version": version,
        },
        "tags": tags,
        "paths": paths,
        "components": {
            "schemas": schemas,
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "JWT",
                }
            }
        }
    })
}

/// Request type → parameter metadata, indexed by `TypeId` first and by bare
/// name only as a fallback for hand-written entries.
struct RequestParams {
    by_type: HashMap<std::any::TypeId, &'static [ParamMeta]>,
    by_name: HashMap<&'static str, &'static [ParamMeta]>,
}

impl RequestParams {
    fn collect() -> Self {
        let mut by_type = HashMap::new();
        let mut by_name = HashMap::new();
        for entry in inventory::iter::<RequestParamEntry> {
            let params = (entry.params)();
            by_name.insert(entry.request_type, params);
            // `TypeId::of::<()>()` is the "no type id" sentinel of hand-written
            // entries (`RouteEntry::new`); it must not shadow a real type.
            if entry.req_type_id != std::any::TypeId::of::<()>() {
                by_type.insert(entry.req_type_id, params);
            }
        }
        Self { by_type, by_name }
    }

    /// The parameter metadata for one route's request type.
    ///
    /// The `TypeId` is authoritative: a qualified `self_ty`
    /// (`contracts::ListOrdersRequest`) and two same-named request types in
    /// different modules or crates can never resolve to the wrong entry. The
    /// request type name is a compatibility fallback for hand-written entries,
    /// whose route entry carries the `()` sentinel instead of a real type id.
    fn for_route(
        &self,
        req_type_id: std::any::TypeId,
        request_type: &'static str,
    ) -> Option<&'static [ParamMeta]> {
        self.by_type
            .get(&req_type_id)
            .copied()
            .or_else(|| self.by_name.get(request_type).copied())
    }
}

/// Merge route-level params (path from the route template) with the request
/// struct's own metadata.
///
/// The struct is the richer source: it knows real types and requiredness, while
/// the template only knows that a `{name}` segment exists. On a collision the
/// struct's type hint wins, so `{id}` documents as `integer` when the field is
/// an integer.
fn merge_params(
    route_params: &'static [ParamMeta],
    request_params: Option<&'static [ParamMeta]>,
) -> Vec<ParamMeta> {
    let mut merged: Vec<ParamMeta> = route_params.to_vec();

    if let Some(extra) = request_params {
        for param in extra {
            match merged
                .iter_mut()
                .find(|seen| seen.name == param.name && seen.source == param.source)
            {
                Some(existing) => {
                    if existing.type_hint == "string" && param.type_hint != "string" {
                        existing.type_hint = param.type_hint;
                    }
                    existing.required = existing.required || param.required;
                }
                None => merged.push(param.clone()),
            }
        }
    }

    merged
}

/// Build the `multipart/form-data` object schema for an upload endpoint.
///
/// `type_hint` of `binary` / `binary[]` (set by the derive for `FormFile`
/// fields) maps to OpenAPI's `string`/`format: binary` representation.
fn form_schema(params: &[ParamMeta]) -> JsonValue {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();

    for param in params {
        let mut schema = match param.type_hint {
            "binary" => json!({ "type": "string", "format": "binary" }),
            "binary[]" => json!({
                "type": "array",
                "items": { "type": "string", "format": "binary" }
            }),
            other => json!({ "type": other }),
        };
        apply_constraints(&mut schema, param.constraints);
        properties.insert(param.name.to_string(), schema);
        if param.required {
            required.push(json!(param.name));
        }
    }

    json!({
        "type": "object",
        "properties": JsonValue::Object(properties),
        "required": required,
    })
}

/// Build the JSON request body schema from the field-level metadata.
///
/// Only entries carrying a `json_key` become named properties. A body field
/// without one (`#[serde(flatten)]`) spreads its inner properties into the
/// object, which this metadata cannot enumerate: those keys are reported via
/// `additionalProperties: true` while the field's requiredness still counts
/// towards `requestBody.required`.
fn body_schema(params: &[ParamMeta]) -> JsonValue {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let mut opaque = false;

    for param in params {
        match param.json_key {
            Some(key) => {
                properties.insert(key.to_string(), body_property_schema(param));
                if param.required {
                    required.push(json!(key));
                }
            }
            None => opaque = true,
        }
    }

    let mut schema = json!({ "type": "object" });
    if !properties.is_empty() {
        schema["properties"] = JsonValue::Object(properties);
        schema["required"] = json!(required);
    }
    if opaque {
        schema["additionalProperties"] = json!(true);
    }
    schema
}

/// The schema of one JSON body property, from its type hint and constraints.
fn body_property_schema(param: &ParamMeta) -> JsonValue {
    let mut schema = match param.type_hint {
        "binary" => json!({ "type": "string", "format": "binary" }),
        "array" => json!({ "type": "array" }),
        other => json!({ "type": other }),
    };
    apply_constraints(&mut schema, param.constraints);
    schema
}

/// Reflect `#[validate]` constraints into one schema object.
///
/// String limits use `minLength`/`maxLength`; array limits use
/// `minItems`/`maxItems` (the runtime rule counts items); `email` becomes
/// `format: "email"`.
fn apply_constraints(schema: &mut JsonValue, constraints: &[ParamConstraint]) {
    let is_array = schema.get("type").and_then(JsonValue::as_str) == Some("array");
    for constraint in constraints {
        match constraint {
            ParamConstraint::MinLength(value) => {
                if is_array {
                    schema["minItems"] = json!(value);
                } else {
                    schema["minLength"] = json!(value);
                }
            }
            ParamConstraint::MaxLength(value) => {
                if is_array {
                    schema["maxItems"] = json!(value);
                } else {
                    schema["maxLength"] = json!(value);
                }
            }
            ParamConstraint::Minimum(value) => schema["minimum"] = json!(value),
            ParamConstraint::Maximum(value) => schema["maximum"] = json!(value),
            ParamConstraint::MultipleOf(value) => schema["multipleOf"] = json!(value),
            ParamConstraint::Format(format) => schema["format"] = json!(format),
            ParamConstraint::Pattern(pattern) => schema["pattern"] = json!(pattern),
            ParamConstraint::Enum(values) => schema["enum"] = json!(values),
            ParamConstraint::Items(items) => {
                if !schema.get("items").is_some_and(JsonValue::is_object) {
                    schema["items"] = json!({});
                }
                if let Some(item_schema) = schema.get_mut("items") {
                    apply_constraints(item_schema, items);
                }
            }
        }
    }
}

/// Build a responses object based on the declared response type.
fn build_responses(entry: &RouteEntry, components: &mut Components<'_>) -> JsonValue {
    let schema = response_schema(entry, components);

    json!({
        "200": {
            "description": "Successful response",
            "content": {
                "application/json": { "schema": schema }
            }
        },
        "400": { "description": "Bad request — validation or deserialization error" },
        "404": { "description": "Resource not found" },
        "500": { "description": "Internal server error" },
    })
}

/// The success-body schema for one declared response type.
fn response_schema(entry: &RouteEntry, components: &mut Components<'_>) -> JsonValue {
    let rsp_type = entry.rsp_type;
    if rsp_type == "()" || rsp_type == "unknown" {
        return json!({ "type": "object" });
    }
    if last_type_segment(rsp_type) == "String" {
        return json!({ "type": "string" });
    }
    // Response-control endpoints choose status, headers and body at runtime, so
    // the document can only say "opaque". Detection mirrors
    // `is_raw_response_type` in `rust-webx-macros`
    // (`crates/macros/src/endpoint.rs`): the last path segment is `Response`
    // (bare or qualified) or the type mentions `IActionResult`. Otherwise a
    // `$ref` would point at the wrapper type instead of the response the
    // handler actually writes.
    if is_response_control_type(rsp_type) {
        return json!({
            "type": "object",
            "description": "Response written by the handler (IActionResult: status, headers and body are runtime values).",
        });
    }
    // Route macros register the schema node for the exact declared response
    // type (2.14.0). A node that resolves to the unregistered fallback
    // reference means the response type has not opted into `WebxSchema`:
    // fall through to the legacy name-based placeholder so the document keeps
    // its previous shape (`Vec<T>` → array of placeholder `T`, etc.) until
    // the DTO derives the trait.
    let registry = components.registry;
    if let Some(type_id) = entry.rsp_type_id {
        if let Some(build) = registry.responses.get(&type_id).copied() {
            let node = build();
            let opted_out = matches!(
                &node,
                SchemaNode::Ref { type_id, .. } if !registry.by_type.contains_key(type_id)
            );
            if !opted_out {
                return render_node(node, components);
            }
        }
    }
    // Legacy string-only fallback for response types that have not opted in
    // (and for hand-written `RouteEntry` values without a `ResponseSchemaEntry`).
    if let Some(inner) = rsp_type
        .strip_prefix("Vec<")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        return json!({
            "type": "array",
            "items": components.ref_by_name(inner),
        });
    }
    components.ref_by_name(rsp_type)
}

/// The last segment of a (possibly qualified) Rust type name.
fn last_type_segment(rsp_type: &str) -> &str {
    rsp_type.rsplit("::").next().unwrap_or(rsp_type).trim()
}

/// Whether the declared response type is the framework's response-control type.
///
/// Mirrors `is_raw_response_type` in `rust-webx-macros` so the generated spec
/// and the runtime agree; keep the two in sync.
fn is_response_control_type(rsp_type: &str) -> bool {
    last_type_segment(rsp_type) == "Response" || rsp_type.contains("IActionResult")
}

// ---------------------------------------------------------------------------
// Schema registry & component collector (2.14.0)
// ---------------------------------------------------------------------------

/// All registered DTO schemas and route response schemas, indexed for lookup.
struct SchemaRegistry {
    /// `TypeId` → registered DTO schema (from `#[derive(WebxSchema)]`).
    by_type: HashMap<TypeId, &'static SchemaEntry>,
    /// `TypeId` → collision-resolved component key.
    keys: HashMap<TypeId, String>,
    /// Resolved component key or unique type name → entry. Lets hand-written
    /// routes that only know a type's spelled name still reach a real schema.
    by_name: HashMap<String, &'static SchemaEntry>,
    /// Route response `TypeId` → node builder (emitted by the route macros).
    responses: HashMap<TypeId, fn() -> SchemaNode>,
}

impl SchemaRegistry {
    fn collect() -> Self {
        let mut entries: Vec<&'static SchemaEntry> =
            inventory::iter::<SchemaEntry>.into_iter().collect();
        // Inventory iteration order follows link order; sort first so every
        // key assignment (including collision suffixes) is deterministic.
        entries.sort_by_key(|entry| (entry.type_name, entry.name));

        let mut name_counts: HashMap<&'static str, usize> = HashMap::new();
        for entry in &entries {
            *name_counts.entry(entry.name).or_insert(0) += 1;
        }

        let mut by_type = HashMap::new();
        let mut keys = HashMap::new();
        let mut by_name: HashMap<String, &'static SchemaEntry> = HashMap::new();
        let mut used: HashSet<String> = HashSet::new();

        for entry in &entries {
            let name = entry.name;
            let unique = name_counts.get(name).copied().unwrap_or(0) == 1;
            let mut key = if unique {
                name.to_string()
            } else {
                // Same bare name on two types: qualify with the type path.
                component_name(entry.type_name)
            };
            if used.contains(&key) {
                let base = key.clone();
                let mut suffix = 2_u32;
                loop {
                    let candidate = format!("{base}_{suffix}");
                    if !used.contains(&candidate) {
                        key = candidate;
                        break;
                    }
                    suffix += 1;
                }
            }
            used.insert(key.clone());
            by_type.insert(entry.type_id, *entry);
            keys.insert(entry.type_id, key.clone());
            by_name.entry(key).or_insert(*entry);
            if unique {
                by_name.entry(name.to_string()).or_insert(*entry);
            }
        }

        let mut responses = HashMap::new();
        for entry in inventory::iter::<ResponseSchemaEntry> {
            responses.insert(entry.rsp_type_id, entry.schema);
        }

        Self {
            by_type,
            keys,
            by_name,
            responses,
        }
    }

    fn key(&self, type_id: TypeId) -> Option<&str> {
        self.keys.get(&type_id).map(String::as_str)
    }
}

/// Collects `components.schemas` while the document is generated.
struct Components<'a> {
    registry: &'a SchemaRegistry,
    /// Keys already emitted (or currently being emitted — breaks cycles).
    emitted: BTreeSet<String>,
    schemas: BTreeMap<String, JsonValue>,
}

impl<'a> Components<'a> {
    fn new(registry: &'a SchemaRegistry) -> Self {
        Self {
            registry,
            emitted: BTreeSet::new(),
            schemas: BTreeMap::new(),
        }
    }

    fn finish(self) -> serde_json::Map<String, JsonValue> {
        self.schemas.into_iter().collect()
    }

    /// Emit the explicitly marked placeholder component for an unregistered
    /// type and return the `$ref` to it.
    fn placeholder(&mut self, key: String) -> JsonValue {
        if self.emitted.insert(key.clone()) {
            self.schemas.insert(
                key.clone(),
                json!({
                    "type": "object",
                    "description": format!(
                        "Placeholder for `{key}` — see the Rust type for its fields."
                    ),
                    "x-webx-placeholder": true,
                }),
            );
        }
        json!({ "$ref": format!("#/components/schemas/{key}") })
    }

    /// Emit the real component for a registered DTO (once).
    fn ensure_entry(&mut self, entry: &'static SchemaEntry) {
        let Some(key) = self.registry.key(entry.type_id).map(str::to_string) else {
            return;
        };
        if !self.emitted.insert(key.clone()) {
            return;
        }
        let schema = render_node((entry.schema)(), self);
        self.schemas.insert(key, schema);
    }

    /// `$ref` for a `SchemaNode::Ref`, using the registered schema when the
    /// type derives `WebxSchema` and a marked placeholder otherwise.
    fn ref_for_type(
        &mut self,
        type_id: TypeId,
        type_name: &'static str,
        hint: &'static str,
    ) -> JsonValue {
        if let Some(entry) = self.registry.by_type.get(&type_id).copied() {
            self.ensure_entry(entry);
            if let Some(key) = self.registry.key(type_id) {
                return json!({ "$ref": format!("#/components/schemas/{key}") });
            }
        }
        // Unregistered type: keep the bare type name as the placeholder key,
        // unless a registered component already owns that key (two different
        // types with the same bare name) — then qualify with the full path.
        let hint = if hint.is_empty() { type_name } else { hint };
        let bare = component_name(last_type_segment(hint));
        let key = if self.registry.by_name.contains_key(&bare) {
            component_name(type_name)
        } else {
            bare
        };
        self.placeholder(key)
    }

    /// `$ref` for a response type known only by its spelled name (hand-written
    /// `RouteEntry` without a `ResponseSchemaEntry`).
    fn ref_by_name(&mut self, rsp_type: &str) -> JsonValue {
        let key = component_name(rsp_type);
        if let Some(entry) = self.registry.by_name.get(&key).copied() {
            self.ensure_entry(entry);
            if let Some(resolved) = self.registry.key(entry.type_id) {
                return json!({ "$ref": format!("#/components/schemas/{resolved}") });
            }
        }
        self.placeholder(key)
    }
}

/// Render one [`SchemaNode`] to its OpenAPI JSON schema.
fn render_node(node: SchemaNode, components: &mut Components<'_>) -> JsonValue {
    match node {
        SchemaNode::Any => json!({}),
        SchemaNode::Scalar { ty, format } => {
            let mut schema = json!({ "type": ty.openapi_type() });
            if let Some(format) = format {
                schema["format"] = json!(format);
            }
            schema
        }
        SchemaNode::StringEnum(values) => json!({ "type": "string", "enum": values }),
        SchemaNode::Array(items) => json!({
            "type": "array",
            "items": render_node(*items, components),
        }),
        SchemaNode::Map(values) => json!({
            "type": "object",
            "additionalProperties": render_node(*values, components),
        }),
        SchemaNode::Nullable(inner) => make_nullable(render_node(*inner, components)),
        SchemaNode::Described { description, inner } => {
            let mut schema = render_node(*inner, components);
            apply_description(&mut schema, description);
            schema
        }
        SchemaNode::Ref {
            type_id,
            type_name,
            hint,
        } => components.ref_for_type(type_id, type_name, hint),
        SchemaNode::Object(object) => render_object(object, components),
    }
}

/// Mark a rendered schema nullable (OpenAPI 3.0 `nullable: true`).
///
/// A bare `$ref` cannot carry siblings in OpenAPI 3.0, so a nullable reference
/// is expressed as `allOf: [$ref]` + `nullable: true`.
fn make_nullable(schema: JsonValue) -> JsonValue {
    if schema.get("$ref").is_some() {
        return json!({ "nullable": true, "allOf": [schema] });
    }
    match schema {
        JsonValue::Object(mut map) => {
            map.insert("nullable".to_string(), json!(true));
            JsonValue::Object(map)
        }
        other => json!({ "nullable": true, "allOf": [other] }),
    }
}

/// Render a DTO object: `properties` in declaration order, `required` for
/// fields always serialized, and `allOf` for `#[serde(flatten)]` parts.
fn render_object(object: ObjectSchema, components: &mut Components<'_>) -> JsonValue {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for field in object.fields {
        let mut schema = render_node(field.schema, components);
        apply_description(&mut schema, field.description);
        properties.insert(field.name.to_string(), schema);
        if field.required {
            required.push(json!(field.name));
        }
    }

    let mut schema = json!({ "type": "object" });
    if !properties.is_empty() {
        schema["properties"] = JsonValue::Object(properties);
        schema["required"] = json!(required);
    }
    if !object.flattened.is_empty() {
        let all_of: Vec<JsonValue> = object
            .flattened
            .into_iter()
            .map(|node| render_node(node, components))
            .collect();
        schema["allOf"] = json!(all_of);
    }
    schema
}

/// Attach a field description without producing an invalid sibling of `$ref`.
fn apply_description(schema: &mut JsonValue, description: &str) {
    if description.is_empty() {
        return;
    }
    if schema.get("$ref").is_some() {
        let reference = schema.clone();
        *schema = json!({ "allOf": [reference], "description": description });
        return;
    }
    if let Some(map) = schema.as_object_mut() {
        map.entry("description")
            .or_insert_with(|| json!(description));
    }
}

/// Turn a Rust type name into an OpenAPI component key.
///
/// Component keys allow `[A-Za-z0-9._-]` only, so generic parameters and paths
/// (`Vec<UserDto>`, `contracts::UserDto`) are flattened to underscores.
fn component_name(rsp_type: &str) -> String {
    let mut name = String::with_capacity(rsp_type.len());
    let mut last_underscore = false;
    for ch in rsp_type.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
            name.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            name.push('_');
            last_underscore = true;
        }
    }
    let trimmed = name.trim_matches('_');
    if trimmed.is_empty() {
        "Unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Extract a tag name from a path for controller-style grouping.
///
/// Uses the last non-parameter segment as the tag, so routes like
/// `/api/users/{id}` and `/api/users` both map to tag `"Users"`.
///
/// e.g., "/api/users/{id}" →"Users", "/health" →"Health"
fn extract_tag(path: &str) -> String {
    let tag = path
        .trim_start_matches('/')
        .split('/')
        .rfind(|s| !s.starts_with('{') && !s.is_empty())
        .unwrap_or("default");
    titlecase(tag)
}

/// Convert a handler type name to a camelCase operation ID.
/// "GetUserRequest" →"getUserRequest", "ListUsersRequest" →"listUsersRequest"
fn to_operation_id(handler_type: &str) -> String {
    let name = handler_type.strip_suffix("Request").unwrap_or(handler_type);
    let mut chars = name.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_ascii_lowercase().to_string() + chars.as_str(),
    }
}

fn titlecase(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_constraints_become_openapi_keywords() {
        let mut schema = json!({ "type": "string" });
        apply_constraints(
            &mut schema,
            &[
                ParamConstraint::MinLength(3),
                ParamConstraint::MaxLength(64),
                ParamConstraint::Format("email"),
            ],
        );
        assert_eq!(schema["minLength"], 3);
        assert_eq!(schema["maxLength"], 64);
        assert_eq!(schema["format"], "email");

        // Collection limits use minItems/maxItems, because `length` counts items.
        let mut array = json!({ "type": "array" });
        apply_constraints(
            &mut array,
            &[
                ParamConstraint::MinLength(1),
                ParamConstraint::MaxLength(10),
            ],
        );
        assert_eq!(array["minItems"], 1);
        assert_eq!(array["maxItems"], 10);

        let mut number = json!({ "type": "integer" });
        apply_constraints(
            &mut number,
            &[
                ParamConstraint::Minimum(18.0),
                ParamConstraint::Maximum(120.0),
            ],
        );
        assert_eq!(number["minimum"], 18.0);
        assert_eq!(number["maximum"], 120.0);
    }

    #[test]
    fn the_extended_rule_set_becomes_openapi_keywords() {
        let mut schema = json!({ "type": "string" });
        apply_constraints(
            &mut schema,
            &[
                ParamConstraint::Pattern("^[a-z]+$"),
                ParamConstraint::Enum(&["draft", "published"]),
            ],
        );
        assert_eq!(schema["pattern"], "^[a-z]+$");
        assert_eq!(schema["enum"], json!(["draft", "published"]));

        let mut number = json!({ "type": "integer" });
        apply_constraints(&mut number, &[ParamConstraint::MultipleOf(5.0)]);
        assert_eq!(number["multipleOf"], 5.0);

        // `each(...)` constraints document the item schema, not the array.
        let mut array = json!({ "type": "array", "items": { "type": "string" } });
        apply_constraints(
            &mut array,
            &[ParamConstraint::Items(&[
                ParamConstraint::MinLength(1),
                ParamConstraint::MaxLength(8),
            ])],
        );
        assert_eq!(array["items"]["type"], "string");
        assert_eq!(array["items"]["minLength"], 1);
        assert_eq!(array["items"]["maxLength"], 8);

        // A parameter without an `items` schema still gets one.
        let mut bare = json!({ "type": "array" });
        apply_constraints(
            &mut bare,
            &[ParamConstraint::Items(&[ParamConstraint::Format("email")])],
        );
        assert_eq!(bare["items"]["format"], "email");
    }
}
