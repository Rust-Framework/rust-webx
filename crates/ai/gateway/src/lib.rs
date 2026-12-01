//! OpenAI-compatible HTTP surface for `rust-webx-ai` gateways.
//!
//! This crate is the HTTP adapter around [`GatewayExecutor`]:
//! it owns the `/v1/chat/completions` request/response shapes and SSE encoding,
//! while routing, providers, quota and usage stay in `rust-webx-ai`.
//!
//! Assemble the HTTP surface from the composition root with
//! [`AiGatewayHostBuilderExt::add_ai_gateway`]; calling that method also links
//! this crate's compile-time route inventory into the binary.

use std::sync::Arc;

use webx::HostBuilder;
use webx_ai::{GatewayExecutor, OpenAiErrorWriter};

pub mod auth;
pub mod handler;
pub mod health;
pub mod request;
pub mod response;
pub mod sse;

pub use auth::StoreApiKeyValidator;
pub use handler::{OpenAiChatHandler, OpenAiModelsHandler, OpenAiModelsRequest};
pub use health::GatewayHealth;
pub use request::{
    OpenAiChatRequest, OpenAiFunction, OpenAiMessage, OpenAiTool, OpenAiToolCall,
    OpenAiToolDefinition, StopValue,
};
pub use response::OpenAiErrorResult;
pub use sse::OpenAiSseEncoder;

/// `HostBuilder` registration for the OpenAI-compatible gateway surface.
///
/// This is a domain extension, not a built-in host capability: depending on
/// this crate and importing the trait is the opt-in. The trait only writes the
/// framework's existing composition slots, so it introduces no third builder
/// state and no ambient registration.
///
/// The verb is `add_*`, not `use_*`: a gateway surface is an appended HTTP
/// surface with its own route inventory, not a replacement of a single framework
/// port. This mirrors `add_redis` / `add_outbox` / `add_stripe`. The executor is
/// taken as the concrete `Arc<GatewayExecutor>` because 2.x only permits
/// additive API changes; promoting it to an `IGatewayExecutor` port (P9) is a
/// 3.x change that needs a second implementation and a contract suite.
pub trait AiGatewayHostBuilderExt: Sized {
    /// Register the data-plane executor and the OpenAI error writer.
    ///
    /// **Slot:** `add_*` — appends one gateway surface to the builder state.
    /// Internally it writes the executor through `register` and the error
    /// writer through `add_error_writer`; no third composition slot is created.
    /// Calling this method also anchors this crate's compile-time route
    /// inventory (`/v1/chat/completions`, `/v1/models`) in the final binary.
    ///
    /// ```ignore
    /// use std::sync::Arc;
    /// use webx::Host;
    /// use webx_ai_gateway::AiGatewayHostBuilderExt;
    ///
    /// Host::builder()
    ///     .add_ai_gateway(Arc::new(executor))
    ///     .build();
    /// ```
    fn add_ai_gateway(self, executor: Arc<GatewayExecutor>) -> Self;
}

impl AiGatewayHostBuilderExt for HostBuilder {
    fn add_ai_gateway(self, executor: Arc<GatewayExecutor>) -> Self {
        // Keep the route inventory from being dead-stripped even when the
        // application only names this extension method.
        let _ = std::any::type_name::<OpenAiChatHandler>();
        self.register(move |services| services.instance(executor))
            .add_error_writer(Arc::new(OpenAiErrorWriter::new()))
    }
}

/// Legacy no-op that forced this crate's route inventory into the binary.
///
/// Retained for source compatibility; prefer
/// [`AiGatewayHostBuilderExt::add_ai_gateway`], which both registers the
/// executor and anchors the inventory. This function has no side effects and is
/// not needed after migration.
pub fn install() {}
