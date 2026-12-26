//! SigV4 request signing and the injectable clock.

use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
    UriPathNormalizationMode,
};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use http::{HeaderName, HeaderValue, Method, Request, Uri};
use webx_core::error::Error;

use crate::options::S3Options;

/// Injectable clock so signatures can use a fixed timestamp in tests.
pub trait S3Clock: Send + Sync {
    /// Current wall-clock time.
    fn now(&self) -> SystemTime;
}

/// Wall-clock [`S3Clock`].
pub struct SystemClock;

impl S3Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Signs S3 REST requests with SigV4, using [`aws-sigv4`](https://crates.io/crates/aws-sigv4).
///
/// The secret access key and session token live inside the [`Identity`]; the
/// adapter never prints or forwards them in error messages.
pub(crate) struct Signer {
    identity: Identity,
    region: String,
    service: &'static str,
}

impl Signer {
    /// Build the S3 (`service = "s3"`) signer for the given options.
    pub(crate) fn new(options: &S3Options) -> Self {
        Self::with_service("s3", options)
    }

    /// Test-only constructor that overrides the signing service name so the
    /// signer wiring can be checked against known-answer fixtures.
    #[cfg(test)]
    pub(crate) fn for_test(service: &'static str, options: &S3Options) -> Self {
        Self::with_service(service, options)
    }

    fn with_service(service: &'static str, options: &S3Options) -> Self {
        let credentials = Credentials::new(
            options.access_key_id.clone(),
            options.secret_access_key.clone(),
            options.session_token.clone(),
            None,
            "rust-webx-storage-s3",
        );
        Self {
            identity: credentials.into(),
            region: options.region.clone(),
            service,
        }
    }

    /// Sign a request for header-based authorization and apply the resulting
    /// signing headers to a fresh [`Request`].
    pub(crate) fn sign_headers(
        &self,
        method: &str,
        uri: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
        now: SystemTime,
    ) -> Result<Request<Vec<u8>>, Error> {
        let mut settings = SigningSettings::default();
        // S3 requires the payload hash to be sent as `x-amz-content-sha256`.
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        // S3 rejects RFC 3986-normalized paths; the path is sent as encoded.
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        self.sign_with(
            method,
            uri,
            extra_headers,
            SignableBody::Bytes(body),
            settings,
            now,
        )
    }

    /// Produce a pre-signed URL (signature in the query string) for `method`
    /// against `uri`, valid for `expires`. When `unsigned_payload` is set the
    /// payload is marked `UNSIGNED-PAYLOAD`, so the caller may send a body
    /// whose contents are unknown at signing time (presigned PUT).
    pub(crate) fn presign(
        &self,
        method: &str,
        uri: &str,
        expires: Duration,
        now: SystemTime,
        unsigned_payload: bool,
    ) -> Result<String, Error> {
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::NoHeader;
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(expires);
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let body = if unsigned_payload {
            SignableBody::UnsignedPayload
        } else {
            SignableBody::Bytes(&[])
        };
        let request = self.sign_with(method, uri, &[], body, settings, now)?;
        Ok(request.uri().to_string())
    }

    pub(crate) fn sign_with<'a>(
        &self,
        method: &str,
        uri: &str,
        extra_headers: &[(&str, &str)],
        body: SignableBody<'a>,
        settings: SigningSettings,
        now: SystemTime,
    ) -> Result<Request<Vec<u8>>, Error> {
        let request_body = match &body {
            SignableBody::Bytes(data) => data.to_vec(),
            _ => Vec::new(),
        };
        let signable = SignableRequest::new(method, uri, extra_headers.iter().copied(), body)
            .map_err(|error| Error::internal(format!("s3 signable request: {error}")))?;

        let params = v4::SigningParams::builder()
            .identity(&self.identity)
            .region(&self.region)
            .name(self.service)
            .time(now)
            .settings(settings)
            .build()
            .map_err(|error| Error::internal(format!("s3 signing params: {error}")))?
            .into();

        let output = sign(signable, &params)
            .map_err(|error| Error::internal(format!("s3 signature: {error}")))?;

        let mut request = Request::new(request_body);
        *request.method_mut() = Method::from_bytes(method.as_bytes())
            .map_err(|error| Error::internal(format!("s3 method: {error}")))?;
        *request.uri_mut() = uri
            .parse::<Uri>()
            .map_err(|error| Error::internal(format!("s3 uri: {error}")))?;

        // Preserve the caller-provided headers; the signing applier then adds
        // the SigV4 headers (or query params) on top of them.
        for (name, value) in extra_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| Error::internal(format!("s3 header name: {error}")))?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|error| Error::internal(format!("s3 header value: {error}")))?;
            request.headers_mut().insert(header_name, header_value);
        }

        let (instructions, _signature) = output.into_parts();
        instructions.apply_to_request_http1x(&mut request);

        Ok(request)
    }
}
