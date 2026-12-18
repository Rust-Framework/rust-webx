//! The rust-ef inbox store satisfies the shared `IInboxStore` contract.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use rust_dix::{ScopeFactory, ServiceCollection};
use rust_ef::db_context::DbContext;
use rust_ef::db_context::DbContextOptionsBuilder;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_outbox_ef::{
    register_consistency_model, OutboxEfServiceCollectionExt, OutboxOptions,
};
use webx_outbox::{IInboxStore, InboxContractSeeder};

struct EfInboxSeeder {
    options: Arc<rust_ef::db_context::DbContextOptions>,
    provider: Mutex<Option<Arc<rust_dix::ServiceProvider>>>,
}

impl EfInboxSeeder {
    fn new() -> Self {
        let mut builder = DbContextOptionsBuilder::new();
        builder.use_sqlite_in_memory();
        Self {
            options: Arc::new(builder.build()),
            provider: Mutex::new(None),
        }
    }
}

#[async_trait]
impl InboxContractSeeder for EfInboxSeeder {
    async fn prepare(&self) {
        let mut ctx = DbContext::from_options(&self.options).expect("context");
        register_consistency_model(&mut ctx);
        ctx.bootstrap().await.expect("bootstrap schema");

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
        let provider = self.provider.lock().expect("provider lock");
        let provider = provider.as_ref().expect("prepare() runs before store()");
        provider.get::<dyn IInboxStore>().expect("inbox port")
    }
}

#[tokio::test]
async fn the_ef_inbox_satisfies_the_framework_contract() {
    webx_outbox::run_inbox_contract(EfInboxSeeder::new).await;
}

/// Same-transaction inbox claim through the `DbContext` extension: the claim
/// row, business write and commit share one transaction.
#[tokio::test]
async fn claim_inbox_in_a_transaction_commits_once() {
    use rust_webx_outbox_ef::InboxDbContextExt;

    let seeder = EfInboxSeeder::new();
    seeder.prepare().await;
    let provider = seeder
        .provider
        .lock()
        .expect("provider lock")
        .clone()
        .expect("provider");

    let mut ctx = provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped DbContext");

    let claim = ctx
        .claim_inbox("consumer", "evt-9", "order.placed", "{}", None, 60)
        .await
        .expect("claim");
    assert_eq!(claim, webx_outbox::InboxClaim::Started);

    // The duplicate delivery within the same transaction resolves to duplicate.
    let again = ctx
        .claim_inbox("consumer", "evt-9", "order.placed", "{}", None, 60)
        .await
        .expect("second claim");
    assert_eq!(again, webx_outbox::InboxClaim::Duplicate);

    ctx.commit_inbox("consumer", "evt-9").await.expect("commit");
    ctx.save_changes().await.expect("transaction commits");

    // A later delivery after the commit is a duplicate on a fresh context.
    let mut ctx = provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped DbContext");
    let after = ctx
        .claim_inbox("consumer", "evt-9", "order.placed", "{}", None, 60)
        .await
        .expect("claim after commit");
    assert_eq!(after, webx_outbox::InboxClaim::Duplicate);
}
