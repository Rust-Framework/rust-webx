//! Composition options for the OpenAI-compatible gateway surface.
//!
//! Every knob has a default that reproduces the 2.16 behavior: the default
//! principal resolver, default wire frames and the plain `OpenAiErrorWriter`
//! are what [`AiGatewayOptions::default`] builds. A custom resolver, mapper or
//! wire shape replaces one slot without touching the others.

use std::fmt;
use std::sync::Arc;

use webx_ai::{
    IGatewayPrincipalResolver, IOpenAiErrorMapper, IdentityPrincipalResolver, OpenAiErrorWriter,
};

/// OpenAI wire frame options.
///
/// These only affect the SSE boundary frames (the usage chunk and the
/// `[DONE]` sentinel); chunk content is unchanged. The defaults match the
/// 2.16 encoder: a usage frame is emitted, and `[DONE]` closes the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiWireOptions {
    /// Whether to encode the final [`Usage`](webx_ai::Usage) event as a usage
    /// chunk. `false` drops the usage frame entirely.
    pub include_usage_frame: bool,
    /// Whether to append the `data: [DONE]` sentinel after a terminal frame
    /// (success or error). `false` omits the sentinel.
    pub done_sentinel: bool,
}

impl Default for OpenAiWireOptions {
    fn default() -> Self {
        Self {
            include_usage_frame: true,
            done_sentinel: true,
        }
    }
}

impl OpenAiWireOptions {
    /// All-default wire options (usage frame on, sentinel on).
    pub fn new() -> Self {
        Self::default()
    }

    /// Toggle the usage frame.
    pub fn with_usage_frame(mut self, enabled: bool) -> Self {
        self.include_usage_frame = enabled;
        self
    }

    /// Toggle the `[DONE]` sentinel.
    pub fn with_done_sentinel(mut self, enabled: bool) -> Self {
        self.done_sentinel = enabled;
        self
    }
}

/// Options assembled by `add_ai_gateway_with`.
///
/// Fields are private; read them through the accessors and mutate through the
/// `with_*` builders. The held resolver and mapper are trait objects, so the
/// [`Debug`](fmt::Debug) implementation reports only their presence, not the
/// internal dependency details.
pub struct AiGatewayOptions {
    wire: OpenAiWireOptions,
    principal_resolver: Arc<dyn IGatewayPrincipalResolver>,
    error_mapper: Option<Arc<dyn IOpenAiErrorMapper>>,
    error_path_prefixes: Vec<String>,
}

impl AiGatewayOptions {
    /// Default options: identity resolver, default wire frames, plain error
    /// writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the wire frame options.
    pub fn with_wire_options(mut self, wire: OpenAiWireOptions) -> Self {
        self.wire = wire;
        self
    }

    /// Replace the principal projection strategy.
    pub fn with_principal_resolver(mut self, resolver: Arc<dyn IGatewayPrincipalResolver>) -> Self {
        self.principal_resolver = resolver;
        self
    }

    /// Attach a business error mapper to the error writer.
    pub fn with_error_mapper(mut self, mapper: Arc<dyn IOpenAiErrorMapper>) -> Self {
        self.error_mapper = Some(mapper);
        self
    }

    /// Replace the error writer's matched path prefixes (default `/v1/`).
    pub fn with_error_path_prefixes(
        mut self,
        prefixes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.error_path_prefixes = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Wire frame options.
    pub fn wire(&self) -> &OpenAiWireOptions {
        &self.wire
    }

    /// Principal projection strategy.
    pub fn principal_resolver(&self) -> &Arc<dyn IGatewayPrincipalResolver> {
        &self.principal_resolver
    }

    /// Build the error writer for these options.
    ///
    /// The mapper wins over the built-in status classification when present;
    /// the prefix list selects which routes the writer handles.
    pub fn error_writer(&self) -> OpenAiErrorWriter {
        let mut writer = OpenAiErrorWriter::new();
        if !self.error_path_prefixes.is_empty() {
            writer = writer.with_path_prefixes(self.error_path_prefixes.clone());
        }
        if let Some(mapper) = &self.error_mapper {
            writer = writer.with_mapper(Arc::clone(mapper));
        }
        writer
    }
}

impl Default for AiGatewayOptions {
    fn default() -> Self {
        Self {
            wire: OpenAiWireOptions::default(),
            principal_resolver: Arc::new(IdentityPrincipalResolver),
            error_mapper: None,
            error_path_prefixes: Vec::new(),
        }
    }
}

impl fmt::Debug for AiGatewayOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiGatewayOptions")
            .field("wire", &self.wire)
            .field("has_principal_resolver", &true)
            .field("has_error_mapper", &self.error_mapper.is_some())
            .field("error_path_prefixes", &self.error_path_prefixes)
            .finish()
    }
}
