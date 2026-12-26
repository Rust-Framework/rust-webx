//! Plugable HTTP transport for the S3 adapter.

use std::sync::Arc;

use async_trait::async_trait;
use http::{Request, Response};
use webx_client::{HttpClient, HttpClientError, HttpClientOptions, IHttpClient, OutboundRequest};
use webx_core::error::Error;

/// Send a signed HTTP request and return the fully buffered response.
///
/// Production code uses [`ClientS3Transport`]; tests inject a mock that records
/// the request and replays a buffered response, without opening a socket.
#[async_trait]
pub trait S3Transport: Send + Sync {
    /// Send `request`. A transport-level failure maps to a core [`Error`];
    /// non-2xx statuses are returned as a normal [`Response`] for the caller to
    /// classify.
    async fn send(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, Error>;
}

/// Default transport backed by the framework's shared HTTP client
/// (`hyper` + `hyper-rustls`).
pub struct ClientS3Transport {
    client: Arc<dyn IHttpClient>,
}

impl ClientS3Transport {
    /// Build a client for `endpoint` (absolute `http(s)://` URL).
    pub fn new(endpoint: &str) -> Result<Self, Error> {
        let client = HttpClient::new("rust-webx-storage-s3", HttpClientOptions::new(endpoint))
            .map_err(map_client_error)?;
        Ok(Self {
            client: Arc::new(client),
        })
    }
}

#[async_trait]
impl S3Transport for ClientS3Transport {
    async fn send(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, Error> {
        let method = request.method().clone();
        let uri = request.uri().to_string();

        let mut outbound = OutboundRequest::new(method, uri);
        for (name, value) in request.headers().iter() {
            let value = value
                .to_str()
                .map_err(|error| Error::internal(format!("s3 response header: {error}")))?;
            outbound = outbound.header(name.as_str(), value);
        }
        outbound = outbound.body(request.body().clone());

        let response = self
            .client
            .execute(outbound)
            .await
            .map_err(map_client_error)?;
        let bytes = response
            .body
            .collect(usize::MAX)
            .await
            .map_err(map_client_error)?;

        let mut builder = Response::builder().status(response.status);
        for (name, value) in response.headers.iter() {
            builder = builder.header(name, value);
        }
        builder
            .body(bytes.to_vec())
            .map_err(|error| Error::internal(format!("s3 response: {error}")))
    }
}

/// Map an outbound client failure to a core [`Error`]. Connection/body
/// failures are transient (`503`); invalid-request/URL defects are internal
/// (`500`). Messages never carry the signing secret or authorization header.
fn map_client_error(error: HttpClientError) -> Error {
    match &error {
        HttpClientError::Connect(_)
        | HttpClientError::Timeout(_)
        | HttpClientError::Protocol(_)
        | HttpClientError::Body(_)
        | HttpClientError::BodyTooLarge { .. }
        | HttpClientError::BlockedAddress(_) => {
            Error::unavailable(format!("S3 transport failure: {error}"))
        }
        HttpClientError::InvalidRequest(_)
        | HttpClientError::InvalidUrl(_)
        | HttpClientError::UnknownClient(_) => Error::internal(format!("S3 client: {error}")),
    }
}
