//! [`IObjectStore`] implementation backed by an S3-compatible REST endpoint.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::{Response, Uri};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use webx_core::error::Error;
use webx_core::storage::{IObjectStore, ListPage, ObjectMeta, PartEtag, StoredObject, UploadId};

use crate::options::S3Options;
use crate::signing::{S3Clock, Signer, SystemClock};
use crate::transport::S3Transport;
use crate::xml::{
    clean_etag, parse_error_code, parse_list_objects, parse_list_parts, parse_upload_id,
};

/// Path characters kept unencoded: unreserved RFC 3986 chars plus `/` (key
/// separator).
const PATH_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Query-value encode set: `/` is encoded as part of the value.
const QUERY_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn encode_key(key: &str) -> String {
    utf8_percent_encode(key, PATH_SET).to_string()
}

fn encode_query(value: &str) -> String {
    utf8_percent_encode(value, QUERY_SET).to_string()
}

/// S3-compatible object store.
///
/// The transport and clock are injectable; the default transport uses the
/// framework HTTP client and the default clock is the wall clock.
pub struct S3ObjectStore {
    options: S3Options,
    signer: Signer,
    transport: Arc<dyn S3Transport>,
    clock: Arc<dyn S3Clock>,
}

impl S3ObjectStore {
    /// Build the store with the default transport and wall clock.
    pub fn new(options: S3Options) -> Result<Self, Error> {
        let transport = Arc::new(crate::transport::ClientS3Transport::new(&options.endpoint)?);
        Self::with_transport(options, transport)
    }

    /// Build the store with an injected transport (tests, proxies, custom TLS).
    pub fn with_transport(
        options: S3Options,
        transport: Arc<dyn S3Transport>,
    ) -> Result<Self, Error> {
        Self::with_transport_and_clock(options, transport, Arc::new(SystemClock))
    }

    /// Build the store with an injected transport and clock.
    pub fn with_transport_and_clock(
        options: S3Options,
        transport: Arc<dyn S3Transport>,
        clock: Arc<dyn S3Clock>,
    ) -> Result<Self, Error> {
        Self::validate(&options)?;
        Ok(Self {
            signer: Signer::new(&options),
            options,
            transport,
            clock,
        })
    }

    fn validate(options: &S3Options) -> Result<(), Error> {
        if options.endpoint.trim().is_empty() {
            return Err(Error::validation("S3 endpoint must not be empty"));
        }
        if options.region.trim().is_empty() {
            return Err(Error::validation("S3 region must not be empty"));
        }
        if options.bucket.trim().is_empty() {
            return Err(Error::validation("S3 bucket must not be empty"));
        }
        if options.access_key_id.trim().is_empty() {
            return Err(Error::validation("S3 access key ID must not be empty"));
        }
        if options.secret_access_key.trim().is_empty() {
            return Err(Error::validation("S3 secret access key must not be empty"));
        }
        Ok(())
    }

    fn validate_key(&self, key: &str) -> Result<(), Error> {
        if key.is_empty() {
            return Err(Error::validation("object key must not be empty"));
        }
        if key.starts_with('/') {
            return Err(Error::validation("object key must not start with '/'"));
        }
        if key.contains("..") {
            return Err(Error::validation("object key must not contain '..'"));
        }
        if key.contains('\\') {
            return Err(Error::validation("object key must not contain '\\'"));
        }
        Ok(())
    }

    /// Join the configured key prefix with a caller-supplied key.
    fn resolve_key(&self, key: &str) -> String {
        match &self.options.key_prefix {
            Some(prefix) => format!("{prefix}/{key}"),
            None => key.to_string(),
        }
    }

    /// Strip the configured internal prefix from a stored key for reporting.
    fn strip_prefix(&self, key: &str) -> String {
        match &self.options.key_prefix {
            Some(prefix) => match key.strip_prefix(format!("{prefix}/").as_str()) {
                Some(rest) => rest.to_string(),
                None => key.to_string(),
            },
            None => key.to_string(),
        }
    }

    fn object_uri(&self, key: &str, query: Option<&str>) -> Result<String, Error> {
        let endpoint = self.options.endpoint.trim_end_matches('/');
        let uri = endpoint
            .parse::<Uri>()
            .map_err(|error| Error::internal(format!("S3 endpoint: {error}")))?;
        let scheme = uri.scheme_str().unwrap_or("https");
        let authority = uri
            .authority()
            .ok_or_else(|| Error::internal("S3 endpoint must include a host"))?
            .as_str();
        let bucket = encode_key(&self.options.bucket);
        let encoded = encode_key(key);

        let (host_authority, path) = if self.options.path_style {
            (authority.to_string(), format!("/{bucket}/{encoded}"))
        } else {
            (format!("{bucket}.{authority}"), format!("/{encoded}"))
        };

        let mut url = format!("{scheme}://{host_authority}{path}");
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        Ok(url)
    }

    async fn execute(
        &self,
        method: &str,
        key: &str,
        query: Option<&str>,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<Response<Vec<u8>>, Error> {
        let uri = self.object_uri(key, query)?;
        let now = self.clock.now();
        let request = self
            .signer
            .sign_headers(method, &uri, headers, &body, now)?;
        self.transport.send(request).await
    }

    /// Classify a non-2xx response. 404s are handled by the caller as
    /// idempotent/absent semantics; 5xx map to `502` (bad gateway), other
    /// statuses pass through with their code. The message carries the HTTP
    /// status and the S3 `<Code>`, never the signature or secret.
    fn ensure_success(resp: &Response<Vec<u8>>, operation: &str) -> Result<(), Error> {
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(());
        }
        let code = parse_error_code(resp.body()).unwrap_or_else(|| "Unknown".to_string());
        let detail = format!("S3 {operation} failed: HTTP {status} ({code})");
        let err = if status >= 500 {
            Error::status(502, detail)
        } else {
            Error::status(status, detail)
        };
        Err(err)
    }
}

#[async_trait]
impl IObjectStore for S3ObjectStore {
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<ObjectMeta, Error> {
        self.validate_key(key)?;
        let full = self.resolve_key(key);
        let resp = self
            .execute(
                "PUT",
                &full,
                None,
                &[("content-type", content_type)],
                bytes.clone(),
            )
            .await?;
        Self::ensure_success(&resp, "PUT object")?;
        Ok(ObjectMeta {
            key: key.to_string(),
            size: bytes.len() as u64,
            content_type: content_type.to_string(),
            etag: etag(&resp),
        })
    }

    async fn get(&self, key: &str) -> Result<Option<StoredObject>, Error> {
        self.validate_key(key)?;
        let full = self.resolve_key(key);
        let resp = self.execute("GET", &full, None, &[], Vec::new()).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        Self::ensure_success(&resp, "GET object")?;
        let content_type = header_str(&resp, "content-type")
            .unwrap_or_default()
            .to_string();
        let size = content_length(&resp).unwrap_or(resp.body().len() as u64);
        Ok(Some(StoredObject {
            meta: ObjectMeta {
                key: key.to_string(),
                size,
                content_type,
                etag: etag(&resp),
            },
            bytes: resp.body().clone(),
        }))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        self.validate_key(key)?;
        let full = self.resolve_key(key);
        let resp = self.execute("HEAD", &full, None, &[], Vec::new()).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        Self::ensure_success(&resp, "HEAD object")?;
        let content_type = header_str(&resp, "content-type")
            .unwrap_or_default()
            .to_string();
        let size = content_length(&resp).unwrap_or(0);
        Ok(Some(ObjectMeta {
            key: key.to_string(),
            size,
            content_type,
            etag: etag(&resp),
        }))
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        self.validate_key(key)?;
        let full = self.resolve_key(key);
        let resp = self.execute("DELETE", &full, None, &[], Vec::new()).await?;
        if resp.status().as_u16() == 404 {
            return Ok(());
        }
        Self::ensure_success(&resp, "DELETE object")
    }

    async fn begin_upload(&self, key: &str, content_type: &str) -> Result<UploadId, Error> {
        self.validate_key(key)?;
        let full = self.resolve_key(key);
        let resp = self
            .execute(
                "POST",
                &full,
                Some("uploads="),
                &[("content-type", content_type)],
                Vec::new(),
            )
            .await?;
        Self::ensure_success(&resp, "initiate multipart upload")?;
        let upload_id = parse_upload_id(resp.body())
            .ok_or_else(|| Error::internal("S3 initiate multipart upload returned no UploadId"))?;
        // The S3 upload id is paired with the object key inside the opaque
        // [`UploadId`], because later part/complete/abort calls need both.
        Ok(UploadId::new(format!("{upload_id}\n{full}")))
    }

    async fn put_part(
        &self,
        upload: &UploadId,
        part: u32,
        bytes: Vec<u8>,
    ) -> Result<PartEtag, Error> {
        let (upload_id, key) = decode_upload_id(upload)?;
        let query = format!("partNumber={part}&uploadId={}", encode_query(upload_id));
        let resp = self
            .execute("PUT", key, Some(&query), &[], bytes.clone())
            .await?;
        Self::ensure_success(&resp, "upload part")?;
        Ok(PartEtag {
            part,
            etag: etag(&resp),
            size: bytes.len() as u64,
        })
    }

    async fn list_parts(&self, upload: &UploadId) -> Result<Vec<PartEtag>, Error> {
        let (upload_id, key) = decode_upload_id(upload)?;
        let query = format!("uploadId={}", encode_query(upload_id));
        let resp = self
            .execute("GET", key, Some(&query), &[], Vec::new())
            .await?;
        Self::ensure_success(&resp, "list multipart parts")?;
        Ok(parse_list_parts(resp.body()))
    }

    async fn complete_upload(&self, upload: UploadId) -> Result<ObjectMeta, Error> {
        let (upload_id, key) = decode_upload_id(&upload)?;
        let resume_upload = UploadId::new(format!("{upload_id}\n{key}"));
        let parts = self.list_parts(&resume_upload).await?;
        if parts.is_empty() {
            return Err(Error::validation("cannot complete an upload with no parts"));
        }

        let mut ordered = parts.clone();
        ordered.sort_by_key(|part| part.part);
        for (index, part) in ordered.iter().enumerate() {
            if part.part != (index + 1) as u32 {
                return Err(Error::validation(
                    "multipart parts must be consecutive starting at part 1",
                ));
            }
        }

        let body = build_complete_body(&ordered);
        let query = format!("uploadId={}", encode_query(upload_id));
        let resp = self
            .execute(
                "POST",
                key,
                Some(&query),
                &[("content-type", "application/xml")],
                body.into_bytes(),
            )
            .await?;
        Self::ensure_success(&resp, "complete multipart upload")?;

        let size = ordered.iter().map(|part| part.size).sum();
        Ok(ObjectMeta {
            key: self.strip_prefix(key),
            size,
            content_type: String::new(),
            etag: etag(&resp),
        })
    }

    async fn abort_upload(&self, upload: UploadId) -> Result<(), Error> {
        let (upload_id, key) = decode_upload_id(&upload)?;
        let query = format!("uploadId={}", encode_query(upload_id));
        let resp = self
            .execute("DELETE", key, Some(&query), &[], Vec::new())
            .await?;
        if resp.status().as_u16() == 404 {
            return Ok(());
        }
        Self::ensure_success(&resp, "abort multipart upload")
    }

    fn presign_put(&self, key: &str, expires: Duration) -> Option<String> {
        let full = self.resolve_key(key);
        let uri = self.object_uri(&full, None).ok()?;
        self.signer
            .presign("PUT", &uri, expires, self.clock.now(), true)
            .ok()
    }

    fn presign_get(&self, key: &str, expires: Duration) -> Option<String> {
        let full = self.resolve_key(key);
        let uri = self.object_uri(&full, None).ok()?;
        self.signer
            .presign("GET", &uri, expires, self.clock.now(), false)
            .ok()
    }

    async fn list_prefix(
        &self,
        prefix: &str,
        limit: Option<usize>,
        continuation: Option<&str>,
    ) -> Result<ListPage, Error> {
        let full_prefix = self.resolve_key(prefix);
        let mut query: Vec<(String, String)> = vec![("list-type".into(), "2".into())];
        if !full_prefix.is_empty() {
            query.push(("prefix".into(), encode_query(&full_prefix)));
        }
        if let Some(limit) = limit {
            query.push(("max-keys".into(), limit.to_string()));
        }
        if let Some(token) = continuation {
            query.push(("continuation-token".into(), encode_query(token)));
        }
        let query_str = query
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");

        let resp = self
            .execute("GET", "", Some(&query_str), &[], Vec::new())
            .await?;
        Self::ensure_success(&resp, "list objects")?;
        let (keys, next) = parse_list_objects(resp.body());
        let keys = keys
            .into_iter()
            .map(|key| self.strip_prefix(&key))
            .collect();
        Ok(ListPage {
            keys,
            next_continuation: next,
        })
    }
}

fn header_str<'a>(resp: &'a Response<Vec<u8>>, name: &str) -> Option<&'a str> {
    resp.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn etag(resp: &Response<Vec<u8>>) -> String {
    header_str(resp, "etag").map(clean_etag).unwrap_or_default()
}

fn content_length(resp: &Response<Vec<u8>>) -> Option<u64> {
    header_str(resp, "content-length")?.parse().ok()
}

/// Split the opaque [`UploadId`] back into the S3 upload id and object key.
fn decode_upload_id(upload: &UploadId) -> Result<(&str, &str), Error> {
    upload
        .as_str()
        .split_once('\n')
        .ok_or_else(|| Error::internal("S3 upload id is malformed"))
}

fn build_complete_body(parts: &[PartEtag]) -> String {
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<CompleteMultipartUpload>");
    for part in parts {
        xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>\"{}\"</ETag></Part>",
            part.part, part.etag
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}
