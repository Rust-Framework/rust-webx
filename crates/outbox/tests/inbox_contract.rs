//! The built-in in-memory inbox satisfies the shared `IInboxStore` contract.

use std::sync::Arc;

use async_trait::async_trait;
use webx_outbox::{run_inbox_contract, IInboxStore, InMemoryInbox, InboxContractSeeder};

struct MemorySeeder {
    inbox: Arc<InMemoryInbox>,
}

impl MemorySeeder {
    fn new() -> Self {
        Self {
            inbox: Arc::new(InMemoryInbox::new()),
        }
    }
}

#[async_trait]
impl InboxContractSeeder for MemorySeeder {
    async fn prepare(&self) {}

    fn store(&self) -> Arc<dyn IInboxStore> {
        Arc::clone(&self.inbox) as Arc<dyn IInboxStore>
    }
}

#[tokio::test]
async fn in_memory_store_satisfies_the_inbox_contract() {
    run_inbox_contract(MemorySeeder::new).await;
}
