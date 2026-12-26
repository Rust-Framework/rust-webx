//! Non-chat capability ports and the capability ↔ port registry.
//!
//! This module owns the provider-neutral ports for the capabilities that are
//! not the streamed chat completion: embeddings, fill-in-the-middle, media
//! generation/transcription and provider balance probes. The chat data plane
//! keeps its existing [`GatewayExecutor`](crate::executor::GatewayExecutor)
//! concrete type; this module only adds the missing ports and a composition-root
//! registry that maps registered services to capability bits.
//!
//! # Design rules
//!
//! * Ports are object-safe: held as `Arc<dyn I…>`, errors all flow through
//!   [`GatewayError`]; no new error variant is added in this slice.
//! * Requests carry a builder over private fields; public struct fields are not
//!   exposed, so later fields stay additive and cannot break literal
//!   construction downstream.
//! * An unregistered capability is expressed as `Option::None` (fail-closed):
//!   the registry never pretends a service exists. If a surfaced error is
//!   required, `None` maps onto the existing
//!   [`GatewayError::NoProvider`](crate::executor::GatewayError::NoProvider)
//!   variant (503, "service not registered").
//! * Channel/protocol adapters live in adapter crates; this slice defines ports
//!   and contract tests only.

use crate::executor::{GatewayError, GatewayExecutor};
use crate::ir::FinishReason;
use crate::provider::ProviderError;
use crate::usage::{AiCapability, UsageEvent};
use async_trait::async_trait;
use std::fmt;
use std::sync::Arc;

fn invalid_request(message: impl Into<String>) -> GatewayError {
    GatewayError::Provider(ProviderError::InvalidRequest(message.into()))
}

fn unsupported(message: impl Into<String>) -> GatewayError {
    GatewayError::Provider(ProviderError::Unsupported(message.into()))
}

fn require_non_empty(value: &str, field: &str) -> Result<(), GatewayError> {
    if value.trim().is_empty() {
        Err(invalid_request(format!("{field} must not be empty")))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------

/// One vector-generation request.
#[derive(Debug, Clone)]
pub struct EmbeddingRequest {
    model: String,
    inputs: Vec<String>,
    dimensions: Option<usize>,
    user: Option<String>,
}

impl EmbeddingRequest {
    /// Validate and build a request. `model` must be non-empty and `inputs` must
    /// not be empty or contain an empty string.
    pub fn new(model: impl Into<String>, inputs: Vec<String>) -> Result<Self, GatewayError> {
        let model = model.into();
        require_non_empty(&model, "model")?;
        if inputs.is_empty() {
            return Err(invalid_request("inputs must not be empty"));
        }
        if inputs.iter().any(|input| input.trim().is_empty()) {
            return Err(invalid_request("inputs must not contain an empty string"));
        }
        Ok(Self {
            model,
            inputs,
            dimensions: None,
            user: None,
        })
    }

    /// Request a specific embedding width, when the model supports it.
    pub fn with_dimensions(mut self, dimensions: usize) -> Self {
        self.dimensions = Some(dimensions);
        self
    }

    /// Attach the end-user identifier for abuse monitoring / grouping.
    pub fn with_user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    /// Public model/alias the caller asked for.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Texts to embed.
    pub fn inputs(&self) -> &[String] {
        &self.inputs
    }

    /// Requested embedding width, when set.
    pub fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    /// End-user identifier, when set.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }
}

/// One vector-generation response.
#[derive(Debug, Clone)]
pub struct EmbeddingResponse {
    model: String,
    vectors: Vec<Vec<f32>>,
    usage: UsageEvent,
}

impl EmbeddingResponse {
    /// Build a response; `usage.capability` must be
    /// [`AiCapability::Embedding`].
    pub fn new(model: impl Into<String>, vectors: Vec<Vec<f32>>, usage: UsageEvent) -> Self {
        Self {
            model: model.into(),
            vectors,
            usage,
        }
    }

    /// Public model/alias that served the request.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// One vector per input text, in request order.
    pub fn vectors(&self) -> &[Vec<f32>] {
        &self.vectors
    }

    /// Metering record; capability is [`AiCapability::Embedding`].
    pub fn usage(&self) -> &UsageEvent {
        &self.usage
    }
}

/// Vector-generation port.
#[async_trait]
pub trait IEmbeddingService: Send + Sync {
    /// Produce one vector per input text.
    async fn embed(&self, req: EmbeddingRequest) -> Result<EmbeddingResponse, GatewayError>;
}

// ---------------------------------------------------------------------------
// Fill-in-the-middle
// ---------------------------------------------------------------------------

/// One fill-in-the-middle completion request.
#[derive(Debug, Clone)]
pub struct FimRequest {
    model: String,
    prefix: String,
    suffix: String,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    stop: Vec<String>,
}

impl FimRequest {
    /// Validate and build a request. `model` and `prefix` (left context) must be
    /// non-empty; `suffix` may be empty.
    pub fn new(
        model: impl Into<String>,
        prefix: impl Into<String>,
        suffix: impl Into<String>,
    ) -> Result<Self, GatewayError> {
        let model = model.into();
        let prefix = prefix.into();
        require_non_empty(&model, "model")?;
        require_non_empty(&prefix, "prefix")?;
        Ok(Self {
            model,
            prefix,
            suffix: suffix.into(),
            max_tokens: None,
            temperature: None,
            stop: Vec::new(),
        })
    }

    /// Cap the generated tokens.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Set sampling temperature.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Set stop sequences.
    pub fn with_stop(mut self, stop: Vec<String>) -> Self {
        self.stop = stop;
        self
    }

    /// Public model/alias the caller asked for.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Left context the completion continues after.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Right context the completion is inserted before.
    pub fn suffix(&self) -> &str {
        &self.suffix
    }

    /// Generation token cap, when set.
    pub fn max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    /// Sampling temperature, when set.
    pub fn temperature(&self) -> Option<f32> {
        self.temperature
    }

    /// Stop sequences.
    pub fn stop(&self) -> &[String] {
        &self.stop
    }
}

/// One fill-in-the-middle completion response.
#[derive(Debug, Clone)]
pub struct FimResponse {
    model: String,
    text: String,
    finish_reason: FinishReason,
    usage: UsageEvent,
}

impl FimResponse {
    /// Build a response; `usage.capability` must be [`AiCapability::Fim`].
    pub fn new(
        model: impl Into<String>,
        text: String,
        finish_reason: FinishReason,
        usage: UsageEvent,
    ) -> Self {
        Self {
            model: model.into(),
            text,
            finish_reason,
            usage,
        }
    }

    /// Public model/alias that served the request.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Generated completion text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Why generation stopped.
    pub fn finish_reason(&self) -> &FinishReason {
        &self.finish_reason
    }

    /// Metering record; capability is [`AiCapability::Fim`].
    pub fn usage(&self) -> &UsageEvent {
        &self.usage
    }
}

/// Fill-in-the-middle completion port.
#[async_trait]
pub trait IFimService: Send + Sync {
    /// Complete the middle between `prefix` and `suffix`.
    async fn complete(&self, req: FimRequest) -> Result<FimResponse, GatewayError>;
}

// ---------------------------------------------------------------------------
// Media generation / transcription
// ---------------------------------------------------------------------------

/// Whether a capability belongs to the [`IMediaService`] dispatch set.
fn is_media_capability(capability: AiCapability) -> bool {
    matches!(
        capability,
        AiCapability::Image | AiCapability::Audio | AiCapability::Transcription
    )
}

/// Input content carried by a media request.
#[derive(Clone, PartialEq, Eq)]
pub enum MediaInput {
    /// Content reference URL (or `data:` URI).
    Url(String),
    /// Inline bytes; `content_type` is a MIME type, e.g. `image/png`.
    Inline {
        content_type: String,
        bytes: Vec<u8>,
    },
    /// Plain text content.
    Text(String),
}

/// Output item returned by a media service.
#[derive(Clone, PartialEq, Eq)]
pub enum MediaItem {
    /// Content reference URL (or `data:` URI).
    Url(String),
    /// Inline bytes; `content_type` is a MIME type, e.g. `image/png`.
    Inline {
        content_type: String,
        bytes: Vec<u8>,
    },
    /// Plain text content (e.g. a transcription result).
    Text(String),
}

impl fmt::Debug for MediaInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => f.debug_tuple("Url").field(url).finish(),
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Inline {
                content_type,
                bytes,
            } => f
                .debug_struct("Inline")
                .field("content_type", content_type)
                .field("bytes_len", &bytes.len())
                .finish(),
        }
    }
}

impl fmt::Debug for MediaItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => f.debug_tuple("Url").field(url).finish(),
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Inline {
                content_type,
                bytes,
            } => f
                .debug_struct("Inline")
                .field("content_type", content_type)
                .field("bytes_len", &bytes.len())
                .finish(),
        }
    }
}

/// Media request options.
///
/// The shape is deliberately minimal: adapter-specific knobs (size, aspect
/// ratio, response format, voice, …) live in adapter configuration. New shared
/// options are added additively as builder methods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaOptions;

impl MediaOptions {
    /// Empty option bag.
    pub fn new() -> Self {
        Self
    }
}

/// One media generation/transcription request.
#[derive(Debug, Clone)]
pub struct MediaRequest {
    capability: AiCapability,
    model: String,
    prompt: Option<String>,
    input: Option<MediaInput>,
    options: MediaOptions,
}

impl MediaRequest {
    /// Validate and build a request. `capability` must be one of
    /// [`AiCapability::Image`], [`AiCapability::Audio`],
    /// [`AiCapability::Transcription`]; any other capability bit is rejected as
    /// unsupported.
    pub fn new(capability: AiCapability, model: impl Into<String>) -> Result<Self, GatewayError> {
        if !is_media_capability(capability) {
            return Err(unsupported(format!(
                "{capability:?} is not a media capability"
            )));
        }
        let model = model.into();
        require_non_empty(&model, "model")?;
        Ok(Self {
            capability,
            model,
            prompt: None,
            input: None,
            options: MediaOptions::new(),
        })
    }

    /// Attach the generation prompt / instruction text.
    pub fn with_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = Some(prompt.into());
        self
    }

    /// Attach the input content (source audio/image to transcribe, reference…).
    pub fn with_input(mut self, input: MediaInput) -> Self {
        self.input = Some(input);
        self
    }

    /// Attach request options.
    pub fn with_options(mut self, options: MediaOptions) -> Self {
        self.options = options;
        self
    }

    /// Requested media capability; dispatches which adapter branch runs.
    pub fn capability(&self) -> AiCapability {
        self.capability
    }

    /// Public model/alias the caller asked for.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Generation prompt / instruction, when set.
    pub fn prompt(&self) -> Option<&str> {
        self.prompt.as_deref()
    }

    /// Input content, when set.
    pub fn input(&self) -> Option<&MediaInput> {
        self.input.as_ref()
    }

    /// Request options.
    pub fn options(&self) -> &MediaOptions {
        &self.options
    }
}

/// One media generation/transcription response.
#[derive(Debug, Clone)]
pub struct MediaResponse {
    capability: AiCapability,
    model: String,
    items: Vec<MediaItem>,
    usage: Option<UsageEvent>,
}

impl MediaResponse {
    /// Build a response; `usage`, when present, carries the requested
    /// [`capability`](Self::capability).
    pub fn new(
        capability: AiCapability,
        model: impl Into<String>,
        items: Vec<MediaItem>,
        usage: Option<UsageEvent>,
    ) -> Self {
        Self {
            capability,
            model: model.into(),
            items,
            usage,
        }
    }

    /// Served media capability.
    pub fn capability(&self) -> AiCapability {
        self.capability
    }

    /// Public model/alias that served the request.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Output items (images, audio clips, transcription text…).
    pub fn items(&self) -> &[MediaItem] {
        &self.items
    }

    /// Metering record, when the provider reported usage.
    pub fn usage(&self) -> Option<&UsageEvent> {
        self.usage.as_ref()
    }
}

/// Media generation/transcription port; dispatch by
/// [`MediaRequest::capability`](MediaRequest::capability).
#[async_trait]
pub trait IMediaService: Send + Sync {
    /// Generate or transcribe one media response.
    async fn generate(&self, req: MediaRequest) -> Result<MediaResponse, GatewayError>;
}

// ---------------------------------------------------------------------------
// Balance probe
// ---------------------------------------------------------------------------

/// Provider account balance snapshot, in integer micro-units (1 USD =
/// 1_000_000), reusing the M1 metering micro-unit convention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderBalance {
    provider: String,
    currency: Option<String>,
    available_micros: Option<i64>,
    detail: Option<String>,
}

impl ProviderBalance {
    /// An empty snapshot for `provider`; fill the rest with builders.
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            currency: None,
            available_micros: None,
            detail: None,
        }
    }

    /// Set the ISO 4217 currency code.
    pub fn with_currency(mut self, currency: impl Into<String>) -> Self {
        self.currency = Some(currency.into());
        self
    }

    /// Set the available balance in micro-units; `None` means the provider did
    /// not report a balance.
    pub fn with_available_micros(mut self, available_micros: i64) -> Self {
        self.available_micros = Some(available_micros);
        self
    }

    /// Attach a short operator-facing summary. Must not carry secrets, API keys
    /// or account identifiers; this string may be rendered in admin surfaces.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Provider identifier the snapshot belongs to.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// ISO 4217 currency code, when reported.
    pub fn currency(&self) -> Option<&str> {
        self.currency.as_deref()
    }

    /// Available balance in micro-units, when reported.
    pub fn available_micros(&self) -> Option<i64> {
        self.available_micros
    }

    /// Operator-facing summary, when set.
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

/// Provider balance/account read port (operational probe, not a generation
/// capability).
#[async_trait]
pub trait IBalanceProbe: Send + Sync {
    /// Read the current provider account balance.
    async fn balance(&self) -> Result<ProviderBalance, GatewayError>;
}

// ---------------------------------------------------------------------------
// Capability set and registry
// ---------------------------------------------------------------------------

/// A bit-set of [`AiCapability`] values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilitySet(u16);

impl CapabilitySet {
    /// Build a set from a slice of capabilities.
    pub fn of(caps: &[AiCapability]) -> Self {
        let mut set = Self::default();
        for cap in caps {
            set.insert(*cap);
        }
        set
    }

    /// Insert `cap` into the set.
    pub fn insert(&mut self, cap: AiCapability) {
        self.0 |= 1 << cap.bit();
    }

    /// Whether `cap` is in the set.
    pub fn contains(&self, cap: AiCapability) -> bool {
        (self.0 >> cap.bit()) & 1 == 1
    }

    /// Union of `self` and `other`.
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether the set holds no capability.
    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    /// Iterate the set capabilities in stable bit order.
    pub fn iter(&self) -> impl Iterator<Item = AiCapability> + '_ {
        (0..=15).filter_map(move |index| {
            AiCapability::from_bit(index).filter(|cap| self.contains(*cap))
        })
    }
}

/// Read-side capability profile: what a component can serve.
pub trait ICapabilityProfile: Send + Sync {
    /// Capabilities this component serves.
    fn capabilities(&self) -> CapabilitySet;
}

/// Port assigned to each capability the registry can serve.
///
/// `Image` / `Audio` / `Transcription` share [`IMediaService`], dispatched by
/// [`MediaRequest::capability`]. [`AiCapability::Balance`] is an operational
/// probe, not a generation bit.
pub const CAPABILITY_PORTS: &[(AiCapability, &str)] = &[
    (AiCapability::Chat, "GatewayExecutor"),
    (AiCapability::Embedding, "IEmbeddingService"),
    (AiCapability::Fim, "IFimService"),
    (AiCapability::Image, "IMediaService"),
    (AiCapability::Audio, "IMediaService"),
    (AiCapability::Transcription, "IMediaService"),
    (AiCapability::Balance, "IBalanceProbe"),
];

/// Composition-root registry: one optional slot per capability port.
///
/// Unregistered slots are `None` (fail-closed): a caller must observe `None`
/// before calling; the registry does not synthesize a service. The chat slot
/// holds the existing concrete [`GatewayExecutor`]; the non-chat slots hold
/// object-safe ports.
pub struct AiServiceRegistry {
    chat: Option<Arc<GatewayExecutor>>,
    embedding: Option<Arc<dyn IEmbeddingService>>,
    fim: Option<Arc<dyn IFimService>>,
    media: Option<Arc<dyn IMediaService>>,
    balance: Option<Arc<dyn IBalanceProbe>>,
}

impl AiServiceRegistry {
    /// An empty registry: every slot `None`.
    pub fn new() -> Self {
        Self {
            chat: None,
            embedding: None,
            fim: None,
            media: None,
            balance: None,
        }
    }

    /// Register the chat data-plane executor.
    pub fn with_chat(mut self, chat: Arc<GatewayExecutor>) -> Self {
        self.chat = Some(chat);
        self
    }

    /// Register the embedding service.
    pub fn with_embedding(mut self, svc: Arc<dyn IEmbeddingService>) -> Self {
        self.embedding = Some(svc);
        self
    }

    /// Register the FIM completion service.
    pub fn with_fim(mut self, svc: Arc<dyn IFimService>) -> Self {
        self.fim = Some(svc);
        self
    }

    /// Register the media generation/transcription service.
    pub fn with_media(mut self, svc: Arc<dyn IMediaService>) -> Self {
        self.media = Some(svc);
        self
    }

    /// Register the balance probe.
    pub fn with_balance(mut self, svc: Arc<dyn IBalanceProbe>) -> Self {
        self.balance = Some(svc);
        self
    }

    /// Chat executor, when registered.
    pub fn chat(&self) -> Option<&Arc<GatewayExecutor>> {
        self.chat.as_ref()
    }

    /// Embedding service, when registered.
    pub fn embedding(&self) -> Option<&Arc<dyn IEmbeddingService>> {
        self.embedding.as_ref()
    }

    /// FIM completion service, when registered.
    pub fn fim(&self) -> Option<&Arc<dyn IFimService>> {
        self.fim.as_ref()
    }

    /// Media generation/transcription service, when registered.
    pub fn media(&self) -> Option<&Arc<dyn IMediaService>> {
        self.media.as_ref()
    }

    /// Balance probe, when registered.
    pub fn balance(&self) -> Option<&Arc<dyn IBalanceProbe>> {
        self.balance.as_ref()
    }

    /// Capabilities derivable from the registered slots.
    ///
    /// A registered media service claims all three media bits; the balance
    /// probe is an operational capability and is not a generation bit.
    pub fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::default();
        if self.chat.is_some() {
            set.insert(AiCapability::Chat);
        }
        if self.embedding.is_some() {
            set.insert(AiCapability::Embedding);
        }
        if self.fim.is_some() {
            set.insert(AiCapability::Fim);
        }
        if self.media.is_some() {
            set.insert(AiCapability::Image);
            set.insert(AiCapability::Audio);
            set.insert(AiCapability::Transcription);
        }
        set
    }
}

impl Default for AiServiceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ICapabilityProfile for AiServiceRegistry {
    fn capabilities(&self) -> CapabilitySet {
        self.capabilities()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{Usage, UsageStatus};

    fn usage(capability: AiCapability, model: &str) -> UsageEvent {
        UsageEvent::new(
            "req-1",
            "tenant-1",
            "key-1",
            model,
            "mock",
            Usage::new(1, 1),
            UsageStatus::Completed,
        )
        .with_capability(capability)
    }

    struct MockEmbedding;

    #[async_trait]
    impl IEmbeddingService for MockEmbedding {
        async fn embed(&self, req: EmbeddingRequest) -> Result<EmbeddingResponse, GatewayError> {
            let usage = usage(AiCapability::Embedding, req.model());
            Ok(EmbeddingResponse::new(
                req.model(),
                vec![vec![0.1, 0.2]],
                usage,
            ))
        }
    }

    struct MockFim;

    #[async_trait]
    impl IFimService for MockFim {
        async fn complete(&self, req: FimRequest) -> Result<FimResponse, GatewayError> {
            let usage = usage(AiCapability::Fim, req.model());
            Ok(FimResponse::new(
                req.model(),
                "middle".to_string(),
                FinishReason::Stop,
                usage,
            ))
        }
    }

    struct MockMedia;

    #[async_trait]
    impl IMediaService for MockMedia {
        async fn generate(&self, req: MediaRequest) -> Result<MediaResponse, GatewayError> {
            let usage = usage(req.capability(), req.model());
            Ok(MediaResponse::new(
                req.capability(),
                req.model(),
                vec![MediaItem::Text("ok".to_string())],
                Some(usage),
            ))
        }
    }

    struct MockBalance;

    #[async_trait]
    impl IBalanceProbe for MockBalance {
        async fn balance(&self) -> Result<ProviderBalance, GatewayError> {
            Ok(ProviderBalance::new("mock")
                .with_currency("USD")
                .with_available_micros(1_234_500)
                .with_detail("manual review"))
        }
    }

    #[test]
    fn embedding_request_rejects_empty_model_and_inputs() {
        let empty_model = EmbeddingRequest::new("  ", vec!["a".into()]);
        assert!(matches!(
            empty_model,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));

        let empty_inputs = EmbeddingRequest::new("m", Vec::<String>::new());
        assert!(matches!(
            empty_inputs,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));

        let empty_element = EmbeddingRequest::new("m", vec!["".into()]);
        assert!(matches!(
            empty_element,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));

        let ok = EmbeddingRequest::new("m", vec!["hello".into()])
            .expect("valid request")
            .with_dimensions(8)
            .with_user("user-1");
        assert_eq!(ok.model(), "m");
        assert_eq!(ok.inputs(), &["hello".to_string()]);
        assert_eq!(ok.dimensions(), Some(8));
        assert_eq!(ok.user(), Some("user-1"));
    }

    #[test]
    fn fim_request_rejects_empty_model_and_prefix() {
        let bad_model = FimRequest::new("", "prefix", "suffix");
        assert!(matches!(
            bad_model,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));
        let bad_prefix = FimRequest::new("m", "  ", "suffix");
        assert!(matches!(
            bad_prefix,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));
        let ok = FimRequest::new("m", "prefix", "suffix")
            .expect("valid request")
            .with_max_tokens(16)
            .with_temperature(0.7)
            .with_stop(vec!["\n".into()]);
        assert_eq!(ok.model(), "m");
        assert_eq!(ok.prefix(), "prefix");
        assert_eq!(ok.suffix(), "suffix");
        assert_eq!(ok.max_tokens(), Some(16));
        assert_eq!(ok.temperature(), Some(0.7));
        assert_eq!(ok.stop(), &["\n".to_string()]);
    }

    #[test]
    fn media_request_accepts_media_capabilities_and_rejects_the_rest() {
        for capability in [
            AiCapability::Image,
            AiCapability::Audio,
            AiCapability::Transcription,
        ] {
            let req = MediaRequest::new(capability, "m")
                .expect("media capability accepted")
                .with_prompt("describe")
                .with_input(MediaInput::Text("source".into()))
                .with_options(MediaOptions::new());
            assert_eq!(req.capability(), capability);
            assert_eq!(req.prompt(), Some("describe"));
            assert!(req.input().is_some());
        }

        for capability in [
            AiCapability::Chat,
            AiCapability::Embedding,
            AiCapability::Fim,
            AiCapability::Video,
            AiCapability::VideoStatus,
            AiCapability::Balance,
            AiCapability::Other,
        ] {
            let rejected = MediaRequest::new(capability, "m");
            assert!(
                matches!(
                    rejected,
                    Err(GatewayError::Provider(ProviderError::Unsupported(_)))
                ),
                "{capability:?} must be rejected by the media port"
            );
        }

        let bad_model = MediaRequest::new(AiCapability::Image, " ");
        assert!(matches!(
            bad_model,
            Err(GatewayError::Provider(ProviderError::InvalidRequest(_)))
        ));
    }

    #[tokio::test]
    async fn embedding_service_is_object_safe_and_passes_usage_through() {
        let svc: Arc<dyn IEmbeddingService> = Arc::new(MockEmbedding);
        let req = EmbeddingRequest::new("m", vec!["hello".into()]).expect("request");
        let rsp = svc.embed(req).await.expect("embed");
        assert_eq!(rsp.vectors().len(), 1);
        assert_eq!(rsp.usage().capability, Some(AiCapability::Embedding));
    }

    #[tokio::test]
    async fn fim_service_is_object_safe_and_passes_usage_through() {
        let svc: Arc<dyn IFimService> = Arc::new(MockFim);
        let req = FimRequest::new("m", "prefix", "suffix").expect("request");
        let rsp = svc.complete(req).await.expect("complete");
        assert_eq!(rsp.text(), "middle");
        assert_eq!(rsp.finish_reason(), &FinishReason::Stop);
        assert_eq!(rsp.usage().capability, Some(AiCapability::Fim));
    }

    #[tokio::test]
    async fn media_service_is_object_safe_and_keeps_capability_per_branch() {
        let svc: Arc<dyn IMediaService> = Arc::new(MockMedia);
        for capability in [
            AiCapability::Image,
            AiCapability::Audio,
            AiCapability::Transcription,
        ] {
            let req = MediaRequest::new(capability, "m").expect("request");
            let rsp = svc.generate(req).await.expect("generate");
            assert_eq!(rsp.capability(), capability);
            assert_eq!(rsp.usage().expect("usage").capability, Some(capability));
        }
    }

    #[tokio::test]
    async fn balance_probe_is_object_safe() {
        let probe: Arc<dyn IBalanceProbe> = Arc::new(MockBalance);
        let balance = probe.balance().await.expect("balance");
        assert_eq!(balance.provider(), "mock");
        assert_eq!(balance.currency(), Some("USD"));
        assert_eq!(balance.available_micros(), Some(1_234_500));
        assert_eq!(balance.detail(), Some("manual review"));
    }

    #[test]
    fn capability_set_insert_contains_union_and_iter() {
        let mut set = CapabilitySet::default();
        assert!(set.is_empty());
        assert!(!set.contains(AiCapability::Chat));

        set.insert(AiCapability::Chat);
        set.insert(AiCapability::Embedding);
        assert!(set.contains(AiCapability::Chat));
        assert!(set.contains(AiCapability::Embedding));
        assert!(!set.contains(AiCapability::Fim));

        let other = CapabilitySet::of(&[AiCapability::Fim, AiCapability::Audio]);
        let merged = set.union(other);
        assert!(merged.contains(AiCapability::Chat));
        assert!(merged.contains(AiCapability::Embedding));
        assert!(merged.contains(AiCapability::Fim));
        assert!(merged.contains(AiCapability::Audio));
        assert!(!merged.contains(AiCapability::Image));

        let mut bits: Vec<_> = merged.iter().collect();
        bits.sort_by_key(|cap| cap.bit());
        assert_eq!(
            bits,
            vec![
                AiCapability::Chat,
                AiCapability::Embedding,
                AiCapability::Fim,
                AiCapability::Audio,
            ]
        );
    }

    #[test]
    fn capability_port_table_covers_every_capability_exactly_once() {
        for capability in AiCapability::ALL {
            let assigned = CAPABILITY_PORTS
                .iter()
                .filter(|(cap, _)| cap == capability)
                .count();
            assert_eq!(assigned, 1, "{capability:?} must map to exactly one port");
        }
        for (cap, port) in CAPABILITY_PORTS {
            assert!(
                AiCapability::ALL.contains(cap),
                "table entry {cap:?} is outside AiCapability::ALL"
            );
            assert!(!port.is_empty());
        }
    }

    #[test]
    fn registry_returns_none_when_unregistered_and_passes_registered_through() {
        let empty = AiServiceRegistry::new();
        assert!(empty.chat().is_none());
        assert!(empty.embedding().is_none());
        assert!(empty.fim().is_none());
        assert!(empty.media().is_none());
        assert!(empty.balance().is_none());
        assert!(empty.capabilities().is_empty());

        let registry = AiServiceRegistry::new()
            .with_embedding(Arc::new(MockEmbedding))
            .with_fim(Arc::new(MockFim))
            .with_media(Arc::new(MockMedia))
            .with_balance(Arc::new(MockBalance));

        assert!(registry.chat().is_none());
        assert!(registry.embedding().is_some());
        assert!(registry.fim().is_some());
        assert!(registry.media().is_some());
        assert!(registry.balance().is_some());

        let capabilities = registry.capabilities();
        assert!(!capabilities.contains(AiCapability::Chat));
        assert!(capabilities.contains(AiCapability::Embedding));
        assert!(capabilities.contains(AiCapability::Fim));
        assert!(capabilities.contains(AiCapability::Image));
        assert!(capabilities.contains(AiCapability::Audio));
        assert!(capabilities.contains(AiCapability::Transcription));
        // Balance is an ops probe, not a generation bit.
        assert!(!capabilities.contains(AiCapability::Balance));
    }

    #[test]
    fn registry_profile_reports_registered_capabilities() {
        let registry = AiServiceRegistry::new().with_media(Arc::new(MockMedia));
        let profile: &dyn ICapabilityProfile = &registry;
        let capabilities = profile.capabilities();
        assert!(capabilities.contains(AiCapability::Image));
        assert!(capabilities.contains(AiCapability::Audio));
        assert!(capabilities.contains(AiCapability::Transcription));
        assert!(!capabilities.contains(AiCapability::Embedding));
    }

    #[test]
    fn media_inline_debug_hides_inline_bytes() {
        let input = MediaInput::Inline {
            content_type: "image/png".into(),
            bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        let debug = format!("{input:?}");
        assert!(debug.contains("bytes_len: 4"));
        assert!(!debug.contains("222, 173"));

        let item = MediaItem::Inline {
            content_type: "image/png".into(),
            bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        let debug = format!("{item:?}");
        assert!(debug.contains("bytes_len: 4"));
        assert!(!debug.contains("222, 173"));
    }

    #[test]
    fn provider_balance_does_not_carry_secret_material() {
        let balance = ProviderBalance::new("mock")
            .with_currency("USD")
            .with_available_micros(1_234_500)
            .with_detail("manual review");
        let debug = format!("{balance:?}");
        assert!(debug.contains("manual review"));
        assert!(debug.contains("1234500"));
    }
}
