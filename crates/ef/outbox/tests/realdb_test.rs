//! Real-database (MySQL / PostgreSQL) verification for the EF outbox, inbox and
//! dead-letter adapter.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! # MySQL: reads MYSQL_HOST / MYSQL_USER / MYSQL_PWD, database `rust_ef_test`
//! cargo test -p rust-webx-outbox-ef --features mysql --tests -- --ignored
//!
//! # PostgreSQL: reads the local connection file listed below (no secret is
//! # printed or persisted); database `postgres`.
//! cargo test -p rust-webx-outbox-ef --features postgres --tests -- --ignored
//! ```
//!
//! The suite runs the shared framework contracts (outbox enqueue / claim /
//! delivery / retry / dead-letter / purge, inbox claim / commit / duplicate /
//! release / expired-lease reclaim, and the DLQ list / replay / deny gate)
//! against a live server. Only the framework's own `webx_outbox` / `webx_inbox`
//! tables are dropped and recreated; other objects are never touched.
//!
//! Secret handling: the PostgreSQL connection file is read in-process only, the
//! built connection string is never logged, and no password or DSN is written
//! to disk or committed.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::{Arc, Mutex};

use rust_dix::{ScopeFactory, ServiceCollection};
use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_webx_outbox_ef::{
    register_consistency_model, EfDeadLetterStore, OutboxDbContextExt,
    OutboxEfServiceCollectionExt, OutboxMessage, OutboxOptions,
};
use webx_outbox::{
    DeadLetterReplayService, DenyAllReplayAuthorizer, IDeadLetterStore, IInboxStore, IOutbox,
    IReplayAuthorizer, InboxContractSeeder, OutboxContractSeeder,
};

/// Local PostgreSQL connection file (read in-process; never logged).
#[cfg(feature = "postgres")]
const PG_CONNECTION_FILE: &str = r"D:\工作管理\个人资料\PostgreSQL连接信息.md";

/// Shared fixture bound to one real-database connection.
struct RealdbSeeder {
    options: Arc<DbContextOptions>,
    provider: Mutex<Option<Arc<rust_dix::ServiceProvider>>>,
}

impl RealdbSeeder {
    fn new(options: Arc<DbContextOptions>) -> Self {
        Self {
            options,
            provider: Mutex::new(None),
        }
    }

    /// Register the consistency model, drop only the framework tables, and
    /// bootstrap the schema for a repeatable run.
    async fn prepare_schema(&self) {
        let mut ctx = DbContext::from_options(&self.options).expect("context");
        register_consistency_model(&mut ctx);
        ctx.ensure_deleted()
            .await
            .expect("drop only the framework consistency tables");
        ctx.bootstrap().await.expect("bootstrap schema");
    }

    fn provider(&self) -> Arc<rust_dix::ServiceProvider> {
        let provider = self.provider.lock().expect("provider lock");
        provider
            .as_ref()
            .expect("prepare() runs before store()")
            .clone()
    }
}

#[async_trait::async_trait]
impl OutboxContractSeeder for RealdbSeeder {
    async fn prepare(&self) {
        self.prepare_schema().await;
        let scoped = Arc::clone(&self.options);
        let provider = ServiceCollection::new()
            .scoped::<DbContext>(move |_| {
                let mut ctx = DbContext::from_options(&scoped).expect("context");
                register_consistency_model(&mut ctx);
                Arc::new(ctx)
            })
            .add_outbox_ef(OutboxOptions::default().disabled())
            .build()
            .expect("provider");
        *self.provider.lock().expect("provider lock") = Some(provider);
    }

    fn store(&self) -> Arc<dyn IOutbox> {
        self.provider().get::<dyn IOutbox>().expect("outbox port")
    }

    async fn seed(&self, id: &str, event_name: &str, payload: &str) {
        let mut ctx = DbContext::from_options(&self.options).expect("context");
        register_consistency_model(&mut ctx);
        ctx.enqueue_outbox_wire(id, event_name, payload)
            .expect("enqueue");
        ctx.save_changes().await.expect("save outbox row");
    }
}

#[async_trait::async_trait]
impl InboxContractSeeder for RealdbSeeder {
    async fn prepare(&self) {
        self.prepare_schema().await;
        let scoped = Arc::clone(&self.options);
        let provider = ServiceCollection::new()
            .scoped::<DbContext>(move |_| {
                let mut ctx = DbContext::from_options(&scoped).expect("context");
                register_consistency_model(&mut ctx);
                Arc::new(ctx)
            })
            .add_outbox_ef(OutboxOptions::default().disabled())
            .build()
            .expect("provider");
        *self.provider.lock().expect("provider lock") = Some(provider);
    }

    fn store(&self) -> Arc<dyn IInboxStore> {
        self.provider()
            .get::<dyn IInboxStore>()
            .expect("inbox port")
    }
}

/// Build the MySQL options from `MYSQL_HOST` / `MYSQL_USER` / `MYSQL_PWD`.
///
/// Returns `None` (without printing the secret) when the host/user are not
/// configured, so an opt-in `--ignored` run can skip the provider.
#[cfg(feature = "mysql")]
fn mysql_options() -> Option<Arc<DbContextOptions>> {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;

    let host = std::env::var("MYSQL_HOST").ok()?;
    let user = std::env::var("MYSQL_USER").ok()?;
    let password = std::env::var("MYSQL_PWD").ok()?;
    if host.trim().is_empty() || user.trim().is_empty() {
        return None;
    }
    let url = format!(
        "mysql://{}:{}@{}/rust_ef_test",
        url_encode(user.trim()),
        url_encode(password.trim()),
        host.trim()
    );
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql_with(&url, |options| {
        options.insecure();
    });
    Some(Arc::new(builder.build()))
}

/// Read the local PostgreSQL connection file in-process and build a
/// key-value connection string. The password never leaves this process.
#[cfg(feature = "postgres")]
fn postgres_options() -> Option<Arc<DbContextOptions>> {
    use rust_ef_postgres::DbContextOptionsBuilderExt as _;

    let contents = std::fs::read_to_string(PG_CONNECTION_FILE).ok()?;
    let host = after_label(&contents, "公网 IP：")?;
    let password = after_label(&contents, "PGPASSWORD='")?.split('\'').next()?;
    if host.is_empty() || password.is_empty() {
        return None;
    }
    let url = format!(
        "postgres://postgres:{}@{}/postgres",
        url_encode(password),
        host
    );
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_postgres_with(&url, |options| {
        options.insecure();
    });
    Some(Arc::new(builder.build()))
}

/// Return the trim-started tail of the line containing `label`, stopping at a
/// whitespace or comma.
#[cfg(feature = "postgres")]
fn after_label<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    let index = text.find(label)?;
    let tail = &text[index + label.len()..];
    let end = tail
        .find(|c: char| c.is_whitespace() || c == ',' || c == '，')
        .unwrap_or(tail.len());
    Some(tail[..end].trim())
}

/// Percent-encode a URI user/password component (MySQL and PostgreSQL).
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn url_encode(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => c.to_string(),
            _ => format!("%{:02X}", c as u32),
        })
        .collect()
}

fn dead_row(id: &str, dead_lettered_at: i64) -> OutboxMessage {
    OutboxMessage {
        id: id.to_string(),
        event_name: "order.failed".to_string(),
        payload: "{}".to_string(),
        attempts: 3,
        next_attempt_at: dead_lettered_at,
        locked_until: 0,
        delivered_at: None,
        dead_lettered_at: Some(dead_lettered_at),
        last_error: Some("boom".to_string()),
        created_at: dead_lettered_at,
        partition_key: None,
    }
}

/// Authorizer that allows every replay (used only by this test).
struct AllowAllAuthorizer;

#[async_trait::async_trait]
impl IReplayAuthorizer for AllowAllAuthorizer {
    async fn authorize_replay(&self, _actor: &str, _id: &str) -> webx_core::error::Result<()> {
        Ok(())
    }
}

/// DLQ verification against the live server: newest-first listing, the
/// deny-by-default gate, and an authorized replay resetting the row to pending.
async fn exercise_dlq(options: &Arc<DbContextOptions>) {
    let mut ctx = DbContext::from_options(options).expect("context");
    register_consistency_model(&mut ctx);
    ctx.ensure_deleted()
        .await
        .expect("drop only the framework consistency tables");
    ctx.bootstrap().await.expect("bootstrap schema");
    ctx.add(dead_row("old", 100));
    ctx.add(dead_row("new", 200));
    ctx.save_changes().await.expect("seed dead-lettered rows");

    let scoped = Arc::clone(options);
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| {
            let mut ctx = DbContext::from_options(&scoped).expect("context");
            register_consistency_model(&mut ctx);
            Arc::new(ctx)
        })
        .add_outbox_ef(OutboxOptions::default().disabled())
        .build()
        .expect("provider");
    let services: Arc<dyn ScopeFactory> = provider.clone();
    let dlq: Arc<dyn IDeadLetterStore> = Arc::new(EfDeadLetterStore::new(services));

    let listed = dlq.list(10).await.expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["new", "old"],
        "the DLQ lists newest first"
    );

    // The deny-all authorizer blocks replay and leaves the row untouched (403).
    let deny = DeadLetterReplayService::new(dlq.clone(), Arc::new(DenyAllReplayAuthorizer));
    let error = deny
        .replay("old", "alice")
        .await
        .expect_err("the deny-all authorizer must reject replay");
    assert_eq!(error.status_code(), 403);
    let listed = dlq.list(10).await.expect("list after deny");
    let row = listed.iter().find(|row| row.id == "old").expect("old row");
    assert_eq!(row.attempts, 3);
    assert_eq!(row.last_error.as_deref(), Some("boom"));

    // An authorized replay resets the row back to the pending stream.
    let allow = DeadLetterReplayService::new(dlq.clone(), Arc::new(AllowAllAuthorizer));
    allow.replay("old", "ops").await.expect("authorized replay");
    let listed = dlq.list(10).await.expect("list after replay");
    assert!(
        listed.iter().all(|row| row.id != "old"),
        "the replayed row leaves the DLQ"
    );
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_HOST/MYSQL_USER/MYSQL_PWD); run with --ignored"]
async fn mysql_outbox_inbox_dlq_lifecycle() {
    let Some(options) = mysql_options() else {
        eprintln!("skip: MySQL env vars are not set (real-database test)");
        return;
    };

    webx_outbox::run_contract(|| RealdbSeeder::new(Arc::clone(&options)), 6).await;
    webx_outbox::run_inbox_contract(|| RealdbSeeder::new(Arc::clone(&options))).await;
    exercise_dlq(&options).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (local connection file); run with --ignored"]
async fn postgres_outbox_inbox_dlq_lifecycle() {
    let Some(options) = postgres_options() else {
        eprintln!("skip: PostgreSQL connection file is not available (real-database test)");
        return;
    };

    webx_outbox::run_contract(|| RealdbSeeder::new(Arc::clone(&options)), 6).await;
    webx_outbox::run_inbox_contract(|| RealdbSeeder::new(Arc::clone(&options))).await;
    exercise_dlq(&options).await;
}
