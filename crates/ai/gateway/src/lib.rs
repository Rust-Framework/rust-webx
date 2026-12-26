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
use webx_ai::GatewayExecutor;

pub mod auth;
pub mod handler;
pub mod health;
pub mod options;
pub mod request;
pub mod response;
pub mod sse;

pub use auth::{DefaultApiKeyClaimsPolicy, IApiKeyClaimsPolicy, StoreApiKeyValidator};
pub use handler::{OpenAiChatHandler, OpenAiModelsHandler, OpenAiModelsRequest};
pub use health::GatewayHealth;
pub use options::{AiGatewayOptions, OpenAiWireOptions};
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
///
/// The options-aware variant is
/// [`AiGatewayOptionsHostBuilderExt::add_ai_gateway_with`]; it is a separate
/// additive trait because growing an existing non-sealed extension trait would
/// break downstream implementors.
pub trait AiGatewayHostBuilderExt: Sized {
    /// Register the data-plane executor and the OpenAI error writer.
    ///
    /// **Slot:** `add_*` — appends one gateway surface to the builder state.
    /// Internally it writes the executor through `register` and the error
    /// writer through `add_error_writer`; no third composition slot is created.
    /// Calling this method also anchors this crate's compile-time route
    /// inventory (`/v1/chat/completions`, `/v1/models`) in the final binary.
    ///
    /// Equivalent to [`AiGatewayOptionsHostBuilderExt::add_ai_gateway_with`]
    /// with [`AiGatewayOptions::default`] (identity resolver, default wire
    /// frames, plain error writer).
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
        self.add_ai_gateway_with(executor, AiGatewayOptions::default())
    }
}

/// `HostBuilder` registration with explicit [`AiGatewayOptions`].
///
/// Kept separate from [`AiGatewayHostBuilderExt`] so the original extension
/// trait keeps its 2.15 surface (adding a required method to it would break
/// downstream implementors). Import this trait when configuring a principal
/// resolver, wire options or a custom error mapper:
///
/// ```ignore
/// use std::sync::Arc;
/// use webx::Host;
/// use webx_ai_gateway::{AiGatewayOptionsHostBuilderExt, AiGatewayOptions};
///
/// Host::builder()
///     .add_ai_gateway_with(Arc::new(executor), AiGatewayOptions::default())
///     .build();
/// ```
pub trait AiGatewayOptionsHostBuilderExt: Sized {
    /// Register the executor with explicit gateway composition options.
    ///
    /// Same slot as [`AiGatewayHostBuilderExt::add_ai_gateway`]; the options
    /// carry the principal resolver, wire frame options and a custom error
    /// mapper/prefixes. The [`AiGatewayOptions`] instance, the executor and the
    /// derived error writer are registered in the same composition pass; no
    /// second router or third builder state is introduced.
    fn add_ai_gateway_with(self, executor: Arc<GatewayExecutor>, options: AiGatewayOptions)
        -> Self;
}

impl AiGatewayOptionsHostBuilderExt for HostBuilder {
    fn add_ai_gateway_with(
        self,
        executor: Arc<GatewayExecutor>,
        options: AiGatewayOptions,
    ) -> Self {
        let options = Arc::new(options);
        let writer = options.error_writer();

        // Keep the route inventory from being dead-stripped even when the
        // application only names this extension method.
        let _ = std::any::type_name::<OpenAiChatHandler>();
        self.register(move |services| services.instance(Arc::clone(&options)).instance(executor))
            .add_error_writer(Arc::new(writer))
    }
}

/// Legacy no-op that forced this crate's route inventory into the binary.
///
/// Retained for source compatibility; prefer
/// [`AiGatewayHostBuilderExt::add_ai_gateway`], which both registers the
/// executor and anchors the inventory. This function has no side effects and is
/// not needed after migration.
pub fn install() {}
