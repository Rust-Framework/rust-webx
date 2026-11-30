//! Showcase: one request type + one thin handler.
//!
//! Every input contract lives on the request (aliases and `#[validate]`), the
//! handler only writes business logic, and the same declaration drives the
//! OpenAPI schema. The tests prove two things end to end:
//!
//! 1. every rule rejects before the handler — the handler counter stays at 0
//!    for the invalid request and becomes 1 only for a valid one;
//! 2. the declaration reaches the generated schema (`minLength`, `pattern`,
//!    `enum`, `format`, `multipleOf`, `items`, `required`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use webx::*;

/// Counts handler invocations, so a passing invalid request proves the handler
/// was never entered.
static HANDLED: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, WebxRequestMeta)]
#[allow(dead_code)] // the fields exist to be validated
pub struct RegisterRequest {
    #[required]
    #[length(min = 3, max = 32)]
    #[pattern = "^[a-z][a-z0-9_]*$"]
    pub username: String,

    #[email]
    pub email: String,

    #[phone]
    pub phone: String,

    #[length(min = 8, max = 64)]
    pub password: String,

    /// Must repeat `password` exactly.
    #[validate(eq_field = "password")]
    pub confirm_password: String,

    #[range(min = 18, max = 120)]
    pub age: u8,

    #[one_of("free", "pro", "enterprise")]
    pub plan: String,

    #[url]
    pub callback_url: String,

    #[id_card]
    pub id_card: String,

    /// Every invited address must be a valid email.
    #[each(email)]
    pub invite_emails: Vec<String>,

    /// Seat packs are sold in blocks of six.
    #[multiple_of = 6]
    pub seat_count: u32,

    /// Optional in the type, mandatory for this endpoint.
    #[required]
    pub bio: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub user_id: String,
    pub plan: String,
    pub invites: usize,
}

#[derive(Default)]
pub struct RegisterHandler;

#[handler]
#[async_trait::async_trait]
impl IRequestHandler<RegisterRequest, RegisterResponse> for RegisterHandler {
    async fn handle(&mut self, req: RegisterRequest) -> ActionResult<RegisterResponse> {
        HANDLED.fetch_add(1, Ordering::SeqCst);

        // No input checks here: by the time this runs every field already
        // satisfies the declaration on `RegisterRequest`.
        Ok(RegisterResponse {
            user_id: format!("u_{}", req.username),
            plan: req.plan,
            invites: req.invite_emails.len(),
        })
    }
}

#[post("/api/register")]
impl IRequest<RegisterResponse> for RegisterRequest {}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
    listener.local_addr().expect("addr").port()
}

async fn spawn_host(port: u16) -> ServerHandle {
    let address = format!("127.0.0.1:{port}");
    let host = Host::builder().mode(AppMode::Development).no_spa().build();
    let handle = host.server_handle();
    tokio::spawn(async move {
        let _ = host.run_at(&address).await;
    });
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if reqwest::get(format!("{base}/health/live")).await.is_ok() {
            return handle;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host did not become ready");
}

fn invalid_body() -> serde_json::Value {
    serde_json::json!({
        "username": "a",
        "email": "nope",
        "phone": "123",
        "password": "short",
        "confirm_password": "different",
        "age": 12,
        "plan": "vip",
        "callback_url": "ftp://example.com",
        "id_card": "123",
        "invite_emails": ["ok@example.com", "bad"],
        "seat_count": 7
        // "bio" omitted on purpose: `Option` in the type, `required` by rule.
    })
}

fn valid_body() -> serde_json::Value {
    serde_json::json!({
        "username": "alice_01",
        "email": "alice@example.com",
        "phone": "+14155550123",
        "password": "s3cret-pass",
        "confirm_password": "s3cret-pass",
        "age": 30,
        "plan": "pro",
        "callback_url": "https://example.com/hooks/register",
        "id_card": "11010519491231002X",
        "invite_emails": ["bob@example.com"],
        "seat_count": 12,
        "bio": "backend engineer"
    })
}

async fn register(port: u16, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/register"))
        .json(&body)
        .send()
        .await
        .expect("request")
}

/// One test, two requests: the invalid one must never reach the handler, the
/// valid one must reach it exactly once. Running them sequentially keeps the
/// shared counter meaningful.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_declared_rule_rejects_before_the_handler_runs() {
    let port = free_port();
    let handle = spawn_host(port).await;
    HANDLED.store(0, Ordering::SeqCst);

    let response = register(port, invalid_body()).await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .expect("content-type"),
        "application/problem+json"
    );
    let problem: serde_json::Value = response.json().await.expect("json");
    let errors = &problem["errors"];

    // One message per rule, all in the same 400 envelope.
    let expected = [
        ("username", "at least 3 characters"),
        ("email", "valid email"),
        ("phone", "valid phone"),
        ("password", "at least 8 characters"),
        ("confirm_password", "must match `password`"),
        ("age", "at least 18"),
        ("plan", "must be one of"),
        ("callback_url", "valid URL"),
        ("id_card", "valid ID card"),
        ("invite_emails", "item at index 1 must be a valid email"),
        ("seat_count", "multiple of 6"),
        ("bio", "is required"),
    ];
    for (field, fragment) in expected {
        let message = errors[field][0]
            .as_str()
            .unwrap_or_else(|| panic!("missing error for `{field}` in {problem}"));
        assert!(
            message.contains(fragment),
            "`{field}`: expected `{fragment}` in `{message}`"
        );
    }
    println!(
        "INVALID -> {}",
        serde_json::to_string_pretty(&problem).unwrap()
    );
    assert_eq!(
        HANDLED.load(Ordering::SeqCst),
        0,
        "the handler ran for an invalid request"
    );

    let response = register(port, valid_body()).await;
    assert_eq!(response.status(), 200);
    let created: RegisterResponse = response.json().await.expect("json");
    assert_eq!(created.user_id, "u_alice_01");
    assert_eq!(created.plan, "pro");
    assert_eq!(created.invites, 1);
    assert_eq!(HANDLED.load(Ordering::SeqCst), 1);

    handle.shutdown();
}

#[test]
fn the_same_declaration_is_the_openapi_schema() {
    let options = LocalizationOptions::none();
    let localizer = StringLocalizer::new("en", &options).expect("localizer");
    let spec = generate_openapi_spec("Showcase", "3.0.0", &localizer);
    let schema = &spec["paths"]["/api/register"]["post"]["requestBody"]["content"]
        ["application/json"]["schema"];
    let properties = &schema["properties"];

    assert_eq!(properties["username"]["minLength"], 3);
    assert_eq!(properties["username"]["maxLength"], 32);
    assert_eq!(properties["username"]["pattern"], "^[a-z][a-z0-9_]*$");
    assert_eq!(properties["email"]["format"], "email");
    assert_eq!(properties["phone"]["format"], "phone");
    assert_eq!(properties["age"]["minimum"], 18.0);
    assert_eq!(properties["age"]["maximum"], 120.0);
    assert_eq!(
        properties["plan"]["enum"],
        serde_json::json!(["free", "pro", "enterprise"])
    );
    assert_eq!(properties["callback_url"]["format"], "url");
    assert_eq!(properties["id_card"]["format"], "id-card");
    assert_eq!(properties["seat_count"]["multipleOf"], 6.0);
    assert_eq!(properties["invite_emails"]["items"]["format"], "email");

    // `required` on an `Option<T>` turns it into a required body property.
    let required = schema["required"].as_array().expect("required array");
    assert!(
        required.iter().any(|name| name == "bio"),
        "`bio` must be required in the schema: {required:?}"
    );
}
