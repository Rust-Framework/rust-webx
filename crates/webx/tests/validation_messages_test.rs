//! Message overrides (literal + resource key) and nested-object validation.
//!
//! Proves the three things the iteration was about:
//! 1. a rule's message can be replaced with literal text;
//! 2. a `message_key` resolves through the host's `IStringLocalizer`, with the
//!    generated English default as the fallback when no localizer/key exists;
//! 3. `#[validate(nested)]` on a body object runs the nested model's rules
//!    (including `required`, `each` and cross-field), keyed as `address.city`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use webx::*;

static HANDLED: AtomicUsize = AtomicUsize::new(0);

const RESOURCES_EN: &str = r#"{
    "validation.username.too_short": "Username must be at least 3 characters."
}"#;

#[derive(Debug, Deserialize, WebxRequestMeta)]
#[allow(dead_code)] // the fields exist to be validated
struct Address {
    #[length(min = 2, max = 40)]
    city: String,
    #[pattern("^[0-9]{6}$", message = "The postal code must be six digits.")]
    zip: String,
    #[required]
    street: Option<String>,
    #[each(email)]
    contacts: Vec<String>,
    #[validate(eq_field = "zip")]
    zip_confirm: String,
}

#[derive(Debug, WebxRequestMeta)]
#[allow(dead_code)]
struct ProfileRequest {
    #[length(min = 3, max = 32, message_key = "validation.username.too_short")]
    username: String,
    #[email(message = "邮箱格式不正确")]
    email: String,
    #[frombody]
    #[validate(nested)]
    address: Address,
}

#[post("/api/profile")]
impl IRequest<ProfileResponse> for ProfileRequest {}

#[derive(Debug, Serialize, Deserialize)]
struct ProfileResponse {
    username: String,
}

#[derive(Default)]
struct ProfileHandler;

#[handler]
#[async_trait::async_trait]
impl IRequestHandler<ProfileRequest, ProfileResponse> for ProfileHandler {
    async fn handle(&mut self, req: ProfileRequest) -> ActionResult<ProfileResponse> {
        HANDLED.fetch_add(1, Ordering::SeqCst);
        Ok(ProfileResponse {
            username: req.username,
        })
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
    listener.local_addr().expect("addr").port()
}

/// `localized` decides whether the host gets a localizer at all: without one,
/// `message_key` must fall back to the generated English default.
async fn spawn_host(port: u16, localized: bool) -> ServerHandle {
    let address = format!("127.0.0.1:{port}");
    let mut builder = Host::builder().mode(AppMode::Development).no_spa();
    if localized {
        builder =
            builder.use_localization(LocalizationOptions::none().resources("en", RESOURCES_EN));
    }
    let host = builder.build();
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
        "username": "ab",
        "email": "nope",
        "address": {
            "city": "x",
            "zip": "12",
            "contacts": ["ok@example.com", "bad"],
            "zip_confirm": "34"
            // "street" omitted on purpose: `Option` in the type, `required` by rule.
        }
    })
}

fn valid_body() -> serde_json::Value {
    serde_json::json!({
        "username": "alice",
        "email": "alice@example.com",
        "address": {
            "city": "Shanghai",
            "zip": "200000",
            "street": "Nanjing Road 1",
            "contacts": ["bob@example.com"],
            "zip_confirm": "200000"
        }
    })
}

async fn post(port: u16, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/profile"))
        .json(&body)
        .send()
        .await
        .expect("request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn literal_overrides_and_nested_rules_run_before_the_handler() {
    let port = free_port();
    let handle = spawn_host(port, false).await;
    HANDLED.store(0, Ordering::SeqCst);

    let response = post(port, invalid_body()).await;
    assert_eq!(response.status(), 400);
    let problem: serde_json::Value = response.json().await.expect("json");
    let errors = &problem["errors"];
    println!("INVALID -> {problem}");

    assert_eq!(errors["email"][0], "邮箱格式不正确");
    // Nested object: rules run and the key is prefixed with the field name.
    // The default text names the nested field itself, like ASP.NET ModelState.
    assert_eq!(
        errors["address.city"][0],
        "The `city` field must be at least 2 characters."
    );
    assert_eq!(
        errors["address.zip"][0],
        "The postal code must be six digits."
    );
    assert_eq!(
        errors["address.street"][0],
        "The `street` field is required."
    );
    assert_eq!(
        errors["address.contacts"][0],
        "The `contacts` item at index 1 must be a valid email address."
    );
    assert_eq!(
        errors["address.zip_confirm"][0],
        "The `zip_confirm` field must match `zip`."
    );
    // No localizer attached: the key falls back to the English default.
    assert_eq!(
        errors["username"][0],
        "The `username` field must be at least 3 characters."
    );
    assert_eq!(HANDLED.load(Ordering::SeqCst), 0);

    let response = post(port, valid_body()).await;
    assert_eq!(response.status(), 200);
    assert_eq!(HANDLED.load(Ordering::SeqCst), 1);

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_key_resolves_through_the_host_localizer() {
    let port = free_port();
    let handle = spawn_host(port, true).await;

    let response = post(port, invalid_body()).await;
    assert_eq!(response.status(), 400);
    let problem: serde_json::Value = response.json().await.expect("json");
    let errors = &problem["errors"];
    println!("LOCALIZED -> {problem}");

    assert_eq!(
        errors["username"][0],
        "Username must be at least 3 characters."
    );
    assert_eq!(
        errors["address.city"][0],
        "The `city` field must be at least 2 characters."
    );

    handle.shutdown();
}
