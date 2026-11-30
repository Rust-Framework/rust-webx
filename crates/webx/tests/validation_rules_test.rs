//! End-to-end coverage for the declarative validation rule set and its
//! `#[rule]` aliases: every rule rejects through the same `400 errors` envelope
//! before the handler runs.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use webx::*;

#[derive(Debug, WebxRequestMeta)]
#[allow(dead_code)] // the fields exist to be validated
struct AccountRequest {
    #[required]
    name: Option<String>,
    #[length(min = 3, max = 8)]
    nickname: String,
    #[email]
    email: String,
    #[url]
    site: String,
    #[uuid]
    id: String,
    #[phone]
    mobile: String,
    #[id_card]
    card: String,
    #[pattern = "^[a-z0-9-]+$"]
    slug: String,
    #[one_of("draft", "published")]
    state: String,
    #[starts_with = "ord_"]
    code: String,
    #[ends_with = ".pdf"]
    file: String,
    #[contains = "@"]
    handle: String,
    #[multiple_of = 5]
    seats: u32,
    #[each(length(min = 2, max = 4))]
    tags: Vec<String>,
    #[validate(eq_field = "state")]
    confirm_state: String,
}

#[post("/api/accounts")]
impl IRequest<AccountResponse> for AccountRequest {}

#[derive(Debug, Serialize, Deserialize)]
struct AccountResponse {
    name: String,
}

#[derive(Default)]
struct AccountHandler;

#[handler]
#[async_trait::async_trait]
impl IRequestHandler<AccountRequest, AccountResponse> for AccountHandler {
    async fn handle(&mut self, req: AccountRequest) -> ActionResult<AccountResponse> {
        Ok(AccountResponse {
            name: req.name.unwrap_or_default(),
        })
    }
}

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

async fn create(port: u16, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/accounts"))
        .json(&body)
        .send()
        .await
        .expect("request")
}

fn valid_body() -> serde_json::Value {
    serde_json::json!({
        "name": "alice",
        "nickname": "alice",
        "email": "alice@example.com",
        "site": "https://example.com/a?b=1",
        "id": "550e8400-e29b-41d4-a716-446655440000",
        "mobile": "+14155550123",
        "card": "11010519491231002X",
        "slug": "my-slug-1",
        "state": "draft",
        "code": "ord_1",
        "file": "invoice.pdf",
        "handle": "a@b",
        "seats": 10,
        "tags": ["ok", "fine"],
        "confirm_state": "draft"
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_rule_reports_through_the_same_errors_envelope() {
    let port = free_port();
    let handle = spawn_host(port).await;

    let response = create(
        port,
        serde_json::json!({
            "name": null,
            "nickname": "ab",
            "email": "nope",
            "site": "ftp://x",
            "id": "123",
            "mobile": "123",
            "card": "123",
            "slug": "Bad Slug!",
            "state": "archived",
            "code": "x-1",
            "file": "a.txt",
            "handle": "nobody",
            "seats": 7,
            "tags": ["a", "toolong"],
            "confirm_state": "published"
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.headers().get("content-type").expect("ct"),
        "application/problem+json"
    );
    let problem: serde_json::Value = response.json().await.expect("json");
    let errors = &problem["errors"];

    let expected = [
        ("name", "is required"),
        ("nickname", "at least 3 characters"),
        ("email", "valid email"),
        ("site", "valid URL"),
        ("id", "valid UUID"),
        ("mobile", "valid phone"),
        ("card", "valid ID card"),
        ("slug", "required format"),
        ("state", "must be one of"),
        ("code", "must start with"),
        ("file", "must end with"),
        ("handle", "must contain"),
        ("seats", "multiple of"),
        ("tags", "item at index 0"),
        ("confirm_state", "must match"),
    ];
    for (field, fragment) in expected {
        let message = errors[field][0].as_str().unwrap_or_else(|| {
            panic!("missing error for `{field}` in {problem}");
        });
        assert!(
            message.contains(fragment),
            "`{field}`: expected `{fragment}` in `{message}`"
        );
    }

    handle.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_valid_request_passes_every_rule() {
    let port = free_port();
    let handle = spawn_host(port).await;

    let response = create(port, valid_body()).await;
    assert_eq!(response.status(), 200);
    let created: AccountResponse = response.json().await.expect("json");
    assert_eq!(created.name, "alice");

    handle.shutdown();
}
