//! Configuration for the S3-compatible object store adapter.

use std::fmt;

/// Configuration for an [`S3ObjectStore`](crate::S3ObjectStore).
///
/// Secrets are redacted by the [`Debug`](fmt::Debug) implementation: the
/// secret access key and any session token are never written to logs.
#[derive(Clone)]
pub struct S3Options {
    /// Absolute S3-compatible endpoint, e.g. `https://s3.example.com` or
    /// `http://localhost:9000` (MinIO). A trailing slash is trimmed when the
    /// request URL is built.
    pub endpoint: String,
    /// AWS region signing scope, e.g. `us-east-1`.
    pub region: String,
    /// Target bucket.
    pub bucket: String,
    /// Access key ID.
    pub access_key_id: String,
    /// Secret access key. Redacted in [`Debug`](fmt::Debug).
    pub secret_access_key: String,
    /// Optional temporary session token (STS credentials). Redacted in
    /// [`Debug`](fmt::Debug).
    pub session_token: Option<String>,
    /// `true` (default) places the bucket in the path (`endpoint/bucket/key`);
    /// `false` uses the virtual-hosted style (`bucket.endpoint/key`).
    pub path_style: bool,
    /// Optional prefix prepended to every stored key, e.g. `recordings/`.
    /// Keys returned by listing are reported without this internal prefix.
    pub key_prefix: Option<String>,
}

impl S3Options {
    /// Create the base options. `path_style` defaults to `true`; use
    /// [`Self::with_path_style`] to switch to virtual-hosted addressing.
    pub fn new(
        endpoint: impl Into<String>,
        region: impl Into<String>,
        bucket: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            region: region.into(),
            bucket: bucket.into(),
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
            path_style: true,
            key_prefix: None,
        }
    }

    /// Attach a temporary session token (STS credentials).
    pub fn with_session_token(mut self, session_token: impl Into<String>) -> Self {
        self.session_token = Some(session_token.into());
        self
    }

    /// Select path-style (`true`) or virtual-hosted (`false`) addressing.
    pub fn with_path_style(mut self, path_style: bool) -> Self {
        self.path_style = path_style;
        self
    }

    /// Attach a key prefix applied to every stored object.
    pub fn with_key_prefix(mut self, key_prefix: impl Into<String>) -> Self {
        self.key_prefix = Some(key_prefix.into());
        self
    }
}

impl fmt::Debug for S3Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Options")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"**redacted**")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "**redacted**"),
            )
            .field("path_style", &self.path_style)
            .field("key_prefix", &self.key_prefix)
            .finish()
    }
}
